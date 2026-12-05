summary: Cursor CLI (`agent`) for junior coding calls; headless only, quota unknown.
# cursor
- Fit: well-scoped edits and reviews when the other agents are busy or spent. Low routing weight (1), and with no quota reading it ranks last on a weight tie.
- Call: `agent -p --trust --output-format json PROMPT` in the call's workdir (the job's checkout for a writing job). Writing roles add `--force` so edits are applied; read-only calls (`--read-only`, kind review) add `--mode ask` and run in roomia's sandbox with the workspace mounted read-only. Roles that restrict the shell (intern) are refused: the CLI cannot turn its shell off headlessly.
- Models: `--model ID` with an id from `agent --list-models` (cached a day, e.g. auto, composer-2.5, gpt-5.3-codex, claude-sonnet-5-thinking-high). Explicit model, then routing.toml `model`, then the CLI default `auto`. An id missing from the list needs `--allow-unknown-model`. No effort setting.
- Usage: input, output and cache-read tokens from the result's `usage` go to the cost log. An `is_error` result fails the call with the CLI's message.
- Quota: Cursor shows no balance, so quota is unknown. The free plan's limits are unknown too: expect refusals without warning.
- Login: the user's own Cursor account (`agent login`). Routing, init and profile checks use it only while `agent status` exits 0. roomia never reads the credentials and drops `CURSOR_API_KEY`.
- Not yet: `roomia lead cursor`, `roomia open cursor`, a quota reader, effort mapping.
