summary: GitHub Copilot CLI for junior coding calls, with quota counted in AI credits.
# copilot
- Fit: well-scoped edits, test runs and routine implementation. Auto routing prefers it only for large, well-specified tasks while the credits left per day are above `[copilot] pace_credits`.
- Cost: billed in AI credits by tokens (1 credit = US$ 0.01). A "reply ok" is 0.02-0.08 credits and a 6 min adapter job about 5. `roomia quota` reads the real counter with `gh api copilot_internal/user` and falls back to roomia's own ledger (`$XDG_STATE_HOME/roomia/copilot.jsonl`) as an estimate.
- Usage: no token counts; cost logs record premium requests and AI credits.
- Sessions: resume the latest Copilot session when continuation is enabled.
- Effort: the Free plan only has the `auto` model, which rejects reasoning effort (the CLI exits with code 1), so roomia sends it only with an explicit model. Then low, medium, high or xhigh; max maps to xhigh.
- Errors: a failed call shows the CLI's own `Error:` line from stderr, not just the exit code. A limit error marks copilot limited until the monthly reset (1st, 00:00 UTC).
- Watch: run inside the bubblewrap sandbox and deny shell for roles without shell access.
