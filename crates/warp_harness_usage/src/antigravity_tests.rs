use super::*;

fn snapshot_of(accumulator: &AntigravityUsageAccumulator) -> UsageSnapshot<AntigravityUsage> {
    let ExtractionOutcome::Usable(extracted) = accumulator.snapshot() else {
        panic!("expected usable Antigravity snapshot");
    };
    let HarnessUsageSnapshot::Antigravity(snapshot) = extracted.snapshot else {
        panic!("expected Antigravity snapshot");
    };
    snapshot
}

#[test]
fn empty_accumulator_is_unavailable() {
    let accumulator = AntigravityUsageAccumulator::default();
    assert!(!accumulator.has_usage());
    assert!(matches!(
        accumulator.snapshot(),
        ExtractionOutcome::Unavailable(_)
    ));
}

#[test]
fn accumulates_across_turns_and_model_switches() {
    let mut accumulator = AntigravityUsageAccumulator::new(Some("gemini-2.5-pro".into()));
    accumulator.observe_update(AntigravityUsage {
        input_tokens: Some(1000),
        output_tokens: Some(200),
        cached_read_tokens: Some(300),
        thought_tokens: Some(50),
        total_tokens: Some(1250),
    });
    accumulator.begin_turn();
    accumulator.observe_update(AntigravityUsage {
        input_tokens: Some(500),
        output_tokens: Some(100),
        cached_read_tokens: Some(100),
        thought_tokens: Some(25),
        total_tokens: Some(625),
    });
    accumulator.begin_turn();
    accumulator.set_active_model(Some("gemini-2.5-flash".into()));
    accumulator.observe_update(AntigravityUsage {
        input_tokens: Some(400),
        output_tokens: Some(80),
        cached_read_tokens: Some(0),
        thought_tokens: Some(10),
        total_tokens: Some(490),
    });

    let snapshot = snapshot_of(&accumulator);
    assert_eq!(snapshot.coverage.token_status, CoverageStatus::Known);
    assert_eq!(snapshot.coverage.tool_status, CoverageStatus::Unavailable);
    assert_eq!(
        snapshot.payload.usage,
        Some(AntigravityUsage {
            input_tokens: Some(1900),
            output_tokens: Some(380),
            cached_read_tokens: Some(400),
            thought_tokens: Some(85),
            total_tokens: Some(2365),
        })
    );
    assert_eq!(snapshot.payload.attribution.len(), 2);
    assert_eq!(
        snapshot.payload.attribution[0].attribution.model.as_deref(),
        Some("gemini-2.5-flash")
    );
    assert_eq!(
        snapshot.payload.attribution[0].usage.input_tokens,
        Some(400)
    );
    assert_eq!(
        snapshot.payload.attribution[1].attribution.model.as_deref(),
        Some("gemini-2.5-pro")
    );
    assert_eq!(
        snapshot.payload.attribution[1].usage.input_tokens,
        Some(1500)
    );
    assert!(snapshot.payload.tool_calls.is_none());
}

#[test]
fn repeated_and_partial_updates_preserve_the_prompt_baseline() {
    let mut accumulator = AntigravityUsageAccumulator::default();
    let first = AntigravityUsage {
        input_tokens: Some(100),
        output_tokens: Some(10),
        ..Default::default()
    };
    accumulator.observe_update(first.clone());
    accumulator.observe_update(first.clone());
    accumulator.observe_update(AntigravityUsage {
        output_tokens: Some(15),
        ..Default::default()
    });
    accumulator.observe_update(first);
    accumulator.observe_update(AntigravityUsage {
        input_tokens: Some(200),
        output_tokens: Some(20),
        ..Default::default()
    });

    let snapshot = snapshot_of(&accumulator);
    assert_eq!(snapshot.coverage.token_status, CoverageStatus::Partial);
    assert_eq!(
        snapshot.payload.usage.unwrap(),
        AntigravityUsage {
            input_tokens: Some(200),
            output_tokens: Some(20),
            ..Default::default()
        }
    );
}

#[test]
fn invalid_or_mismatched_turn_degrades_coverage_to_partial() {
    let mut accumulator = AntigravityUsageAccumulator::new(None);
    accumulator.observe_update(AntigravityUsage {
        input_tokens: Some(100),
        output_tokens: Some(20),
        ..Default::default()
    });
    accumulator.observe_update(AntigravityUsage {
        input_tokens: Some(-5),
        output_tokens: Some(10),
        ..Default::default()
    });
    accumulator.record_invalid_update();

    let snapshot = snapshot_of(&accumulator);
    assert_eq!(snapshot.coverage.token_status, CoverageStatus::Partial);
    assert_eq!(
        snapshot.payload.usage,
        Some(AntigravityUsage {
            input_tokens: Some(100),
            output_tokens: Some(20),
            ..Default::default()
        })
    );
    assert_eq!(snapshot.payload.attribution.len(), 1);
    assert_eq!(snapshot.payload.attribution[0].attribution.model, None);
}
