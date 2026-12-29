# roomia-app

The desktop app (Phase 3 of the app plan, steps 1 and 2): one window with the room layout, the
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
| `--hardware FILE` | use and watch this hardware file instead of the default one |
| `--roomia FILE` | the `roomia` binary for leader starts and quota refresh (default: next to the app, then `PATH`) |
| `--exit-after-ms MS` | quit after MS ms and print what the window held (rooms, selection, theme) |
| `--print-theme` | print the full default theme file |
| `--list-rooms [--all]` | print the sidebar's rooms and the registry read time, without a window. `--all` includes temporary and missing rooms |

## Layout

| Path | GPUI | Role |
| --- | --- | --- |
| `src/state/rooms.rs` | no | `RoomList`: rows from core's `RoomsIndex`, order, missing folders, name hints |
| `src/state/room.rs` | no | `RoomDetails`: room details and account quotas from core's read-only `RoomView` |
| `src/state/mod.rs` | no | `Shell`: entries, selection, details; drops reads for a room no longer selected |
| `src/state/read.rs` | no | the two blocking reads (`rooms`, `room`), run on background threads |
| `src/state/quota_refresh.rs` | no | manual quota command and button state |
| `src/state/updates.rs` | no | Check for updates: this binary's build facts for core's `updates` (GitHub releases API through the system `curl`, version compare, no download) |
| `src/state/jobs.rs` | no | Jobs tab: history rows, durations, result colours, side panel and its detail cache |
| `src/state/job_read.rs` | no | job history and one job's detail through core, final reply, `roomia job cancel` |
| `src/state/plans.rs` | no | saved plans joined with their jobs: task states, progress, the Plan card's line |
| `src/state/merge.rs` | no | the Merge queue card's entries and one-line summary from the room snapshot |
| `src/state/dropdown.rs` | no | which top card's dropdown is open and the rows each one lists |
| `src/state/closing.rs` | no | closing with running jobs: rooms to ask about, jobs to cancel, the cancel and wait |
| `src/state/leader.rs` | no | Start choices, finding `roomia`, the leader's launch, ending its processes |
| `src/state/leader_status.rs` | no | the model, effort, context and five-hour usage from one status report. The context meter is the share of the model's whole window in use. Also whether a chat message may be submitted in a Claude terminal (`Readiness`) and the transcript check that confirms it |
| `src/state/existing.rs` | no | leaders running elsewhere, take-over arguments, ending one before a resume |
| `src/views/existing.rs` | yes | the "already running" control, take-over confirmation and flow |
| `src/views/terminal.rs` | yes | leader panes, delivery of a chat message to a Claude leader (`deliver_to_claude`), Start control, exit bar, close confirmation, theme to terminal |
| `src/views/close_jobs.rs` | yes | the running jobs dialog on close and its three choices |
| `src/views/approvals.rs` | yes | the call approval dialog: polling, Approve and Deny, "apply to all pending" |
| `src/state/approvals.rs` | no | pending call approval requests of every room, the queue shown one at a time, answers |
| `src/state/settings.rs` | no | settings.json watcher, durations taken from it, the room remembered for `startup.room = "last"` |
| `src/state/settings_view.rs` | no | Settings view state: pages, the rows of each page, the edit in progress, the save status |
| `src/state/line_input.rs` | no | single-line text input (cursor, keys) shared by the Settings rows |
| `src/state/icon_style.rs` | no | the icon an agent shows with its `[icons]` style (stub until the icon audit lands) |
| `src/watch.rs` | no | `FileWatch`: a file watched by modification time and size (theme and settings) |
| `src/theme.rs` | no | `Theme`, colour parsing, `[layout]`, the theme file and its watcher |
| `src/views/settings.rs` | yes | the Settings view: page strip, file header, one row per setting, saves and reloads |
| `src/views/mod.rs` | yes | `RoomiaApp`: window state, background read loops, tab bar |
| `src/views/sidebar.rs` | yes | retractable sidebar with the virtualised rooms list, Quota and Memory |
| `src/views/quota.rs` | yes | scrollable account quota card |
| `src/views/center.rs` | yes | canvas, Plan and Merge queue cards with their dropdowns, leader pane and full-width Chairs card |
| `src/views/jobs.rs` | yes | Jobs tab: virtualised history list and the job side panel |
| `src/views/widgets.rs` | yes | colour conversion, fonts, icons, tinted card, pills, tooltip |

