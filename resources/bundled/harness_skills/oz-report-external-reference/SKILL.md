---
name: oz-report-external-reference
description: Report a URL-addressable reference, including a native Factory branch review, back to the run.
---
# Report an external reference

```sh
"$OZ_CLI" harness-support report-external-reference \
  --reference-type '<type>' --url '<url>' --title '<title>'
```

Use the exact HTTPS URL. For native Factory branch reviews, use `factory_review`
and the chosen change title, not the branch name. Do not report a forge PR as a
native Factory review; use `oz-report-pr` for PRs/MRs.

This registers the artifact only. A Self-improvement run must subsequently submit its
complete assessment through `oz-self-improvement` before finishing.
