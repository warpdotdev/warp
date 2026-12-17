# Keep the Claude Code session directory on cold resume

Linear: [REMOTE-3958](https://linear.app/warpdotdev/issue/REMOTE-3958/renaissance-factory-follow-up-fails-while-restoring-claude-code)

## Summary

A cloud Claude Code session started with one managed checkout runs from that checkout. If
its next worker prepares two checkouts, the fresh-session default is the workspace root.
Claude cannot reopen the saved session from that root. On Claude Code/ACP cold continuation,
use the saved launch directory when the current worker can verify it. Reopen the same Claude
session UUID and keep its native history. This change applies to new saves only; it does not
recover the reported runs from their existing saves.

## Technical design

1. **Record where the session started.** Add optional, tagged launch provenance to
   `ClaudeTranscriptEnvelope`. On new cloud ACP saves, record either `WorkspaceRoot` or
   `ManagedCheckout` with the normalized forge, owner/namespace, and repository name.
   If a checkout uses a different clone source from its logical repository, bind both
   identities. Keep the current `cwd` and `uuid` fields. Omit the tag when the checkout
   cannot be verified. Keep older envelopes readable and do not change PTY or local saves.
   Record provenance from the runner's launch context, not from transcript records or the
   session's current shell directory at save time.
2. **Check that the original repository is still there.** A folder named `app` could contain
   `team-a/app` or `team-b/app`. Confirm that the current run was allowed to check out the same
   repository, that the checkout succeeded, and that setup did not replace it.

   Pass the logical repository and actual clone source from environment preparation to harness
   startup. Match each authorized input to the checkout helper's effective request and
   successful result. A folder name, Git `origin`, telemetry snapshot, or success exit code
   alone does not prove what was checked out. A prewarmed checkout qualifies only if its
   retained preparation result matches the assigned plan. Do not trust other unverified
   pre-existing folders. When the helper creates the checkout, record the filesystem identity
   of both the checkout and its `.git` directory. Recheck both after setup and assignment
   commands to detect replacements. Do not require the same Git commit across workers.
3. **Select one session directory before configuring Claude.** In the third-party preparation
   path, after workspace setup and before `AcpHarness::build_runner` configures Claude, resolve
   the same restored server conversation ACP already uses. Fetch and decode its native Claude
   envelope once, using the existing transcript client and missing-state semantics. Apply
   this selection only on a cloud Claude ACP continuation:

   | Saved provenance | Required validation | Session directory |
   | --- | --- | --- |
   | Workspace root | The saved `cwd` is exactly the current workspace root, and that root exists. | The workspace root, even if the new default is a single checkout. |
   | Managed checkout | The saved `cwd` is exactly the path of a currently authorized, verified checkout with matching identities. The checkout is still present, is not a symlink or replacement, and resolves strictly inside the workspace. | The original checkout path, even if the new default differs. |
   | None (legacy or unverified) | The saved `cwd` equals the unchanged default. | The unchanged default. A mismatch fails. |

   Reject invalid provenance even when the current default spelling matches. Use the verified
   path for Claude's project trust and skill publication, native rehydration, ACP
   `session/resume` or `session/load`, and subsequent native capture. Keep
   `rehydrate_claude_transcript`'s exact-CWD guard and use the already decoded envelope for
   write-back. Do not rewrite its CWD, native records, or UUID. The adapter process can stay
   at the normal terminal directory; do not change the workspace root or setup-script directory.
4. **Fail without starting a new session when directory validation fails.** Reject before
   writing Claude project configuration or native transcript/index files, or sending a
   session-open request. Put the relevant message in the top-level run status, not only in a
   nested error or worker log. Use a fixed reason in diagnostics. Do not include paths,
   repository names, session IDs, transcript contents, or raw filesystem errors in the status
   or new diagnostics.

   | Restore failure | Run-status message |
   | --- | --- |
   | Original repository missing or not verifiable | Couldn’t resume Claude Code: Warp couldn’t find or verify the repository where the previous session started. Check that the original repository is configured for this run. |
   | Original workspace root unavailable or not verifiable | Couldn’t resume Claude Code: Warp couldn’t find or verify the working directory where the previous session started. |
   | Older or unverified save with a different directory | Couldn’t resume Claude Code: the previous session started in a different working directory, and the save doesn’t have enough information to verify the original location. |
   | Claude cannot reopen the session from the verified override | Couldn’t resume Claude Code: Warp verified the original working directory, but Claude Code couldn’t reopen the saved session. |

   If the selected directory differs from the default and ACP cannot reopen or refuses, fail
   that continuation rather than starting a fresh session from the override.
   Preserve the current fallback for a missing transcript and for an adapter miss on an
   unchanged directory. Keep fresh runs on the current single-checkout/root rule.

Reference points under `app/src/ai/agent_sdk/`: `driver/environment.rs:848–995,1663–1698`
and `driver/environment_checkout.rs:462–556,824–905` prepare and report checkouts.
`driver/agent_setup.rs:181–270` and `driver.rs:2669–2828,3753–3913` carry startup state into the
runner. `driver/harness/acp/mod.rs:393–421,725–776,900–923,1054–1072` configures Claude, captures
the next save, and opens ACP sessions. `driver/harness/acp/resume.rs:196–245,327–472` handles
rehydration and fallback. `driver/harness/claude_transcript.rs:31–52,319–350` owns the saved
shape and exact-CWD guard.

## Decisions and boundaries

- Use the directory of the saved session rather than starting all Claude sessions at the
  workspace root. This preserves repo-local startup for fresh sessions and does not require
  rewriting Claude's native paths.
- Limit this change to Claude Code over ACP. Claude looks up the native session by working
  directory and session ID. Codex restores by thread ID from date-organized files and rewrites
  the recorded working directory. Pi rewrites its session header's working directory and maps
  the new ACP session ID to the restored file. Codex and Pi can reopen after the directory
  changes, although relative paths may then resolve differently. Claude over PTY shares the
  directory guard, but the reported failure and this fix are on the ACP path.
- Record identity in the same object as the native transcript. Do not infer it for older saves
  from a basename, a historical execution snapshot, or whichever repository now occupies the
  path. An execution snapshot does not identify the writer of the stored transcript.
- No server change, backfill, checkout-plan or permission change, automatic checkout of
  missing repos, additional Claude tool roots, or change to live follow-ups or other harnesses.

## Validation criteria

- Add focused tests to the ACP resume, Claude transcript, and environment test suites. Run
  `cargo nextest run -p warp --lib -E 'test(agent_sdk::driver::harness::acp) | test(agent_sdk::driver::harness::claude_transcript) | test(agent_sdk::driver::environment)'`.
- With fixture checkouts A and B, save a real Claude ACP session started in A. Start a
  separate worker with clean Claude storage and A+B, and feed it that save. Verify one native
  fetch, project configuration and transcript files keyed to A, the same ACP session UUID,
  and the prior turn present in model input for the next prompt. Verify the next saved
  envelope retains A and its identity. Use synthetic prompts and a local/mock model endpoint.
  Show the old worker path fails this fixture and the new path passes.
- Cover a new root save followed by one checkout, an unchanged legacy directory, and fresh
  one- and two-checkout launches. Verify the existing missing-transcript and unchanged-directory
  adapter-miss paths still open a fresh session.
- Reject a missing checkout, another owner or clone source at the saved path, an unapproved
  path, a symlink escape, a replaced directory, and a legacy mismatch. Assert that the
  appropriate fixed message reaches the reported run status and that the status and new
  diagnostics do not include private restore details. Verify that directory validation
  failures make no native writes or session-open requests. Also assert that refusal to
  reopen from a verified override reports its own message and does not send `session/new`.
