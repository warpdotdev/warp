//! This module contains functions for loading, fetching, and merging conversation data
//! from local database and server sources.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;

use ai_types::AIConversationId;
use futures::FutureExt;
use itertools::Itertools as _;
use persistence::model::{
    AgentConversation, AgentConversationData, AgentConversationRecord, AgentConversationSummary,
};
use warp_features::FeatureFlag;
use warpui::{AppContext, SingletonEntity};

use super::{
    AIConversationMetadata, BlocklistAIHistoryModel, MAX_HISTORICAL_CONVERSATIONS,
    agent_id_key_from_persisted_data,
};
use crate::ai::agent::api::ServerConversationToken;
use crate::ai::agent::api::convert_conversation::{
    RestorationMode, convert_conversation_data_to_ai_conversation,
};
use crate::ai::agent::conversation::{
    AIAgentHarness, AIConversation, ServerAIConversationMetadata,
};
#[cfg(feature = "local_fs")]
use crate::persistence::agent::read_agent_conversation_by_id;
use crate::server::server_api::ServerApiProvider;
use crate::server::server_api::ai::AIClient;
use crate::terminal::model::block::SerializedBlock;

/// Caps how many orchestration child conversations get fully hydrated
/// (DB read + task protobuf decode) during startup history
/// initialization. Without this cap, every child conversation within the
/// [`MAX_HISTORICAL_CONVERSATIONS`] window is eagerly loaded in full
/// regardless of whether its parent pane is ever opened, which scales
/// startup memory/time with total orchestration history size rather than
/// what the UI can display. Children beyond the cap are still indexed via
/// `children_by_parent` and load lazily via `restore_conversations` when
/// their parent pane materializes.
pub(crate) const MAX_EAGERLY_HYDRATED_CHILD_CONVERSATIONS: usize = 30;

/// A conversation transcript from a CLI agent harness (e.g. Claude Code).
#[derive(Debug, Clone)]
pub struct CLIAgentConversation {
    /// Server metadata about this conversation.
    pub metadata: ServerAIConversationMetadata,
    /// A snapshot of the final agent TUI state.
    pub block: SerializedBlock,
}

/// Representation of the conversation data that can be fetched from cloud storage.
///
/// The exact format depends on the agent harness that produced the conversation.
pub enum CloudConversationData {
    /// A conversation with a native task list (produced by the Oz harness, or by a third-party
    /// harness driven over ACP), which we can materialize into the [`AIConversation`] data model.
    Oz(Box<AIConversation>),
    /// A conversation produced by an external CLI agent harness.
    CLIAgent(Box<CLIAgentConversation>),
}

/// Converts an `AgentConversation` from the database to an `AIConversation`.
/// This utility function extracts the conversion logic that was originally embedded
/// in the terminal view restoration process.
#[cfg_attr(not(feature = "local_fs"), allow(dead_code))]
pub fn convert_persisted_conversation_to_ai_conversation(
    persisted_conversation: AgentConversation,
) -> Option<AIConversation> {
    convert_persisted_conversation_to_ai_conversation_with_metadata(persisted_conversation)
}

/// Enhanced version of the conversion function with additional metadata.
/// This version supports the full feature set needed by terminal view restoration.
pub fn convert_persisted_conversation_to_ai_conversation_with_metadata(
    persisted_conversation: AgentConversation,
) -> Option<AIConversation> {
    let AgentConversation {
        tasks,
        conversation:
            AgentConversationRecord {
                conversation_id,
                conversation_data,
                ..
            },
    } = persisted_conversation;

    let conversation_id = match AIConversationId::try_from(conversation_id) {
        Ok(id) => id,
        Err(e) => {
            log::warn!("Failed to convert conversation ID: {e:?}");
            return None;
        }
    };

    let conversation_data = serde_json::from_str::<AgentConversationData>(&conversation_data).ok();

    // Local-DB restore: an empty `agent_tasks` row is the normal shape of a
    // child conversation persisted before its first server response, so
    // synthesize a fresh optimistic root rather than failing the restore.
    match AIConversation::new_restored_synthesizing_on_empty(
        conversation_id,
        tasks,
        conversation_data,
    ) {
        Ok(conversation) => Some(conversation),
        Err(e) => {
            log::warn!("Failed to convert persisted conversation to AIConversation: {e:?}");
            None
        }
    }
}

