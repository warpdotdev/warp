use super::AuthState;

#[test]
fn sso_required_deduplicates_concurrent_triggers_and_resets_after_clear() {
    let auth_state = AuthState::new_for_test();
    assert!(!auth_state.sso_required());

    assert!(auth_state.set_sso_required(true));
    assert!(auth_state.sso_required());
    assert!(!auth_state.set_sso_required(true));

    assert!(!auth_state.set_sso_required(false));
    assert!(!auth_state.sso_required());
    assert!(auth_state.set_sso_required(true));
}
