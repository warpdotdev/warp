use serde_json::json;

use super::PurchaseUsageInput;

#[test]
fn purchase_input_serializes_face_value_without_a_team_selector() {
    let input = PurchaseUsageInput { usage_cents: 2_000 };
    assert_eq!(
        serde_json::to_value(input).unwrap(),
        json!({ "usageCents": 2000 })
    );
}
