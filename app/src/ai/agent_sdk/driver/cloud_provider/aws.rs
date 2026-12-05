use std::collections::HashMap;
use std::ffi::OsString;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use chrono::{DateTime, Utc};
use futures::FutureExt as _;
use tempfile::{Builder, TempPath};
use vec1::Vec1;
use warp_core::safe_info;
use warpui::{ModelSpawner, SingletonEntity};

use super::super::terminal::TerminalDriver;
use super::{CloudProvider, CloudProviderSetupError, Result};
use crate::ai::aws_credentials::aws_role_session_name;
use crate::ai::cloud_environments::AwsProviderConfig;
use crate::server::server_api::managed_secrets::AppManagedSecretManager as ManagedSecretManager;

/// Maximum duration for cloud provider OIDC tokens.
const IDENTITY_TOKEN_DURATION: Duration = Duration::from_hours(3);

/// AWS STS audience for Warp Oz OIDC federation.
const AWS_AUDIENCE: &str = "sts.amazonaws.com";

/// Provides AWS Web Identity credentials for the agent session.
pub(crate) struct AwsCloudProvider {
    /// ARN of the role to assume.
    role_arn: String,
    session_name: String,
    /// File containing the OIDC token that the AWS CLI will use to assume the role.
    token_path: Arc<TempPath>,
    expires_at: Option<DateTime<Utc>>,
}

async fn issue_identity_token(
    spawner: ModelSpawner<TerminalDriver>,
) -> anyhow::Result<warp_managed_secrets::client::TaskIdentityToken> {
    let token = spawner
        .spawn(move |_, ctx| {
            ManagedSecretManager::handle(ctx)
                .as_ref(ctx)
                .issue_task_identity_token(
                    None,
                    warp_managed_secrets::client::IdentityTokenOptions {
                        audience: AWS_AUDIENCE.to_owned(),
                        requested_duration: IDENTITY_TOKEN_DURATION,
                        // AWS trust policies match the scoped principal rather than a team claim.
                        subject_template: Vec1::new("scoped_principal".into()),
                    },
                )
        })
        .await?
        .await?;
    anyhow::ensure!(
        token.expires_at > Utc::now(),
        "AWS OIDC token is already expired"
    );
    Ok(token)
}

fn replace_token_file(path: &Path, token: &str) -> anyhow::Result<()> {
    use std::io::Write as _;

    let parent = path.parent().context("AWS token path has no parent")?;
    let mut replacement = Builder::new().prefix(".oz-aws-").tempfile_in(parent)?;
    replacement.write_all(token.as_bytes())?;
    replacement.as_file().sync_all()?;
    replacement.persist(path).map_err(|error| error.error)?;
    Ok(())
}

impl AwsCloudProvider {
    const PROVIDER_NAME: &'static str = "aws";

    pub fn new(config: &AwsProviderConfig, run_id: Option<&str>) -> Result<Self> {
        // The `tempfile` crate defaults to creating temporary files with user-only permissions.
        let token_path = Builder::new()
            .prefix(&format!("oz_aws_oidc_{}_", run_id.unwrap_or("standby")))
            .suffix(".token")
            .tempfile()
            .context("Failed to create temporary AWS OIDC token file")
            .map_err(|error| CloudProviderSetupError::new(Self::PROVIDER_NAME, error))?
            .into_temp_path();

        Ok(Self {
            role_arn: config.role_arn.clone(),
            session_name: run_id
                .map(aws_role_session_name)
                .unwrap_or_else(|| "Oz_Standby".into()),
            token_path: Arc::new(token_path),
            expires_at: None,
        })
    }
}

impl CloudProvider for AwsCloudProvider {
    #[cfg(not(target_family = "wasm"))]
    fn standby_renewal(
        &self,
        spawner: ModelSpawner<TerminalDriver>,
        registration: super::super::standby_renewal::Registration,
    ) -> Option<futures::future::BoxFuture<'static, anyhow::Result<()>>> {
        let expires_at = self.expires_at?;
        let token_path = self.token_path.clone();
        Some(
            async move {
                super::super::standby_renewal::renew(
                    super::super::standby_renewal::CredentialFamily::Aws,
                    expires_at,
                    &registration,
                    &super::super::standby_renewal::Clock::default(),
                    move || issue_identity_token(spawner.clone()).boxed(),
                    |token| Ok(token.expires_at),
                    move |token| replace_token_file(&token_path, &token.token),
                    super::super::git_credentials::restricted::is_transient_request_error,
                )
                .await
            }
            .boxed(),
        )
    }
    fn env_vars(&self) -> Result<HashMap<OsString, OsString>> {
        // Set variables that the AWS CLI and SDKs check for assuming a role with web identity:
        // https://docs.aws.amazon.com/cli/latest/userguide/cli-configure-role.html#cli-configure-role-oidc
        let mut vars = HashMap::new();
        vars.insert(
            OsString::from("AWS_ROLE_ARN"),
            OsString::from(&self.role_arn),
        );
        vars.insert(
            OsString::from("AWS_ROLE_SESSION_NAME"),
            OsString::from(&self.session_name),
        );
        vars.insert(
            OsString::from("AWS_WEB_IDENTITY_TOKEN_FILE"),
            self.token_path.as_os_str().to_owned(),
        );
        Ok(vars)
    }

    fn setup(
        &mut self,
        spawner: ModelSpawner<TerminalDriver>,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>> {
        Box::pin(async move {
            let token_file_path = &self.token_path;
            safe_info!(
                safe: ("Setting up AWS cloud provider credentials"),
                full: ("Setting up AWS cloud provider: role_arn={}, session={}", self.role_arn, self.session_name)
            );

            let token = issue_identity_token(spawner)
                .await
                .map_err(|err| CloudProviderSetupError::new(Self::PROVIDER_NAME, err))?;
            replace_token_file(token_file_path, &token.token)
                .map_err(|err| CloudProviderSetupError::new(Self::PROVIDER_NAME, err))?;
            self.expires_at = Some(token.expires_at);

            safe_info!(
                safe: ("AWS cloud provider setup complete"),
                full: ("AWS cloud provider setup complete: token_file={}", token_file_path.display())
            );
            Ok(())
        })
    }

    fn cleanup(self: Box<Self>) -> Pin<Box<dyn Future<Output = Result<()>> + Send>> {
        Box::pin(async move {
            let Self { token_path, .. } = *self;
            Arc::try_unwrap(token_path)
                .map_err(|_| {
                    CloudProviderSetupError::new(
                        Self::PROVIDER_NAME,
                        anyhow::anyhow!("AWS credential renewal is still active"),
                    )
                })?
                .close()
                .context("Failed to remove AWS OIDC token file")
                .map_err(|err| CloudProviderSetupError::new(Self::PROVIDER_NAME, err))
        })
    }
}

#[cfg(test)]
#[path = "aws_tests.rs"]
mod tests;
