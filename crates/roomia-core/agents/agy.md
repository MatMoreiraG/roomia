summary: Gemini via Antigravity: ~10k tokens of fixed overhead per call (about 1% of the weekly quota); batch work into few large calls.
# agy
- Fit: large reviews and long-context reading in one call. Check its findings before acting.
- Use: few big calls, not many small ones. Pass the code inline in the prompt when no tools are needed.
- Default role: intern (viewer). Senior runs headless with `--dangerously-skip-permissions`, only inside roomia's sandbox (sandbox on, home hide-secrets or private); otherwise it is refused before any spend. Junior is always refused: its no-shell rule rests on a deny list that skipped permissions do not guarantee.
- As intern, a headless run denies file reads and every other tool; the call then returns empty text. Put all data in the prompt and ask for the answer in the reply. As senior it can use tools.
- Cost: the CLI adds about 10.9k input to every call, about 1% of the weekly quota. Input costs about 0.10% of the weekly quota per 1k tokens, output about 0.22% per 1k.
- Thinking is most of the output. Pick a low effort in the model name for light work.
- Models: three Gemini tiers, `gemini-4-<tier>-<effort>`. carbon is the hardest work and planning, neon the middle, hydrogen the weakest. Effort is low, medium or high; neon and hydrogen also have xhigh. Never pass `--effort`; pass `--model` only. Gemini and Claude models inside agy have separate pools.
- Quota: weekly, rolling window that starts at the first use after the previous one ends. roomia reads the 5 h and weekly figures from the CLI's `/usage` command, with no model call. Do not poll: the fallback reading costs about 1%.
- One agy account for now. agy keeps its login in a fixed folder and has no setting to point it elsewhere, so roomia cannot keep a second account apart from the first. Section 6 of the Antigravity terms allows headless use of the unmodified CLI, and prohibits sharing, pooling or reselling the subscription across users.
- Do not keep agy open in a terminal while roomia calls it: both use the same login and the call hangs with no usage counted until the terminal session is closed.
- Never touch its login. Never use it as a raw model proxy.
- A senior call takes `expected_shell` or `shell_free`. agy cannot run as junior, so a senior call without either stays senior and the reply says no list was given. Its shell commands are not seen, so nothing is recorded.
- Writes: a senior writing call works in the job's checkout (the shared workspace with `worktrees = false`). A headless intern has no tools, so it writes no file.
