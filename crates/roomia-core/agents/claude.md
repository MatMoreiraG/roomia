summary: Strongest for ambiguous, architectural or review-heavy work; heavier fixed context. Paid (5 h + weekly window).
# claude
- Fit: unclear specs, design decisions, synthesis of several sources, final review of other agents' output.
- Use: leave routine implementation to cheaper agents. Effort `medium` by default, `high` for synthesis.
- Name the files and lines to read. It cuts input by about half.
- Cost: a fresh session starts around 29k context.
- Speed: the fastest paid agent on small tasks (21-49 s).
- Use `kind` on `call_agent` and `route` to pick agents that list that kind in `routes = [...]` in routing.toml.
- The quota is usually the leader's own, so every call competes with the leader's turns. Check `quota` before heavy use.
- The viewer role caps effort at medium and turns Bash off.
