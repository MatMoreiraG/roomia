# Benchmark: does the US$ 60 combo match one US$ 100 plan?

Goal from the README: three US$ 20 plans + free + optional local ≈ one US$ 100 top-tier plan. This turns that into
a number: **weekly capacity in "standard tasks"**, plus a quality check on the hardest ones.

## Unit: the standard task suite
A fixed set of tasks, versioned in `bench/tasks/`, each with a pass/fail check (tests or a script):
1. **Small fix:** a failing unit test with an obvious bug (one file).
2. **Feature:** add a CLI flag + its test in a small Rust crate.
3. **Refactor:** split a 400-line module into 3 without behavior change (tests must stay green).
4. **Review:** find the planted bugs in a diff (scored: bugs found / planted).
5. **Black box:** a bug with no obvious cause across 3 files (the "senior" task).
6. **Read & summarize:** condense a 50-file codebase into a 1-page architecture note (scored by a rubric).

## Measurement
For each provider/model: run the suite on fresh copies, record pass/fail and the quota delta (5 h % and weekly %)
from roomia's own quota readers (`roomia quota` before/after; Claude from the stream's `rate_limit_event`).
- **Weekly capacity** = 100 / (weekly % per suite) → suites per week. Same for the 5 h window (burst capacity).
- **Quality** = tasks passed, especially 4 and 5 (where top models matter).
- Combo capacity = sum over providers, but only counting each provider on the tasks it passes; the hard tasks
  (4, 5) only count providers that pass them.
- Max (US$ 100) = 5 × Claude Pro (Anthropic's official multiplier: 5x Pro per 5 h and per week), so measuring Pro
  is enough; no Max subscription needed.

## Gemini AI Pro (US$ 20) without the subscription: estimate
We only have agy's free tier. Google publishes no numbers for agy; it says AI Pro has "a higher weekly rate limit"
and refreshes every 5 h, and Ultra is 5x / 20x Pro. The last published Gemini CLI table had AI Pro at 1.5x the
free login (1,500 vs 1,000 requests/day). **Working estimate: AI Pro ≈ 2–4× the free agy weekly quota**, shown
as a range (roomia's own rule for estimates) and replaced if someone with AI Pro runs the suite.

## Data so far (2026-12-01, not yet the suite)
- Codex Plus: four real tasks (core skeleton 1.4K lines, MCP server, GPUI rendering with astra, app-server test)
  cost ~3 weekly points and ~23 points of one 5 h window. → order of magnitude: **dozens of real tasks per week**.
- agy free: weekly quota ran out after the night's few test calls plus the earlier week's judge jobs.
- Claude Pro: as leader (specs + review) a working session costs ~5–15 points of the 5 h window.

## Cost of running it
One suite per provider ≈ a few % of each weekly quota. Codex and free models first (cheap), Claude Pro once.
