use clap::Parser;

use super::*;

#[test]
fn accepts_report_file_and_stdin_command_lines() {
    let args = crate::Args::try_parse_from([
        "oz",
        "self-improvement",
        "--run-id",
        "fixer",
        "report",
        "--file",
        "-",
    ])
    .unwrap();
    let Some(crate::Command::CommandLine(command)) = args.command else {
        panic!("expected CLI command");
    };
    let crate::CliCommand::SelfImprovement(args) = *command else {
        panic!("expected Self-improvement command");
    };
    assert_eq!(args.run_id, "fixer");
    let SelfImprovementCommand::Report { file } = args.command;
    assert_eq!(file, PathBuf::from("-"));
}

#[test]
fn reads_complete_report_without_dropping_change_metadata() {
    let report = SelfImprovementReport::from_reader(
        br#"{
            "changes":[{"url":"https://github.com/acme/repo/pull/1","problem":"Missing check.","solution":"Require the check."}],
            "finding_decisions":[{"source_run_id":"source","scorer_id":7,"outcome":"included","change":"https://github.com/acme/repo/pull/1","rationale":"The instruction was absent."}],
            "reasoning_summary":"One verified gap warrants a change."
        }"#.as_slice(),
    ).unwrap();
    let encoded = serde_json::to_value(report).unwrap();
    assert_eq!(encoded["changes"][0]["problem"], "Missing check.");
    assert_eq!(encoded["finding_decisions"][0]["scorer_id"], 7);
    assert_eq!(encoded["finding_decisions"][0]["outcome"], "included");
}

#[test]
fn requires_explicit_arrays_even_for_no_change_runs() {
    assert!(
        SelfImprovementReport::from_reader(br#"{"reasoning_summary":"No changes."}"#.as_slice())
            .is_err()
    );
    let report = SelfImprovementReport::from_reader(
        br#"{"changes":[],"finding_decisions":[],"reasoning_summary":"No changes."}"#.as_slice(),
    )
    .unwrap();
    assert!(report.changes.is_empty());
    assert!(report.finding_decisions.is_empty());
}

#[test]
fn refuses_reports_larger_than_the_server_limit() {
    let input = vec![b' '; (1 << 20) + 1];
    let error = SelfImprovementReport::from_reader(input.as_slice()).unwrap_err();
    assert_eq!(
        error.to_string(),
        "Self-improvement report must not exceed 1 MiB"
    );
}

#[test]
fn rejects_caller_selected_reviewers() {
    assert!(SelfImprovementReport::from_reader(
        br#"{"changes":[{"url":"https://github.com/acme/repo/pull/1","problem":"Gap.","solution":"Fix.","reviewer":"caller"}],"finding_decisions":[],"reasoning_summary":"Change."}"#.as_slice()
    ).is_err());
}
