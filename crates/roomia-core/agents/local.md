summary: Local llama.cpp model: unlimited quota, slow, 32k window; good for mechanical batch work with a verify command.
# local
- Setup: requires an OpenCode install, a llama.cpp server listening on 127.0.0.1:8085, and the `llm-local` control command.
- Fit: classification, summarizing, reading many small inputs overnight (69 issue batches at 25-30 s each).
- Cost: no quota; token efficiency does not matter. Limits are the 32k context window and speed.
- Quality: fine on narrow tasks; one batch wrote the wrong output file, so always attach a verify command (`backlog add --verify`).
- Use: queue it in the backlog, one chair. Do not give it code edits unless a test verifies them.
