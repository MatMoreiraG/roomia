# Writing a theme file

A theme decides how the roomia app looks: colours, fonts, sizes, corner radii, animation times
and the layout of the window. It is a plain TOML file. This guide lists the sections, the
colour formats, where files live and how to check a file before you rely on it.

## What a theme file is

Every key is optional. A key you leave out keeps the built-in default, which is Tokyo Night
Storm, so a theme can be a few keys that change only what you care about.

Unknown keys are an error, so a typo is reported and not silently ignored. The message names
the key and, when it can, the nearest real one (see "Checking a file").

To print every key with its default value:

```sh
roomia-app --print-theme
```

## Sections

Sizes are plain numbers in pixels. Alphas and opacities go from 0.0 to 1.0. The top-level key
`name` is a label for the theme.

- colors: the palette. Besides `base`, `text`, `accent` and `line` it has `sidebar`, `bar`,
  `raised`, `hover`, `muted`, `faint`, `good`, `bad`, `warn` and `crash` (the first-screen notice
  about the previous run's crash). `accent_2` and `accent_3` are two more accents. `line_soft` is
  a fainter line. `quota_yellow`, `quota_orange` and `quota_red` are the quota bars: yellow from
  50%, orange from 80%, red from 95%. `leader_status_red` is the leader status colour.
  `diff_added` and `diff_removed` are the added (`+12`) and removed (`-3`) line counts in the
  Merge queue. `card_base` is the solid colour under each card's tinted wash. `canvas_dot` is the
  dots of the canvas grid. `region` is the bounded leader region drawn over the canvas. `shadow`
  is the drop shadow under cards. `neutral` is a neutral colour. `colors.folders` gives one
  colour per vault folder in the Memory graph; a folder not listed gets one by a hash of its
  name.
- fonts: `ui` and `mono` are lists of families. The first installed one wins, and each list
  needs at least one entry.
- sizes: text sizes, widths and heights. `top_bar_height` is the window's top bar (the sidebar
  header and the tab bar beside it). `pane_head_height` is the header of each pane.
  `sidebar_logo` is the side of the logo in the sidebar header and `sidebar_title` is the text
  size of the title next to it. `crash_notice_width` is the width of the first-screen notice
  about the previous run's crash and `crash_event_height` is the height of one event line in it.
  Most sizes must be positive numbers.
- radii: corner radius of each surface: `card`, `pane`, `region`, `row`, `button`, `pill`,
  `chair` and `logo`.
- card: the tinted look of cards: a three-stop `wash`, `wash_middle`, `border` and `glow`. Keys
  with the `pane_` prefix do the same for panes. `head` and `head_border` are the card head's
  tint and hairline; `pane_head` is the pane's. `glow_blur`, `shadow_blur` and `shadow_offset`
  set the glow and shadow spread and distance, and `pane_glow_blur`, `pane_shadow_blur` and
  `pane_shadow_offset` do the same for panes.
- opacity: how dim things are: `stopped` (stopped rooms), `missing`, `free_chair` and `pill`
  (strong pills such as working or merging, and soft ones such as waiting). `pill_soft` is the
  soft pill background. `dot_glow` is the glow around status and tint dots.
- transparency: see-through window backgrounds, where the desktop supports it. `enabled` is
  off by default and `opacity` must be between 0 and 1. Text and cards stay opaque.
- motion: animation times in milliseconds (`select_ms`, `sidebar_ms`,
  `plugin_import_ms` for the plugin import form, `merge_pulse_ms`) and the scrolling of long
  chair lines (`chair_marquee`, `chair_marquee_pause_ms` and
  `chair_marquee_pixels_per_sec`).
- graph: the Memory tab's graph. `lens` is the fisheye strength from 0 to 1 (0 turns it off).
  `density` is `light`, `medium`, `high`, `max` or `auto`.
  Link opacity, from 0 to 1: `link_rest_alpha` (default 0.24) when nothing is hovered,
  `link_dim_alpha` (default 0.05) for the other links under a hover, and `link_lit_alpha`
  (default 0.95) for the links of the hovered note or region.
  `land_border` is the width in pixels of a continent border on the Map level (default 3.4, from
  0.5 to 24). `land_fill_alpha` is the opacity of a continent fill (default 0.072, from 0 to 1);
  links are drawn under the fill, so a higher value fades them more. `region_name_size` scales the region names on the Map level as a multiplier
  (default 1.0, from 0.5 to 4). `region_name_halo` is the alpha of the dark backing behind a
  region name (default 0.85, from 0 to 1).
- chat: the bubbles in the chair chat. `bubble_max_width` is the widest a bubble gets, in pixels
  (default 720). `bubble_fraction` is the share of the usable width a bubble may take (0.80,
  above 0 and up to 1), so a bubble is the smaller of the two: 720 px in a 1120 px chat and 624
  px in a 780 px one. `line_height` is the height of one text line in pixels (20).
  `leader_fill_alpha` is how strongly `colors.accent_2` tints the leader's bubble over
  `colors.card_base` (0.16, from 0 to 1). `dot_ms` is one step of the typing dots in
  milliseconds (350). The widths, `line_height` and `dot_ms` must be positive. There are no
  colour keys: the leader's bubble is that blend, an agent's bubble is `colors.raised` and the
  text is `colors.text`. A theme without a `[chat]` section, including the old files, uses the
  defaults.
