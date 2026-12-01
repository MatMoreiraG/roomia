# Phase 0 results

Measurements from 2026-12-01.

## Sessions (`spikes/sessions/`)

`ptydrive.py` drives a CLI in a PTY with JSON steps for regex waits, conditional replies, sleeps, process-tree SIGSTOP/SIGCONT and RSS. Each run has a hard timeout. Character-by-character sends can split UTF-8, and detached daemons can escape tree cleanup. It answers cursor position (`ESC[6n`), device attributes, OSC 10/11 colors and kitty keyboard queries so the TUI can start.

| CLI | Resume to history and prompt | Idle RSS at resume |
|---|---:|---:|
| Claude Code 2.1.333 | 0.32-0.34 s | ~281 MB |
| Codex 0.167.0 | 1.3-2.1 s | ~425 MB total |
| Antigravity CLI 1.5.20 (`agy`) | 0.12-0.14 s | ~260-270 MB |

Three runs each, short histories, warm disk cache, no model call. All three answered after ten seconds of SIGSTOP followed by SIGCONT. Claude and Codex answered in about a second. Freezing saves CPU and leaves RSS unchanged (~1 GB for three workers). Open the TUI on demand and show a placeholder while it loads. Pre-warming is optional for Codex. Measure long histories before deciding whether they need it.

### Claude Code

`claude -p "..." --output-format stream-json --verbose` returns `session_id` in `system/init`. `claude -p "..." --resume <id>` continues it. `claude --resume <id>` in a PTY showed the saved codeword and color, and a later headless turn saw the TUI's arithmetic question (`run_claude_pty.sh`, `claude-pty.{raw,txt}`). Haiku RSS was ~300 MB at startup, ~285 MB after an answer and ~297 MB after thaw.

A new folder's interactive trust dialog defaults to "No, exit". Headless `-p` skips it. Send Down and Enter separately with pauses, or trust the folder before opening. Scrub inherited `CLAUDE*` variables when spawning workers. With `CLAUDECODE` or `CLAUDE_CODE_CHILD_SESSION` set, the child TUI can print "Transcript saving is off" and lose interactive turns. Ink uses `CSI n C/G` for spaces. Expand them before matching screen text, or read the `alacritty_terminal` grid.

Ten seconds after opening `claude --resume S`, I ran `claude -p --resume S "Say GIRAFFE"` successfully. The TUI missed the turn, and its next answer used stale context. Both turns had the same `parentUuid`. The next resume follows the newest leaf and drops the other branch from view. While a window owns the session, send tasks through its PTY or wait, then close it before headless resume. See `claude-writer/NOTES.md` for the background-session lock. A long-lived `--input-format stream-json` process or the Agent SDK is still worth checking for turn submission.

### Codex

`codex exec --json ...` reports `thread.started.thread_id`. `codex exec resume <id> "..."` continues it in `~/.codex/sessions/YYYY/MM/DD/rollout-*-<id>.jsonl`. `codex resume <id>` showed the history in a PTY without a trust dialog in the scratch directory (`run_codex_pty.sh`). The TUI used ~146 MB and its app-server ~280-320 MB, for ~425 MB idle and ~465 MB after use.

The detached daemon under `~/.codex/packages/app-server-daemon/...` survived the PTY's process-tree cleanup and held the writer lock. `codex exec resume <id>` failed with "already has an active writer" (RPC `-32600`) even 45 s later. After `codex app-server daemon stop`, headless resume saw the TUI turn.

### Antigravity CLI

`agy -p "..." --output-format json` returns `conversation_id`, `response` and `usage`. `agy -p "..." --conversation <id>` kept the ID and reported `num_turns` 2. `agy --conversation <id>` showed the history after a trust dialog that defaults to Yes. On exit it printed `agy --conversation=<id>` with the same ID (`run_agy_pty.sh`). The header showed `Antigravity Starter Quota`. One process used ~270-300 MB.

The last headless turn hit a weekly 429. The TUI turns were present in `transcript_full.jsonl`. Use the grid for answer matching and idle detection. Streaming redraws split answers across byte sequences, and the spinner keeps redrawing even when a silence timer expects it to stop. Assume one writer until locking is tested.

## Quota readers

`spikes/quotas/quota.py` uses the Python standard library.
Run `python3 quota.py [--json] [codex|claude|agy|all]`, with `--claude-probe` or `--claude-from FILE` as needed. Show reliability and age alongside each reading.

