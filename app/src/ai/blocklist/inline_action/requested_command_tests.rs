//! Unit tests for requested_command.rs

use std::rc::Rc;
use std::sync::Arc;

use ai_types::AIAgentActionId;
use parking_lot::FairMutex;
use warpui::elements::MouseStateHandle;
use warpui::platform::WindowStyle;
use warpui::{App, EntityId, ViewHandle};

use super::{
    RequestedActionViewType, RequestedCommandView, format_command_text, mcp_blocked_title_text,
    mcp_viewing_detail_title_text,
};
use crate::ai::agent::AIAgentExchangeId;
use crate::ai::blocklist::block::AutonomySettingSpeedbump;
use crate::ai::blocklist::hooks::test_utils::{action_model, hook_test_app};
use crate::ai::blocklist::model::AIBlockModel;
use crate::ai::blocklist::model::testing::FakeAIBlockModel;
use crate::ai::blocklist::{AIBlock, ClientIdentifiers};
use crate::terminal::TerminalModel;

#[test]
fn single_line_without_newline_is_unchanged_ascii() {
    let input = "echo hello world";
    let output = format_command_text(input);
    assert_eq!(output, input);
}

#[test]
fn single_line_without_newline_preserves_multibyte_characters() {
    let input = "echo 🚀✨";
    let output = format_command_text(input);
    assert_eq!(output, input);

    // Additional sanity check: string is valid UTF-8 and can be iterated by chars without panic
    let collected: String = output.chars().collect();
    assert_eq!(collected, output);
}

#[test]
fn truncates_at_first_newline_and_appends_ellipsis_when_more_content_exists() {
    let input = "cargo build\n--release";
    let output = format_command_text(input);
    assert_eq!(output, "cargo build…");
}

#[test]
fn truncates_at_first_newline_without_ellipsis_when_rest_is_whitespace() {
    let input = "git status\n   \t  ";
    let output = format_command_text(input);
    assert_eq!(output, "git status");
}

#[test]
fn does_not_split_multibyte_char_across_utf8_boundaries_when_newline_follows() {
    // The emoji is a multi-byte sequence; ensure truncation at the newline does not split it.
    let input = "echo 🧪\nthen do something";
    let output = format_command_text(input);
    assert_eq!(output, "echo 🧪…");

    // Validate resulting string is valid UTF-8 by iterating graphemes via chars
    let reconstructed: String = output.chars().collect();
    assert_eq!(reconstructed, output);
}

#[test]
fn preserves_combining_characters_when_newline_is_after_cluster() {
    // "e" + combining acute accent
    // Sanity checks that the formatter doesn't split this unicode sequence
    let composed = format!("{}{}", 'e', '\u{0301}');
    let input = format!("echo {composed}\nnext");
    let output = format_command_text(&input);
    assert_eq!(output, format!("echo {composed}…"));

    // Still valid UTF-8 and same when re-collected from chars
    let reconstructed: String = output.chars().collect();
    assert_eq!(reconstructed, output);
}

#[test]
fn newline_then_multibyte_results_in_ellipsis_only() {
    let input = "\n🚀";
    let output = format_command_text(input);
    assert_eq!(output, "…");

    // Sanity: output remains valid UTF-8
    let reconstructed: String = output.chars().collect();
    assert_eq!(reconstructed, output);
}

#[test]
fn mcp_blocked_title_surfaces_tool_and_server_when_known() {
    assert_eq!(
        mcp_blocked_title_text("create_issue", Some("github")),
        "OK if I call MCP tool create_issue on server github"
    );
}

#[test]
fn mcp_blocked_title_falls_back_to_tool_name_when_server_unknown() {
    assert_eq!(
        mcp_blocked_title_text("create_issue", None),
        "OK if I call MCP tool create_issue"
    );
}

#[test]
fn mcp_blocked_title_falls_back_to_generic_message_when_tool_name_empty() {
    assert_eq!(
        mcp_blocked_title_text("", Some("github")),
        "OK if I call this MCP tool?"
    );
    assert_eq!(
        mcp_blocked_title_text("", None),
        "OK if I call this MCP tool?"
    );
}

