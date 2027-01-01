//! The theme: every colour, font, size, radius, transparency and animation time the app draws
//! with; views read only this object, nothing else names a colour or font. Defaults use Tokyo
//! Night Storm; a TOML theme file may set any subset of keys, the rest keep defaults, and
//! `roomia-app --print-theme` prints the full default file. Unknown keys are refused so typos
//! are reported. No GPUI types, so it can be tested and reused by another front end.

use std::{
    collections::BTreeMap,
    env, fmt, fs,
    path::{Path, PathBuf},
};

use roomia_core::settings::is_theme_file_name;
/// The filenames offered in Appearance, shared with `roomia theme`.
pub use roomia_core::settings::{file_label, theme_files};
use serde::{Deserialize, Serialize};

use crate::state::graph_density::Density;
use crate::state::lands::is_wiki;
use crate::watch::FileWatch;

/// An sRGB colour with straight alpha (0.0 to 1.0).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: f32,
}

impl Color {
    pub const fn rgb(hex: u32) -> Self {
        Self {
            r: (hex >> 16) as u8,
            g: (hex >> 8) as u8,
            b: hex as u8,
            a: 1.0,
        }
    }

    pub const fn rgba(hex: u32, a: f32) -> Self {
        let mut color = Self::rgb(hex);
        color.a = a;
        color
    }

    /// The same colour with its alpha multiplied by `factor`.
    pub fn fade(self, factor: f32) -> Self {
        Self {
            a: (self.a * factor).clamp(0.0, 1.0),
            ..self
        }
    }

    /// The same colour with alpha `a`.
    pub fn alpha(self, a: f32) -> Self {
        Self {
            a: a.clamp(0.0, 1.0),
            ..self
        }
    }

    /// CSS `color-mix(in srgb, self ratio, other)`: sRGB channels, premultiplied by alpha.
    pub fn mix(self, other: Color, ratio: f32) -> Self {
        let ratio = ratio.clamp(0.0, 1.0);
        let (mine, theirs) = (self.a * ratio, other.a * (1.0 - ratio));
        let a = mine + theirs;
        let channel = |x: u8, y: u8| {
            if a > 0.0 {
                ((f32::from(x) * mine + f32::from(y) * theirs) / a).round() as u8
            } else {
                0
            }
        };
        Self {
            r: channel(self.r, other.r),
            g: channel(self.g, other.g),
            b: channel(self.b, other.b),
            a,
        }
    }

    /// CSS `filter: brightness(factor)`.
    pub fn brightness(self, factor: f32) -> Self {
        let channel = |x: u8| (f32::from(x) * factor).round().clamp(0.0, 255.0) as u8;
        Self {
            r: channel(self.r),
            g: channel(self.g),
            b: channel(self.b),
            a: self.a,
        }
    }

    /// Accepts `#rgb`, `#rrggbb`, `#rrggbbaa`, `rgb(r, g, b)` and `rgba(r, g, b, a)`.
    pub fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim();
        let bad =
            || format!("{text:?} is not a colour (use #rrggbb, #rrggbbaa or rgba(r, g, b, a))");
        if let Some(hex) = text.strip_prefix('#') {
            if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(bad());
            }
            let digit = |i: usize| u8::from_str_radix(&hex[i..i + 1], 16).map_err(|_| bad());
            let pair = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).map_err(|_| bad());
            return match hex.len() {
                3 => Ok(Self {
                    r: digit(0)? * 17,
                    g: digit(1)? * 17,
                    b: digit(2)? * 17,
                    a: 1.0,
                }),
                6 | 8 => Ok(Self {
                    r: pair(0)?,
                    g: pair(2)?,
                    b: pair(4)?,
                    a: if hex.len() == 8 {
                        f32::from(pair(6)?) / 255.0
                    } else {
                        1.0
                    },
                }),
                _ => Err(bad()),
            };
        }
        let (args, with_alpha) = if let Some(rest) = text.strip_prefix("rgba(") {
            (rest, true)
        } else if let Some(rest) = text.strip_prefix("rgb(") {
            (rest, false)
        } else {
            return Err(bad());
        };
        let args = args.strip_suffix(')').ok_or_else(bad)?;
        let parts: Vec<&str> = args.split(',').map(str::trim).collect();
        if parts.len() != if with_alpha { 4 } else { 3 } {
            return Err(bad());
        }
        let channel = |part: &str| part.parse::<u8>().map_err(|_| bad());
        let a = if with_alpha {
            let a: f32 = parts[3].parse().map_err(|_| bad())?;
            if !(0.0..=1.0).contains(&a) {
                return Err(bad());
            }
            a
        } else {
            1.0
        };
        Ok(Self {
            r: channel(parts[0])?,
            g: channel(parts[1])?,
            b: channel(parts[2])?,
            a,
        })
    }
}

impl fmt::Display for Color {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{:02x}{:02x}{:02x}", self.r, self.g, self.b)?;
        if self.a < 1.0 {
            write!(f, "{:02x}", (self.a * 255.0).round() as u8)?;
        }
        Ok(())
    }
}

impl TryFrom<String> for Color {
    type Error = String;
    fn try_from(text: String) -> Result<Self, String> {
        Self::parse(&text)
    }
}

