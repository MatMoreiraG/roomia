# roomia-term

Terminal element for the roomia app, built from `spikes/gpui-term` (Phase 1, first part of the
app plan). Written from the spike and the `alacritty_terminal` API, not from Zed's terminal
crates. GPUI is pinned in `app/Cargo.toml` to the spike's commit `48293a7`.

## Layout

| Module | GUI | Role |
| --- | --- | --- |
| `program` | no | `Program` (shell, `sh -c` line, exec), `SpawnOptions`, environment scrub |
| `pty` | no | `Session`: PTY, reader and writer threads, debounced resize, exit, title, bell |
| `reap` | no | end a session's whole process tree: `SIGHUP`, grace, `SIGKILL` (Linux `/proc`) |
| `emulator` | no | parse under the grid lock, answer queries, collect OSC 52/title/bell |
| `grid` | no | `snapshot`: copy only changed rows under the lock; `screen_text` |
| `input` | no | paste, wheel (reports, alt-screen arrows, scroll), focus reports, drag autoscroll |
| `palette` | no | 256-color table, named and dim colors, query colors |
| `keys` | GPUI | keystroke to bytes (xterm legacy plus kitty flags) |
| `element` | GPUI | `TerminalView`: render path, rows, fonts, mouse, focus, events |

`cargo test --no-default-features` builds and tests the GUI-free half without GPUI.

## Render and lock path

- Reader thread: read up to 8 KiB, lock, parse, collect events, unlock. Replies go to the writer
  thread through a channel, so no PTY write happens under the lock and neither the UI nor the
  reader blocks on a full PTY input buffer.
- UI: woken through a channel on each clean-to-dirty change (no polling on the output path). One
  lock per frame compares every visible row with the cached copy (cells, cursor, selection) and
  copies out only the changed rows. Shaping runs after the lock is released. Each cached row
  keeps its shaped line and background spans, and paint reuses them.
- Resize: the canvas records its bounds. When they change, it schedules a render, which reflows
  the grid at once. The PTY (and `SIGWINCH`) follows after a 40 ms debounce on the 50 ms
  housekeeping tick.
- A std `Mutex` is used. If profiling shows the UI waiting on a reader that keeps the lock
  under a flood, the next step is Alacritty's `FairMutex` (lease and unfair lock), or a smaller
  read chunk.

## Host API added for the app (step 2)

- `Session::pid()`: the session leader's process id.
- `reap::tree(&[pid])` and `reap::end(&[pid], grace)`: every process in the PTY's session plus
  every descendant of its leader (one that started its own session included). `end` sends
  `SIGHUP`, waits up to `grace`, lists the session again and sends `SIGKILL` to what is left.
  Never this process. Without `/proc` (not Linux) only the leader is known.
- `TerminalView::set_config(config, cx)`: new font, cell size or palette while the program runs.
  Rows are shaped again; query replies use the new colours and cell size (the answers are shared
  with the reader thread through a mutex and copied once per read chunk).
- `CellMetrics::measure(font, size, line_height, cx)`: cell width from the font's `m` advance.

## Phase 1 list: status

Done in this part:
- Spike behaviour kept: `--cmd` runs `sh -c "trap : INT\nLINE\nexit $?"`, so the shell stays
  session leader for `roomia lead`'s user-terminal check, and Ctrl+C gives `code 130`.
- Query answers (CSI 5n/6n, DA1/DA2, DECRQM, kitty `CSI ? u`, OSC 4/10/11/12, CSI 14/18 t) and
  OSC 52 copy.
- Bracketed paste, selection (drag, word, line, Shift over mouse mode), clipboard and primary,
  drag autoscroll, wheel scrollback, a scrollbar thumb while scrolled back.
- Cursor shapes (block, hollow when unfocused, beam, underline, wide cells) and blink.
- Focus in/out reports (mode 1004).
- Title (OSC 0/2) as `TerminalEvent::TitleChanged`, and the bell as a 150 ms pane flash plus
  `TerminalEvent::Bell`.
- Resize with reflow and a debounced PTY resize.
- Child exit as `TerminalEvent::Exited` once the PTY closes. The PTY session reports read
  errors instead of panicking.
- Environment: launching-terminal variables and every inherited `CLAUDE*` variable are removed;
  `ROOMIA_*` is kept so `lead` still refuses agent ancestry.
- Faint, underline and strikethrough attributes.
- On Linux, the focused terminal accepts committed text from GPUI's input handler. When a dead
  key and a letter do not compose, GPUI commits the pending accent before the letter's key
  event. Key events already sent to the PTY stop before GPUI's text fallback.

Left for a follow-up:
- Key tables: the full key table (keypad application mode, more named keys, Super), kitty
  release and repeat events, routing app shortcuts through GPUI actions instead of
  `stop_propagation`.
- OSC handling: OSC 8 links drawn as underline, OSC 4/10/11 *set* colors used when drawing
  (today only queries see them), OSC 7 working directory.
- Recorded fixtures: byte streams from Claude, Codex and `vim` in `tests/fixtures`, fed to
  `grid::snapshot` and compared cell by cell.
- Mouse reporting: clicks, drags and motion (modes 1000/1002/1003, SGR and X10). Only the wheel
  is reported today.
- Drawing IME preedit text and positioning the candidate window.
- Also open: the default config's cell metrics are fixed (9 × 18 px at 15 px; hosts can use
  `CellMetrics::measure`); the scrollbar cannot be dragged; latency instrumentation and the cat benchmark stayed in the
  spike.

## Tests

- Unit: palette, query replies, title/bell/OSC 52, grid snapshots (changed rows only, cursor
  shape/focus/blink, resize, scrollback), paste, wheel, edge scroll, scrollbar, key encoding,
  font names, environment scrub.
- `tests/pty.rs`, headless on a real PTY: `printf` into the grid, then a debounced resize checked
  on the grid and on the PTY (`stty size`); replies reaching the program; the session-leader
  shell and foreground tty; environment; exit code and Ctrl+C; title and bell; echo round trip; ending a session's whole tree (a child
  that ignores `SIGHUP`, one in its own session, the shell) with nothing left running.
  `roomia_user_terminal_probe` is ignored: it needs `TTY_PROBE` and a user shell.

```sh
cargo fmt --manifest-path app/Cargo.toml --all
cargo clippy --manifest-path app/Cargo.toml --all-targets -- -D warnings
cargo test --manifest-path app/Cargo.toml
cargo run --manifest-path app/Cargo.toml --example demo -- --cmd 'roomia --room "$ROOM" lead claude2'
```
