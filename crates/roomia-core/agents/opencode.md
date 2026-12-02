summary: Free model (DeepSeek flash); surprisingly good at critical code review; needs the sandbox. No quota to burn.
# opencode
- Fit: code review and critique (its review of 598a1cf matched the paid agents, with file:line evidence and a test run), small well-specified edits, bulk reading.
- Cost: free; smallest fixed context (about 8.5k). Bench 1: 600k tokens read for 3 small tasks, more steps than Codex (up to 18 on the hardest one).
- Quality: passed 3/3; slightly more verbose diffs (63 lines vs 18 for the same task).
- Use: default for the `reviewer`/`junior` roles when the task has a verify command. No effort setting.
- Use: the free model is fine for mechanical edits.
- Watch: rejects `--effort` (`Variant unavailable`); do not pass it. Runs inside the bwrap sandbox; check the room's sandbox policy. Free tiers can change or disappear, and the daily free allowance can run out: a call then fails with `Free usage limit reached` (seen 2026-12-01 about 6 h into heavy use). Have another agent ready.
Measured 2026-12-01.
