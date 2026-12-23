pub use warp_cli_agent_sessions::*;
use warpui::{EntityId, ModelContext, ModelHandle};

use crate::terminal::model_events::{ModelEvent, ModelEventDispatcher};

pub fn new_session_listener(
    terminal_view_id: EntityId,
    agent: CLIAgent,
    model_event_dispatcher: &ModelHandle<ModelEventDispatcher>,
    ctx: &mut ModelContext<listener::CLIAgentSessionListener>,
) -> listener::CLIAgentSessionListener {
    listener::CLIAgentSessionListener::new(
        terminal_view_id,
        agent,
        model_event_dispatcher,
        |event| match event {
            ModelEvent::PluggableNotification { title, body } => Some((title.as_deref(), body)),
            _ => None,
        },
        ctx,
    )
}