impl From<Color> for String {
    fn from(color: Color) -> Self {
        color.to_string()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Theme {
    pub name: String,
    pub colors: Colors,
    pub fonts: Fonts,
    pub sizes: Sizes,
    pub radii: Radii,
    pub card: CardStyle,
    pub opacity: Opacity,
    pub transparency: Transparency,
    pub motion: Motion,
    pub graph: GraphTheme,
    /// The chair chat's bubbles.
    pub chat: ChatTheme,
    /// The Memory Finder's reason tags.
    pub finder: FinderTheme,
    /// Debug switches (Settings, Misc, Debug options).
    pub debug: DebugTheme,
    pub terminal: TerminalTheme,
    /// Hue of each agent program (`claude`, `codex`...), used for dots, cards and chairs.
    /// `claude`, `codex`, `agy`, `gemini` and `opencode` follow their role colour in `colors`
    /// unless the file sets them. Programs not listed use `neutral`.
    pub tints: BTreeMap<String, Color>,
    pub layout: Layout,
    /// Overrides for the app icon's colours.
    pub icon: IconTheme,
    /// Which logo each agent's icon shows: `cli` (the CLI tool's) or `ai` (the AI's own). The key
    /// is an account name (`claude2`) or a program (`claude`); the account wins. An agent not
    /// listed gets the default of `state::agent_icon`.
    pub icons: BTreeMap<String, IconStyle>,
    /// The file this theme was loaded from, for layout controls that save their settings.
    #[serde(skip)]
    pub source_path: Option<PathBuf>,
}

pub use crate::state::agent_icon::IconStyle;
/// The room tabs `layout.tabs` can list.
pub const TAB_NAMES: [&str; 4] = ["leader", "jobs", "memory", "project"];
/// The cards above the leader `layout.top_cards` can list.
pub const TOP_CARD_NAMES: [&str; 2] = ["merge_queue", "switch_leader"];
/// Card names older theme files may list; they are ignored.
const RETIRED_TOP_CARDS: [&str; 1] = ["plan"];

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct IconTheme {
    pub bg: Option<Color>,
    pub mark: Option<Color>,
    pub accent: Option<Color>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IconColors {
    pub bg: Color,
    pub mark: Color,
    pub accent: Color,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Left,
    Right,
}

/// Where things go and which are shown.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Layout {
    /// The sidebar is open when the app starts, and when this changes.
    pub sidebar_open: bool,
    pub sidebar_side: Side,
    /// The room tabs in order; a tab left out is hidden. At least one.
    pub tabs: Vec<String>,
    /// The cards above the leader in order (`switch_leader` is the menu in the pane head); one
    /// left out is hidden.
    pub top_cards: Vec<String>,
    /// The sidebar's quota card.
    pub quota_card: bool,
    /// The side of the Jobs tab's detail panel.
    pub jobs_panel: Side,
    /// The Memory tab's list of notes is shown. The list button there saves this key.
    pub memory_list_open: bool,
    /// The Project tab opens text files in Blame mode.
    pub project_blame: bool,
}

impl Default for Layout {
    fn default() -> Self {
        let names = |list: &[&str]| list.iter().map(|name| (*name).to_owned()).collect();
        Self {
            sidebar_open: true,
            sidebar_side: Side::Left,
            tabs: names(&TAB_NAMES),
            top_cards: names(&TOP_CARD_NAMES),
            quota_card: true,
            jobs_panel: Side::Right,
            memory_list_open: false,
            project_blame: false,
        }
    }
}

impl Layout {
    pub fn shows_card(&self, card: &str) -> bool {
        self.top_cards.iter().any(|shown| shown == card)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Colors {
    /// Window background and the dotted canvas.
    pub base: Color,
    pub sidebar: Color,
    pub bar: Color,
    pub raised: Color,
    pub hover: Color,
    pub text: Color,
    pub muted: Color,
    pub faint: Color,
    /// `line`, `line_soft`, `strong`, `quiet`, `wash`, `ink`, `highlight`, `scrim` and
    /// `button_text` follow the colours they are mixed from unless the file sets them (see
    /// [`Colors::derive`]).
    pub line: Color,
    pub line_soft: Color,
    /// Borders of floating surfaces.
    pub strong: Color,
    /// Background of a hovered control.
    pub quiet: Color,
    /// Background of a selection.
    pub wash: Color,
    /// Titles and the text of a hovered control.
    pub ink: Color,
    pub highlight: Color,
    /// The colour of the shade under floating surfaces.
    pub scrim: Color,
    /// Text on an `accent` fill.
    pub button_text: Color,
    pub blue: Color,
    pub cyan: Color,
    pub purple: Color,
    pub coral: Color,
    pub teal: Color,
    pub pink: Color,
    pub accent: Color,
    pub accent_2: Color,
    pub accent_3: Color,
    pub good: Color,
    pub bad: Color,
    pub warn: Color,
    /// The crash notice on the first screen (its border and title accent).
    pub crash: Color,
    /// Quota bars: yellow from 50%, orange from 80%, red from 95%.
    pub quota_yellow: Color,
    pub quota_orange: Color,
    pub quota_red: Color,
    pub leader_status_red: Color,
    /// Added (`+12`) and removed (`-3`) line counts in the Merge queue.
    pub diff_added: Color,
    pub diff_removed: Color,
    /// Solid colour under each card's tinted wash.
    pub card_base: Color,
    /// The dots of the canvas grid.
    pub canvas_dot: Color,
    /// The bounded leader region drawn over the canvas.
    pub region: Color,
    /// Drop shadow under cards.
    pub shadow: Color,
    pub neutral: Color,
    /// The Memory graph's colour per vault folder; a folder not listed gets one by a hash of
    /// its name (see [`Colors::folder_color`]).
    pub folders: std::collections::BTreeMap<String, Color>,
}

/// The default colour of each known vault folder: fixed, distinct, readable on the dark graph.
/// `wiki`, which holds the wiki's pages, shares the purple of `programs`.
pub const FOLDER_COLORS: [(&str, u32); 17] = [
    ("modules", 0x7aa2f7),
    ("files", 0xa9b1d6),
    ("commands", 0x73daca),
    ("settings", 0xc4ce72),
    ("screens", 0xf0a6ca),
    ("programs", 0xbb9af7),
    ("agents", 0xff9e64),
    ("concepts", 0x9ece6a),
    ("decisions", 0xe0af68),
    ("problems", 0xf7768e),
    ("sessions", 0x7dcfff),
    ("bulletin", 0xde8cdb),
    ("knowledge", 0xa5e3a1),
    ("open", 0xe6cc9c),
    ("log", 0x8590b7),
    ("user", 0xe8eaf6),
    ("wiki", 0xbb9af7),
];

impl Colors {
    /// Mixes every derived colour that `set`, the file's `[colors]` table, leaves out. The shade
    /// uses the shadow's hue only: its strength is its own.
    fn derive(&mut self, set: Option<&toml::Table>) {
        let none = Color::rgba(0x000000, 0.0);
        let text = self.text;
        let derived = [
            ("line", text.mix(none, 0.12), &mut self.line),
            ("line_soft", text.mix(none, 0.06), &mut self.line_soft),
            ("strong", text.mix(none, 0.21), &mut self.strong),
            ("quiet", text.mix(none, 0.06), &mut self.quiet),
            ("wash", self.accent_2.mix(none, 0.13), &mut self.wash),
            ("ink", text.mix(self.accent_3, 0.73), &mut self.ink),
            (
                "highlight",
                self.accent_2.mix(text, 0.65),
                &mut self.highlight,
            ),
            (
                "scrim",
                self.shadow.alpha(1.0).mix(none, 0.34),
                &mut self.scrim,
            ),
            (
                "button_text",
                icon_contrast::button_text(self.accent, self.accent_3),
                &mut self.button_text,
            ),
        ];
        for (key, value, slot) in derived {
            if !set.is_some_and(|table| table.contains_key(key)) {
                *slot = value;
            }
        }
    }

    /// The colour of a vault folder: the theme's own, else one derived from a stable hash of the
    /// name (the same name always gives the same colour).
    pub fn folder_color(&self, folder: &str) -> Color {
        if let Some(&color) = self.folders.get(folder) {
            return color;
        }
        hsl_color((name_hash(folder) % 360) as f32, 0.6, 0.62)
    }

    /// The colours of a vault's lands, given the keys of all of them. A top folder keeps
    /// [`Colors::folder_color`]. A land of the wiki takes one of the theme's folder colours by a
    /// hash of its key: one no other land has while there is any, else one of the least used.
    pub fn land_colors<'a>(&'a self, keys: impl IntoIterator<Item = &'a str>) -> LandColors<'a> {
        let mut palette: Vec<(Color, u32)> = Vec::new();
        for &color in self.folders.values() {
            if !palette.iter().any(|(known, _)| *known == color) {
                palette.push((color, 0));
            }
        }
        let mut wiki = Vec::new();
        for key in keys {
            if is_wiki(key) {
                wiki.push(key);
            } else if let Some(color) = self.folders.get(key)
                && let Some((_, used)) = palette.iter_mut().find(|(known, _)| known == color)
            {
                *used += 1;
            }
        }
        wiki.sort_unstable();
        let count = palette.len();
        let wiki = wiki
            .into_iter()
            .map(|key| {
                let start = name_hash(key) as usize;
                let at = (0..count)
                    .map(|step| (start + step) % count)
                    .min_by_key(|&at| palette[at].1);
                let color = at.map_or_else(
                    || self.folder_color(key),
                    |at| {
                        palette[at].1 += 1;
                        palette[at].0
                    },
                );
                (key, color)
            })
            .collect();
        LandColors { colors: self, wiki }
    }
}

/// See [`Colors::land_colors`].
pub struct LandColors<'a> {
    colors: &'a Colors,
    /// The wiki's lands, a handful.
    wiki: Vec<(&'a str, Color)>,
}

impl LandColors<'_> {
    pub fn get(&self, key: &str) -> Color {
        self.wiki
            .iter()
            .find(|(land, _)| *land == key)
            .map_or_else(|| self.colors.folder_color(key), |(_, color)| *color)
    }
}

/// A stable hash of a name, its bits mixed so near names (`a1`, `a2`) land far apart.
fn name_hash(name: &str) -> u64 {
    let hash = name.bytes().fold(0xcbf29ce484222325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    });
    (hash ^ (hash >> 29)).wrapping_mul(0xbf58476d1ce4e5b9) >> 20
}

fn hsl_color(hue: f32, s: f32, l: f32) -> Color {
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let x = c * (1.0 - ((hue / 60.0) % 2.0 - 1.0).abs());
    let m = l - c / 2.0;
    let (r, g, b) = match (hue / 60.0) as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let byte = |v: f32| ((v + m) * 255.0).round() as u8;
    Color {
        r: byte(r),
        g: byte(g),
        b: byte(b),
        a: 1.0,
    }
}

mod icon_contrast {
    use super::{Color, IconColors, hsl_color};

    pub(super) fn correct(icon: IconColors) -> IconColors {
        let (bg, mark) = readable_mark(icon.bg.alpha(1.0), icon.mark);
        IconColors {
            bg,
            mark,
            accent: readable_foreground(icon.accent, bg, 1.5),
        }
    }

    fn readable_mark(bg: Color, mark: Color) -> (Color, Color) {
        const MINIMUM: f32 = 3.0;
        if contrast(mark, bg) >= MINIMUM {
            return (bg, mark);
        }
        let mark = mark.alpha(1.0);
        if contrast(mark, bg) >= MINIMUM {
            return (bg, mark);
        }
        let darker_bg = if luminance(bg) <= luminance(mark) {
            adjust_lightness(bg, mark, 0.0, MINIMUM, 0.55)
        } else {
            None
        };
        match darker_bg {
            Some(bg) => (bg, mark),
            None => (bg, readable_foreground(mark, bg, MINIMUM)),
        }
    }

    pub(super) fn readable_foreground(color: Color, bg: Color, minimum: f32) -> Color {
        if contrast(color, bg) >= minimum {
            return color;
        }
        let color = color.alpha(1.0);
        if contrast(color, bg) >= minimum {
            return color;
        }
        // On a very light background, even white can fall short. Black reaches the target there.
        adjust_lightness(color, bg, 1.0, minimum, 1.0)
            .or_else(|| adjust_lightness(color, bg, 0.0, minimum, 1.0))
            .expect("either white or black reaches the icon contrast target")
    }

    /// Whether black text reads better than white on `background`.
    pub(super) fn is_light(background: Color) -> bool {
        contrast(Color::rgb(0x000000), background) > contrast(Color::rgb(0xffffff), background)
    }

    /// `accent_3` when it reads on `accent` (4.5:1), else black or white.
    pub(super) fn button_text(accent: Color, accent_3: Color) -> Color {
        if contrast(accent_3, accent) >= 4.5 {
            accent_3
        } else if luminance(accent) > 0.18 {
            Color::rgb(0x000000)
        } else {
            Color::rgb(0xffffff)
        }
    }

    pub(super) fn contrast(foreground: Color, background: Color) -> f32 {
        let front = luminance(Color::rgb(foreground.over(background)));
        let back = luminance(background);
        (front.max(back) + 0.05) / (front.min(back) + 0.05)
    }

    fn luminance(color: Color) -> f32 {
        let linear = |channel: u8| {
            let srgb = f32::from(channel) / 255.0;
            if srgb <= 0.04045 {
                srgb / 12.92
            } else {
                ((srgb + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * linear(color.r) + 0.7152 * linear(color.g) + 0.0722 * linear(color.b)
    }

    fn hsl(color: Color) -> (f32, f32, f32) {
        let [r, g, b] = [color.r, color.g, color.b].map(|channel| f32::from(channel) / 255.0);
        let max = r.max(g).max(b);
        let min = r.min(g).min(b);
        let chroma = max - min;
        let lightness = (max + min) / 2.0;
        if chroma == 0.0 {
            return (0.0, 0.0, lightness);
        }
        let sector = if max == r {
            ((g - b) / chroma).rem_euclid(6.0)
        } else if max == g {
            (b - r) / chroma + 2.0
        } else {
            (r - g) / chroma + 4.0
        };
        let saturation = chroma / (1.0 - (2.0 * lightness - 1.0).abs());
        (sector * 60.0, saturation, lightness)
    }

    fn adjust_lightness(
        color: Color,
        against: Color,
        target: f32,
        minimum: f32,
        max_saturation: f32,
    ) -> Option<Color> {
        let (hue, saturation, lightness) = hsl(color);
        let at = |lightness| hsl_color(hue, saturation.min(max_saturation), lightness);
        if contrast(at(target), against) < minimum {
            return None;
        }
        if contrast(at(lightness), against) >= minimum {
            return Some(at(lightness));
        }

        let (mut failing, mut passing) = (lightness, target);
        for _ in 0..10 {
            let mid = (failing + passing) / 2.0;
            if contrast(at(mid), against) >= minimum {
                passing = mid;
            } else {
                failing = mid;
            }
        }
        Some(at(passing))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Fonts {
    /// Interface font families, the first installed one wins.
    pub ui: Vec<String>,
    /// Families for long reading text: chat prose and notes.
    pub read: Vec<String>,
    /// Monospace families for ids, counts and times.
    pub mono: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Sizes {
    pub text: f32,
    pub text_small: f32,
    pub text_label: f32,
    pub text_title: f32,
    /// Weight of normal text, and its line height as a multiple of the text size.
    pub text_weight: f32,
    pub line_height: f32,
    pub h1: f32,
    pub h2: f32,
    pub h3: f32,
    pub time: f32,
    /// Padding of a text button.
    pub button_pad_x: f32,
    pub button_pad_y: f32,
    /// Side padding of a page's content.
    pub page_pad: f32,
    pub sidebar_width: f32,
    pub bar_height: f32,
    /// Height of the window's top bar: the sidebar header and the tab bar beside it.
    pub top_bar_height: f32,
    /// Side of the logo in the sidebar header.
    pub sidebar_logo: f32,
    /// Text size of the title in the sidebar header.
    pub sidebar_title: f32,
    pub row_height: f32,
    pub project_row_height: f32,
    pub project_list_width: f32,
    pub project_list_text: f32,
    /// Maximum height of the leader takeover dialog's process list.
    pub zone_height: f32,
    pub card_border_width: f32,
    pub card_head_height: f32,
    pub pane_head_height: f32,
    pub leader_context_bar_width: f32,
    pub leader_context_bar_height: f32,
    /// Space on each side of the dividers in the leader status line, and inside the ctx group.
    pub leader_status_gap: f32,
    pub button: f32,
    pub icon: f32,
    pub icon_small: f32,
    pub status_dot: f32,
    pub tint_dot: f32,
    pub canvas_dot: f32,
    pub canvas_step: f32,
    /// Outer gap between cards and the canvas edge.
    pub gap: f32,
    /// Inner padding of cards and rows.
    pub pad: f32,
    pub pad_small: f32,
    /// Small gaps: between a dot and its text, inside pills, around rows.
    pub tiny: f32,
    pub small: f32,
    pub icon_gap: f32,
    /// Width of the accent marker on the selected room.
    pub marker: f32,
    /// Height of a chair's progress bar.
    pub progress: f32,
    /// Extra height above the text size in each chair line.
    pub chair_line_gap: f32,
    /// Minimum height of an occupied chair.
    pub chair_height: f32,
    pub chair_min_width: f32,
    pub chair_folder_chars: usize,
    pub chair_marquee_gap: f32,
    pub chair_tooltip_width: f32,
    /// Width of the Jobs tab's side panel.
    pub jobs_panel_width: f32,
    /// Columns of a Jobs history row; the title takes the rest.
    pub jobs_agent_width: f32,
    pub jobs_model_width: f32,
    pub jobs_duration_width: f32,
    pub jobs_state_width: f32,
    /// The narrowest the Jobs list's text filter gets before it wraps to its own line.
    pub jobs_filter_width: f32,
    /// Height of the one line inside the closed Merge queue card.
    pub top_card_height: f32,
    /// The tallest the Merge queue dropdown grows before it scrolls.
    pub top_menu_max_height: f32,
    /// Columns of a dropdown row: who ran it and its state; the title takes the rest.
    pub top_menu_who_width: f32,
    pub top_menu_state_width: f32,
    /// Width of the sidebar room context menu.
    pub room_menu_width: f32,
    /// Width of the room dialogs (Rename, Delete).
    pub dialog_width: f32,
    /// Initial height of the Delete dialog window.
    pub dialog_height: f32,
    /// Width of the first-screen notice about the previous run's crash.
    pub crash_notice_width: f32,
    /// Height of one event line in the crash notice.
    pub crash_event_height: f32,
    pub plugins_window_width: f32,
    pub plugins_window_height: f32,
    pub plugins_window_min_width: f32,
    pub plugins_window_min_height: f32,
    pub quota_card_height: f32,
    pub quota_card_min_height: f32,
    /// The largest share of the sidebar the quota card can occupy.
    pub quota_max_height_fraction: f32,
    pub memory_card_height: f32,
    /// Minimum space for the account name when credits appear alongside it.
    pub quota_account_width: f32,
    pub quota_text: f32,
    pub quota_line_height: f32,
    /// Space between two accounts in the quota card.
    pub quota_account_gap: f32,
    /// Space between an account name and its first window.
    pub quota_name_gap: f32,
    /// Left margin of the windows under an account name.
    pub quota_window_indent: f32,
    pub quota_bar_min_width: f32,
    pub quota_bar_height: f32,
    pub quota_mark_height: f32,
    pub quota_mark_width: f32,
    pub min_window_width: f32,
    pub min_window_height: f32,
    pub window_width: f32,
    pub window_height: f32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Radii {
    pub card: f32,
    pub pane: f32,
    pub region: f32,
    pub row: f32,
    pub button: f32,
    pub pill: f32,
    pub chair: f32,
    pub logo: f32,
    pub input: f32,
    pub composer: f32,
    /// Dialogs and floating menus.
    pub dialog: f32,
}

/// Alphas of the tinted card look: a three-stop wash, a tinted hairline and a soft glow.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CardStyle {
    pub wash: [f32; 3],
    /// Where the middle wash stop sits, from 0 (top) to 1 (bottom).
    pub wash_middle: f32,
    pub border: f32,
    pub head: f32,
    pub head_border: f32,
    pub glow: f32,
    pub glow_blur: f32,
    pub shadow_blur: f32,
    pub shadow_offset: f32,
    /// The shade under dialogs and menus: CSS `box-shadow` offset and blur radius.
    pub shade_offset: f32,
    pub shade_blur: f32,
    pub pane_wash: [f32; 3],
    pub pane_wash_middle: f32,
    pub pane_border: f32,
    pub pane_head: f32,
    pub pane_glow: f32,
    pub pane_glow_blur: f32,
    pub pane_shadow_blur: f32,
    pub pane_shadow_offset: f32,
}

/// Opacities of dimmed things and of tinted backgrounds.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Opacity {
    /// Names of stopped rooms.
    pub stopped: f32,
    /// Rows of rooms whose folder is gone.
    pub missing: f32,
    pub free_chair: f32,
    /// Background of strong pills (working, merging) and of soft ones (waiting).
    pub pill: f32,
    pub pill_soft: f32,
    /// Unused since the dots went flat; kept so theme files that set it still load.
    pub dot_glow: f32,
    /// Disabled buttons, and disabled menu rows.
    pub disabled: f32,
    pub disabled_menu: f32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Transparency {
    /// See-through window backgrounds, where the desktop supports it. Off by default.
    pub enabled: bool,
    /// Opacity of the window backgrounds when enabled (0.0 to 1.0). Text and cards stay opaque.
    pub opacity: f32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Motion {
    /// Room selection highlight and the room view fading in.
    pub select_ms: u64,
    /// Sidebar opening and closing.
    pub sidebar_ms: u64,
    /// The slide of the tab a top-bar switch activates.
    pub tab_slide_ms: u64,
    /// The custom plugin import form opening and closing.
    pub plugin_import_ms: u64,
    /// Chair lines that do not fit scroll; off, they are cut with an ellipsis.
    pub chair_marquee: bool,
    pub chair_marquee_pause_ms: u64,
    pub chair_marquee_pixels_per_sec: f32,
    /// One pulse of the Merge queue entry under test.
    pub merge_pulse_ms: u64,
    /// The fade of a control's hover background.
    pub beat_ms: u64,
}

/// The Memory tab's graph.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GraphTheme {
    /// Fisheye lens strength: the middle looks bigger than the corners. 0 turns it off.
    pub lens: f32,
    /// How much the graph draws and simulates: light, medium, high, max, or auto (steps down
    /// when frames are slow).
    pub density: Density,
    /// Width in pixels of a continent border on the Map level, at the zoom where the Map
    /// level starts; it grows when zoomed further out so it stays readable.
    pub land_border: f32,
    /// Opacity of a continent fill on the Map level, 0 to 1. Links are drawn under it, so a
    /// firmer fill fades them as they enter a continent.
    pub land_fill_alpha: f32,
    /// Size of a region name on the Map level, as a multiple of its base size.
    pub region_name_size: f32,
    /// How opaque the dark backing behind a region name is, 0 to 1.
    pub region_name_halo: f32,
    /// How opaque a link is when nothing is hovered, 0 to 1.
    pub link_rest_alpha: f32,
    /// How opaque the other links are under a hover, 0 to 1.
    pub link_dim_alpha: f32,
    /// How opaque the links of the hovered note or region are, 0 to 1.
    pub link_lit_alpha: f32,
}

impl Default for GraphTheme {
    fn default() -> Self {
        Self {
            lens: 0.6,
            density: Density::Auto,
            land_border: 3.4,
            land_fill_alpha: 0.072,
            region_name_size: 1.0,
            region_name_halo: 0.85,
            link_rest_alpha: 0.24,
            link_dim_alpha: 0.05,
            link_lit_alpha: 0.95,
        }
    }
}

/// The chair chat's bubbles. Their colours come from `colors`; only sizes and times are set here.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ChatTheme {
    /// Widest a bubble gets, in pixels.
    pub bubble_max_width: f32,
    /// Share of the usable width a bubble may take, above 0 and up to 1.
    pub bubble_fraction: f32,
    /// Height of one line of bubble text, in pixels.
    pub line_height: f32,
    /// Opacity of `colors.accent_2` over `colors.card_base` in the leader's bubble, 0 to 1.
    pub leader_fill_alpha: f32,
    /// A third of one bounce of the thinking particles, in milliseconds.
    pub dot_ms: u64,
}

impl Default for ChatTheme {
    fn default() -> Self {
        Self {
            bubble_max_width: 720.0,
            bubble_fraction: 0.80,
            line_height: 20.0,
            leader_fill_alpha: 0.16,
            dot_ms: 350,
        }
    }
}

impl ChatTheme {
    /// Width of a bubble in a chat `usable_width` pixels wide.
    pub fn bubble_width(&self, usable_width: f32) -> f32 {
        self.bubble_max_width
            .min(self.bubble_fraction * usable_width)
    }
}

impl Theme {
    /// Text colour inside both bubbles.
    pub fn bubble_text(&self) -> Color {
        self.colors.text
    }
}

/// The Memory Finder's reason tag, the small word at the right edge of a row.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FinderTheme {
    /// Text size of the tag in pixels.
    pub tag_size: f32,
    /// Space left and right of the tag text in pixels.
    pub tag_pad: f32,
    /// Corner radius of the tag in pixels.
    pub tag_radius: f32,
    /// Opacity of the tag's background, 0 to 1 (the text stays opaque).
    pub tag_fill_alpha: f32,
    /// Tag colour for each reason, which also tints its background.
    pub title: Color,
    pub alias: Color,
    pub author: Color,
    pub tag: Color,
    pub heading: Color,
    pub link: Color,
    pub text: Color,
}

impl Default for FinderTheme {
    fn default() -> Self {
        Self {
            tag_size: 10.5,
            tag_pad: 5.0,
            tag_radius: 4.0,
            tag_fill_alpha: 0.16,
            title: Color::rgb(0xe8b84a),
            alias: Color::rgb(0xd9955a),
            author: Color::rgb(0xc47fd0),
            tag: Color::rgb(0x6fb7e8),
            heading: Color::rgb(0x62c9a8),
            link: Color::rgb(0x8f9be8),
            text: Color::rgb(0x8d95a5),
        }
    }
}

impl FinderTheme {
    /// The colour of the tag for `reason`.
    pub fn color(&self, reason: crate::state::finder::Reason) -> Color {
        use crate::state::finder::Reason;
        match reason {
            Reason::Title => self.title,
            Reason::Alias => self.alias,
            Reason::Author => self.author,
            Reason::Tag => self.tag,
            Reason::Heading => self.heading,
            Reason::Link => self.link,
            Reason::Text => self.text,
        }
    }
}

/// Debug switches. Every one is off by default and a bad value reads as off, so a typo never
/// rejects the whole theme.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DebugTheme {
    /// Show the draw-performance overlay in the bottom right corner.
    #[serde(deserialize_with = "off_unless_true")]
    pub fps_overlay: bool,
}

fn off_unless_true<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    Ok(matches!(
        toml::Value::deserialize(deserializer)?,
        toml::Value::Boolean(true)
    ))
}

/// The terminal cursor shape in the theme file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CursorShape {
    Block,
    #[default]
    Beam,
    Underline,
}

/// The leader terminal's look. A colour the file leaves out follows the theme's `[colors]` (see
/// [`TerminalTheme::follow`]). Colours are opaque: their alpha is ignored, except for
/// `selection`, which is laid over `background`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TerminalTheme {
    pub background: Color,
    pub foreground: Color,
    pub cursor: Color,
    /// Cursor shape while a program has not asked for one: `beam`, `block` or `underline`.
    pub cursor_shape: CursorShape,
    pub selection: Color,
    /// The 16 ANSI colours: black, red, green, yellow, blue, magenta, cyan, white, then the
    /// bright ones in the same order.
    pub ansi: [Color; 16],
    /// Monospace families, the first installed one wins. Nerd Fonts and CJK fonts installed on
    /// the system are added as fallbacks for icons and wide characters.
    pub font: Vec<String>,
    pub font_size: f32,
    /// Line height as a multiple of `font_size`.
    pub line_height: f32,
}

impl Default for TerminalTheme {
    /// The terminal of the default colours.
    fn default() -> Self {
        let c = Colors::default();
        Self {
            cursor_shape: CursorShape::Beam,
            font: [
                "JetBrainsMonoNL Nerd Font Mono",
                "JetBrainsMono Nerd Font Mono",
                "JetBrains Mono",
                "Cascadia Mono",
                "Noto Sans Mono",
                "DejaVu Sans Mono",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
            font_size: 14.0,
            line_height: 1.3,
            ..Self::colours(&c, c.sidebar)
        }
    }
}

impl TerminalTheme {
    /// The colours `c` gives a terminal drawn on `background`, with no font settings. Every ANSI
    /// colour but black is made lighter or darker until it reads on `background`.
    fn colours(c: &Colors, background: Color) -> Self {
        let light = icon_contrast::is_light(background);
        let read = |color: Color, minimum: f32| {
            icon_contrast::readable_foreground(color.alpha(1.0), background, minimum)
        };
        let mut ansi = [
            if light { c.text } else { c.raised },
            c.bad,
            c.good,
            c.warn,
            c.accent_2,
            Color::rgb(0xb88cc4),
            Color::rgb(0x5cb2a6),
            Color::rgb(0xd6d6d3),
            Color::rgb(0x6b6e75),
            Color::rgb(0xf29a78),
            Color::rgb(0x66d98c),
            Color::rgb(0xedc073),
            c.accent_3,
            Color::rgb(0xcfa8dc),
            Color::rgb(0x85cfc4),
            Color::rgb(0xffffff),
        ];
        for (index, color) in ansi.iter_mut().enumerate().skip(1) {
            // Bright black is the quiet text of most programs: it stays quieter than the rest.
            *color = read(*color, if index == 8 { 3.0 } else { 4.5 });
        }
        Self {
            background,
            foreground: read(c.text, 4.5),
            cursor: read(c.accent_2, 3.0),
            cursor_shape: CursorShape::default(),
            // Faint enough to keep the text on it readable; 77/255 survives the file form.
            selection: c.accent_2.alpha(77.0 / 255.0),
            ansi,
            font: Vec::new(),
            font_size: 0.0,
            line_height: 0.0,
        }
    }

    /// Takes from `c` every colour that `set`, the file's `[terminal]` table, leaves out. The
    /// default surface is `colors.sidebar`.
    fn follow(&mut self, c: &Colors, set: Option<&toml::Table>) {
        let has = |key: &str| set.is_some_and(|table| table.contains_key(key));
        if !has("background") {
            self.background = Color::rgb(c.sidebar.over(c.base.alpha(1.0)));
        }
        let from = Self::colours(c, self.background.alpha(1.0));
        if !has("foreground") {
            self.foreground = from.foreground;
        }
        if !has("cursor") {
            self.cursor = from.cursor;
        }
        if !has("selection") {
            self.selection = from.selection;
        }
        if !has("ansi") {
            self.ansi = from.ansi;
        }
    }
}

impl Color {
    /// `0xRRGGBB` with alpha ignored.
    pub fn rgb_u32(self) -> u32 {
        u32::from_be_bytes([0, self.r, self.g, self.b])
    }

    /// `0xRRGGBB` of this colour laid over an opaque `base`.
    pub fn over(self, base: Color) -> u32 {
        let mix = |top: u8, bottom: u8| {
            (f32::from(top) * self.a + f32::from(bottom) * (1.0 - self.a)).round() as u8
        };
        u32::from_be_bytes([
            0,
            mix(self.r, base.r),
            mix(self.g, base.g),
            mix(self.b, base.b),
        ])
    }
}

/// The built-in hue of each known agent program; the providers take their role colour.
fn default_tints(c: &Colors) -> [(&'static str, Color); 9] {
    [
        ("claude", c.coral),
        ("codex", c.teal),
        ("opencode", c.purple),
        ("copilot", Color::rgb(0xb8708c)),
        ("local", Color::rgb(0x8c8e94)),
        ("agy", c.blue),
        ("gemini", c.blue),
        ("cursor", Color::rgb(0xb09668)),
        ("devin", Color::rgb(0x8496a0)),
    ]
}

impl Default for Theme {
    fn default() -> Self {
        let colors = Colors::default();
        let tints = default_tints(&colors)
            .into_iter()
            .map(|(name, color)| (name.to_owned(), color))
            .collect();
        Self {
            name: "Tokyo Night Storm".into(),
            colors,
            fonts: Fonts::default(),
            sizes: Sizes::default(),
            radii: Radii::default(),
            card: CardStyle::default(),
            opacity: Opacity::default(),
            transparency: Transparency::default(),
            motion: Motion::default(),
            graph: GraphTheme::default(),
            chat: ChatTheme::default(),
            finder: FinderTheme::default(),
            debug: DebugTheme::default(),
            terminal: TerminalTheme::default(),
            tints,
            layout: Layout::default(),
            icon: IconTheme::default(),
            icons: BTreeMap::new(),
            source_path: None,
        }
    }
}

impl Default for Colors {
    fn default() -> Self {
        // Replaced by `derive` below.
        let unset = Color::rgb(0x000000);
        let mut colors = Self {
            base: Color::rgb(0x24283b),
            sidebar: Color::rgb(0x1f2335),
            bar: Color::rgb(0x1f2335),
            raised: Color::rgb(0x292e42),
            hover: Color::rgb(0x343b58),
            text: Color::rgb(0xc0caf5),
            muted: Color::rgb(0xa9b1d6),
            faint: Color::rgb(0x7982a9),
            line: unset,
            line_soft: unset,
            strong: unset,
            quiet: unset,
            wash: unset,
            ink: unset,
            highlight: unset,
            scrim: unset,
            button_text: unset,
            blue: Color::rgb(0x7aa2f7),
            cyan: Color::rgb(0x7dcfff),
            purple: Color::rgb(0xbb9af7),
            coral: Color::rgb(0xff9e64),
            teal: Color::rgb(0x73daca),
            pink: Color::rgb(0xde8cdb),
            accent: Color::rgb(0x3446f0),
            accent_2: Color::rgb(0x7d89f7),
            accent_3: Color::rgb(0xc3caff),
            good: Color::rgb(0x9ece6a),
            bad: Color::rgb(0xf7768e),
            warn: Color::rgb(0xe0af68),
            crash: Color::rgb(0xf7768e),
            quota_yellow: Color::rgb(0xe0af68),
            quota_orange: Color::rgb(0xff9e64),
            quota_red: Color::rgb(0xf7768e),
            leader_status_red: Color::rgb(0xf7768e),
            diff_added: Color::rgb(0x9ece6a),
            diff_removed: Color::rgb(0xf7768e),
            card_base: Color::rgb(0x1f2335),
            canvas_dot: Color::rgba(0xc0caf5, 0.055),
            region: Color::rgba(0x24283b, 0.35),
            shadow: Color::rgba(0x000000, 0.30),
            neutral: Color::rgb(0x9698a0),
            folders: FOLDER_COLORS
                .iter()
                .map(|&(name, hex)| (name.to_owned(), Color::rgb(hex)))
                .collect(),
        };
        colors.derive(None);
        colors
    }
}

impl Default for Fonts {
    fn default() -> Self {
        let names = |list: &[&str]| list.iter().map(|name| (*name).to_owned()).collect();
        Self {
            ui: names(&[
                "Inter",
                // Bundled with the app (see `main::add_fonts`).
                "Inter Tight",
                "Segoe UI",
                "system-ui",
                "Noto Sans",
                "Liberation Sans",
                "DejaVu Sans",
            ]),
            read: names(&["system-ui", "Noto Sans", "Liberation Sans", "DejaVu Sans"]),
            mono: names(&[
                "JetBrainsMono Nerd Font Mono",
                "SFMono-Regular",
                "Consolas",
                "Liberation Mono",
                "JetBrains Mono",
                "Noto Sans Mono",
                "DejaVu Sans Mono",
            ]),
        }
    }
}

impl Default for Sizes {
    fn default() -> Self {
        // The quota card keeps its own size until its redesign.
        let quota_text = 13.5;
        Self {
            text: 14.0,
            text_small: 12.0,
            text_label: 14.0,
            text_title: 15.0,
            text_weight: 450.0,
            line_height: 1.42,
            h1: 24.0,
            h2: 17.0,
            h3: 15.0,
            time: 11.0,
            button_pad_x: 9.0,
            button_pad_y: 6.0,
            page_pad: 21.0,
            sidebar_width: 244.0,
            bar_height: 40.0,
            top_bar_height: 51.0,
            sidebar_logo: 25.0,
            sidebar_title: 19.0,
            row_height: 30.0,
            project_row_height: 36.0,
            project_list_width: 440.0,
            project_list_text: 14.0,
            zone_height: 128.0,
            card_border_width: 1.0,
            card_head_height: 28.0,
            pane_head_height: 48.0,
            leader_context_bar_width: 72.0,
            leader_context_bar_height: 5.0,
            leader_status_gap: 14.0,
            button: 24.0,
            icon: 16.0,
            icon_small: 12.0,
            status_dot: 6.0,
            tint_dot: 7.0,
            canvas_dot: 1.2,
            canvas_step: 18.0,
            gap: 14.0,
            pad: 12.0,
            pad_small: 8.0,
            tiny: 2.0,
            small: 4.0,
            icon_gap: 6.0,
            marker: 3.0,
            progress: 2.0,
            chair_line_gap: 3.0,
            chair_height: 44.0,
            chair_min_width: 174.0,
            chair_folder_chars: 36,
            chair_marquee_gap: 28.0,
            chair_tooltip_width: 440.0,
            jobs_panel_width: 460.0,
            jobs_agent_width: 96.0,
            jobs_model_width: 150.0,
            jobs_duration_width: 64.0,
            jobs_state_width: 120.0,
            jobs_filter_width: 160.0,
            top_card_height: 24.0,
            top_menu_max_height: 360.0,
            top_menu_who_width: 170.0,
            top_menu_state_width: 72.0,
            room_menu_width: 128.0,
            dialog_width: 460.0,
            dialog_height: 620.0,
            crash_notice_width: 560.0,
            crash_event_height: 18.0,
            plugins_window_width: 760.0,
            plugins_window_height: 620.0,
            plugins_window_min_width: 520.0,
            plugins_window_min_height: 440.0,
            quota_card_height: 336.0,
            quota_card_min_height: 112.0,
            quota_max_height_fraction: 0.55,
            memory_card_height: 193.0,
            quota_account_width: 64.0,
            quota_text,
            quota_line_height: quota_text + 4.0,
            quota_account_gap: 16.0,
            quota_name_gap: 6.0,
            quota_window_indent: 8.0,
            quota_bar_min_width: 24.0,
            quota_bar_height: 4.0,
            quota_mark_height: 7.0,
            quota_mark_width: 2.0,
            min_window_width: 1100.0,
            min_window_height: 640.0,
            window_width: 1440.0,
            window_height: 900.0,
        }
    }
}

impl Sizes {
    /// The mockup's `clamp(244px, 18.6vw, 335px)`: `sidebar_width` is the floor, and a
    /// configured width above the cap keeps the sidebar fixed at it.
    pub fn sidebar_width_at(&self, window_width: f32) -> f32 {
        (window_width * 0.186).clamp(self.sidebar_width, self.sidebar_width.max(335.0))
    }

    pub fn card_strip_height(&self) -> f32 {
        self.card_head_height + 2.0 * self.card_border_width
    }

    /// The closed Merge queue card: one line and its border.
    pub fn top_strip_height(&self) -> f32 {
        self.top_card_height + 2.0 * self.card_border_width
    }

    pub fn card_body_pad_y(&self) -> f32 {
        self.pad_small * 0.5
    }

    pub fn card_height_with_body(&self, content_height: f32) -> f32 {
        self.card_strip_height() + 2.0 * self.card_body_pad_y() + content_height
    }

    pub fn chair_line_height(&self) -> f32 {
        (self.text_label.max(self.text_small).max(self.tint_dot) + self.chair_line_gap).ceil()
    }

    pub fn free_chair_height(&self) -> f32 {
        self.chair_line_height() + 2.0 * (self.tiny + self.card_border_width)
    }

    pub fn busy_chair_height(&self) -> f32 {
        self.chair_height
            .max(self.free_chair_height() + self.chair_line_height() + self.progress)
            + self.chair_line_height()
    }

    pub fn chair_tiles_height(&self, tile_count: usize, row_height: f32) -> f32 {
        // The card width is resolved during layout. Reserve one row per tile,
        // up to four rows, and let the body scroll for larger rooms.
        let rows = tile_count.clamp(1, 4);
        rows as f32 * row_height + (rows - 1) as f32 * self.icon_gap
    }
}

impl Default for Radii {
    fn default() -> Self {
        Self {
            // The mockup's Orbit `--r` is 17: buttons and rows are 0.72 of it, inputs 0.78, the
            // composer 4 more and dialogs 3 more.
            card: 17.0,
            pane: 17.0,
            region: 17.0,
            row: 12.24,
            button: 12.24,
            pill: 17.0,
            chair: 22.0,
            logo: 5.0,
            input: 13.26,
            composer: 21.0,
            dialog: 20.0,
        }
    }
}

impl Default for CardStyle {
    fn default() -> Self {
        Self {
            wash: [0.10, 0.04, 0.025],
            wash_middle: 0.55,
            border: 0.24,
            head: 0.08,
            head_border: 0.16,
            glow: 0.15,
            glow_blur: 22.0,
            shadow_blur: 24.0,
            shadow_offset: 8.0,
            shade_offset: 12.0,
            shade_blur: 36.0,
            pane_wash: [0.13, 0.06, 0.03],
            pane_wash_middle: 0.45,
            pane_border: 0.30,
            pane_head: 0.16,
            pane_glow: 0.16,
            pane_glow_blur: 24.0,
            pane_shadow_blur: 30.0,
            pane_shadow_offset: 10.0,
        }
    }
}

impl Default for Opacity {
    fn default() -> Self {
        Self {
            stopped: 0.75,
            missing: 0.6,
            free_chair: 0.5,
            pill: 0.24,
            pill_soft: 0.13,
            dot_glow: 0.55,
            disabled: 0.65,
            disabled_menu: 0.5,
        }
    }
}

impl Default for Transparency {
    fn default() -> Self {
        Self {
            enabled: false,
            opacity: 0.88,
        }
    }
}

impl Default for Motion {
    fn default() -> Self {
        Self {
            select_ms: 160,
            sidebar_ms: 180,
            tab_slide_ms: 390,
            plugin_import_ms: 160,
            chair_marquee: true,
            chair_marquee_pause_ms: 700,
            chair_marquee_pixels_per_sec: 38.0,
            merge_pulse_ms: 1600,
            beat_ms: 180,
        }
    }
}

impl Theme {
    /// The theme in `text`, or one line on why not (see [`Problem`]).
    pub fn parse(text: &str) -> Result<Self, String> {
        Self::read_text(text).map_err(|problem| problem.to_string())
    }

    /// The theme in `text`, or where and why it is refused. The problem names no file and no
    /// fallback; the caller adds them.
    pub fn read_text(text: &str) -> Result<Self, Box<Problem>> {
        let mut theme: Self =
            toml::from_str(text).map_err(|error| Box::new(Problem::from_toml(text, &error)))?;
        // Cards roomia no longer has (the Plan card, issue 108) are left out, so an older file
        // that lists them still loads.
        theme
            .layout
            .top_cards
            .retain(|name| !RETIRED_TOP_CARDS.contains(&name.as_str()));
        theme
            .check()
            .map_err(|message| Box::new(Problem::from_check(text, message)))?;
        let file: toml::Table =
            toml::from_str(text).map_err(|error| Box::new(Problem::from_toml(text, &error)))?;
        theme
            .colors
            .derive(file.get("colors").and_then(toml::Value::as_table));
        theme.terminal.follow(
            &theme.colors,
            file.get("terminal").and_then(toml::Value::as_table),
        );
        // A [tints] table adds to or changes the default hues; it does not drop the others. A hue
        // it leaves out follows the file's [colors].
        let set = file.get("tints").and_then(toml::Value::as_table);
        for (program, color) in default_tints(&theme.colors) {
            if !set.is_some_and(|table| table.contains_key(program)) {
                theme.tints.insert(program.to_owned(), color);
            }
        }
        // Names are matched without case, so keep them in one case.
        theme.icons = std::mem::take(&mut theme.icons)
            .into_iter()
            .map(|(agent, style)| (agent.to_ascii_lowercase(), style))
            .collect();
        Ok(theme)
    }

    pub fn to_toml(&self) -> String {
        let text = toml::to_string_pretty(self).expect("the theme always serializes");
        let IconColors { bg, mark, accent } = self.icon_colors();
        text.replacen(
            "\n[icon]\n",
            &format!(
                "\n[icon]\n# Effective colours: bg = {bg}, mark = {mark}, accent = {accent}\n"
            ),
            1,
        )
    }

    fn check(&self) -> Result<(), String> {
        let t = &self.transparency;
        if !(0.0..=1.0).contains(&t.opacity) {
            return Err(format!(
                "transparency.opacity must be between 0 and 1, not {}",
                t.opacity
            ));
        }
        if !(0.0..=1.0).contains(&self.graph.lens) {
            return Err(format!(
                "graph.lens must be between 0 and 1, not {}",
                self.graph.lens
            ));
        }
        let g = &self.graph;
        if !(0.5..=24.0).contains(&g.land_border) {
            return Err(format!(
                "graph.land_border must be between 0.5 and 24, not {}",
                g.land_border
            ));
        }
        if !(0.0..=1.0).contains(&g.land_fill_alpha) {
            return Err(format!(
                "graph.land_fill_alpha must be between 0 and 1, not {}",
                g.land_fill_alpha
            ));
        }
        if !(0.5..=4.0).contains(&g.region_name_size) {
            return Err(format!(
                "graph.region_name_size must be between 0.5 and 4, not {}",
                g.region_name_size
            ));
        }
        if !(0.0..=1.0).contains(&g.region_name_halo) {
            return Err(format!(
                "graph.region_name_halo must be between 0 and 1, not {}",
                g.region_name_halo
            ));
        }
        for (name, value) in [
            ("link_rest_alpha", g.link_rest_alpha),
            ("link_dim_alpha", g.link_dim_alpha),
            ("link_lit_alpha", g.link_lit_alpha),
        ] {
            if !(0.0..=1.0).contains(&value) {
                return Err(format!("graph.{name} must be between 0 and 1, not {value}"));
            }
        }
        let chat = &self.chat;
        for (name, value) in [
            ("bubble_max_width", chat.bubble_max_width),
            ("line_height", chat.line_height),
        ] {
            if !value.is_finite() || value <= 0.0 {
                return Err(format!("chat.{name} must be positive, not {value}"));
            }
        }
        if !(chat.bubble_fraction > 0.0 && chat.bubble_fraction <= 1.0) {
            return Err(format!(
                "chat.bubble_fraction must be above 0 and at most 1, not {}",
                chat.bubble_fraction
            ));
        }
        if !(0.0..=1.0).contains(&chat.leader_fill_alpha) {
            return Err(format!(
                "chat.leader_fill_alpha must be between 0 and 1, not {}",
                chat.leader_fill_alpha
            ));
        }
        if chat.dot_ms == 0 {
            return Err("chat.dot_ms must be positive".into());
        }
        let fd = &self.finder;
        for (name, value) in [
            ("tag_size", fd.tag_size),
            ("tag_pad", fd.tag_pad),
            ("tag_radius", fd.tag_radius),
        ] {
            if !value.is_finite() || value <= 0.0 {
                return Err(format!("finder.{name} must be positive, not {value}"));
            }
        }
        if !(0.0..=1.0).contains(&fd.tag_fill_alpha) {
            return Err(format!(
                "finder.tag_fill_alpha must be between 0 and 1, not {}",
                fd.tag_fill_alpha
            ));
        }
        let s = &self.sizes;
        for (name, value) in [
            ("text", s.text),
            ("text_small", s.text_small),
            ("text_label", s.text_label),
            ("text_title", s.text_title),
            ("text_weight", s.text_weight),
            ("line_height", s.line_height),
            ("h1", s.h1),
            ("h2", s.h2),
            ("h3", s.h3),
            ("time", s.time),
            ("row_height", s.row_height),
            ("project_row_height", s.project_row_height),
            ("project_list_width", s.project_list_width),
            ("project_list_text", s.project_list_text),
            ("bar_height", s.bar_height),
            ("top_bar_height", s.top_bar_height),
            ("sidebar_logo", s.sidebar_logo),
            ("sidebar_title", s.sidebar_title),
            ("canvas_step", s.canvas_step),
            ("leader_context_bar_width", s.leader_context_bar_width),
            ("leader_context_bar_height", s.leader_context_bar_height),
            ("leader_status_gap", s.leader_status_gap),
            ("chair_marquee_gap", s.chair_marquee_gap),
            ("chair_tooltip_width", s.chair_tooltip_width),
            ("jobs_panel_width", s.jobs_panel_width),
            ("jobs_agent_width", s.jobs_agent_width),
            ("jobs_model_width", s.jobs_model_width),
            ("jobs_duration_width", s.jobs_duration_width),
            ("jobs_state_width", s.jobs_state_width),
            ("jobs_filter_width", s.jobs_filter_width),
            ("top_card_height", s.top_card_height),
            ("top_menu_max_height", s.top_menu_max_height),
            ("top_menu_who_width", s.top_menu_who_width),
            ("top_menu_state_width", s.top_menu_state_width),
            ("room_menu_width", s.room_menu_width),
            ("dialog_width", s.dialog_width),
            ("dialog_height", s.dialog_height),
            ("crash_notice_width", s.crash_notice_width),
            ("crash_event_height", s.crash_event_height),
        ] {
            if !(value.is_finite() && value > 0.0) {
                return Err(format!("sizes.{name} must be a positive number"));
            }
        }
        if !(s.chair_line_gap.is_finite() && s.chair_line_gap >= 0.0) {
            return Err("sizes.chair_line_gap must be a nonnegative number".into());
        }
        if s.chair_folder_chars == 0 {
            return Err("sizes.chair_folder_chars must be positive".into());
        }
        if self.motion.merge_pulse_ms == 0 {
            return Err("motion.merge_pulse_ms must be positive".into());
        }
        let speed = self.motion.chair_marquee_pixels_per_sec;
        if !(speed.is_finite() && speed > 0.0) {
            return Err("motion.chair_marquee_pixels_per_sec must be a positive number".into());
        }
        let fonts = &self.fonts;
        if fonts.ui.is_empty() || fonts.read.is_empty() || fonts.mono.is_empty() {
            return Err("fonts.ui, fonts.read and fonts.mono need at least one family".into());
        }
        let layout = &self.layout;
        names_from(&layout.tabs, &TAB_NAMES, "layout.tabs")?;
        if layout.tabs.is_empty() {
            return Err("layout.tabs needs at least one tab".into());
        }
        names_from(&layout.top_cards, &TOP_CARD_NAMES, "layout.top_cards")?;
        let term = &self.terminal;
        if term.font.is_empty() {
            return Err("terminal.font needs at least one family".into());
        }
        if !(term.font_size.is_finite() && (4.0..=72.0).contains(&term.font_size)) {
            return Err("terminal.font_size must be between 4 and 72".into());
        }
        if !(term.line_height.is_finite() && (0.8..=3.0).contains(&term.line_height)) {
            return Err("terminal.line_height must be between 0.8 and 3".into());
        }
        Ok(())
    }

    /// The app icon's colours, corrected for contrast against an opaque background.
    pub fn icon_colors(&self) -> IconColors {
        icon_contrast::correct(IconColors {
            bg: self.icon.bg.unwrap_or(self.colors.accent),
            mark: self.icon.mark.unwrap_or(self.colors.accent_3),
            accent: self.icon.accent.unwrap_or(self.colors.accent_2),
        })
    }

    /// The icon style `[icons]` gives an agent: by its account name first, then by its program.
    /// `None` leaves the choice to `state::agent_icon`.
    pub fn icon_style(&self, account: &str, program: &str) -> Option<IconStyle> {
        [account, program]
            .into_iter()
            .find_map(|name| self.icons.get(&name.to_ascii_lowercase()).copied())
    }

    /// The room tabs to show, in order.
    pub fn tabs(&self) -> impl Iterator<Item = &str> {
        self.layout.tabs.iter().map(String::as_str)
    }

    /// Hue for an agent program, `neutral` when the theme has none.
    pub fn tint(&self, program: &str) -> Color {
        self.tints
            .get(program)
            .copied()
            .unwrap_or(self.colors.neutral)
    }

    /// A window background colour, made see-through only when transparency is on.
    pub fn backdrop(&self, color: Color) -> Color {
        if self.transparency.enabled {
            color.fade(self.transparency.opacity)
        } else {
            color
        }
    }

    /// Text colours below their contrast target on the background they are drawn on:
    /// `(foreground key, background key, ratio, target)`. Warnings only; the theme still loads.
    pub fn low_contrast(&self) -> Vec<(&'static str, &'static str, f32, f32)> {
        let c = &self.colors;
        let t = &self.terminal;
        [
            ("colors.text", c.text, "colors.base", c.base, 4.5),
            ("colors.text", c.text, "colors.sidebar", c.sidebar, 4.5),
            ("colors.muted", c.muted, "colors.base", c.base, 3.0),
            ("colors.faint", c.faint, "colors.base", c.base, 3.0),
            (
                "terminal.foreground",
                t.foreground,
                "terminal.background",
                t.background,
                4.5,
            ),
        ]
        .into_iter()
        .filter_map(|(front, color, back, under, target)| {
            let ratio = icon_contrast::contrast(color, under);
            (ratio < target).then_some((front, back, ratio, target))
        })
        .collect()
    }
}

/// Each of `list` must be one of `known`, at most once.
fn names_from(list: &[String], known: &[&str], key: &str) -> Result<(), String> {
    for (index, name) in list.iter().enumerate() {
        if !known.contains(&name.as_str()) {
            return Err(format!(
                "{key}: {name:?} is not one of {}",
                known.join(", ")
            ));
        }
        if list[..index].contains(name) {
            return Err(format!("{key}: {name:?} is listed twice"));
        }
    }
    Ok(())
}

/// Why a theme file is not used: where, which key, what is wrong, and what roomia did instead.
#[derive(Clone, Debug, PartialEq)]
pub struct Problem {
    pub file: Option<PathBuf>,
    /// 1-based, from the TOML parser, or the key's line for a refused value.
    pub line: Option<usize>,
    pub column: Option<usize>,
    /// The dotted key, such as `colors.accent`, when it is known.
    pub key: Option<String>,
    pub message: String,
    /// The nearest known field for an unknown one.
    pub hint: Option<String>,
    /// What roomia did instead; `None` where nothing was applied (`--check`).
    pub fallback: Option<Fallback>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Fallback {
    /// At start: the built-in Tokyo Night Storm.
    BuiltIn,
    /// At start, for a selected or `--theme` file: the default theme file.
    DefaultFile(PathBuf),
    /// On a reload or a switch: the theme in use stays.
    Kept,
}

impl fmt::Display for Fallback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BuiltIn => f.write_str("using the built-in Tokyo Night Storm"),
            Self::DefaultFile(path) => write!(f, "using {}", path.display()),
            Self::Kept => f.write_str("the active theme stays"),
        }
    }
}

impl fmt::Display for Problem {
    /// One line, so it fits the tab bar: `theme.toml: line 3: colors.accent: ...`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(file) = &self.file {
            write!(f, "{}: ", file.display())?;
        }
        if let Some(line) = self.line {
            write!(f, "line {line}: ")?;
        }
        if let Some(key) = self.key.as_ref().filter(|key| !self.message.contains(*key)) {
            write!(f, "{key}: ")?;
        }
        f.write_str(&self.message)?;
        if let Some(hint) = &self.hint {
            write!(f, " (did you mean `{hint}`?)")?;
        }
        Ok(())
    }
}

impl Problem {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            file: None,
            line: None,
            column: None,
            key: None,
            message: message.into(),
            hint: None,
            fallback: None,
        }
    }

    pub fn in_file(mut self, path: &Path) -> Self {
        self.file = Some(path.to_owned());
        self
    }

    pub fn with(mut self, fallback: Fallback) -> Self {
        self.fallback = Some(fallback);
        self
    }

    /// For the Settings window and the tab bar: what roomia did, then why.
    pub fn notice(&self) -> String {
        match &self.fallback {
            Some(fallback) => format!("Not applied, {fallback}: {self}"),
            None => format!("Not applied: {self}"),
        }
    }

    /// A parse error, keeping the line and column toml found.
    fn from_toml(text: &str, error: &toml::de::Error) -> Self {
        let mut problem = Self::new(error.message().lines().next().unwrap_or_default());
        if let Some(span) = error.span() {
            let before = &text[..floor_char_boundary(text, span.start)];
            problem.line = Some(before.matches('\n').count() + 1);
            problem.column = Some(before.rsplit('\n').next().unwrap_or("").chars().count() + 1);
            problem.key = key_at(text, before.len());
        }
        if let Some((unknown, known)) = unknown_field(&problem.message)
            && let Some(near) = nearest(&unknown, &known)
        {
            // The list of every field is long; the suggestion says enough.
            problem.message = format!("unknown field `{unknown}`");
            problem.hint = Some(near.to_owned());
        }
        problem
    }

    /// A value `Theme::check` refused. Its messages start with the key, which gives the line.
    fn from_check(text: &str, message: String) -> Self {
        let key = message
            .split([' ', ':'])
            .next()
            .filter(|key| key.contains('.'))
            .map(str::to_owned);
        let mut problem = Self::new(message);
        problem.line = key.as_deref().and_then(|key| key_line(text, key));
        problem.key = key;
        problem
    }

    /// Adds the default file's own failure while falling back to it.
    fn also(&mut self, other: &Problem) {
        if let Some(hint) = self.hint.take() {
            self.message = format!("{} (did you mean `{hint}`?)", self.message);
        }
        self.message = format!("{}; {other}", self.message);
    }

    /// `--check` output: `path:line:column: key: message`, then the suggestion.
    fn report(&self) -> String {
        let mut place = self
            .file
            .as_ref()
            .map_or_else(String::new, |file| file.display().to_string());
        for number in [self.line, self.column].into_iter().flatten() {
            place.push_str(&format!(":{number}"));
        }
        let key = self.key.as_deref().unwrap_or("(file)");
        let mut text = format!("{place}: error: {key}: {}", self.message);
        if let Some(hint) = &self.hint {
            text.push_str(&format!("\n  did you mean `{hint}`?"));
        }
        text
    }
}

