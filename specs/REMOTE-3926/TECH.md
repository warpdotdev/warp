# Recover rejected GitHub credentials in hosted `gh` commands

## Summary

In [REMOTE-3926](https://linear.app/warpdotdev/issue/REMOTE-3926), a second run rotates the
shared GitHub creator OAuth grant while the first run still has the old token. The first run's
`gh` commands can fail until its next periodic refresh. Recover in the same live sandbox when
GitHub rejects the Warp-managed credential. Retry only known read-only commands.

## Behavior

- Start with newly launched native Oz runs on Warp-hosted Namespace Linux x86_64. Require Warp's
  shipped `gh`, the Warp-managed `github.com` config, and a credential issued from the run
  creator's user OAuth grant. If any of these conditions cannot be confirmed, run `gh` unchanged.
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

## Technical design

1. **Install for the run.** At native harness launch, after environment setup
   (`app/src/ai/agent_sdk/driver.rs`), resolve `gh` using the effective shell PATH. Add a per-run
   launcher only when the resolved executable is the sidecar's managed `gh`. Invoke that exact
   executable, not `gh` via PATH. Do not replace it on disk. Unsupported commands pass through
   with unchanged arguments, environment, and stdio. Also pass through aliases, extensions,
   auth/config overrides, debug or forced modes, unknown flags, `--web`, and `gh api` (which can
   become a write when fields are supplied). Leave Git credential-helper invocations untouched.
2. **Prove rejection.** Before the first call, require the selected token and config to agree
   with the driver's last managed write. A `GH_TOKEN` or `GITHUB_TOKEN` override, alternate
   config, ambiguous host or account, or unmanaged change disqualifies the invocation.
   Treat only the shipped CLI's recognized auth-failure result for the selected command as a
   candidate. Confirm with an authenticated `GET https://api.github.com/user` using the same
   managed token and no redirects; only HTTP 401 confirms rejection. The driver runs the probe
   and never exposes its request or response to the launcher. Capture output within a fixed
   bound for supported reads; on overflow, pass through and disarm retry. Preserve TTY and
   cancellation behavior. For writes, observe the failure without suppressing original output.
3. **Fetch and apply in the driver.** Use a private, per-run Unix socket and credential
   generations. Keep the socket under an owner-only directory. The launcher cannot supply a
   task, auth principal, host, or token. The driver uses its existing workload authorization
   and sends one GitHub-only request on the existing `taskGitCredentials` endpoint
   (`app/src/server/server_api/ai.rs`; `warp-server/logic/ai/ambient_agents/git_credentials.go`).
   Reuse provider selection with partial refresh. Do not force an OAuth exchange. Carry a
   positive creator-user-OAuth source marker from the server issuance path to the client.
   An absent marker disables recovery; older servers retain today's bootstrap and polling
   behavior. Do not infer provenance from `Legacy` mode, token prefixes, or author identity.
4. **Coordinate with polling.** Share one per-run refresh/apply coordinator with
   `app/src/ai/agent_sdk/driver/git_credentials.rs`. Coalesce concurrent rejections of a
   generation. If polling has already applied a valid replacement, use it without another
   fetch. Briefly rate-limit repeat failures for an unchanged generation (30 seconds), and
   bound the on-demand probe and recovery to five seconds total with no background retry.
   Recheck that the managed config is still current before applying. Update only the
   `github.com` token atomically in `hosts.yml`; do not write other credential stores.
   The periodic path keeps its current interval and continues updating its usual stores.
   Drop the endpoint on run teardown. Record only outcome, timing, and retry disposition,
   never token material, fingerprints, command output, or request headers.

## Decisions and limits

- Use a launcher and the existing credential endpoint. A shell hook misses nested invocations.
  Faster polling leaves a rejection window and cannot recover the failed read. A patched `gh`
  build could classify rejections at the HTTP boundary, but adds packaging and maintenance for
  this first slice. Conservative pass-through is preferable to guessing at unsupported shapes.
- The initial command forms and native harness are the proposed first slice. No change to
  ordinary Git, customer binaries or credentials, GitHub Enterprise, other harnesses or runners,
  same-sandbox resume, or deployment. Keep recovery disabled by default pending rollout.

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
