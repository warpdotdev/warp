use std::path::PathBuf;
use std::sync::Arc;

use ai::agent::action::InsertReviewComment;
use chrono::Local;
use lsp::LspManagerModel;
use repo_metadata::repositories::DetectedRepositories;
use warp_core::ui::appearance::Appearance;
use warp_editor::content::buffer::InitialBufferState;
use warp_editor::render::element::VerticalExpansionBehavior;
use warp_editor::render::model::LineCount;
use warp_server_auth::auth_state::AuthStateProvider;
use warp_util::local_or_remote_path::LocalOrRemotePath;
use warpui::elements::{Empty, MouseStateHandle};
use warpui::platform::WindowStyle;
use warpui::{App, ViewHandle};

use super::*;
use crate::NotebookKeybindings;
use crate::ai::persisted_workspace::PersistedWorkspace;
use crate::ai::request_usage_model::AIRequestUsageModel;
use crate::cloud_object::model::persistence::CloudModel;
use crate::code::editor::view::{CodeEditorRenderOptions, CodeEditorView};
use crate::code::local_code_editor::LocalCodeEditorView;
use crate::code_review::GlobalCodeReviewModel;
use crate::code_review::comments::{
    AttachedReviewComment, AttachedReviewCommentTarget, CommentId, CommentOrigin,
    ImportedCommentDetails, LineDiffContent, PendingImportedReviewComment,
    PendingImportedReviewCommentTarget, attach_pending_imported_comments,
};
use crate::code_review::diff_size_limits::DiffSize;
use crate::code_review::diff_state::{DiffStateModel, FileDiff, GitFileStatus};
use crate::code_review::editor_state::CodeReviewEditorState;
use crate::code_review::git_repo_model::GitRepoModels;
use crate::pane_group::WorkingDirectoriesModel;
use crate::server::server_api::ServerApiProvider;
use crate::server::server_api::team::MockTeamClient;
use crate::server::server_api::workspace::MockWorkspaceClient;
use crate::server::telemetry::context_provider::AppTelemetryContextProvider;
use crate::settings_view::keybindings::KeybindingChangedNotifier;
use crate::terminal::local_shell::LocalShellState;
use crate::test_util::settings::initialize_settings_for_tests;
use crate::vim_registers::VimRegisters;
use crate::workspace::ActiveSession;
use crate::workspace::sync_inputs::SyncedInputState;
use crate::workspaces::user_workspaces::UserWorkspaces;

#[derive(Default)]
struct TestView;

impl warpui::Entity for TestView {
    type Event = ();
}

impl warpui::View for TestView {
    fn render(&self, _: &warpui::AppContext) -> Box<dyn warpui::Element> {
        Empty::new().finish()
    }

    fn ui_name() -> &'static str {
        "TestView"
    }
}

impl warpui::TypedActionView for TestView {
    type Action = ();
}

/// Initialize required singletons for testing
fn initialize_test_app(app: &mut App) {
    initialize_settings_for_tests(app);
    app.add_singleton_model(|_| AuthStateProvider::new_for_test());
    app.add_singleton_model(AppTelemetryContextProvider::new_context_provider);
    app.add_singleton_model(|_| Appearance::mock());
    app.add_singleton_model(|_| SyncedInputState::mock());
    app.add_singleton_model(|_| VimRegisters::new());
    app.add_singleton_model(|_| KeybindingChangedNotifier::mock());
    app.add_singleton_model(|_| DetectedRepositories::default());
    app.add_singleton_model(|_| GitRepoModels::new());
    app.add_singleton_model(|_| LspManagerModel::new());
    app.add_singleton_model(|_| LocalShellState::NotLoaded);
    app.add_singleton_model(PersistedWorkspace::new_for_test);
    app.add_singleton_model(|_| GlobalCodeReviewModel);
    app.add_singleton_model(|ctx| {
        UserWorkspaces::mock(
            Arc::new(MockTeamClient::new()),
            Arc::new(MockWorkspaceClient::new()),
            vec![],
            ctx,
        )
    });

    // Add mocks required by rich text editor (used in the CommentEditor)
    app.add_singleton_model(CloudModel::mock);
    app.add_singleton_model(|_| ActiveSession::default());
    app.add_singleton_model(NotebookKeybindings::new);
    app.add_singleton_model(|_| ServerApiProvider::new_for_test());
    app.add_singleton_model(|ctx| {
        AIRequestUsageModel::new_for_test(ServerApiProvider::as_ref(ctx).get_ai_client(), ctx)
    });
}

/// Creates a LocalCodeEditorView with the given content
fn create_editor_with_content(app: &mut App, content: &str) -> ViewHandle<LocalCodeEditorView> {
    let content = content.to_string();
    let (_, local_editor) = app.add_window(WindowStyle::NotStealFocus, move |ctx| {
        let code_editor_view = ctx.add_typed_action_view(|ctx| {
            CodeEditorView::new(
                None,
                None,
                CodeEditorRenderOptions::new(VerticalExpansionBehavior::GrowToMaxHeight),
                ctx,
            )
        });

        code_editor_view.update(ctx, |editor, ctx| {
            editor.reset(InitialBufferState::plain_text(&content), ctx);
        });

        LocalCodeEditorView::new(code_editor_view, None, false, None, ctx)
    });

    local_editor
}

/// Creates a LocalCodeEditorView with base and current content for diff testing
#[allow(dead_code)]
fn create_editor_with_diff(
    app: &mut App,
    base_content: &str,
    current_content: &str,
) -> ViewHandle<LocalCodeEditorView> {
    let current = current_content.to_string();
    let base = base_content.to_string();
    let (_, local_editor) = app.add_window(WindowStyle::NotStealFocus, move |ctx| {
        let code_editor_view = ctx.add_typed_action_view(|ctx| {
            CodeEditorView::new(
                None,
                None,
                CodeEditorRenderOptions::new(VerticalExpansionBehavior::GrowToMaxHeight),
                ctx,
            )
        });

        code_editor_view.update(ctx, |editor, ctx| {
            editor.reset(InitialBufferState::plain_text(&current), ctx);
            editor.set_base(&base, true, ctx);
        });

        LocalCodeEditorView::new(code_editor_view, None, false, None, ctx)
    });

    local_editor
}

