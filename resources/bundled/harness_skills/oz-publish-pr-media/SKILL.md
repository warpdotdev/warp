---
name: oz-publish-pr-media
description: Get the managed PR-description artifact block, including plans and Self-improvement regression context, without requiring computer use.
---
# PR-description artifacts

When creating or refreshing a PR/MR description, run:

```sh
"$OZ_CLI" harness-support pr-media-markdown
```

The output includes one outer `warp:pr-description-artifacts` block, with videos before
screenshots before plans. Include it even when empty. Keep retained markdown, URLs,
captions and managed markers verbatim; remove superseded media rather than retaining
stale proof. Fetch and read back the stored description after writing it.

Content after the outer end marker is Self-improvement regression context. When the
run's delivery policy requires scorer regressions, place it verbatim as the final content,
with nothing after it. Request-driven or feedback-only changes omit scorer regressions.
Use `--output-format json` for separate `video_markdown`, `screenshot_markdown`,
`plan_artifacts`, and `regressions_markdown` fields.

Plans and regression context are available without computer use. Screenshot/video
publication remains subject to computer-use capability and the team's artifact policy.
Do not enable computer use or publish media by another means to bypass those controls.

On refresh, keep at most one outer block and preserve unrelated body text. Replace
regression context with the current required context, rather than appending duplicate tables.
If this command fails, report the error; do not invent artifacts or claim they were published.
