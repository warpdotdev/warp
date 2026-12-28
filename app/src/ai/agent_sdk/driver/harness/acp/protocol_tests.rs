use serde_json::json;

use super::*;

#[test]
fn parses_pi_acp_initialize_response() {
    let response: InitializeResponse = serde_json::from_value(json!({
        "protocolVersion": 1,
        "agentInfo": { "name": "pi-acp", "title": "Pi", "version": "0.0.34" },
        "agentCapabilities": {
            "loadSession": true,
            "promptCapabilities": { "image": true, "audio": false, "embeddedContext": false },
            "mcpCapabilities": { "http": true, "sse": false },
        },
        "authMethods": [],
    }))
    .unwrap();

    assert_eq!(response.protocol_version, 1);
    assert_eq!(response.agent_info.unwrap().name, "pi-acp");
    let capabilities = response.agent_capabilities;
    assert!(capabilities.load_session);
    assert_eq!(
        capabilities.prompt_capabilities,
        PromptCapabilities {
            image: true,
            audio: false,
            embedded_context: false,
        }
    );
    assert_eq!(capabilities.extra["mcpCapabilities"]["http"], true);
}

#[test]
fn missing_capabilities_default_to_a_baseline_agent() {
    let response: InitializeResponse =
        serde_json::from_value(json!({ "protocolVersion": 1 })).unwrap();
    assert!(!response.agent_capabilities.load_session);
    assert_eq!(
        response.agent_capabilities.prompt_capabilities,
        PromptCapabilities::default()
    );
    assert!(response.agent_capabilities.extra.is_empty());

    let partial: InitializeResponse = serde_json::from_value(json!({
        "protocolVersion": 1,
        "agentCapabilities": { "promptCapabilities": { "image": true } },
    }))
    .unwrap();
    assert!(partial.agent_capabilities.prompt_capabilities.image);
    assert!(
        !partial
            .agent_capabilities
            .prompt_capabilities
            .embedded_context
    );
}

#[test]
fn embedded_resource_round_trips_in_wire_shape() {
    let block: ContentBlock = serde_json::from_value(json!({
        "type": "resource",
        "resource": { "uri": "file:///tmp/a.txt", "mimeType": "text/plain", "text": "hi" },
    }))
    .unwrap();
    assert_eq!(block.as_text(), "hi");
    let ContentBlock::Resource { resource } = &block else {
        panic!("expected a resource block");
    };
    assert_eq!(resource.uri, "file:///tmp/a.txt");
    assert_eq!(
        serde_json::to_value(&block).unwrap()["resource"]["mimeType"],
        "text/plain"
    );

    let blob: ContentBlock = serde_json::from_value(json!({
        "type": "resource",
        "resource": { "uri": "file:///tmp/a.bin", "blob": "AAEC" },
    }))
    .unwrap();
    assert_eq!(blob.as_text(), "file:///tmp/a.bin");
}

#[test]
fn parses_session_capabilities_from_claude_agent_acp() {
    let response: InitializeResponse = serde_json::from_value(json!({
        "protocolVersion": 1,
        "agentInfo": { "name": "@agentclientprotocol/claude-agent-acp", "version": "0.93.0" },
        "agentCapabilities": {
            "loadSession": true,
            "promptCapabilities": { "image": true, "embeddedContext": true },
            "sessionCapabilities": { "resume": {}, "list": {}, "close": {} },
        },
    }))
    .unwrap();

    let capabilities = response.agent_capabilities;
    assert!(capabilities.session_capabilities.supports_resume());
    assert!(!capabilities.extra.contains_key("sessionCapabilities"));
}

#[test]
fn agents_that_announce_no_resume_cannot_resume() {
    for agent_capabilities in [
        json!({}),
        json!({ "sessionCapabilities": {} }),
        json!({ "sessionCapabilities": { "resume": null, "list": {} } }),
    ] {
        let response: InitializeResponse = serde_json::from_value(json!({
            "protocolVersion": 1,
            "agentCapabilities": agent_capabilities,
        }))
        .unwrap();
        assert!(
            !response
                .agent_capabilities
                .session_capabilities
                .supports_resume()
        );
    }
}

