summary: Local llama.cpp model: unlimited quota, slow, 32k window; good for mechanical batch work with a verify command.
# local
- Setup: needs an OpenCode install, a llama.cpp server on 127.0.0.1:8085 and the `llm-local` control command.
- Fit: classification, summarizing, reading many small inputs overnight.
- Cost: no quota. Limits are the 32k context window and speed.
- Use: queue it in the backlog, one chair. Always attach a verify command (`backlog add --verify`): it can write the wrong output file.
- Do not give it code edits unless a test verifies them.
- It runs as intern only, so `expected_shell` does not apply.