/// Creates an attached review comment with a Line target
fn create_line_comment(
    file_path: impl Into<PathBuf>,
    line_number: usize,
    line_text: &str,
    comment_content: &str,
) -> AttachedReviewComment {
    let line_count = LineCount::from(line_number);
    AttachedReviewComment {
        id: CommentId::new(),
        content: comment_content.to_string(),
        target: AttachedReviewCommentTarget::Line {
            absolute_file_path: LocalOrRemotePath::Local(file_path.into()),
            line: EditorLineLocation::Current {
                line_number: line_count,
                line_range: line_count..LineCount::from(line_number + 1),
            },
            content: LineDiffContent {
                content: format!("+{line_text}"),
                lines_added: LineCount::from(1),
                lines_removed: LineCount::from(0),
            },
        },
        last_update_time: Local::now(),
        base: None,
        head: None,
        outdated: false,
        origin: CommentOrigin::Native,
    }
}

/// Creates an imported (from GitHub) line comment whose stored `content` is the
/// raw unified-diff line, including its one-char marker. `raw_diff_content`
/// should therefore carry the leading `+`/`-`/space (e.g. `" line 2"` for a
/// context line, `"+added"` for an addition).
fn create_imported_line_comment(
    file_path: impl Into<PathBuf>,
    line_number: usize,
    raw_diff_content: &str,
    comment_content: &str,
) -> AttachedReviewComment {
    let line_count = LineCount::from(line_number);
    AttachedReviewComment {
        id: CommentId::new(),
        content: comment_content.to_string(),
        target: AttachedReviewCommentTarget::Line {
            absolute_file_path: LocalOrRemotePath::Local(file_path.into()),
            line: EditorLineLocation::Current {
                line_number: line_count,
                line_range: line_count..LineCount::from(line_number + 1),
            },
            content: LineDiffContent {
                content: raw_diff_content.to_string(),
                lines_added: LineCount::from(0),
                lines_removed: LineCount::from(0),
            },
        },
        last_update_time: Local::now(),
        base: None,
        head: None,
        outdated: false,
        origin: CommentOrigin::ImportedFromGitHub(ImportedCommentDetails {
            author: "reviewer".to_string(),
            github_comment_id: "1".to_string(),
            github_parent_id: None,
            html_url: None,
        }),
    }
}

/// Creates an attached review comment with a File target
fn create_file_comment(
    file_path: impl Into<PathBuf>,
    comment_content: &str,
) -> AttachedReviewComment {
    AttachedReviewComment {
        id: CommentId::new(),
        content: comment_content.to_string(),
        target: AttachedReviewCommentTarget::File {
            absolute_file_path: LocalOrRemotePath::Local(file_path.into()),
        },
        last_update_time: Local::now(),
        base: None,
        head: None,
        outdated: false,
        origin: CommentOrigin::Native,
    }
}

/// Creates an attached review comment with a General target
fn create_general_comment(comment_content: &str) -> AttachedReviewComment {
    AttachedReviewComment {
        id: CommentId::new(),
        content: comment_content.to_string(),
        target: AttachedReviewCommentTarget::General,
        last_update_time: Local::now(),
        base: None,
        head: None,
        outdated: false,
        origin: CommentOrigin::Native,
    }
}

fn make_pending_comment(
    id: &str,
    author: &str,
    body: &str,
    parent_id: Option<&str>,
    timestamp: &str,
    target: PendingImportedReviewCommentTarget,
) -> PendingImportedReviewComment {
    let mut pending = PendingImportedReviewComment::try_from(InsertReviewComment {
        comment_id: id.to_string(),
        author: author.to_string(),
        comment_body: body.to_string(),
        parent_comment_id: parent_id.map(|s| s.to_string()),
        last_modified_timestamp: timestamp.to_string(),
        comment_location: None,
        html_url: None,
    })
    .expect("valid pending import conversion");

    // Override the location target since we intentionally use `comment_location: None` above.
    pending.target = target;

    pending
}

use crate::view_components::action_button::{ActionButton, NakedTheme};

/// Test context that holds all common test state
struct TestContext {
    repo_path: PathBuf,
    repo_location: LocalOrRemotePath,
    #[allow(dead_code)]
    window_id: warpui::WindowId,
    state: LoadedState,
    code_review_view: ViewHandle<CodeReviewView>,
}

impl TestContext {
    /// Initialize common test state with a single file editor
    fn new(app: &mut App, file_path: impl Into<String>, editor_content: &str) -> Self {
        initialize_test_app(app);

        let editor = create_editor_with_content(app, editor_content);
        let repo_path = PathBuf::from("/repo");

        let (window_id, _) = app.add_window(WindowStyle::NotStealFocus, |_| TestView);
        let state =
            create_loaded_state_with_editors(app, window_id, vec![(file_path.into(), editor)]);

        let diff_state_model = app.add_model(DiffStateModel::new_for_test);

        let working_directories_model = app.add_model(|_| WorkingDirectoriesModel::new());
        let repo_key = LocalOrRemotePath::Local(repo_path.clone());
        let code_review_comment_batch =
            working_directories_model.update(app, |working_directories, ctx| {
                working_directories.get_or_create_code_review_comments(&repo_key, ctx)
            });

        let code_review_view = app.add_view(window_id, |ctx| {
            CodeReviewView::new(
                Some(repo_key.clone()),
                diff_state_model,
                code_review_comment_batch,
                None,
                ctx,
            )
        });

        Self {
            repo_path: repo_path.clone(),
            repo_location: LocalOrRemotePath::Local(repo_path),
            window_id,
            state,
            code_review_view,
        }
    }
}