- finder: the small tag at the right edge of a Memory Finder row, which names why the note
  matched (`title`, `alias`, `author`, `tag`, `heading`, `link` or `text`; a text match also
  shows `line 42 · 7x`). `tag_size` is the text size in pixels (default 10.5), `tag_pad` the
  space left and right of the text (5), `tag_radius` the corner radius (4) and
  `tag_fill_alpha` the opacity of the tag background from 0 to 1 (0.16). The sizes must be
  positive. One colour per reason, each a `#rrggbb` string: `title` (default `#e8b84a`),
  `alias` (`#d9955a`), `author` (`#c47fd0`), `tag` (`#6fb7e8`), `heading` (`#62c9a8`), `link`
  (`#8f9be8`) and `text` (`#8d95a5`).
- debug: switches, all off by default. A bad value reads as off, so a typo never rejects the
  theme. The only key is `fps_overlay`.
- terminal: the leader terminal. It has its own colours; see the next section.
- layout: where things go and which are shown: `sidebar_open`, `sidebar_side`, `tabs`,
  `top_cards`, `quota_card`, `jobs_panel`, `memory_list_open` (the Memory tab's note list) and
  `project_blame` (the Project tab opens text files in Blame mode). `tabs` lists `leader`, `jobs`, `memory` and
  `project`, each at most once, and needs at least one. `top_cards` lists `merge_queue` and
  `switch_leader`.
- icons: the logo each agent shows, `cli` (the tool's own) or `ai` (the AI's). The key is an
  account name or a program, and the account wins. Related: `[tints]` sets one hue per agent
  program (it adds to the defaults), and `[icon]` has `bg`, `mark` and `accent` for the app
  icon.

A few of them together:

```toml
[fonts]
ui = ["Inter", "Noto Sans"]

[sizes]
sidebar_logo = 22
sidebar_title = 16
project_row_height = 28
project_list_width = 320
project_list_text = 16

[card]
border = 0.2

[motion]
chair_marquee = false

[graph]
density = "medium"

[chat]
bubble_max_width = 640
bubble_fraction = 0.9
leader_fill_alpha = 0.22

[icons]
claude = "ai"
```

## The terminal section

The terminal has its own palette: `background`, `foreground`, `cursor`, `selection` and `ansi`.
It does not follow `colors`, so changing `colors.base` leaves the terminal alone.

```toml
[terminal]
background = "#11111b"
foreground = "#cdd6f4"
cursor = "#f5e0dc"
cursor_shape = "block"
selection = "#89b4fa66"
ansi = [
  "#45475a", "#f38ba8", "#a6e3a1", "#f9e2af", "#89b4fa", "#f5c2e7", "#94e2d5", "#bac2de",
  "#585b70", "#f38ba8", "#a6e3a1", "#f9e2af", "#89b4fa", "#f5c2e7", "#94e2d5", "#a6adc8",
]
```

`ansi` needs exactly 16 colours: black, red, green, yellow, blue, magenta, cyan and white, then
the bright ones in the same order. Colours are opaque and their alpha is ignored, except
`selection`, which is laid over `background`. `cursor_shape` is `beam`, `block` or `underline`.
The section also has `font`, `font_size` (4 to 72) and `line_height` (0.8 to 3).

## Colour formats

A colour is a string in one of these forms:

```toml
a = "#abc"                   # short form, same as #aabbcc
b = "#1e1e2e"                # red, green, blue
c = "#1e1e2e80"              # red, green, blue, alpha
d = "rgb(30, 30, 46)"        # channels from 0 to 255
e = "rgba(30, 30, 46, 0.5)"  # alpha from 0.0 to 1.0
```

In the 8-digit form the last two digits are the alpha, so `80` is about half. Names such as
`red` are refused.

## Where files live

Themes live in the roomia config folder: `$XDG_CONFIG_HOME/roomia`, or `~/.config/roomia` when
that variable is not set.

| File | Use |
|---|---|
| `theme.toml` | the default theme the app reads |
| `themes/NAME.toml` | extra themes you can pick in Settings |

To pick one, open Settings, go to Appearance and choose the file. The app watches the file, so
saving it applies the change at once. You can also start the app with a file of your own:

```sh
roomia-app --theme PATH
```

The `--theme PATH` flag wins over the choice in Settings.

If a file is wrong while the app runs, the active theme stays and the problem is shown. At
startup a wrong file falls back to `theme.toml`, or to the built-in Tokyo Night Storm.

## Checking a file

```sh
roomia-app --check FILE
```

It exits 0 when the theme loads and 1 when it does not. For a good file it prints one line:

```
example.toml: ok, theme "Dusk"
```

If a text colour is hard to read on its background it also prints a warning with the contrast
ratio. A warning never makes the check fail.

For an unknown key it prints the file, line and column, the dotted key and a suggestion:

```
unknown.toml:4:1: error: colors.accnt: unknown field `accnt`
  did you mean `accent`?
```

For a bad colour it names the key and the value:

```
badcolor.toml:4:10: error: colors.accent: "red" is not a colour (use #rrggbb, #rrggbbaa or rgba(r, g, b, a))
```

## A complete example

This file passes `roomia-app --check`. Everything not listed keeps its default.

```toml
name = "Dusk"

[colors]
base = "#1e1e2e"
sidebar = "#181825"
text = "#cdd6f4"
accent = "#89b4fa"
line = "rgba(205, 214, 244, 0.12)"

[sizes]
top_bar_height = 44
pane_head_height = 28

[transparency]
enabled = true
opacity = 0.92

[terminal]
background = "#11111b"
foreground = "#cdd6f4"
cursor = "#f5e0dc"
selection = "#89b4fa66"

[layout]
tabs = ["leader", "jobs", "project"]
```
