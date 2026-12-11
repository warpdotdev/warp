# Recover rejected GitHub credentials in hosted `gh` commands

## Summary

In [REMOTE-3926](https://linear.app/warpdotdev/issue/REMOTE-3926), one run refreshes a shared
GitHub OAuth grant. GitHub rejects the old token that another run still has. Its `gh` commands
can fail until the next refresh. Use the existing refresh path when `gh` fails for this reason.
Retry a supported read once. Do not retry a write.

## First supported environment

Start with newly launched native Oz runs on Warp-hosted Namespace Linux x86_64. This is the
runner platform recorded for the affected lead runs. One affected child used native Oz. Start
with this one combination so we can test a known `gh` build, PATH setup, and terminal behavior
end to end. The CPU architecture limits initial support; it does not cause the bug.

Install the launcher when the run starts. This lets the driver set PATH and link the launcher
to that run's refresh loop before any command needs it. Once installed, the launcher can
recover a failed command in the same live sandbox. We do not add it to an already-running
shell or change how a run resumes in an existing sandbox.

## Behavior

- Require Warp's shipped `gh`, the Warp-managed `github.com` config, and a token from the run
  creator's user OAuth grant. If any condition cannot be confirmed, run `gh` unchanged.
- Retry once for `gh auth status` (plain text; only `github.com`), `gh pr view` (current PR or
  numeric PR), and `gh pr list` (default or an explicit limit). Permit an explicit
  `--hostname github.com` on `auth status`, and `--repo [github.com/]OWNER/REPO` on PR commands.
  Permit `--json` with a field list on `pr view` and `pr list` without filters or templates.
  Without `--repo`, require an unambiguous GitHub.com repo from the working directory. Require
  a confirmed rejection, a different credential, and no first-attempt result already emitted.
- For supported noninteractive forms of `gh pr create` (explicit head, title, and body) and
  `gh pr merge` (numeric PR and explicit merge method), refresh on confirmed rejection and
  return the original result. A subsequent invocation can use the replacement. Never replay a
  write, even if no action appears to have occurred.
- If confirmation, fetch, or apply fails, or the credential is unchanged, return the original
  streams and exit status. If a read is retried, return only the retry's streams and status.
  Do not retry on network errors, permission or rate limit responses, or text alone.

## What we reuse

- **Forge credentials:** About every 50 minutes, the driver uses the run's workload identity
  to call `taskGitCredentials`. It writes the returned access tokens to the local stores for
  Git, `gh`, `glab`, and `az`. The `az` launcher reads the current token file at each invocation;
  it does not fetch a replacement when a command fails. Git's credential helper also only reads
  the local store. Neither is a command retry hook.
- **Server refresh:** GitHub creator OAuth, GitLab user OAuth, and Azure DevOps user OAuth use
  the shared server token source (`warp-server/oauth/token_source.go`). It refreshes near expiry
  and locks the connection so only one caller exchanges the refresh token at a time. A new
  `taskGitCredentials` call can pick up the replacement another run obtained. It can also
  return the same token; a GitHub rejection does not force a server-side exchange. The refresh
  token stays on the server.
- **Other token types:** GitLab Factory accounts and Azure DevOps Factory identities get new
  tokens through their providers. Restricted GitHub runs get a separate App installation
  token and renew it based on its expiry (`driver/git_credentials/restricted.rs`). None of
  these replaces the creator token without changing the identity or access of the run.
- **Managed MCP:** The Warp proxy rejects its own stale or expired bearer before it forwards
  the request. The MCP client can replace the header and repeat that one request
  (`crates/mcp/src/refreshable_headers.rs`). This does not retry a rejection from the upstream
  provider. `gh` is a separate process that can make several requests. Reuse the rule to retry
  only after the token changes, not the MCP transport or its replay logic.

```mermaid
flowchart TD
    subgraph timer["Existing scheduled refresh"]
        poll["Driver timer fires about every 50 minutes"]
        stores["Update the usual Git and CLI credential stores"]
    end

    subgraph shared["Shared driver and server code"]
        fetch["Driver calls taskGitCredentials with the run's workload identity"]
        oauth["Server uses existing token sources and returns current access tokens"]
        apply["Driver uses existing atomic credential file writes"]
        fetch --> oauth
    end

    subgraph recovery["New gh-only recovery"]
        failure["Launcher reports a managed gh auth failure to the driver"]
        probe{"Driver confirms HTTP 401 for the same token?"}
        replacement{"Has the timer already applied a valid replacement?"}
        update["Update only the github.com token in hosts.yml"]
        retry{"Different token applied and read eligible for retry?"}
        read["Retry the read once"]
        original["Keep the original result. Never replay a write."]
        failure --> probe
        probe -->|Yes| replacement
        probe -->|No| original
        replacement -->|Yes| retry
        update --> retry
        retry -->|Yes| read
        retry -->|No| original
    end

    poll -->|Usual providers| fetch
    replacement -->|No: GitHub only| fetch
    oauth -->|Scheduled refresh or valid replacement| apply
    oauth -->|Recovery without a replacement| original
    apply -->|Scheduled refresh| stores
    apply -->|Recovery with a replacement| update
```

## What we add for `gh`

1. **Add a launcher at native Oz startup.** Follow the `az` PATH launcher pattern in
   `app/src/ai/agent_sdk/driver/git_credentials.rs`. After environment setup in `driver.rs`,
   resolve `gh` using the effective shell PATH. Install the launcher only if PATH selects the
   sidecar's `gh`. Run that exact binary. Do not replace it on disk. Pass through unsupported
   commands with their original arguments, environment, and input and output. This includes
   aliases, extensions, auth or config overrides, debug or forced modes, unknown flags, `--web`,
   `gh api`, and Git credential-helper invocations.
2. **Confirm the token was rejected.** Before the command runs, check that the selected token
   and config match the driver's last write. Skip recovery if there is a `GH_TOKEN` or
   `GITHUB_TOKEN` override, a different config, an unclear host or account, or a change the
   driver did not make. On a recognized `gh` auth failure, ask the driver to check the same
   token with `GET https://api.github.com/user`. Do not follow redirects. Only HTTP 401
   confirms rejection. The probe does not share its request or response with the launcher.
   Limit how much output the launcher holds back for reads. If the limit is reached, pass
   through the output and do not retry. Preserve terminal and cancellation behavior. Do not
   hold back the output of writes.
3. **Call the existing refresh code.** Give the launcher a private Unix socket for this run.
   Keep the socket in an owner-only directory and remove it at run teardown. The launcher
   cannot supply a task, identity, host, or token. In the driver, share the workload
   authorization and fetch code with the periodic refresh. Use the existing GitHub-only
   provider selection and partial refresh on `taskGitCredentials`
   (`app/src/server/server_api/ai.rs`; `warp-server/logic/ai/ambient_agents/git_credentials.go`).
   Add a field so the server can identify a token it issued from the creator's user OAuth
   grant. If that field is absent, do not recover. Do not infer the source from `Legacy` mode,
   the token prefix, or the author. Older servers still support startup and polling.
4. **Share refresh state with the timer.** Handle simultaneous failures for the same token
   with one fetch. If the timer already applied a valid replacement, use it instead. If the
   token did not change, skip further recovery attempts for that token for 30 seconds. Allow
   five seconds total for the probe and refresh. Do not retry the fetch in the background.
   Check the managed config again before writing. Reuse the atomic `hosts.yml` write code,
   but change only the `github.com` token during recovery. Leave the periodic refresh
   interval and its existing writes alone. Log the outcome, time spent, and whether the
   command retried. Do not log token data, fingerprints, command output, or request headers.

## Decisions and limits

- Use a launcher and the existing credential endpoint. A shell hook misses nested invocations.
  Faster polling leaves a rejection window and cannot recover the failed read. A patched `gh`
  build could classify rejections at the HTTP boundary, but adds packaging and maintenance for
  this first slice. Conservative pass-through is preferable to guessing at unsupported shapes.
- No change to ordinary Git, customer binaries or credentials, GitHub Enterprise, other
  harnesses or runners, same-sandbox resume, or deployment. Keep recovery off by default.

## Validation

- Run the targeted `warp` driver tests (`cargo nextest run -p warp -E 'test(gh_recovery)'`).
  Exercise eligible read retry, write refresh with zero replays, unchanged or revoked
  credentials, an unrelated failure, and provider/host/config and environment exclusions.
  Assert one fetch for concurrent rejections and no overwrite when a timer wins the race
  or the user changes the config. Verify the normal Git store and other hosts are unchanged.
- Test the server's issuance marker for creator user OAuth, executor credentials, webhook
  installation credentials, and restricted mode. Verify a new client against the older
  GraphQL shape keeps bootstrap and polling but does not enable recovery.
- On a non-production Namespace Linux x86_64 runner, run the built candidate with its shipped
  `gh` and two native Oz runs on a disposable shared creator grant. Rotate it from run B
  between run A's polls. On the baseline, show run A's read fails; on the candidate, show the
  same read returns one successful result in run A's existing sandbox after one fetch.
  Exercise the actual terminal and a script on PATH without changing exit/output behavior.
  Separately verify a rejected write is invoked once and a following read uses the replacement.
  Use no customer credentials or production rollout.