fn floor_char_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

/// The table a line of a TOML file is in, when the line is not itself a header.
fn table_header(line: &str) -> Option<String> {
    let line = line.trim_start();
    let inner = line.strip_prefix('[')?;
    let inner = inner.strip_prefix('[').unwrap_or(inner);
    let end = inner.find(']')?;
    Some(unquote_key(&inner[..end]))
}

fn unquote_key(key: &str) -> String {
    key.split('.')
        .map(|part| part.trim().trim_matches(['"', '\'']))
        .collect::<Vec<_>>()
        .join(".")
}

/// The dotted key at byte `offset`: the header of the table it is in plus the key on its line.
fn key_at(text: &str, offset: usize) -> Option<String> {
    let start = text[..offset].rfind('\n').map_or(0, |at| at + 1);
    let line = text[start..].lines().next().unwrap_or("");
    if let Some(header) = table_header(line) {
        return Some(header);
    }
    let (key, _) = line.split_once('=')?;
    let key = unquote_key(key);
    let table = text[..start].lines().rev().find_map(table_header);
    Some(match table {
        Some(table) => format!("{table}.{key}"),
        None => key,
    })
}

/// The 1-based line that sets the dotted `key`, if the file sets it.
fn key_line(text: &str, key: &str) -> Option<usize> {
    let mut table = String::new();
    for (index, line) in text.lines().enumerate() {
        if let Some(header) = table_header(line) {
            table = header;
            continue;
        }
        let Some((name, _)) = line.split_once('=') else {
            continue;
        };
        let name = unquote_key(name);
        let full = if table.is_empty() {
            name
        } else {
            format!("{table}.{name}")
        };
        if full == key {
            return Some(index + 1);
        }
    }
    None
}

