//! Integration tests for bootstrapping logic.

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;

use settings::Setting as _;
use version_compare::Cmp;
use warp::cmd_or_ctrl_shift;
use warp::integration_testing::input::{
    input_contains_string, input_editor_is_focused, input_editor_is_not_focused, input_is_empty,
};
use warp::integration_testing::step::new_step_with_default_assertions;
use warp::integration_testing::tab::tab_title_step;
use warp::integration_testing::terminal::util::{
    ExpectedExitStatus, current_shell_starter_and_version,
};
use warp::integration_testing::terminal::{
    assert_active_block_command_for_single_terminal_in_tab,
    assert_long_running_block_executing_for_single_terminal_in_tab,
    clear_blocklist_to_remove_bootstrapped_blocks, execute_command_for_single_terminal_in_tab,
    wait_until_bootstrapped_single_pane_for_tab,
};
use warp::integration_testing::view_getters::{
    single_input_view_for_tab, single_terminal_view_for_tab,
};
use warp::terminal::session_settings::HonorPS1;
use warp::workspace::Workspace;
use warp_terminal::shell::{self, ShellType};
use warpui_core::clipboard::ClipboardContent;
use warpui_core::integration::{AssertionCallback, TestStep};
use warpui_core::{ViewHandle, async_assert, async_assert_eq};

use super::{Builder, new_builder};
use crate::util::{ShellRcType, write_all_rc_files_for_test, write_rc_files_for_test};

/// Ensures that config files are only sourced once when bootstrapping a new session.
pub fn test_rc_files_only_sourced_once_during_bootstrapping() -> Builder {
    new_builder()
        .with_setup(|utils| {
            let dir = utils.test_dir();
            write_all_rc_files_for_test(dir, r"echo 'foo' >> ~/rc_output");
        })
        .with_step(wait_until_bootstrapped_single_pane_for_tab(0))
        // Currently, when starting the application, we invoke a one-off non-interactive, login
        // shell that is not _associated_ to any particular session (see `LocalShell::new`).
        // Since this test only cares about the fact that the config files are sourced
        // once _per session_, we clear the effects of this one-off initialization
        // and then ensure that starting a session only sources config files once.
        .with_step(execute_command_for_single_terminal_in_tab(
            0,
            "rm ~/rc_output".to_string(),
            ExpectedExitStatus::Success,
            (),
        ))
        .with_step(
            new_step_with_default_assertions("Add a new session")
                .with_keystrokes(&[cmd_or_ctrl_shift("t")]),
        )
        .with_step(wait_until_bootstrapped_single_pane_for_tab(1))
        .with_step(execute_command_for_single_terminal_in_tab(
            1,
            "cat ~/rc_output".to_string(),
            ExpectedExitStatus::Success,
            "foo",
        ))
}

pub fn test_cloud_agent_fallback_commands_survive_profile_path_reset() -> Builder {
    new_builder()
        .set_should_run_test(|| {
            let (starter, _version) = current_shell_starter_and_version();
            cfg!(target_os = "linux")
                && matches!(
                    starter.shell_type(),
                    ShellType::Bash | ShellType::Zsh | ShellType::Fish
                )
        })
        .with_setup(|utils| {
            let dir = utils.test_dir();
            let fallback = dir.join("fallback bin");
            let profile = dir.join("profile-bin");
            for (bin, output) in [
                (&fallback, "fallback-command-selected"),
                (&profile, "profile-command-selected"),
            ] {
                fs::create_dir_all(bin).expect("should create command directory");
                let tool = bin.join("warp-fallback-probe");
                fs::write(&tool, format!("#!/bin/sh\nprintf '{output}\\n'\n"))
                    .expect("should write fixture command");
                #[cfg(unix)]
                fs::set_permissions(&tool, fs::Permissions::from_mode(0o755))
                    .expect("fixture command should be executable");
            }
            utils.set_env("WARP_CLOUD_AGENT_FALLBACK_BIN", Some(&fallback));
            utils.set_env(
                "PATH",
                Some(format!(
                    "{}:{}",
                    fallback.display(),
                    std::env::var("PATH").unwrap()
                )),
            );
            write_rc_files_for_test(
                &dir,
                r#"export PATH="$HOME/profile-bin:/usr/bin:/bin""#,
                [ShellRcType::Bash, ShellRcType::Zsh],
            );
            write_rc_files_for_test(
                &dir,
                r#"set -gx PATH "$HOME/profile-bin" /usr/bin /bin"#,
                [ShellRcType::Fish],
            );
        })
        .with_step(wait_until_bootstrapped_single_pane_for_tab(0))
        .with_step(execute_command_for_single_terminal_in_tab(
            0,
            "warp-fallback-probe".to_string(),
            ExpectedExitStatus::Success,
            "fallback-command-selected",
        ))
}

