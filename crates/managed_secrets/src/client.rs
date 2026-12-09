use std::collections::HashMap;
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use vec1::Vec1;
use warp_graphql::managed_secrets::{ManagedSecret, ManagedSecretConfig, ManagedSecretType};
use warp_graphql::queries::task_secrets::ManagedSecretValue;

pub struct TaskStartupSecrets {
    pub secrets: HashMap<String, ManagedSecretValue>,
    pub gateway: Option<warp_graphql::queries::task_secrets::TaskGatewayConfiguration>,
}

impl std::fmt::Debug for TaskStartupSecrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TaskStartupSecrets([redacted])")
    }
}

/// An OIDC identity token issued for a task workload.
#[derive(Debug, Clone)]
pub struct TaskIdentityToken {
    /// The signed OIDC JWT.
    pub token: String,
    /// When the token expires.
    pub expires_at: DateTime<Utc>,
    /// The OIDC issuer that signed the token.
    pub issuer: String,
}

/// Options for issuing an OIDC identity token.
pub struct IdentityTokenOptions {
    /// The intended audience for the token (e.g. a cloud provider URL).
    pub audience: String,
    /// The requested token lifetime. The server may cap this to a maximum value.
    pub requested_duration: Duration,
    /// Controls how the `sub` claim is formatted. Each element names a claim to
    /// include.
    pub subject_template: Vec1<String>,
}

/// Configuration for all managed secret stores accessible to the current user.
#[derive(Debug)]
pub struct ManagedSecretConfigs {
    /// Configuration for the user's personal secrets.
    pub user_secrets: Option<ManagedSecretConfig>,
    /// Configuration for all team secret stores that the user can access.
    pub team_secrets: HashMap<String, ManagedSecretConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SecretOwner {
    CurrentUser,
    Team { team_uid: String },
}

#[cfg_attr(not(target_family = "wasm"), async_trait)]
#[cfg_attr(target_family = "wasm", async_trait(?Send))]
pub trait ManagedSecretsClient: 'static + Send + Sync {
    type RequestScope: Send + Sync + 'static;

    async fn get_managed_secret_configs(
        &self,
        request_scope: &Self::RequestScope,
    ) -> Result<ManagedSecretConfigs>;

    async fn create_managed_secret(
        &self,
        request_scope: &Self::RequestScope,
        owner: SecretOwner,
        name: String,
        secret_type: ManagedSecretType,
        encrypted_value: String,
        description: Option<String>,
    ) -> Result<ManagedSecret>;

    async fn delete_managed_secret(
        &self,
        request_scope: &Self::RequestScope,
        owner: SecretOwner,
        name: String,
    ) -> Result<()>;

    async fn update_managed_secret(
        &self,
        request_scope: &Self::RequestScope,
        owner: SecretOwner,
        name: String,
        encrypted_value: Option<String>,
        description: Option<String>,
    ) -> Result<ManagedSecret>;

    async fn list_secrets(
        &self,
        request_scope: Option<&Self::RequestScope>,
    ) -> Result<Vec<ManagedSecret>>;

    /// List managed secrets that authenticate the given harness.
    /// Returns an empty list for harnesses that do not use auth secrets (e.g. Oz).
    async fn list_harness_auth_secrets(
        &self,
        request_scope: &Self::RequestScope,
        harness: warp_graphql::ai::AgentHarness,
    ) -> Result<Vec<ManagedSecret>>;

    async fn get_task_secrets(
        &self,
        task_id: String,
        workload_token: String,
    ) -> Result<HashMap<String, ManagedSecretValue>>;

    async fn get_task_startup_secrets(
        &self,
        task_id: String,
        workload_token: String,
    ) -> Result<TaskStartupSecrets> {
        Ok(TaskStartupSecrets {
            secrets: self.get_task_secrets(task_id, workload_token).await?,
            gateway: None,
        })
    }

    /// Issue a short-lived OIDC identity token for the current task.
    ///
    /// The workload token is not passed explicitly - it's automatically provided
    /// as part of the client's cloud agent workload identity token support
    /// (see the `ServerApi` implementation).
    async fn issue_task_identity_token(
        &self,
        request_scope: Option<&Self::RequestScope>,
        options: IdentityTokenOptions,
    ) -> Result<TaskIdentityToken>;
}
