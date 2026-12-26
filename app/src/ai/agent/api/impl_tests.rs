use ai::llm_id::LLMId;
use warp_features::FeatureFlag;
use warp_multi_agent_api as api;
use warp_util::host_id::HostId;

use super::{
    api_keys_with_warp_credit_fallback_setting, get_supported_cli_agent_tools, get_supported_tools,
    supports_orchestration_v2,
};
use crate::ai::agent::api::RequestParams;
use crate::ai::blocklist::SessionContext;
use crate::terminal::model::session::SessionType;

fn request_params_with_ask_user_question_enabled(ask_user_question_enabled: bool) -> RequestParams {
    let model = LLMId::from("test-model");

    RequestParams {
        input: vec![],
        conversation_token: None,
        forked_from_conversation_token: None,
        ambient_agent_task_id: None,
        tasks: vec![],
        existing_suggestions: None,
        metadata: None,
        session_context: SessionContext::new_for_test(),
        model: model.clone(),
        coding_model: model.clone(),
        cli_agent_model: model.clone(),
        computer_use_model: model,
        is_memory_enabled: false,
        warp_drive_context_enabled: false,
        context_window_limit: None,
        mcp_context: None,
        planning_enabled: true,
        should_redact_secrets: false,
        member_byo_credentials_allowed: false,
        api_keys: None,
        custom_model_providers: None,
        custom_model_routers: None,
        allow_use_of_warp_credits: false,
        skip_chatgpt_subscription: false,
        autonomy_level: api::AutonomyLevel::Supervised,
        isolation_level: api::IsolationLevel::None,
        web_search_enabled: false,
        computer_use_enabled: false,
        ask_user_question_enabled,
        research_agent_enabled: false,
        orchestration_enabled: false,
        supported_tools_override: None,
        parent_agent_id: None,
        agent_name: None,
        #[cfg(not(target_family = "wasm"))]
        native_first_turn_send: None,
    }
}

fn request_params_for_remote(host_id: Option<HostId>) -> RequestParams {
    let mut params = request_params_with_ask_user_question_enabled(false);
    params.session_context =
        SessionContext::new_with_session_type_for_test(Some(SessionType::WarpifiedRemote {
            host_id,
        }));
    params
}

#[test]
fn api_keys_with_warp_credit_fallback_setting_returns_none_without_keys_or_fallback() {
    let api_keys = api_keys_with_warp_credit_fallback_setting(None, false, false);

    assert!(api_keys.is_none());
}

#[test]
fn api_keys_with_warp_credit_fallback_setting_creates_fallback_only_api_keys() {
    let api_keys = api_keys_with_warp_credit_fallback_setting(None, true, false)
        .expect("fallback setting should create ApiKeys");

    assert!(api_keys.allow_use_of_warp_credits);
    assert!(!api_keys.skip_chatgpt_subscription);
    assert!(api_keys.anthropic.is_empty());
    assert!(api_keys.openai.is_empty());
    assert!(api_keys.google.is_empty());
    assert!(api_keys.open_router.is_empty());
    assert!(api_keys.aws_credentials.is_none());
}

#[test]
fn api_keys_with_warp_credit_fallback_setting_preserves_existing_keys() {
    let api_keys = api_keys_with_warp_credit_fallback_setting(
        Some(api::request::settings::ApiKeys {
            anthropic: "anthropic-key".to_string(),
            ..Default::default()
        }),
        true,
        false,
    )
    .expect("existing ApiKeys should be preserved");

    assert_eq!(api_keys.anthropic, "anthropic-key");
    assert!(api_keys.allow_use_of_warp_credits);
    assert!(!api_keys.skip_chatgpt_subscription);
}

#[test]
fn api_keys_skip_chatgpt_subscription_creates_api_keys_when_none_exist() {
    let api_keys = api_keys_with_warp_credit_fallback_setting(None, false, true)
        .expect("skipping the ChatGPT subscription should create ApiKeys");

    assert!(api_keys.skip_chatgpt_subscription);
    assert!(!api_keys.allow_use_of_warp_credits);
    assert!(api_keys.openai.is_empty());
}

#[test]
fn api_keys_skip_chatgpt_subscription_follows_conversation_flag_on_existing_keys() {
    let existing = api::request::settings::ApiKeys {
        openai: "openai-key".to_string(),
        ..Default::default()
    };

    let skipped = api_keys_with_warp_credit_fallback_setting(Some(existing.clone()), false, true)
        .expect("existing ApiKeys should be preserved");
    assert!(skipped.skip_chatgpt_subscription);
    assert_eq!(skipped.openai, "openai-key");

    let not_skipped = api_keys_with_warp_credit_fallback_setting(Some(existing), false, false)
        .expect("existing ApiKeys should be preserved");
    assert!(!not_skipped.skip_chatgpt_subscription);
}

#[test]
fn supports_orchestration_v2_matches_request_orchestration_setting() {
    assert!(supports_orchestration_v2(true));
    assert!(!supports_orchestration_v2(false));
}

#[test]
fn supported_tools_include_orchestration_tools_when_orchestration_enabled() {
    let mut params = request_params_with_ask_user_question_enabled(false);
    params.orchestration_enabled = true;

    let supported_tools = get_supported_tools(&params);

    assert!(supported_tools.contains(&api::ToolType::RunAgents));
    assert!(supported_tools.contains(&api::ToolType::SendMessageToAgent));
}

