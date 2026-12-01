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
