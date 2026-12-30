use futures::executor::block_on;
use futures::stream;

use super::*;

fn signal(member: &str, id: u32, value: &str) -> Message {
    Message::signal(PATH, INTERFACE, member)
        .unwrap()
        .build(&(id, value))
        .unwrap()
}

fn closed(id: u32, reason: u32) -> Message {
    Message::signal(PATH, INTERFACE, "NotificationClosed")
        .unwrap()
        .build(&(id, reason))
        .unwrap()
}

#[test]
fn advertises_a_default_action_only_when_supported() {
    let actions = notification_actions(&["body".into(), "actions".into()]);
    assert!(matches!(actions, ["default", _]));
    assert!(notification_actions(&["body".into()]).is_empty());
}

#[test]
fn default_action_routes_only_the_originating_notification() {
    let window_id = WindowId::new();
    let response = NotificationResponse::new(Default::default(), Some("pane".into()));
    let signals = stream::iter([
        signal("ActivationToken", 1, "first"),
        signal("ActivationToken", 2, "second"),
        signal("ActionInvoked", 2, "default"),
        closed(2, 2),
        signal("ActionInvoked", 1, "default"),
        signal("ActionInvoked", 1, "default"),
    ]);

    let Some(CustomEvent::NotificationClicked {
        window_id: target,
        response,
        activation_token,
    }) = block_on(wait_for_click(1, window_id, response, signals))
    else {
        panic!("expected a notification click");
    };
    assert_eq!(target, window_id);
    assert_eq!(response.data(), Some("pane"));
    assert_eq!(activation_token.as_deref(), Some("first"));
}

#[test]
fn default_action_without_token_or_pane_still_targets_the_window() {
    let window_id = WindowId::new();
    let response = NotificationResponse::new(Default::default(), None);
    let signals = stream::iter([signal("ActionInvoked", 1, "default")]);
    assert!(matches!(
        block_on(wait_for_click(1, window_id, response, signals)),
        Some(CustomEvent::NotificationClicked {
            window_id: target,
            activation_token: None,
            ..
        }) if target == window_id
    ));
}

#[test]
fn closing_or_expiring_never_activates_a_window() {
    for reason in [1, 2, 3, 4] {
        let response = NotificationResponse::new(Default::default(), None);
        let signals = stream::iter([
            signal("ActivationToken", 1, "unused"),
            signal("ActionInvoked", 1, "other"),
            closed(1, reason),
            signal("ActionInvoked", 1, "default"),
        ]);
        assert!(block_on(wait_for_click(1, WindowId::new(), response, signals)).is_none());
    }
}
