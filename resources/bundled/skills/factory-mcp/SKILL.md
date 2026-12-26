---
name: factory-mcp
description: Use the Warp Factory MCP to hand work to a software factory and collaborate with it — send local work to the cloud, find Factory runs from a Slack thread, Linear ticket, or description, and pull work down to test or iterate locally and hand it back
---

# Factory MCP

The canonical Factory workflow is served by the connected `warp-factory` MCP
server so its instructions stay synchronized with the live tool schemas.

Before invoking a Factory MCP tool:

1. Confirm the `warp-factory` server and its tools are available. If they are
   unavailable, stop and tell the user that Factory MCP must be connected and
   authenticated.
2. Read `skill://warp/factory-mcp/SKILL.md`, then follow the returned skill and
   its referenced resources. If the skill cannot be read, use the server
   instructions and live tool descriptions.

Use the runs-based tools for discovery, status, conversation history, and
handoff. Keep the `run_id` returned by the server to refer to the same run
when you hand work back. Treat live tool descriptions and input schemas as
authoritative.