pub fn test_unescaped_prompt_bootstraps() -> Builder {
    new_builder()
        .with_setup(|utils| {
            let dir = utils.test_dir();
            write_rc_files_for_test(
                dir,
                r"export PATH=/Applications/VMware\\\ Fusion.app/Contents/Public:$PATH",
                [ShellRcType::Bash, ShellRcType::Zsh],
            );
        })
        .with_step(wait_until_bootstrapped_single_pane_for_tab(0))
}

// TODO: test doesn't work on fish because no block is created from output of config.fish
pub fn test_paste_and_type_characters_before_bootstrap() -> Builder {
    new_builder()
        .set_should_run_test(|| {
            let (starter, _version) = current_shell_starter_and_version();
            !matches!(starter.shell_type(), ShellType::Fish)
        })
        .with_setup(|utils| {
            let dir = utils.test_dir();
            write_rc_files_for_test(&dir, "echo -n 'Enter some user input: ' && read", [ShellRcType::Zsh, ShellRcType::Bash, ShellRcType::Fish]);
            write_rc_files_for_test(&dir, "Read-Host 'Enter some user input'", [ShellRcType::PowerShell]);
            // On Ubuntu (and possibly other Linux distros), a message is
            // printed out during shell initialization telling the user how to
            // use `sudo`. This interferes with our expected pty contents, so suppress the message.
            if cfg!(any(target_os = "linux", target_os = "freebsd")) {
                std::fs::File::create(dir.join(".sudo_as_admin_successful"))
                    .expect("should not fail to create file in home directory");
            }
        })
        .with_step(
            TestStep::new("Wait for rc file to run")
                .add_named_assertion("Long running block executing", assert_long_running_block_executing_for_single_terminal_in_tab(false, 0))
                // Output pre-bootstrap writes to the block's command, not the output, as nothing causes
                // us to finish the command grid.
                .add_named_assertion("Validate block contents", assert_active_block_command_for_single_terminal_in_tab("Enter some user input: ", 0))
        )
        .with_step(
            TestStep::new("Warp input should not start focused, since .rc file is reading user input")
                .add_assertion(input_editor_is_not_focused(0))
        )
        .with_step(
            TestStep::new("Populate the clipboard")
                .with_action(|app, _, _| {
                    app.update(|app| {
                        app.clipboard().write(ClipboardContent::plain_text("this is the pasted text".to_string()))
                    })
                })
                .add_assertion(|app, _| {
                    app.update(|app| {
                        async_assert_eq!(
                            app.clipboard().read().plain_text,
                            String::from("this is the pasted text"),
                            "Clipboard should be populated",
                        )
                    })
                })
                // Make sure the input is not focused before we paste, even though we checked this in an earlier step.
                // The input is sometimes focused for a brief moment causing the paste to go to the wrong place without this check for some reason.
                .add_assertion(input_editor_is_not_focused(0)),
        )
        .with_step(
            TestStep::new("Pasted text go into the pty and not warp input")
                .with_keystrokes(&[cmd_or_ctrl_shift("v")])
                .add_named_assertion("Input should be empty", input_is_empty(0))
                .add_named_assertion("Pasted text should go to pty", |app, window_id| {
                    let terminal_view = single_terminal_view_for_tab(app, window_id, 0);
                    terminal_view.read(app, |view, _| {
                        async_assert_eq!(
                            view.model.lock().block_list().active_block().command_to_string(),
                            String::from("Enter some user input: this is the pasted text"),
                            "Paste should go to pty"
                        )
                    })
                })
                // Make sure the input is not focused before we type, even though we checked this in an earlier step.
                // The input is sometimes focused for a brief moment causing typed characters to go to the wrong place without this check for some reason.
                .add_named_assertion("Input should not be focused", input_editor_is_not_focused(0)),
        )
        .with_step(
            TestStep::new("Typed characters should go to the pty and not warp input")
                .with_typed_characters(&["these are some typed characters"])
                .add_named_assertion("Input should be empty", input_is_empty(0))
                .add_named_assertion("Typed characters should go to pty", |app, window_id| {
                    let terminal_view = single_terminal_view_for_tab(app, window_id, 0);
                    terminal_view.read(app, |view, _| {
                        async_assert_eq!(
                            view.model.lock().block_list().active_block().command_to_string(),
                            String::from("Enter some user input: this is the pasted textthese are some typed characters"),
                            "Typed characters should go to pty"
                        )
                    })
                })
        )
        .with_step(
            TestStep::new("Click on input to focus the input box")
                .with_click_on_saved_position_fn(|app, window_id| {
                    let input = single_input_view_for_tab(app, window_id, 0);
                    input.read(app, |input, _| {
                        input.save_position_id()
                    })
                })
                .add_assertion(input_editor_is_focused(0)),
        )
        .with_step(
            TestStep::new("Pasted text should go in input since input is focused")
                .with_keystrokes(&[cmd_or_ctrl_shift("v")])
                .add_assertion(input_contains_string(0, "this is the pasted text".to_owned()))
        )
        .with_step(
            TestStep::new("Typed characters should go in input since input is focused")
                .with_typed_characters(&["these are some typed characters"])
                .add_assertion(input_contains_string(0, "this is the pasted textthese are some typed characters".to_owned())),
        )
        .with_step(
            TestStep::new("Focus the terminal view")
                .with_click_on_saved_position_fn(|app, window_id| {
                    let terminal_view = single_terminal_view_for_tab(app, window_id, 0);
                    terminal_view.read(app, |view, _| {
                        view.content_element_position_id().to_owned()
                    })
                })
                .add_assertion(|app, window_id| {
                    let terminal_view = single_terminal_view_for_tab(app, window_id, 0);
                    let focused_view_id = app.focused_view_id(window_id).expect("Focused view should exist");
                    async_assert!(focused_view_id == terminal_view.id(), "Terminal should be focused")
                }),
        )
        .with_step(
            TestStep::new("Press enter to finish user input and allow bootstrapping to finish")
                .with_keystrokes(&["enter"]),
        )
        .with_step(wait_until_bootstrapped_single_pane_for_tab(0))
        .with_step(
            new_step_with_default_assertions("Warp input should be focused and keep buffered text")
                .add_assertion(input_editor_is_focused(0))
                .add_assertion(input_contains_string(0, "this is the pasted textthese are some typed characters".to_owned()))
        )
}