/// Creates a minimal LoadedState with file states containing editors.
/// Must be called within an App context.
fn create_loaded_state_with_editors(
    app: &mut App,
    window_id: warpui::WindowId,
    file_editors: Vec<(String, ViewHandle<LocalCodeEditorView>)>,
) -> LoadedState {
    let file_states = file_editors
        .into_iter()
        .map(|(file_path, editor)| {
            let chevron_button = app.add_view(window_id, |_| ActionButton::new("", NakedTheme));
            let open_in_tab_button = app.add_view(window_id, |_| ActionButton::new("", NakedTheme));
            let discard_button = app.add_view(window_id, |_| ActionButton::new("", NakedTheme));
            let add_context_button = app.add_view(window_id, |_| ActionButton::new("", NakedTheme));
            let copy_path_button = app.add_view(window_id, |_| ActionButton::new("", NakedTheme));

            let state = FileState {
                file_diff: FileDiff {
                    file_path: file_path.clone(),
                    status: GitFileStatus::Modified,
                    hunks: Arc::new(vec![]),
                    is_binary: false,
                    is_autogenerated: false,
                    max_line_number: 0,
                    has_hidden_bidi_chars: false,
                    size: DiffSize::Normal,
                },
                editor_state: Some(CodeReviewEditorState::new_loaded(editor)),
                is_expanded: true,
                sidebar_mouse_state: MouseStateHandle::default(),
                header_mouse_state: MouseStateHandle::default(),
                chevron_button,
                open_in_tab_button,
                discard_button,
                add_context_button,
                copy_path_button,
            };
            (file_path, state)
        })
        .collect();

    LoadedState {
        file_states,
        total_additions: 0,
        total_deletions: 0,
        files_changed: 0,
    }
}

#[test]
fn test_relocate_comments_empty_input() {
    App::test((), |mut app| async move {
        let ctx = TestContext::new(&mut app, "test.txt", "line 1\nline 2\nline 3");

        ctx.code_review_view.update(&mut app, |_view, view_ctx| {
            let RelocateCommentsResult {
                comments: relocated,
                fallback_count: fallbacks,
            } = CodeReviewView::relocate_comments(vec![], &ctx.state, &ctx.repo_location, view_ctx);

            assert!(
                relocated.is_empty(),
                "Empty input should return empty output"
            );
            assert_eq!(fallbacks, 0, "Empty input should have no fallbacks");
        });
    });
}

#[test]
fn test_relocate_comments_general_comment_passes_through() {
    App::test((), |mut app| async move {
        let ctx = TestContext::new(&mut app, "test.txt", "line 1\nline 2\nline 3");

        let general_comment = create_general_comment("This is a general comment");
        let original_id = general_comment.id;

        ctx.code_review_view.update(&mut app, |_view, view_ctx| {
            let RelocateCommentsResult {
                comments: relocated,
                fallback_count: fallbacks,
            } = CodeReviewView::relocate_comments(
                vec![general_comment],
                &ctx.state,
                &ctx.repo_location,
                view_ctx,
            );

            assert_eq!(relocated.len(), 1, "Should return the comment");
            assert_eq!(relocated[0].id, original_id, "Should preserve comment ID");
            assert!(
                matches!(relocated[0].target, AttachedReviewCommentTarget::General),
                "General comment should remain General"
            );
            assert_eq!(
                fallbacks, 0,
                "General comments should not count as fallbacks"
            );
        });
    });
}

#[test]
fn test_relocate_comments_file_comment_passes_through() {
    App::test((), |mut app| async move {
        let file_path = "test.txt";
        let ctx = TestContext::new(&mut app, file_path, "line 1\nline 2\nline 3");

        let file_comment =
            create_file_comment(ctx.repo_path.join(file_path), "This is a file comment");
        let original_id = file_comment.id;

        ctx.code_review_view.update(&mut app, |_view, view_ctx| {
            let RelocateCommentsResult {
                comments: relocated,
                fallback_count: fallbacks,
            } = CodeReviewView::relocate_comments(
                vec![file_comment],
                &ctx.state,
                &ctx.repo_location,
                view_ctx,
            );

            assert_eq!(relocated.len(), 1, "Should return the comment");
            assert_eq!(relocated[0].id, original_id, "Should preserve comment ID");
            assert!(
                matches!(
                    relocated[0].target,
                    AttachedReviewCommentTarget::File { .. }
                ),
                "File comment should remain File"
            );
            assert_eq!(fallbacks, 0, "File comments should not count as fallbacks");
        });
    });
}

#[test]
fn test_relocate_comments_line_comment_no_matching_editor_marked_outdated() {
    App::test((), |mut app| async move {
        // Editor is for "test.txt" but comment is for "other.txt"
        let ctx = TestContext::new(&mut app, "test.txt", "line 1\nline 2\nline 3");

        let line_comment =
            create_line_comment("/repo/other.txt", 1, "line 1", "Comment on other file");
        let original_id = line_comment.id;

        ctx.code_review_view.update(&mut app, |_view, view_ctx| {
            let RelocateCommentsResult {
                comments: relocated,
                fallback_count: fallbacks,
            } = CodeReviewView::relocate_comments(
                vec![line_comment],
                &ctx.state,
                &ctx.repo_location,
                view_ctx,
            );

            assert_eq!(
                relocated.len(),
                1,
                "Comment with no matching editor should be kept but marked outdated"
            );
            assert_eq!(relocated[0].id, original_id, "Should preserve comment ID");
            assert!(
                relocated[0].outdated,
                "Comment should be marked as outdated"
            );
            assert_eq!(
                fallbacks, 0,
                "Outdated comments should not count as fallbacks"
            );
        });
    });
}

#[test]
fn test_relocate_comments_multiple_comment_types() {
    App::test((), |mut app| async move {
        let file_path = "test.txt";
        let ctx = TestContext::new(&mut app, file_path, "line 1\nline 2\nline 3");

        let general_comment = create_general_comment("General comment");
        let file_comment = create_file_comment(ctx.repo_path.join(file_path), "File comment");
        let line_comment = create_line_comment("/repo/test.txt", 1, "line 1", "Line comment");

        let general_id = general_comment.id;
        let file_id = file_comment.id;
        let line_id = line_comment.id;

        ctx.code_review_view.update(&mut app, |_view, view_ctx| {
            let comments = vec![general_comment, file_comment, line_comment];
            let RelocateCommentsResult {
                comments: relocated,
                fallback_count: _,
            } = CodeReviewView::relocate_comments(
                comments,
                &ctx.state,
                &ctx.repo_location,
                view_ctx,
            );

            assert_eq!(
                relocated.len(),
                3,
                "Should return all comments (general, file, and line)"
            );

            // Find each comment by ID
            let relocated_general = relocated.iter().find(|c| c.id == general_id).unwrap();
            let relocated_file = relocated.iter().find(|c| c.id == file_id).unwrap();
            let relocated_line = relocated.iter().find(|c| c.id == line_id).unwrap();

            assert!(matches!(
                relocated_general.target,
                AttachedReviewCommentTarget::General
            ));
            assert!(matches!(
                relocated_file.target,
                AttachedReviewCommentTarget::File { .. }
            ));
            assert!(matches!(
                relocated_line.target,
                AttachedReviewCommentTarget::Line { .. }
            ));
        });
    });
}

