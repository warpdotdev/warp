use warp_core::ui::appearance::Appearance;
use warp_core::ui::theme::{Details, Fill, WarpTheme, mock_terminal_colors};
use warpui::color::ColorU;
use warpui::platform::WindowStyle;
use warpui::{App, SingletonEntity};

use super::{
    AgentAttributionToggleState, GrokSubscriptionButtonAction, WarpAgentPageView,
    derive_agent_attribution_toggle_state, grok_subscription_button_action,
};
use crate::test_util::terminal::initialize_app_for_terminal_view;
use crate::workspaces::workspace::AdminEnablementSetting;

#[test]
fn respect_user_setting_returns_user_pref_unlocked() {
    let state = derive_agent_attribution_toggle_state(
        &AdminEnablementSetting::RespectUserSetting,
        true,
        true,
    );
    assert_eq!(
        state,
        AgentAttributionToggleState {
            is_enabled: true,
            is_forced_by_org: false,
            is_disabled: false,
        }
    );
}

#[test]
fn respect_user_setting_with_user_off_returns_unchecked_unlocked() {
    let state = derive_agent_attribution_toggle_state(
        &AdminEnablementSetting::RespectUserSetting,
        false,
        true,
    );
    assert_eq!(
        state,
        AgentAttributionToggleState {
            is_enabled: false,
            is_forced_by_org: false,
            is_disabled: false,
        }
    );
}

#[test]
fn team_enable_locks_toggle_on_regardless_of_user_pref() {
    let state = derive_agent_attribution_toggle_state(&AdminEnablementSetting::Enable, false, true);
    assert_eq!(
        state,
        AgentAttributionToggleState {
            is_enabled: true,
            is_forced_by_org: true,
            is_disabled: true,
        }
    );
}

#[test]
fn team_disable_locks_toggle_off_regardless_of_user_pref() {
    let state = derive_agent_attribution_toggle_state(&AdminEnablementSetting::Disable, true, true);
    assert_eq!(
        state,
        AgentAttributionToggleState {
            is_enabled: false,
            is_forced_by_org: true,
            is_disabled: true,
        }
    );
}

#[test]
fn ai_globally_disabled_marks_toggle_disabled_but_not_forced() {
    let state = derive_agent_attribution_toggle_state(
        &AdminEnablementSetting::RespectUserSetting,
        true,
        false,
    );
    assert_eq!(
        state,
        AgentAttributionToggleState {
            is_enabled: true,
            is_forced_by_org: false,
            is_disabled: true,
        }
    );
}

#[test]
fn team_force_takes_precedence_over_global_ai_disabled() {
    let state =
        derive_agent_attribution_toggle_state(&AdminEnablementSetting::Enable, false, false);
    assert_eq!(
        state,
        AgentAttributionToggleState {
            is_enabled: true,
            is_forced_by_org: true,
            is_disabled: true,
        }
    );
}

#[test]
fn grok_button_action_reflects_tokens_and_attempt_phase() {
    assert_eq!(
        grok_subscription_button_action(false, None),
        GrokSubscriptionButtonAction::Connect
    );
    assert_eq!(
        grok_subscription_button_action(false, Some(false)),
        GrokSubscriptionButtonAction::Cancel
    );
    assert_eq!(
        grok_subscription_button_action(false, Some(true)),
        GrokSubscriptionButtonAction::Cancelling
    );
    // Stored tokens take precedence regardless of attempt phase.
    assert_eq!(
        grok_subscription_button_action(true, None),
        GrokSubscriptionButtonAction::Disconnect
    );
    assert_eq!(
        grok_subscription_button_action(true, Some(false)),
        GrokSubscriptionButtonAction::Disconnect
    );
    assert_eq!(
        grok_subscription_button_action(true, Some(true)),
        GrokSubscriptionButtonAction::Disconnect
    );
}

#[test]
fn autodetection_denylist_editor_updates_text_colors_on_theme_change() {
    let light_theme = WarpTheme::new(
        Fill::Solid(ColorU::from_u32(0xffffffff)),
        ColorU::from_u32(0x000000ff),
        Fill::Solid(ColorU::new(18, 123, 156, 255)),
        None,
        Some(Details::Lighter),
        mock_terminal_colors(),
        None,
        Some("Light".to_string()),
    );
    let dark_theme = WarpTheme::new(
        Fill::Solid(ColorU::from_u32(0x000000ff)),
        ColorU::from_u32(0xffffffff),
        Fill::Solid(ColorU::new(18, 123, 156, 255)),
        None,
        Some(Details::Darker),
        mock_terminal_colors(),
        None,
        Some("Dark".to_string()),
    );

    let light_active = light_theme.active_ui_text_color();
    let light_disabled = light_theme.disabled_ui_text_color();
    let dark_active = dark_theme.active_ui_text_color();
    let dark_disabled = dark_theme.disabled_ui_text_color();
    assert_ne!(light_active, dark_active);
    assert_ne!(light_disabled, dark_disabled);

    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);

        let light_init = light_theme.clone();
        app.update(move |ctx| {
            Appearance::handle(ctx).update(ctx, |appearance, ctx| {
                appearance.set_theme(light_init, ctx);
            });
        });

        let (_window_id, page_view) =
            app.add_window(WindowStyle::NotStealFocus, WarpAgentPageView::new);
        let editor = page_view.read(&app, |page, _| page.autodetection_denylist_editor.clone());

        let initial_colors = editor.read(&app, |ed, ctx| {
            ed.effective_text_colors(Appearance::as_ref(ctx))
        });
        assert_eq!(initial_colors.default_color, light_active);
        assert_eq!(initial_colors.disabled_color, light_disabled);
        assert_eq!(initial_colors.hint_color, light_disabled);

        let dark_next = dark_theme.clone();
        app.update(move |ctx| {
            Appearance::handle(ctx).update(ctx, |appearance, ctx| {
                appearance.set_theme(dark_next, ctx);
            });
        });

        let updated_colors = editor.read(&app, |ed, ctx| {
            ed.effective_text_colors(Appearance::as_ref(ctx))
        });
        assert_eq!(updated_colors.default_color, dark_active);
        assert_eq!(updated_colors.disabled_color, dark_disabled);
        assert_eq!(updated_colors.hint_color, dark_disabled);

        let light_next = light_theme.clone();
        app.update(move |ctx| {
            Appearance::handle(ctx).update(ctx, |appearance, ctx| {
                appearance.set_theme(light_next, ctx);
            });
        });

        let reverted_colors = editor.read(&app, |ed, ctx| {
            ed.effective_text_colors(Appearance::as_ref(ctx))
        });
        assert_eq!(reverted_colors.default_color, light_active);
        assert_eq!(reverted_colors.disabled_color, light_disabled);
        assert_eq!(reverted_colors.hint_color, light_disabled);
    });
}