## Reading

- Every read runs on GPUI's background executor; the UI thread only applies the result.
- The rooms registry is read every 3 s, the selected room every 1 s (and at once on a click),
  the theme and settings files are checked every 2 s. These and the other times in this file are
  the defaults of settings.json (`poll.*`, `quota.*`, `jobs.*`, `close.*`); see Settings below.
  A result that equals the previous one does not redraw. A room read whose only differences are
  the clock-tick fields (`elapsed_seconds`, `quota_age_seconds`, a quota window's `age`,
  `RoomDetails::same_state`) stores the fresh values and repaints without a reload: no
  `room reload` event, no project or merge-diff sync (`DetailsChange::Tick`).
- `RoomsIndex::read` and `RoomView::build` in `Mode::ReadOnly` are core's read-only paths: no
  writes to rooms or the registry, no child processes. A unit test reads a fixture room with a
  dead runner under a private home and compares the room folder and the home before and after.
- Rooms whose folder is gone are counted and hidden. The footer offers Show while they are hidden,
  and the Rooms header offers Hide while they are shown. The list is a `uniform_list`, so only
  visible rows are built.
- Temporary rooms are omitted from the sidebar. `--room DIR` can still open one directly.
- "Running" means live jobs or a running leader recorded by `roomia lead` (core's `leaders`,
  through `RoomsIndex`). A room with only a leader elsewhere reads `leader elsewhere` in the
  sidebar and `leader running elsewhere` in the pane head.
- Quota sits above the fixed Memory placeholder and scrolls independently of the rooms list.
  The cards retract with the sidebar. Quota shrinks down to a theme minimum to leave space for
  at least two room rows at the default minimum window height.
  Account-wide readings come from the selected room's read-only snapshot. The last readings stay
  visible while another room loads. With no selection or no readings, the card says "No quota yet."
  Each window gets its own line with usage, local reset time, an ask mark (orange, when an ask
  level is set) and a cap mark. Credits appear
  by the account name when available. Bars turn amber within five percentage points of the cap and use
  the bad colour at cap or when limited. Hover over a window for its details and reading age. Core
  flags readings older than one minute as stale. The card hides local accounts and accounts with
  neither windows nor an error. Accounts with readings come first, in core's order. Accounts with
  only unknown windows or an error follow in their original order. An error without a readable
  window shows its first line. Gemini's limited windows show a full bar in the bad colour and the
  label `limited`.
- **Refresh** runs `roomia quota --refresh --force --room ROOM` only on a click. It passes the room as one
  argument and captures the command's output on a background thread, with a 60-second timeout.
  The button displays `Refreshing…` and ignores clicks while the command runs. The app re-reads
  the room selected when it finishes. Failures appear briefly in the card head. `--force` skips the 30 minute rule of the plain command, so every click refreshes every Claude
  and Codex account. The tooltip says each Claude account costs one tiny paid call and Codex is free.

## Leader terminal

- **Start.** A room without a terminal in this window shows the Start control where the terminal
  goes. Choices (`leader::lead_choices`): the room's `[posture] leader` first (filled button),
  then the primary of each CLI `roomia lead` supports that is installed for the room
  (`RoomView::installed_agents`), then registered accounts of those CLIs (from the accounts file
  only). Core has no single "accounts that can lead" call yet (plan section 5, item 7).
- **Resume last session.** With no running leader, the most recent saved session is the
  highlighted action when its program supports resuming it. The button shows the account,
  program and last-used time in local time. An unknown Codex id opens Codex's session list.
  The launch uses the saved starting folder. If that folder or the known local conversation
  file is gone, the pane shows an error.
- **What runs.** A click runs `/bin/sh -c 'trap : INT; "$0" --room "$1" lead "$2"; exit $?'
  ROOMIA ROOM ACCOUNT` on a PTY, with the room's project folder as working directory. The values
  are arguments, never part of the script, so nothing is quoted. The shell stays session leader,
  so `lead`'s user-terminal check sees what it sees in a terminal. The child gets `ROOMIA_APP=1`,
  which silences `roomia statusline` output while keeping its state updates, and
  `ROOMIA_APP_RECORD`, a fresh record path in a private folder under the leaders registry.
  `roomia-term` removes the launching terminal's variables and `CLAUDE*`, and keeps `ROOMIA_*`.