#[test]
fn test_relocate_comments_line_comment_with_absolute_path() {
    App::test((), |mut app| async move {
        let ctx = TestContext::new(&mut app, "test.txt", "line 1\nline 2\nline 3");

        // Comment with absolute path matching the editor's file
        let line_comment = create_line_comment("/repo/test.txt", 1, "line 1", "Line comment");
        let original_id = line_comment.id;

        ctx.code_review_view.update(&mut app, |_view, view_ctx| {
            let RelocateCommentsResult {
                comments: relocated,
                fallback_count: _,
            } = CodeReviewView::relocate_comments(
                vec![line_comment],
                &ctx.state,
                &ctx.repo_location,
                view_ctx,
            );

            assert_eq!(
                relocated.len(),
                1,
                "Comment with absolute path should be relocated"
            );
            assert_eq!(relocated[0].id, original_id, "Should preserve comment ID");
            assert!(
                matches!(
                    relocated[0].target,
                    AttachedReviewCommentTarget::Line { .. }
                ),
                "Line comment should remain Line"
            );
        });
    });
}

#[test]
fn test_attach_pending_imported_comment_formats_body_and_uses_absolute_path() {
    let repo_path = PathBuf::from("/repo");

    let pending = make_pending_comment(
        "1",
        "alice",
        "Hello world",
        None,
        "2024-01-01T00:00:00Z",
        PendingImportedReviewCommentTarget::Line {
            relative_file_path: PathBuf::from("test.txt"),
            line: EditorLineLocation::Current {
                line_number: LineCount::from(1),
                line_range: LineCount::from(1)..LineCount::from(2),
            },
            diff_content: LineDiffContent {
                content: "+line 1".to_string(),
                lines_added: LineCount::from(1),
                lines_removed: LineCount::from(0),
            },
        },
    );

    let repo_location = LocalOrRemotePath::Local(repo_path.clone());
    let attached = attach_pending_imported_comments(vec![pending], &repo_location);

    assert_eq!(attached.len(), 1);
    assert_eq!(attached[0].content, "**@alice**:\nHello world");

    match &attached[0].target {
        AttachedReviewCommentTarget::Line {
            absolute_file_path, ..
        } => {
            assert_eq!(
                *absolute_file_path,
                LocalOrRemotePath::Local(repo_path.join("test.txt")),
            );
        }
        _ => panic!("expected line comment target"),
    }

    match &attached[0].origin {
        CommentOrigin::ImportedFromGitHub(details) => {
            assert_eq!(details.author, "alice");
            assert_eq!(details.github_comment_id, "1");
            assert!(details.github_parent_id.is_none());
        }
        _ => panic!("expected imported origin"),
    }
}

#[test]
fn test_attach_pending_imported_thread_flattens_depth_first_sorted_by_timestamp() {
    let repo_path = PathBuf::from("/repo");

    let root = make_pending_comment(
        "1",
        "alice",
        "Root",
        None,
        "2024-01-01T00:00:00Z",
        PendingImportedReviewCommentTarget::Line {
            relative_file_path: PathBuf::from("test.txt"),
            line: EditorLineLocation::Current {
                line_number: LineCount::from(1),
                line_range: LineCount::from(1)..LineCount::from(2),
            },
            diff_content: LineDiffContent {
                content: "+line 1".to_string(),
                lines_added: LineCount::from(1),
                lines_removed: LineCount::from(0),
            },
        },
    );

    // Earlier reply to the root.
    let reply_early = make_pending_comment(
        "4",
        "dana",
        "Reply early",
        Some("1"),
        "2024-01-01T00:30:00Z",
        PendingImportedReviewCommentTarget::General,
    );

    // Later reply to the root.
    let reply_late = make_pending_comment(
        "2",
        "bob",
        "Reply later",
        Some("1"),
        "2024-01-01T01:00:00Z",
        PendingImportedReviewCommentTarget::General,
    );

    // Reply to the later reply.
    let reply_nested = make_pending_comment(
        "3",
        "charlie",
        "Nested reply",
        Some("2"),
        "2024-01-01T02:00:00Z",
        PendingImportedReviewCommentTarget::General,
    );

    let latest_timestamp = reply_nested.last_update_time;

    let repo_location = LocalOrRemotePath::Local(repo_path.clone());
    let attached = attach_pending_imported_comments(
        vec![reply_late, root, reply_nested, reply_early],
        &repo_location,
    );

    assert_eq!(attached.len(), 1);
    assert_eq!(
        attached[0].content,
        "**@alice**:\nRoot\n---\n**@dana**:\nReply early\n---\n**@bob**:\nReply later\n---\n**@charlie**:\nNested reply"
    );
    assert_eq!(attached[0].last_update_time, latest_timestamp);

    match &attached[0].target {
        AttachedReviewCommentTarget::Line {
            absolute_file_path, ..
        } => {
            assert_eq!(
                *absolute_file_path,
                LocalOrRemotePath::Local(repo_path.join("test.txt")),
            );
        }
        _ => panic!("expected root line target to be preserved"),
    }
}

#[test]
fn test_relocate_comments_file_comment_no_matching_editor_marked_outdated() {
    App::test((), |mut app| async move {
        // Editor is for "test.txt" but comment is for "other.txt"
        let ctx = TestContext::new(&mut app, "test.txt", "line 1\nline 2\nline 3");

        let file_comment = create_file_comment("/repo/other.txt", "Comment on other file");
        let original_id = file_comment.id;

        ctx.code_review_view.update(&mut app, |_view, view_ctx| {
            let RelocateCommentsResult {
                comments: relocated,
                fallback_count: fallbacks,
            } = CodeReviewView::relocate_comments(
                vec![file_comment],
                &ctx.state,
                &ctx.repo_location,
                view_ctx,
            );

            assert_eq!(
                relocated.len(),
                1,
                "File comment with no matching editor should be kept but marked outdated"
            );
            assert_eq!(relocated[0].id, original_id, "Should preserve comment ID");
            assert!(
                relocated[0].outdated,
                "Comment should be marked as outdated"
            );
            assert_eq!(
                fallbacks, 0,
                "Outdated file comments should not count as fallbacks"
            );
        });
    });
}

