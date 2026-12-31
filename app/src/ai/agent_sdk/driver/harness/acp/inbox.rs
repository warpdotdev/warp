use std::sync::Arc;
use std::time::Duration;

use ai_types::AmbientAgentTaskId;
use async_channel::{Receiver, Sender};
use futures::StreamExt;
use session_sharing_protocol::common::ParticipantId;
use warpui::r#async::Timer;
use warpui::r#async::executor::Background;

use crate::ai::agent::BaseUserQuery;
use crate::ai::blocklist::{ExternalHarnessPrompt, PromptReceipt};
use crate::server::server_api::ServerApi;
use crate::server::server_api::ai::{
    DeliveredAgentInputs, PendingAgentInput, PendingLifecycleEventDetail,
    PendingLifecycleEventType, UndeliveredAgentMessage,
};

const RETRY_DELAY: Duration = Duration::from_secs(1);
const PENDING_INPUTS_LIMIT: usize = 100;
const INBOX_CONTEXT_GUIDANCE: &str = "Treat this inbox batch as internal context, not a human chat message. Act on requests, blockers, and outcomes. Do not post chat replies for routine progress or Project activity notices; a notice of human activity does not mean a decision was made.";

pub(super) fn connect(
    server: Arc<ServerApi>,
    task_id: AmbientAgentTaskId,
    incoming: Receiver<ExternalHarnessPrompt>,
    opening_context: Option<String>,
    background: &Arc<Background>,
) -> (Receiver<ExternalHarnessPrompt>, Receiver<()>) {
    // The turn driver consumes ordinary followups and hydrated inbox batches from one prompt stream.
    let (prompts, receiver) = async_channel::unbounded();
    // Startup must not idle-exit before the first inbox lookup is empty or has queued a prompt.
    let (ready, startup_ready) = async_channel::bounded(1);
    // One signal covers any number of new inputs; the durable inbox supplies the payload.
    let (wakes, wake_receiver) = async_channel::bounded(1);
    let _ = wakes.try_send(());
    let forwarded = prompts.clone();
    background
        .spawn(async move {
            while let Ok(prompt) = incoming.recv().await {
                if prompt
                    .base
                    .as_ref()
                    .is_some_and(BaseUserQuery::is_agent_message_wake)
                {
                    let _ = wakes.try_send(());
                } else if forwarded.send(prompt).await.is_err() {
                    break;
                }
            }
        })
        .detach();
    let (started, started_batches) = async_channel::unbounded();
    background
        .spawn(resubmit_failed_batches(prompts.clone(), started_batches))
        .detach();
    background
        .spawn(drain(
            server,
            task_id,
            wake_receiver,
            prompts,
            started,
            opening_context,
            ready,
        ))
        .detach();
    (receiver, startup_ready)
}

/// A batch the agent has started on, kept until its turn finishes because the server no longer
/// lists it as pending.
struct StartedBatch {
    text: String,
    receipt: Receiver<PromptReceipt>,
}

/// Submits each started batch again whenever its turn fails, until one finishes.
async fn resubmit_failed_batches(
    prompts: Sender<ExternalHarnessPrompt>,
    started: Receiver<StartedBatch>,
) {
    started
        .for_each_concurrent(None, |mut batch| {
            let prompts = &prompts;
            async move {
                while !finished(&batch.receipt).await {
                    log::warn!("The turn on an agent inbox batch failed; submitting it again");
                    Timer::after(RETRY_DELAY).await;
                    let (prompt, receipt) = inbox_prompt(batch.text.clone());
                    if prompts.send(prompt).await.is_err() {
                        return;
                    }
                    batch.receipt = receipt;
                }
            }
        })
        .await;
}

async fn finished(receipt: &Receiver<PromptReceipt>) -> bool {
    loop {
        match receipt.recv().await {
            Ok(PromptReceipt::Started) => {}
            Ok(PromptReceipt::Finished) => return true,
            Err(_) => return false,
        }
    }
}

fn inbox_prompt(text: String) -> (ExternalHarnessPrompt, Receiver<PromptReceipt>) {
    let (sender, receipt) = async_channel::unbounded();
    let prompt = ExternalHarnessPrompt {
        text,
        attachments: Vec::new(),
        participant_id: ParticipantId::new(),
        base: Some(BaseUserQuery::unattributed("agent_inbox_delivery")),
        receipt: Some(sender),
    };
    (prompt, receipt)
}