- **Status.** When a Claude Code hook forwards its JSON to `roomia statusline`, the selected
  room's one-second background read also reads that run's record. The pane head shows the model,
  effort, context usage with a thin bar, and five-hour usage where present. Percentages are rounded
  to whole numbers, green below 50, amber below 75, and red from 75. The head says
  `waiting for data` until there is a usable report from this run. A custom Claude Code status
  script can skip drawing in the app and still forward its JSON.
- **Nothing starts on its own.** Selecting a room, `--room` and every timer only read. A start
  happens in `start_leader`/`restart_leader`, which only button clicks call.
- **Switch leader.** The pane-head menu lists configured leader accounts and their room model; selecting another account uses the same `roomia lead` launch path as Start after the outgoing leader writes its handoff.
- **Switching rooms.** Terminals are kept by room folder for the life of the app. Another room
  only stops drawing them; their programs keep running and their grids keep filling. Coming back
  shows the same terminal and gives it the keyboard focus; a room without one takes the focus away,
  so keys never reach a hidden terminal.
- **Exit.** Ending a run removes its status record and its private folder. The pane head shows
  `leader exited (with code N / ended by SIGNAL)` and the sidebar row shows `leader exited`.
  An exited pane keeps its last screen and offers Resume last session when supported, Start again
  and Close.
- **Close.** Closing the window while a leader runs shows a confirmation over the window (rooms
  and accounts listed). Confirming ends every leader's process tree off the UI thread
  (`roomia_term::reap::end`: `SIGHUP` to the PTY session and every descendant of its leader, 1.5 s
  grace, then `SIGKILL`) and then closes the window. A platform quit and `--exit-after-ms` end
  them the same way with a 0.5 s grace, without asking.
- **Close with running jobs.** Before the leader question, the close checks every room the app
  knows: the registry's live job count (read every 3 s) and the selected room's last read (every
  second) for running, waiting or queued jobs (`closing::rooms_with_jobs`). With any, a dialog
  says "Jobs are running. Cancel them and close, or leave them running and close?", lists the
  rooms and, when leaders run here, says they end either way. **Cancel jobs and close** reads
  each room's history and runs `roomia job cancel` for every running, waiting and queued job
  (`job_read::cancel`, one thread each), waits up to `close.cancel_wait_s` (default 35 s: 30 s per-job cancellation plus a final check) for them to stop, then closes anyway.
  **Leave running and close** closes at once; job runners are not in any leader's process tree,
  so they keep running. **Stay**, Escape or a click outside the card keeps the window. Both close
  choices end this window's leaders as the leader confirmation does. A platform quit cannot be
  held back, so it leaves jobs running.
- **Input.** Keys, paste (Ctrl+Shift+V, Shift+Insert, middle click), selection and copy
  (Ctrl+Shift+C), wheel scrollback and resize are `roomia-term`'s; the app adds nothing.

## Chairs

- A chair shows its running or waiting job. Without one, it keeps the most recently finished job
  (by finish time) whose record names that chair, until another job takes the chair; otherwise it
  is free. Reading or dismissing a result does not free it here. Core adds those results as
  `RoomView::chair_results` (left out of the JSON output), next to its visible jobs.