/// Serde's `unknown field `x`, expected one of `a`, `b`` as the field and the known names.
fn unknown_field(message: &str) -> Option<(String, Vec<String>)> {
    if !message.starts_with("unknown field `") {
        return None;
    }
    let mut quoted = message.split('`').skip(1).step_by(2).map(str::to_owned);
    let unknown = quoted.next()?;
    Some((unknown, quoted.collect()))
}

/// The known name nearest to `unknown`, when it is close: at most one edit per three letters.
fn nearest<'a>(unknown: &str, known: &'a [String]) -> Option<&'a str> {
    let limit = (unknown.chars().count() / 3).max(1);
    known
        .iter()
        .map(|name| (edit_distance(unknown, name), name.as_str()))
        .filter(|&(distance, _)| distance <= limit)
        .min_by_key(|&(distance, _)| distance)
        .map(|(_, name)| name)
}

/// Edits (insert, delete, change, or swap two neighbours) from `a` to `b`.
fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut rows = vec![vec![0; b.len() + 1]; a.len() + 1];
    for (i, row) in rows.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in rows[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut best = (rows[i - 1][j] + 1)
                .min(rows[i][j - 1] + 1)
                .min(rows[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(rows[i - 2][j - 2] + 1);
            }
            rows[i][j] = best;
        }
    }
    rows[a.len()][b.len()]
}