#[test]
fn agents_announce_whether_their_sessions_take_a_system_prompt() {
    let takes_system_prompt = |agent_capabilities| {
        let response: InitializeResponse = serde_json::from_value(json!({
            "protocolVersion": 1,
            "agentCapabilities": agent_capabilities,
        }))
        .unwrap();
        response
            .agent_capabilities
            .session_capabilities
            .supports_system_prompt()
    };

    // claude-agent-acp, which also takes the `override` mode.
    assert!(takes_system_prompt(json!({
        "sessionCapabilities": { "resume": {}, "systemPrompt": { "mode": { "override": {} } } },
    })));
    // codex-acp, which takes only the baseline `append` mode.
    assert!(takes_system_prompt(
        json!({ "sessionCapabilities": { "systemPrompt": {} } })
    ));
    assert!(!takes_system_prompt(json!({})));
    assert!(!takes_system_prompt(
        json!({ "sessionCapabilities": { "resume": {} } })
    ));
    assert!(!takes_system_prompt(
        json!({ "sessionCapabilities": { "systemPrompt": null } })
    ));
}

#[test]
fn a_claude_system_prompt_is_appended_for_this_launch_without_being_recorded() {
    assert_eq!(
        serde_json::to_value(SessionRequestMeta::claude_system_prompt(
            "system".to_owned()
        ))
        .unwrap(),
        json!({ "systemPrompt": { "append": "system", "snapshot": false } })
    );
}

#[test]
fn every_request_that_opens_a_session_can_carry_a_system_prompt() {
    let meta = || {
        Some(SessionRequestMeta::claude_system_prompt(
            "system".to_owned(),
        ))
    };
    let requests = [
        serde_json::to_value(NewSessionParams {
            cwd: "/workspace".to_owned(),
            mcp_servers: Vec::new(),
            meta: meta(),
        }),
        serde_json::to_value(ResumeSessionParams {
            session_id: "prior-session".to_owned(),
            cwd: "/workspace".to_owned(),
            mcp_servers: Vec::new(),
            meta: meta(),
        }),
        serde_json::to_value(LoadSessionParams {
            session_id: "prior-session".to_owned(),
            cwd: "/workspace".to_owned(),
            mcp_servers: Vec::new(),
            meta: meta(),
        }),
    ];

    for request in requests {
        let request = request.unwrap();
        assert_eq!(
            request["_meta"],
            json!({ "systemPrompt": { "append": "system", "snapshot": false } })
        );
        // claude-agent-acp drops the `_meta` prompt, and with it `snapshot`, when the
        // spec-level field is present.
        assert!(request.get("systemPrompt").is_none());
    }
}

#[test]
fn a_new_session_request_without_a_system_prompt_has_no_field_for_one() {
    let params = serde_json::to_value(NewSessionParams {
        cwd: "/workspace".to_owned(),
        mcp_servers: Vec::new(),
        meta: None,
    })
    .unwrap();

    assert_eq!(params, json!({ "cwd": "/workspace", "mcpServers": [] }));
}

#[test]
fn resume_response_becomes_the_session_it_reopened() {
    let response: ResumeSessionResponse = serde_json::from_value(json!({
        "configOptions": [{ "id": "model", "category": "model", "type": "select", "options": [] }],
        "_meta": { "adapter": "data" },
    }))
    .unwrap();

    let session = response.into_session("prior-session".to_owned());

    assert_eq!(session.session_id, "prior-session");
    assert_eq!(session.config_options.len(), 1);
    assert_eq!(session.meta["adapter"], "data");

    let empty: ResumeSessionResponse = serde_json::from_value(json!({})).unwrap();
    assert!(empty.into_session("s".to_owned()).config_options.is_empty());
}