/// Loads a conversation from the server asynchronously.
/// This is a free-floating function that can be called without a model reference.
pub async fn load_conversation_from_server(
    conversation_id: AIConversationId,
    server_conversation_token: ServerConversationToken,
    server_api: Arc<dyn AIClient>,
) -> Option<CloudConversationData> {
    if !FeatureFlag::CloudConversations.is_enabled() {
        return None;
    }

    log::info!(
        "Loading full conversation data for {conversation_id} from server using token {}",
        server_conversation_token.as_str()
    );

    match server_api
        .get_ai_conversation(server_conversation_token.clone())
        .await
    {
        Ok((conversation_data, server_metadata)) => {
            match server_metadata.harness {
                AIAgentHarness::Oz => {
                    // Convert Oz conversations to an AIConversation.
                    match convert_conversation_data_to_ai_conversation(
                        conversation_id,
                        &conversation_data,
                        server_metadata,
                        RestorationMode::Continue,
                    ) {
                        Some(conversation) => {
                            log::info!("Loaded Oz conversation {conversation_id} from server");
                            Some(CloudConversationData::Oz(Box::new(conversation)))
                        }
                        None => {
                            log::warn!(
                                "Failed to convert Oz server conversation data for {conversation_id}"
                            );
                            None
                        }
                    }
                }
                AIAgentHarness::ClaudeCode
                | AIAgentHarness::Gemini
                | AIAgentHarness::Pi
                | AIAgentHarness::Antigravity
                | AIAgentHarness::Codex => {
                    if !FeatureFlag::AgentHarness.is_enabled() {
                        log::warn!(
                            "Ignoring non-Oz conversation {conversation_id}: AgentHarness flag is disabled"
                        );
                        return None;
                    }
                    // Harnesses driven over ACP store native task lists rather than a block
                    // snapshot, and the server only fills the task list for such conversations.
                    if !conversation_data.tasks.is_empty() {
                        return match convert_conversation_data_to_ai_conversation(
                            conversation_id,
                            &conversation_data,
                            server_metadata,
                            RestorationMode::Continue,
                        ) {
                            Some(conversation) => {
                                log::info!(
                                    "Loaded third-party harness task list {conversation_id} from server"
                                );
                                Some(CloudConversationData::Oz(Box::new(conversation)))
                            }
                            None => {
                                log::warn!(
                                    "Failed to convert third-party harness task list for {conversation_id}"
                                );
                                None
                            }
                        };
                    }
                    // Fetch snapshot data for third-party harness conversations.
                    match server_api
                        .get_block_snapshot(server_conversation_token)
                        .await
                    {
                        Ok(block) => {
                            log::info!("Loaded CLI agent block snapshot for {conversation_id}");
                            Some(CloudConversationData::CLIAgent(Box::new(
                                CLIAgentConversation {
                                    metadata: server_metadata,
                                    block,
                                },
                            )))
                        }
                        Err(e) => {
                            log::warn!(
                                "Failed to fetch block snapshot for {conversation_id}: {e:#}"
                            );
                            None
                        }
                    }
                }
                AIAgentHarness::Unknown => {
                    log::warn!(
                        "Ignoring conversation {conversation_id}: server reported an unknown harness; this client may be out of date"
                    );
                    None
                }
            }
        }
        Err(e) => {
            log::warn!("Failed to load conversation {conversation_id} from server: {e:#}");
            None
        }
    }
}

/// Boxes a future with the right type for the platform.
/// On WASM, futures must not implement Send.
fn box_future<F>(f: F) -> warpui::r#async::BoxFuture<'static, Option<CloudConversationData>>
where
    F: Future<Output = Option<CloudConversationData>> + warpui::r#async::Spawnable,
{
    cfg_if::cfg_if! {
        if #[cfg(target_family = "wasm")] {
            f.boxed_local()
        } else {
            f.boxed()
        }
    }
}