- The card shows only chair occupants (this room's chairs, and busy chairs of other open rooms).
  A job without a chair that is testing or blocked has no tile: see the Merge queue card and the
  Jobs tab. A chair's own job keeps its state, including testing and waiting for leader review.
- Occupied tiles show the agent (the chair number is the tile's place; free tiles say
  `chair N`), state, elapsed time, and available model, effort and role. The third line shows the first non-empty line of the job task and its working folder.
  The read-only snapshot looks for the job's checkout and uses the room workspace when there is
  no checkout. Hover for the full title and path. The tile uses `~` for home and keeps the end of
  long folder paths.
- Chair icons identify Claude, Codex, agy, OpenCode, Copilot, Cursor, Devin or local; their colour follows job state, while free chairs use a neutral icon.
- A finished tile keeps the layout and shows the result instead of the live state: a dot and
  label coloured like the Jobs tab (`done`, `failed`, `timeout`, `limit hit`, `blocked`) and the
  final duration. No clock, no progress bar, and its line does not scroll.
- The card head's `N working`, the room facts' `N of M busy` and the sidebar count only running
  and waiting jobs, never finished ones.
- A line that overflows pauses, scrolls left and repeats with a gap. A fitting line stays still.
  GPUI's frame timer runs the marquee only while a visible line needs it, and follows reduced
  motion. The selected room still refreshes every second. Sizes and motion come from the theme.
- The card head adds `N unread` when the selected room's snapshot has unread results. The count
  uses the snapshot's one-day window. The card height follows one row of tiles.

## Plan and Merge queue cards

- Two one-line cards sit above the leader region, both filled by the selected room's
  one-second read. **Plan** shows the newest saved plan (`plans/ID.json`, read through core's
  `view::saved_plans`) as `title · done/total`, with a `N failed` pill when a task failed, or
  `No plan`. **Merge queue** shows `merging TITLE · N waiting · N parked`, or `empty`; a head
  that belongs to another room reads `merging a job of another room`.
- A click on a card with something to list opens a dropdown under it, drawn above the rest of
  the window; one is open at a time. A click outside it, Escape, another tab or another room
  closes it, and the keyboard goes back to the leader terminal. The Plan list is the plan's
  checklist in task order: number, paths, who ran it (job account and model, else the plan's
  proposal, else `auto`) and state (`done`, `running`, `queued`, `failed`). A failed task is
  tinted in the bad colour with its reason on a second line. The Merge queue list shows this
  room's queued jobs (the one being merged first) and parked merges with their reason, then how
  many entries belong to other rooms. Sizes are `sizes.top_*` in the theme.
- A task's state comes from its job record: running also covers waiting, handoff and merging;
  failed covers failed, timeout, limit hit, blocked and a job record that is gone; a task not yet
  dispatched is queued, with the last dispatch error as its note.

## Jobs tab

- History of every job of the selected room, newest first (by start time), from core's
  read-only `view::job_history`. It reads each job record with no lock and no writes; a seated
  or queued job whose runner is gone reads as failed, as in the room view. The list is a
  `uniform_list`, so only visible rows are built (rooms hold hundreds of jobs).
- The history is read when the tab opens and every 2 s while it stays open, never on other tabs.
  A read that equals the previous one does not redraw. Selecting another room goes back to the
  Leader tab and drops the Jobs state of the previous room.
- Row, two lines: result dot, first line of the task and review tags; then start time, state,
  duration, agent and model. Dots: done `good`, failed `bad`, limit hit and timeout `warn`,
  blocked `neutral`; running, waiting, queued, handoff and merging use the Chairs card colours.
  Column widths are theme sizes (`jobs_*`).
- A click opens the side panel (`sizes.jobs_panel_width`); the same row again or the X closes it.
  The panel is a report: the outcome line (with the first line of the error), actions, review,
  changed files with their diff stat (`jobs::findings`, read-only, no receipt), tokens from
  `costs.log`, the reply's own Done and Left (`<id>.md`, first 256 KB; a reply without them
  shows its first lines), the review verdict, then agent, model, effort, role and times. When
  the job record keeps `prompt_parts` (Memory 3.6), a Prompt section lists each part's label,
  author and byte size — metadata only, never prompt text; jobs recorded before it show none.
  The
  full task and the quota readings start collapsed. Actions: Copy id, Open log (`<id>.log` with
  the system opener) and Cancel for running, waiting and queued jobs.
- Details are read off the UI thread through core's `view::job_view` and kept per job id. A
  cached detail is read again only when its row's status or finish time moved (a running job
  finished), or when reopening a panel whose read failed.
- Cancel runs `roomia --room ROOM job cancel ID` on a background thread with a 30 s timeout,
  room and id as separate arguments, then reads the history again. The app never edits job
  files. Failures show in the panel for a few seconds. Core only cancels background jobs once they
  hold a chair; a foreground one comes back as that error.
- Grouped by plan: each plan with jobs in the history gets a header row (title, `done/total`,
  failed count in the bad colour) above its jobs, and jobs of no plan sit under `No plan`. Groups
  come in the order of their newest job; inside a group jobs stay newest first. A room with no
  plan jobs keeps the plain list. Headers are row-high, so the list stays a `uniform_list`; the
  plans are read with the history, every 2 s while the tab is open.
- Held back: the leader–agent transcript. Raw logs differ per agent; Open log is the way in.

## Memory tab

- The vault tree lists notes in `knowledge/`, `decisions/`, `open/`, `log/` and `user/`; log notes
  stay hidden until requested. Reads use core's note parser, vault index and staleness calculation
  on the background executor. Search covers paths, summaries and note bodies. The selected note
  shows its frontmatter fields as chips, readable text with clickable `[[wikilinks]]`, backlinks
  and staleness. The graph is a static folder-grouped layout with writer colours, a legend, link
  edges and visual flags for retired or stale notes and traps or rules.