#[test]
fn mcp_viewing_detail_title_surfaces_tool_and_server_when_known() {
    assert_eq!(
        mcp_viewing_detail_title_text("create_issue", Some("github")),
        "Viewing MCP tool create_issue on github"
    );
    assert_eq!(
        mcp_viewing_detail_title_text("create_issue", None),
        "Viewing MCP tool create_issue"
    );
}

#[test]
fn mcp_viewing_detail_title_falls_back_to_generic_message_when_tool_name_empty() {
    assert_eq!(
        mcp_viewing_detail_title_text("", Some("github")),
        "Viewing MCP tool call detail"
    );
}

fn new_requested_command_view(
    app: &mut App,
    with_editor: bool,
) -> ViewHandle<RequestedCommandView> {
    let harness = hook_test_app(app);
    let action_model = action_model(app, &harness);
    let terminal_model = Arc::new(FairMutex::new(TerminalModel::mock(None, None)));
    let block_model: Rc<dyn AIBlockModel<View = AIBlock>> =
        Rc::new(FakeAIBlockModel::new_streaming(Vec::new()));
    let client_ids = ClientIdentifiers {
        conversation_id: harness.conversation_id,
        client_exchange_id: AIAgentExchangeId::new(),
        response_stream_id: None,
    };
    let (_window, view) = app.add_window(WindowStyle::NotStealFocus, |ctx| {
        let mut view = RequestedCommandView::new(
            AIAgentActionId::from("action-1".to_owned()),
            client_ids,
            RequestedActionViewType::Command,
            block_model,
            &action_model,
            terminal_model,
            AutonomySettingSpeedbump::None,
            MouseStateHandle::default(),
            EntityId::new(),
            ctx,
        );
        if with_editor {
            view.ensure_editor(ctx);
        }
        view
    });
    view
}

#[test]
fn apply_streamed_update_handles_shorter_update_splitting_multibyte_char() {
    App::test((), |mut app| async move {
        let view = new_requested_command_view(&mut app, true);

        view.update(&mut app, |view, ctx| {
            view.apply_streamed_update("echo 🚀", ctx);
            view.apply_streamed_update("echo a", ctx);
        });

        view.read(&app, |view, ctx| {
            assert_eq!(view.command_text(), "echo a");
            let editor = view.editor.as_ref().expect("editor should be initialized");
            assert_eq!(editor.as_ref(ctx).text(ctx).as_str(), "echo a");
        });
    });
}

#[test]
fn apply_streamed_update_handles_prefix_appends_and_truncations_with_multibyte_utf8() {
    App::test((), |mut app| async move {
        let view = new_requested_command_view(&mut app, true);

        for expected in ["echo ", "echo 🚀", "echo 🚀✨", "echo 🚀", ""] {
            view.update(&mut app, |view, ctx| {
                view.apply_streamed_update(expected, ctx);
            });

            view.read(&app, |view, ctx| {
                assert_eq!(view.command_text(), expected);
                let editor = view.editor.as_ref().expect("editor should be initialized");
                assert_eq!(editor.as_ref(ctx).text(ctx).as_str(), expected);
            });
        }
    });
}

#[test]
fn apply_streamed_update_rewrites_on_non_prefix_updates() {
    App::test((), |mut app| async move {
        let view = new_requested_command_view(&mut app, true);

        for expected in [
            "echo 🚀",
            "ls -la /tmp/dir",
            "pwd",
            "cat",
            "echo 🚀",
            "echo abcd",
        ] {
            view.update(&mut app, |view, ctx| {
                view.apply_streamed_update(expected, ctx);
            });

            view.read(&app, |view, ctx| {
                assert_eq!(view.command_text(), expected);
                let editor = view.editor.as_ref().expect("editor should be initialized");
                assert_eq!(editor.as_ref(ctx).text(ctx).as_str(), expected);
            });
        }
    });
}

#[test]
fn apply_streamed_update_handles_noop_and_missing_editor() {
    App::test((), |mut app| async move {
        let view = new_requested_command_view(&mut app, false);

        view.update(&mut app, |view, ctx| {
            view.apply_streamed_update("echo 🚀", ctx);
            view.apply_streamed_update("echo 🚀", ctx);
            view.apply_streamed_update("echo a", ctx);
        });

        view.read(&app, |view, _ctx| {
            assert!(view.editor.is_none());
            assert_eq!(view.command_text(), "echo a");
        });
    });
}
