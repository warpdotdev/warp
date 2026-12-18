//! Shared `kubectl config current-context` values for local sessions.
//!
//! The Kubernetes chip's value only changes when a kubeconfig file changes, so local sessions
//! share one value per kubeconfig file list, refreshed from a filesystem watch and a `stat` of
//! the files on each prompt, instead of running `kubectl` on every prompt.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use instant::Instant;
use notify_debouncer_full::notify::{RecursiveMode, WatchFilter};
use warpui::r#async::SpawnedFutureHandle;
use warpui::{Entity, ModelContext, ModelHandle, SingletonEntity, WeakModelHandle};
use watcher::{BulkFilesystemWatcher, BulkFilesystemWatcherEvent};

const KUBECONFIG_WATCHER_DEBOUNCE: Duration = Duration::from_millis(300);
const KUBECTL_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a failed `kubectl` run keeps sessions on the shell generator before a retry.
const FAILED_FETCH_RETRY: Duration = Duration::from_secs(60);

/// The kubeconfig files a session reads, in `KUBECONFIG` order.
pub type KubeconfigKey = Vec<PathBuf>;

/// Returns the kubeconfig files `kubectl` would read: the `KUBECONFIG` path list, or
/// `<home>/.kube/config` when it is unset. Returns `None` for a list with a relative entry,
/// since that resolves against the shell's working directory.
pub fn kubeconfig_files(kubeconfig_env: Option<&str>, home: &Path) -> Option<KubeconfigKey> {
    let Some(value) = kubeconfig_env.filter(|value| !value.is_empty()) else {
        return Some(vec![home.join(".kube").join("config")]);
    };
    let files: KubeconfigKey = std::env::split_paths(value)
        .filter(|path| !path.as_os_str().is_empty())
        .collect();
    if files.is_empty() || files.iter().any(|path| path.is_relative()) {
        return None;
    }
    Some(files)
}

/// On Windows kubectl looks for `.kube\config` under `%HOME%` and `%HOMEDRIVE%%HOMEPATH%`
/// before the profile directory (client-go `homedir.HomeDir`), so `home` only stands for the
/// default kubeconfig when those the session sets agree with it.
pub fn windows_home_is_unambiguous(
    home: &Path,
    home_env: Option<&str>,
    home_drive: Option<&str>,
    home_path: Option<&str>,
) -> bool {
    let home_drive_path = home_drive
        .zip(home_path)
        .filter(|(drive, path)| !drive.is_empty() && !path.is_empty())
        .map(|(drive, path)| format!("{drive}{path}"));
    [home_env.map(str::to_owned), home_drive_path]
        .into_iter()
        .flatten()
        .filter(|candidate| !candidate.is_empty())
        .all(|candidate| Path::new(&candidate) == home)
}

/// What a kubeconfig file looked like when it was last read. A `stat` on each prompt catches
/// changes a filesystem watch can miss: on Linux a file moved in from another directory, a
/// retargeted directory symlink, or a network filesystem once its attribute cache expires.
#[derive(Clone, Debug, PartialEq, Eq)]
struct FileStamp {
    resolved: Option<PathBuf>,
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    inode: u64,
}

fn stamp(key: &KubeconfigKey) -> Vec<Option<FileStamp>> {
    key.iter()
        .map(|file| {
            let metadata = std::fs::metadata(file).ok()?;
            Some(FileStamp {
                resolved: std::fs::canonicalize(file).ok(),
                len: metadata.len(),
                modified: metadata.modified().ok(),
                #[cfg(unix)]
                inode: std::os::unix::fs::MetadataExt::ino(&metadata),
            })
        })
        .collect()
}