fn assert_active_prompt_text(expected: &'static str) -> AssertionCallback {
    Box::new(move |app, window_id| {
        let input = single_input_view_for_tab(app, window_id, 0);
        let prompt = input.read(app, |input, ctx| input.prompt_and_rprompt_text(ctx).0);
        async_assert_eq!(
            prompt,
            expected,
            "active prompt should be {expected:?}, got {prompt:?}"
        )
    })
}

pub fn test_bash_honor_ps1_expands_dynamic_prompt_once() -> Builder {
    new_builder()
        .set_should_run_test(|| {
            let (starter, _) = current_shell_starter_and_version();
            starter.shell_type() == ShellType::Bash
        })
        .with_user_defaults(std::collections::HashMap::from([(
            HonorPS1::storage_key().to_owned(),
            true.to_string(),
        )]))
        .with_step(wait_until_bootstrapped_single_pane_for_tab(0))
        .with_step(execute_command_for_single_terminal_in_tab(
            0,
            "counter=0; PS1='[$((++counter))]'".to_string(),
            ExpectedExitStatus::Success,
            (),
        ))
        .with_step(
            new_step_with_default_assertions("Check prompt after setting dynamic PS1")
                .add_named_assertion(
                    "Dynamic PS1 expanded once",
                    assert_active_prompt_text("[1]"),
                ),
        )
        .with_step(
            new_step_with_default_assertions("Submit first blank prompt")
                .with_keystrokes(&["enter"])
                .add_named_assertion(
                    "Dynamic PS1 advanced once",
                    assert_active_prompt_text("[2]"),
                ),
        )
        .with_step(
            new_step_with_default_assertions("Submit second blank prompt")
                .with_keystrokes(&["enter"])
                .add_named_assertion(
                    "Dynamic PS1 advanced once",
                    assert_active_prompt_text("[3]"),
                ),
        )
}

