summary: Strongest for ambiguous, architectural or review-heavy work; heavier fixed context. Paid (5 h + weekly window).
# claude
- Fit: unclear specs, design decisions, synthesis of several sources, final review of other agents' output.
- Cost: fresh session starts around 29k context (the CLI loads the user's global instructions). Bench 1: 779k tokens read for 3 small tasks (-19% vs a Claude subagent, +52% vs Codex).
- Speed: fastest of the paid agents on small tasks (21-49 s).
- Quality: passed 3/3, blind grade 79/90.
- Use: leave routine implementation to cheaper agents; call Claude when the task needs judgment. Effort `medium` by default, `high` for synthesis.
- Watch: the quota is usually the leader's own, so every call competes with the leader's turns. Check `quota` before heavy use.
Measured 2026-12-01, one run per cell, small tasks.
