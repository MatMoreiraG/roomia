summary: Devin CLI (`devin`) for senior coding calls and leading a room. Quota comes from its `/usage` screen.
# devin
- Fit: well-scoped edits and reviews when the other agents are busy or spent. Routing weight 1; with no quota reading it ranks last on a tie.
- Runs headless in the call's workdir (the job's checkout for a writing job), with the agent loop inside roomia's sandbox. Read-only calls reject writes. Devin cannot turn its shell off and runs `--permission-mode dangerous` on every call, so it refuses to run unless the sandbox is enforced (`sandbox = "required"`) and the sandbox home is hide-secrets or private. Settings shows this as a read-only "Sandbox: required" row. A call that keeps asking for tool approval fails fast, since headless mode cannot answer.
- Roles without shell access (intern, junior) are refused. For review work, call it as senior with `read_only: true`.
- Models: `--model ID` with a family slug, alias or UID from `devin models` (cached a day, for example swe-2-flash, swe-2-flash-medium, swe-2-flash-high). On the Free plan only swe-2-flash and swe-2-flash-medium are accepted, the others need a paid plan. Order: explicit model, else CLI default. No effort setting.
- Usage: session id and token totals come from the CLI's export file and go to the cost log. The reply is stdout's plain text.
- Quota: `/usage` exists only in the interactive screen, so roomia opens one on a pseudo-terminal, reads the Daily and Weekly lines and closes it. That takes seconds: roomia reads it at most every 5 minutes; `--refresh --force` always. If the screen is not recognised the quota stays unknown. A "quota exhausted" or "usage limit" failure counts as a quota refusal, so auto routing skips the agent.
- Login: the user's own Devin account (`devin auth login`). Routing, init and profile checks use it only while `devin auth status` exits 0. roomia never reads the credentials.
- Not available: `roomia open devin`, effort mapping.
- Pass `expected_shell` or `shell_free` on every call. Devin cannot run as junior, so a call without either stays senior and the reply says no list was given. Its shell commands are not seen, so nothing is recorded.
