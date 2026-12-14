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
2. **Use the checkout result, not the checkout name.** Carry the resolved logical and effective
   clone identities of successful startup checkouts from environment preparation to harness
   startup. Join the inputs to the helper's effective requests and successful outcomes; do not
   use the telemetry snapshot or a bare success exit code to infer identity. The helper can
   accept pre-existing directories without proving their source. An unverified reused target
   does not qualify; a prewarmed checkout qualifies only with retained preparation evidence
   that matches the assigned plan. Record the filesystem identity of the checkout and its
   `.git` directory when the helper materializes it. Recheck both after setup and assignment
   commands, before trusting the path, so a replacement at the same name is not accepted.
   Do not use a mutable Git `origin` as proof or require an unchanged commit across workers.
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
   session-open request. Return a bounded restore-stage error that distinguishes a legacy
   mismatch from an unavailable or unsafe saved directory. Do not include paths, repository
   names, transcript contents, or the raw filesystem error in the status or new diagnostics.
   If the selected directory differs from the default and ACP cannot reopen or refuses,
   fail that continuation rather than starting a fresh session from the override.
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
  path, a symlink escape, a replaced directory, and a legacy mismatch. Assert the bounded
  failure has no paths or transcript data and there are no native writes or session-open
  requests. Also assert that refusal to reopen from a validated override does not send
  `session/new`.