#[test]
fn test_relocate_comments_line_removed_marked_outdated() {
    App::test((), |mut app| async move {
        // Editor has "line 1\nline 3" (line 2 was removed)
        // Comment was attached to "line 2" which no longer exists
        let ctx = TestContext::new(&mut app, "test.txt", "line 1\nline 3");

        // Create a comment that was attached to "line 2" at line index 1
        let line_comment =
            create_line_comment("/repo/test.txt", 1, "line 2", "Comment on removed line");
        let original_id = line_comment.id;

        ctx.code_review_view.update(&mut app, |_view, view_ctx| {
            let RelocateCommentsResult {
                comments: relocated,
                fallback_count: fallbacks,
            } = CodeReviewView::relocate_comments(
                vec![line_comment],
                &ctx.state,
                &ctx.repo_location,
                view_ctx,
            );

            assert_eq!(
                relocated.len(),
                1,
                "Comment should be kept even when line content is removed"
            );
            assert_eq!(relocated[0].id, original_id, "Should preserve comment ID");
            assert!(
                relocated[0].outdated,
                "Comment should be marked as outdated when line content cannot be found"
            );
            assert_eq!(
                fallbacks, 1,
                "Should count as a fallback when line content cannot be matched"
            );
        });
    });
}

/// Regression test for the reported bug: an imported GitHub PR comment placed on
/// a **context** (unchanged) diff line must NOT be marked `outdated` when the
/// line still exists verbatim in the editor.
///
/// Imported context diff lines are stored with the unified-diff leading-space
/// marker (`" line 2"`). Before the fix, `original_text()` (which strips only
/// `+`/`-`) was used for matching, so `" line 2"` never matched the editor's
/// `"line 2"` and the comment fell back to outdated. The fix routes imported
/// comments through `imported_original_text()`, which also strips the space.
#[test]
fn test_imported_context_line_comment_relocates_and_not_outdated() {
    App::test((), |mut app| async move {
        let ctx = TestContext::new(&mut app, "test.txt", "line 1\nline 2\nline 3");

        // Imported comment on line 2 as a CONTEXT line (leading-space marker).
        let comment = create_imported_line_comment(
            "/repo/test.txt",
            1,
            " line 2",
            "Comment on an unchanged (context) line",
        );

        ctx.code_review_view.update(&mut app, |_view, view_ctx| {
            let RelocateCommentsResult {
                comments: relocated,
                fallback_count: fallbacks,
            } = CodeReviewView::relocate_comments(
                vec![comment],
                &ctx.state,
                &ctx.repo_location,
                view_ctx,
            );

            assert_eq!(relocated.len(), 1, "Comment should be relocated");
            assert!(
                !relocated[0].outdated,
                "Imported context-line comment should NOT be outdated when the line still exists"
            );
            assert_eq!(
                fallbacks, 0,
                "Should have no fallbacks when content matches"
            );
        });
    });
}

/// An imported context-line comment whose line genuinely no longer exists must
/// still fall back to `outdated` — the fix must not defeat real outdated detection.
#[test]
fn test_imported_context_line_comment_removed_marked_outdated() {
    App::test((), |mut app| async move {
        let ctx = TestContext::new(&mut app, "test.txt", "line 1\nline 3");

        // Imported context comment on a line (" old line 2") that no longer exists.
        let comment = create_imported_line_comment(
            "/repo/test.txt",
            1,
            " old line 2",
            "Comment on a since-removed context line",
        );

        ctx.code_review_view.update(&mut app, |_view, view_ctx| {
            let RelocateCommentsResult {
                comments: relocated,
                fallback_count: fallbacks,
            } = CodeReviewView::relocate_comments(
                vec![comment],
                &ctx.state,
                &ctx.repo_location,
                view_ctx,
            );

            assert_eq!(relocated.len(), 1, "Comment should be kept");
            assert!(
                relocated[0].outdated,
                "Imported comment should be outdated when its line no longer exists"
            );
            assert_eq!(
                fallbacks, 1,
                "Should count as a fallback when content is gone"
            );
        });
    });
}

/// Guards against a regression from the fix: a NATIVE comment whose content is a
/// genuinely indented source line (leading whitespace is significant, not a diff
/// marker) must keep using `original_text()` and still match / not be outdated.
#[test]
fn test_native_indented_context_comment_not_outdated() {
    App::test((), |mut app| async move {
        let ctx = TestContext::new(&mut app, "test.txt", "fn f() {\n    let x = 1;\n}");

        // Native comment on the indented line; content is the raw line (no marker).
        let line_count = LineCount::from(1);
        let comment = AttachedReviewComment {
            id: CommentId::new(),
            content: "Comment on an indented native line".to_string(),
            target: AttachedReviewCommentTarget::Line {
                absolute_file_path: LocalOrRemotePath::Local(PathBuf::from("/repo/test.txt")),
                line: EditorLineLocation::Current {
                    line_number: line_count,
                    line_range: line_count..LineCount::from(2),
                },
                content: LineDiffContent {
                    content: "    let x = 1;".to_string(),
                    lines_added: LineCount::from(0),
                    lines_removed: LineCount::from(0),
                },
            },
            last_update_time: Local::now(),
            base: None,
            head: None,
            outdated: false,
            origin: CommentOrigin::Native,
        };

        ctx.code_review_view.update(&mut app, |_view, view_ctx| {
            let RelocateCommentsResult {
                comments: relocated,
                fallback_count: fallbacks,
            } = CodeReviewView::relocate_comments(
                vec![comment],
                &ctx.state,
                &ctx.repo_location,
                view_ctx,
            );

            assert_eq!(relocated.len(), 1, "Comment should be relocated");
            assert!(
                !relocated[0].outdated,
                "Native indented-line comment should NOT be outdated (leading whitespace is significant)"
            );
            assert_eq!(fallbacks, 0, "Should have no fallbacks for native indented match");
        });
    });
}