/// `roomia-app --check FILE`: `Ok` with a summary and contrast warnings when the theme loads,
/// `Err` with where and why when it does not. Warnings never make it fail.
pub fn check_file(path: &Path) -> Result<Vec<String>, String> {
    let text = fs::read_to_string(path)
        .map_err(|error| Problem::new(error.to_string()).in_file(path).report())?;
    let theme = Theme::read_text(&text).map_err(|problem| problem.in_file(path).report())?;
    let mut lines = vec![format!("{}: ok, theme {:?}", path.display(), theme.name)];
    for (front, back, ratio, target) in theme.low_contrast() {
        let place = match key_line(&text, front) {
            Some(line) => format!("{}:{line}", path.display()),
            None => path.display().to_string(),
        };
        lines.push(format!(
            "{place}: warning: {front} on {back}: contrast {ratio:.2}:1, below {target}:1"
        ));
    }
    Ok(lines)
}

/// `name` in the roomia config folder (`$XDG_CONFIG_HOME/roomia`, default `~/.config/roomia`).
pub fn config_file(name: &str) -> Option<PathBuf> {
    let config = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
    Some(config.join("roomia").join(name))
}

/// The default theme file in the roomia config folder.
pub fn default_path() -> Option<PathBuf> {
    config_file("theme.toml")
}

