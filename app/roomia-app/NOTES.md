# roomia-app

The desktop app (Phase 3 of the app plan, step 1): one window with the V5 layout, the rooms
sidebar and the selected room's view. The leader terminal is the next step.

## Run

```sh
cargo run --release --manifest-path app/Cargo.toml -p roomia-app
cargo run --release --manifest-path app/Cargo.toml -p roomia-app -- --room ~/project
```

| Option | Effect |
| --- | --- |
| `--room DIR` | select this room at start (the project folder or its `.roomia`/`room` folder) |
| `--theme FILE` | use and watch this theme file instead of the default one |
| `--exit-after-ms MS` | quit after MS ms and print what the window held (rooms, selection, theme) |
| `--print-theme` | print the full default theme file |
| `--list-rooms [--all]` | print the sidebar's rooms and the registry read time, without a window |

## Layout

| Path | GPUI | Role |
| --- | --- | --- |
| `src/state/rooms.rs` | no | `RoomList`: rows from core's `RoomsIndex`, order, missing folders, name hints |
| `src/state/room.rs` | no | `RoomDetails`: what the centre shows, from core's read-only `RoomView` |
| `src/state/mod.rs` | no | `Shell`: entries, selection, details; drops reads for a room no longer selected |
| `src/state/read.rs` | no | the two blocking reads (`rooms`, `room`), run on background threads |
| `src/theme.rs` | no | `Theme`, colour parsing, the theme file and its watcher |
| `src/views/mod.rs` | yes | `RoomiaApp`: window state, background read loops, tab bar |
| `src/views/sidebar.rs` | yes | retractable sidebar, virtualised rooms list |
| `src/views/center.rs` | yes | canvas, zone cards, room pane, chairs card |
| `src/views/widgets.rs` | yes | colour conversion, fonts, icons, tinted card, pills, tooltip |

## Reading

- Every read runs on GPUI's background executor; the UI thread only applies the result.
- The rooms registry is read every 3 s, the selected room every 1 s (and at once on a click),
  the theme file is checked every 1 s. A result that equals the previous one does not redraw.
- `RoomsIndex::read` and `RoomView::build` in `Mode::ReadOnly` are core's read-only paths: no
  writes to rooms or the registry, no child processes. A unit test reads a fixture room with a
  dead runner under a private home and compares the room folder and the home before and after.
- Rooms whose folder is gone are counted and hidden; the sidebar footer has Show/Hide. The list is
  a `uniform_list`, so only visible rows are built.
- "Running" means live jobs, from the registry. Core has no record of a running leader yet (plan
  section 5, item 5), so a room with only its leader up shows as stopped, and the pane says "no
  live jobs" rather than "stopped".

## Theme

One `Theme` object holds every colour, font family list, size, radius, opacity, transparency
setting and animation time. Views take all of them from it. The defaults are V5's values.

- File: `--theme FILE`, else `theme.toml` in the roomia config folder (`$XDG_CONFIG_HOME/roomia`,
  default `~/.config/roomia`). Any subset of keys may be set; the rest keep V5's values; `[tints]`
  adds to or changes the agent hues. `--print-theme` prints the full file.
- Colours: `#rgb`, `#rrggbb`, `#rrggbbaa`, `rgb(r, g, b)`, `rgba(r, g, b, a)`.
- Unknown keys and bad values are refused with the line and reason, shown in the tab bar; the app
  keeps the last good theme. A deleted file means the defaults again.
- Reload: the file is checked every second by modification time and size; no restart.
- `[transparency] enabled = false` by default. When on, the window asks the compositor for a
  transparent background and the base, sidebar and bar colours use `opacity`.
- Fonts: the first installed family of `fonts.ui` and `fonts.mono`; the other installed ones are
  fallbacks.

## Not in this step

- Leader terminal (next step), accounts that can lead and the Start button (core item 7 is only
  partly there), a running-leader record (core item 5).
- Merge queue, board, quota cards: shown as labelled "later step" cards. Jobs, Board and Memory
  tabs say "Comes in a later step". No drag and drop, no pane tiling, no layout switch.
- Importing terminal or VS Code colour themes.
- Screenshot tests at 1440×900 and 1100×800 (not taken: screen capture is not used here).
