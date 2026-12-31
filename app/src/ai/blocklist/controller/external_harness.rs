// Plumbing for harnesses that run outside Warp's agent loop but render through a native
// conversation: the harness translates its own protocol into MAA response events, which flow
// through the same controller path as events from the MAA server. The conversation stays owned
// by this client (so task status syncing keeps working); only the turn itself is the harness's.
use ai_types::AIConversationId;
use session_sharing_protocol::common::{AgentAttachment, ParticipantId};
use uuid::Uuid;
use warp_errors::report_error;
use warp_multi_agent_api::response_event::{StreamFinished, StreamInit, stream_finished};
use warp_multi_agent_api::{ResponseEvent, response_event};
use warpui::{ModelContext, SingletonEntity};

use super::response_stream::ResponseStreamId;
use super::{BlocklistAIController, RequestInput};
use crate::ai::agent::conversation::{ConversationDriver, ConversationStatus};
use crate::ai::agent::{BaseUserQuery, CancellationReason, RenderableAIError};
use crate::ai::blocklist::history_model::{BlocklistAIHistoryModel, UpdateHistoryError};
use crate::ai::blocklist::{QueuedQuery, QueuedQueryId, QueuedQueryModel};
use crate::workspaces::user_workspaces::ResolvedTeamScope;

/// Identifiers for one harness-driven turn.
#[derive(Clone, Debug)]
pub(crate) struct ExternalHarnessTurn {
    pub stream_id: ResponseStreamId,
    pub request_id: String,
}

/// A prompt relayed to the external harness driving a native conversation.
#[derive(Clone, Debug)]
pub(in crate::ai) struct ExternalHarnessPrompt {
    pub text: String,
    /// Context the prompt's author attached, kept in its shared-session wire shape so the
    /// harness can decide how to present each kind to its agent.
    pub attachments: Vec<AgentAttachment>,
    /// The shared-session participant who injected the prompt, so the turn it opens is
    /// attributed to them for viewers.
    pub participant_id: ParticipantId,
    /// The `Request.Input.UserQuery` warp-server injected with the prompt, when it sent one.
    /// Its attribution is copied onto the user query echoed into the conversation.
    pub base: Option<BaseUserQuery>,
    /// Told how the agent's turn on this prompt goes, not when the conversation queues it.
    pub receipt: Option<async_channel::Sender<PromptReceipt>>,
}

/// What became of a prompt sent to the harness, in the order reported. A sender dropped before
/// [`Self::Finished`] means the prompt was never sent or its turn failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::ai) enum PromptReceipt {
    /// The agent has the prompt.
    Started,
    /// The prompt's turn ended without an error, or a running turn took it as a steer.
    Finished,
}

impl ExternalHarnessPrompt {
    pub(super) fn new(
        text: String,
        attachments: Vec<AgentAttachment>,
        participant_id: ParticipantId,
        base: Option<BaseUserQuery>,
        commit_attribution: bool,
    ) -> Self {
        let mut query = base
            .unwrap_or_else(|| BaseUserQuery::unattributed("shared_session_author_unavailable"))
            .to_proto();
        // The base retains raw text when a displayed queue row is relayed again.
        if query.query.is_empty() {
            query.query = text;
        }
        let base = BaseUserQuery::from_proto(query);
        Self {
            text: base.format_third_party_prompt("", commit_attribution),
            attachments,
            participant_id,
            base: Some(base),
            receipt: None,
        }
    }
}

/// A request to interrupt the turn an external harness is running, relayed to that harness.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExternalHarnessCancel;

impl BlocklistAIController {
    pub(crate) fn set_harness_commit_attribution(&mut self, enabled: bool) {
        self.harness_commit_attribution = enabled;
    }

    #[cfg(feature = "local_tty")]
    pub(crate) fn harness_commit_attribution(&self) -> bool {
        self.harness_commit_attribution
    }

