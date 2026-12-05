# roomia-app

The desktop app (Phase 3 of the app plan, steps 1 and 2): one window with the V5 layout, the
rooms sidebar, the selected room's view and its live leader terminal.

## Run

```sh
cargo run --release --manifest-path app/Cargo.toml -p roomia-app
cargo run --release --manifest-path app/Cargo.toml -p roomia-app -- --room ~/project
```

| Option | Effect |
| --- | --- |
| `--room DIR` | select this room at start (the project folder or its `.roomia`/`room` folder) |
| `--theme FILE` | use and watch this theme file instead of the default one |
| `--roomia FILE` | the `roomia` binary that starts leaders (default: next to the app, then `PATH`) |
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
| `src/state/leader.rs` | no | Start choices, finding `roomia`, the leader's launch, ending its processes |
| `src/views/terminal.rs` | yes | leader panes, Start control, exit bar, close confirmation, theme to terminal |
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

## Leader terminal

- **Start.** A room without a terminal in this window shows the Start control where the terminal
  goes. Choices (`leader::lead_choices`): the room's `[posture] leader` first (filled button),
  then the primary of each CLI `roomia lead` supports that is installed for the room
  (`RoomView::installed_agents`), then registered accounts of those CLIs (from the accounts file
  only). Core has no single "accounts that can lead" call yet (plan section 5, item 7).
- **What runs.** A click runs `/bin/sh -c 'trap : INT; "$0" --room "$1" lead "$2"; exit $?'
  ROOMIA ROOM ACCOUNT` on a PTY, with the room's project folder as working directory. The values
  are arguments, never part of the script, so nothing is quoted. The shell stays session leader,
  so `lead`'s user-terminal check sees what it sees in a terminal. The app adds no variables;
  `roomia-term` removes the launching terminal's variables and `CLAUDE*`, and keeps `ROOMIA_*`.
- **Nothing starts on its own.** Selecting a room, `--room` and every timer only read. A start
  happens in `start_leader`/`restart_leader`, which only button clicks call.
- **Switching rooms.** Terminals are kept by room folder for the life of the app. Another room
  only stops drawing them; their programs keep running and their grids keep filling. Coming back
  shows the same terminal and gives it the keyboard focus; a room without one takes the focus away,
  so keys never reach a hidden terminal.
- **Exit.** The pane head shows `leader running here` or `leader exited (with code N / ended by
  SIGNAL)`, the sidebar row `leader` or `leader exited`. An exited pane keeps its last screen
  and offers Start again and Close.
- **Close.** Closing the window while a leader runs shows a confirmation over the window (rooms
  and accounts listed). Confirming ends every leader's process tree off the UI thread
  (`roomia_term::reap::end`: `SIGHUP` to the PTY session and every descendant of its leader, 1.5 s
  grace, then `SIGKILL`) and then closes the window. A platform quit and `--exit-after-ms` end
  them the same way with a 0.5 s grace, without asking.
- **Input.** Keys, paste (Ctrl+Shift+V, Shift+Insert, middle click), selection and copy
  (Ctrl+Shift+C), wheel scrollback and resize are `roomia-term`'s; the app adds nothing.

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
- `[terminal]`: `background`, `foreground`, `cursor`, `selection` (laid over the background),
  `ansi` (16 colours), `font` (families, first installed wins; installed Nerd Fonts and CJK fonts
  are added as fallbacks), `font_size` and `line_height` (a multiple of the size). The cell width
  is measured from the font. A change reaches running terminals without a restart: rows are
  shaped again and query replies (OSC 10/11) report the new colours.

## Not in this step

- A running-leader record (core item 5): a leader started outside this window is not seen, so
  the app cannot warn before a second leader starts in the same room.
- Leaders do not outlive the app (plan Phase 10).
- Merge queue, board, quota cards: shown as labelled "later step" cards. Jobs, Board and Memory
  tabs say "Comes in a later step". No drag and drop, no pane tiling, no layout switch.
- Importing terminal or VS Code colour themes.
- Screenshot tests at 1440×900 and 1100×800 (not taken: screen capture is not used here).
