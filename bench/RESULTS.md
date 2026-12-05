# Benchmark results

Measured 2026-12-01.

The suite behind these numbers was written in Python and has been removed; it is in the git history. A new one is to be written in Rust.

## Suite v1 (six tasks)

| Agent / model | Passed | Time per task | 5 h window / suite | Weekly / suite |
|---|---:|---|---:|---:|
| Claude Code, Sonnet (Pro plan) | 6/6 | 11-31 s | ~6 pts | ~1 pt |
| Codex, gpt-6.2-sol (Plus plan) | 6/6 | 14-31 s (06: 216 s) | ~3 pts | ~0 pts |
| OpenCode, DeepSeek v4.1 Flash (free) | 6/6 | 17-71 s | 0 | 0 |

Claude's 5 h usage is an upper bound because another session shared the window. Task 06 first failed on a hidden 450-word limit. It scored 1.0 after the limit was added to the prompt.

All three passed, so v1 can't separate a US$ 20 plan from a US$ 100 plan. Route small fixes, features, refactors, planted-bug reviews and summaries to free models when a 2-3× slowdown is fine. Codex Plus used ~0.5 points per task in the 5 h window.

OpenCode used `$PWD` to find its project and edited the original repos, where it could see hidden checks. The runner pins `PWD` and marks writes to `bench/tasks` as errors.

## Suite v2 (five hard tasks, calibration)

| Agent / model | Passed | Time per task |
|---|---:|---|
| OpenCode, DeepSeek v4.1 Flash (free) | 5/5 | 59-557 s (07: 557 s, 10: 283 s) |

DeepSeek passed the platformdirs feature, the load-only race fix (3× speedup floor), the performance task (77-149× against a 20× target), and the crash-safe migration. It found 8/8 review flaws. The worker saw a temporary copy of `repo/` only. `bench/tasks` stayed clean.

Even these well-specified tasks fail to distinguish free from paid on pass/fail alone. Free runs were 2-5× slower. Vague specs and longer work remain untested. The original review plan used pairwise judgments from two models. The shipped review uses a deterministic rubric.