- **What this affects** (file notes, above "Linked from"): `Vault::affects`
  (`roomia_core::vault::affects`) read on the background executor through `memory_read::affects`;
  nothing is executed and no model is called. The tab keeps one answer and asks again when the
  snapshot changes or after `STALENESS_EVERY`; core re-reads the project only when `HEAD` or the
  uncommitted changes differ. It sees imports only (a Rust file whose imports of the file are all
  in `#[cfg(test)]` code is listed under tests) and tracked files only, so an empty part says
  "none found", never that nothing breaks.
- **New note** creates an unstructured text file in `user/`, opens its editor and saves it to the
  vault repository as `user`. Agent notes are never editable. Obsidian opens the selected room's
  vault when its command is installed and its `obsidian.json` (read only, never written) lists the
  vault folder; otherwise a help line says to choose "Open folder as vault", with the path and a
  copy button (`roomia_core::vault::obsidian`). A missing command disables the button. Mark,
  comment and copy actions are intentionally disabled pending the `roomia note` commands.
- **Graph cost (T45).** The physics (`graph_sim::SimRunner`, its own thread) steps only while the
  Memory tab's Graph view is on screen: `render` calls `GraphState::hide` for every other tab or
  view, and `show`/`hide` talk to the runner only when the state changes, so a repaint never
  wakes a settled layout. It falls asleep after `SETTLE_TICKS` quiet ticks in a row and wakes on
  a drag, resize, new graph or reset; asleep, the thread blocks on its channel and the view asks
  for no frames. The sidebar card never drives the physics: it draws the current positions, or a
  layout computed once per graph in the background (`graph_prepare::PreviewJob`). A vault read
  is compared with the last one on the background executor; the graph is prepared there too
  (`graph_prepare::GraphJob`, pure) and the UI thread only swaps the `PreparedGraph` and the
  snapshot in together (`MemoryTab::apply_graph`). `RebuildGate` starts at most ten rebuilds a
  second, one at a time. A big graph's position index is rebuilt at most ten times a second
  while it moves.
- **Biome map.** Every prepared graph carries a `graph_map::BiomeMap`: one land per vault
  folder on a fixed hexagonal lattice of anchors (the same folder sits in the same place in
  every vault; the vault's `map_seed` only bends the coasts). Region size follows the square
  root of the folder's total importance, weights are quantized in 5% steps, and
  `graph_map::MapCache` rebuilds only when the quantized input changes. The physics
  (`graph_sim`) places each note inside its region's mask: links pull, the region's core
  holds, and a wall keeps notes off neighbouring lands (T48).
- **Map level.** Zoomed out below `map_level::MAP_ZOOM` the graph draws lands, region names
  and each region's best dots (`MapLevel`, built once per layout by the view's
  `prepare_map_level`) instead of note by note. A click on a land opens the region (T51):
  the physics then runs on that region's notes alone, links to other regions ending at
  ghosts held just off its coast, and leaving restores every outside note where it was. A
  region with more than `graph_map::SUBREGION_MIN` (1,500) notes subdivides into
  sub-regions by label propagation (T52) and drills in one more level.
- **Graph filter.** `graph_filter::GraphFilter` hides session notes by age, bulletin notes,
  folders toggled off in the legend and notes by `writer`; a hidden note opened through
  search stays visible until the filter changes. The choice is per user in
  `graph-filters.toml` in the roomia config folder and never touches the vault. Filtering
  never rebuilds physics: it only changes the visibility mask the scene and Map level read.
- **Rebuild tag.** A note tagged `rebuild` draws a thin muted ring; `writer: rebuild` alone
  does not (T36).
- **Scale checks (T54).** `memory::tests::realistic_vault` builds a deterministic vault with
  the real folder mix and hub-and-spoke links. The ignored benches measure prepare/apply,
  the biome map and Map level, time to the first Region-level frame, frame cost at both
  levels and a sim step at 5k/50k notes, plus a 1M-note map-level check:
  `cargo test --release --manifest-path app/roomia-app/Cargo.toml -- --ignored t54_scale_check --nocapture`.

## Theme

