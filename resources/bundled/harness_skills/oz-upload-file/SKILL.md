---
name: oz-upload-file
description: Upload a local file to the Oz platform as a conversation artifact.
---
Use this for supplemental files that should be attached to the task but should NOT be committed to the repo or included in the PR — e.g. logs, generated reports, or other large or derived outputs.

Do NOT use this for source code, tests, docs, or any change that should be reviewed and merged through a PR. Those belong in a commit, not as an artifact.

Do NOT use this for a screenshot of the screen when your tool list has the `report_screenshot` tool: report the screenshot with that tool instead. A file uploaded here is a plain file artifact, so it is left out of the pull request description's artifacts block and of media links. Only when `report_screenshot` is not in your tool list is uploading the image file here the way to attach it.

Only call this after the file already exists on disk.

```sh
"$OZ_CLI" artifact upload '<path>' --run-id "$OZ_RUN_ID" --description '<description>'
```

Replace `<path>` with the absolute path to the file. Include a `--description` when it adds useful context about what the file is or why it is attached (e.g. "server log from the failing request", "profiler output for slow query"). Omit when the file name alone is self-explanatory.