impl AIConversationMetadata {
    fn merge(&mut self, other: AIConversationMetadata) -> &mut Self {
        self.has_local_data |= other.has_local_data;
        if self.initial_query.is_empty() {
            self.initial_query = other.initial_query;
        }
        if self.initial_working_directory.is_none() {
            self.initial_working_directory = other.initial_working_directory;
        }
        if self.artifacts.is_empty() {
            self.artifacts = other.artifacts;
        }
        // Preserve parent linkage so a merged record (e.g. cloud metadata merged
        // with the in-memory child's metadata) keeps its child-agent status.
        if self.parent_conversation_id.is_none() {
            self.parent_conversation_id = other.parent_conversation_id;
        }
        if self.parent_agent_id.is_none() {
            self.parent_agent_id = other.parent_agent_id;
        }
        self
    }
}

impl BlocklistAIHistoryModel {
    /// Loads conversation data from the appropriate source (DB or server).
    ///
    /// This method automatically determines whether to load from the local database or
    /// the server based on the conversation's metadata:
    /// - If the conversation is already in memory, returns it immediately
    /// - If has_local_data is true, loads from the local database synchronously
    /// - Otherwise, loads from the server asynchronously
    ///
    /// Note: This does NOT insert the conversation into memory. Callers are responsible
    /// for inserting the loaded conversation if needed.
    pub fn load_conversation_data(
        &self,
        conversation_id: AIConversationId,
        ctx: &AppContext,
    ) -> warpui::r#async::BoxFuture<'static, Option<CloudConversationData>> {
        // First check if the conversation is already in memory
        if let Some(conversation) = self.conversations_by_id.get(&conversation_id) {
            return box_future(futures::future::ready(Some(CloudConversationData::Oz(
                Box::new(conversation.clone()),
            ))));
        }

        // Check metadata to determine the source
        let Some(metadata) = self
            .all_conversations_metadata
            .get(&conversation_id)
            .cloned()
        else {
            log::warn!("No metadata found for conversation {conversation_id}");
            return box_future(futures::future::ready(None));
        };

