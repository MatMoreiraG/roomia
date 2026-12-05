summary: Devin CLI (`devin`) for junior coding calls; headless only, quota unknown.
# devin
- Fit: well-scoped edits and reviews when the other agents are busy or spent. Low routing weight (1), and with no quota reading it ranks last on a weight tie.
- Call: `devin -p PROMPT --respect-workspace-trust false --permission-mode MODE --process-model in-process --export FILE` in the call's workdir (the job's checkout for a writing job). Read-only calls (`--read-only`, kind review) use `--permission-mode normal`, which rejects writes in print mode; writing roles use `smart`, which auto-approves edits and safe commands. `--process-model in-process` keeps the agent loop inside roomia's sandbox (the shared daemon would run tools outside it). Roles that restrict the shell (intern) are refused.
- Models: `--model ID` with a family slug, alias or UID from `devin models` (cached a day, e.g. adaptive, swe-2, swe-2-flash-high). Explicit model, then routing.toml `model`, then the CLI default. No effort setting.
- Usage: session id and token totals come from the `--export` file (final_metrics: prompt, completion, cached tokens) and go to the cost log. The reply is stdout's plain text.
- Quota: Devin shows no balance, so quota is unknown. A "quota exhausted"/"usage limit" failure is reported as a quota refusal so auto routing skips the agent.
- Login: the user's own Devin account (`devin auth login`). Routing, init and profile checks use it only while `devin auth status` exits 0. roomia never reads the credentials.
- Not yet: `roomia lead devin`, `roomia open devin`, a quota reader, effort mapping.
