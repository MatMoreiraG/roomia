# GPUI terminal spike

## Per-cell renderer

| Shells in one window | First paint (ms) | Idle process RSS (KiB) |
| ---: | ---: | ---: |
| 1 | 561 | 264,056 |
| 6 | 190 | 268,308 |

Both runs lasted 5 s and exited 0. One shell ran first. Each is a single run with uncontrolled caches. First paint runs from `main` to the canvas callback. All five VmRSS samples agreed within each run and exclude shells. Mesa reported GPU errors without `/dev/dri`. Hardware acceleration is unverified.

Run `timeout 20 ./target/release/gpui-term --exit-after-ms 5000`. Add `--terms 6` for a 3 × 2 grid. Drop the timeout and exit flag to use it interactively.

GPUI 0.2.2 and the Linux platform constructor come from Zed commit `48293a780e93c758b15fe947a6a8e235fa6bde91`, upstream HEAD at the start. This keeps the examples, renderer and Wayland/X11 APIs in sync. `Cargo.lock` pins `alacritty_terminal` 0.26.0 and `portable-pty` 0.9.0.

`cargo build --release` used Rust 1.100.1 and `./target`. A shallow fetch of the exact wgpu revision with a local Cargo home reused the Git and registry caches. After a timeout, resuming offline with four jobs took 35.34 s. Total first build was ~4 min excluding fetch. A cached build with the default Cargo home took 2 min 36 s. An unchanged build took 0.55 s.

Each pane runs a shell on a PTY. A reader feeds Alacritty's VTE parser. The UI polls a dirty flag every 16 ms and draws 9 × 18 px cells, skipping default blanks. Viewport changes resize Alacritty and the PTY when the cell count changes. Live resize is unverified.

Click to focus. An X11 smoke test saw printable UTF-8, CR, DEL, Tab, four arrows, Escape and Ctrl+C at the PTY slave. Arrows honor application cursor mode. Selection, clipboard, scrollback navigation, IME and full wide/combining-character handling are open. The cursor always renders as a block.

## Row renderer

| Measurement | Before | After |
| --- | ---: | ---: |
| First paint, 1 / 6 terminals (ms) | 514 / 324 | 292 / 385 |
| Final idle RSS, 1 / 6 terminals (KiB) | 263,848 / 270,064 | 260,464 / 261,360 |
| 10 MB cat, spawn through final paint (ms) | 550 | 430 |
| Cat frames | 3 | 3 |
| Cat frame build p50 / p99 (µs) | 37,002 / 47,924 | 7,993 / 23,576 |

Idle before numbers use a saved binary. Throughput compares the same timers and PTY harness on both renderers, using 10,000,000 bytes in a 960 × 600 window. Each is one run with uncontrolled caches. With three frames, nearest-rank p99 is the max. Mesa reported GPU initialization errors throughout.

Each pane paints one canvas. Rows cache shaped text, merged background spans and a cursor quad. The renderer compares cell slices and cursor positions, shapes changed rows outside the parser lock and paints all visible rows. Glyph clusters start at the source cell column, including the reserved width for wide characters.

The default is JetBrainsMonoNL Nerd Font Mono from fontconfig. Use `--font "Liberation Mono"` to change it. Installed Nerd Fonts supply fallbacks, with explicit selection for private-use characters. With Liberation Mono, a probe put A, U+F013, U+754C and B at x = 0, 9, 18 and 36 px. The icon used glyph 4091. U+754C occupied two columns with a missing glyph on this machine.

Frame time spans `Screen::render` through the last canvas callback, including layout, shaping and submission. `CAT_DONE_MS` spans cat spawn through the first completed paint after PTY EOF. Neither measures compositor presentation.

Run from this directory. Set `old` to the saved baseline if it lives elsewhere. The commands use `target/release/gpui-term-v1` for the saved baseline and `target/release/gpui-term-v1-instrumented`.

