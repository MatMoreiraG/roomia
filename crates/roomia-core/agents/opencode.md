summary: Free model (DeepSeek flash); surprisingly good at critical code review; needs the sandbox. No quota to burn.
# opencode
- Fit: code review and critique with file:line evidence, small well-specified edits, bulk reading.
- Use: default for reviews and mechanical edits. Free, with the smallest fixed context (about 8.5k).
- It takes more steps than Codex and writes longer diffs.
- Never pass `--effort`: it fails with `Variant unavailable`. No effort setting.
- Runs inside the bwrap sandbox. Check the room's sandbox policy.
- The free tier can change or run out. A call then fails with `Free usage limit reached`. Keep another agent ready.
- A senior call needs `expected_shell` or `shell_free`, or it runs as junior. Its shell commands are not recorded.
- The room note lists each OpenCode provider; pick one by passing `provider/model` as the model.
- Writes: intern only under `deliverables/`, junior and senior in the job's checkout (the shared workspace with `worktrees = false`). Read-only calls deny edits.
