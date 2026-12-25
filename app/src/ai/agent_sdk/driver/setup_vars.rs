use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

#[cfg(test)]
pub(super) use warp_agent_sdk_env::setup_vars::open_vars_file;
pub(super) use warp_agent_sdk_env::setup_vars::{
    SetupVars, VARS_FILE_ENV, extend_environment, file_path, merge, private_assignment_script,
    valid_key,
};
use warpui::ModelSpawner;
use warpui::r#async::FutureExt as _;

use super::{AgentDriver, AgentDriverError};

impl AgentDriver {
    pub(super) async fn initialize_setup_vars(
        foreground: &ModelSpawner<Self>,
        include_metadata: bool,
    ) -> Result<(), AgentDriverError> {
        foreground
            .spawn(move |me, _| {
                me.setup_vars = None;
                let Some(path) = me.resolved_env_vars.get(OsStr::new(VARS_FILE_ENV)) else {
                    log::warn!("Could not initialize .warp.vars: exported path is missing");
                    return;
                };
                let mut runtime: HashMap<_, _> = std::env::vars_os().collect();
                extend_environment(
                    &mut runtime,
                    me.resolved_env_vars
                        .iter()
                        .map(|(k, v)| (k.clone(), v.clone())),
                );
                let metadata = if include_metadata {
                    runtime
                        .iter()
                        .filter_map(|(key, value)| {
                            let (key, value) = (key.to_str()?, value.to_str()?);
                            (key.starts_with("WARP_METADATA_") && valid_key(key))
                                .then(|| (key.to_owned(), value.to_owned()))
                        })
                        .collect()
                } else {
                    HashMap::new()
                };
                match SetupVars::create(Path::new(path), metadata) {
                    Ok(vars) => me.setup_vars = Some(vars),
                    Err(error) => {
                        log::warn!("Could not initialize .warp.vars: {}", error.kind());
                    }
                }
            })
            .await?;
        Ok(())
    }

    pub(super) async fn read_setup_vars(
        foreground: &ModelSpawner<Self>,
        apply_to_session: bool,
        update_mcp: bool,
    ) -> Result<(), AgentDriverError> {
        let (values, mcp_environment) = foreground
            .spawn(move |me, ctx| {
                let mut environment: HashMap<_, _> = std::env::vars_os().collect();
                extend_environment(
                    &mut environment,
                    me.resolved_env_vars
                        .iter()
                        .map(|(k, v)| (k.clone(), v.clone())),
                );
                if apply_to_session
                    && let Some(path) = me.terminal_driver.as_ref(ctx).session_path(ctx)
                {
                    extend_environment(&mut environment, [("PATH".into(), path.into())]);
                }
                let Some(vars) = me.setup_vars.as_mut() else {
                    return (HashMap::new(), HashMap::new());
                };
                let protected = vars
                    .protected_environment
                    .get_or_insert_with(|| me.resolved_env_vars.clone())
                    .clone();
                let previous_values = vars.values.clone();
                vars.read();
                let mut changed_values = vars.values.clone();
                changed_values.retain(|key, value| previous_values.get(key) != Some(value));
                let applied = merge(&changed_values, &protected, &mut environment);
                let mut mcp: HashMap<_, _> = std::env::vars_os().collect();
                let mcp_applied = if applied.is_empty() {
                    HashMap::new()
                } else {
                    merge(&vars.values, &protected, &mut mcp)
                };
                let mut mcp_environment: HashMap<_, _> = mcp_applied
                    .into_iter()
                    .filter_map(|(key, value)| {
                        Some((key.into_string().ok()?, value.into_string().ok()?))
                    })
                    .collect();
                if !mcp_environment.is_empty() {
                    mcp_environment.insert(
                        VARS_FILE_ENV.into(),
                        vars.path.to_string_lossy().into_owned(),
                    );
                }
                extend_environment(Arc::make_mut(&mut me.resolved_env_vars), applied.clone());
                (applied, mcp_environment)
            })
            .await?;
        if apply_to_session {
            Self::apply_setup_vars_to_session(foreground, values).await?;
        }
        if update_mcp && !mcp_environment.is_empty() {
            let result = Self::replace_prewarmed_mcp_environment(foreground, mcp_environment).await;
            Self::handle_mcp_startup_result(result, foreground).await?;
        }
        Ok(())
    }

    pub(super) fn merge_assignment_setup_vars(
        &mut self,
        mcp_environment: &mut HashMap<String, String>,
    ) {
        let Some(vars) = self.setup_vars.as_mut() else {
            return;
        };
        let protected = self.resolved_env_vars.clone();
        vars.protected_environment = Some(protected.clone());
        let mut environment: HashMap<_, _> = std::env::vars_os().collect();
        extend_environment(
            &mut environment,
            self.resolved_env_vars
                .iter()
                .map(|(k, v)| (k.clone(), v.clone())),
        );
        let applied = merge(&vars.values, &protected, &mut environment);
        extend_environment(Arc::make_mut(&mut self.resolved_env_vars), applied);
        Arc::make_mut(&mut self.resolved_env_vars)
            .insert(VARS_FILE_ENV.into(), vars.path.as_os_str().to_owned());
        let mut mcp: HashMap<_, _> = std::env::vars_os().collect();
        extend_environment(
            &mut mcp,
            mcp_environment.iter().map(|(k, v)| (k.into(), v.into())),
        );
        let applied = merge(&vars.values, &protected, &mut mcp);
        mcp_environment.extend(
            applied.into_iter().filter_map(|(key, value)| {
                Some((key.into_string().ok()?, value.into_string().ok()?))
            }),
        );
        mcp_environment.insert(
            VARS_FILE_ENV.into(),
            vars.path.to_string_lossy().into_owned(),
        );
    }

    async fn apply_setup_vars_to_session(
        foreground: &ModelSpawner<Self>,
        values: HashMap<OsString, OsString>,
    ) -> Result<(), AgentDriverError> {
        if values.is_empty() {
            return Ok(());
        }
        let shell = foreground
            .spawn(|me, ctx| {
                me.terminal_driver
                    .as_ref(ctx)
                    .active_session_shell_type(ctx)
            })
            .await?
            .ok_or(AgentDriverError::InvalidRuntimeState)?;
        // Keep values out of terminal command text and error attribution. Only this generated,
        // private assignment script is evaluated; .warp.vars itself is never shell input.
        let (file, command) = private_assignment_script(&values, shell).map_err(|_| {
            AgentDriverError::EnvironmentSetupFailed(
                "Could not prepare setup variable assignments".into(),
            )
        })?;
        let status = async {
            let handle = foreground
                .spawn(move |me, ctx| {
                    me.terminal_driver
                        .update(ctx, |driver, ctx| driver.execute_command(&command, ctx))
                })
                .await??
                .await?;
            handle.await
        }
        .with_timeout(Duration::from_secs(30))
        .await
        .map_err(|_| {
            AgentDriverError::EnvironmentSetupFailed("Setup variable assignments timed out".into())
        })??;
        drop(file);
        if status != 0.into() {
            return Err(AgentDriverError::EnvironmentSetupFailed(
                "Could not apply setup variable assignments".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "setup_vars_tests.rs"]
mod tests;
