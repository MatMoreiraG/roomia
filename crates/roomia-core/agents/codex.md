summary: Best tokens-per-task in the bench; solid for multi-file implementation. Paid (ChatGPT plan, 5 h + weekly window).
# codex
- Fit: implementing a specified change across files, tests, refactors, reviews with file:line evidence. The best reviewer for concurrency.
- Use: effort `high` for core code, `medium` for small edits. Give a spec file path and ask for a short reply.
- Cost: a fresh session starts around 18k context. Lowest tokens per task of the paid agents.
- A resumed long session grows fast (15k to 239k context). Use `continue` for follow-ups only.
- Speed: 30-62 s on small tasks, slower than Claude.
- An intern has no shell for tasks that need Git commands. For those reviews, call Codex as senior with `read_only: true`. A review of 16 commits costs about 350k tokens.
- Write "no extra files" when you do not want patch or report files under deliverables/.
- Check `quota` first. The 5 h window fills first on long jobs.
- A senior call needs `expected_shell` (such as `cargo fmt*`) or `shell_free`, or it runs as junior. Shell commands outside the list are recorded as `shell_deviations`.
- A read-only call has no room or workspace writes and no connected apps: Codex's `apps` and `browser_use_external` features are off unless the agent's routing.toml entry sets `allow_connected_apps = true` in a trusted room.
- Writes: intern only under `deliverables/`, junior and senior in the job's checkout (the shared workspace with `worktrees = false`). Read-only calls use Codex's `read-only` sandbox.
