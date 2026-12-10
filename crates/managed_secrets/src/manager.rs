use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use vec1::vec1;
use warp_features::FeatureFlag;
use warp_graphql::managed_secrets::ManagedSecret;
use warp_graphql::queries::task_secrets::ManagedSecretValue as GqlManagedSecretValue;
use warpui_core::{Entity, SingletonEntity};

use crate::ManagedSecretValue;
use crate::client::{
    IdentityTokenOptions, ManagedSecretConfigs, ManagedSecretsClient, SecretOwner,
    TaskIdentityToken,
};
use crate::envelope::UploadKey;
use crate::gcp::{self, GcpWorkloadIdentityFederationError, GcpWorkloadIdentityFederationToken};

/// Singleton model for working with Warp-managed secrets.
pub struct ManagedSecretManager<RequestScope> {
    client: Arc<dyn ManagedSecretsClient<RequestScope = RequestScope>>,
    actor_provider: Arc<dyn ActorProvider>,
}

/// Converts task-scoped GraphQL secret values to managed secrets used by the agent.
pub fn convert_task_secrets(
    gql_secrets: HashMap<String, GqlManagedSecretValue>,
) -> anyhow::Result<HashMap<String, ManagedSecretValue>> {
    let mut secrets = HashMap::new();
    for (name, gql_value) in gql_secrets {
        let value = match gql_value {
            GqlManagedSecretValue::ManagedSecretRawValue(raw) => {
                ManagedSecretValue::raw_value(raw.value)
            }
            GqlManagedSecretValue::ManagedSecretAnthropicApiKeyValue(v) => {
                ManagedSecretValue::anthropic_api_key(v.api_key)
            }
            GqlManagedSecretValue::ManagedSecretAnthropicBedrockAccessKeyValue(v) => {
                ManagedSecretValue::anthropic_bedrock_access_key(
                    v.aws_access_key_id,
                    v.aws_secret_access_key,
                    v.aws_session_token,
                    v.aws_region,
                )
            }
            GqlManagedSecretValue::ManagedSecretAnthropicBedrockApiKeyValue(v) => {
                ManagedSecretValue::anthropic_bedrock_api_key(
                    v.aws_bearer_token_bedrock,
                    v.aws_region,
                )
            }
            GqlManagedSecretValue::ManagedSecretOpenAiApiKeyValue(v) => {
                ManagedSecretValue::openai_api_key(v.api_key, v.base_url)
            }
            GqlManagedSecretValue::ManagedSecretLlmProviderApiKeyValue(v) => {
                ManagedSecretValue::llm_provider_api_key(v.provider_id, v.api_key, v.base_url)
            }
            GqlManagedSecretValue::Unknown => {
                return Err(anyhow::anyhow!(
                    "Unknown secret value type for secret: {}",
                    name
                ));
            }
        };
        secrets.insert(name, value);
    }
    Ok(secrets)
}

pub trait ActorProvider: Send + Sync + 'static {
    fn actor_uid(&self) -> Option<String>;
}