One `Theme` object holds every colour, font family list, size, radius, opacity, transparency
setting and animation time. Views take all of them from it. The defaults use Tokyo Night Storm.

- File: `--theme FILE`, else `theme.toml` in the roomia config folder (`$XDG_CONFIG_HOME/roomia`,
  default `~/.config/roomia`). Keys can be set individually and omitted keys keep their defaults.
  `[tints]` adds to or changes the agent hues. `--print-theme` prints the full file.
- `[icon]` can override `bg`, `mark` and `accent` for the app icon. They default to
  `colors.accent`, `colors.accent_3` and `colors.accent_2`, with contrast correction as needed.
- Colours: `#rgb`, `#rrggbb`, `#rrggbbaa`, `rgb(r, g, b)`, `rgba(r, g, b, a)`.
- Unknown keys and bad values are refused with the line and reason, shown in the tab bar; the app
  keeps the last good theme. A deleted file means the defaults again.
- Reload: the file is checked every second by modification time and size; no restart.
- `[transparency] enabled = false` by default. When on, the window asks the compositor for a
  transparent background and the base, sidebar and bar colours use `opacity`.
- Fonts: the first installed family of `fonts.ui` and `fonts.mono`; the other installed ones are
  fallbacks.
- `[terminal]`: `background`, `foreground`, `cursor`, `selection` (laid over the background),
  `ansi` (16 colours). A colour the file leaves out follows `[colors]`: the surface is
  `colors.sidebar`, and the derived text, cursor and ANSI colours (all but black) are made
  lighter or darker until they read on it. A colour the file sets is used as written. `font` (families, first installed wins; installed Nerd Fonts and CJK fonts
  are added as fallbacks), `font_size` and `line_height` (a multiple of the size). The cell width
  is measured from the font. A change reaches running terminals without a restart: rows are
  shaped again and query replies (OSC 10/11) report the new colours.
- `[layout]`: `sidebar_open` (at start, and whenever the key changes), `sidebar_side` (`left` or
  `right`), `tabs` (room tabs in order; one left out is hidden, at least one), `top_cards` (`plan`,
  `merge_queue`, `switch_leader` in order; one left out is hidden), `quota_card`, `jobs_panel`
  (`right` or `left`). `motion.chair_marquee = false` cuts long chair lines instead of scrolling.
- `colors.writers`: the Memory tab's writer colours (at least one).
- `[icons]`: `AGENT = "cli"` (the CLI tool's logo) or `"ai"` (the AI's own logo). The key is an
  account name (`claude2`) or a program (`claude`); the account wins. An agent not listed keeps
  the default of `state/agent_icon.rs`. Until the icon audit lands `agent_icon(agent, style)` the
  style is read and checked but every style draws today's icon (`state/icon_style.rs`).

## Hardware

`hardware.toml` says what the app may spend on weaker hardware: a `level`
(`auto`, `light`, `medium`, `high`, `max`; `auto` is bounded by `[auto] floor`/`ceiling`),
optional per-level overrides (`[light]`…`[max]`, each a table of the same knobs) and single
knobs pinned under `[custom]` (`graph.label_limit`, `graph.shadow_limit`, `motion.animations`,
`effects.shadows`, `live.poll_scale`, `terminal.scrollback`, `memory.body_cache`, and the rest
of the knob list in `state/hardware.rs`). The built-in presets live in
`state/hardware.default.toml`.

- File: `--hardware FILE`, else `hardware.toml` in the roomia config folder. Parsing is
  lenient: a bad value keeps its default, numbers clamp, and every problem becomes a warning
  naming the key — the file is never rejected, not even on a syntax error (then all defaults
  apply). Warnings print once at start and show on the Performance page.
- Reload: the file is checked every `poll.files_ms` like the theme and settings files; a bad
  edit reloads as defaults plus warnings instead of failing.
- Settings: the Performance page edits `level` and the `[custom]` pins through
  `roomia_core::settings::TomlFile`, plus the Graphics card row (`render.gpu`), a settings.json
  key saved through `SettingsFile` because the renderer reads it at start, so comments and key
  order survive and a save refuses to
  overwrite an edit made on disk since the read (Reload or Keep mine, as on the other pages).
  The knobs themselves take effect in later slices (H4b, H5, H6, H8); today only the config
  is loaded, watched and editable.

## Settings

