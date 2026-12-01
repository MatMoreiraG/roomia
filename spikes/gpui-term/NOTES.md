# GPUI terminal spike

| Shells in one window | First paint (ms) | Idle process RSS (KiB) |
| ---: | ---: | ---: |
| 1 | 561 | 264,056 |
| 6 | 190 | 268,308 |

Both five-second runs exited with status 0. The one-shell run went first. These are single observations with uncontrolled cache state. The first-paint timer starts at entry to main and stops in the GPUI canvas paint callback. All five VmRSS samples agreed within each run. RSS covers the GUI process and excludes its child shells. Mesa reported GPU initialization errors and the sandbox had no /dev/dri. Hardware acceleration was unverified.

Run one terminal with `timeout 20 ./target/release/gpui-term --exit-after-ms 5000`. Add `--terms 6` for a 3 × 2 grid. Omit the timeout and exit flag for interactive use.

## Build

GPUI 0.2.2 and its Linux platform constructor come from Zed commit `48293a780e93c758b15fe947a6a8e235fa6bde91`, upstream HEAD when the spike began. This pins the examples, renderer and Wayland/X11 APIs to the same revision. Cargo.lock records the crates.io releases alacritty_terminal 0.26.0 and portable-pty 0.9.0.

Build with `cargo build --release` using Rust 1.100.1 and the default ./target directory. A slow wgpu history fetch was bypassed by shallow-fetching its exact upstream revision and using a local Cargo home that reused the Git and registry caches. An external timeout interrupted compilation. Resuming offline with four build jobs reused the compiled dependencies and finished in 35.34 s. The first release build took about four minutes from invocation through the interruption and restart, excluding the earlier dependency fetch. A follow-up release build with the default Cargo home took 2 min 36 s with cached dependencies. A subsequent unchanged build took 0.55 s.

## Implementation and limits

Each pane starts its own interactive shell on a PTY. A reader thread feeds the bytes to Alacritty’s VTE parser. The UI checks a shared dirty flag every 16 ms and paints visible glyphs in fixed 9 × 18 pixel cells. Per-cell GPUI divs simplify foreground, background and block-cursor rendering. Default blank cells allocate no div. The window viewport determines pane dimensions and each changed cell count is sent to both Alacritty and the PTY.

Click a pane to select its shell. Key-down events forward printable UTF-8, Enter, Backspace, Tab, arrows, Ctrl+letter and Escape. Arrows honor application cursor mode. A separate X11 smoke test captured printable keys, CR, DEL, Tab, all four arrow sequences, Escape and Ctrl+C at the PTY slave. Live window resizing was not independently verified.

The spike omits selection, clipboard, scrollback navigation, IME composition and full wide/combining-character rendering. The cursor uses a block for every visible cursor shape. Dense full-screen output has not been benchmarked.

## Task 2

| Measurement | Before | After |
| --- | ---: | ---: |
| First paint, 1 / 6 terminals (ms) | 514 / 324 | 292 / 385 |
| Final idle RSS, 1 / 6 terminals (KiB) | 263,848 / 270,064 | 260,464 / 261,360 |
| 10 MB cat, spawn through final paint (ms) | 550 | 430 |
| Cat frames | 3 | 3 |
| Cat frame build p50 / p99 (µs) | 37,002 / 47,924 | 7,993 / 23,576 |

The saved binary supplied the idle measurements. For throughput, the same PTY benchmark and timers were first built into the original per-cell renderer. Both versions read the same 10,000,000-byte file in a 960 × 600 window. Each table entry represents one run with uncontrolled caches. With three cat frames, nearest-rank p99 is the maximum. Mesa reported GPU initialization failures throughout. Hardware acceleration is unverified.

Each pane paints one canvas. A row owns its shaped line, merged background spans and optional cursor quad. Comparing the visible cell slices and cursor positions lets unchanged rows reuse their shapes. Changed rows are shaped after releasing the parser lock. Glyph clusters are anchored to the source cell column, including the extra column reserved for wide characters. All visible rows are painted on refresh.

The default is JetBrainsMonoNL Nerd Font Mono, present in fontconfig's monospace list. Use `--font "Liberation Mono"` to change it. Installed Nerd Font families supply GPUI fallbacks and a Nerd Font is selected explicitly for private-use characters. A shaped-output probe with Liberation Mono placed A, U+F013, 界 and B at x = 0, 9, 18 and 36 px. The icon resolved to glyph 4091. This machine lacks a font covering 界, so its two columns held a missing glyph.

Frame timing runs from entry to Screen::render through the final canvas paint callback, including layout, shaping and paint submission. CAT_DONE_MS starts immediately before spawning cat and ends in the first completed paint built after the reader consumed the PTY through EOF. These timings exclude compositor presentation.

Reproduce from this directory. The instrumented baseline is in the local target directory.

```sh
python3 - <<'PY'
from pathlib import Path
block = b''.join(f'\033[38;5;{i}mrow {i:03} '.encode() + b'abcdefghij ' * 6 + b'\033[0m\n' for i in range(256))
Path('/tmp/gpui-term-ansi-10MB').write_bytes((block * (10000000 // len(block) + 1))[:9999999] + b'\n')
PY
timeout 300 cargo build --release
old=/tmp/claude-1000/-home-user-lab-sala/6deb5383-e08d-48a0-a672-0c79392c91e7/scratchpad/gpui-term-v1
for bin in "$old" target/release/gpui-term; do
    for n in 1 6; do timeout 20 "$bin" --terms "$n" --exit-after-ms 5000; done
done
for bin in target/release/gpui-term-v1-instrumented target/release/gpui-term; do
    timeout 60 "$bin" --bench-cat /tmp/gpui-term-ansi-10MB
done
```
