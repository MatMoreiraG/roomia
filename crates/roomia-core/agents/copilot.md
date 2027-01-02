summary: GitHub Copilot CLI for junior coding calls, with quota counted in AI credits.
# copilot
- Fit: well-scoped edits and routine implementation. Auto routing picks it only for large, well-specified tasks while the credits left per day stay above `[copilot] pace_credits`.
- Cost: billed in AI credits by tokens (1 credit = US$ 0.01). A "reply ok" costs 0.02-0.08 credits and a 6 min job about 5. `roomia quota` reads the real counter; without it roomia estimates from its own ledger.
- No token counts: cost logs record premium requests and AI credits.
- Sessions: resumes the latest Copilot session when continuation is enabled.
- Effort: the Free plan only has the `auto` model, which rejects effort. Pass effort only with an explicit model: low, medium, high or xhigh (max maps to xhigh).
- A failed call shows the CLI's own `Error:` line. A limit error marks copilot limited until the monthly reset (1st, 00:00 UTC).
- Runs in the bubblewrap sandbox. Shell is denied for roles without shell access.
- A senior call needs `expected_shell` or `shell_free`, or it runs as junior. Its shell commands are not recorded.
- Writes: intern only under `deliverables/`, junior and senior in the job's checkout (the shared workspace with `worktrees = false`). Read-only calls run with `--deny-tool=write`.