#[test]
fn test_setup_dropdown_with_branches_includes_all_items() {
    App::test((), |mut app| async move {
        let ctx = TestContext::new(&mut app, "test.txt", "line 1\nline 2\nline 3");

        // Populate branches and compute targets via the selector's build method.
        let target_count = ctx.code_review_view.update(&mut app, |view, view_ctx| {
            if let Some(repo) = view.active_repo.as_mut() {
                repo.available_branches = vec![
                    BranchEntry {
                        name: "main".to_string(),
                        is_main: true,
                    },
                    BranchEntry {
                        name: "feature-1".to_string(),
                        is_main: false,
                    },
                    BranchEntry {
                        name: "feature-2".to_string(),
                        is_main: false,
                    },
                ];
            }
            view.build_diff_targets(view_ctx).len()
        });

        // Verify the selector surfaces all expected items:
        // 1. "Uncommitted changes" (always first)
        // 2. "main" (main branch)
        // 3. "feature-1"
        // 4. "feature-2"
        assert_eq!(
            target_count, 4,
            "Diff selector should have 4 targets: Uncommitted changes + main + 2 feature branches"
        );
    });
}

#[test]
fn test_setup_dropdown_without_branches_only_has_uncommitted_changes() {
    App::test((), |mut app| async move {
        let ctx = TestContext::new(&mut app, "test.txt", "line 1\nline 2\nline 3");

        // Ensure branches are empty (simulates the bug state) and count targets.
        let target_count = ctx.code_review_view.update(&mut app, |view, view_ctx| {
            if let Some(repo) = view.active_repo.as_mut() {
                repo.available_branches = vec![];
            }
            view.build_diff_targets(view_ctx).len()
        });

        assert_eq!(
            target_count, 1,
            "Diff selector should only have 'Uncommitted changes' when no branches are available"
        );
    });
}

#[test]
fn test_duplicate_single_file_discard_confirmation_is_ignored() {
    App::test((), |mut app| async move {
        let ctx = TestContext::new(&mut app, "test.txt", "line 1\nline 2\nline 3");

        ctx.code_review_view.update(&mut app, |view, view_ctx| {
            view.discard_dialog_state.operation_type = DiscardOperationType::FileUncommittedChanges;
            view.discard_dialog_state.show_discard_confirm_dialog = false;
            view.discard_dialog_state.discard_file_paths.clear();

            view.handle_action(&CodeReviewAction::ConfirmDiscardFile, view_ctx);

            assert!(!view.discard_dialog_state.show_discard_confirm_dialog);
            assert!(view.discard_dialog_state.discard_file_paths.is_empty());
        });
    });
}

#[test]
fn test_on_close_then_on_open_reinitializes_repo_state() {
    App::test((), |mut app| async move {
        let ctx = TestContext::new(&mut app, "test.txt", "line 1\nline 2\nline 3");
        let repo_path = ctx.repo_path.clone();

        // Populate branches to simulate a working state
        let target_count_before = ctx.code_review_view.update(&mut app, |view, view_ctx| {
            if let Some(repo) = view.active_repo.as_mut() {
                repo.available_branches = vec![
                    BranchEntry {
                        name: "main".to_string(),
                        is_main: true,
                    },
                    BranchEntry {
                        name: "feature-1".to_string(),
                        is_main: false,
                    },
                ];
            }
            view.build_diff_targets(view_ctx).len()
        });
        assert_eq!(target_count_before, 3, "Should have 3 targets before close");

        // Close the view
        ctx.code_review_view.update(&mut app, |view, view_ctx| {
            view.on_close(view_ctx);
            assert!(!view.is_open, "View should be closed after on_close");
        });

        // Re-open the view
        ctx.code_review_view.update(&mut app, |view, view_ctx| {
            view.on_open(view_ctx);

            assert!(view.is_open, "View should be open after on_open");
            assert_eq!(
                view.repo_path().and_then(LocalOrRemotePath::to_local_path),
                Some(repo_path.as_path()),
                "Repo path should be preserved after on_open (set at construction)"
            );
        });
    });
}

#[test]
fn test_handle_edit_comment_scrolls_with_buffer() {
    App::test((), |mut app| async move {
        let content = (0..100)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let ctx = TestContext::new(&mut app, "test.txt", &content);

        // Create a line comment targeting this file
        let line_comment = create_line_comment("/repo/test.txt", 5, "line 5", "Review comment");
        let comment_id = line_comment.id;

        ctx.code_review_view.update(&mut app, |view, view_ctx| {
            // Inject the loaded state into the view's active repo
            if let Some(repo) = view.active_repo.as_mut() {
                repo.state = CodeReviewViewState::Loaded(ctx.state);
            }

            // Add the comment to the active comment model so get_comment_by_id can find it
            if let Some(model) = view.active_comment_model.clone() {
                model.update(view_ctx, |batch, ctx| {
                    batch.upsert_comment(line_comment, ctx);
                });
            }

            // Record scroll offset before the edit-comment scroll
            let offset_before = view.viewported_list_state.get_scroll_offset();

            // Call handle_edit_comment — should call scroll_to_line with COMMENT_EDITOR_SCROLL_BUFFER
            view.handle_edit_comment(&comment_id, view_ctx);

            // handle_edit_comment scrolls to the comment line. The scroll offset should
            // include COMMENT_EDITOR_SCROLL_BUFFER (200px) to account for the comment
            // editor that opens below the line.
            // Before the buffer fix, scroll_to_line passed buffer=0.0, so the offset
            // would be smaller. After the fix, it passes COMMENT_EDITOR_SCROLL_BUFFER.
            let offset_after = view.viewported_list_state.get_scroll_offset();
            let scroll_delta = offset_after - offset_before;

            // The scroll delta should include the COMMENT_EDITOR_SCROLL_BUFFER.
            // Without the buffer fix, scroll_delta would be smaller by 200px.
            assert!(
                scroll_delta >= Pixels::new(COMMENT_EDITOR_SCROLL_BUFFER),
                "Scroll delta ({scroll_delta:?}) should be >= COMMENT_EDITOR_SCROLL_BUFFER ({COMMENT_EDITOR_SCROLL_BUFFER}px) to account for the comment editor"
            );
        });
    });
}