| CLI | Source | Reading at 02:36 |
|---|---|---|
| Codex | Last `rate_limits` in newest matching `~/.codex/sessions/**/rollout-*.jsonl`. Exact at event time, 0% after `resets_at`. | 5 h 21%, week 3% (Plus) |
| Claude | `rate_limit_event` from `claude -p --output-format stream-json --verbose`. Exact at call time. | 5 h 14%, week 51% |
| agy | Weekly `input_tokens` and `output_tokens` from `transcript_full.jsonl` times the cost model. | 96.9%, about 3 points below actual exhaustion |

Claude's `utilization` is a fraction. The event has `five_hour` and `seven_day` under `unifiedWindows`, plus `isUsingOverage` and `overageStatus`. A status line showed 6% two minutes after an event with 0.04. Capture events from routine calls. A Haiku "Reply OK" probe also works but sends a ~10K-token system prompt.

`claude --settings '{"statusLine":{"type":"command","command":"<dump stdin>"}}'` supplies JSON on stdin without changing user config. At startup it includes fields such as `transcript_path`, `cwd`, `model`, `cost` and `context_window`. Check for `rate_limits` after the first turn. It was absent at startup. Whether Codex includes `rate_limits` in its exec JSON stream remains untested.

agy already excludes cache reads from input (~2K input and ~9K cache reads on later turns). Subtracting cache again gave 51.9%. At 02:32, `RESOURCE_EXHAUSTED (429) Individual quota reached` reported `Resets in 163h36m53s`, which matched the weekly anchor, 2026-12-08T01:09Z. Use the 429 as the exact signal and allow about ±5 points on estimates. Calibration with `swarm{action:"models"}` remains untested.

## GPUI terminal (`spikes/gpui-term/`)

The original ~380-line renderer ran six zsh panes. It used one PTY and reader per shell, Alacritty's VTE parser and per-cell divs on a 16 ms dirty check. Cells were 9 × 18 px and default blanks were skipped. Click to focus. Printable keys, Enter, Backspace, Tab, application cursor arrows, Ctrl+letter and Esc worked. Resize updates the grid and PTY, pending live verification. `screenshot-6-terms.png` shows the initial font fallback problem with Nerd Font powerline glyphs.

| Hyprland/Wayland, real GPU | One terminal | Six terminals |
|---|---:|---:|
| Warm first frame from `main` (ms) | 124, 132 | 147, 150, 172 |
| First cold frame (ms) | 1602 | |
| GUI RSS without shells | ~165 MB | ~167 MB |

Without `/dev/dri`, Mesa fell back to software (190-561 ms, ~265 MB). Warm launch met the 200 ms target. Check whether wgpu can persist the pipeline cache to reduce cold startup. Extra panes cost about 0.5 MB each before shell RSS. First release build took ~4 min plus the slow wgpu fetch, worked around with a shallow fetch. The resumed offline build took ~35 s. `target/` was 1.5 GB.

Pin upstream Zed's `gpui` and `gpui_platform` at `48293a780e93c758b15fe947a6a8e235fa6bde91` (GPUI 0.2.2, `wayland` and `x11`). The standalone build is enough to proceed without a community fork or a Tauri/Electron fallback. See `gpui-term/NOTES.md` for the row renderer and throughput measurements. Selection, clipboard, scrollback, IME, full wide-character support and typing latency are open.

```bash
cd ~/lab/project/spikes/gpui-term && ./target/release/gpui-term --terms 1
```

Use `--terms 6` for a 3 × 2 grid.

## Codex app-server (`spikes/codex-appserver/`)

The stdio server uses newline-delimited JSON-RPC without a `jsonrpc` field. The daemon uses WebSocket via `codex app-server proxy` or `~/.codex/app-server-control/app-server-control.sock`. A raw upgrade returned HTTP 101. A client sending newline-delimited JSON directly to that socket hung. Generate the RPC schema with `codex app-server generate-json-schema --out schema/` (4.6 MB, untracked). The client notes list the methods.

With `codex resume <id>` open in a PTY, `client.py --daemon resume <id> "Say PANDA…"` submitted a turn 12 s later. The TUI displayed it live and the next TUI turn recalled it. Exiting the TUI printed "Disconnected from this task. Any running work continues". The daemon owns the thread. `account/rateLimits/read` returned live quota without a model call (5 h 29%, week 5%, plus resets and plan).

Use the daemon as the shared writer when adding interactive Codex sessions. It also supplies live output for the watch panel. Keep the experimental protocol inside the adapter.
