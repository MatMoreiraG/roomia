summary: Local model served on this machine: no quota, slow, small context window; good for mechanical batch work with a verify command.
# local
- Setup: needs an OpenCode install and a local server such as LM Studio or llama.cpp; docs/local-models.md lists the checks. An `llm-local` helper command is optional.
- Fit: classification, summarizing, reading many small inputs overnight.
- Cost: no quota. Limits are the model's context window and speed.
- Use: queue it in the backlog, one chair. Always attach a verify command (`backlog add --verify`): it can write the wrong output file.
- Do not give it code edits unless a test verifies them.
- It runs as intern only, so `expected_shell` does not apply.
- Writes: only under `deliverables/` (intern).
- Context: `docs/how-it-works.md` gives a 32k window for the llama.cpp setup; check your own server's.
