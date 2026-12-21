---
name: oz-media-links
description: Get shareable links for the screenshots and video recordings this Oz run reported, for posting verification evidence anywhere other than a pull request description (e.g. a Slack message, an issue or PR comment, a Linear comment, or a chat reply).
---
Screenshots and video recordings reported during this run can be shared outside of pull request descriptions. When posting verification evidence to any other destination (e.g. a Slack message, an issue or PR comment, a Linear comment, or a chat reply), get shareable links for the current run's captures by running:

```sh
"$OZ_CLI" harness-support media-artifact-links
```

Each entry has a `kind` (`IMAGE` for a screenshot, `VIDEO` for a video recording), a `description`, and a `view_link`. Add `--output-format json` to get the same entries as JSON.

- Only media reported in this run is returned: screenshots reported with the `report_screenshot` tool and recordings published by `stop_recording`. Captures made by child agents are not included; to share a child agent's media, ask that agent to run this command in its own run and message the links back to you.
- A `view_link` is permission-checked when opened, so it is safe to post externally.
- Pick only the entries relevant to your message — you do not need to post all of them — and format them per the destination's conventions.
- Only add `--include-embeddable-urls` when the destination renders markdown images and you intend to embed content inline; embedded artifacts are made publicly accessible to anyone with the link. Entries then also carry an `embed_url`, and videos a `thumbnail_url`, but only when the team's artifact attachment policy allows embedding. When an entry has no `embed_url`, post its `view_link` instead.
- Do NOT use this for pull request descriptions; use the `oz-report-pr` skill for those.
- If the command fails for any reason, for example because this version of the Oz CLI does not have it, the server reports that media links are not available, or the team's policy disables sharing them, post your message without the links and carry on. Do not publish the media some other way to work around it.
