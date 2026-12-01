# Claude Code as a single writer: background sessions (2026-12-01, Claude Code 2.1.333)

Question: Claude has no session lock for plain TUIs (a headless turn while `claude --resume` is open forks the
session silently, see `spikes/RESULTS.md` §5). Can a long-lived Claude process act as the single writer, like
Codex's app-server daemon?

**Answer: yes, natively — Claude Code's background sessions.** No `stream-json` process needed.

## What exists
- `claude --bg "<prompt>"` starts a session under a per-user **supervisor daemon** (`~/.claude/daemon/`,
  control socket in `/tmp/cc-daemon-<uid>/…/control.sock`, log `~/.claude/daemon.log`). It prints a short id.
  The daemon keeps a **pre-spawned spare** process ready (`bg spare spawned host`), i.e. it pre-warms by itself.
- `claude agents --json` lists interactive and background sessions (`sessionId`, `status` idle/busy, `state`, `pid`,
  `cwd`) without a terminal — a free status source for sala.
- `claude attach <id>` opens the running session in the current terminal; Ctrl+Z / ← detaches and it keeps running.
- `claude logs <id>` prints recent terminal output; `claude stop <id>` stops it, conversation kept.

## Lock behavior (measured)
- `claude -p --resume <sid>` on a session running in the background → **refused**:
  `Error: That session is running in the background (daab5b07). Run claude attach … or claude stop … first …
  Add --fork-session to branch off a copy instead.`
- `claude --bg --resume <sid>` on a running session → starts an explicit **copy** with a new id and says so.
- So the silent fork only happens with a plain foreground `claude --resume`. Through the daemon, Claude enforces one
  writer per session, like Codex.

## Round trip (haiku, throwaway session in a scratch dir)
1. `claude --bg "Remember the codeword ZEBRA-7. Reply only OK."` → id `daab5b07`, done in ~15 s.
2. `claude attach daab5b07` in a PTY (`run_attach.sh`): history (ZEBRA-7) on screen in **0.2 s**; attach client RSS
   ~130 MB. Typed "Also remember the color RED", Ctrl+Z to detach.
3. `claude stop daab5b07`, then headless `claude -p --resume <sid> "What codeword and color?"` →
   `ZEBRA-7 is the codeword, and RED is the color.` ✅

## Design consequence for sala
Claude worker = background session:
- Headless turns: `claude -p --resume <sid>` while the session is NOT in the background (as today).
- Open the little window: `claude --bg --resume <sid>` + `claude attach` in sala's PTY (0.2 s, daemon pre-warms).
  While it's open, the daemon's lock protects the session: a headless call fails with a clear error → sala waits or
  routes the task to the user's open window.
- Close the window: detach + `claude stop <id>` → headless calls work again.
- Status panel: `claude agents --json` (idle/busy) for free.
- Undocumented internals (daemon sockets, roster) are NOT used; only the public subcommands.
- Open question: a way to submit a turn to a running background session without typing into its TUI (the
  supervisor has a `dispatch/` dir and an "agent view" dispatch, not explored — internal, keep out for now).
