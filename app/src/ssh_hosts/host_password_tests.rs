use super::*;

fn password(user: Option<&str>) -> HostPassword {
    HostPassword::new(
        Zeroizing::new("hunter2".to_string()),
        user,
        &["Box.Example.com", "10.0.0.5"],
    )
}

#[test]
fn matches_password_prompt_for_the_host() {
    let password = password(Some("deploy"));
    assert!(password.matches_prompt("deploy@box.example.com's password: "));
    assert!(password.matches_prompt("deploy@10.0.0.5's password:"));
}

#[test]
fn matches_keyboard_interactive_prompt() {
    assert!(password(Some("deploy")).matches_prompt("(deploy@box.example.com) Password: "));
}

#[test]
fn any_user_matches_when_none_was_saved() {
    let password = password(None);
    assert!(password.matches_prompt("jane@box.example.com's password:"));
    assert!(!password.matches_prompt("@box.example.com's password:"));
}

#[test]
fn ignores_prompts_for_other_hosts_users_and_programs() {
    let password = password(Some("deploy"));
    let other_prompts = [
        "deploy@bastion.example.com's password:",
        "root@box.example.com's password:",
        "Password:",
        "[sudo] password for deploy:",
        "Enter passphrase for key '/home/deploy/.ssh/id_ed25519':",
        "The authenticity of host 'box.example.com (10.0.0.5)' can't be established.\n\
         Are you sure you want to continue connecting (yes/no/[fingerprint])? ",
        "",
    ];
    for prompt in other_prompts {
        assert!(!password.matches_prompt(prompt), "{prompt}");
    }
}

#[test]
fn debug_hides_the_password() {
    assert!(!format!("{:?}", password(None)).contains("hunter2"));
}