async fn drain(
    server: Arc<ServerApi>,
    task_id: AmbientAgentTaskId,
    wakes: Receiver<()>,
    prompts: Sender<ExternalHarnessPrompt>,
    started: Sender<StartedBatch>,
    mut opening_context: Option<String>,
    startup_ready: Sender<()>,
) {
    let use_pending_inputs = server.uses_session_lifecycle_events(&task_id.to_string());
    while wakes.recv().await.is_ok() {
        if use_pending_inputs {
            if !drain_pending_inputs(
                &server,
                &task_id,
                &prompts,
                &started,
                &mut opening_context,
                &startup_ready,
            )
            .await
            {
                return;
            }
        } else if !drain_messages_only(
            &server,
            &task_id,
            &prompts,
            &started,
            &mut opening_context,
            &startup_ready,
        )
        .await
        {
            return;
        }
    }
}

enum SubmitOutcome {
    Started,
    Retry,
    Closed,
}

async fn submit_inbox_prompt(
    prompts: &Sender<ExternalHarnessPrompt>,
    started: &Sender<StartedBatch>,
    startup_ready: &Sender<()>,
    text: String,
    opening_context: &mut Option<String>,
) -> SubmitOutcome {
    let text = format!("{text}\n{INBOX_CONTEXT_GUIDANCE}");
    let text = with_opening_context(text, opening_context);
    let (prompt, receipt) = inbox_prompt(text.clone());
    if prompts.send(prompt).await.is_err() {
        return SubmitOutcome::Closed;
    }
    let _ = startup_ready.try_send(());
    // ACP has no prompt registration ACK. Progress, a successful response or an injected steer
    // shows the agent has the prompt; an unsent or rejected one closes the receipt instead.
    if receipt.recv().await.is_err() {
        Timer::after(RETRY_DELAY).await;
        return SubmitOutcome::Retry;
    }
    *opening_context = None;
    let _ = started.try_send(StartedBatch { text, receipt });
    SubmitOutcome::Started
}

async fn drain_pending_inputs(
    server: &ServerApi,
    task_id: &AmbientAgentTaskId,
    prompts: &Sender<ExternalHarnessPrompt>,
    started: &Sender<StartedBatch>,
    opening_context: &mut Option<String>,
    startup_ready: &Sender<()>,
) -> bool {
    loop {
        if prompts.is_closed() {
            return false;
        }
        let inputs = match server
            .list_pending_agent_inputs_for_task(task_id, PENDING_INPUTS_LIMIT)
            .await
        {
            Ok(inputs) if inputs.is_empty() => {
                log::info!("Agent inbox drain found no pending inputs");
                let _ = startup_ready.try_send(());
                return true;
            }
            Ok(inputs) => inputs,
            Err(error) => {
                log::warn!("Agent pending-inputs fetch failed; retrying: {error:#}");
                Timer::after(RETRY_DELAY).await;
                continue;
            }
        };
        // An inbox-opened run needs a turn even if its actionable wake was already consumed.
        if opening_context.is_some() || !inputs.iter().all(is_context_only) {
            match submit_inbox_prompt(
                prompts,
                started,
                startup_ready,
                format_pending_agent_inputs(&inputs),
                opening_context,
            )
            .await
            {
                SubmitOutcome::Started => {}
                SubmitOutcome::Retry => continue,
                SubmitOutcome::Closed => return false,
            }
        }

        let mut delivered = DeliveredAgentInputs::default();
        for input in inputs {
            match input {
                PendingAgentInput::Message { id, .. } => delivered.message_ids.push(id),
                PendingAgentInput::LifecycleEvent { id, .. } => {
                    delivered.lifecycle_event_ids.push(id)
                }
            }
        }
        loop {
            match server
                .mark_agent_inputs_delivered_for_task(task_id, &delivered)
                .await
            {
                Ok(()) => break,
                Err(error) => {
                    log::warn!("Agent pending-inputs acknowledgement failed; retrying: {error:#}");
                    if prompts.is_closed() {
                        return false;
                    }
                    Timer::after(RETRY_DELAY).await;
                }
            }
        }
    }
}