impl<RequestScope> ManagedSecretManager<RequestScope>
where
    RequestScope: Send + Sync + 'static,
{
    pub fn new(
        client: Arc<dyn ManagedSecretsClient<RequestScope = RequestScope>>,
        actor_provider: Arc<dyn ActorProvider>,
    ) -> Self {
        crate::envelope::init();
        Self {
            client,
            actor_provider,
        }
    }

    pub fn create_secret(
        &self,
        request_scope: RequestScope,
        owner: SecretOwner,
        name: String,
        value: ManagedSecretValue,
        description: Option<String>,
    ) -> impl Future<Output = anyhow::Result<ManagedSecret>> + use<RequestScope> {
        let client = self.client.clone();
        let actor_provider = self.actor_provider.clone();
        async move {
            if !FeatureFlag::WarpManagedSecrets.is_enabled() {
                return Err(anyhow::anyhow!("This feature is not enabled"));
            }

            value.validate_field_sizes(&name)?;

            // We retrieve all upload keys on demand. These should potentially be fetched and stored
            // ahead of time instead.
            let configs = client.get_managed_secret_configs(&request_scope).await?;

            let Some(actor) = actor_provider.actor_uid() else {
                return Err(anyhow::anyhow!("No authenticated user"));
            };

            // Chain errors so that we don't hold an `UploadKey` handle across an `.await`.
            let encrypted_value = owner_public_key(&configs, &owner)
                .and_then(|public_key| {
                    UploadKey::import_public_keyset(public_key).map_err(anyhow::Error::from)
                })
                .and_then(|public_key| {
                    public_key
                        .encrypt_secret(&actor, &name, &value)
                        .map_err(anyhow::Error::from)
                })?;

            let managed_secret = client
                .create_managed_secret(
                    &request_scope,
                    owner,
                    name,
                    value.secret_type(),
                    encrypted_value,
                    description,
                )
                .await?;
            Ok(managed_secret)
        }
    }

    pub fn delete_secret(
        &self,
        request_scope: RequestScope,
        owner: SecretOwner,
        name: String,
    ) -> impl Future<Output = anyhow::Result<()>> + use<RequestScope> {
        let client = self.client.clone();
        async move {
            if !FeatureFlag::WarpManagedSecrets.is_enabled() {
                return Err(anyhow::anyhow!("This feature is not enabled"));
            }

            client
                .delete_managed_secret(&request_scope, owner, name)
                .await?;
            Ok(())
        }
    }

    pub fn update_secret(
        &self,
        request_scope: RequestScope,
        owner: SecretOwner,
        name: String,
        value: Option<ManagedSecretValue>,
        description: Option<String>,
    ) -> impl Future<Output = anyhow::Result<ManagedSecret>> + use<RequestScope> {
        let client = self.client.clone();
        let actor_provider = self.actor_provider.clone();
        async move {
            if !FeatureFlag::WarpManagedSecrets.is_enabled() {
                return Err(anyhow::anyhow!("This feature is not enabled"));
            }

            if let Some(v) = &value {
                v.validate_field_sizes(&name)?;
            }

            let encrypted_value = if let Some(value) = value {
                // We retrieve all upload keys on demand. These should potentially be fetched and stored
                // ahead of time instead.
                let configs = client.get_managed_secret_configs(&request_scope).await?;

                let Some(actor) = actor_provider.actor_uid() else {
                    return Err(anyhow::anyhow!("No authenticated user"));
                };

                // Chain errors so that we don't hold an `UploadKey` handle across an `.await`.
                let encrypted = owner_public_key(&configs, &owner)
                    .and_then(|public_key| {
                        UploadKey::import_public_keyset(public_key).map_err(anyhow::Error::from)
                    })
                    .and_then(|public_key| {
                        public_key
                            .encrypt_secret(&actor, &name, &value)
                            .map_err(anyhow::Error::from)
                    })?;
                Some(encrypted)
            } else {
                None
            };

            let managed_secret = client
                .update_managed_secret(&request_scope, owner, name, encrypted_value, description)
                .await?;
            Ok(managed_secret)
        }
    }

    /// List all managed secrets accessible to the current user.
    pub fn list_secrets(
        &self,
        request_scope: Option<RequestScope>,
    ) -> impl Future<Output = anyhow::Result<Vec<ManagedSecret>>> + use<RequestScope> {
        let client = self.client.clone();
        async move {
            let secrets = client.list_secrets(request_scope.as_ref()).await?;
            Ok(secrets)
        }
    }

    pub fn list_harness_auth_secrets(
        &self,
        request_scope: RequestScope,
        harness: warp_graphql::ai::AgentHarness,
    ) -> impl Future<Output = anyhow::Result<Vec<ManagedSecret>>> + use<RequestScope> {
        let client = self.client.clone();
        async move {
            let secrets = client
                .list_harness_auth_secrets(&request_scope, harness)
                .await?;
            Ok(secrets)
        }
    }

    /// Get Warp-managed secrets scoped to the currently-executing task.
    ///
    /// This will fail if not in an ambient agent.
    pub fn get_task_secrets(
        &self,
        task_id: String,
    ) -> impl Future<Output = anyhow::Result<HashMap<String, ManagedSecretValue>>> + use<RequestScope>
    {
        // Define and invoke an inner async function to simplify tracing instrumentation.
        #[tracing::instrument(name = "get_task_secrets", skip_all, err, fields(tags.cloud_agent = true))]
        async fn inner<RequestScope>(
            client: Arc<dyn ManagedSecretsClient<RequestScope = RequestScope>>,
            task_id: String,
        ) -> anyhow::Result<HashMap<String, ManagedSecretValue>>
        where
            RequestScope: Send + Sync + 'static,
        {
            // We only need the workload token for the duration of the request.
            let workload_token =
                warp_isolation_platform::issue_workload_token(Some(Duration::from_mins(5))).await?;
            let gql_secrets = client
                .get_task_secrets(task_id, workload_token.token)
                .await?;
            convert_task_secrets(gql_secrets)
        }

        inner(self.client.clone(), task_id)
    }

    pub fn get_task_startup_secrets(
        &self,
        task_id: String,
    ) -> impl Future<Output = anyhow::Result<TaskStartupData>> + use<RequestScope> {
        let client = self.client.clone();
        async move {
            let token =
                warp_isolation_platform::issue_workload_token(Some(Duration::from_mins(5))).await?;
            let data = client
                .get_task_startup_secrets(task_id, token.token)
                .await?;
            Ok(TaskStartupData {
                secrets: convert_task_secrets(data.secrets)?,
                gateway: data.gateway,
            })
        }
    }

    /// Issue a short-lived OIDC identity token for the current task.
    pub fn issue_task_identity_token(
        &self,
        request_scope: Option<RequestScope>,
        options: IdentityTokenOptions,
    ) -> impl Future<Output = anyhow::Result<TaskIdentityToken>> + use<RequestScope> {
        let client = self.client.clone();
        async move {
            client
                .issue_task_identity_token(request_scope.as_ref(), options)
                .await
        }
    }

    /// Issue a short-lived OIDC identity token in the JSON shape expected by
    /// GCP executable-sourced Workload Identity Federation credentials.
    pub fn issue_gcp_workload_identity_federation_token(
        &self,
        audience: String,
        token_type: String,
        requested_duration: Duration,
    ) -> impl Future<
        Output = Result<GcpWorkloadIdentityFederationToken, GcpWorkloadIdentityFederationError>,
    > + use<RequestScope> {
        let client = self.client.clone();
        async move {
            match token_type.as_str() {
                gcp::TOKEN_TYPE_ID_TOKEN | gcp::TOKEN_TYPE_JWT => (),
                other => {
                    return Err(GcpWorkloadIdentityFederationError::new(format!(
                        "Unsupported token type `{other}`"
                    )));
                }
            }

            match client
                .issue_task_identity_token(
                    None,
                    IdentityTokenOptions {
                        audience,
                        requested_duration,
                        subject_template: vec1!["principal".to_owned()],
                    },
                )
                .await
            {
                Ok(token) => Ok(GcpWorkloadIdentityFederationToken::new(token, token_type)),
                Err(err) => Err(GcpWorkloadIdentityFederationError::new(err.to_string())),
            }
        }
    }
}

/// Find the public upload key corresponding to `owner`.
/// Returns an error if there's no such key in `configs`.
fn owner_public_key<'a>(
    configs: &'a ManagedSecretConfigs,
    owner: &SecretOwner,
) -> Result<&'a str, anyhow::Error> {
    match owner {
        SecretOwner::CurrentUser => configs
            .user_secrets
            .as_ref()
            .and_then(|config| config.public_key.as_deref())
            .ok_or_else(|| anyhow::anyhow!("No public key for user")),
        SecretOwner::Team { team_uid } => configs
            .team_secrets
            .get(team_uid)
            .and_then(|config| config.public_key.as_deref())
            .ok_or_else(|| anyhow::anyhow!("No public key for team {team_uid}")),
    }
}

impl<RequestScope> Entity for ManagedSecretManager<RequestScope>
where
    RequestScope: Send + Sync + 'static,
{
    type Event = ();
}

impl<RequestScope> SingletonEntity for ManagedSecretManager<RequestScope> where
    RequestScope: Send + Sync + 'static
{
}

#[derive(Default)]
pub struct TaskStartupData {
    pub secrets: HashMap<String, ManagedSecretValue>,
    pub gateway: Option<warp_graphql::queries::task_secrets::TaskGatewayConfiguration>,
}