pub fn test_bootstrap_with_no_script_execution_block() -> Builder {
    new_builder()
        .with_step(wait_until_bootstrapped_single_pane_for_tab(0))
        .with_step(
            TestStep::new("Ensure there are no visible blocks")
                .with_keystrokes(&["cmdorctrl-up"])
                .add_assertion(move |app, window_id| {
                    let views: Vec<ViewHandle<Workspace>> = app.views_of_type(window_id).unwrap();
                    let workspace = views.first().unwrap();
                    let terminal_view = workspace.read(app, |workspace, _| {
                        workspace
                            .get_pane_group_view_unchecked(0)
                            .read(app, |pane_group, ctx| {
                                pane_group
                                    .terminal_view_at_pane_index(0, ctx)
                                    .expect("View should be defined at pane 0")
                                    .clone()
                            })
                    });
                    terminal_view.read(app, |view, _| {
                        async_assert!(
                            view.selected_blocks_tail_index().is_none(),
                            "There should not be any blocks the user can select"
                        )
                    })
                }),
        )
}

pub fn test_instant_prompt_bootstrap() -> Builder {
    new_builder()
        .set_should_run_test(|| {
            // Only run this one on zsh
            let (starter, _) = current_shell_starter_and_version();
            matches!(starter.shell_type(), shell::ShellType::Zsh)
        })
        .with_setup(|utils| {
            // If the instant prompt var is not set to off, hang forever.
            let dir = utils.test_dir();
            write_rc_files_for_test(
                dir,
                r#"if [[ "$POWERLEVEL9K_INSTANT_PROMPT" != "off" ]]; then read; fi"#,
                [ShellRcType::Zsh],
            );
        })
        .with_step(wait_until_bootstrapped_single_pane_for_tab(0))
}

