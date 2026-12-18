use super::{AuthState, SsoRequiredState};

#[test]
fn sso_required_deduplicates_concurrent_triggers_and_resets_after_clear() {
    let auth_state = AuthState::new_for_test();
    assert_eq!(auth_state.sso_required(), None);

    // First 401 transitions from inactive to active.
    assert!(auth_state.set_sso_required(Some("org_01First".to_string())));
    assert_eq!(
        auth_state.sso_required(),
        Some(SsoRequiredState {
            organization_id: Some("org_01First".to_string()),
        })
    );

    // Concurrent/subsequent 401s are deduplicated and keep the first valid org ID.
    assert!(!auth_state.set_sso_required(Some("org_01Second".to_string())));
    assert_eq!(
        auth_state.sso_required(),
        Some(SsoRequiredState {
            organization_id: Some("org_01First".to_string()),
        })
    );

    // Clearing resets state so a future enforcement triggers again.
    assert!(auth_state.clear_sso_required());
    assert!(!auth_state.clear_sso_required());
    assert_eq!(auth_state.sso_required(), None);

    // If an initial malformed header set None, a subsequent valid org ID upgrades it without
    // re-triggering the transition.
    assert!(auth_state.set_sso_required(None));
    assert!(!auth_state.set_sso_required(Some("org_01Upgraded".to_string())));
    assert_eq!(
        auth_state.sso_required(),
        Some(SsoRequiredState {
            organization_id: Some("org_01Upgraded".to_string()),
        })
    );
}
