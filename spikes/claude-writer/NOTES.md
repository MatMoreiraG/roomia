# Claude Code background sessions

`claude --bg "<prompt>"` prints a short ID and starts a session under a per-user daemon. The daemon keeps a spare process ready (`bg spare spawned host`). Its state is in `~/.claude/daemon/`, its log is `~/.claude/daemon.log` and its control socket is under `/tmp/cc-daemon-<uid>/…/control.sock`. Use the public commands.

- `claude agents --json` reports interactive and background sessions without a terminal, including `sessionId`, idle/busy `status`, `state`, `pid` and `cwd`.
- `claude attach <id>` opens the session in the current terminal. Ctrl+Z or Left detaches and leaves it running.
- `claude logs <id>` prints recent output. `claude stop <id>` stops the session and keeps the conversation.

While the background session is running, `claude -p --resume <sid>` refuses and suggests attaching, stopping or using `--fork-session`. `claude --bg --resume <sid>` explicitly copies a running session. A plain foreground `claude --resume` can fork silently.

In a scratch directory, `claude --bg "Remember the codeword ZEBRA-7. Reply only OK."` took ~15 s with Haiku. `claude attach <id>` showed history in 0.2 s in the PTY (`run_attach.sh`, ~130 MB attach RSS). I added RED, detached with Ctrl+Z and stopped it. `claude -p --resume <sid> "What codeword and color?"` returned both.

Use headless resume while the background session is stopped. To open a window, start it with `claude --bg --resume <sid>` and attach in the PTY. While it is open, wait or send work through that window. On close, detach and stop before resuming headlessly. Use `claude agents --json` for the status panel. Turn submission without typing into the TUI remains open. The daemon's `dispatch/` and agent-view dispatch are internal.