/// Ensure this issue doesn't happen again.
/// https://github.com/warpdotdev/Warp/issues/2636
/// Bootstrapping was failing when PROMPT_COMMAND was an array
pub fn test_bash_bootstraps_with_prompt_command_array() -> Builder {
    new_builder()
        .set_should_run_test(|| {
            // Only run this one on bash
            let (starter, version) = current_shell_starter_and_version();
            matches!(starter.shell_type(), shell::ShellType::Bash)
                && version_compare::compare_to(version, "5.1", Cmp::Ge).unwrap_or(false)
        })
        .with_setup(|utils| {
            let dir = utils.test_dir();
            write_rc_files_for_test(
                dir,
                r#"
PROMPT_COMMAND=('printf "\033]0;TEST_TAB_TITLE\a"' 'echo hello')
"#,
                [ShellRcType::Bash],
            );
        })
        .with_step(wait_until_bootstrapped_single_pane_for_tab(0))
        .with_step(execute_command_for_single_terminal_in_tab(
            0, /*tab_idx*/
            "ls".to_string(),
            ExpectedExitStatus::Success,
            (),
        ))
        .with_step(tab_title_step(
            "Assert the user's tab title used",
            "TEST_TAB_TITLE".to_string(),
        ))
        .with_step(execute_command_for_single_terminal_in_tab(
            0,
            "PROMPT_COMMAND+=(':')".to_string(),
            ExpectedExitStatus::Success,
            (),
        ))
        .with_step(execute_command_for_single_terminal_in_tab(
            0,
            "echo after_prompt_callback".to_string(),
            ExpectedExitStatus::Success,
            "after_prompt_callback",
        ))
}

pub fn test_zsh_bootstraps_with_strict_options_in_zshrc() -> Builder {
    new_builder()
        .set_should_run_test(|| {
            let (starter, _) = current_shell_starter_and_version();
            starter.shell_type() == ShellType::Zsh
        })
        .with_setup(|utils| {
            write_rc_files_for_test(
                utils.test_dir(),
                "setopt NO_UNSET GLOB_SUBST\n",
                [ShellRcType::Zsh],
            );
        })
        .with_step(wait_until_bootstrapped_single_pane_for_tab(0))
        // The brackets in the command must reach Warp literally, even with GLOB_SUBST enabled.
        .with_step(execute_command_for_single_terminal_in_tab(
            0,
            r#"print -r -- "$options[globsubst] $options[unset]""#.to_string(),
            ExpectedExitStatus::Success,
            "on off",
        ))
}

/// Ensures that the zsh bootstrap script's precmd/preexec hooks work correctly when the user
/// has `setopt nounset` (set -u) enabled. This option causes the shell to error when referencing
/// unset variables, so we need to use `${VAR:-}` syntax for external environment variables.
///
/// The test enables nounset after bootstrap completes, then runs commands to trigger the
/// precmd and preexec hooks which reference various environment variables.
pub fn test_zsh_bootstraps_with_nounset_option() -> Builder {
    new_builder()
        .set_should_run_test(|| {
            // Only run this one on zsh
            let (starter, _) = current_shell_starter_and_version();
            matches!(starter.shell_type(), shell::ShellType::Zsh)
        })
        .with_step(wait_until_bootstrapped_single_pane_for_tab(0))
        // Enable nounset after bootstrap, then run a command to trigger precmd/preexec hooks
        .with_step(execute_command_for_single_terminal_in_tab(
            0,
            "setopt nounset".to_string(),
            ExpectedExitStatus::Success,
            (),
        ))
        // Run another command to verify precmd/preexec work with nounset enabled
        .with_step(execute_command_for_single_terminal_in_tab(
            0,
            "echo 'nounset test passed'".to_string(),
            ExpectedExitStatus::Success,
            "nounset test passed",
        ))
}

pub fn test_zsh_bootstraps_with_glob_subst() -> Builder {
    new_builder()
        .set_should_run_test(|| {
            let (starter, _) = current_shell_starter_and_version();
            starter.shell_type() == ShellType::Zsh
        })
        .with_setup(|utils| {
            write_rc_files_for_test(
                utils.test_dir(),
                r#"setopt GLOB_SUBST
alias warp_list='ls *.txt'
warp_glob_probe() { print -r -- "$options[globsubst]"; }
"#,
                [ShellRcType::Zsh],
            );
        })
        .with_step(wait_until_bootstrapped_single_pane_for_tab(0))
        .with_step(
            TestStep::new("Preserve glob characters in zsh aliases").add_assertion(
                |app, window_id| {
                    single_terminal_view_for_tab(app, window_id, 0).read(app, |view, ctx| {
                        let session = view
                            .active_session()
                            .as_ref(ctx)
                            .session(ctx)
                            .expect("zsh session should be bootstrapped");
                        async_assert_eq!(
                            session.aliases().get("warp_list").map(String::as_str),
                            Some("ls *.txt")
                        )
                    })
                },
            ),
        )
        .with_step(execute_command_for_single_terminal_in_tab(
            0,
            "warp_glob_probe".to_string(),
            ExpectedExitStatus::Success,
            "on",
        ))
}