/// The paths whose changes affect `key`: each file, its target when it is a symlink, and the
/// file under its resolved directory, since macOS reports events by resolved path even for a
/// file that does not exist yet (e.g. `/tmp/config` arrives as `/private/tmp/config`).
pub fn watch_paths(key: &KubeconfigKey) -> Vec<PathBuf> {
    let mut paths = key.clone();
    for file in key {
        let resolved_in_dir = file
            .parent()
            .zip(file.file_name())
            .and_then(|(dir, name)| std::fs::canonicalize(dir).ok().map(|dir| dir.join(name)));
        for resolved in [std::fs::canonicalize(file).ok(), resolved_in_dir]
            .into_iter()
            .flatten()
        {
            if !paths.contains(&resolved) {
                paths.push(resolved);
            }
        }
    }
    paths
}

/// Whether the event touched any of `paths`.
pub fn touches(paths: &[PathBuf], event: &BulkFilesystemWatcherEvent) -> bool {
    event
        .added
        .iter()
        .chain(&event.modified)
        .chain(&event.deleted)
        .chain(event.moved.keys())
        .chain(event.moved.values())
        .any(|touched| paths.contains(touched))
}

/// Hands out one [`KubeconfigModel`] per kubeconfig. Callers hold the returned handle while
/// they show its context; the model, its `kubectl` run and its watch go away with the last one.
pub struct KubeContextModel {
    models: HashMap<KubeconfigKey, WeakModelHandle<KubeconfigModel>>,
    test_watchers: bool,
}

impl KubeContextModel {
    pub fn new(_: &mut ModelContext<Self>) -> Self {
        Self {
            models: HashMap::new(),
            test_watchers: false,
        }
    }

    /// Hands out models whose filesystem watchers have no background thread.
    pub fn new_for_test(_: &mut ModelContext<Self>) -> Self {
        Self {
            models: HashMap::new(),
            test_watchers: true,
        }
    }

    pub fn subscribe(
        &mut self,
        key: &KubeconfigKey,
        path_env: Option<String>,
        ctx: &mut ModelContext<Self>,
    ) -> ModelHandle<KubeconfigModel> {
        if let Some(model) = self.models.get(key).and_then(|weak| weak.upgrade(ctx)) {
            return model;
        }
        self.models.retain(|_, weak| weak.upgrade(ctx).is_some());
        let key = key.clone();
        let test_watchers = self.test_watchers;
        let model =
            ctx.add_model(|ctx| KubeconfigModel::new(key.clone(), path_env, test_watchers, ctx));
        self.models.insert(key, model.downgrade());
        model
    }
}

impl Entity for KubeContextModel {
    type Event = ();
}

impl SingletonEntity for KubeContextModel {}

pub enum KubeconfigEvent {
    /// The current context was fetched or changed.
    Changed,
}

/// The current context of one kubeconfig, refreshed when its files change.
pub struct KubeconfigModel {
    key: KubeconfigKey,
    /// `None` until a fetch succeeds; `Some(None)` when there is no current context.
    context: Option<Option<String>>,
    /// When the last `kubectl` run failed, e.g. a per-project asdf/mise shim or a `PATH` this
    /// model doesn't have; sessions use the shell generator until a retry succeeds.
    failed_at: Option<Instant>,
    /// The kubeconfig files as they were when the last fetch started.
    read_stamp: Vec<Option<FileStamp>>,
    /// Test models count fetches instead of running `kubectl`.
    #[cfg(test)]
    test_fetches: Option<usize>,
    /// `PATH` used to find `kubectl`.
    path_env: Option<String>,
    /// From [`watch_paths`]; recomputed on each change, since a symlink may be retargeted.
    watch_paths: Vec<PathBuf>,
    watched_dirs: HashSet<PathBuf>,
    /// Kubeconfig directories that did not exist yet; an existing ancestor is watched instead.
    pending_dirs: HashSet<PathBuf>,
    watcher: ModelHandle<BulkFilesystemWatcher>,
    fetch: Option<SpawnedFutureHandle>,
}