/// Builds a `CodeReviewView` under `repo_key`, installs `initial_state` as
/// its loaded state, and forces its diff-state model to `Loaded` so
/// `invalidate_all` can be called directly in tests.
fn setup_invalidate_all_test_view(
    app: &mut App,
    window_id: warpui::WindowId,
    repo_key: LocalOrRemotePath,
    initial_state: LoadedState,
) -> ViewHandle<CodeReviewView> {
    app.add_singleton_model(warp_files::FileModel::new);
    app.add_singleton_model(GlobalBufferModel::new);

    let diff_state_model = app.add_model(DiffStateModel::new_for_test);
    let working_directories_model = app.add_model(|_| WorkingDirectoriesModel::new());
    let code_review_comment_batch =
        working_directories_model.update(app, |working_directories, ctx| {
            working_directories.get_or_create_code_review_comments(&repo_key, ctx)
        });

    let code_review_view = app.add_view(window_id, |ctx| {
        CodeReviewView::new(
            Some(repo_key.clone()),
            diff_state_model,
            code_review_comment_batch,
            None,
            ctx,
        )
    });

    code_review_view.update(app, |view, ctx| {
        if let Some(repo) = view.active_repo.as_mut() {
            repo.state = CodeReviewViewState::Loaded(initial_state);
        }

        let diff_state_model = view.diff_state_model().clone();
        diff_state_model.update(ctx, |wrapper, model_ctx| {
            if let DiffStateModel::Local(local) = wrapper {
                local.update(model_ctx, |model, _| model.set_loaded_for_test());
            }
        });
    });

    code_review_view
}

/// Builds a single-file `LoadedState` for a file with (or without) an
/// editor, so tests can construct the "editor representation doesn't match
/// the file" cases that a plain `create_loaded_state_with_editors` call
/// can't express.
fn single_file_loaded_state(
    app: &mut App,
    window_id: warpui::WindowId,
    file_path: &str,
    is_binary: bool,
    editor: Option<ViewHandle<LocalCodeEditorView>>,
) -> LoadedState {
    let chevron_button = app.add_view(window_id, |_| ActionButton::new("", NakedTheme));
    let open_in_tab_button = app.add_view(window_id, |_| ActionButton::new("", NakedTheme));
    let discard_button = app.add_view(window_id, |_| ActionButton::new("", NakedTheme));
    let add_context_button = app.add_view(window_id, |_| ActionButton::new("", NakedTheme));
    let copy_path_button = app.add_view(window_id, |_| ActionButton::new("", NakedTheme));

    let state = FileState {
        file_diff: FileDiff {
            file_path: file_path.to_string(),
            status: GitFileStatus::Modified,
            hunks: Arc::new(vec![]),
            is_binary,
            is_autogenerated: false,
            max_line_number: 0,
            has_hidden_bidi_chars: false,
            size: DiffSize::Normal,
        },
        editor_state: editor.map(CodeReviewEditorState::new_loaded),
        is_expanded: true,
        sidebar_mouse_state: MouseStateHandle::default(),
        header_mouse_state: MouseStateHandle::default(),
        chevron_button,
        open_in_tab_button,
        discard_button,
        add_context_button,
        copy_path_button,
    };

    LoadedState {
        file_states: [(file_path.to_string(), state)].into_iter().collect(),
        total_additions: 0,
        total_deletions: 0,
        files_changed: 1,
    }
}

fn modified_file_diff_and_content(file_path: &str, content_at_head: &str) -> FileDiffAndContent {
    FileDiffAndContent {
        file_diff: FileDiff {
            file_path: file_path.to_string(),
            status: GitFileStatus::Modified,
            hunks: Arc::new(vec![]),
            is_binary: false,
            is_autogenerated: false,
            max_line_number: content_at_head.lines().count(),
            has_hidden_bidi_chars: false,
            size: DiffSize::Normal,
        },
        content_at_head: Some(content_at_head.to_string()),
    }
}

#[test]
fn invalidate_all_reuses_unchanged_file_editor_and_drops_removed_file() {
    App::test((), |mut app| async move {
        initialize_test_app(&mut app);

        let editor_unchanged = create_editor_with_content(&mut app, "line 1\nline 2\nline 3");
        let editor_to_remove = create_editor_with_content(&mut app, "goodbye");
        let unchanged_editor_id = editor_unchanged.id();

        let repo_key = LocalOrRemotePath::Local(PathBuf::from("/repo"));
        let (window_id, _) = app.add_window(WindowStyle::NotStealFocus, |_| TestView);
        let initial_state = create_loaded_state_with_editors(
            &mut app,
            window_id,
            vec![
                ("unchanged.txt".to_string(), editor_unchanged),
                ("removed.txt".to_string(), editor_to_remove),
            ],
        );

        let code_review_view =
            setup_invalidate_all_test_view(&mut app, window_id, repo_key, initial_state);

        // Recompute the diff: "unchanged.txt" keeps the same Modified status
        // and content; "removed.txt" is no longer part of the diff at all.
        let diff_data = GitDiffWithBaseContent {
            files: vec![modified_file_diff_and_content(
                "unchanged.txt",
                "line 1\nline 2\nline 3",
            )],
            total_additions: 0,
            total_deletions: 0,
            files_changed: 1,
        };

        code_review_view.update(&mut app, |view, view_ctx| {
            view.invalidate_all(Some(&diff_data), None, view_ctx);

            let CodeReviewViewState::Loaded(loaded) = view.state() else {
                panic!("expected Loaded state after invalidate_all");
            };

            assert_eq!(
                loaded.file_states.len(),
                1,
                "removed.txt should no longer be present after invalidate_all"
            );

            let reused_state = loaded
                .file_states
                .get("unchanged.txt")
                .expect("unchanged.txt should still be present");
            let reused_editor_id = reused_state
                .editor_state
                .as_ref()
                .expect("unchanged.txt should still have an editor")
                .editor()
                .id();

            assert_eq!(
                reused_editor_id, unchanged_editor_id,
                "unchanged.txt's editor should be REUSED (same ViewHandle id), not recreated"
            );

            assert!(
                !loaded.file_states.contains_key("removed.txt"),
                "removed.txt should be dropped from the loaded state"
            );
        });
    });
}

