---
name: oz-report-pr
description: Report a pull request back to the Oz platform after creating one, and get the managed artifacts block (screenshots, video recordings, plans) that belongs in its description when creating the pull request or refreshing its artifacts.
---
## Report the pull request

After creating a pull request, report it to Oz by running:

```sh
"$OZ_CLI" harness-support report-artifact pull-request --url '<url>' --branch '<branch>'
```

Replace `<url>` with the full pull request URL and `<branch>` with the branch name.

For Self-improvement runs, this reports the artifact only. Use `oz-self-improvement`
after artifact reporting to submit change metadata and the complete assessment before finishing.

## Artifacts block in the pull request description

The pull request description carries one managed artifacts block holding the video recordings, screenshots and plans this run produced. When creating a pull request or refreshing its managed artifacts (for example after reporting more screenshots or recordings), run:

```sh
"$OZ_CLI" harness-support pr-media-markdown
```

- It prints the complete block, from `<!-- warp:pr-description-artifacts start -->` to `<!-- warp:pr-description-artifacts end -->`, with its contents already in the required order: video recordings, then screenshots, then plans. Put what it prints at the end of the pull request description, verbatim, after the body you write. Do not edit or reorder it, and do not wrap it in another pair of markers.
- Any attribution line your instructions ask for (for example a "This PR was created by Warp" line) is part of the body you write: put it at the end of that body, above the block, never below it.
- Always include the block, even when it is empty. If the pull request already exists and its description has no block yet, edit the description to add it at the end.
- Anything printed after the end marker is regression context. Keep it where it is printed: after the block, outside it, with nothing but blank lines between the end marker and it. It must be the very last content of the description. Add nothing after its last line, not even a blank line.
- When refreshing, fetch the current pull request description and replace only the complete block, start marker through end marker, with the newly printed block, preserving every byte outside it. Keep at most one block.
- The block only contains media that was published to this run: screenshots reported with the `report_screenshot` tool and recordings published by `stop_recording`. An image a tool merely showed you, or a file uploaded as a plain artifact, does not appear in it.
- If the command fails for any reason, for example because this version of the Oz CLI does not have it or this Warp server does not support it, write the description without the block and carry on. Do not write the markers or the media markdown by hand.