impl KubeconfigModel {
    fn new(
        key: KubeconfigKey,
        path_env: Option<String>,
        test_watcher: bool,
        ctx: &mut ModelContext<Self>,
    ) -> Self {
        let watcher = ctx.add_model(|ctx| {
            if test_watcher {
                BulkFilesystemWatcher::new_for_test()
            } else {
                BulkFilesystemWatcher::new(KUBECONFIG_WATCHER_DEBOUNCE, ctx)
            }
        });
        ctx.subscribe_to_model(&watcher, Self::handle_fs_event);
        let mut model = Self {
            watch_paths: watch_paths(&key),
            key,
            context: None,
            failed_at: None,
            read_stamp: Vec::new(),
            #[cfg(test)]
            test_fetches: test_watcher.then_some(0),
            path_env,
            watched_dirs: HashSet::new(),
            pending_dirs: HashSet::new(),
            watcher,
            fetch: None,
        };
        model.watch(ctx);
        model.fetch(ctx);
        model
    }

    pub fn key(&self) -> &KubeconfigKey {
        &self.key
    }

    /// The cached current context: `None` while unknown, `Some(None)` when there is none.
    pub fn current_context(&self) -> Option<Option<&str>> {
        Some(self.context.as_ref()?.as_deref())
    }

    /// Whether the last `kubectl` run failed, so sessions should use the shell generator.
    pub fn failed(&self) -> bool {
        self.failed_at.is_some()
    }

    /// Called on each prompt of a session showing this context: refetches when a kubeconfig
    /// file changed without a watch event, and retries a failed run at most once a minute,
    /// with the latest session's `PATH`.
    pub fn on_prompt(&mut self, path_env: Option<String>, ctx: &mut ModelContext<Self>) {
        if self.fetch.is_some() {
            return;
        }
        let changed = stamp(&self.key) != self.read_stamp;
        let retry_due = self
            .failed_at
            .is_some_and(|failed_at| failed_at.elapsed() >= FAILED_FETCH_RETRY);
        if !changed && !retry_due {
            return;
        }
        if self.failed() && path_env.is_some() {
            self.path_env = path_env;
        }
        self.watch_paths = watch_paths(&self.key);
        self.watch(ctx);
        self.fetch(ctx);
    }

    /// Watches the directory of each path, not the file: kubectl replaces the file by renaming.
    fn watch(&mut self, ctx: &mut ModelContext<Self>) {
        for dir in self.watch_paths.iter().filter_map(|path| path.parent()) {
            let target = if dir.is_dir() {
                dir
            } else {
                self.pending_dirs.insert(dir.to_path_buf());
                match dir.ancestors().skip(1).find(|ancestor| ancestor.is_dir()) {
                    Some(ancestor) => ancestor,
                    None => continue,
                }
            };
            // Keyed by resolved path, so `/tmp` and `/private/tmp` are one watch.
            let resolved = target
                .canonicalize()
                .unwrap_or_else(|_| target.to_path_buf());
            if self.watched_dirs.insert(resolved) {
                // A failed registration only delays updates to the next prompt's `stat`.
                self.watcher.update(ctx, |watcher, _| {
                    std::mem::drop(watcher.register_path(
                        target,
                        WatchFilter::accept_all(),
                        RecursiveMode::NonRecursive,
                    ));
                });
            }
        }
    }

    fn fetch(&mut self, ctx: &mut ModelContext<Self>) {
        if let Some(handle) = self.fetch.take() {
            handle.abort();
        }
        self.read_stamp = stamp(&self.key);
        #[cfg(test)]
        if let Some(fetches) = &mut self.test_fetches {
            *fetches += 1;
            return;
        }
        let files = self.key.clone();
        let path_env = self.path_env.clone();
        self.fetch = Some(ctx.spawn(
            async move { run_kubectl_current_context(files, path_env).await },
            |me, result, ctx| {
                me.fetch = None;
                me.apply_fetch_result(result, ctx);
            },
        ));
    }

    #[cfg(test)]
    pub(crate) fn finish_fetch_for_test(
        &mut self,
        result: Result<Option<String>, ()>,
        ctx: &mut ModelContext<Self>,
    ) {
        self.apply_fetch_result(result, ctx);
    }