/// What the theme file held at the last check.
#[derive(Clone, Debug, PartialEq)]
pub enum Loaded {
    /// No file: the Tokyo Night Storm defaults.
    Default,
    File(Box<Theme>),
    /// The file could not be read or parsed.
    Error(Problem),
    /// The selected theme failed; this is the default file's theme or the built-in one.
    Fallback(Box<Theme>, Problem),
}

impl Loaded {
    /// The theme to apply, if any, and why the file was not used. With `fall_back` (at start,
    /// or while the app already runs on a fallback) a failed file gives the default file's
    /// theme or the built-in one; without it nothing is applied and the active theme stays.
    /// The problem says which.
    pub fn settle(self, fall_back: bool) -> (Option<Theme>, Option<Problem>) {
        match self {
            Self::Default => (Some(Theme::default()), None),
            Self::File(theme) => (Some(*theme), None),
            Self::Error(problem) if fall_back => (
                Some(Theme::default()),
                Some(problem.with(Fallback::BuiltIn)),
            ),
            Self::Fallback(theme, problem) if fall_back => {
                let fallback = theme
                    .source_path
                    .clone()
                    .map_or(Fallback::BuiltIn, Fallback::DefaultFile);
                (Some(*theme), Some(problem.with(fallback)))
            }
            Self::Error(problem) | Self::Fallback(_, problem) => {
                (None, Some(problem.with(Fallback::Kept)))
            }
        }
    }
}

/// The theme file and its watcher (see [`FileWatch`]). Polled from a background task.
#[derive(Debug)]
pub struct ThemeSource {
    default: FileWatch,
    flag: Option<PathBuf>,
    watch: FileWatch,
    fell_back: bool,
}

impl ThemeSource {
    pub fn new(default: Option<PathBuf>, flag: Option<PathBuf>) -> Self {
        Self {
            watch: FileWatch::new(flag.clone().or_else(|| default.clone())),
            default: FileWatch::new(default),
            flag,
            fell_back: false,
        }
    }

    /// The file Appearance edits, even while its contents cannot be applied.
    pub fn path(&self) -> Option<&Path> {
        self.watch.path()
    }

    pub fn overridden(&self) -> bool {
        self.flag.is_some()
    }

    /// Reload when the selection or its file changes, and follow the default during fallback.
    pub fn poll(&mut self, choice: &str, force: bool) -> Option<Loaded> {
        let path = self.flag.clone().or_else(|| {
            self.default.path().map(|default| {
                if is_theme_file_name(choice) {
                    default.with_file_name("themes").join(choice)
                } else {
                    default.to_owned()
                }
            })
        });
        let alternate = path.as_deref() != self.default.path();
        if path.as_deref() != self.watch.path() {
            self.watch = FileWatch::new(path);
        }
        let changed = self.watch.changed();
        let default_changed = alternate && self.default.changed();
        if !(force || changed || self.fell_back && default_changed) {
            return None;
        }
        let loaded = self.watch.path().map_or(Loaded::Default, Loaded::read);
        self.fell_back = alternate && !matches!(loaded, Loaded::File(_));
        if !self.fell_back {
            return Some(loaded);
        }
        // A selected file that is missing is an error, unlike an empty themes folder.
        let mut problem = match loaded {
            Loaded::Error(problem) => problem,
            _ => Problem::new("file does not exist").in_file(self.watch.path()?),
        };
        let theme = match self.default.path().map_or(Loaded::Default, Loaded::read) {
            Loaded::File(theme) => *theme,
            Loaded::Error(default_problem) => {
                problem.also(&default_problem);
                Theme::default()
            }
            _ => Theme::default(),
        };
        Some(Loaded::Fallback(Box::new(theme), problem))
    }
}

