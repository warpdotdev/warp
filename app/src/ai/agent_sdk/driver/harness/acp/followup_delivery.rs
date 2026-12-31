use std::sync::Arc;

use ai_types::AmbientAgentTaskId;
use async_channel::Sender;
use warpui::r#async::executor::Background;

use crate::server::server_api::ServerApi;
use crate::server::server_api::ai::DeliveredAgentInputs;

/// Returns a channel that confirms delivery to the server of every batch of follow-up IDs sent
/// on it. Batches already sent are still confirmed after the sender is dropped.
pub(super) fn connect(
    server: Arc<ServerApi>,
    task_id: AmbientAgentTaskId,
    background: &Arc<Background>,
) -> Sender<Vec<String>> {
    let (delivered, batches) = async_channel::unbounded();
    background
        .spawn(async move {
            while let Ok(followup_ids) = batches.recv().await {
                let inputs = DeliveredAgentInputs {
                    followup_ids,
                    ..Default::default()
                };
                if let Err(error) = server
                    .confirm_agent_inputs_delivered_for_task(&task_id, &inputs)
                    .await
                {
                    log::warn!(
                        "Failed to confirm delivery for {} follow-up(s): {error:#}",
                        inputs.followup_ids.len()
                    );
                }
            }
        })
        .detach();
    delivered
}

#[cfg(test)]
#[path = "followup_delivery_tests.rs"]
mod tests;
