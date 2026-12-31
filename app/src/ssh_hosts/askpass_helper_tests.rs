use std::collections::HashMap;

use super::*;

fn parse(args: &[&str], vars: &[(&str, &str)]) -> Option<HelperRequest> {
    let vars: HashMap<String, String> = vars
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
    HelperRequest::parse(args.iter().map(OsString::from).collect(), |name| {
        vars.get(name).cloned()
    })
}

const GRANT_VARS: [(&str, &str); 2] = [(ADDRESS_ENV, "address"), (TOKEN_ENV, "token")];

#[test]
fn recognizes_a_question_from_ssh() {
    assert_eq!(
        parse(&["deploy@box's password: "], &GRANT_VARS),
        Some(HelperRequest {
            question: "deploy@box's password: ".to_string(),
            kind: QuestionKind::Answer,
            address: "address".to_string(),
            token: "token".to_string(),
            ask_in_terminal: false,
        })
    );
}

#[test]
fn reads_the_question_kind_and_terminal_permission() {
    let vars = [
        GRANT_VARS[0],
        GRANT_VARS[1],
        ("SSH_ASKPASS_PROMPT", "confirm"),
        (ASK_IN_TERMINAL_ENV, "1"),
    ];
    let request = parse(&["Allow use of key?"], &vars).unwrap();
    assert_eq!(request.kind, QuestionKind::Confirm);
    assert!(request.ask_in_terminal);

    let notice = parse(
        &["Confirm user presence"],
        &[GRANT_VARS[0], GRANT_VARS[1], ("SSH_ASKPASS_PROMPT", "none")],
    );
    assert_eq!(notice.unwrap().kind, QuestionKind::Notice);
}

#[test]
fn leaves_other_runs_of_the_executable_alone() {
    assert_eq!(parse(&[], &GRANT_VARS), None);
    assert_eq!(parse(&["--help", "extra"], &GRANT_VARS), None);
    assert_eq!(parse(&["deploy@box's password: "], &[]), None);
    assert_eq!(parse(&["deploy@box's password: "], &[GRANT_VARS[1]]), None);
}

#[test]
fn shows_typing_only_for_yes_no_questions() {
    assert!(shows_typing(
        "Are you sure you want to continue connecting (yes/no/[fingerprint])? "
    ));
    assert!(shows_typing("Please type 'yes', 'no' or the fingerprint: "));
    for secret in [
        "deploy@box's password: ",
        "(deploy@box) Verification code: ",
        "Enter passphrase for key 'C:\\Users\\deploy/.ssh/id_ed25519': ",
    ] {
        assert!(!shows_typing(secret), "{secret}");
    }
}

#[test]
fn accepts_yes_in_any_case() {
    assert!(is_yes(" Yes "));
    assert!(is_yes("y"));
    assert!(!is_yes("no"));
    assert!(!is_yes(""));
}
