use serde::Serialize;
use warp_core::channel::{Channel, ChannelState};

use crate::ServerOutputId;

/// Unique, server-generated conversation-scoped token to be roundtripped to the API when sending
/// requests that follow-up within a given conversation.
#[derive(Serialize, Debug, Clone, PartialEq, Eq, Hash)]
pub struct ServerConversationToken(String);

impl ServerConversationToken {
    pub fn new(id: String) -> Self {
        Self(id)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn debug_link(&self) -> String {
        format!(
            "{}/debug/maa/{}",
            ChannelState::server_root_url(),
            self.as_str()
        )
    }

    pub fn debugging_payload(&self, request_id: Option<&ServerOutputId>) -> String {
        self.debugging_payload_for_channel(request_id, ChannelState::channel())
    }

    pub fn debugging_payload_for_channel(
        &self,
        request_id: Option<&ServerOutputId>,
        channel: Channel,
    ) -> String {
        if channel.is_dogfood() {
            match request_id {
                Some(request_id) => format!("{}?request={request_id}", self.debug_link()),
                None => self.debug_link(),
            }
        } else {
            match request_id {
                Some(request_id) => format!(
                    "{{\"request_id\":\"{request_id}\",\"conversation_id\":\"{}\"}}",
                    self.as_str()
                ),
                None => format!("{{\"conversation_id\":\"{}\"}}", self.as_str()),
            }
        }
    }

    pub fn conversation_link(&self) -> String {
        format!(
            "{}/conversation/{}",
            ChannelState::server_root_url(),
            self.as_str()
        )
    }
}

impl std::fmt::Display for ServerConversationToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl From<ServerConversationToken> for String {
    fn from(value: ServerConversationToken) -> Self {
        value.0
    }
}

// Conversions between AI ServerConversationToken and protocol ServerConversationToken
impl From<session_sharing_protocol::common::ServerConversationToken> for ServerConversationToken {
    fn from(token: session_sharing_protocol::common::ServerConversationToken) -> Self {
        Self(token.to_string())
    }
}

impl TryFrom<ServerConversationToken>
    for session_sharing_protocol::common::ServerConversationToken
{
    type Error = uuid::Error;

    fn try_from(token: ServerConversationToken) -> Result<Self, Self::Error> {
        token.as_str().parse()
    }
}
