# Benchmark results

## Run 1 — 2026-12-01 (suite v1, 6 tasks)

| Agent / model | Passed | Time per task | 5 h window / suite | Weekly / suite |
|---|---:|---|---:|---:|
| Claude Code, Sonnet (Pro plan) | 6/6 ¹ | 11–31 s | ~6 pts ² | ~1 pt |
| Codex, gpt-6.2-sol (Plus plan) | 6/6 | 14–31 s (06: 216 s) | ~3 pts | ~0 pts |
| OpenCode, DeepSeek v4.1 Flash (free) | 6/6 | 17–71 s | 0 | 0 |

¹ Task 06 first failed on a hidden 450-word limit the prompt didn't state; the prompt now says it, rerun passed (1.0).
² The 5 h window is shared with the leader's own session running at the same time, so this is an upper bound.

**Verdict: suite v1 is too easy.** A free model passes everything, so it can't separate a US$ 20 plan from a
US$ 100 one. What it does show:
- For "junior" work (fixes, small features, refactors, review with planted bugs, summaries), free models are enough
  → route it there and save the paid quotas. Speed is the cost (2–3× slower).
- Codex Plus is very cheap per task (~0.5 pt of the 5 h window per task, weekly barely moves).

**Bugs found and fixed while running it:**
- OpenCode takes the project dir from `$PWD`, not the process cwd: it edited the original task repos (and could see
  the hidden checks). The runner now pins `PWD` and detects any write to `bench/tasks` (run marked as error).
- Task 06's word limit was hidden; now explicit.

## Next: suite v2 (hard tasks)
Tasks where top models should pull ahead: a multi-file feature in an unfamiliar real codebase (~5K lines), a
concurrency bug that only reproduces under load, a performance task with a measured target, a migration with
compatibility constraints, and a design review with no single right answer (judged pairwise by two other models).
