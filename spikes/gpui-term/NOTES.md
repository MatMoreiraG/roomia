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
