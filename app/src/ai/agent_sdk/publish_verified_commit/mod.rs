use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use async_compat::Compat;
use chrono::{TimeDelta, Utc};
use warp_cli::{OZ_RUN_ID_ENV, PublishVerifiedCommitArgs};
use warp_graphql::queries::task_restricted_git_credentials::{
    GitHubCredentialMode, RestrictedTaskGitCredentialsOutput,
};
use warpui::platform::TerminationMode;
use warpui::{AppContext, SingletonEntity as _};

use self::github::GitHub;
use self::local_git::{LocalGit, Snapshot};
use super::AgentDriverRunner;
use super::common::set_ambient_task_context_from_run_id;
use crate::server::server_api::ServerApiProvider;

mod github;
mod local_git;

pub(super) fn run(args: PublishVerifiedCommitArgs, ctx: &mut AppContext) -> Result<()> {
    ensure!(
        std::env::var("WARP_GITHUB_CREDENTIAL_MODE").as_deref() == Ok("restricted_installation"),
        "Verified commit publishing requires a restricted GitHub cloud run"
    );
    let run_id = std::env::var(OZ_RUN_ID_ENV).context("No active Oz run ID")?;
    let task_id = set_ambient_task_context_from_run_id(ctx, &run_id)?;
    let local = LocalGit::new(std::env::current_dir()?);
    let repository = local.origin_repository()?;
    let snapshot = local.snapshot()?;
    let message = std::fs::read_to_string(&args.message_file)
        .map_err(|_| anyhow::anyhow!("Could not read the UTF-8 commit message file"))?;
    ensure!(
        !message.trim().is_empty() && !message.contains('\0'),
        "Invalid commit message"
    );
    let base_ref = args.base.map(|base| format!("refs/heads/{base}"));
    if let Some(base_ref) = &base_ref {
        local.check_branch(base_ref)?;
    }
    let server = ServerApiProvider::as_ref(ctx).get();
    let runner = ctx.add_singleton_model(|_| AgentDriverRunner);
    runner.update(ctx, move |_, ctx| {
        ctx.spawn(Compat::new(async move {
            let workload_token = warp_isolation_platform::issue_workload_token(Some(Duration::from_secs(300)))
                .await.map_err(|_| anyhow::anyhow!("Could not obtain a workload token for the active run"))?;
            let credentials = server.get_github_commit_credential(task_id.to_string(), workload_token.token, repository.clone())
                .await.map_err(|_| anyhow::anyhow!("Restricted GitHub publish credential unavailable for this run and repository"))?;
            let (github, repository_id, bot) = github_for_credentials(repository, credentials)?;
            publish(&github, &local, &snapshot, repository_id, &bot, &message, base_ref.as_deref()).await
        }), |_, result, ctx| match result {
            Ok(commit) => {
                println!("{commit}");
                ctx.terminate_app(TerminationMode::ForceTerminate, None);
            }
            Err(error) => super::report_fatal_error(error, ctx),
        });
    });
    Ok(())
}

fn github_for_credentials(
    repository: String,
    response: RestrictedTaskGitCredentialsOutput,
) -> Result<(GitHub, u64, String)> {
    ensure!(
        response.github_credential_mode == GitHubCredentialMode::RestrictedInstallation
            && response.failed_hosts.is_empty(),
        "Expected a restricted GitHub credential response"
    );
    let [credential] = response.credentials.as_slice() else {
        anyhow::bail!("Expected one restricted GitHub credential");
    };
    ensure!(
        credential.host == "github.com"
            && !credential.token.is_empty()
            && credential
                .expires_at
                .is_some_and(|expires_at| expires_at.utc() > Utc::now() + TimeDelta::minutes(5)),
        "Invalid or expired restricted GitHub credential"
    );
    let id = credential
        .repository_scope
        .as_deref()
        .and_then(|scope| scope.strip_prefix("repository:"))
        .and_then(|id| id.parse::<u64>().ok())
        .filter(|id| *id > 0)
        .context("Expected a credential scoped to exactly one GitHub repository")?;
    let bot = credential
        .username
        .as_deref()
        .filter(|name| name.ends_with("[bot]") && name.len() > "[bot]".len())
        .context("Missing GitHub App bot identity")?;
    Ok((
        GitHub::new(repository, &credential.token)?,
        id,
        bot.to_owned(),
    ))
}

async fn publish(
    github: &GitHub,
    local: &LocalGit,
    snapshot: &Snapshot,
    repository_id: u64,
    bot: &str,
    message: &str,
    base_ref: Option<&str>,
) -> Result<String> {
    let parent_tree = local.parent_tree(&snapshot.parent)?;
    ensure!(snapshot.tree != parent_tree, "No staged changes to publish");
    let repo = github.check_repository(repository_id).await?;
    let branch_tip = github.branch_tip(&snapshot.branch).await?;
    match base_ref {
        None => ensure!(
            branch_tip.as_deref() == Some(&snapshot.parent),
            "Remote branch is absent or differs from the local parent; use --base only for a new branch"
        ),
        Some(base_ref) => {
            ensure!(
                branch_tip.is_none(),
                "Remote branch already exists; --base is for a new branch"
            );
            ensure!(
                github.branch_tip(base_ref).await?.as_deref() == Some(&snapshot.parent),
                "Remote base does not match the local parent"
            );
        }
    }
    github
        .upload_tree(local, parent_tree, &snapshot.tree)
        .await?;
    let commit = github
        .create_verified_commit(&repo, snapshot, message, bot)
        .await?;
    local.ensure_unchanged(snapshot)?;
    github.check_local_origin(local)?;
    github
        .publish_ref(
            &repo,
            &snapshot.branch,
            &snapshot.parent,
            &commit,
            base_ref.is_some(),
        )
        .await?;
    local.reconcile(snapshot, &commit).with_context(|| {
        format!("Published {commit}, but could not reconcile the local branch. Do not publish again; fetch and inspect the branch first")
    })?;
    Ok(commit)
}

fn is_oid(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
#[path = "mod_tests.rs"]
mod tests;
