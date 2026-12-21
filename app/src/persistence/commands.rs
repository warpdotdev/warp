use anyhow::Result;
use diesel::sqlite::SqliteConnection;
use diesel::{ExpressionMethods, QueryDsl, RunQueryDsl};
use warp_core::command::ExitCode;

use crate::terminal::ShellHost;

/// Returns the command that was run right after `command`
/// in the same session, if any.
pub fn get_next_command(
    conn: &mut SqliteConnection,
    command: &persistence::model::Command,
) -> Result<persistence::model::Command> {
    let next_command = persistence::schema::commands::dsl::commands
        .filter(persistence::schema::commands::columns::id.gt(command.id))
        .filter(persistence::schema::commands::columns::session_id.eq(&command.session_id))
        // Skip any empty blocks
        .filter(persistence::schema::commands::columns::command.ne(""))
        .order(persistence::schema::commands::columns::id.asc())
        .limit(1)
        .first::<persistence::model::Command>(conn)?;
    Ok(next_command)
}

/// Returns the commands that were run right before `command`
/// in the same session, if any. They are ordered from oldest to newest.
pub fn get_previous_commands(
    conn: &mut SqliteConnection,
    command: &persistence::model::Command,
    num_commands: usize,
) -> Result<Vec<persistence::model::Command>> {
    let previous_commands = persistence::schema::commands::dsl::commands
        .filter(persistence::schema::commands::columns::id.lt(command.id))
        .filter(persistence::schema::commands::columns::session_id.eq(&command.session_id))
        // Skip any empty blocks
        .filter(persistence::schema::commands::columns::command.ne(""))
        .order(persistence::schema::commands::columns::id.desc())
        .limit(num_commands as i64)
        .load::<persistence::model::Command>(conn)?;
    Ok(previous_commands.into_iter().rev().collect())
}

/// Gets the last num_commands times the same command was run in a similar context
/// (same pwd, exit code, shell, hostname), from newest to oldest.
pub fn get_same_commands_from_history(
    conn: &mut SqliteConnection,
    command: &str,
    pwd: &Option<String>,
    exit_code: ExitCode,
    shell_host: Option<&ShellHost>,
    num_commands: usize,
) -> Result<Vec<persistence::model::Command>> {
    let commands = persistence::schema::commands::dsl::commands
        .filter(persistence::schema::commands::columns::command.eq(command))
        .filter(persistence::schema::commands::columns::pwd.eq(pwd))
        .filter(persistence::schema::commands::columns::exit_code.eq(exit_code.value()))
        .filter(
            persistence::schema::commands::columns::shell
                .eq(shell_host.map(|host| host.shell_type.name())),
        )
        .filter(
            persistence::schema::commands::columns::hostname
                .eq(shell_host.map(|host| &host.hostname)),
        )
        // Get newest to oldest commands.
        .order(persistence::schema::commands::columns::id.desc())
        .limit(num_commands as i64)
        .load::<persistence::model::Command>(conn)?;

    Ok(commands)
}