#[test]
fn resume_request_names_the_session_cwd_and_servers() {
    let params = serde_json::to_value(ResumeSessionParams {
        session_id: "prior-session".to_owned(),
        cwd: "/workspace".to_owned(),
        mcp_servers: Vec::new(),
        meta: None,
    })
    .unwrap();

    assert_eq!(
        params,
        json!({ "sessionId": "prior-session", "cwd": "/workspace", "mcpServers": [] })
    );
}

#[test]
fn load_request_names_the_session_cwd_and_servers() {
    assert_eq!(METHOD_SESSION_LOAD, "session/load");
    let params = serde_json::to_value(LoadSessionParams {
        session_id: "prior-session".to_owned(),
        cwd: "/workspace".to_owned(),
        mcp_servers: vec![McpServer::Remote {
            kind: "http",
            name: "docs".to_owned(),
            url: "https://example.com/mcp".to_owned(),
            headers: Vec::new(),
        }],
        meta: None,
    })
    .unwrap();

    assert_eq!(
        params,
        json!({
            "sessionId": "prior-session",
            "cwd": "/workspace",
            "mcpServers": [{
                "type": "http",
                "name": "docs",
                "url": "https://example.com/mcp",
                "headers": [],
            }],
        })
    );
}

#[test]
fn load_response_becomes_the_session_it_reopened() {
    let response: Option<LoadSessionResponse> = serde_json::from_value(json!({
        "configOptions": [{ "id": "model", "category": "model", "type": "select", "options": [] }],
        "modes": { "currentModeId": "default", "availableModes": [] },
        "_meta": { "adapter": "data" },
    }))
    .unwrap();

    let session = response
        .unwrap_or_default()
        .into_session("prior-session".to_owned());

    assert_eq!(session.session_id, "prior-session");
    assert_eq!(session.config_options.len(), 1);
    assert_eq!(session.meta["adapter"], "data");

    // Agents on the original `session/load` answer with `null`.
    let null: Option<LoadSessionResponse> = serde_json::from_value(json!(null)).unwrap();
    let session = null.unwrap_or_default().into_session("s".to_owned());
    assert_eq!(session.session_id, "s");
    assert!(session.config_options.is_empty());
}

#[test]
fn steering_is_read_from_the_initialize_meta() {
    let advertised: InitializeResponse = serde_json::from_value(json!({
        "protocolVersion": 1,
        "agentCapabilities": {},
        "_meta": { "steering": { "supported": true } },
    }))
    .unwrap();
    assert!(advertised.supports_steering());

    let declined: InitializeResponse = serde_json::from_value(json!({
        "protocolVersion": 1,
        "_meta": { "steering": { "supported": false } },
    }))
    .unwrap();
    assert!(!declined.supports_steering());

    let silent: InitializeResponse =
        serde_json::from_value(json!({ "protocolVersion": 1 })).unwrap();
    assert!(!silent.supports_steering());

    // Inside `agentCapabilities` is not where the adapters put it.
    let misplaced: InitializeResponse = serde_json::from_value(json!({
        "protocolVersion": 1,
        "agentCapabilities": { "_meta": { "steering": { "supported": true } } },
    }))
    .unwrap();
    assert!(!misplaced.supports_steering());
}

#[test]
fn steering_outcomes_parse_with_a_fallback_for_unknown_ones() {
    let parse = |outcome: &str| {
        serde_json::from_value::<SteeringResponse>(json!({ "outcome": outcome }))
            .unwrap()
            .outcome
    };
    assert_eq!(parse("injected"), SteeringOutcome::Injected);
    assert_eq!(parse("startedNewTurn"), SteeringOutcome::StartedNewTurn);
    assert_eq!(parse("promptRequired"), SteeringOutcome::PromptRequired);
    assert_eq!(parse("failed"), SteeringOutcome::Failed);
    assert_eq!(parse("queued"), SteeringOutcome::Unknown);

    let params = serde_json::to_value(SteeringParams {
        session_id: "sess".to_owned(),
        prompt: vec![ContentBlock::Text {
            text: "hi".to_owned(),
        }],
        meta: SteeringMeta {
            steering: SteeringOptions {
                idle_behavior: SteeringIdleBehavior::PromptRequired,
            },
        },
    })
    .unwrap();
    assert_eq!(params["sessionId"], "sess");
    assert_eq!(
        params["_meta"]["steering"]["idleBehavior"],
        "promptRequired"
    );
}

