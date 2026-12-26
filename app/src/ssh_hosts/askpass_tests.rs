use warpui::App;
use zeroize::Zeroizing;

use super::*;

const PROMPT: &str = "deploy@box.example.com's password: ";

fn host_password() -> HostPassword {
    HostPassword::new(
        Zeroizing::new("hunter2".to_string()),
        Some("deploy"),
        &["box.example.com"],
    )
}

fn grants_with(token: &str, expires_at: Instant) -> Mutex<HashMap<String, Grant>> {
    Mutex::new(HashMap::from([(
        token.to_string(),
        Grant {
            password: host_password(),
            expires_at,
        },
    )]))
}

fn live_grants(token: &str) -> Mutex<HashMap<String, Grant>> {
    grants_with(token, Instant::now() + GRANT_LIFETIME)
}

#[test]
fn a_grant_answers_its_password_prompt_once() {
    let grants = live_grants("t");
    assert_eq!(
        take_password(&grants, "t", PROMPT).as_deref(),
        Some("hunter2")
    );
    assert_eq!(take_password(&grants, "t", PROMPT), None);
}

#[test]
fn other_questions_get_nothing_and_keep_the_grant() {
    let grants = live_grants("t");
    let host_key_question = "The authenticity of host 'box.example.com' can't be established.\n\
                             Are you sure you want to continue connecting (yes/no/[fingerprint])? ";
    assert_eq!(take_password(&grants, "t", host_key_question), None);
    assert_eq!(
        take_password(&grants, "t", "deploy@bastion's password: "),
        None
    );
    assert_eq!(
        take_password(&grants, "t", PROMPT).as_deref(),
        Some("hunter2")
    );
}

#[test]
fn unknown_and_expired_grants_get_nothing() {
    assert_eq!(take_password(&live_grants("t"), "other", PROMPT), None);
    let expired = grants_with("t", Instant::now());
    assert_eq!(take_password(&expired, "t", PROMPT), None);
    assert!(expired.lock().is_empty());
}

#[test]
fn granting_sets_up_ssh_to_ask_warp() {
    App::test((), |mut app| async move {
        let grants = app.add_singleton_model(|_| PasswordGrants::new());
        let env = grants
            .update(&mut app, |grants, ctx| {
                grants.grant(host_password(), OtherPrompts::AskInTerminal, ctx)
            })
            .unwrap();
        let value = |name: &str| {
            env.vars
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.to_string_lossy().into_owned())
        };
        assert_eq!(
            value("SSH_ASKPASS"),
            Some(
                std::env::current_exe()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            )
        );
        assert_eq!(value("SSH_ASKPASS_REQUIRE").as_deref(), Some("force"));
        assert_eq!(value(TOKEN_ENV).as_deref(), Some(env.token.as_str()));
        assert_eq!(value(ASK_IN_TERMINAL_ENV).as_deref(), Some("1"));
        assert!(value(ADDRESS_ENV).is_some());
        assert!(
            env.vars
                .iter()
                .all(|(_, value)| !value.to_string_lossy().contains("hunter2"))
        );

        let refused = grants
            .update(&mut app, |grants, ctx| {
                grants.grant(host_password(), OtherPrompts::Refuse, ctx)
            })
            .unwrap();
        assert!(
            refused
                .vars
                .iter()
                .all(|(key, _)| *key != ASK_IN_TERMINAL_ENV)
        );
    });
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn the_helper_gets_the_password_over_the_local_socket() {
    use super::super::askpass_helper::request_password;

    let grants: Grants = Arc::new(live_grants("t"));
    let executor = Arc::new(Background::new(1, |_| "askpass-test".to_owned()));
    let (_server, address) = start_server(grants.clone(), executor).unwrap();

    assert!(request_password(&address, "t", "deploy@other's password: ").is_none());
    assert_eq!(
        request_password(&address, "t", PROMPT)
            .as_deref()
            .map(String::as_str),
        Some("hunter2")
    );
    assert!(request_password(&address, "t", PROMPT).is_none());
    assert!(request_password("not-a-socket", "t", PROMPT).is_none());
}
