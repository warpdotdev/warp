use super::*;

#[test]
fn computer_use_narration_matches_cargo_feature() {
    assert_eq!(
        enabled_features().contains(&FeatureFlag::ComputerUseNarration),
        cfg!(feature = "computer_use_narration")
    );
}