#[test]
fn antigravity_preserves_input_that_already_includes_cached_reads() {
    let turn = AntigravityTurnUsage {
        input_tokens: Some(100),
        output_tokens: Some(10),
        cached_read_tokens: Some(90),
        thought_tokens: Some(3),
        total_tokens: Some(110),
    };

    let usage = warp_harness_usage::api::AntigravityUsage::from(turn);
    assert_eq!(usage.input_tokens, Some(100));
}

#[test]
fn usage_update_deserializes_antigravity_turn_usage_and_other_adapters() {
    let antigravity: SessionUpdateParams = serde_json::from_value(json!({
        "update": {
            "sessionUpdate": "usage_update",
            "used": 1250,
            "size": 1000000,
            "_meta": {
                "antigravity": {
                    "turnUsage": {
                        "inputTokens": 1000,
                        "outputTokens": 200,
                        "cachedReadTokens": 300,
                        "thoughtTokens": 50,
                        "totalTokens": 1250
                    }
                }
            }
        }
    }))
    .unwrap();
    let SessionUpdate::UsageUpdate { used, size, meta } = antigravity.update else {
        panic!("expected UsageUpdate");
    };
    assert_eq!(used, Some(1250));
    assert_eq!(size, Some(1_000_000));
    assert_eq!(
        antigravity_turn_usage(&meta).unwrap(),
        Some(AntigravityTurnUsage {
            input_tokens: Some(1000),
            output_tokens: Some(200),
            cached_read_tokens: Some(300),
            thought_tokens: Some(50),
            total_tokens: Some(1250),
        })
    );

    let partial: SessionUpdateParams = serde_json::from_value(json!({
        "update": {
            "sessionUpdate": "usage_update",
            "_meta": {
                "antigravity": {
                    "turnUsage": {
                        "inputTokens": 42,
                        "cachedReadTokens": null
                    }
                }
            }
        }
    }))
    .unwrap();
    let SessionUpdate::UsageUpdate { used, size, meta } = partial.update else {
        panic!("expected UsageUpdate");
    };
    assert_eq!(used, None);
    assert_eq!(size, None);
    assert_eq!(
        antigravity_turn_usage(&meta).unwrap(),
        Some(AntigravityTurnUsage {
            input_tokens: Some(42),
            ..Default::default()
        })
    );

    let plain: SessionUpdateParams = serde_json::from_value(json!({
        "update": {
            "sessionUpdate": "usage_update",
            "used": 1234,
            "size": 200000
        }
    }))
    .unwrap();
    let SessionUpdate::UsageUpdate { used, size, meta } = plain.update else {
        panic!("expected UsageUpdate");
    };
    assert_eq!(used, Some(1234));
    assert_eq!(size, Some(200_000));
    assert_eq!(antigravity_turn_usage(&meta).unwrap(), None);

    let config_update: SessionUpdateParams = serde_json::from_value(json!({
        "update": {
            "sessionUpdate": "config_option_update",
            "configOptions": [{
                "id": "model",
                "category": "model",
                "type": "select",
                "currentValue": "gemini-2.5-pro",
                "options": [{"value": "gemini-2.5-pro", "name": "Gemini 2.5 Pro"}]
            }]
        }
    }))
    .unwrap();
    let SessionUpdate::ConfigOptionUpdate { config_options } = config_update.update else {
        panic!("expected ConfigOptionUpdate");
    };
    assert_eq!(config_options.len(), 1);
    assert_eq!(
        config_options[0].current_value.as_deref(),
        Some("gemini-2.5-pro")
    );
}