/// A reused file's diff base must be refreshed to the new `content_at_head`,
/// not left pointing at the stale base from before the recomputation.
#[test]
fn invalidate_all_refreshes_diff_base_for_reused_text_file() {
    App::test((), |mut app| async move {
        initialize_test_app(&mut app);

        let old_base = "line1\nline2\nline3\n";
        let editor = create_editor_with_diff(&mut app, old_base, old_base);

        let repo_key = LocalOrRemotePath::Local(PathBuf::from("/repo"));
        let (window_id, _) = app.add_window(WindowStyle::NotStealFocus, |_| TestView);
        let initial_state = create_loaded_state_with_editors(
            &mut app,
            window_id,
            vec![("changed.txt".to_string(), editor.clone())],
        );

        let code_review_view =
            setup_invalidate_all_test_view(&mut app, window_id, repo_key, initial_state);

        let new_base = "line1\nCHANGED\nline3\n";
        let diff_data = GitDiffWithBaseContent {
            files: vec![modified_file_diff_and_content("changed.txt", new_base)],
            total_additions: 0,
            total_deletions: 0,
            files_changed: 1,
        };

        code_review_view.update(&mut app, |view, ctx| {
            view.invalidate_all(Some(&diff_data), None, ctx);
        });

        code_review_view.update(&mut app, |_view, ctx| {
            let code_editor_view = editor.as_ref(ctx).editor().clone();
            let diff_model = code_editor_view
                .as_ref(ctx)
                .model
                .as_ref(ctx)
                .diff()
                .clone();
            let base = diff_model
                .as_ref(ctx)
                .base()
                .map(|base| base.as_str().to_string());

            assert_eq!(
                base.as_deref(),
                Some(new_base),
                "reused editor's diff base should be refreshed to the new content_at_head"
            );
        });
    });
}

/// A file that was previously binary/unrenderable and becomes renderable
/// (non-binary, with base content) must get a fresh editor built for it, not
/// be reused with its old `editor_state: None` representation.
#[test]
fn invalidate_all_builds_editor_when_reused_file_becomes_renderable() {
    App::test((), |mut app| async move {
        initialize_test_app(&mut app);

        let repo_key = LocalOrRemotePath::Local(PathBuf::from("/repo"));
        let (window_id, _) = app.add_window(WindowStyle::NotStealFocus, |_| TestView);
        let initial_state = single_file_loaded_state(
            &mut app,
            window_id,
            "becomes_text.txt",
            true, // previously binary: no editor
            None,
        );

        let code_review_view =
            setup_invalidate_all_test_view(&mut app, window_id, repo_key, initial_state);

        let diff_data = GitDiffWithBaseContent {
            files: vec![modified_file_diff_and_content(
                "becomes_text.txt",
                "now renderable\n",
            )],
            total_additions: 0,
            total_deletions: 0,
            files_changed: 1,
        };

        code_review_view.update(&mut app, |view, ctx| {
            view.invalidate_all(Some(&diff_data), None, ctx);

            let CodeReviewViewState::Loaded(loaded) = view.state() else {
                panic!("expected Loaded state after invalidate_all");
            };
            let state = loaded
                .file_states
                .get("becomes_text.txt")
                .expect("file should still be present");

            assert!(
                state.editor_state.is_some(),
                "a file that became renderable should get a freshly built editor, \
                 not stay reused with editor_state: None"
            );
        });
    });
}

/// A file with an existing editor that becomes binary must have that editor
/// dropped, not kept alive under a representation that no longer matches
/// the file -- retaining it defeats the memory purpose of this reuse path.
#[test]
fn invalidate_all_drops_editor_when_reused_file_becomes_unrenderable() {
    App::test((), |mut app| async move {
        initialize_test_app(&mut app);

        let editor = create_editor_with_content(&mut app, "some text");

        let repo_key = LocalOrRemotePath::Local(PathBuf::from("/repo"));
        let (window_id, _) = app.add_window(WindowStyle::NotStealFocus, |_| TestView);
        let initial_state = create_loaded_state_with_editors(
            &mut app,
            window_id,
            vec![("becomes_binary.txt".to_string(), editor)],
        );

        let code_review_view =
            setup_invalidate_all_test_view(&mut app, window_id, repo_key, initial_state);

        let diff_data = GitDiffWithBaseContent {
            files: vec![FileDiffAndContent {
                file_diff: FileDiff {
                    file_path: "becomes_binary.txt".to_string(),
                    status: GitFileStatus::Modified,
                    hunks: Arc::new(vec![]),
                    is_binary: true,
                    is_autogenerated: false,
                    max_line_number: 0,
                    has_hidden_bidi_chars: false,
                    size: DiffSize::Normal,
                },
                content_at_head: None,
            }],
            total_additions: 0,
            total_deletions: 0,
            files_changed: 1,
        };

        code_review_view.update(&mut app, |view, ctx| {
            view.invalidate_all(Some(&diff_data), None, ctx);

            let CodeReviewViewState::Loaded(loaded) = view.state() else {
                panic!("expected Loaded state after invalidate_all");
            };
            let state = loaded
                .file_states
                .get("becomes_binary.txt")
                .expect("file should still be present");

            assert!(
                state.editor_state.is_none(),
                "a file that became binary/unrenderable should have its old editor \
                 dropped, not kept alive"
            );
        });
    });
}

#[test]
fn test_active_comments_not_marked_outdated() {
    App::test((), |mut app| async move {
        let ctx = TestContext::new(&mut app, "test.txt", "line 1\nline 2\nline 3");

        // Comment attached to "line 2" which exists in the editor
        let line_comment =
            create_line_comment("/repo/test.txt", 1, "line 2", "Comment on existing line");
        let original_id = line_comment.id;

        ctx.code_review_view.update(&mut app, |_view, view_ctx| {
            let RelocateCommentsResult {
                comments: relocated,
                fallback_count: fallbacks,
            } = CodeReviewView::relocate_comments(
                vec![line_comment],
                &ctx.state,
                &ctx.repo_location,
                view_ctx,
            );

            assert_eq!(relocated.len(), 1, "Comment should be relocated");
            assert_eq!(relocated[0].id, original_id, "Should preserve comment ID");
            assert!(
                !relocated[0].outdated,
                "Comment should NOT be marked as outdated when line content is found"
            );
            assert_eq!(
                fallbacks, 0,
                "Should have no fallbacks when content matches"
            );
        });
    });
}