```sh
python3 - <<'PY'
from pathlib import Path
block = b''.join(f'\033[38;5;{i}mrow {i:03} '.encode() + b'abcdefghij ' * 6 + b'\033[0m\n' for i in range(256))
Path('/tmp/gpui-term-ansi-10MB').write_bytes((block * (10000000 // len(block) + 1))[:9999999] + b'\n')
PY
timeout 300 cargo build --release
old=target/release/gpui-term-v1
for bin in "$old" target/release/gpui-term; do
    for n in 1 6; do timeout 20 "$bin" --terms "$n" --exit-after-ms 5000; done
done
for bin in target/release/gpui-term-v1-instrumented target/release/gpui-term; do
    timeout 60 "$bin" --bench-cat /tmp/gpui-term-ansi-10MB
done
```

## Agent TUI host (phase 0a)

`--cmd "LINE"` runs `LINE` in the first pane through `/bin/sh -c "LINE\nexit $?"`. The trailing `exit` keeps the shell as session leader and parent, as in a terminal where the user types the command. Without it `sh -c` execs a single command, which then leads its own session with this app as its parent. The child gets the launch directory, `TERM=xterm-256color` and `COLORTERM=truecolor`. Variables that name the launching terminal (`TERM_PROGRAM`, `KITTY_WINDOW_ID`, `TMUX` and similar) are removed. The app quits when every pane's PTY closes and prints `PANE0_EXIT=code N`.

- Queries: Alacritty's parser answers CSI 5n/6n, DA1 (`CSI ?6c`), DA2, DECRQM and kitty `CSI ? u` (enabled with `kitty_keyboard`). The spike answers OSC 4/10/11/12 color queries with the program's color, else the defaults (fg `#e5e5e5`, bg `#181818`), and CSI 14/18 t with the grid size. It also takes OSC 52 copies to the clipboard. Replies are built under the parser lock and written after the lock is released.
- Keys: `src/keys.rs` encodes keys in xterm style. Alt adds an ESC prefix, Ctrl maps to C0 bytes, modified arrows, Home/End and function keys use `CSI 1;m X`, and Shift+Tab is `CSI Z`. Shift+Enter is `ESC CR`, the same bytes as Alt+Enter. After a program pushes kitty flags, keys follow the disambiguate, all-keys-as-escapes, alternate-keys and associated-text rules: Shift+Enter becomes `CSI 13;2u`, Esc becomes `CSI 27u` and Ctrl+C becomes `CSI 99;5u`. Only presses are sent, never repeat or release events.
- Paste: Ctrl+Shift+V and Shift+Insert paste the clipboard, and a middle click pastes the primary selection. In bracketed mode the text is wrapped in `CSI 200~`/`CSI 201~` with ESC removed. Otherwise newlines become CR.
- Selection: drag selects, a double click selects a word and a triple click a line. Shift forces selection while the program owns the mouse. A selection is copied to primary when the button is released. Ctrl+Shift+C copies it to the clipboard.
- Scrollback: the wheel scrolls 10,000 lines of history, and Shift+PageUp/PageDown scroll a page. With mouse reporting on, the wheel sends button 64/65 reports (SGR or X10). On the alternate screen it sends arrows. Any key sent jumps back to the bottom. Clicks are not reported to the program.
- Redraw: reader threads wake the UI through a channel on each clean-to-dirty change, replacing the 16 ms dirty-flag poll on the input path.
- Latency: a key that sends bytes starts a timer. The timer stops at the first paint callback after that pane has parsed output read after the key. On exit the app prints `KEY_TO_GLYPH_SAMPLES`, `_P50_US`, `_P90_US` and `_P99_US`. This covers GPUI key dispatch through PTY echo, parse, layout and paint, but not compositor presentation. A key with no echo is credited to the next output, such as a status-line tick. `--probe-keys N` types N alternating `x`/Backspace presses through the same handler, once 2 s have passed and the first frame is painted, and then quits.

Tests (`cargo test`) cover key and paste encoding, query replies through the parser and through a real PTY (DA1 read back by `head`), session and foreground state under `--cmd`, resize reaching `stty size`, Ctrl+C stopping `sleep`, and exit status. `pty_echo_round_trip` measured a key write to parsed echo through `cat` at p50 22 µs and p99 178 µs over 200 keys. That is the floor under keypress-to-glyph, without the GUI frame. The GUI was not run for this phase, so `KEY_TO_GLYPH` has no numbers yet. Removing the `exit` line makes the session test fail, as expected.

