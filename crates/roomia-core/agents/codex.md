summary: Best tokens-per-task in the bench; solid for multi-file implementation. Paid (ChatGPT plan, 5 h + weekly window).
# codex
- Fit: implementing a specified change across files, tests, refactors; reviews with file:line evidence.
- Cost: fresh session starts around 18k context. Bench 1 (3 small tasks): 512k tokens read, the lowest of all modes (-47% vs a Claude subagent). Resuming a long session grows it fast (one session went 15k -> 239k context): keep `continue` for follow-ups only.
- Speed: 30-62 s on small tasks, slower than Claude (21-49 s).
- Quality: passed 3/3 with the best blind grades (82/90 vs 79 Claude, 76 subagent).
- Use: effort `high` for core code, `medium` for small edits. Give a spec file path and a verify command; ask for a short reply.
- Watch: tends to leave extra patch or report files under deliverables/; ask for "no extra files" when you do not want them.
- Watch: under `intern` Codex has no shell and cannot read a repository, so use `senior` with a "do not edit" instruction for reviews; a 16-commit review used about 350k tokens. Codex finds real races (round 2 review: 12 issues, all valid) and stays the best reviewer for concurrency.
- Quota: check `quota` first; 5 h window fills first on long jobs.
Measured 2026-12-01, one run per cell, small tasks.
