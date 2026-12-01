summary: Local llama.cpp model: unlimited quota, slow, 32k window; good for mechanical batch work with a verify command.
# local
- Fit: classification, summarizing, reading many small inputs overnight (69 issue batches at 25-30 s each).
- Cost: no quota; token efficiency does not matter. Limits are the 32k context window and speed.
- Quality: fine on narrow tasks; one batch wrote the wrong output file, so always attach a verify command (`backlog add --verify`).
- Use: queue it in the backlog, one chair. Do not give it code edits unless a test verifies them.
- Runs only on AC power, lid open, GPU below 87 C; otherwise the task stays queued. Uses about 8 GB of RAM while loaded.
Measured 2026-12-01.
