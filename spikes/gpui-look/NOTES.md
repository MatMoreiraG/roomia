# GPUI Morphy look spike (Phase 0b)

## What was built

Standalone crate `spikes/gpui-look`, same Zed GPUI pin as `gpui-term`
(`48293a780e93c758b15fe947a6a8e235fa6bde91`). One 1440×900 window showing the
static Leader view of `.ref/v5.html`: sidebar + tab bar + functional zone +
leader region + right rail. No terminal, no roomia calls, no live data.

Build and check (no screenshots are taken):

```
CARGO_TARGET_DIR=/var/tmp/roomia-app-cursor-target cargo build --release
CARGO_TARGET_DIR=/var/tmp/roomia-app-cursor-target cargo run --release -- --exit-after-ms 3000
```

The second command exits 0 with no panic and prints `UI_FONT=Inter Tight`.
The window is compared by eye; `shot.png` was removed from git and the previous
desktop-capture workflow is not used.

## Matched from v5.html

1. **Font.** `pick_ui_font` resolves Inter Tight, then Inter, then Noto Sans
   (fallbacks attached) and prints `UI_FONT`. Titles/card heads/room names are
   semibold, body regular, tool lines and numeric bits use the resolved mono
   font (Noto Sans Mono here). The assistant paragraph uses `StyledText` with a
   semibold run on `#412 sandbox-tmp` and a mono run on `/tmp`.
2. **Leader pane fills the region.** Header has the tint dot, room name,
   `claude2` account with chevron, folder path `~/lab/project`, history/edit/close
   buttons. The thread copies v5 text: user bubble, `read`/`queue_status` tool
   lines, assistant paragraph, `call_agent`/`job_wait` lines, second user
   bubble, assistant reply, and the `Working 02:14` spinner line. The composer
   has the `+` button, the `sonnet · medium` pill with chevron, lock, and send.
3. **Functional zone (Split).** Top row: **Merge queue** (testing / queued /
   parked) and **Board** (testing / doing / queued / done). Bottom row:
   **Chairs** (5 chairs with tint dot, model, working/done/queued/idle/off and
   the working progress line) and **Quota** (3 accounts, 5 h and weekly bars,
   warning colour above 75%). Same tinted-card shell, hairline border, radius,
   soft header.
4. **Tab bar.** Drawn tab icons, Jobs `3` badge, `+` new tab, back/forward
   arrows, and the `Operations` Top/Bottom/Split segmented control with Split
   active. The sidebar header has the `+` new-room and panel-toggle buttons
   beside the room name.
5. **Sidebar Memory block.** `Memory roomia` + `30 notes`, a ~30-dot graph in
   five type colours (index, fixed, jobs, agents, decisions) with thin edges,
   the legend, and the hint about the blue placed marker.
6. **Right rail.** Zoom in/out, undo, disabled redo, fit, the minimap box, and
   the `100%` label.
7. **Card wash.** v5 uses a three-stop translucent wash over `#17181a`.
   `card_wash` splits the card at the CSS middle stop (55% for cards, 45% for
   the pane) into two stacked two-stop gradients, so the stops are reproduced
   piecewise: `.10 → .04 → .025` for cards and `.13 → .06 → .03` for the pane.

## Still differs from v5.html

- **Static only.** Drag-to-place, focus switching, pane tiling (2/3/4), pane
  close, sidebar collapse, layout-switch clicks, hover, scrolling and typing
  are not implemented; only the default Split view with the single `roomia`
  pane is rendered. The segmented control shows Split as active but does not
  switch.
- Composer omits v5's mic and effort buttons (the task's list is `+`, model
  pill, lock, send).
- Icons are hand-drawn stroke paths, close approximations rather than the exact
  SVG glyphs; there are no hover/disabled colour transitions.
- The chat thread is clipped, not scrollable, when the pane is shorter than the
  content (fixed by `overflow_hidden`); the board/queue bodies likewise clip.
- The graph has no hover tooltips and no large overlay; dots are painted quads,
  not circles with hover strokes.
- Sidebar stays 244 px; v5 narrows it to 224 px below 1320 px and hides some tab
  chrome below 1180 px. GPUI flexes by shrinking instead of matching those
  media queries.
- The dot grid is painted quads at 18 px spacing instead of a CSS
  `radial-gradient` tile; at this size the difference is not visible.

## What GPUI could not do directly

- `linear_gradient` accepts two stops only. The three-stop wash is emulated by
  splitting the card into two quads at the middle stop. Colour stops and alphas
  now match v5; the remaining difference is that GPUI interpolates/composites
  its gradient in its own colour space, so a pixel comparison would still show
  small differences from the CSS gradient.
- There is no HTML rich text; bold/mono spans are done with `StyledText`
  highlight and font-family overrides.
- CSS multi-layer shadows are approximated with two `BoxShadow`s (tint glow +
  drop shadow), as v5 uses.
