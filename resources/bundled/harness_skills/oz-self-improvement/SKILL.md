---
name: oz-self-improvement
description: Submit the complete assessment for a third-party Self-improvement run before finishing, including no-change outcomes and reports after review feedback or revisions.
---
# Self-improvement completion report

Use this only for the server-dispatched Self-improvement fixer. Native Oz runs continue
to use their server-side reporting tools.

After reporting each PR/MR through `oz-report-pr` or each native Factory review through
`oz-report-external-reference`, write a JSON file and submit it before `oz-finish-task`:

```sh
"$OZ_CLI" self-improvement report --file /tmp/self-improvement-report.json
```

Use `--file -` to read JSON from standard input. `OZ_RUN_ID` supplies the current run;
do not substitute a source run ID. This uses the current workload credentials and is
an explicit reporting step, not an automatic process-exit hook.

The JSON has three required fields:

- `changes`: an array of `{ "url": "...", "problem": "...", "solution": "..." }`
  for every review filed or revised in this attempt. Problem and Solution are single
  plain-prose paragraphs of at most 500 Unicode characters each. Use the exact review
  URL already reported as an artifact. If it is not linked yet, wait and retry.
- `finding_decisions`: exactly one entry per consumed run/scorer pair in the findings
  index. Use its exact `source_run_id` and numeric `scorer_id`, not scorer names.
  Each entry has `outcome` (`included` or `excluded`) and a nonempty `rationale`.
  An included entry must set `change` to a URL also supplied in `changes`. An excluded
  entry must omit `change`. Explain the evidenced gap/correction or reason for exclusion.
  For a request-driven run without consumed findings, send `[]`.
- `reasoning_summary`: one plain-prose paragraph of at most 1000 Unicode characters
  explaining the assessment and why changes were or were not filed.

No-change runs still submit both arrays and a summary. For example:

```json
{"changes":[],"finding_decisions":[],"reasoning_summary":"No instruction gap justified a change."}
```

For a scorer-driven no-change run, the decisions array must still account for every finding.
The body is limited to 1 MiB, with at most 50 changes and 50 finding decisions.

A successful command means the server committed the complete assessment and requested
reviewer scheduling. The server selects reviewers through the Factory policy; do not
send reviewer overrides. Requesting agents retain their existing handoff responsibility.

Correct rejected reports and retry; do not claim success before submission succeeds.
Each retry replaces all decisions and the summary, upserts supplied change metadata,
and retains omitted changes and existing reviewers. After feedback or revisions, submit
a fresh complete assessment, including metadata for a separate instructions-only review.
Keep excluded findings out of each change's Problem/Solution. Report no measured improvement
unless it was actually measured.