    #[cfg(test)]
    pub(crate) fn fetches_for_test(&self) -> usize {
        self.test_fetches
            .expect("a model from KubeContextModel::new_for_test")
    }

    fn apply_fetch_result(
        &mut self,
        result: Result<Option<String>, ()>,
        ctx: &mut ModelContext<Self>,
    ) {
        match result {
            Err(()) => {
                let was_failed = self.failed();
                self.failed_at = Some(Instant::now());
                if !was_failed {
                    ctx.emit(KubeconfigEvent::Changed);
                }
            }
            Ok(context) => {
                if self.failed() || self.context.as_ref() != Some(&context) {
                    self.failed_at = None;
                    self.context = Some(context);
                    ctx.emit(KubeconfigEvent::Changed);
                }
            }
        }
    }

    fn handle_fs_event(
        &mut self,
        _: ModelHandle<BulkFilesystemWatcher>,
        event: &BulkFilesystemWatcherEvent,
        ctx: &mut ModelContext<Self>,
    ) {
        let had_pending = !self.pending_dirs.is_empty();
        let created_dir = self.pending_dirs.iter().any(|dir| dir.is_dir());
        self.pending_dirs.retain(|dir| !dir.is_dir());
        // A deleted directory loses its watch; forget it so it is registered again once recreated.
        let deleted: Vec<PathBuf> = self
            .watched_dirs
            .iter()
            .filter(|dir| !dir.is_dir())
            .cloned()
            .collect();
        for dir in &deleted {
            self.watched_dirs.remove(dir);
            self.watcher.update(ctx, |watcher, _| {
                std::mem::drop(watcher.unregister_path(dir));
            });
        }
        // Follow missing directories down one level at a time as they are created.
        if had_pending || !deleted.is_empty() {
            self.watch(ctx);
        }
        if !created_dir && !touches(&self.watch_paths, event) {
            return;
        }
        self.watch_paths = watch_paths(&self.key);
        self.watch(ctx);
        // kubectl rewrites a kubeconfig in steps (lock file, write, rename) that can arrive as
        // separate debounced events; refetch only when the files differ from what the last
        // (possibly still running) fetch read.
        if stamp(&self.key) == self.read_stamp {
            return;
        }
        self.fetch(ctx);
    }
}

impl Entity for KubeconfigModel {
    type Event = KubeconfigEvent;
}

impl Drop for KubeconfigModel {
    fn drop(&mut self) {
        if let Some(handle) = self.fetch.take() {
            handle.abort();
        }
    }
}

/// `Ok(None)` when kubectl reports no current context; `Err` when it failed for another reason.
async fn run_kubectl_current_context(
    files: KubeconfigKey,
    path_env: Option<String>,
) -> Result<Option<String>, ()> {
    use command::Stdio;
    use command::r#async::Command;

    let kubeconfig = std::env::join_paths(&files).map_err(|_| ())?;
    let mut cmd = Command::new("kubectl");
    cmd.args(["config", "current-context"])
        .env("KUBECONFIG", kubeconfig)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(path_env) = path_env {
        cmd.env("PATH", path_env);
    }

    let output = cmd.output();
    let timeout = async_io::Timer::after(KUBECTL_TIMEOUT);
    futures::pin_mut!(output);
    let output = match futures::future::select(output, timeout).await {
        futures::future::Either::Left((Ok(output), _)) => output,
        futures::future::Either::Left((Err(err), _)) => {
            log::debug!("KubeconfigModel: failed to run kubectl: {err}");
            return Err(());
        }
        futures::future::Either::Right(_) => {
            log::debug!("KubeconfigModel: kubectl timed out");
            return Err(());
        }
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("current-context is not set") {
            return Ok(None);
        }
        log::debug!("KubeconfigModel: kubectl failed: {}", stderr.trim());
        return Err(());
    }
    let context = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    Ok((!context.is_empty()).then_some(context))
}

#[cfg(test)]
#[path = "kube_context_tests.rs"]
mod tests;
