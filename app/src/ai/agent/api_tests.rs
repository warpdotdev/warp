use warp_core::channel::{Channel, ChannelState};

use super::{RequestParams, ServerConversationToken};
use crate::ai::agent::ServerOutputId;
use crate::server::ids::ServerId;
use crate::server::team_scope::RequestTeamScope;
use crate::workspaces::user_workspaces::{TeamContextForOperation, TeamlessScopeForTest};

#[test]
fn conversation_tokens_validate_only_for_writes() {
    for id in [
        "7d444840-9dc0-4f19-b4c7-527dbe83cf5a",
        "01932b51-d50d-7db0-80ec-845085503088",
        "7D444840-9DC0-4F19-B4C7-527DBE83CF5A",
    ] {
        assert!(
            ServerConversationToken::new(id.to_owned())
                .validate_for_write()
                .is_ok()
        );
    }
    for id in [
        "",
        "test-convo",
        "urn:uuid:7d444840-9dc0-4f19-b4c7-527dbe83cf5a",
        "{7d444840-9dc0-4f19-b4c7-527dbe83cf5a}",
        "7d4448409dc04f19b4c7527dbe83cf5a",
    ] {
        let token = ServerConversationToken::new(id.to_owned());
        assert_eq!(token.as_str(), id);
        assert!(token.validate_for_write().is_err());
    }
}

#[test]
fn debugging_payload_is_link_on_dogfood_channels() {
    let token = ServerConversationToken::new("conversation-token".to_owned());
    let request_id = ServerOutputId::new("request-id".to_owned());
    let expected_link = format!(
        "{}/debug/maa/conversation-token",
        ChannelState::server_root_url()
    );

    for channel in [Channel::Dev, Channel::Local] {
        assert_eq!(
            token.debugging_payload_for_channel(None, channel),
            expected_link
        );
        assert_eq!(
            token.debugging_payload_for_channel(Some(&request_id), channel),
            format!("{expected_link}?request=request-id")
        );
    }
}

#[test]
fn debugging_payload_is_id_on_non_dogfood_channels() {
    let token = ServerConversationToken::new("conversation-token".to_owned());
    let request_id = ServerOutputId::new("request-id".to_owned());

    for channel in [
        Channel::Stable,
        Channel::Preview,
        Channel::Integration,
        Channel::Oss,
    ] {
        assert_eq!(
            token.debugging_payload_for_channel(None, channel),
            "{\"conversation_id\":\"conversation-token\"}"
        );
        assert_eq!(
            token.debugging_payload_for_channel(Some(&request_id), channel),
            "{\"request_id\":\"request-id\",\"conversation_id\":\"conversation-token\"}"
        );
    }
}

/// [`RequestParams::new`] resolves `member_byo_credentials_allowed` from a real scope; this
/// test-only constructor has none to give, so it has to default to the safe answer for a
/// credential gate: not permitted. The scope-driven behaviour itself --
/// `UserWorkspaces::are_member_byo_keys_allowed`/`are_member_byo_endpoints_allowed` gating
/// `RequestParams::api_keys`/`custom_model_providers` by the requesting window's team, with
/// AWS Bedrock/GEAP credentials surviving regardless -- is covered where that policy lives: the
/// `member_byo_policy_*` tests in `workspaces::user_workspaces::user_workspaces_tests`.
#[test]
fn request_params_do_not_allow_member_credentials_until_the_policy_has_been_applied() {
    assert!(!RequestParams::new_for_test().member_byo_credentials_allowed);
}

/// The team header a request sends is whatever its scope named, including when that is no team
/// at all -- a scope resolving to `None` must send no team rather than fall back to one.
#[test]
fn request_team_scope_sends_the_team_its_scope_named() {
    let team_uid = ServerId::from(7);
    let scope = TeamContextForOperation::new_for_test(team_uid);

    assert_eq!(
        RequestTeamScope::from_scope(&scope).team_uid(),
        Some(team_uid)
    );
    assert_eq!(
        RequestTeamScope::from_scope(&TeamlessScopeForTest).team_uid(),
        None
    );
}