### `roomia lead` under this PTY

`roomia lead` first calls `user_terminal()` (`crates/roomia-cli/src/main.rs`), and on Linux that runs `crates/roomia-core/src/platform/linux.rs`. It requires `ROOMIA_ROLE` unset, `/dev/tty` to open, the tty's session to match stdin's, and the tty's foreground group to be the caller's. `verify_user_terminal` then requires a nonzero tty, a foreground group and a parent in the same session. Finally it walks every ancestor up to pid 1 and rejects agent executables (`claude`, `codex`, ... or `sh`/`node`/`env` running one) and `script`. It also rejects any ancestor whose environment holds `ROOMIA_ROLE`, `ROOMIA_LEADER`, `CLAUDECODE` or `CODEX_THREAD_ID`.

Under `--cmd` the chain is `roomia`, then `sh -c` (the session leader, with `-c` as its first argument, so it is not an agent), then `gpui-term`, then whatever launched it. `tty-probe/` calls the real `user_terminal()`. Run inside the PTY by the ignored test `roomia_user_terminal_probe`, it got past the tty, session, foreground and parent checks. It then failed with "requires a user terminal outside agent and script sessions", because the test ran under an agent session. So the PTY passes, and the whole check passes when `gpui-term` is started from a user shell or desktop launcher with no agent or roomia role above it. Starting `gpui-term` from inside a leader session fails, as intended. Without the `exit` line it would fail at "inherited from a user shell".

```sh
cargo build --release --target-dir /var/tmp/roomia-gpui-term-target --manifest-path tty-probe/Cargo.toml
cargo test --release --target-dir /var/tmp/roomia-gpui-term-target -- --ignored --nocapture
```

### Manual session checklist (30 minutes)

Run this from a plain terminal or launcher, not from an agent session, and from this directory. `ROOM` is the room directory.

```sh
cargo build --release --target-dir /var/tmp/roomia-gpui-term-target
/var/tmp/roomia-gpui-term-target/release/gpui-term --cmd "roomia --room \"$ROOM\" lead claude2" 2>&1 | grep -v RSS_KB | tee /var/tmp/gpui-term-claude.log
```

1. Trust dialog: it renders and arrow keys plus Enter choose an option.
2. Permission prompt: ask for a harmless shell command (`ls`). The prompt renders, and both Esc and choosing an option work.
3. `/` menu: typing `/` opens it, arrows move, Tab or Enter completes and Esc closes it.
4. Multi-line paste: copy 5+ lines from another app and paste with Ctrl+Shift+V. It arrives as one paste, with no early submit and no stray `[200~`. Shift+Enter inserts a newline. Alt+B and Alt+F move by word, and Alt+Backspace deletes a word.
5. Status line: it shows and updates, with no garbled colors or wide-character drift.
6. Resize: drag the window narrower and wider and maximize it. The TUI redraws at the new width with nothing stuck at the old size.
7. Scrollback and selection: the wheel scrolls history and typing jumps back. Drag-select some output, then Ctrl+Shift+C and paste it elsewhere.
8. Ctrl+C: once during a reply interrupts it. Twice at an empty prompt exits, as the CLI documents.
9. Exit: after the CLI exits, the window closes and the log ends with `PANE0_EXIT=…` and `KEY_TO_GLYPH_P50_US=…`.
10. Codex, 10 minutes: run `--cmd "roomia --room \"$ROOM\" lead codex"`, logged to `/var/tmp/gpui-term-codex.log`, and repeat 2, 4 (Shift+Enter under kitty flags), 6, 8 and 9.

Fixes from the first human test (not re-checked in the GUI): dragging past the top or bottom edge scrolls every 50 ms and extends the selection; installed CJK fonts are appended to the font fallbacks, after the Nerd fonts; a `KEY_TO_GLYPH` sample counts only if output is painted within 500 ms of the key, and the rest are reported as `KEY_TO_GLYPH_DROPPED`; `--cmd` runs under `trap : INT`, so Ctrl+C ends the pane with `code 130` rather than `signal Interrupt` (the shell had re-raised SIGINT on itself).

Record each failure as the step, the expected result and what was seen, plus the `KEY_TO_GLYPH_P50_US` values from both logs.
