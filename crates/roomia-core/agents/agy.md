summary: Gemini via Antigravity: ~10k tokens of fixed overhead per call (about 1% of the weekly quota); batch work into few large calls.
# agy
- Fit: large reviews and long-context reading in one call (a 3-file review found 10 candidate bugs; unverified, check before acting).
- Cost (measured against the real panel): input about 0.10% of the weekly quota per 1k tokens, output about 0.22% per 1k. The CLI adds ~10.9k input to every call, so even "reply ok" costs about 1%. Two tiny calls = 2.16%; one 18.8k-in / 9.5k-out call = 3.99%.
- Thinking is most of the output (86% in a heavy review, 98% for a 15-token haiku). Use `--effort low` for light work.
- Models: three Gemini tiers, each with low, medium, high (Neon and Hydrogen also xhigh), the effort is part of the model name (`gemini-4-carbon-high`). Carbon is the Opus tier (hardest work, planning), Neon the Sonnet tier (middle), Hydrogen the Haiku tier (weakest). Gemini and Claude models inside agy have separate pools.
- Quota: weekly, rolling window that starts at the first use after the previous one ends. The real figure comes from the CLI's own `/usage` command (both the 5 h and the weekly window, no model call); when that fails roomia falls back to a `swarm models` reading, which costs about 1%, so do not poll.
- Use: few big calls, not many small ones. Pass the code inline in the prompt when no tools are needed.
- Watch: Antigravity terms allow the unmodified CLI as a subagent; never touch its login or use it as a raw model proxy.
Only one agy instance is allowed as a conservative choice: Google's Antigravity terms forbid sharing or pooling entitlements across people, and Google staff have said that orchestrating several Pro accounts can get accounts suspended.
Measured 2026-12-01 from 2 real panel readings.
