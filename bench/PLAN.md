# Can US$ 60 match US$ 100?

Compare three US$ 20 plans plus free and optional local models with one US$ 100 plan. Count suites per week and check which models pass the hard tasks.

The six v1 tasks in `bench/tasks/` cover:

1. A one-file bug with a failing unit test.
2. A CLI flag and test in a small Rust crate (original plan).
3. A 400-line module split into three with tests still passing.
4. A diff review scored by the share of planted bugs found.
5. A bug across three files with no obvious cause.
6. A one-page architecture note for a 50-file codebase, scored by rubric.

Run each model on fresh copies. Record passes and the change in 5 h and weekly usage with `roomia quota` before and after, using Claude's streamed `rate_limit_event`. Divide 100 by the percentage used per suite to get burst or weekly capacity. Add capacity across providers only for tasks they pass, especially 4 and 5. Estimate US$ 100 Claude Max at 5× Pro in both windows, using Anthropic's published multiplier. One suite should take a few percent of each weekly quota. Start with Codex and free models, then run Claude Pro once.

Only agy free is available for testing. Use 2-4× its weekly quota as a working estimate for US$ 20 AI Pro until there's a Pro run. Google describes a higher weekly limit and a 5 h refresh for Pro, and Ultra tiers at 5× and 20× Pro. The last Gemini CLI table had 1,500 requests/day for paid login and 1,000 for free.