        if metadata.has_local_data {
            // Load from local database synchronously
            let result = self
                .load_conversation_from_db(&conversation_id)
                .map(|c| CloudConversationData::Oz(Box::new(c)));
            box_future(futures::future::ready(result))
        } else {
            // Load from server asynchronously
            if let Some(server_token) = metadata.server_conversation_token {
                // Extract the server API before creating the async future
                let server_api = ServerApiProvider::as_ref(ctx).get_ai_client();
                box_future(load_conversation_from_server(
                    conversation_id,
                    server_token,
                    server_api,
                ))
            } else {
                log::warn!(
                    "Cannot load conversation {conversation_id}: no local data and no server token"
                );
                box_future(futures::future::ready(None))
            }
        }
    }

    /// Loads a conversation by its server token, with a server fallback.
    ///
    /// First attempts to find the conversation in local metadata and load it
    /// via `load_conversation_data`. If the token is not present locally
    /// (e.g. cloud metadata hasn't been merged yet), falls back to loading
    /// the conversation directly from the server.
    ///
    /// Note: This does NOT insert the conversation into memory. Callers are responsible
    /// for inserting the loaded conversation if needed.
    pub fn load_conversation_by_server_token(
        &mut self,
        server_token: &ServerConversationToken,
        ctx: &AppContext,
    ) -> warpui::r#async::BoxFuture<'static, Option<CloudConversationData>> {
        let conversation_id =
            self.get_or_set_canonical_conversation_id_for_server_token(server_token);
        if self.conversations_by_id.contains_key(&conversation_id)
            || self
                .all_conversations_metadata
                .contains_key(&conversation_id)
        {
            return self.load_conversation_data(conversation_id, ctx);
        }

        // Fallback: load directly from the server. This handles cases where
        // cloud metadata hasn't been merged into the local history model yet
        // (e.g. timing on startup, or conversations only surfaced via
        // AgentConversationsModel).
        log::warn!(
            "No local metadata for server token {}, falling back to server fetch",
            server_token.as_str()
        );
        let server_api = ServerApiProvider::as_ref(ctx).get_ai_client();
        box_future(load_conversation_from_server(
            conversation_id,
            server_token.clone(),
            server_api,
        ))
    }

    /// Loads a conversation from local DB and returns it.
    /// This is a private helper method. Use `get_load_conversation_data_future` instead.
    ///
    /// Note: This does NOT insert the conversation into memory. Callers are responsible
    /// for inserting the loaded conversation if needed.
    pub(super) fn load_conversation_from_db(
        &self,
        conversation_id: &AIConversationId,
    ) -> Option<AIConversation> {
        // First check if the conversation is in memory
        if let Some(conversation) = self.conversations_by_id.get(conversation_id) {
            return Some(conversation.clone());
        }

        // If not in memory, try to load from the database
        #[cfg(feature = "local_fs")]
        {
            let persisted_ai_conversation = self.db_connection.clone().and_then(|conn| {
                let mut conn = conn.lock().ok()?;

                let id_str = conversation_id.to_string();
                log::info!("Loading conversation {id_str} from db");
                match read_agent_conversation_by_id(&mut conn, &id_str) {
                    Ok(Some(conv)) => Some(conv),
                    Ok(None) => {
                        log::warn!("No AgentConversation found with id {id_str}");
                        None
                    }
                    Err(e) => {
                        log::warn!("Failed to read AgentConversation {id_str}: {e:?}");
                        None
                    }
                }
            });

            // Convert the persisted conversation to an AIConversation
            if let Some(persisted_conversation) = persisted_ai_conversation
                && let Some(conversation) =
                    convert_persisted_conversation_to_ai_conversation(persisted_conversation)
            {
                return Some(conversation);
            }
        }

        None
    }

    /// Merges cloud conversation metadata with existing local metadata.
    /// Deduplicates by conversation_id and server_conversation_token.
    /// Also updates server_metadata on any already-restored conversations that match by token.
    pub fn merge_cloud_conversation_metadata(
        &mut self,
        cloud_metadata_list: Vec<ServerAIConversationMetadata>,
    ) {
        let local_count = self.all_conversations_metadata.len();
        let mut local_matched_with_server_count = 0;
        let mut new_cloud_count = 0;
        let mut restored_conversations_updated = 0;

        // Collect tokens belonging to child agent conversations so we can skip them.
        let mut child_conversation_tokens: HashSet<String> = HashSet::new();
        for conv in self.conversations_by_id.values() {
            if let Some(token) = conv.server_conversation_token()
                && conv.is_child_agent_conversation()
            {
                child_conversation_tokens.insert(token.as_str().to_string());
            }
        }

        for server_meta in cloud_metadata_list {
            let server_token = server_meta.server_conversation_token.clone();
            let server_token_str = server_token.as_str();

            // Child agent conversations are managed by their parent's status card
            // and should not appear in navigation/history.
            if child_conversation_tokens.contains(server_token_str) {
                continue;
            }
            let had_metadata_entry = self
                .all_conversations_metadata
                .values()
                .any(|metadata| metadata.server_conversation_token.as_ref() == Some(&server_token));
            let canonical_conversation_id =
                self.get_or_set_canonical_conversation_id_for_server_token(&server_token);

            if let Some(conversation) = self.conversations_by_id.get_mut(&canonical_conversation_id)
            {
                conversation.set_server_metadata(server_meta.clone());
                restored_conversations_updated += 1;
                log::debug!(
                    "Updated server metadata for restored conversation {canonical_conversation_id} with token {server_token_str}"
                );
            }

            let stale_metadata: Vec<(AIConversationId, AIConversationMetadata)> = self
                .all_conversations_metadata
                .iter()
                .filter_map(|(conversation_id, metadata)| {
                    (*conversation_id != canonical_conversation_id
                        && metadata.server_conversation_token.as_ref() == Some(&server_token))
                    .then_some((*conversation_id, metadata.clone()))
                })
                .collect();
            for (stale_metadata_id, _) in &stale_metadata {
                self.all_conversations_metadata.remove(stale_metadata_id);
            }

            let existing_metadata = self
                .all_conversations_metadata
                .get(&canonical_conversation_id)
                .cloned();
            let local_metadata = self
                .conversations_by_id
                .get(&canonical_conversation_id)
                .map(AIConversationMetadata::from);
            let mut metadata = AIConversationMetadata::from_server_metadata(
                canonical_conversation_id,
                server_meta,
            );
            for local_metadata in existing_metadata
                .into_iter()
                .chain(stale_metadata.into_iter().map(|(_, metadata)| metadata))
                .chain(local_metadata)
            {
                metadata.merge(local_metadata);
            }

            self.server_token_to_conversation_id
                .insert(server_token.clone(), canonical_conversation_id);
            self.all_conversations_metadata
                .insert(canonical_conversation_id, metadata);

            if had_metadata_entry {
                local_matched_with_server_count += 1;
                log::debug!(
                    "Matched local conversation {canonical_conversation_id} with server token {server_token_str}"
                );
            } else {
                new_cloud_count += 1;
                log::debug!(
                    "Added new cloud-only conversation with local ID {canonical_conversation_id} and server token {server_token_str}"
                );
            }
        }

        log::info!(
            "Merged cloud conversations: {} local, {} found matched cloud metadata, {} new cloud-only added, {} restored conversations updated. Total: {}",
            local_count,
            local_matched_with_server_count,
            new_cloud_count,
            restored_conversations_updated,
            self.all_conversations_metadata.len()
        );
    }

    /// Initializes historical conversations from restored agent conversations.
    ///
    /// At startup the conversations carry only `agent_conversations` records
    /// (empty task lists) whose summaries were computed at write time (or
    /// derived once at read time); tests may pass fully-hydrated
    /// conversations, whose summaries are derived from their tasks here.
    pub(super) fn initialize_historical_conversations(
        &mut self,
        conversations: &[AgentConversation],
    ) {
        struct HistoricalConversationRow<'a> {
            agent_conversation: &'a AgentConversation,
            conversation_id: AIConversationId,
            conversation_data: Option<AgentConversationData>,
            summary: AgentConversationSummary,
        }

        let historical_rows: Vec<_> = conversations
            .iter()
            .sorted_by_key(|c| c.conversation.last_modified_at)
            .rev()
            .take(MAX_HISTORICAL_CONVERSATIONS)
            .filter_map(|agent_conversation| {
                let conversation_id = match AIConversationId::try_from(
                    agent_conversation.conversation.conversation_id.clone(),
                ) {
                    Ok(id) => id,
                    Err(e) => {
                        log::warn!("Failed to convert conversation ID: {e:?}");
                        return None;
                    }
                };

                // Prefer the write-time summary from the `summary` column;
                // fall back to deriving from tasks for fully-hydrated inputs.
                let summary = agent_conversation
                    .conversation
                    .summary
                    .as_deref()
                    .and_then(|json| serde_json::from_str::<AgentConversationSummary>(json).ok())
                    .unwrap_or_else(|| {
                        AgentConversationSummary::from_tasks(agent_conversation.tasks.iter())
                    });

                if !summary.is_restorable {
                    return None;
                }

                let conversation_data = serde_json::from_str::<AgentConversationData>(
                    &agent_conversation.conversation.conversation_data,
                )
                .ok();

                if let Some(data) = conversation_data.as_ref() {
                    if let Some(agent_id) = agent_id_key_from_persisted_data(data) {
                        self.agent_id_to_conversation_id
                            .insert(agent_id.to_owned(), conversation_id);
                    }
                    if let Some(token) = data.server_conversation_token.as_ref() {
                        self.server_token_to_conversation_id
                            .insert(ServerConversationToken::new(token.clone()), conversation_id);
                    }
                }

                Some(HistoricalConversationRow {
                    agent_conversation,
                    conversation_id,
                    conversation_data,
                    summary,
                })
            })
            .collect();

        let mut eagerly_hydrated_child_count = 0usize;
        let collected: HashMap<AIConversationId, AIConversationMetadata> = historical_rows
            .into_iter()
            .filter_map(|row| {
                let HistoricalConversationRow {
                    agent_conversation,
                    conversation_id,
                    conversation_data,
                    summary,
                } = row;

                // Child agent conversations are managed by their parent's
                // status card and should not appear in navigation/history.
                // Record the parent→child mapping before filtering so that
                // create_missing_child_agent_panes can discover children
                // before they are loaded into conversations_by_id.
                if let Some(parent_id) = conversation_data
                    .as_ref()
                    .and_then(|data| self.resolved_parent_conversation_id_from_persisted_data(data))
                {
                    self.index_child_conversation(conversation_id, parent_id);
                    // Eagerly hydrate the child conversation into
                    // `conversations_by_id` so the pill bar and orchestration
                    // transcript name resolution can find it before the
                    // parent's hidden child pane materializes lazily. This is
                    // restricted to orchestration children only — non-child
                    // historical conversations continue to load lazily via
                    // `restore_conversations`. We do NOT emit
                    // `RestoredConversations`, touch
                    // `live_conversation_ids_for_terminal_view`, or update
                    // `terminal_view_created_at` here; those still happen
                    // later when the hidden pane is materialized via
                    // `restore_conversations`. A subsequent `restore_conversations`
                    // call replaces this entry idempotently.
                    //
                    // Startup rows carry no tasks, so the child's task
                    // payload is loaded from the local DB; fully-hydrated
                    // inputs convert directly.
                    //
                    // Bounded: each hydration issues a separate DB query and
                    // fully decodes that child's task protobufs, so eagerly
                    // hydrating every child conversation in the historical
                    // window (up to `MAX_HISTORICAL_CONVERSATIONS`) scales
                    // with total history size rather than what the pill bar
                    // can actually display, causing a startup latency/memory
                    // spike for accounts with many orchestration runs. Cap
                    // the number of eager hydrations here; children beyond
                    // the cap are still indexed via `children_by_parent`
                    // above and load normally (lazily) via
                    // `restore_conversations` once their parent pane
                    // materializes.
                    if eagerly_hydrated_child_count < MAX_EAGERLY_HYDRATED_CHILD_CONVERSATIONS {
                        let child_conversation = if agent_conversation.tasks.is_empty() {
                            self.load_conversation_from_db(&conversation_id)
                        } else {
                            convert_persisted_conversation_to_ai_conversation_with_metadata(
                                agent_conversation.clone(),
                            )
                        };
                        if let Some(child_conversation) = child_conversation {
                            eagerly_hydrated_child_count += 1;
                            self.conversations_by_id
                                .insert(conversation_id, child_conversation);
                        } else {
                            log::warn!(
                                "Failed to eagerly hydrate orchestration child {conversation_id}; \
                                 pill bar / name resolution will fall back to lazy materialization",
                            );
                        }
                    } else {
                        log::debug!(
                            "Skipping eager hydration for child conversation {conversation_id}: \
                             over the {MAX_EAGERLY_HYDRATED_CHILD_CONVERSATIONS}-conversation cap; \
                             it will load lazily via restore_conversations instead",
                        );
                    }
                    return None;
                }

                // Skip conversations that only contain passive AutoCodeDiff
                // system queries the user never interacted with (past
                // accepting or rejecting the diff).
                if summary.is_unlisted_auto_code_diff {
                    return None;
                }

                let AgentConversationSummary {
                    initial_query,
                    title,
                    initial_working_directory,
                    ..
                } = summary;

                if initial_query.is_empty() {
                    log::warn!(
                        "Failed to record conversation with ID {conversation_id} because it was missing an initial query"
                    );
                    return None;
                }

                let credits_spent = conversation_data
                    .as_ref()
                    .and_then(|data| data.conversation_usage_metadata.as_ref())
                    .map(|m| m.credits_spent + m.platform_credits_spent);
                let artifacts = conversation_data
                    .as_ref()
                    .and_then(|data| data.artifacts_json.as_ref())
                    .and_then(|json| serde_json::from_str(json).ok())
                    .unwrap_or_default();
                let server_conversation_token = conversation_data
                    .as_ref()
                    .and_then(|data| data.server_conversation_token.as_ref())
                    .map(|token| ServerConversationToken::new(token.clone()));

                Some((
                    conversation_id,
                    AIConversationMetadata {
                        id: conversation_id,
                        title,
                        initial_query,
                        last_modified_at: agent_conversation.conversation.last_modified_at,
                        initial_working_directory,
                        credits_spent,
                        // If we have a server token, the conversation was synced to cloud
                        has_cloud_data: server_conversation_token.is_some(),
                        server_conversation_token,
                        has_local_data: true,
                        artifacts,
                        // Only populated when loading from server, not from local DB
                        server_conversation_metadata: None,
                        // Carry parent linkage from persisted data so child-agent
                        // status survives even if the parent isn't resolvable
                        // locally (the child-skip above only fires when the
                        // parent conversation is known).
                        parent_conversation_id: conversation_data
                            .as_ref()
                            .and_then(|data| data.parent_conversation_id.as_deref())
                            .and_then(|id| AIConversationId::try_from(id.to_owned()).ok()),
                        parent_agent_id: conversation_data
                            .as_ref()
                            .and_then(|data| data.parent_agent_id.clone()),
                    },
                ))
            })
            .collect();
        self.all_conversations_metadata = collected;
    }
}