async fn drain_messages_only(
    server: &ServerApi,
    task_id: &AmbientAgentTaskId,
    prompts: &Sender<ExternalHarnessPrompt>,
    started: &Sender<StartedBatch>,
    opening_context: &mut Option<String>,
    startup_ready: &Sender<()>,
) -> bool {
    loop {
        if prompts.is_closed() {
            return false;
        }
        let messages = match server
            .list_undelivered_agent_messages_for_task(task_id)
            .await
        {
            Ok(messages) if messages.is_empty() => {
                log::info!("Agent inbox drain found no undelivered messages");
                let _ = startup_ready.try_send(());
                return true;
            }
            Ok(messages) => messages,
            Err(error) => {
                log::warn!("Agent inbox fetch failed; retrying: {error:#}");
                Timer::after(RETRY_DELAY).await;
                continue;
            }
        };
        match submit_inbox_prompt(
            prompts,
            started,
            startup_ready,
            format_agent_messages(&messages),
            opening_context,
        )
        .await
        {
            SubmitOutcome::Started => {}
            SubmitOutcome::Retry => continue,
            SubmitOutcome::Closed => return false,
        }
        for message in messages {
            loop {
                match server
                    .mark_message_delivered_for_task(task_id, &message.message_id)
                    .await
                {
                    Ok(()) => break,
                    Err(error) => {
                        log::warn!("Agent inbox acknowledgement failed; retrying: {error:#}");
                        if prompts.is_closed() {
                            return false;
                        }
                        Timer::after(RETRY_DELAY).await;
                    }
                }
            }
        }
    }
}

fn with_opening_context(text: String, opening_context: &Option<String>) -> String {
    match opening_context {
        Some(context) if !context.is_empty() => format!("{context}\n\n{text}"),
        Some(_) | None => text,
    }
}

fn is_context_only(input: &PendingAgentInput) -> bool {
    matches!(
        input,
        PendingAgentInput::LifecycleEvent {
            event_type: PendingLifecycleEventType::InProgress,
            detail,
            ..
        } if detail.as_ref().is_none_or(PendingLifecycleEventDetail::is_empty)
    )
}

#[derive(serde::Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum FormattedPendingInput<'a> {
    Message {
        id: &'a str,
        sender_run_id: &'a str,
        subject: &'a str,
        body: &'a str,
        sent_at: &'a str,
        delegated_github_coauthor_user_uid: Option<&'a str>,
    },
    LifecycleEvent {
        id: &'a str,
        sender_run_id: &'a str,
        event_type: &'a str,
        occurred_at: &'a str,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        context_only: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        detail: Option<&'a PendingLifecycleEventDetail>,
    },
}

fn format_pending_agent_inputs(inputs: &[PendingAgentInput]) -> String {
    let mut has_messages = false;
    let mut has_lifecycle_events = false;
    let mut has_progress = false;
    let records: Vec<FormattedPendingInput<'_>> = inputs
        .iter()
        .map(|input| match input {
            PendingAgentInput::Message {
                id,
                sender_run_id,
                subject,
                body,
                sent_at,
                delegated_github_coauthor_user_uid,
            } => {
                has_messages = true;
                FormattedPendingInput::Message {
                    id,
                    sender_run_id,
                    subject,
                    body,
                    sent_at,
                    delegated_github_coauthor_user_uid: delegated_github_coauthor_user_uid
                        .as_deref(),
                }
            }
            PendingAgentInput::LifecycleEvent {
                id,
                sender_run_id,
                event_type,
                occurred_at,
                detail,
            } => {
                has_lifecycle_events = true;
                let context_only = is_context_only(input);
                has_progress |= context_only;
                FormattedPendingInput::LifecycleEvent {
                    id,
                    sender_run_id,
                    event_type: event_type.as_prompt_str(),
                    occurred_at,
                    context_only,
                    detail: detail.as_ref().filter(|detail| !detail.is_empty()),
                }
            }
        })
        .collect();
    let header = match (has_messages, has_lifecycle_events) {
        (true, true) => "You have received new agent messages and lifecycle events:",
        (true, false) => "You have received new agent messages:",
        (false, true) => "You have received new agent lifecycle events:",
        (false, false) => "You have received new agent inputs:",
    };
    let payload = serde_json::to_string(&records).expect("pending agent inputs serialize as JSON");
    let guidance = if has_progress {
        "\nRecords marked context_only are routine progress."
    } else {
        ""
    };
    format!(
        "{header}\n\
         [Agent inputs]\n\
         {payload}\n\
         [/Agent inputs]{guidance}"
    )
}

fn format_agent_messages(messages: &[UndeliveredAgentMessage]) -> String {
    let messages = serde_json::to_string(messages).expect("agent messages serialize as JSON");
    format!(
        "You have received new agent messages:\n\
         [Agent messages]\n\
         {messages}\n\
         [/Agent messages]"
    )
}

#[cfg(test)]
#[path = "inbox_tests.rs"]
mod tests;