#[test]
fn supported_tools_omit_orchestration_tools_when_orchestration_disabled() {
    let params = request_params_with_ask_user_question_enabled(false);
    let supported_tools = get_supported_tools(&params);

    assert!(!supported_tools.contains(&api::ToolType::RunAgents));
    assert!(!supported_tools.contains(&api::ToolType::SendMessageToAgent));
}
#[test]
fn supported_tools_omits_ask_user_question_when_disabled() {
    let params = request_params_with_ask_user_question_enabled(false);
    let supported_tools = get_supported_tools(&params);

    assert!(!supported_tools.contains(&api::ToolType::AskUserQuestion));
}

#[test]
fn supported_tools_includes_ask_user_question_when_enabled_and_feature_flag_is_enabled() {
    if !FeatureFlag::AskUserQuestion.is_enabled() {
        return;
    }

    let params = request_params_with_ask_user_question_enabled(true);
    let supported_tools = get_supported_tools(&params);

    assert!(supported_tools.contains(&api::ToolType::AskUserQuestion));
}

#[test]
fn supported_tools_include_upload_artifact_when_feature_flag_is_enabled() {
    let _flag = FeatureFlag::ArtifactCommand.override_enabled(true);
    let params = request_params_with_ask_user_question_enabled(false);
    let supported_tools = get_supported_tools(&params);

    assert!(supported_tools.contains(&api::ToolType::UploadFileArtifact));
}

#[test]
fn supported_tools_omit_upload_artifact_when_feature_flag_is_disabled() {
    let _flag = FeatureFlag::ArtifactCommand.override_enabled(false);
    let params = request_params_with_ask_user_question_enabled(false);
    let supported_tools = get_supported_tools(&params);

    assert!(!supported_tools.contains(&api::ToolType::UploadFileArtifact));
}

#[test]
fn remote_supported_tools_include_search_codebase_when_connected_and_feature_flag_is_enabled() {
    let _flag = FeatureFlag::RemoteCodebaseIndexing.override_enabled(true);
    let params = request_params_for_remote(Some(HostId::new("host".to_string())));
    let supported_tools = get_supported_tools(&params);
    let supported_cli_agent_tools = get_supported_cli_agent_tools(&params);

    assert!(supported_tools.contains(&api::ToolType::SearchCodebase));
    assert!(supported_cli_agent_tools.contains(&api::ToolType::SearchCodebase));
}
#[test]
fn remote_supported_tools_omit_search_codebase_when_feature_flag_is_disabled() {
    let _flag = FeatureFlag::RemoteCodebaseIndexing.override_enabled(false);
    let params = request_params_for_remote(Some(HostId::new("host".to_string())));
    let supported_tools = get_supported_tools(&params);
    let supported_cli_agent_tools = get_supported_cli_agent_tools(&params);

    assert!(!supported_tools.contains(&api::ToolType::SearchCodebase));
    assert!(!supported_cli_agent_tools.contains(&api::ToolType::SearchCodebase));
}

#[test]
fn remote_supported_tools_omit_search_codebase_when_remote_is_not_connected() {
    let _flag = FeatureFlag::RemoteCodebaseIndexing.override_enabled(true);
    let params = request_params_for_remote(None);
    let supported_tools = get_supported_tools(&params);
    let supported_cli_agent_tools = get_supported_cli_agent_tools(&params);

    assert!(!supported_tools.contains(&api::ToolType::SearchCodebase));
    assert!(!supported_cli_agent_tools.contains(&api::ToolType::SearchCodebase));
}

#[test]
fn supported_tools_gate_narration_behind_feature_flag_and_cloud_run() {
    let _cu = FeatureFlag::AgentModeComputerUse.override_enabled(true);
    let _rec = FeatureFlag::VideoRecording.override_enabled(true);
    let _win_rec = FeatureFlag::WindowsVideoRecording.override_enabled(true);

    let mut params = request_params_with_ask_user_question_enabled(false);
    params.computer_use_enabled = true;
    params.ambient_agent_task_id = Some("0195f7a4-5c3e-7000-8000-000000000001".parse().unwrap());

    {
        let _narration = FeatureFlag::ComputerUseNarration.override_enabled(false);
        let tools = get_supported_tools(&params);
        assert!(tools.contains(&api::ToolType::StartRecording));
        assert!(tools.contains(&api::ToolType::StopRecording));
        assert!(!tools.contains(&api::ToolType::Narrate));
    }

    {
        let _narration = FeatureFlag::ComputerUseNarration.override_enabled(true);
        let tools = get_supported_tools(&params);
        assert!(tools.contains(&api::ToolType::Narrate));

        params.ambient_agent_task_id = None;
        let local_tools = get_supported_tools(&params);
        assert!(local_tools.contains(&api::ToolType::StartRecording));
        assert!(!local_tools.contains(&api::ToolType::Narrate));
    }
}

#[test]
fn supported_tools_gate_run_code_behind_flag_and_local_session() {
    let local_params = request_params_with_ask_user_question_enabled(false);
    let remote_params = request_params_for_remote(Some(HostId::new("host-1".to_string())));

    {
        let _flag = FeatureFlag::AgentCodeMode.override_enabled(false);
        assert!(!get_supported_tools(&local_params).contains(&api::ToolType::RunCode));
        assert!(!get_supported_tools(&remote_params).contains(&api::ToolType::RunCode));
    }

    {
        let _flag = FeatureFlag::AgentCodeMode.override_enabled(true);
        assert!(get_supported_tools(&local_params).contains(&api::ToolType::RunCode));
        assert!(!get_supported_tools(&remote_params).contains(&api::ToolType::RunCode));
    }
}