impl Loaded {
    /// The theme file at `path`: defaults only when it does not exist; any other read error
    /// (permissions, not UTF-8) is an error, so the current theme stays.
    pub fn read(path: &Path) -> Self {
        match fs::read_to_string(path) {
            Ok(text) => match Theme::read_text(&text) {
                Ok(mut theme) => {
                    theme.source_path = Some(path.to_owned());
                    Loaded::File(Box::new(theme))
                }
                Err(problem) => Loaded::Error(problem.in_file(path)),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Loaded::Default,
            Err(error) => Loaded::Error(Problem::new(error.to_string()).in_file(path)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chair_tiles_height_reserves_wrapped_rows_and_gaps_up_to_four() {
        let sizes = Sizes::default();
        let free = sizes.free_chair_height();
        let busy = sizes.busy_chair_height();

        assert_eq!(sizes.chair_tiles_height(0, free), free);
        assert_eq!(sizes.chair_tiles_height(1, free), free);
        assert_eq!(
            sizes.chair_tiles_height(2, free),
            2.0 * free + sizes.icon_gap
        );
        let four_rows = 4.0 * busy + 3.0 * sizes.icon_gap;
        assert_eq!(sizes.chair_tiles_height(4, busy), four_rows);
        assert_eq!(sizes.chair_tiles_height(5, busy), four_rows);
    }

    #[test]
    fn parses_colour_forms() {
        assert_eq!(Color::parse("#121315").unwrap(), Color::rgb(0x121315));
        assert_eq!(Color::parse("#fff").unwrap(), Color::rgb(0xffffff));
        let c = Color::parse("#f3f3f11a").unwrap();
        assert_eq!((c.r, c.g, c.b), (0xf3, 0xf3, 0xf1));
        assert!((c.a - 0x1a as f32 / 255.0).abs() < 1e-6);
        assert_eq!(
            Color::parse("rgba(243, 243, 241, 0.10)").unwrap(),
            Color::rgba(0xf3f3f1, 0.10)
        );
        assert_eq!(Color::parse("rgb(1,2,3)").unwrap(), Color::rgb(0x010203));
        for bad in [
            "",
            "#12",
            "#12345g",
            "rgba(1,2,3)",
            "rgb(256,0,0)",
            "rgba(1,2,3,2)",
            "red",
        ] {
            assert!(Color::parse(bad).is_err(), "{bad} should be refused");
        }
    }

    #[test]
    fn default_theme_round_trips_through_its_file_form() {
        let theme = Theme::default();
        let text = theme.to_toml();
        assert!(text.contains("[icon]\n# Effective colours: bg = #3446f0"));
        let back = Theme::parse(&text).unwrap();
        // Alphas go through two hex digits, so compare colours at that precision.
        assert_eq!(back.name, "Tokyo Night Storm");
        assert_eq!(back.colors.base, theme.colors.base);
        assert!((back.colors.line.a - theme.colors.line.a).abs() < 0.5 / 255.0);
        assert_eq!(back.sizes, theme.sizes);
        assert_eq!(back.fonts, theme.fonts);
        assert_eq!(back.tints.len(), theme.tints.len());
        assert_eq!(back.terminal, theme.terminal);
        assert_eq!(back.layout, theme.layout);
        assert_eq!(back.icon, theme.icon);
        assert_eq!(back.icon_colors(), theme.icon_colors());
        assert_eq!(back.icons, theme.icons);
        assert_eq!(back.colors.folders, theme.colors.folders);
        assert!(!back.transparency.enabled);
    }

    #[test]
    fn a_partial_file_keeps_tokyo_night_storm_defaults() {
        let theme = Theme::parse(
            "name = \"V5\"\n[colors]\naccent = \"#ff0000\"\n[transparency]\nenabled = true\n[tints]\nclaude = \"#010203\"\n",
        )
        .unwrap();
        assert_eq!(theme.name, "V5");
        assert_eq!(theme.colors.accent, Color::rgb(0xff0000));
        assert_eq!(theme.colors.base, Color::rgb(0x24283b));
        assert!(theme.transparency.enabled);
        assert_eq!(theme.transparency.opacity, Transparency::default().opacity);
        assert_eq!(theme.tint("claude"), Color::rgb(0x010203));
        assert_eq!(theme.tint("codex"), Theme::default().tint("codex"));
        assert_eq!(theme.tint("unknown-program"), theme.colors.neutral);
        assert_eq!(theme.sizes, Sizes::default());
    }

    #[test]
    fn defaults_follow_the_approved_mockup_and_saved_values_win() {
        let theme = Theme::default();
        assert_eq!((theme.radii.card, theme.radii.button), (17.0, 12.24));
        assert_eq!((theme.radii.input, theme.radii.chair), (13.26, 22.0));
        assert_eq!((theme.radii.composer, theme.radii.dialog), (21.0, 20.0));
        assert_eq!(theme.fonts.ui[..2], ["Inter", "Inter Tight"]);
        assert_eq!(theme.fonts.read[0], "system-ui");
        assert_eq!(theme.fonts.mono[0], "JetBrainsMono Nerd Font Mono");
        assert!(!theme.layout.memory_list_open);
        for (program, color) in [
            ("claude", theme.colors.coral),
            ("codex", theme.colors.teal),
            ("gemini", theme.colors.blue),
            ("opencode", theme.colors.purple),
        ] {
            assert_eq!(theme.tint(program), color, "{program}");
        }

        let saved = Theme::parse(
            "[radii]\ncard = 3\n[fonts]\nread = [\"Serif\"]\n[layout]\nmemory_list_open = true\n\
             [colors]\ncoral = \"#010203\"\nteal = \"#040506\"\n[tints]\ncodex = \"#070809\"\n",
        )
        .unwrap();
        assert_eq!(saved.radii.card, 3.0);
        assert_eq!(saved.fonts.read, ["Serif"]);
        assert!(saved.layout.memory_list_open);
        assert_eq!(saved.tint("claude"), Color::rgb(0x010203));
        assert_eq!(saved.tint("codex"), Color::rgb(0x070809));
        assert!(Theme::parse("[fonts]\nread = []\n").is_err());
    }

    #[test]
    fn derived_colours_follow_the_palette_unless_the_file_sets_them() {
        let colors = Colors::default();
        assert_eq!(colors.line, Color::rgba(0xc0caf5, 0.12));
        assert_eq!(colors.button_text, Color::rgb(0xffffff));
        let theme = Theme::parse("[colors]\ntext = \"#102030\"\nquiet = \"#010203\"\n").unwrap();
        assert_eq!(theme.colors.line, Color::rgba(0x102030, 0.12));
        assert_eq!(theme.colors.quiet, Color::rgb(0x010203));
    }

    #[test]
    fn light_theme_darkens_the_icon_background() {
        let theme =
            Theme::parse("[colors]\naccent = \"#e0e0e0\"\naccent_3 = \"#f0f0f0\"\n").unwrap();
        let icon = theme.icon_colors();
        assert_ne!(icon.bg, theme.colors.accent);
        assert_eq!(icon.mark, theme.colors.accent_3);
        assert!(icon_contrast::contrast(icon.mark, icon.bg) >= 3.0);
        assert!(icon_contrast::contrast(icon.accent, icon.bg) >= 1.5);
    }

    #[test]
    fn app_icon_overrides_round_trip_and_a_readable_background_is_kept() {
        let partial = Theme::parse("[icon]\nbg = \"#102030\"\n").unwrap();
        assert_eq!(partial.icon_colors().bg, Color::rgb(0x102030));
        assert_eq!(partial.icon_colors().mark, partial.colors.accent_3);
        assert_eq!(partial.icon_colors().accent, partial.colors.accent_2);

        let theme =
            Theme::parse("[icon]\nbg = \"#102030\"\nmark = \"#eff0f1\"\naccent = \"#90a0b0\"\n")
                .unwrap();
        let back = Theme::parse(&theme.to_toml()).unwrap();
        assert_eq!(back.icon, theme.icon);
        assert_eq!(
            back.icon_colors(),
            IconColors {
                bg: Color::rgb(0x102030),
                mark: Color::rgb(0xeff0f1),
                accent: Color::rgb(0x90a0b0),
            },
        );
    }

    #[test]
    fn app_icon_corrects_overrides_on_light_dark_and_translucent_palettes() {
        for (bg, mark, accent) in [
            ("#555555", "#444444", "#555555"),
            ("#ffffff", "#eeeeee", "#ffffff"),
            ("#000000", "#111111", "#000000"),
            ("#30405000", "#ffffff00", "#ffffff00"),
        ] {
            let theme = Theme::parse(&format!(
                "[icon]\nbg = \"{bg}\"\nmark = \"{mark}\"\naccent = \"{accent}\"\n"
            ))
            .unwrap();
            let icon = theme.icon_colors();
            assert_eq!(icon.bg, Color::parse(bg).unwrap().alpha(1.0));
            assert!(
                icon_contrast::contrast(icon.mark, icon.bg) >= 3.0,
                "{icon:?}"
            );
            assert!(
                icon_contrast::contrast(icon.accent, icon.bg) >= 1.5,
                "{icon:?}"
            );
        }
    }

    #[test]
    fn refuses_unknown_keys_and_bad_values() {
        assert!(Theme::parse("[colors]\naccnet = \"#ff0000\"\n").is_err());
        assert!(Theme::parse("[colors]\naccent = \"blue\"\n").is_err());
        assert!(Theme::parse("[transparency]\nopacity = 1.5\n").is_err());
        assert!(Theme::parse("[sizes]\ntext = 0\n").is_err());
        assert!(Theme::parse("[fonts]\nui = []\n").is_err());
        assert!(Theme::parse("[icon]\nbackground = \"#ffffff\"\n").is_err());
    }

    #[test]
    fn chat_section_is_optional_and_defaults_apply() {
        let without = Theme::parse("name = \"Old\"\n[colors]\naccent = \"#ff0000\"\n").unwrap();
        assert_eq!(without.chat, ChatTheme::default());
        assert_eq!(without.chat.bubble_max_width, 720.0);
        assert_eq!(without.chat.bubble_fraction, 0.80);
        assert_eq!(without.chat.line_height, 20.0);
        assert_eq!(without.chat.leader_fill_alpha, 0.16);
        assert_eq!(without.chat.dot_ms, 350);
        let with = Theme::parse("[chat]\nbubble_max_width = 600\ndot_ms = 200\n").unwrap();
        assert_eq!(with.chat.bubble_max_width, 600.0);
        assert_eq!(with.chat.dot_ms, 200);
        assert_eq!(with.chat.line_height, 20.0);
        assert!(Theme::parse("[chat]\nbubble_widht = 600\n").is_err());
    }

    #[test]
    fn chat_section_round_trips() {
        let theme = Theme {
            chat: ChatTheme {
                bubble_max_width: 640.0,
                bubble_fraction: 0.5,
                line_height: 22.0,
                leader_fill_alpha: 0.3,
                dot_ms: 120,
            },
            ..Theme::default()
        };
        let back = Theme::parse(&theme.to_toml()).unwrap();
        assert_eq!(back.chat, theme.chat);
        assert_eq!(
            Theme::parse(&Theme::default().to_toml()).unwrap().chat,
            ChatTheme::default()
        );
    }

    #[test]
    fn chat_refuses_bad_values() {
        for bad in [
            "bubble_max_width = 0",
            "bubble_max_width = -5",
            "bubble_fraction = 0",
            "bubble_fraction = 1.2",
            "line_height = 0",
            "leader_fill_alpha = -0.1",
            "leader_fill_alpha = 1.5",
            "dot_ms = 0",
        ] {
            let error = Theme::parse(&format!("[chat]\n{bad}\n")).unwrap_err();
            assert!(error.contains("chat."), "{bad}: {error}");
        }
        assert!(Theme::parse("[chat]\nbubble_fraction = 1\nleader_fill_alpha = 0\n").is_ok());
    }

    #[test]
    fn bubble_width_is_the_smaller_of_the_cap_and_the_fraction() {
        let chat = ChatTheme::default();
        assert_eq!(chat.bubble_width(1120.0), 720.0);
        assert!((chat.bubble_width(780.0) - 624.0).abs() < 0.001);
    }

    #[test]
    fn terminal_colours_and_checks() {
        let theme = Theme::parse(
            "[terminal]\nbackground = \"#000000\"\nselection = \"rgba(255, 255, 255, 0.5)\"\nfont_size = 16\n",
        )
        .unwrap();
        let term = &theme.terminal;
        assert_eq!(term.background.rgb_u32(), 0x000000);
        assert_eq!(term.selection.over(term.background), 0x808080);
        assert_eq!(term.font_size, 16.0);
        assert_eq!(term.ansi, TerminalTheme::default().ansi);
        assert_eq!(Color::rgba(0x102030, 0.2).rgb_u32(), 0x102030);
        assert!(Theme::parse("[terminal]\nfont = []\n").is_err());
        assert!(Theme::parse("[terminal]\nfont_size = 0\n").is_err());
        assert_eq!(Theme::default().terminal.cursor_shape, CursorShape::Beam);
        let block = Theme::parse("[terminal]\ncursor_shape = \"block\"\n").unwrap();
        assert_eq!(block.terminal.cursor_shape, CursorShape::Block);
        assert!(Theme::parse("[terminal]\ncursor_shape = \"star\"\n").is_err());
        assert!(Theme::parse("[terminal]\nline_height = 9\n").is_err());
        assert!(Theme::parse("[terminal]\nansi = [\"#000000\"]\n").is_err());
    }

    #[test]
    fn terminal_colours_follow_the_theme_and_read_on_light_surfaces() {
        let theme = Theme::parse(
            "[colors]\nbase = \"#ffffff\"\nsidebar = \"#f2f2f4\"\ntext = \"#202028\"\n\
             [terminal]\ncursor = \"#ff0000\"\n",
        )
        .unwrap();
        let term = &theme.terminal;
        assert_eq!(term.background, theme.colors.sidebar);
        assert_eq!(term.foreground, theme.colors.text);
        assert_eq!(term.cursor, Color::rgb(0xff0000));
        for (index, color) in term.ansi.into_iter().enumerate().skip(1) {
            let minimum = if index == 8 { 3.0 } else { 4.5 };
            assert!(
                icon_contrast::contrast(color, term.background) >= minimum,
                "ansi {index}: {color}"
            );
        }
    }

    #[test]
    fn layout_writers_and_icons_round_trip_and_are_checked() {
        let text = "[layout]\nsidebar_side = \"right\"\ntabs = [\"jobs\", \"leader\"]\n\
                    top_cards = []\nquota_card = false\n[motion]\nchair_marquee = false\n\
                    [colors.folders]\nlog = \"#010203\"\n[icons]\nClaude2 = \"ai\"\nclaude = \"cli\"\n";
        let theme = Theme::parse(text).unwrap();
        assert_eq!(theme.layout.sidebar_side, Side::Right);
        assert_eq!(theme.tabs().collect::<Vec<_>>(), ["jobs", "leader"]);
        assert!(!theme.layout.shows_card("merge_queue"));
        // A file written while the Plan card existed still loads; the name is dropped.
        let old = Theme::parse("[layout]\ntop_cards = [\"plan\", \"merge_queue\"]\n").unwrap();
        assert_eq!(old.layout.top_cards, ["merge_queue"]);
        assert!(!old.layout.shows_card("plan"));
        assert!(Theme::parse("[motion]\nmerge_pulse_ms = 0\n").is_err());
        assert!(!theme.layout.quota_card);
        assert!(theme.layout.sidebar_open);
        assert_eq!(theme.layout.jobs_panel, Side::Right);
        assert!(!theme.motion.chair_marquee);
        assert_eq!(theme.colors.folder_color("log"), Color::rgb(0x010203));
        // The account name wins over the program; names match without case.
        assert_eq!(theme.icon_style("claude2", "claude"), Some(IconStyle::Ai));
        assert_eq!(theme.icon_style("claude3", "Claude"), Some(IconStyle::Cli));
        assert_eq!(theme.icon_style("work", "codex"), None);
        assert_eq!(Theme::default().icon_style("claude", "claude"), None);
        let back = Theme::parse(&theme.to_toml()).unwrap();
        assert_eq!(back.layout, theme.layout);
        assert_eq!(back.icons, theme.icons);
        assert_eq!(back.colors.folders, theme.colors.folders);
        assert_eq!(back.motion, theme.motion);
        let finder =
            Theme::parse("[finder]\ntag_size = 12\ntag_fill_alpha = 0\ntitle = \"#112233\"\n")
                .unwrap();
        assert_eq!(finder.finder.tag_size, 12.0);
        assert_eq!(finder.finder.title, Color::rgb(0x112233));
        assert_eq!(finder.finder.text, Theme::default().finder.text);
        assert_eq!(
            Theme::parse(&finder.to_toml()).unwrap().finder,
            finder.finder
        );
        for bad in [
            "[finder]\ntag_size = 0\n",
            "[finder]\ntag_pad = -1\n",
            "[finder]\ntag_fill_alpha = 2\n",
            "[finder]\ntext = \"nothex\"\n",
            "[finder]\nunknown = 1\n",
        ] {
            assert!(Theme::parse(bad).is_err(), "{bad} should be refused");
        }
        let lensed = Theme::parse("[graph]\nlens = 0.25\n").unwrap();
        assert_eq!(lensed.graph.lens, 0.25);
        assert_eq!(Theme::parse(&lensed.to_toml()).unwrap().graph, lensed.graph);
        assert_eq!(Theme::parse("[graph]\nlens = 0\n").unwrap().graph.lens, 0.0);
        assert_eq!(Theme::default().graph.density, Density::Auto);
        for d in ["light", "medium", "high", "max", "auto"] {
            let theme = Theme::parse(&format!("[graph]\ndensity = \"{d}\"\n")).unwrap();
            assert_eq!(crate::state::graph_density::name(theme.graph.density), d);
            assert_eq!(Theme::parse(&theme.to_toml()).unwrap().graph, theme.graph);
        }
        let bold =
            Theme::parse("[graph]\nland_border = 8\nregion_name_size = 2\nregion_name_halo = 1\n")
                .unwrap();
        assert_eq!(
            (
                bold.graph.land_border,
                bold.graph.region_name_size,
                bold.graph.region_name_halo
            ),
            (8.0, 2.0, 1.0)
        );
        assert_eq!(Theme::parse(&bold.to_toml()).unwrap().graph, bold.graph);
        let graph = Theme::default().graph;
        assert_eq!(graph.land_fill_alpha, 0.072);
        assert_eq!(
            Theme::parse("[graph]\nland_fill_alpha = 1\n")
                .unwrap()
                .graph
                .land_fill_alpha,
            1.0
        );
        assert_eq!(
            (
                graph.link_rest_alpha,
                graph.link_dim_alpha,
                graph.link_lit_alpha
            ),
            (0.24, 0.05, 0.95)
        );
        let linked = Theme::parse(
            "[graph]\nlink_rest_alpha = 0\nlink_dim_alpha = 0.5\nlink_lit_alpha = 1\n",
        )
        .unwrap();
        assert_eq!(
            (
                linked.graph.link_rest_alpha,
                linked.graph.link_dim_alpha,
                linked.graph.link_lit_alpha
            ),
            (0.0, 0.5, 1.0)
        );
        assert_eq!(Theme::parse(&linked.to_toml()).unwrap().graph, linked.graph);
        assert!(Theme::parse("[graph]\ndensity = \"ultra\"\n").is_err());
        for bad in [
            "[graph]\nlens = -0.1\n",
            "[graph]\nlens = 1.5\n",
            "[graph]\nlens = nan\n",
            "[graph]\nland_border = 0\n",
            "[graph]\nland_fill_alpha = 1.5\n",
            "[graph]\nregion_name_size = 9\n",
            "[graph]\nregion_name_halo = 2\n",
            "[graph]\nlink_rest_alpha = -0.1\n",
            "[graph]\nlink_dim_alpha = 2\n",
            "[graph]\nlink_lit_alpha = nan\n",
            "[layout]\nsidebar_side = \"top\"\n",
            "[layout]\ntabs = []\n",
            "[layout]\ntabs = [\"leader\", \"leader\"]\n",
            "[layout]\ntabs = [\"plans\"]\n",
            "[layout]\ntop_cards = [\"quota\"]\n",
            "[layout]\nsidebar = true\n",
            "[colors.folders]\nlog = \"nothex\"\n",
            "[icons]\nclaude = \"robot\"\n",
        ] {
            assert!(Theme::parse(bad).is_err(), "{bad} should be refused");
        }
    }

    #[test]
    fn project_is_in_the_default_tabs_and_explicit_old_tabs_keep_their_order() {
        let default = Theme::parse("").unwrap();
        assert_eq!(
            default.tabs().collect::<Vec<_>>(),
            ["leader", "jobs", "memory", "project"]
        );
        let old = Theme::parse("[layout]\ntabs = [\"memory\", \"jobs\", \"leader\"]\n").unwrap();
        assert_eq!(old.tabs().collect::<Vec<_>>(), ["memory", "jobs", "leader"]);
        let project = Theme::parse("[layout]\ntabs = [\"project\"]\n").unwrap();
        assert_eq!(project.tabs().collect::<Vec<_>>(), ["project"]);
    }

    #[test]
    fn known_folders_have_fixed_distinct_colours() {
        use crate::state::memory::FOLDERS;
        let colors = Colors::default();
        let mut seen = std::collections::HashSet::new();
        // The wiki's own folder is the one extra.
        assert_eq!(colors.folders.len(), FOLDERS.len() + 1);
        assert_eq!(colors.folder_color("wiki"), Color::rgb(0xbb9af7));
        for folder in FOLDERS {
            let color = colors.folders[folder];
            assert!(seen.insert(color.rgb_u32()), "{folder} repeats a colour");
            assert!(
                icon_contrast::contrast(color, colors.base) >= 4.5,
                "{folder}"
            );
        }
        for (folder, hex) in [
            ("concepts", 0x9ece6a),
            ("decisions", 0xe0af68),
            ("problems", 0xf7768e),
            ("sessions", 0x7dcfff),
            ("user", 0xe8eaf6),
        ] {
            assert_eq!(colors.folder_color(folder), Color::rgb(hex), "{folder}");
        }
    }

    #[test]
    fn wiki_lands_take_free_folder_colours_of_the_theme() {
        let colors = Colors::default();
        let wiki: Vec<String> = (0..14).map(|i| format!("wiki/part{i}")).collect();
        let keys = |history: &[&'static str], count: usize| -> Vec<String> {
            let history = history.iter().map(|folder| folder.to_string());
            history.chain(wiki[..count].iter().cloned()).collect()
        };
        let all = keys(&["files", "decisions"], 14);
        let lands = colors.land_colors(all.iter().map(String::as_str));
        let mut seen = std::collections::HashSet::new();
        for key in &all {
            let color = lands.get(key);
            assert!(colors.folders.values().any(|known| *known == color));
            assert!(seen.insert(color.rgb_u32()), "{key} repeats a colour");
        }
        assert_eq!(lands.get("files"), colors.folder_color("files"));
        assert_eq!(lands.get("inbox"), colors.folder_color("inbox"));
        // The order of the keys changes nothing.
        let back = colors.land_colors(all.iter().rev().map(String::as_str));
        assert!(all.iter().all(|key| back.get(key) == lands.get(key)));
        // More lands than colours: every one still gets one of the theme's.
        let crowded = keys(&crate::state::memory::FOLDERS, 14);
        let lands = colors.land_colors(crowded.iter().map(String::as_str));
        for key in &wiki {
            assert!((colors.folders.values()).any(|known| *known == lands.get(key)));
        }
    }

    #[test]
    fn unknown_folders_get_a_stable_hashed_colour() {
        let colors = Colors::default();
        assert_eq!(colors.folder_color("other"), colors.folder_color("other"));
        let names = ["other", "inbox", "drafts", "archive", "x1", "x2"];
        let mut seen = std::collections::HashSet::new();
        for name in names {
            let color = colors.folder_color(name);
            assert!(seen.insert(color.rgb_u32()), "{name} repeats a colour");
            assert!(
                !colors.folders.values().any(|known| *known == color),
                "{name} equals a known folder colour"
            );
        }
    }

    #[test]
    fn backdrop_is_opaque_unless_transparency_is_on() {
        let mut theme = Theme::default();
        assert_eq!(theme.backdrop(theme.colors.base).a, 1.0);
        theme.transparency.enabled = true;
        theme.transparency.opacity = 0.5;
        assert_eq!(theme.backdrop(theme.colors.base).a, 0.5);
    }

    #[test]
    fn source_reports_changes_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("theme.toml");
        let mut source = ThemeSource::new(Some(path.clone()), None);
        assert_eq!(source.poll("", false), Some(Loaded::Default));
        assert_eq!(source.poll("", false), None);
        fs::write(&path, "[colors]\naccent = \"#00ff00\"\n").unwrap();
        match source.poll("", false) {
            Some(Loaded::File(theme)) => assert_eq!(theme.colors.accent, Color::rgb(0x00ff00)),
            other => panic!("expected the file theme, got {other:?}"),
        }
        assert_eq!(source.poll("", false), None);
        fs::write(&path, "[colors]\naccent = \"nope!\"\n").unwrap();
        assert!(matches!(source.poll("", false), Some(Loaded::Error(_))));
        fs::remove_file(&path).unwrap();
        assert_eq!(source.poll("", false), Some(Loaded::Default));
        assert_eq!(
            ThemeSource::new(None, None).poll("", false),
            Some(Loaded::Default)
        );
    }

    #[test]
    fn lists_only_toml_files_in_name_order() {
        let dir = tempfile::tempdir().unwrap();
        let default = dir.path().join("theme.toml");
        fs::write(&default, "").unwrap();
        assert!(theme_files(&default).is_empty());

        let themes = dir.path().join("themes");
        fs::create_dir(&themes).unwrap();
        for name in ["zeta.toml", "alpha.v2.toml", "readme.txt", "alpha.toml"] {
            fs::write(themes.join(name), "").unwrap();
        }
        fs::create_dir(themes.join("folder.toml")).unwrap();
        assert_eq!(
            theme_files(&default),
            ["alpha.toml", "alpha.v2.toml", "zeta.toml"]
        );
    }

    #[test]
    fn saves_the_theme_filename_in_settings_and_can_restore_default() {
        use roomia_core::settings::{SettingsFile, THEME_FILE_KEY};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let mut file = SettingsFile::load(&path).unwrap();
        assert!(file.settings().theme_file.is_empty());
        for invalid in ["/tmp/other.toml", "../other.toml", "themes/other.toml"] {
            assert!(file.set(THEME_FILE_KEY, invalid.into()).is_err());
        }
        file.set(THEME_FILE_KEY, "storm.v2.toml".into()).unwrap();
        let mut file = SettingsFile::load(&path).unwrap();
        assert_eq!(file.settings().theme_file, "storm.v2.toml");
        assert_eq!(file.explicit(THEME_FILE_KEY), Some(&"storm.v2.toml".into()));
        file.unset(THEME_FILE_KEY).unwrap();
        assert!(
            SettingsFile::load(&path)
                .unwrap()
                .settings()
                .theme_file
                .is_empty()
        );
    }

    #[test]
    fn theme_flag_overrides_the_saved_choice() {
        let dir = tempfile::tempdir().unwrap();
        let default = dir.path().join("theme.toml");
        fs::write(&default, "name = 'Default file'").unwrap();
        let themes = dir.path().join("themes");
        fs::create_dir(&themes).unwrap();
        fs::write(themes.join("chosen.toml"), "name = 'Chosen'").unwrap();
        let flag = dir.path().join("flag.toml");
        fs::write(&flag, "name = 'Flag'").unwrap();
        let args =
            crate::parse_args(["--theme".to_owned(), flag.display().to_string()].into_iter())
                .unwrap();
        let mut source = ThemeSource::new(Some(default), args.theme);
        let loaded = source.poll("chosen.toml", false).unwrap();
        assert!(matches!(loaded, Loaded::File(theme) if theme.name == "Flag"));
        assert_eq!(source.path(), Some(flag.as_path()));
        assert!(source.poll("other.toml", false).is_none());
        fs::remove_file(&flag).unwrap();
        assert!(
            matches!(source.poll("chosen.toml", false), Some(Loaded::Fallback(theme, error))
            if theme.name == "Default file" && error.to_string().contains("flag.toml"))
        );
    }

    #[test]
    fn a_missing_or_broken_choice_uses_and_watches_the_default_file() {
        let dir = tempfile::tempdir().unwrap();
        let default = dir.path().join("theme.toml");
        fs::write(&default, "name = 'Default file'").unwrap();
        let mut source = ThemeSource::new(Some(default.clone()), None);
        let choice = "chosen.toml";
        let chosen = dir.path().join("themes").join(choice);

        let loaded = source.poll(choice, false).unwrap();
        assert!(matches!(loaded, Loaded::Fallback(theme, error)
            if theme.name == "Default file" && error.to_string().contains("chosen.toml")));
        assert_eq!(source.path(), Some(chosen.as_path()));
        assert!(source.poll(choice, false).is_none());
        fs::write(&default, "name = 'Updated default file'").unwrap();
        assert!(
            matches!(source.poll(choice, false), Some(Loaded::Fallback(theme, _))
            if theme.name == "Updated default file")
        );

        fs::create_dir(chosen.parent().unwrap()).unwrap();
        fs::write(&chosen, "name = 'Chosen'").unwrap();
        assert!(
            matches!(source.poll(choice, false), Some(Loaded::File(theme))
            if theme.name == "Chosen")
        );
        assert!(matches!(source.poll("", false), Some(Loaded::File(theme))
            if theme.name == "Updated default file"));
        assert_eq!(source.path(), Some(default.as_path()));
        assert!(
            matches!(source.poll(choice, false), Some(Loaded::File(theme))
            if theme.name == "Chosen")
        );
        fs::write(&chosen, "[broken").unwrap();
        assert!(
            matches!(source.poll(choice, false), Some(Loaded::Fallback(theme, error))
            if theme.name == "Updated default file" && error.to_string().contains("chosen.toml"))
        );
        fs::remove_file(default).unwrap();
        assert!(
            matches!(source.poll(choice, false), Some(Loaded::Fallback(theme, _))
            if *theme == Theme::default())
        );
    }

    #[test]
    fn a_bad_file_at_start_falls_back_and_on_reload_the_active_theme_stays() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("theme.toml");
        fs::write(&path, "[colors]\naccent = \"blue\"\n").unwrap();

        let (theme, problem) = Loaded::read(&path).settle(true);
        assert_eq!(theme, Some(Theme::default()));
        let problem = problem.unwrap();
        assert_eq!(problem.fallback, Some(Fallback::BuiltIn));
        assert_eq!(
            (problem.line, problem.key.as_deref()),
            (Some(2), Some("colors.accent"))
        );
        let notice = problem.notice();
        assert!(
            notice.starts_with("Not applied, using the built-in Tokyo Night Storm: ")
                && notice.contains("theme.toml: line 2: colors.accent: "),
            "{notice}"
        );

        let (theme, problem) = Loaded::read(&path).settle(false);
        assert_eq!(theme, None);
        let notice = problem.unwrap().notice();
        assert!(
            notice.starts_with("Not applied, the active theme stays: "),
            "{notice}"
        );
        assert!(!notice.contains("built-in"), "{notice}");

        // A broken selected file at start names the default file it uses instead.
        fs::write(&path, "name = 'Default file'").unwrap();
        let mut source = ThemeSource::new(Some(path.clone()), None);
        let (theme, problem) = source.poll("missing.toml", false).unwrap().settle(true);
        assert_eq!(theme.unwrap().name, "Default file");
        let problem = problem.unwrap();
        assert_eq!(problem.fallback, Some(Fallback::DefaultFile(path.clone())));
        assert!(
            problem
                .notice()
                .contains("missing.toml: file does not exist")
        );
    }

    #[test]
    fn unknown_fields_suggest_the_nearest_known_one_only_when_close() {
        let problem = Theme::read_text("name = 'x'\n[colors]\naccnet = \"#ff0000\"\n").unwrap_err();
        assert_eq!(problem.line, Some(3));
        assert_eq!(problem.column, Some(1));
        assert_eq!(problem.key.as_deref(), Some("colors.accnet"));
        assert_eq!(problem.hint.as_deref(), Some("accent"));
        assert_eq!(
            problem.to_string(),
            "line 3: colors.accnet: unknown field `accnet` (did you mean `accent`?)"
        );
        let table = Theme::read_text("[colour]\n").unwrap_err();
        assert_eq!(table.hint.as_deref(), Some("colors"));
        let size = Theme::read_text("[sizes]\ntext_smal = 3\n").unwrap_err();
        assert_eq!(size.hint.as_deref(), Some("text_small"));
        // Nothing close: no guess, and the list of known fields stays in the message.
        let far = Theme::read_text("[icon]\nbackground = \"#ffffff\"\n").unwrap_err();
        assert_eq!(far.hint, None);
        assert!(far.message.contains("expected one of"), "{}", far.message);
        // A refused value names its key and the line that sets it.
        let value = Theme::read_text("name = 'x'\n\n[sizes]\ntext = 0\n").unwrap_err();
        assert_eq!(
            (value.line, value.key.as_deref()),
            (Some(4), Some("sizes.text"))
        );
        assert_eq!(edit_distance("accnet", "accent"), 1);
        assert_eq!(edit_distance("", "abc"), 3);
    }

    #[test]
    fn the_default_theme_has_no_low_contrast_text() {
        assert_eq!(Theme::default().low_contrast(), []);
        let dim = Theme::read_text("[terminal]\nforeground = \"#1a1b1d\"\n").unwrap();
        let low = dim.low_contrast();
        assert_eq!(low.len(), 1);
        assert_eq!(
            (low[0].0, low[0].1),
            ("terminal.foreground", "terminal.background")
        );
        assert!(low[0].2 < 1.5);
    }

    #[test]
    fn only_a_missing_file_reads_as_the_defaults() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            Loaded::read(&dir.path().join("theme.toml")),
            Loaded::Default
        );
        // A folder in the file's place cannot be read: an error, not a silent reset.
        assert!(matches!(Loaded::read(dir.path()), Loaded::Error(_)));
        let bytes = dir.path().join("bytes.toml");
        fs::write(&bytes, [0xff, 0xfe]).unwrap();
        assert!(matches!(Loaded::read(&bytes), Loaded::Error(_)));
    }
}