    /// Diverts prompts injected into the bound native conversation to an external harness.
    /// Shared-session prompts that were queued for the conversation before the sink existed
    /// (the conversation is bound at driver construction, long before the harness is up) are
    /// relayed first, in arrival order, so the harness sees them ahead of anything injected
    /// later. The native setup barrier is left in place: nothing may dispatch from the queue
    /// to Warp's agent while the harness owns the conversation.
    pub(in crate::ai) fn set_external_harness_prompt_sink(
        &mut self,
        sink: async_channel::Sender<ExternalHarnessPrompt>,
        ctx: &mut ModelContext<Self>,
    ) {
        if let Some(conversation_id) = self.native_prompt_conversation_id {
            self.relay_queued_shared_session_prompts(conversation_id, &sink, ctx);
        }
        self.external_harness_prompt_sink = Some(sink);
    }

    /// Diverts cancellations of the bound native conversation to the external harness driving
    /// it, which interrupts its agent's turn over its own protocol instead of the terminal.
    pub(crate) fn set_external_harness_cancel_sink(
        &mut self,
        sink: async_channel::Sender<ExternalHarnessCancel>,
    ) {
        self.external_harness_cancel_sink = Some(sink);
    }

    /// Drops both harness sinks. Prompts and cancellations for the bound conversation then take
    /// the native paths again (queueing, or the terminal interrupt), which is what remains once
    /// the harness's turn driver has stopped.
    pub(in crate::ai) fn release_external_harness_sinks(&mut self) {
        self.external_harness_prompt_sink = None;
        self.external_harness_cancel_sink = None;
    }

    /// Whether a running external harness owns `conversation_id`'s turns, so a cancellation
    /// must go to it rather than to the terminal.
    fn is_cancelled_via_external_harness(
        &self,
        conversation_id: AIConversationId,
        ctx: &ModelContext<Self>,
    ) -> bool {
        self.native_prompt_conversation_id == Some(conversation_id)
            && self
                .external_harness_cancel_sink
                .as_ref()
                .is_some_and(|sink| !sink.is_closed())
            && BlocklistAIHistoryModel::as_ref(ctx)
                .conversation(&conversation_id)
                .is_some_and(|conversation| {
                    conversation.driver() == ConversationDriver::ExternalHarness
                })
    }

    /// Hands a cancellation of `conversation_id` to the external harness driving it. Returns
    /// `false` when no running harness owns the conversation (including a harness whose turn
    /// driver has already stopped), in which case the caller cancels it itself.
    pub(crate) fn cancel_via_external_harness(
        &self,
        conversation_id: AIConversationId,
        ctx: &mut ModelContext<Self>,
    ) -> bool {
        if !self.is_cancelled_via_external_harness(conversation_id, ctx) {
            return false;
        }
        let Some(sink) = &self.external_harness_cancel_sink else {
            return false;
        };
        log::info!(
            "event=cancel_routed_to_external_harness task_id={:?} terminal_id={:?} conversation_id={conversation_id}",
            self.ambient_agent_task_id,
            self.terminal_surface_id,
        );
        if sink.try_send(ExternalHarnessCancel).is_err() {
            log::info!(
                "event=cancel_fell_back_to_native task_id={:?} terminal_id={:?} conversation_id={conversation_id} reason=harness_stopped",
                self.ambient_agent_task_id,
                self.terminal_surface_id,
            );
            return false;
        }
        true
    }