The gear at the foot of the sidebar opens the Settings view in the centre; the gear or the X
closes it. One page is one file: General (`settings.json`), Room, Appearance (`theme.toml`),
Performance (`hardware.toml`, plus the `render.gpu` settings.json row) and Misc. Room (profile fields with a `(custom)` marker) and
Misc (budgets, routing, accounts, trust) are placeholders until plan slices 5 to 7.

- **settings.json** lives in the roomia config folder. It is strict JSON with no comments; help
  text is in the view, from `roomia_core::settings::FIELDS`. A missing key keeps its default, a
  missing file means every default. Keys this version does not read are listed in the page header
  and kept on every save. Roomia copies missing `profile`, `posture`, `chairs`, `statusline`
  and `on_finish` tables from legacy `config.toml` on load, then archives it as
  `config.toml.migrated`. Each table already present in `settings.json` takes precedence.
- **Saving.** Each control saves one key: core changes that key in the object read from disk,
  checks the whole result as a read would, and replaces the file atomically. If the file changed
  on disk since it was read, nothing is written and the header offers Reload or Keep mine (read
  again, then save the change on top). Reset removes the key so the default applies. The
  Appearance page does the same on the theme file with `toml_edit`, so comments and key order
  survive, and checks the new text with `Theme::parse` before writing.
- **Live.** Both files are watched every `poll.files_ms`; an edit made by hand shows up without a
  restart. A file that does not parse is reported in the page header and the last good values
  stay. Only `startup.room` and the window size need a restart; their rows say so.
- **Controls.** On/off rows are toggles, choices are dropdowns (one open at a time, Escape closes
  it), numbers and text are a single-line input (Enter saves, Escape cancels).
- `startup.room = "last"` reopens the room selected when the app closed; the app remembers it in
  `$XDG_STATE_HOME/roomia/app-last-room` (default `~/.local/state/roomia`). `--room` wins.
- `quota.near_cap_points` is retired: old files may still hold it, and it has no effect. The quota bar
  colours use fixed thresholds (50, 80 and 95%).

## A leader that already runs elsewhere

- The selected room's read (every second) also lists core's running leader records for the room
  (`existing::read`), leaving out this window's own (every process in its terminals' sessions).
- With such a leader and no terminal here, the pane shows no Start: it names the leader (account,
  program, process, start, folder, session id or "not known to roomia") and offers
  **Resume here and end the other** and **Resume here as a branch**, or, for each, why it is not
  offered (program support from `leaders::support`, or a process the app cannot verify).
- **End the other.** A click first watches the other leader for 0.8 s (`leaders::activity`), then
  asks. When it looks mid-reply the dialog says so with the evidence and the button reads "End it
  anyway and resume here". Confirming runs `leaders::end` off the UI thread and requires the leader
  to have exited before resuming. Clipboard helpers are skipped. If other processes remain, the
  dialog shows each name and PID and offers Continue anyway, Try again and Cancel. Those processes
  are left running. If the leader's exit cannot be confirmed, the dialog offers Try again and Cancel.
- **Branch.** The highlighted choice starts `roomia lead ACCOUNT --resume ID --fork` (Codex: `--resume --fork`, its own
  list) at once; the other leader is not touched.
- The resume runs in the other leader's folder when it still exists (Claude Code and Codex look
  for sessions by folder), with its account, as `roomia --room ROOM lead ACCOUNT --resume ...`.

## Call approvals

- Core's `call_approval` files one request per call in the room folder's `call-approvals/` when a
  leader's call would pass a quota ask level. The call waits 60 s for an answer.
- Every second the app reads the pending requests of every room in the registry whose folder
  exists, off the UI thread, oldest first. One request at a time shows as a dialog: the room, the
  agent, the account and its usage, the window detail, the task, and the seconds left.
- **Approve** or **Deny** writes the answer (`answered_by = "app"`) off the UI thread. With more
  than one waiting, the "Apply to all pending" toggle answers every request shown in the queue.
  A request already answered here is not shown again while a stale read still lists it.
- A request past its 60 s drops from the queue on its own; the waiting call reports that nobody
  answered. With the app closed, every request ends that way.

## Not in this step

- Leaders started without `roomia lead` (a plain agent CLI with roomia in its MCP config) are
  not recorded, so not seen.
- Leaders do not outlive the app (plan Phase 10).
- No drag and drop, no pane tiling, no layout switch.
- Importing terminal or VS Code colour themes.
- Screenshot tests at 1440×900 and 1100×800 (not taken: screen capture is not used here).
