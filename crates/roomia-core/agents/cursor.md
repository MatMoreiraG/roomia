summary: Cursor CLI (`agent`) for senior coding calls. Headless only. Quota comes from `agent usage`.
# cursor
- Fit: well-scoped edits and reviews when the other agents are busy or spent. Routing weight 1; with no quota reading it ranks last on a tie.
- Runs headless in the call's workdir (the job's checkout for a writing job). Read-only calls run in roomia's sandbox with the workspace read-only.
- Roles without shell access are refused: the CLI cannot turn its shell off headlessly.
- Models: `--model ID` from `agent --list-models` (cached a day, for example auto, composer-2.5, gpt-5.3-codex, claude-sonnet-5-thinking-high). Order: explicit model, `call_defaults` in `settings.json`, CLI default `auto`. An id missing from the list needs `--allow-unknown-model`. No effort setting. The Free plan refuses `auto` and accepts only specific models: run `agent --list-models` and pass one of those ids.
- Usage: input, output and cache-read tokens go to the cost log. An `is_error` result fails the call with the CLI's message.
- Quota: `agent usage` gives the plan, one usage percent and a reset. roomia reads it at most every 10 minutes; `--refresh --force` always. The percent is what is used, measured 2026-12-17 (`USAGE_IS_REMAINING` in `quota/cursor.rs`). The Free plan accepts only the model `grok-4.7-medium`. If the output does not parse the quota stays unknown, and calls can be refused without warning.
- Login: the user's own Cursor account (`agent login`). Routing, init and profile checks use it only while `agent status` exits 0. roomia never reads the credentials and drops `CURSOR_API_KEY`.
- Not available: `roomia lead cursor`, `roomia open cursor`, effort mapping.
- Pass `expected_shell` or `shell_free` on every call. Cursor cannot run as junior, so a call without either stays senior and the reply says no list was given. Its shell commands are not seen, so nothing is recorded.
