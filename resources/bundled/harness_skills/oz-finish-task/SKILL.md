---
name: oz-finish-task
description: Reports a task as succeeded or blocked. This MUST be used before stopping. For child agents, also sends the summary to the parent.
---
# Finish Task
Run the command below before stopping when your task is complete or blocked, even if it was purely informational. A plain-text final response does not replace this command:

```sh
"$OZ_CLI" harness-support finish-task --status <success|failure> --summary '<summary>'
```

- Use `--status success` when the assigned work is complete; this reports `SUCCEEDED`.
- Use `--status failure` when you cannot complete the assigned work or require input and are stopping the run; this reports `BLOCKED`, not `FAILED`, which is reserved for infrastructure failures. The CLI accepts `success` or `failure`, not `blocked`.
- If you need the requester and have no other work, make sure the question reaches them before you stop with `--status failure`. If you're a child, put a new question in your blocked summary so your parent can pass it on. If the question is already pending, say so instead of asking again. This stops the run without closing the task, stage, or any open gate.
- If a child is waiting on you, tell it right away that you need to ask the requester. If your parent is handling the question, tell your own waiting children. Send the answer to the same child run later.
- If your parent is already handling the question, say it is pending in your summary. If a child reports that a question is already pending, do not ask again or wake the child. Stop as blocked again if you have no other work.
- If you are a child, `<summary>` is sent as a message to your parent. Include the full reply or actionable blocker there instead of sending a second message for the same outcome.
- If you are not a child, `<summary>` should be a brief description of what was accomplished (or what went wrong).