    /// Ends the harness-driven turn open on `stream_id` as a cancellation, the way an
    /// interrupted native request ends: its exchanges finish as cancelled and the conversation
    /// status follows `reason` (a follow-up that cut the turn short keeps it `InProgress`; an
    /// interrupt marks it `Cancelled`). Viewers see the stream finish.
    pub(in crate::ai) fn cancel_external_harness_turn(
        &mut self,
        stream_id: &ResponseStreamId,
        reason: CancellationReason,
        ctx: &mut ModelContext<Self>,
    ) {
        let Some(conversation_id) =
            BlocklistAIHistoryModel::as_ref(ctx).conversation_for_response_stream(stream_id)
        else {
            log::warn!("No conversation for external harness response stream {stream_id:?}");
            return;
        };
        let finished = ResponseEvent {
            r#type: Some(response_event::Type::Finished(StreamFinished {
                reason: Some(stream_finished::Reason::Done(stream_finished::Done {})),
                ..Default::default()
            })),
        };
        self.tee_response_event_to_viewers(&finished, conversation_id, ctx);
        let terminal_surface_id = self.terminal_surface_id;
        BlocklistAIHistoryModel::handle(ctx).update(ctx, |history, ctx| {
            history.mark_response_stream_cancelled(
                stream_id,
                conversation_id,
                terminal_surface_id,
                reason,
                ctx,
            );
        });
    }

    /// Ends the harness-driven turn open on `stream_id` with a recognized user-facing error,
    /// completing the stream directly so it bypasses `StreamFinished::Reason::InternalError`'s
    /// generic wrapper while still sending a terminal event to shared-session viewers.
    pub(in crate::ai) fn fail_external_harness_turn(
        &mut self,
        stream_id: &ResponseStreamId,
        error: RenderableAIError,
        ctx: &mut ModelContext<Self>,
    ) {
        let Some(conversation_id) =
            BlocklistAIHistoryModel::as_ref(ctx).conversation_for_response_stream(stream_id)
        else {
            log::warn!("No conversation for external harness response stream {stream_id:?}");
            return;
        };
        let finished = ResponseEvent {
            r#type: Some(response_event::Type::Finished(StreamFinished {
                reason: Some(stream_finished::Reason::InternalError(
                    stream_finished::InternalError {
                        message: error.to_string(),
                    },
                )),
                ..Default::default()
            })),
        };
        self.tee_response_event_to_viewers(&finished, conversation_id, ctx);
        let terminal_surface_id = self.terminal_surface_id;
        BlocklistAIHistoryModel::handle(ctx).update(ctx, |history, ctx| {
            history.mark_response_stream_completed_with_error(
                error,
                /*recovery_pending*/ false,
                stream_id,
                conversation_id,
                terminal_surface_id,
                ctx,
            );
        });
    }

    /// Marks `conversation_id` cancelled when an interrupt arrives with no turn to cut short.
    pub(in crate::ai) fn mark_external_harness_conversation_cancelled(
        &self,
        conversation_id: AIConversationId,
        ctx: &mut ModelContext<Self>,
    ) {
        let terminal_surface_id = self.terminal_surface_id;
        BlocklistAIHistoryModel::handle(ctx).update(ctx, |history, ctx| {
            history.update_conversation_status(
                terminal_surface_id,
                conversation_id,
                ConversationStatus::Cancelled,
                ctx,
            );
        });
    }

    /// Shows `prompt` as queued on `conversation_id` while the harness waits to send it, so
    /// viewers see it is pending. Returns the row to remove once it is sent.
    pub(in crate::ai) fn show_external_harness_prompt_queued(
        &self,
        conversation_id: AIConversationId,
        prompt: &ExternalHarnessPrompt,
        ctx: &mut ModelContext<Self>,
    ) -> QueuedQueryId {
        let row = QueuedQuery::new_shared_session_prompt(
            prompt.text.clone(),
            prompt.participant_id.clone(),
            prompt.attachments.clone(),
            prompt.base.clone(),
        );
        QueuedQueryModel::handle(ctx)
            .update(ctx, |queue, ctx| queue.append(conversation_id, row, ctx))
    }

    pub(in crate::ai) fn hide_external_harness_prompt_queued(
        &self,
        conversation_id: AIConversationId,
        query_id: QueuedQueryId,
        ctx: &mut ModelContext<Self>,
    ) {
        QueuedQueryModel::handle(ctx).update(ctx, |queue, ctx| {
            queue.remove_fired_row(conversation_id, query_id, ctx);
        });
    }

    fn relay_queued_shared_session_prompts(
        &self,
        conversation_id: AIConversationId,
        sink: &async_channel::Sender<ExternalHarnessPrompt>,
        ctx: &mut ModelContext<Self>,
    ) {
        let queued: Vec<_> = QueuedQueryModel::as_ref(ctx)
            .queue(conversation_id)
            .iter()
            .filter_map(|row| {
                let (participant_id, attachments) = row.shared_session_prompt()?;
                Some((
                    row.id(),
                    ExternalHarnessPrompt::new(
                        row.text().to_owned(),
                        attachments.to_vec(),
                        participant_id.clone(),
                        row.base_user_query().cloned(),
                        self.harness_commit_attribution,
                    ),
                ))
            })
            .collect();
        if queued.is_empty() {
            return;
        }
        log::info!(
            "event=queued_injections_relayed_to_external_harness task_id={:?} terminal_id={:?} conversation_id={conversation_id} count={}",
            self.ambient_agent_task_id,
            self.terminal_surface_id,
            queued.len(),
        );
        QueuedQueryModel::handle(ctx).update(ctx, |queue, ctx| {
            for (query_id, prompt) in queued {
                if sink.try_send(prompt).is_err() {
                    report_error!(
                        "Dropped a queued shared-session prompt because the external harness is not accepting prompts",
                        extra: { "conversation_id" => %conversation_id, "query_id" => ?query_id }
                    );
                }
                queue.remove_fired_row(conversation_id, query_id, ctx);
            }
        });
    }

    /// Opens a harness-driven turn on `conversation_id`: registers an exchange with no inputs
    /// for a fresh response stream, marks the conversation in progress, and applies the locally
    /// minted `StreamInit`. The harness must add the user query and task messages through
    /// [`Self::apply_external_harness_event`], as the MAA server does.
    pub(crate) fn begin_external_harness_turn(
        &mut self,
        conversation_id: AIConversationId,
        run_id: Option<String>,
        ctx: &mut ModelContext<Self>,
    ) -> Result<ExternalHarnessTurn, UpdateHistoryError> {
        let history = BlocklistAIHistoryModel::handle(ctx);
        let (conversation_token, root_task_id) = {
            let conversation = history
                .as_ref(ctx)
                .conversation(&conversation_id)
                .ok_or(UpdateHistoryError::ConversationNotFound(conversation_id))?;
            (
                conversation
                    .server_conversation_token()
                    .map(|token| token.as_str().to_string())
                    .unwrap_or_else(|| Uuid::new_v4().to_string()),
                conversation.get_root_task_id().clone(),
            )
        };
        let request_id = Uuid::new_v4().to_string();
        let init = StreamInit {
            conversation_id: conversation_token,
            request_id: request_id.clone(),
            run_id: run_id.unwrap_or_default(),
        };
        let stream_id = ResponseStreamId::for_shared_session(&init);

        let scope = ResolvedTeamScope::from_scope(&self.team_context(ctx));
        let request_input = RequestInput::for_task(
            vec![],
            root_task_id,
            &self.active_session,
            self.get_current_response_initiator(),
            conversation_id,
            self.terminal_surface_id,
            &scope,
            ctx,
        );
        let terminal_surface_id = self.terminal_surface_id;
        history.update(ctx, |history, ctx| {
            history
                .set_driver_for_conversation(conversation_id, ConversationDriver::ExternalHarness);
            history.update_conversation_for_new_request_input(
                request_input,
                stream_id.clone(),
                terminal_surface_id,
                ctx,
            )?;
            history.update_conversation_status(
                terminal_surface_id,
                conversation_id,
                ConversationStatus::InProgress,
                ctx,
            );
            history.set_active_conversation_id(conversation_id, terminal_surface_id, ctx);
            Ok::<_, UpdateHistoryError>(())
        })?;

        self.apply_response_event(
            &stream_id,
            conversation_id,
            ResponseEvent {
                r#type: Some(response_event::Type::Init(init)),
            },
            None,
            ctx,
        );

        Ok(ExternalHarnessTurn {
            stream_id,
            request_id,
        })
    }

    /// Applies a harness-authored response event to the turn open on `stream_id`.
    pub(in crate::ai) fn apply_external_harness_event(
        &mut self,
        stream_id: &ResponseStreamId,
        event: ResponseEvent,
        ctx: &mut ModelContext<Self>,
    ) {
        let Some(conversation_id) =
            BlocklistAIHistoryModel::as_ref(ctx).conversation_for_response_stream(stream_id)
        else {
            log::warn!("No conversation for external harness response stream {stream_id:?}");
            return;
        };
        self.apply_response_event(stream_id, conversation_id, event, None, ctx);
    }
}

#[cfg(test)]
#[path = "external_harness_tests.rs"]
mod tests;