pub fn test_zsh_bootstrap_preserves_shell_metadata() -> Builder {
    new_builder()
        .set_should_run_test(|| {
            let (starter, _) = current_shell_starter_and_version();
            starter.shell_type() == ShellType::Zsh
        })
        .with_setup(|utils| {
            write_rc_files_for_test(
                utils.test_dir(),
                r#"export EDITOR=$'editor "\\경로"\t\b\r\f\nend'
warp_fixture_function() { :; }
"#,
                [ShellRcType::Zsh],
            );
        })
        .with_step(wait_until_bootstrapped_single_pane_for_tab(0))
        .with_step(
            new_step_with_default_assertions("Open a new tab")
                .with_keystrokes(&[cmd_or_ctrl_shift("t")]),
        )
        .with_step(wait_until_bootstrapped_single_pane_for_tab(1))
        .with_step(
            TestStep::new("Check zsh shell metadata").add_assertion(|app, window_id| {
                single_terminal_view_for_tab(app, window_id, 1).read(app, |view, ctx| {
                    let session = view
                        .active_session()
                        .as_ref(ctx)
                        .session(ctx)
                        .expect("zsh session should be bootstrapped");
                    let has_fixture = session.functions().contains("warp_fixture_function");
                    let reads_stdin = session
                        .shell()
                        .options()
                        .as_ref()
                        .is_some_and(|options| options.contains("shinstdin"));
                    async_assert_eq!(
                        (session.editor(), has_fixture, reads_stdin),
                        (Some("editor \"\\경로\"\t\x08\r\x0c\nend"), true, true),
                        "zsh metadata should reflect the interactive shell"
                    )
                })
            }),
        )
}

/// Regression test for https://github.com/warpdotdev/warp/issues/7099: a `.zshrc` that enables
/// vi-mode key bindings via `autoload -Uz cursor_mode; cursor_mode` (mirroring the reporter's
/// exact repro; prezto's `init.zsh` does the same thing) must not leak leftover buffer content,
/// nor corrupt the command text, into the next command -- even when the line editor is in vi
/// command (normal) mode, as it transiently can be after a stray byte from the bootstrap paste.
pub fn test_zsh_cursor_mode_vi_bindings_do_not_corrupt_commands() -> Builder {
    new_builder()
        .set_should_run_test(|| {
            // cursor_mode/prezto are zsh-specific.
            let (starter, _) = current_shell_starter_and_version();
            matches!(starter.shell_type(), shell::ShellType::Zsh)
        })
        .with_setup(|utils| {
            let dir = utils.test_dir();
            write_rc_files_for_test(
                dir,
                r#"
mkdir -p "$HOME/.zfunctions"
cat > "$HOME/.zfunctions/cursor_mode" << 'CURSOR_MODE_EOF'
bindkey -v
CURSOR_MODE_EOF
fpath=("$HOME/.zfunctions" $fpath)
autoload -Uz cursor_mode
cursor_mode
function zle-line-init() { zle -K vicmd }
zle -N zle-line-init
"#,
                [ShellRcType::Zsh],
            );
        })
        .with_step(wait_until_bootstrapped_single_pane_for_tab(0))
        .with_step(clear_blocklist_to_remove_bootstrapped_blocks())
        // Leaves "LEFTOVER_RESIDUE" pending in the line editor's buffer for the *next* prompt,
        // simulating genuine leftover bootstrap-paste bytes Warp has no visibility into.
        .with_step(execute_command_for_single_terminal_in_tab(
            0,
            "print -z LEFTOVER_RESIDUE".to_string(),
            ExpectedExitStatus::Success,
            (),
        ))
        .with_step(execute_command_for_single_terminal_in_tab(
            0,
            "echo cursor_mode_vi_ok".to_string(),
            ExpectedExitStatus::Success,
            "cursor_mode_vi_ok",
        ))
}

/// Regression test for CORE-3804: a profile that selects PSReadLine's vi edit mode must not
/// corrupt submitted commands.
pub fn test_pwsh_vi_edit_mode_does_not_corrupt_commands() -> Builder {
    new_builder()
        .set_should_run_test(|| {
            let (starter, _) = current_shell_starter_and_version();
            matches!(starter.shell_type(), shell::ShellType::PowerShell)
        })
        .with_setup(|utils| {
            let dir = utils.test_dir();
            write_rc_files_for_test(
                dir,
                "Set-PSReadLineOption -EditMode Vi",
                [ShellRcType::PowerShell],
            );
        })
        .with_step(wait_until_bootstrapped_single_pane_for_tab(0))
        .with_step(clear_blocklist_to_remove_bootstrapped_blocks())
        .with_step(execute_command_for_single_terminal_in_tab(
            0,
            "echo vi_edit_mode_ok".to_string(),
            ExpectedExitStatus::Success,
            "vi_edit_mode_ok",
        ))
        .with_step(execute_command_for_single_terminal_in_tab(
            0,
            "Write-Output second_command_ok".to_string(),
            ExpectedExitStatus::Success,
            "second_command_ok",
        ))
}

pub fn test_bash_bootstraps_with_prompt_command_array_that_sets_ps1() -> Builder {
    new_builder()
        .set_should_run_test(|| {
            // Only run this one on bash
            let (starter, version) = current_shell_starter_and_version();
            matches!(starter.shell_type(), shell::ShellType::Bash)
                && version_compare::compare_to(version, "5.1", Cmp::Ge).unwrap_or(false)
        })
        .with_user_defaults(std::collections::HashMap::from([(
            HonorPS1::storage_key().to_owned(),
            true.to_string(),
        )]))
        .with_setup(|utils| {
            let dir = utils.test_dir();
            write_rc_files_for_test(
                dir,
                r#"
function custom_prompt() {
    PS1="darmok@tanagra$ "
}
PROMPT_COMMAND=('printf "\033]0;SHAKA WHEN THE WALLS FELL\a"' 'custom_prompt')
"#,
                [ShellRcType::Bash],
            );
        })
        .with_step(wait_until_bootstrapped_single_pane_for_tab(0))
        .with_step(execute_command_for_single_terminal_in_tab(
            0, /*tab_idx*/
            "ls".to_string(),
            ExpectedExitStatus::Success,
            (),
        ))
        .with_step(tab_title_step(
            "Assert the user's tab title used",
            "SHAKA WHEN THE WALLS FELL".to_string(),
        ))
        .with_step(
            new_step_with_default_assertions("Check PS1 value").add_assertion(
                move |app, window_id| {
                    let terminal_view = single_terminal_view_for_tab(app, window_id, 0);
                    let prompt = terminal_view.read(app, |view, _ctx| {
                        let model = view.model.lock();
                        let block = model
                            .block_list()
                            .blocks()
                            .last()
                            .expect("After bootstrapping, we should have a block");
                        block.prompt_to_string()
                    });
                    async_assert_eq!(
                        prompt,
                        "darmok@tanagra$ ",
                        "prompt should be 'darmok@tanagra$ ' but got '{prompt}' instead"
                    )
                },
            ),
        )
}
