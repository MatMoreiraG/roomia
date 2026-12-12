//! The Settings view's state, with no GPUI types: its pages, the rows each page shows, the edit in
//! progress and what the last save did.
//!
//! One page is one file. General lists `roomia_core::settings::FIELDS` (settings.json); Appearance
//! lists [`APPEARANCE`] (the theme file); Performance lists [`PERFORMANCE`] (hardware.toml); Room
//! lists `roomia_core::profile::fields` for the selected room's room.toml, compared with the
//! room's profile ([`RoomPage`]). Misc has one sub-tab per file.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context as _, anyhow, ensure};
use roomia_core::{
    accounts::{self, account_dir},
    adapter::Config,
    adapters::{codex, cursor, devin, opencode},
    call_policy::{Continue, OnMaxContext, RoomPolicy},
    instances,
    models::{self, ModelChoice},
    names::Names,
    profile::{
        self, Profile,
        custom::{self, Seen},
        fields::{self, FieldKind, FieldOrigin, RoomField, RoomFieldValue},
        leader,
    },
    quota::{self, Budgets, BudgetsFile, Period},
    room::Room,
    route,
    settings::{
        self, Applies, Kind, SaveError, Settings, SettingsFile, THEME_FILE_KEY, TomlFile,
    },
    trust,
};

use super::{hardware, line_input::LineInput, plan_label};
use crate::{theme::Theme, watch::FileWatch};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    General,
    Room,
    Appearance,
    Performance,
    Misc,
}

impl Page {
    pub const ALL: [Page; 5] = [
        Page::General,
        Page::Room,
        Page::Appearance,
        Page::Performance,
        Page::Misc,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Page::General => "General",
            Page::Room => "Room",
            Page::Appearance => "Appearance",
            Page::Performance => "Performance",
            Page::Misc => "Misc",
        }
    }
}

/// What a row holds, and so which control edits it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RowKind {
    Toggle,
    Choice(&'static [&'static str]),
    ThemeFile,
    Whole,
    Decimal,
    Text,
    /// Words or colours separated by commas.
    List,
}

/// One setting as the view shows it.
#[derive(Clone, Copy, Debug)]
pub struct Row {
    pub key: &'static str,
    pub label: &'static str,
    pub kind: RowKind,
    /// Takes effect at the next start of the app.
    pub restart: bool,
    pub help: &'static str,
    /// The unit after a number (`ms`, `s`...).
    pub unit: &'static str,
}

/// The General page's rows for `file`: every default field of settings.json, and an advanced one
/// once the file has its key.
pub fn general_rows(file: Option<&SettingsFile>) -> Vec<Row> {
    all_general_rows(|field| field.shown_in(file))
}

/// Every General row, advanced or not, for lookups by key.
fn every_general_row() -> Vec<Row> {
    all_general_rows(|_| true)
}

fn all_general_rows(shown: impl Fn(&settings::Field) -> bool) -> Vec<Row> {
    settings::FIELDS
        .iter()
        .filter(|field| field.key != THEME_FILE_KEY && shown(field))
        .map(|field| {
            let (kind, unit) = match field.kind {
                Kind::Bool => (RowKind::Toggle, ""),
                Kind::Number { unit, .. } => (RowKind::Whole, unit),
                Kind::Choice(words) => (RowKind::Choice(words), ""),
                Kind::Text => (RowKind::Text, ""),
            };
            Row {
                key: field.key,
                label: field.label,
                kind,
                restart: field.applies == Applies::Restart,
                help: field.help,
                unit,
            }
        })
        .collect()
}

const fn row(key: &'static str, label: &'static str, kind: RowKind, help: &'static str) -> Row {
    Row {
        key,
        label,
        kind,
        restart: false,
        help,
        unit: "",
    }
}

/// The logo styles an `icons.AGENT` row offers.
pub const ICON_STYLES: [&str; 2] = ["cli", "ai"];

/// The agents the Agent icons row sets together: one `icons.AGENT` key of the theme file each.
/// A theme file may still give one agent another style (or an agent not listed here one at all).
pub const ICON_AGENTS: [&str; 10] = [
    "claude", "claude2", "claude3", "codex", "agy", "opencode", "copilot", "cursor", "devin",
    "local",
];

/// The Appearance row that sets every agent's icon style together. It is not a key of the theme
/// file: a write puts the same style on each `icons.AGENT` key, and a Reset removes them.
pub const ICONS_KEY: &str = "icons";

/// What the Agent icons row shows when the agents differ.
pub const MIXED_ICONS: &str = "mixed";

/// The style every listed agent has in `theme`: `cli` or `ai`, `mixed` when they differ, empty
/// when none is set (the icon job's default, `state::agent_icon`, applies).
fn icons_value(theme: &Theme) -> String {
    let styles: Vec<_> = ICON_AGENTS
        .iter()
        .map(|agent| theme.icons.get(*agent).map(|style| style.key()))
        .collect();
    match styles.first().copied().flatten() {
        Some(first) if styles.iter().all(|style| *style == Some(first)) => first.to_owned(),
        None if styles.iter().all(Option::is_none) => String::new(),
        _ => MIXED_ICONS.to_owned(),
    }
}

/// Whether the file sets the style of any listed agent.
pub fn icons_explicit(file: &TomlFile) -> bool {
    ICON_AGENTS
        .iter()
        .any(|agent| file.get(&format!("icons.{agent}")).is_some())
}

/// Writes `style` (`cli` or `ai`) on every listed agent's `icons.AGENT` key, or with `None`
/// removes those keys, in one save. Other keys of `[icons]` stay.
pub fn write_icons(
    file: &mut TomlFile,
    style: Option<&str>,
    check: impl Fn(&str) -> Result<(), String>,
) -> Result<(), SaveError> {
    if let Some(style) = style
        && !ICON_STYLES.contains(&style)
    {
        return Err(SaveError::Invalid(format!(
            "Agent icons must be one of {}.",
            ICON_STYLES.join(", ")
        )));
    }
    file.edit(
        |document| {
            let Some(style) = style else {
                if let Some(table) = document
                    .get_mut("icons")
                    .and_then(|item| item.as_table_like_mut())
                {
                    for agent in ICON_AGENTS {
                        table.remove(agent);
                    }
                    if table.is_empty() {
                        document.remove("icons");
                    }
                }
                return Ok(());
            };
            let item = document
                .entry("icons")
                .or_insert_with(toml_edit::table);
            let table = item
                .as_table_like_mut()
                .ok_or_else(|| "icons must be a table".to_owned())?;
            for agent in ICON_AGENTS {
                table.insert(agent, toml_edit::value(style));
            }
            Ok(())
        },
        check,
    )
}

/// The Appearance page: the theme chooser and the common keys of the chosen file.
pub const APPEARANCE: &[Row] = &[
    row(
        THEME_FILE_KEY,
        "Theme file",
        RowKind::ThemeFile,
        "Choose a TOML file from the themes folder in the Roomia config folder.",
    ),
    row(
        "layout.sidebar_open",
        "Sidebar open",
        RowKind::Toggle,
        "At start, and whenever this changes. The sidebar button still hides it for the session.",
    ),
    row(
        "layout.sidebar_side",
        "Sidebar side",
        RowKind::Choice(&["left", "right"]),
        "",
    ),
    row(
        "layout.tabs",
        "Room tabs",
        RowKind::List,
        "In order, separated by commas: leader, jobs, memory. A tab left out is hidden.",
    ),
    row(
        "layout.top_cards",
        "Cards above the leader",
        RowKind::List,
        "In order: merge_queue, switch_leader (the pane-head menu). Left out is hidden.",
    ),
    row(
        "layout.quota_card",
        "Quota card",
        RowKind::Toggle,
        "In the sidebar.",
    ),
    row(
        "layout.memory_list_open",
        "Memory note list",
        RowKind::Toggle,
        "The list of notes beside the Memory tab. Its button there saves this too.",
    ),
    row(
        "layout.jobs_panel",
        "Jobs detail panel side",
        RowKind::Choice(&["right", "left"]),
        "",
    ),
    row(
        "motion.chair_marquee",
        "Scroll long chair lines",
        RowKind::Toggle,
        "Off: a line that does not fit is cut with an ellipsis.",
    ),
    row(
        "graph.lens",
        "Memory graph lens",
        RowKind::Decimal,
        "0 to 1: how much the middle of the graph looks bigger than the corners. 0 is off.",
    ),
    row(
        "graph.density",
        "Memory graph detail",
        RowKind::Choice(&["auto", "light", "medium", "high", "max"]),
        "How much the graph draws and simulates. Auto starts at high and steps down while frames are slow.",
    ),
    row(
        "transparency.enabled",
        "See-through window",
        RowKind::Toggle,
        "Where the desktop supports it.",
    ),
    row(
        "transparency.opacity",
        "Window opacity",
        RowKind::Decimal,
        "0 to 1, used when see-through is on.",
    ),
    row(
        ICONS_KEY,
        "Agent icons",
        RowKind::Choice(&ICON_STYLES),
        "One style for every agent's icon. cli: the logo of the CLI tool. ai: the logo of the AI itself. Unset, each agent keeps its default. A theme file can still give one agent its own style (icons.AGENT).",
    ),
    row(
        "terminal.font_size",
        "Terminal font size",
        RowKind::Decimal,
        "4 to 72.",
    ),
    row(
        "terminal.cursor_shape",
        "Terminal cursor shape",
        RowKind::Choice(&["beam", "block", "underline"]),
        "Used while the program has not set its own.",
    ),
    Row {
        key: "sizes.window_width",
        label: "Window width",
        kind: RowKind::Decimal,
        restart: true,
        help: "",
        unit: "px",
    },
    Row {
        key: "sizes.window_height",
        label: "Window height",
        kind: RowKind::Decimal,
        restart: true,
        help: "",
        unit: "px",
    },
];

/// The level choices a Performance page `level` row offers.
pub const LEVELS: &[&str] = &["auto", "light", "medium", "high", "max"];

/// The Performance page: `level` of hardware.toml, then the knobs pinned under `[custom]`.
/// A row's key is the file's dotted path, so `custom.*` rows write into `[custom]`.
pub const PERFORMANCE: &[Row] = &[
    row(
        "level",
        "Level",
        RowKind::Choice(LEVELS),
        "auto bounds the pick between [auto] floor and ceiling; a level picks its preset. \
         [custom] pins single knobs on top.",
    ),
    row(
        "custom.graph.label_limit",
        "Graph label limit",
        RowKind::Whole,
        "Labels drawn on the memory graph.",
    ),
    row(
        "custom.graph.shadow_limit",
        "Graph shadow limit",
        RowKind::Whole,
        "Edges that get a shadow on the memory graph.",
    ),
    row(
        "custom.motion.animations",
        "Animations",
        RowKind::Toggle,
        "Motion in the window.",
    ),
    row(
        "custom.effects.shadows",
        "Shadow style",
        RowKind::Choice(&["flat", "soft", "full"]),
        "",
    ),
    row(
        "custom.live.poll_scale",
        "Live poll scale",
        RowKind::Decimal,
        "Multiplier on the live poll intervals; lower polls more often.",
    ),
    row(
        "custom.terminal.scrollback",
        "Terminal scrollback",
        RowKind::Whole,
        "Lines kept per leader terminal.",
    ),
    row(
        "custom.memory.body_cache",
        "Memory body cache",
        RowKind::Whole,
        "Note bodies kept in memory.",
    ),
];

/// The rows of `rows` a page shows: the default ones, and an advanced one (see
/// [`settings::is_advanced`]) once `present` says the file has its key.
fn shown_rows(rows: &[Row], file: &str, present: impl Fn(&str) -> bool) -> Vec<Row> {
    rows.iter()
        .copied()
        .filter(|row| !settings::is_advanced(file, row.key) || present(row.key))
        .collect()
}

/// The Appearance page's rows for the theme file being edited.
pub fn appearance_rows(file: Option<&TomlFile>) -> Vec<Row> {
    shown_rows(APPEARANCE, settings::THEME_FILE, |key| {
        file.is_some_and(|file| file.get(key).is_some())
    })
}

/// The Performance page's rows for hardware.toml.
pub fn performance_rows(file: Option<&TomlFile>) -> Vec<Row> {
    shown_rows(PERFORMANCE, settings::HARDWARE_FILE, |key| {
        file.is_some_and(|file| file.get(key).is_some())
    })
}

/// The change a Reset link makes. A row that is not advanced loses its key ([`Change::Reset`]).
/// An advanced row gets the value that applies while the key is absent, written explicitly, so the
/// key stays in the file and the row stays on the page; `hardware_text` is hardware.toml, whose
/// default is the level's own value.
pub fn reset_change(
    page: Page,
    key: &str,
    hardware_text: Option<&str>,
) -> Result<Change, String> {
    let file = match page {
        Page::General => settings::FILE_NAME,
        Page::Appearance => settings::THEME_FILE,
        Page::Performance => settings::HARDWARE_FILE,
        Page::Room | Page::Misc => return Ok(Change::Reset),
    };
    let Some(row) = find_row(page, key).filter(|row| settings::is_advanced(file, row.key)) else {
        return Ok(Change::Reset);
    };
    advanced_default(page, row, hardware_text)
        .map(Change::Set)
        .ok_or_else(|| {
            format!(
                "{} has no value to write in place of its default. To remove the key, edit the file.",
                row.label
            )
        })
}

/// What an advanced row's default reads as, as a value for the file.
fn advanced_default(page: Page, row: Row, hardware_text: Option<&str>) -> Option<Value> {
    let text = match page {
        Page::General => general_value(&Settings::default(), row.key),
        Page::Appearance => appearance_value(&Theme::default(), row.key),
        _ => performance_value(&hardware::parse(&unpinned(hardware_text?, row.key)), row.key),
    };
    Value::parse(row.kind, &text).ok()
}

/// hardware.toml without the pin of `key`, so reading it shows the level's own value.
fn unpinned(text: &str, key: &str) -> String {
    let Ok(mut table) = toml::from_str::<toml::Table>(text) else {
        return String::new();
    };
    let mut path = key.split('.').peekable();
    let mut at = &mut table;
    while let Some(part) = path.next() {
        if path.peek().is_none() {
            at.remove(part);
            break;
        }
        match at.get_mut(part).and_then(toml::Value::as_table_mut) {
            Some(next) => at = next,
            None => break,
        }
    }
    table.to_string()
}

/// A Performance row's value as the config in use shows it.
pub fn performance_value(config: &hardware::HardwareConfig, key: &str) -> String {
    if key == "level" {
        return match config.level {
            hardware::HardwareLevel::Auto => "auto",
            hardware::HardwareLevel::Light => "light",
            hardware::HardwareLevel::Medium => "medium",
            hardware::HardwareLevel::High => "high",
            hardware::HardwareLevel::Max => "max",
        }
        .to_owned();
    }
    let knobs = &config.knobs;
    match key.strip_prefix("custom.").unwrap_or(key) {
        "graph.label_limit" => knobs.graph_label_limit.to_string(),
        "graph.shadow_limit" => knobs.graph_shadow_limit.to_string(),
        "motion.animations" => knobs.animations.to_string(),
        "effects.shadows" => match knobs.shadows {
            hardware::ShadowStyle::Flat => "flat",
            hardware::ShadowStyle::Soft => "soft",
            hardware::ShadowStyle::Full => "full",
        }
        .to_owned(),
        "live.poll_scale" => knobs.poll_scale.to_string(),
        "terminal.scrollback" => knobs.terminal_scrollback.to_string(),
        "memory.body_cache" => knobs.memory_body_cache.to_string(),
        _ => String::new(),
    }
}

/// A value for a row, before it becomes JSON or TOML.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Bool(bool),
    Whole(u64),
    Decimal(f64),
    Text(String),
    List(Vec<String>),
}

impl Value {
    /// The value typed into a row's input.
    pub fn parse(kind: RowKind, text: &str) -> Result<Self, String> {
        let text = text.trim();
        match kind {
            RowKind::Whole => text
                .parse()
                .map(Value::Whole)
                .map_err(|_| format!("{text:?} is not a whole number")),
            RowKind::Decimal => text
                .parse::<f64>()
                .ok()
                .filter(|number| number.is_finite())
                .map(Value::Decimal)
                .ok_or_else(|| format!("{text:?} is not a number")),
            RowKind::List => Ok(Value::List(
                text.split(',')
                    .map(str::trim)
                    .filter(|item| !item.is_empty())
                    .map(str::to_owned)
                    .collect(),
            )),
            RowKind::Toggle => match text {
                "true" => Ok(Value::Bool(true)),
                "false" => Ok(Value::Bool(false)),
                _ => Err("use true or false".into()),
            },
            RowKind::Choice(_) | RowKind::ThemeFile | RowKind::Text => {
                Ok(Value::Text(text.to_owned()))
            }
        }
    }

    pub fn to_json(&self) -> serde_json::Value {
        match self {
            Value::Bool(flag) => (*flag).into(),
            Value::Whole(number) => (*number).into(),
            Value::Decimal(number) => (*number).into(),
            Value::Text(text) => text.clone().into(),
            Value::List(items) => items.clone().into(),
        }
    }

    pub fn to_toml(&self) -> toml_edit::Value {
        match self {
            Value::Bool(flag) => (*flag).into(),
            Value::Whole(number) => i64::try_from(*number).unwrap_or(i64::MAX).into(),
            Value::Decimal(number) => (*number).into(),
            Value::Text(text) => text.as_str().into(),
            Value::List(items) => items
                .iter()
                .map(String::as_str)
                .collect::<toml_edit::Array>()
                .into(),
        }
    }

    /// The value as a room setting.
    pub fn to_toml_value(&self) -> toml::Value {
        match self {
            Value::Bool(flag) => toml::Value::Boolean(*flag),
            Value::Whole(number) => {
                toml::Value::Integer(i64::try_from(*number).unwrap_or(i64::MAX))
            }
            Value::Decimal(number) => toml::Value::Float(*number),
            Value::Text(text) => toml::Value::String(text.clone()),
            Value::List(items) => {
                toml::Value::Array(items.iter().cloned().map(toml::Value::String).collect())
            }
        }
    }
}

/// A row's value as the app uses it now, as text for the row (a toggle reads `true`/`false`).
pub fn general_value(settings: &Settings, key: &str) -> String {
    settings
        .value(key)
        .map(|value| json_text(&value))
        .unwrap_or_default()
}

/// The same for a theme key, from the theme in use.
pub fn appearance_value(theme: &Theme, key: &str) -> String {
    if key == ICONS_KEY {
        return icons_value(theme);
    }
    let Ok(toml::Value::Table(root)) = toml::Value::try_from(theme) else {
        return String::new();
    };
    let mut value = &toml::Value::Table(root.clone());
    for part in key.split('.') {
        match value.get(part) {
            Some(inner) => value = inner,
            None => return String::new(),
        }
    }
    toml_text(value)
}

fn json_text(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Array(items) => {
            items.iter().map(json_text).collect::<Vec<_>>().join(", ")
        }
        other => other.to_string(),
    }
}

fn toml_text(value: &toml::Value) -> String {
    match value {
        toml::Value::String(text) => text.clone(),
        toml::Value::Array(items) => items.iter().map(toml_text).collect::<Vec<_>>().join(", "),
        toml::Value::Float(number) => {
            // f32 values widen with noise (0.88 reads 0.8799999952316284).
            let short = format!("{:.4}", number);
            short.trim_end_matches('0').trim_end_matches('.').to_owned()
        }
        other => other.to_string(),
    }
}

/// A change to save: a new value, or the key removed so the default applies.
#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    Set(Value),
    Reset,
}

/// What the last save or reload did, shown in the page's file header.
#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Saved(&'static str),
    /// A Room page change that went through, described.
    Done(String),
    /// The file changed on disk since it was read; the change waits for Reload or Keep mine.
    Conflict {
        page: Page,
        key: &'static str,
        change: Change,
    },
    /// The same for a Room page change: room.toml or routing.toml changed on disk.
    RoomConflict(RoomAction),
    MiscConflict(MiscAction),
    Problem(String),
    Reloaded,
}

#[derive(Debug)]
pub struct SettingsView {
    pub page: Page,
    /// The row whose text input is open, and its text.
    pub editing: Option<(String, LineInput)>,
    pub status: Option<Status>,
    /// A save or reload is running.
    pub busy: bool,
    /// The profile picked in the Room page's dropdown, while the dialog asks whether to keep the
    /// room's values or apply the profile.
    pub switch_to: Option<String>,
}

impl SettingsView {
    pub fn new() -> Self {
        Self {
            page: Page::General,
            editing: None,
            status: None,
            busy: false,
            switch_to: None,
        }
    }

    pub fn show(&mut self, page: Page) {
        if self.page != page {
            self.page = page;
            self.editing = None;
            self.status = None;
            self.switch_to = None;
        }
    }

    /// Picking an invalid profile reports its reason and leaves the switch dialog closed.
    pub fn pick_profile(&mut self, profile: &profile::State, chosen: bool) {
        if !profile.valid {
            self.switch_to = None;
            let reason = profile.reason.as_deref().unwrap_or("No reason available.");
            self.status = Some(Status::Problem(format!(
                "Profile {} is invalid: {reason}",
                profile.name
            )));
        } else if !chosen {
            self.switch_to = Some(profile.name.clone());
            self.status = None;
        }
    }

    /// Enter in the open input: its text, closing the input. While another save runs the input
    /// stays open with the text and this returns `None`, since the save would be dropped.
    pub fn submit(&mut self) -> Option<String> {
        if self.busy {
            return None;
        }
        self.editing.take().map(|(_, input)| input.text())
    }
}

/// The row of a page with this key.
pub fn find_row(page: Page, key: &str) -> Option<Row> {
    match page {
        Page::General => every_general_row().into_iter().find(|row| row.key == key),
        Page::Appearance => APPEARANCE.iter().copied().find(|row| row.key == key),
        Page::Performance => PERFORMANCE.iter().copied().find(|row| row.key == key),
        Page::Room => fields::room_field(key).map(room_row),
        Page::Misc => None,
    }
}

/// The Room page's text input for "Save as profile" (not a setting).
pub const SAVE_AS: &str = "room.save_as";
/// The Room page's profile dropdown (not a setting).
pub const PROFILE_MENU: &str = "room.profile";

/// A Room page row from core's field list, the one the setup questionnaire and the new-room form
/// share.
pub fn room_row(field: &'static RoomField) -> Row {
    let kind = match field.kind {
        FieldKind::Bool => RowKind::Toggle,
        FieldKind::Integer { .. } => RowKind::Whole,
        FieldKind::Duration | FieldKind::Text => RowKind::Text,
        FieldKind::Choice(words) => RowKind::Choice(words),
        FieldKind::StringList => RowKind::List,
    };
    Row {
        key: field.key,
        label: field.label,
        kind,
        restart: field.applies == Applies::Restart,
        help: field.help,
        unit: "",
    }
}

/// A room setting's value as the row shows it; empty when unset.
pub fn room_value(value: Option<&toml::Value>) -> String {
    value.map(toml_text).unwrap_or_default()
}

/// `(custom)` for a setting that differs from a fixed profile value, `(leader)` for one the leader
/// changed with the profile's leave.
pub fn marker(row: &RoomFieldValue) -> Option<&'static str> {
    match row.origin {
        FieldOrigin::Profile => None,
        FieldOrigin::Custom => Some("(custom)"),
        FieldOrigin::Leader => Some("(leader)"),
    }
}

/// The room folder (the one holding room.toml) for a room the sidebar selected: the folder
/// itself, or its `.roomia` when it is the project folder.
pub fn room_folder(selected: &Path) -> PathBuf {
    let inner = selected.join(".roomia");
    if !selected.join("room.toml").is_file() && inner.join("room.toml").is_file() {
        inner
    } else {
        selected.to_owned()
    }
}

/// The Room page: the selected room's settings, compared with its profile.
#[derive(Clone, Debug, PartialEq)]
pub struct RoomPage {
    /// The room folder.
    pub room: PathBuf,
    /// The room files as read; every write refuses when they changed on disk since.
    pub seen: Seen,
    /// The room's profile, `None` when room.toml names none or it cannot be read.
    pub profile: Option<String>,
    /// `profile X`, `profile X (custom)`, or why there is no profile to compare with.
    pub label: String,
    /// One per setting of core's field list, then the room's or profile's other settings
    /// (`limits.ACCOUNT.*`, `roles.ROLE.*`...).
    pub rows: Vec<RoomFieldValue>,
    /// The last logged change of each setting: when, by whom and why.
    pub last_change: BTreeMap<String, String>,
    /// Every profile with its validity and any reason the file cannot be used.
    pub profiles: Vec<profile::State>,
}

impl RoomPage {
    /// Reads the room at `room`. With `record`, as after a save, the room's difference file is
    /// brought up to date too.
    pub fn read(room: &Path, record: bool) -> Result<Self, String> {
        let text = |error: anyhow::Error| format!("{error:#}");
        let seen = Seen::read(room).map_err(text)?;
        let (profile, label) = match leader::room_profile_of(room) {
            Ok(Some(profile)) => {
                let difference = custom::compare(room, &profile, account_dir).map_err(text)?;
                if record {
                    custom::record(room, &difference).map_err(text)?;
                }
                (Some(profile), difference.label())
            }
            Ok(None) => (None, "No profile: room.toml names none.".to_owned()),
            Err(error) => (
                None,
                format!("The room's profile cannot be used: {error:#}"),
            ),
        };
        let rows = fields::for_room(room, profile.as_ref(), account_dir).map_err(text)?;
        let last_change = leader::history(room)
            .unwrap_or_default()
            .into_iter()
            .map(|change| {
                let when = change.at.format("%Y-%m-%d %H:%M UTC");
                let line = format!("{when}, {}: {}", change.by, change.reason);
                (change.setting, line)
            })
            .collect();
        let profiles = profile::states().unwrap_or_default();
        Ok(Self {
            room: room.to_owned(),
            seen,
            profile: profile.map(|profile| profile.name),
            label,
            rows,
            last_change,
            profiles,
        })
    }

    /// Whether any setting differs from the profile.
    pub fn differs(&self) -> bool {
        self.rows.iter().any(|row| marker(row).is_some())
    }
}

/// A change the Room page asks roomia-core for. Each is logged in the room's
/// `profile-changes.jsonl` as `user (app)`.
#[derive(Clone, Debug, PartialEq)]
pub enum RoomAction {
    Set(&'static str, toml::Value),
    /// One setting back to the profile's value.
    Reset(String),
    /// Every setting back to the profile's values.
    ResetAll,
    /// The room on another profile, keeping its values (they show as custom).
    Keep(String),
    /// The room on another profile, taking every one of its values.
    Apply(String),
    /// The room's settings saved as a new profile, which the room then follows.
    SaveAs(String),
}

impl RoomAction {
    /// What the action did, for the status line.
    pub fn label(&self) -> String {
        match self {
            RoomAction::Set(key, _) => match fields::room_field(key) {
                Some(field) => field.label.to_owned(),
                None => (*key).to_owned(),
            },
            RoomAction::Reset(key) => format!("{key} back to the profile's value"),
            RoomAction::ResetAll => "every setting back to the profile's value".into(),
            RoomAction::Keep(name) => format!("room on profile {name}, its values kept"),
            RoomAction::Apply(name) => format!("profile {name} applied to the room"),
            RoomAction::SaveAs(name) => format!("saved as profile {name}"),
        }
    }

    /// Runs the action on the room at `room`, whose files were read as `seen` (`None`: read them
    /// now, for Keep mine). `current` is the room's profile.
    pub fn run(
        &self,
        room: &Path,
        seen: Option<Seen>,
        current: Option<&str>,
    ) -> anyhow::Result<()> {
        let seen = match seen {
            Some(seen) => seen,
            None => Seen::read(room)?,
        };
        let by = custom::BY_APP;
        let followed = || -> anyhow::Result<Profile> {
            let name = current.context("this room has no profile to go back to")?;
            Profile::load(name)
        };
        match self {
            RoomAction::Set(key, value) => {
                custom::set_one(room, key, value.clone(), &seen, by)?;
            }
            RoomAction::Reset(key) => {
                custom::reset_one(room, &followed()?, account_dir, key, &seen, by)?;
            }
            RoomAction::ResetAll => {
                seen.check(room)?;
                custom::reset(room, &followed()?, account_dir, by)?;
            }
            RoomAction::Keep(name) => {
                custom::link(room, &Profile::load(name)?, &seen, by)?;
            }
            RoomAction::Apply(name) => {
                seen.check(room)?;
                let profile = Profile::load(name)?;
                let workspace = Room::open(room)?.workspace();
                let rendered = profile.render(room, account_dir)?;
                let routing = route::Settings::parse_at(&rendered.routing, room)?;
                let problems = profile.missing_agents(room, &workspace, &routing, true);
                ensure!(problems.is_empty(), "{}", problems.join("\n"));
                custom::apply(room, &profile, account_dir, &seen, by)?;
            }
            RoomAction::SaveAs(name) => {
                let base = match followed() {
                    Ok(profile) => profile,
                    Err(_) => Profile::load(profile::STANDARD)?,
                };
                profile::save_as(room, &base, account_dir, name, None)?;
                custom::link(room, &Profile::load(name)?, &seen, by)?;
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MiscTab {
    #[default]
    Budgets,
    Routing,
    Accounts,
    Trust,
    /// The home of every debug switch (saved in the theme file's `[debug]` table).
    Debug,
}

impl MiscTab {
    pub const ALL: [Self; 5] = [
        Self::Budgets,
        Self::Routing,
        Self::Accounts,
        Self::Trust,
        Self::Debug,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Budgets => "Budgets",
            Self::Routing => "Routing",
            Self::Accounts => "Accounts",
            Self::Trust => "Trust",
            Self::Debug => "Debug",
        }
    }

    fn path(self, room: Option<&Path>) -> anyhow::Result<Option<PathBuf>> {
        Ok(match self {
            Self::Budgets => Some(
                quota::config_root()
                    .context("HOME or XDG_CONFIG_HOME is required")?
                    .join("budgets.toml"),
            ),
            Self::Routing => room
                .map(|room| room.join("routing.toml"))
                .or_else(settings::path),
            Self::Accounts => Some(accounts::store()?),
            Self::Trust => Some(trust::path()?),
            // The theme file's path is the app's choice (`--theme`): `MiscSource::theme`.
            Self::Debug => None,
        })
    }
}

const ASK_HELP: &str = "From this usage a leader's call waits up to 60 s for approval in this \
    app. Unattended work is not started.";
const CAP_HELP: &str = "Stop at this usage. No approval passes it.";

const BUDGET_FIELDS: &[Row] = &[
    row("five_hour_ask", "5 h ask", RowKind::Whole, ASK_HELP),
    row("five_hour_cap", "5 h cap", RowKind::Whole, CAP_HELP),
    row("weekly_ask", "Weekly ask", RowKind::Whole, ASK_HELP),
    row("weekly_cap", "Weekly cap", RowKind::Whole, CAP_HELP),
];

const CALL_DEFAULT_FIELDS: &[Row] = &[
    row(
        "call_defaults.model",
        "Default model",
        RowKind::Text,
        "Default model for this account in settings.json (empty: no default). Calling another model needs model_reason and approval.",
    ),
    row(
        "call_defaults.effort",
        "Default effort",
        RowKind::Text,
        "Default effort for this account in settings.json (empty: no default). Calling another effort needs model_reason and approval.",
    ),
];

const ROUTING_FIELDS: &[Row] = &[
    row(
        "tiers",
        "Tiers",
        RowKind::List,
        "Junior and senior routing tiers.",
    ),
    row(
        "enabled",
        "Enabled",
        RowKind::Toggle,
        "Include this agent in auto routing.",
    ),
    row(
        "weight",
        "Weight",
        RowKind::Whole,
        "Higher weights rank first.",
    ),
    row(
        "sandbox",
        "Sandbox",
        RowKind::Choice(&["required", "best-effort", "off"]),
        "",
    ),
    row(
        "limits.five_hour",
        "5 h routing cap",
        RowKind::Whole,
        "Usage percentage.",
    ),
    row(
        "limits.weekly",
        "Weekly routing cap",
        RowKind::Whole,
        "Usage percentage.",
    ),
    row(
        "plan",
        "Plan",
        RowKind::Choice(&[
            "auto",
            "free",
            "pro",
            "pro+",
            "max",
            "business",
            "enterprise",
            "custom",
        ]),
        "",
    ),
    row(
        "monthly_cap",
        "Monthly cap",
        RowKind::Decimal,
        "Monthly AI credits.",
    ),
    row(
        "pace_credits",
        "Credit pace",
        RowKind::Decimal,
        "AI credits per day.",
    ),
    row(
        "overage",
        "Overage",
        RowKind::Toggle,
        "Continue counting usage past 100%.",
    ),
    row(
        "backend",
        "Backend",
        RowKind::Choice(&["llamacpp", "lmstudio"]),
        "",
    ),
    row(
        "routes",
        "Routes",
        RowKind::List,
        "Kinds of work sent to this agent.",
    ),
    row(
        "models",
        "Allowed models",
        RowKind::Text,
        "TOML list of model names.",
    ),
    row(
        "args",
        "Extra arguments",
        RowKind::Text,
        "TOML list of CLI arguments.",
    ),
    row("effort", "Effort", RowKind::Text, ""),
    row("chairs", "Chairs", RowKind::Whole, ""),
    row("role", "Role", RowKind::Text, ""),
    row("default_role", "Default role", RowKind::Text, ""),
    row("max_role", "Maximum role", RowKind::Text, ""),
    row("lock_role", "Lock role", RowKind::Toggle, ""),
    row("roles", "Allowed roles", RowKind::List, ""),
    row(
        "workspace",
        "Workspace lock",
        RowKind::Choice(&["exclusive", "shared"]),
        "",
    ),
    row("timeout", "Idle timeout", RowKind::Text, ""),
    row("hard_timeout", "Hard timeout", RowKind::Text, ""),
    row(
        "mode",
        "Call mode",
        RowKind::Choice(&["sync", "background", "auto"]),
        "",
    ),
    row("session", "Session", RowKind::Text, ""),
    row("max_context", "Maximum context", RowKind::Whole, ""),
    row("on_max_context", "At maximum context", RowKind::Text, ""),
    row(
        "notes",
        "Notes mode",
        RowKind::Choice(&["pointer", "brief", "none"]),
        "",
    ),
    row("reply_lines", "Reply lines", RowKind::Whole, ""),
    row("icon", "Status line icon", RowKind::Text, ""),
    row("label", "Label", RowKind::Text, ""),
    row("adapter", "Adapter", RowKind::Text, ""),
    row("config_dir", "Account directory", RowKind::Text, ""),
];

fn routing_fields(adapter: &str) -> impl Iterator<Item = Row> + '_ {
    ROUTING_FIELDS
        .iter()
        .copied()
        .filter(move |field| match field.key {
            "plan" | "monthly_cap" | "pace_credits" | "overage" => adapter == "copilot",
            "backend" => adapter == "local",
            "limits.five_hour" => Period::FiveHour.supported(adapter),
            "limits.weekly" => Period::Weekly.supported(adapter),
            _ => true,
        })
}

fn budget_field(key: &str) -> Option<(Period, bool)> {
    let (period, suffix) = key.rsplit_once('_')?;
    let period = Period::parse(period).ok()?;
    match suffix {
        "ask" => Some((period, true)),
        "cap" => Some((period, false)),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MiscSource {
    pub tab: MiscTab,
    pub room: Option<PathBuf>,
    /// The theme file the app reads, for the Debug tab.
    pub theme: Option<PathBuf>,
}

pub struct MiscRead {
    pub path: Option<PathBuf>,
    pub data: Result<MiscData, String>,
    watches: Vec<FileWatch>,
    read_at: Instant,
}

impl MiscRead {
    pub fn changed(&self, tab: MiscTab) -> bool {
        // Active temporary overrides can expire without an edit to the room file.
        (tab == MiscTab::Budgets && self.read_at.elapsed() >= Duration::from_secs(30))
            || self
                .watches
                .iter()
                .cloned()
                .any(|mut watch| watch.changed())
    }
}

pub enum MiscData {
    Editable(MiscEditable),
    Entries(Vec<(String, String)>),
}

pub struct MiscEditable {
    pub groups: Vec<MiscGroup>,
    file: MiscFile,
}

enum MiscFile {
    Budgets(Box<BudgetsFile>),
    Debug(Box<settings::TomlFile>),
    Routing {
        room: Option<(PathBuf, Seen)>,
        settings_file: Option<Box<settings::SettingsFile>>,
    },
}

pub struct MiscGroup {
    pub name: String,
    pub note: Option<String>,
    pub rows: Vec<MiscRow>,
}

pub struct MiscRow {
    pub field: Row,
    pub key: String,
    pub value: String,
    pub marker: Option<&'static str>,
    pub note: Option<String>,
    pub editable: bool,
    /// The models the account's plan offers, for the Default model row: the view draws a dropdown
    /// when this is not empty and the text field when it is.
    pub models: Vec<ModelChoice>,
    /// An advanced row: it is on the page because its key is in the file, and it stays there.
    /// Clearing it writes [`Self::default`] instead of removing the key.
    pub advanced: bool,
    /// What clearing an advanced row writes. `None`: no explicit value means the default, so the
    /// key can only be removed by editing the file and clearing is refused.
    pub default: Option<toml::Value>,
}

impl MiscRow {
    /// A row of a page with no advanced settings.
    fn plain(field: Row, key: String, value: String, editable: bool) -> Self {
        Self {
            field,
            key,
            value,
            marker: None,
            note: None,
            editable,
            models: Vec::new(),
            advanced: false,
            default: None,
        }
    }
}

impl MiscSource {
    pub fn read(&self) -> MiscRead {
        let room = self.room.as_deref().map(room_folder);
        let path = if self.tab == MiscTab::Debug {
            self.theme
                .clone()
                .map(Some)
                .context("HOME or XDG_CONFIG_HOME is required to save the theme")
        } else {
            self.tab.path(room.as_deref())
        };
        let mut watches = Vec::new();
        let mut watch = |path| {
            let mut file = FileWatch::new(Some(path));
            file.changed();
            watches.push(file);
        };
        if let Ok(Some(path)) = &path {
            watch(path.clone());
            if self.tab == MiscTab::Budgets {
                watch(path.with_file_name("budgets"));
                if let Ok(path) = trust::path() {
                    watch(path);
                }
            }
        }
        if matches!(self.tab, MiscTab::Budgets | MiscTab::Routing) {
            if let Ok(path) = accounts::store() {
                watch(path);
            }
            if self.tab == MiscTab::Routing
                && let Some(settings_path) = settings::path()
            {
                watch(settings_path);
            }
            if let Some(room) = &room {
                watch(room.join("room.toml"));
                if self.tab == MiscTab::Budgets {
                    watch(room.join("routing.toml"));
                } else if let (Ok(dir), Ok(text)) = (
                    profile::dir(),
                    std::fs::read_to_string(room.join("room.toml")),
                ) && let Ok(Some(name)) = profile::room_profile(&text)
                {
                    watch(dir.join(format!("{name}.toml")));
                }
            }
        }
        let read = (|| {
            let path = path.as_ref().map_err(|error| anyhow!("{error:#}"))?;
            match self.tab {
                MiscTab::Budgets => read_budgets(
                    path.as_deref().context("No budget file path.")?,
                    room.as_deref(),
                )
                .map(MiscData::Editable),
                MiscTab::Routing => read_routing(room.as_deref()).map(MiscData::Editable),
                MiscTab::Debug => {
                    read_debug(path.as_deref().context("No theme path.")?).map(MiscData::Editable)
                }
                MiscTab::Accounts => read_accounts().map(MiscData::Entries),
                MiscTab::Trust => Ok(MiscData::Entries(
                    trust::entries()?
                        .into_iter()
                        .map(|path| (path.display().to_string(), String::new()))
                        .collect(),
                )),
            }
        })();
        MiscRead {
            path: path.ok().flatten(),
            data: read.map_err(|error| format!("{error:#}")),
            watches,
            read_at: Instant::now(),
        }
    }
}

/// The Debug tab's rows: one section, "Debug options". Every future debug switch is a row here
/// and a field of `theme::DebugTheme`.
const DEBUG_FIELDS: &[Row] = &[row(
    "debug.fps_overlay",
    "Show FPS overlay",
    RowKind::Toggle,
    "Draw timings in the bottom right corner. The app draws on demand, so 0 renders/s while idle is right. Also: ROOMIA_FPS=1 at start, Ctrl+Shift+F while using.",
)];

fn read_debug(path: &Path) -> anyhow::Result<MiscEditable> {
    let file = settings::TomlFile::load(path)?;
    let rows: Vec<MiscRow> = shown_rows(DEBUG_FIELDS, settings::THEME_FILE, |key| {
        file.get(key).is_some()
    })
    .into_iter()
    .map(|field| MiscRow {
        advanced: settings::is_advanced(settings::THEME_FILE, field.key),
        // Switching off writes false, and clearing writes false too: the key stays.
        default: Some(toml::Value::Boolean(false)),
        // Anything but a true boolean reads as off.
        ..MiscRow::plain(
            field,
            field.key.to_owned(),
            file.get(field.key)
                .and_then(|item| item.as_bool())
                .unwrap_or(false)
                .to_string(),
            true,
        )
    })
    .collect();
    let note = rows.is_empty().then(|| {
        "No debug option is set. An option appears here once its key is in the theme file; \
         `roomia settings list --all` names them."
            .to_owned()
    });
    Ok(MiscEditable {
        groups: vec![MiscGroup {
            name: "Debug options".into(),
            note,
            rows,
        }],
        file: MiscFile::Debug(Box::new(file)),
    })
}

fn read_accounts() -> anyhow::Result<Vec<(String, String)>> {
    let names = Names::load();
    Ok(accounts::raw()?
        .into_iter()
        .filter_map(|(name, value)| accounts::decode(name, &value))
        .map(|account| {
            let name = names.show(&account.name);
            let label = if name == account.name {
                account.name.clone()
            } else {
                format!("{name} ({})", account.name)
            };
            let detail = format!(
                "{} · {} · {}",
                account.service,
                account.auth,
                account.dir.display()
            );
            (label, detail)
        })
        .collect())
}

fn read_budgets(path: &Path, room: Option<&Path>) -> anyhow::Result<MiscEditable> {
    let file = BudgetsFile::load(path)?;
    let budgets = Budgets::load(room);
    let routing = room.map(route::Settings::load).transpose();
    let mut accounts = BTreeMap::new();
    if let (Some(room), Ok(Some(settings))) = (room, &routing) {
        for instance in instances::quota_instances_or_skip(room, settings, &mut Vec::new()) {
            accounts
                .entry(instance.account_name().to_owned())
                .or_insert_with(|| {
                    (
                        instance.adapter().name().to_owned(),
                        instance.dir().map(Path::to_owned),
                    )
                });
        }
    }
    for account in accounts::all() {
        accounts
            .entry(account.name)
            .or_insert((account.service, Some(account.dir)));
    }
    for adapter in ["claude", "codex", "agy"] {
        let dir = quota::primary_dir(adapter);
        let name = dir
            .as_deref()
            .and_then(|dir| instances::registered_name(adapter, dir))
            .unwrap_or_else(|| adapter.to_owned());
        accounts
            .entry(name)
            .or_insert_with(|| (adapter.to_owned(), dir));
    }
    for name in file.budgets().accounts().chain(budgets.accounts()) {
        accounts.entry(name.to_owned()).or_default();
    }
    let groups = accounts
        .into_iter()
        .map(|(name, (adapter, dir))| {
            let limits = match (room, &routing) {
                (Some(room), Ok(Some(settings))) => {
                    Some(settings.account_limits(room, &adapter, &name, dir.as_deref(), &budgets))
                }
                _ => None,
            };
            let note = budgets
                .error(&name)
                .or_else(|| budgets.warning(&name))
                .map(str::to_owned);
            let rows = BUDGET_FIELDS
                .iter()
                .copied()
                .map(|mut field| {
                    field.unit = "%";
                    let key = format!("{name}.{}", field.key);
                    let value =
                        file.configured(&name, field.key)
                            .map_or_else(String::new, |value| {
                                value
                                    .as_integer()
                                    .map_or_else(|| value.to_string(), |value| value.to_string())
                            });
                    let hint = budget_field(field.key).and_then(|(period, ask)| {
                        if ask {
                            return None;
                        }
                        let cap = budgets.room_override(&name, period)?;
                        let applied = limits.as_ref().and_then(|limits| limits.for_period(period));
                        Some(match applied {
                            Some(limit) => {
                                format!("Room override: {cap}% · Effective cap: {}%", limit.cap)
                            }
                            None => format!("Room override: {cap}% · Effective cap unavailable"),
                        })
                    });
                    MiscRow {
                        note: hint,
                        ..MiscRow::plain(field, key, value, true)
                    }
                })
                .collect();
            MiscGroup { name, note, rows }
        })
        .collect();
    Ok(MiscEditable {
        file: MiscFile::Budgets(Box::new(file)),
        groups,
    })
}

fn read_routing(room: Option<&Path>) -> anyhow::Result<MiscEditable> {
    let registered: Vec<String> = accounts::all()
        .into_iter()
        .map(|account| account.name)
        .collect();
    let accounts = accounts::all();
    read_routing_with(room, settings::path().as_deref(), &registered, &|name| {
        plan_models(name, &accounts)
    })
}

/// The plan and models of one account, for its Default model row.
pub struct AccountModels {
    /// The label the screen shows next to the account name.
    pub plan: Option<String>,
    pub models: Vec<ModelChoice>,
}

impl AccountModels {
    fn note(&self) -> Option<String> {
        let plan = self.plan.as_deref()?;
        (!self.models.is_empty()).then(|| format!("Models of the {plan} plan."))
    }
}

/// What the Default model row offers for `name`: the plan label (the same one the screen shows
/// next to the account name) and the models of that plan. A registered account uses its service
/// as the program. Lists a CLI or catalog prints for free are read here and cached by their
/// adapters; unit tests never run a CLI.
fn plan_models(name: &str, registered: &[accounts::Account]) -> AccountModels {
    let account = registered.iter().find(|account| account.name == name);
    let program = account.map_or_else(|| models::program_of(name), |a| a.service.as_str());
    let plan = plan_label::plan_label(name, Some(program));
    let Some(label) = plan.as_deref() else {
        return AccountModels {
            plan,
            models: Vec::new(),
        };
    };
    let home = Config::default().home;
    let listed = if cfg!(test) {
        None
    } else {
        match program {
            "cursor" => cursor::models(&home),
            "devin" => devin::models(&home),
            "opencode" => opencode::models(&home),
            "codex" => account
                .map(|account| account.dir.clone())
                .or_else(|| roomia_core::quota::primary_dir("codex"))
                .and_then(|dir| codex::model_catalog(&dir))
                .map(|models| models.into_iter().map(|model| model.slug).collect()),
            _ => None,
        }
    };
    AccountModels {
        models: models::models_for_listed(program, label, &listed.unwrap_or_default()),
        plan,
    }
}

/// What clearing an advanced routing row writes: the value that applies while the key is absent
/// (the adapter's ranking, the room's `[calls]` settings), so the key stays in routing.toml.
/// `None` for a key whose absence has no value to write: `models` (an empty list is refused, and
/// absent means any model) and a session set to one job.
fn routing_default(
    key: &str,
    adapter: &str,
    policy: Option<&RoomPolicy>,
) -> Option<toml::Value> {
    let number = |value: u64| toml::Value::Integer(i64::try_from(value).unwrap_or(i64::MAX));
    // The adapter's built-in ranking, not the room's: the room's may be the very value to reset.
    let builtin = route::Settings::default();
    match key {
        "tiers" => builtin.ranking(adapter).map(|(tiers, _, _)| {
            toml::Value::Array(
                tiers
                    .iter()
                    .map(|tier| toml::Value::String(tier.name().to_owned()))
                    .collect(),
            )
        }),
        "weight" => builtin
            .ranking(adapter)
            .map(|(_, _, weight)| toml::Value::Integer(weight)),
        "args" => Some(toml::Value::Array(Vec::new())),
        // No cap: the window's own ceiling.
        "limits.five_hour" | "limits.weekly" => Some(toml::Value::Integer(100)),
        "session" => match &policy?.sessions.continuation {
            Continue::Latest(true) => Some("continue".into()),
            Continue::Latest(false) => Some("fresh".into()),
            Continue::Job(_) => None,
        },
        "max_context" => Some(number(policy?.sessions.max_context)),
        "on_max_context" => Some(
            match policy?.sessions.on_max_context {
                OnMaxContext::FreshSummary => "fresh_summary",
                OnMaxContext::Compact => "compact",
            }
            .into(),
        ),
        "reply_lines" => Some(number(u64::try_from(policy?.prompt.reply_lines).ok()?)),
        _ => None,
    }
}

fn read_routing_with(
    room: Option<&Path>,
    settings_path: Option<&Path>,
    registered_accounts: &[String],
    models_for: &dyn Fn(&str) -> AccountModels,
) -> anyhow::Result<MiscEditable> {
    let settings_file = settings_path
        .map(settings::SettingsFile::load)
        .transpose()?
        .map(Box::new);
    let call_defaults = settings_file
        .as_ref()
        .map(|file| file.settings().call_defaults.clone())
        .unwrap_or_default();

    let (seen, table, routing_settings, markers, mut accounts) = if let Some(room) = room {
        let seen = Seen::read(room)?;
        let table: toml::Table =
            toml::from_str(seen.routing_text()).context("reading routing.toml")?;
        let routing_settings = route::Settings::parse_at(seen.routing_text(), room)?;
        let profile = profile::room_profile(seen.room_text())?
            .map(|name| Profile::load(&name))
            .transpose()?;
        let difference = profile
            .as_ref()
            .map(|profile| custom::compare(room, profile, account_dir))
            .transpose()?;
        let mut accounts: BTreeSet<_> = routing_settings.agents().map(str::to_owned).collect();
        let mut markers = BTreeMap::new();
        if let Some(difference) = difference {
            for (changes, marker) in [
                (difference.custom, "(custom)"),
                (difference.leader, "(leader)"),
            ] {
                for setting in changes {
                    if setting
                        .path
                        .first()
                        .is_some_and(|section| section == "routing")
                    {
                        accounts.insert(setting.path[1].clone());
                        markers.insert(setting.name(), marker);
                    }
                }
            }
        }
        (
            Some((room.to_owned(), seen)),
            Some(table),
            Some(routing_settings),
            markers,
            accounts,
        )
    } else {
        let defaults = route::Settings::default();
        let accounts: BTreeSet<_> = defaults.agents().map(str::to_owned).collect();
        (None, None, None, BTreeMap::new(), accounts)
    };

    for account in registered_accounts {
        accounts.insert(account.clone());
    }
    for account in call_defaults.keys() {
        accounts.insert(account.clone());
    }

    let policy = room.and_then(|room| RoomPolicy::load(room).ok());
    let groups = accounts
        .into_iter()
        .map(|name| {
            let entry = call_defaults.get(&name);
            let mut rows: Vec<MiscRow> = CALL_DEFAULT_FIELDS
                .iter()
                .copied()
                .filter_map(|field| {
                    let sub = field
                        .key
                        .strip_prefix("call_defaults.")
                        .unwrap_or(field.key);
                    let key = format!("call_defaults.{name}.{sub}");
                    let value = match sub {
                        "model" => entry.and_then(|d| d.model.clone()).unwrap_or_default(),
                        "effort" => entry.and_then(|d| d.effort.clone()).unwrap_or_default(),
                        _ => String::new(),
                    };
                    // An advanced row is on the page once settings.json has its key.
                    let advanced = settings::is_advanced(settings::FILE_NAME, &key);
                    if advanced && value.is_empty() {
                        return None;
                    }
                    let account = (sub == "model").then(|| models_for(&name));
                    Some(MiscRow {
                        note: account.as_ref().and_then(|account| account.note()),
                        models: account.map(|account| account.models).unwrap_or_default(),
                        advanced,
                        ..MiscRow::plain(field, key, value, settings_file.is_some())
                    })
                })
                .collect();

            if let Some(settings) = &routing_settings {
                let adapter = settings.adapter(&name);
                let fields = table
                    .as_ref()
                    .and_then(|table| table.get(&name))
                    .and_then(toml::Value::as_table);
                rows.extend(
                    routing_fields(adapter.unwrap_or(&name))
                        .filter_map(|field| {
                            let key = format!("routing.{name}.{}", field.key);
                            let marker = markers.get(&key).copied();
                            let raw = fields.and_then(|fields| match field.key.split_once('.') {
                                Some((parent, child)) => fields.get(parent)?.get(child),
                                None => fields.get(field.key),
                            });
                            // An advanced row is on the page once the agent's table has its key.
                            let advanced = settings::is_advanced(settings::ROUTING_FILE, field.key);
                            if advanced && raw.is_none() {
                                return None;
                            }
                            let value = match (field.key, raw) {
                                ("adapter", _) => adapter.unwrap_or_default().to_owned(),
                                ("config_dir", _) => settings
                                    .config_dir(&name)
                                    .map_or_else(String::new, |dir| dir.display().to_string()),
                                ("models" | "args", Some(raw)) => raw.to_string(),
                                ("monthly_cap" | "pace_credits", Some(raw)) => raw.to_string(),
                                (_, Some(raw)) => room_value(Some(raw)),
                                ("tiers", None) => settings.ranking(&name).map_or_else(
                                    String::new,
                                    |(tiers, _, _)| {
                                        tiers
                                            .iter()
                                            .map(|tier| tier.name())
                                            .collect::<Vec<_>>()
                                            .join(", ")
                                    },
                                ),
                                ("enabled", None) => settings
                                    .ranking(&name)
                                    .is_some_and(|(_, enabled, _)| enabled)
                                    .to_string(),
                                ("weight", None) => settings
                                    .ranking(&name)
                                    .map_or_else(String::new, |(_, _, weight)| weight.to_string()),
                                _ => String::new(),
                            };
                            Some(MiscRow {
                                marker,
                                advanced,
                                default: advanced
                                    .then(|| {
                                        routing_default(
                                            field.key,
                                            adapter.unwrap_or(&name),
                                            policy.as_ref(),
                                        )
                                    })
                                    .flatten(),
                                ..MiscRow::plain(
                                    field,
                                    key,
                                    value,
                                    adapter.is_some()
                                        && !matches!(field.key, "adapter" | "config_dir"),
                                )
                            })
                        })
                        .filter(|row| adapter.is_some() || row.marker.is_some()),
                );
            }
            MiscGroup {
                name,
                note: None,
                rows,
            }
        })
        .collect();
    Ok(MiscEditable {
        file: MiscFile::Routing {
            room: seen,
            settings_file,
        },
        groups,
    })
}

/// A single row edit. An empty optional value removes the override.
#[derive(Clone, Debug, PartialEq)]
pub struct MiscAction {
    pub key: String,
    pub value: Option<toml::Value>,
}

impl MiscAction {
    pub fn from_text(tab: MiscTab, key: &str, row: Row, text: &str) -> anyhow::Result<Self> {
        let text = text.trim();
        let value = match (tab, row.key, text.is_empty()) {
            (_, _, true) if row.kind != RowKind::List => None,
            (MiscTab::Routing, "args" | "models", _) => {
                let value = leader::value_from_text(text);
                ensure!(
                    value
                        .as_array()
                        .is_some_and(|items| items.iter().all(toml::Value::is_str)),
                    "Enter a TOML array of strings, for example [\"first\", \"second\"]."
                );
                Some(value)
            }
            _ if row.kind == RowKind::Whole => Some(toml::Value::Integer(
                text.parse().context("Enter a whole number.")?,
            )),
            _ => Some(
                Value::parse(row.kind, text)
                    .map_err(|error| anyhow!(error))?
                    .to_toml_value(),
            ),
        };
        Ok(Self {
            key: key.to_owned(),
            value,
        })
    }

    /// Saves the edit. Clearing an advanced row writes its default and keeps the key, so the row
    /// does not disappear; where there is no default to write, clearing is refused.
    pub fn run(&self, page: &MiscEditable, keep_mine: bool) -> anyhow::Result<()> {
        if self.value.is_none()
            && let Some(row) = page
                .groups
                .iter()
                .flat_map(|group| &group.rows)
                .find(|row| row.key == self.key && row.advanced)
        {
            let value = row.default.clone().with_context(|| {
                format!(
                    "{} has no value to write in place of its default. To remove the key, edit the file.",
                    row.field.label
                )
            })?;
            return Self {
                key: self.key.clone(),
                value: Some(value),
            }
            .write(page, keep_mine);
        }
        self.write(page, keep_mine)
    }

    fn write(&self, page: &MiscEditable, keep_mine: bool) -> anyhow::Result<()> {
        match &page.file {
            MiscFile::Debug(file) => {
                let mut file = if keep_mine {
                    settings::TomlFile::load(file.path())?
                } else {
                    (**file).clone()
                };
                let check = |text: &str| crate::theme::Theme::parse(text).map(drop);
                match &self.value {
                    Some(toml::Value::Boolean(flag)) => file.set(&self.key, (*flag).into(), check),
                    Some(_) => Err(SaveError::Invalid("Use true or false.".into())),
                    None => file.unset(&self.key, check),
                }?;
                Ok(())
            }
            MiscFile::Budgets(file) => {
                let mut file = if keep_mine {
                    BudgetsFile::load(file.path())?
                } else {
                    (**file).clone()
                };
                self.save_budget(&mut file)
            }
            MiscFile::Routing {
                room,
                settings_file,
            } => {
                if self.key.starts_with("call_defaults.") {
                    let file = settings_file
                        .as_deref()
                        .context("HOME or XDG_CONFIG_HOME is required to save settings.json")?;
                    let mut file = if keep_mine {
                        settings::SettingsFile::load(file.path())?
                    } else {
                        file.clone()
                    };
                    if let Some(value) = &self.value {
                        let text = value
                            .as_str()
                            .context("Default model and effort must be text.")?;
                        file.set(&self.key, serde_json::Value::String(text.to_owned()))?;
                    } else {
                        file.unset(&self.key)?;
                    }
                    return Ok(());
                }
                let (room, seen) = room
                    .as_ref()
                    .context("No room selected in the main window.")?;
                let fresh;
                let seen = if keep_mine {
                    fresh = Seen::read(room)?;
                    &fresh
                } else {
                    seen
                };
                if let Some(value) = &self.value {
                    custom::set_one(room, &self.key, value.clone(), seen, custom::BY_APP)?;
                } else {
                    custom::unset_routing(room, &self.key, seen, custom::BY_APP)?;
                }
                if let Some(profile) = leader::room_profile_of(room)? {
                    let difference = custom::compare(room, &profile, account_dir)?;
                    custom::record(room, &difference)?;
                }
                Ok(())
            }
        }
    }

    fn save_budget(&self, file: &mut BudgetsFile) -> anyhow::Result<()> {
        if file.changed_on_disk()? {
            return Err(SaveError::ChangedOnDisk.into());
        }
        let (account, field) = self.key.split_once('.').context("Missing budget field.")?;
        let (period, editing_ask) = budget_field(field).context("Unknown budget field.")?;
        let percent = |suffix, editing| {
            let key = format!("{}_{suffix}", period.key());
            let integer = if editing {
                self.value.as_ref().map(toml::Value::as_integer)
            } else {
                file.configured(account, &key)
                    .map(toml_edit::Value::as_integer)
            };
            integer.map(|value| budget_percent(&key, value)).transpose()
        };
        let ask = percent("ask", editing_ask)?;
        let cap = percent("cap", !editing_ask)?;
        file.set_window(account, period, ask, cap)?;
        Ok(())
    }
}

fn budget_percent(key: &str, value: Option<i64>) -> anyhow::Result<u8> {
    value
        .and_then(|value| u8::try_from(value).ok())
        .with_context(|| format!("{key} must be an integer from 1 to 100"))
}

#[cfg(test)]
mod tests {
    use std::{env, fs, os::unix::fs::PermissionsExt, process::Command};

    use super::*;

    #[test]
    fn misc_field_lists_cover_budget_windows_and_applicable_routing_options() {
        assert_eq!(
            BUDGET_FIELDS.iter().map(|row| row.key).collect::<Vec<_>>(),
            ["five_hour_ask", "five_hour_cap", "weekly_ask", "weekly_cap"]
        );
        assert_eq!(
            budget_field("five_hour_ask"),
            Some((Period::FiveHour, true))
        );
        assert_eq!(budget_field("weekly_cap"), Some((Period::Weekly, false)));
        assert_eq!(budget_field("weekly_other"), None);

        let keys = |adapter| {
            routing_fields(adapter)
                .map(|row| row.key)
                .collect::<BTreeSet<_>>()
        };
        let codex = keys("codex");
        assert_eq!(codex.len(), routing_fields("codex").count());
        assert!(codex.contains("limits.five_hour") && codex.contains("sandbox"));
        assert!(!codex.contains("model"));
        assert!(!codex.contains("plan"));
        assert!(keys("copilot").contains("plan"));
        assert!(keys("local").contains("backend"));
        assert!(!keys("agy").contains("limits.five_hour"));
    }

    #[test]
    fn misc_row_input_preserves_signed_weights_and_literal_arguments() -> anyhow::Result<()> {
        let field = |key| {
            ROUTING_FIELDS
                .iter()
                .find(|row| row.key == key)
                .copied()
                .unwrap()
        };
        let routing = |key, text| MiscAction::from_text(MiscTab::Routing, key, field(key), text);
        assert_eq!(
            routing("weight", "-3")?.value,
            Some(toml::Value::Integer(-3))
        );
        assert!(routing("weight", "9223372036854775808").is_err());
        assert!(routing("args", "[1]").is_err());
        let args = routing("args", r#"["a,b", "two words"]"#)?.value.unwrap();
        assert_eq!(
            args.as_array()
                .unwrap()
                .iter()
                .filter_map(toml::Value::as_str)
                .collect::<Vec<_>>(),
            ["a,b", "two words"]
        );
        assert_eq!(routing("effort", "")?.value, None);
        assert!(budget_percent("weekly_cap", Some(-1)).is_err());
        assert!(budget_percent("weekly_cap", Some(256)).is_err());
        Ok(())
    }

    #[test]
    fn budget_edits_validate_against_the_other_value_in_the_window() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("budgets.toml");
        let mut file = BudgetsFile::load(&path)?;
        let cap = |value| MiscAction {
            key: "codex.weekly_cap".into(),
            value: Some(toml::Value::Integer(value)),
        };
        let ask = |value| MiscAction {
            key: "codex.weekly_ask".into(),
            value: Some(toml::Value::Integer(value)),
        };
        assert!(
            ask(1)
                .save_budget(&mut file)
                .unwrap_err()
                .to_string()
                .contains("requires")
        );
        cap(70).save_budget(&mut file)?;
        let error = ask(70).save_budget(&mut file).unwrap_err();
        assert!(format!("{error:#}").contains("must be less than"));
        ask(69).save_budget(&mut file)?;
        assert!(cap(101).save_budget(&mut file).is_err());
        assert_eq!(file.budgets().ask("codex", Period::Weekly), Some(69));
        assert_eq!(file.budgets().cap("codex", Period::Weekly), Some(70));
        Ok(())
    }

    #[test]
    fn routing_marks_profile_differences_and_refuses_a_stale_edit() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let profile = Profile::load(profile::STANDARD)?;
        let rendered = profile.render(dir.path(), |_| Ok(None))?;
        std::fs::write(dir.path().join("room.toml"), rendered.room)?;
        std::fs::write(dir.path().join("routing.toml"), rendered.routing)?;
        let action = MiscAction {
            key: "routing.codex.weight".into(),
            value: Some(toml::Value::Integer(13)),
        };
        let page = read_routing_with(Some(dir.path()), None, &[], &no_models)?;
        action.run(&page, false)?;
        let error = action.run(&page, false).unwrap_err();
        assert!(custom::changed_on_disk(&error), "{error:#}");
        let fresh = read_routing_with(Some(dir.path()), None, &[], &no_models)?;
        let row = fresh
            .groups
            .iter()
            .flat_map(|group| &group.rows)
            .find(|row| row.key == action.key)
            .unwrap();
        assert_eq!(row.marker, Some("(custom)"));
        assert_eq!(row.value, "13");
        Ok(())
    }

    fn no_models(_: &str) -> AccountModels {
        AccountModels {
            plan: None,
            models: Vec::new(),
        }
    }

    /// What the app builds, with the plan table instead of the account registry and no CLI.
    fn table_models(name: &str) -> AccountModels {
        let plan = roomia_core::plans::plan_label(name, None);
        let models = plan
            .as_deref()
            .map(|plan| models::models_for(name, plan))
            .unwrap_or_default();
        AccountModels { plan, models }
    }

    fn model_row<'a>(page: &'a MiscEditable, account: &str) -> &'a MiscRow {
        let key = format!("call_defaults.{account}.model");
        page.groups
            .iter()
            .flat_map(|group| &group.rows)
            .find(|row| row.key == key)
            .unwrap()
    }

    #[test]
    fn the_model_row_has_a_dropdown_when_the_plan_lists_models_and_a_text_field_otherwise()
    -> anyhow::Result<()> {
        use crate::state::model_menu::{ModelEntry, ModelMenu};

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("settings.json");
        let registered = vec!["mystery".to_owned()];
        let page = read_routing_with(None, Some(&path), &registered, &table_models)?;

        // agy is on the AI Pro plan: its list has the Carbon tier.
        let agy = model_row(&page, "agy");
        assert_eq!(agy.note.as_deref(), Some("Models of the AI Pro plan."));
        let menu = ModelMenu::new(&agy.models, &agy.value).expect("a dropdown");
        assert!(menu.entries().iter().any(|entry| matches!(
            entry,
            ModelEntry::Model(model) if model.id == "gemini-4-carbon-high"
        )));
        // A free account lists no paid-only model.
        let opencode = model_row(&page, "opencode");
        assert!(!opencode.models.is_empty());
        assert!(opencode.models.iter().all(|model| model.free == Some(true)));
        // An account the table does not know keeps the text field.
        let mystery = model_row(&page, "mystery");
        assert!(mystery.models.is_empty());
        assert_eq!(ModelMenu::new(&mystery.models, &mystery.value), None);
        assert_eq!(mystery.note, None);
        // The effort row is advanced: not on the page until settings.json has its key, and
        // never a model list.
        assert!(
            page.groups
                .iter()
                .flat_map(|group| &group.rows)
                .all(|row| row.key != "call_defaults.agy.effort")
        );
        std::fs::write(&path, r#"{"call_defaults": {"agy": {"effort": "low"}}}"#)?;
        let page = read_routing_with(None, Some(&path), &registered, &table_models)?;
        let effort = page
            .groups
            .iter()
            .flat_map(|group| &group.rows)
            .find(|row| row.key == "call_defaults.agy.effort")
            .unwrap();
        assert!(effort.models.is_empty() && effort.advanced);
        Ok(())
    }

    #[test]
    fn a_picked_model_round_trips_through_settings_json_and_a_custom_one_is_kept()
    -> anyhow::Result<()> {
        use crate::state::model_menu::{ModelMenu, ModelPick};

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("settings.json");
        let page = read_routing_with(None, Some(&path), &[], &table_models)?;
        let row = model_row(&page, "agy");
        let menu = ModelMenu::new(&row.models, &row.value).unwrap();
        let carbon = (0..menu.entries().len())
            .find(|index| menu.pick(*index) == Some(ModelPick::Save("gemini-4-carbon-high".into())))
            .unwrap();
        let Some(ModelPick::Save(text)) = menu.pick(carbon) else {
            panic!("a model saves its id");
        };
        MiscAction::from_text(MiscTab::Routing, &row.key, row.field, &text)?.run(&page, false)?;
        let saved = settings::SettingsFile::load(&path)?;
        assert_eq!(
            saved.settings().call_defaults["agy"].model.as_deref(),
            Some("gemini-4-carbon-high")
        );

        // The page reads it back as the selected entry.
        let page = read_routing_with(None, Some(&path), &[], &table_models)?;
        let row = model_row(&page, "agy");
        assert_eq!(row.value, "gemini-4-carbon-high");
        let menu = ModelMenu::new(&row.models, &row.value).unwrap();
        assert_eq!(menu.shown().0, "Gemini 4 Carbon (high)");

        // Text typed under "Other..." goes through the same validation and path.
        MiscAction::from_text(MiscTab::Routing, &row.key, row.field, "  my-model  ")?
            .run(&page, false)?;
        let page = read_routing_with(None, Some(&path), &[], &table_models)?;
        let row = model_row(&page, "agy");
        assert_eq!(row.value, "my-model");
        let menu = ModelMenu::new(&row.models, &row.value).unwrap();
        assert_eq!(menu.shown(), ("my-model (custom)".to_owned(), false));

        // "No default" removes the key.
        let Some(ModelPick::Save(none)) = menu.pick(0) else {
            panic!("no default saves empty text");
        };
        MiscAction::from_text(MiscTab::Routing, &row.key, row.field, &none)?.run(&page, false)?;
        let saved = settings::SettingsFile::load(&path)?;
        // The account's entry may go with it when nothing else is set.
        assert!(
            saved
                .settings()
                .call_defaults
                .get("agy")
                .is_none_or(|entry| entry.model.is_none())
        );
        Ok(())
    }

    #[test]
    fn routing_editor_shows_one_chip_per_account_and_writes_call_defaults() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let settings_path = dir.path().join("settings.json");
        let registered = vec!["claude2".to_owned(), "claude3".to_owned()];
        let page = read_routing_with(None, Some(&settings_path), &registered, &no_models)?;
        let chips: Vec<&str> = page
            .groups
            .iter()
            .map(|group| group.name.as_str())
            .collect();
        for account in ["claude", "claude2", "claude3", "codex", "agy"] {
            assert!(
                chips.contains(&account),
                "missing chip for {account}: {chips:?}"
            );
        }
        let claude2 = page
            .groups
            .iter()
            .find(|group| group.name == "claude2")
            .unwrap();
        let model_row = claude2
            .rows
            .iter()
            .find(|row| row.key == "call_defaults.claude2.model")
            .unwrap();
        // The effort row is advanced: it is not on the page until settings.json has its key.
        assert!(
            claude2
                .rows
                .iter()
                .all(|row| row.key != "call_defaults.claude2.effort")
        );
        let effort_row = MiscRow::plain(
            CALL_DEFAULT_FIELDS[1],
            "call_defaults.claude2.effort".into(),
            String::new(),
            true,
        );
        assert!(model_row.editable);
        assert_eq!(model_row.value, "");

        let set_model =
            MiscAction::from_text(MiscTab::Routing, &model_row.key, model_row.field, "sonnet")?;
        set_model.run(&page, false)?;
        // Second save against the same snapshot sees the disk change.
        let stale = set_model.run(&page, false).unwrap_err();
        assert!(custom::changed_on_disk(&stale), "{stale:#}");

        let page = read_routing_with(None, Some(&settings_path), &registered, &no_models)?;
        let set_effort =
            MiscAction::from_text(MiscTab::Routing, &effort_row.key, effort_row.field, "high")?;
        set_effort.run(&page, false)?;

        let saved = settings::SettingsFile::load(&settings_path)?;
        assert_eq!(
            saved.settings().call_defaults["claude2"],
            settings::CallDefault {
                model: Some("sonnet".into()),
                effort: Some("high".into()),
            }
        );

        // Clearing a field with empty text unsets it.
        let page = read_routing_with(None, Some(&settings_path), &registered, &no_models)?;
        let clear_model = MiscAction::from_text(
            MiscTab::Routing,
            "call_defaults.claude2.model",
            model_row.field,
            "",
        )?;
        clear_model.run(&page, false)?;
        let saved = settings::SettingsFile::load(&settings_path)?;
        assert_eq!(saved.settings().call_defaults["claude2"].model, None);
        assert_eq!(
            saved.settings().call_defaults["claude2"].effort.as_deref(),
            Some("high")
        );
        Ok(())
    }

    #[test]
    fn the_debug_switch_round_trips_through_the_theme_file_and_a_bad_value_reads_off() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("theme.toml");
        let source = MiscSource {
            tab: MiscTab::Debug,
            room: None,
            theme: Some(path.clone()),
        };
        let value = |source: &MiscSource| {
            let read = source.read();
            let Ok(MiscData::Editable(page)) = read.data else {
                panic!("the debug tab did not read");
            };
            assert_eq!(page.groups[0].name, "Debug options");
            (page.groups[0].rows[0].value.clone(), page)
        };
        // No file: the switch is advanced, so the tab has no row and says why.
        let read = source.read();
        let Ok(MiscData::Editable(empty)) = read.data else {
            panic!("the debug tab did not read");
        };
        assert!(empty.groups[0].rows.is_empty());
        assert!(empty.groups[0].note.is_some());
        // The key in the file shows the row, off.
        std::fs::write(&path, "[debug]\nfps_overlay = false\n").unwrap();
        let (off, page) = value(&source);
        assert_eq!(off, "false");
        let on = MiscAction {
            key: "debug.fps_overlay".into(),
            value: Some(toml::Value::Boolean(true)),
        };
        on.run(&page, false).unwrap();
        assert!(
            crate::theme::Theme::parse(&std::fs::read_to_string(&path).unwrap())
                .unwrap()
                .debug
                .fps_overlay
        );
        let (now, page) = value(&source);
        assert_eq!(now, "true");
        let off_again = MiscAction {
            key: "debug.fps_overlay".into(),
            value: Some(toml::Value::Boolean(false)),
        };
        off_again.run(&page, false).unwrap();
        assert_eq!(value(&source).0, "false");
        // A bad value reads as off, in the row and in the theme.
        std::fs::write(&path, "[debug]\nfps_overlay = \"yes\"\n").unwrap();
        assert_eq!(value(&source).0, "false");
        assert!(
            !crate::theme::Theme::parse("[debug]\nfps_overlay = 3\n")
                .unwrap()
                .debug
                .fps_overlay
        );
        assert!(!crate::theme::Theme::default().debug.fps_overlay);
    }

    #[test]
    fn general_rows_follow_core_fields() {
        let rows = every_general_row();
        assert_eq!(rows.len(), settings::FIELDS.len() - 1);
        assert!(find_row(Page::General, THEME_FILE_KEY).is_none());
        let tab = find_row(Page::General, "startup.tab").unwrap();
        assert_eq!(tab.kind, RowKind::Choice(&["leader", "jobs", "memory"]));
        assert!(find_row(Page::General, "startup.room").unwrap().restart);
        assert_eq!(find_row(Page::General, "poll.room_ms").unwrap().unit, "ms");
        assert_eq!(general_value(&Settings::default(), "poll.room_ms"), "1000");
        assert_eq!(general_value(&Settings::default(), "startup.tab"), "leader");
        assert_eq!(
            general_value(&Settings::default(), "close.confirm_running"),
            "true"
        );
    }

    #[test]
    fn appearance_rows_name_real_theme_keys_and_values_survive_a_write() {
        let theme = Theme::default();
        // Icon styles have no value until the theme sets one; the icon job's default applies.
        assert_eq!(appearance_value(&theme, ICONS_KEY), "");
        let mut theme = theme;
        assert_eq!(APPEARANCE[0].key, THEME_FILE_KEY);
        for agent in ICON_AGENTS {
            theme
                .icons
                .insert(agent.to_owned(), crate::theme::IconStyle::Ai);
        }
        assert_eq!(appearance_value(&theme, ICONS_KEY), "ai");
        for row in APPEARANCE[1..].iter().filter(|row| row.key != ICONS_KEY) {
            assert!(
                !appearance_value(&theme, row.key).is_empty(),
                "{} has no value",
                row.key
            );
            // Writing the shown value back gives a theme that parses to the same value.
            let value = Value::parse(row.kind, &appearance_value(&theme, row.key)).unwrap();
            let mut document = toml_edit::DocumentMut::new();
            let (table, key) = row.key.split_once('.').unwrap_or(("", row.key));
            if table.is_empty() {
                document[key] = toml_edit::value(value.to_toml());
            } else {
                document[table][key] = toml_edit::value(value.to_toml());
            }
            let back = Theme::parse(&document.to_string())
                .unwrap_or_else(|error| panic!("{}: {error}", row.key));
            assert_eq!(
                appearance_value(&back, row.key),
                appearance_value(&theme, row.key),
                "{}",
                row.key
            );
        }
        assert_eq!(appearance_value(&theme, "transparency.opacity"), "0.88");
        assert_eq!(
            appearance_value(&theme, "layout.tabs"),
            "leader, jobs, memory, project"
        );
    }

    fn theme_check(text: &str) -> Result<(), String> {
        crate::theme::Theme::parse(text).map(drop)
    }

    fn toml_check(text: &str) -> Result<(), String> {
        toml::from_str::<toml::Table>(text)
            .map(drop)
            .map_err(|error| error.to_string())
    }

    fn keys(rows: &[Row]) -> Vec<&'static str> {
        rows.iter().map(|row| row.key).collect()
    }

    /// A room with the standard profile's files, for the routing page.
    fn standard_room(dir: &Path) -> anyhow::Result<()> {
        let profile = Profile::load(profile::STANDARD)?;
        let rendered = profile.render(dir, |_| Ok(None))?;
        std::fs::write(dir.join("room.toml"), rendered.room)?;
        std::fs::write(dir.join("routing.toml"), rendered.routing)?;
        Ok(())
    }

    fn routing_row<'a>(page: &'a MiscEditable, key: &str) -> Option<&'a MiscRow> {
        page.groups
            .iter()
            .flat_map(|group| &group.rows)
            .find(|row| row.key == key)
    }

    #[test]
    fn the_default_pages_list_no_advanced_row() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let general = general_rows(None);
        assert!(
            general
                .iter()
                .all(|row| !settings::is_advanced(settings::FILE_NAME, row.key))
        );
        // A settings.json that does not name an advanced key shows none either.
        let path = dir.path().join("settings.json");
        std::fs::write(&path, r#"{"startup": {"tab": "jobs"}}"#)?;
        let file = SettingsFile::load(&path)?;
        assert_eq!(keys(&general_rows(Some(&file))), keys(&general));
        let appearance = appearance_rows(None);
        assert!(
            appearance
                .iter()
                .all(|row| !settings::is_advanced(settings::THEME_FILE, row.key))
        );
        let performance = performance_rows(None);
        assert!(
            performance
                .iter()
                .all(|row| !settings::is_advanced(settings::HARDWARE_FILE, row.key))
        );
        assert_eq!(
            keys(&performance),
            [
                "level",
                "custom.motion.animations",
                "custom.effects.shadows",
                "custom.terminal.scrollback"
            ]
        );
        // Routing: an agent's rows are the default ones.
        standard_room(dir.path())?;
        let page = read_routing_with(Some(dir.path()), None, &[], &no_models)?;
        for row in page.groups.iter().flat_map(|group| &group.rows) {
            assert!(!row.advanced, "{} is advanced and shown", row.key);
        }
        for key in ["tiers", "weight", "limits.five_hour", "args", "models"] {
            assert!(
                routing_row(&page, &format!("routing.codex.{key}")).is_none(),
                "{key}"
            );
        }
        assert!(routing_row(&page, "routing.codex.enabled").is_some());
        assert!(routing_row(&page, "call_defaults.codex.model").is_some());
        assert!(routing_row(&page, "call_defaults.codex.effort").is_none());
        // The Debug tab has its one switch hidden.
        let source = MiscSource {
            tab: MiscTab::Debug,
            room: None,
            theme: Some(dir.path().join("theme.toml")),
        };
        let Ok(MiscData::Editable(debug)) = source.read().data else {
            panic!("the debug tab did not read");
        };
        assert!(debug.groups[0].rows.is_empty());
        Ok(())
    }

    #[test]
    fn a_key_in_the_file_shows_its_advanced_row_and_a_removed_key_hides_it() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("settings.json");
        std::fs::write(&path, r#"{"poll": {"room_ms": 1500}, "roomia_binary": ""}"#)?;
        let file = SettingsFile::load(&path)?;
        let shown = general_rows(Some(&file));
        for key in ["poll.room_ms", "roomia_binary"] {
            assert!(keys(&shown).contains(&key), "{key}");
        }
        assert!(!keys(&shown).contains(&"poll.files_ms"));
        assert_eq!(shown.len(), general_rows(None).len() + 2);
        // The row is a normal one: its value is the file's.
        let settings = file.settings();
        assert_eq!(general_value(settings, "poll.room_ms"), "1500");

        let theme = dir.path().join("theme.toml");
        std::fs::write(&theme, "[graph]\nlens = 0.3\n[layout]\ntop_cards = []\n")?;
        let file = TomlFile::load(&theme)?;
        let shown = keys(&appearance_rows(Some(&file)));
        assert!(shown.contains(&"graph.lens") && shown.contains(&"layout.top_cards"));
        assert_eq!(shown.len(), keys(&appearance_rows(None)).len() + 2);

        let hardware_path = dir.path().join("hardware.toml");
        std::fs::write(&hardware_path, "[custom]\ngraph.label_limit = 42\n")?;
        let file = TomlFile::load(&hardware_path)?;
        let shown = keys(&performance_rows(Some(&file)));
        assert!(shown.contains(&"custom.graph.label_limit"));
        assert!(!shown.contains(&"custom.memory.body_cache"));

        // routing.toml: a key in an agent's table shows that row for that agent only.
        standard_room(dir.path())?;
        let page = read_routing_with(Some(dir.path()), None, &[], &no_models)?;
        let action = MiscAction {
            key: "routing.codex.weight".into(),
            value: Some(toml::Value::Integer(13)),
        };
        action.run(&page, false)?;
        let page = read_routing_with(Some(dir.path()), None, &[], &no_models)?;
        let row = routing_row(&page, "routing.codex.weight").unwrap();
        assert!(row.advanced && row.editable);
        assert_eq!(row.value, "13");
        assert!(routing_row(&page, "routing.claude.weight").is_none());
        // settings.json: an effort for an account shows its effort row.
        std::fs::write(&path, r#"{"call_defaults": {"codex": {"effort": "high"}}}"#)?;
        let page = read_routing_with(Some(dir.path()), Some(&path), &[], &no_models)?;
        let row = routing_row(&page, "call_defaults.codex.effort").unwrap();
        assert!(row.advanced);
        assert_eq!(row.value, "high");
        assert!(routing_row(&page, "call_defaults.claude.effort").is_none());
        Ok(())
    }

    #[test]
    fn switching_a_boolean_off_keeps_its_key_as_false_and_the_row() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        // General: the toggle sets false; the key is there and the row is listed.
        let path = dir.path().join("settings.json");
        let mut file = SettingsFile::load(&path)?;
        file.set("close.confirm_running", false.into())?;
        let file = SettingsFile::load(&path)?;
        assert_eq!(
            file.explicit("close.confirm_running"),
            Some(&serde_json::Value::Bool(false))
        );
        assert!(keys(&general_rows(Some(&file))).contains(&"close.confirm_running"));
        // Debug (advanced): on, then off through the same action the toggle runs.
        let theme = dir.path().join("theme.toml");
        std::fs::write(&theme, "[debug]\nfps_overlay = true\n")?;
        let source = MiscSource {
            tab: MiscTab::Debug,
            room: None,
            theme: Some(theme.clone()),
        };
        let Ok(MiscData::Editable(page)) = source.read().data else {
            panic!("the debug tab did not read");
        };
        MiscAction::from_text(MiscTab::Debug, "debug.fps_overlay", DEBUG_FIELDS[0], "false")?
            .run(&page, false)?;
        let text = std::fs::read_to_string(&theme)?;
        assert!(text.contains("fps_overlay = false"), "{text}");
        let Ok(MiscData::Editable(page)) = source.read().data else {
            panic!("the debug tab did not read");
        };
        assert_eq!(page.groups[0].rows.len(), 1);
        assert_eq!(page.groups[0].rows[0].value, "false");
        // Clearing the switch writes false too; the key stays.
        MiscAction::from_text(MiscTab::Debug, "debug.fps_overlay", DEBUG_FIELDS[0], "")?
            .run(&page, false)?;
        assert!(std::fs::read_to_string(&theme)?.contains("fps_overlay = false"));
        Ok(())
    }

    #[test]
    fn resetting_an_advanced_row_writes_its_default_and_keeps_the_row() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        // General.
        let path = dir.path().join("settings.json");
        std::fs::write(&path, r#"{"poll": {"room_ms": 1500}, "posture": {"conserve": "x"}}"#)?;
        for (key, expected) in [
            ("poll.room_ms", serde_json::json!(1000)),
            ("posture.conserve", serde_json::json!("")),
        ] {
            let Ok(Change::Set(value)) = reset_change(Page::General, key, None) else {
                panic!("{key} resets to its default");
            };
            let mut file = SettingsFile::load(&path)?;
            file.set(key, value.to_json())?;
            let file = SettingsFile::load(&path)?;
            assert_eq!(file.explicit(key), Some(&expected), "{key}");
            assert!(keys(&general_rows(Some(&file))).contains(&key), "{key}");
        }
        // A row that is not advanced still loses its key.
        assert_eq!(
            reset_change(Page::General, "startup.tab", None),
            Ok(Change::Reset)
        );

        // Appearance.
        let theme = dir.path().join("theme.toml");
        std::fs::write(&theme, "[graph]\nlens = 0.2\n")?;
        let Ok(Change::Set(value)) = reset_change(Page::Appearance, "graph.lens", None) else {
            panic!("graph.lens resets to its default");
        };
        let mut file = TomlFile::load(&theme)?;
        file.set("graph.lens", value.to_toml(), theme_check)?;
        let file = TomlFile::load(&theme)?;
        assert_eq!(appearance_value(&Theme::parse(file.text()).unwrap(), "graph.lens"), "0.6");
        assert!(keys(&appearance_rows(Some(&file))).contains(&"graph.lens"));
        assert_eq!(
            reset_change(Page::Appearance, "layout.tabs", None),
            Ok(Change::Reset)
        );

        // Performance: the level's own value, here Light's.
        let hardware_path = dir.path().join("hardware.toml");
        std::fs::write(
            &hardware_path,
            "level = \"light\"\n[custom]\ngraph.label_limit = 42\n",
        )?;
        let text = std::fs::read_to_string(&hardware_path)?;
        let Ok(Change::Set(value)) =
            reset_change(Page::Performance, "custom.graph.label_limit", Some(&text))
        else {
            panic!("label_limit resets to the level's value");
        };
        let mut file = TomlFile::load(&hardware_path)?;
        file.set("custom.graph.label_limit", value.to_toml(), toml_check)?;
        let file = TomlFile::load(&hardware_path)?;
        assert_eq!(hardware::parse(file.text()).knobs.graph_label_limit, 60);
        assert!(file.get("custom.graph.label_limit").is_some());
        assert!(keys(&performance_rows(Some(&file))).contains(&"custom.graph.label_limit"));
        assert_eq!(
            reset_change(Page::Performance, "custom.terminal.scrollback", Some(&text)),
            Ok(Change::Reset)
        );

        // Routing: clearing writes the default.
        standard_room(dir.path())?;
        let set = |key: &str, value: toml::Value| -> anyhow::Result<()> {
            let page = read_routing_with(Some(dir.path()), None, &[], &no_models)?;
            MiscAction {
                key: key.into(),
                value: Some(value),
            }
            .run(&page, false)
        };
        set("routing.codex.weight", toml::Value::Integer(13))?;
        set("routing.codex.args", vec!["--search".to_owned()].into())?;
        set("routing.codex.limits.weekly", toml::Value::Integer(40))?;
        set("routing.codex.models", vec!["gpt".to_owned()].into())?;
        let default_weight = route::Settings::default().ranking("codex").unwrap().2;
        for (key, expected) in [
            ("weight", toml::Value::Integer(default_weight)),
            ("args", toml::Value::Array(Vec::new())),
            ("limits.weekly", toml::Value::Integer(100)),
        ] {
            let page = read_routing_with(Some(dir.path()), None, &[], &no_models)?;
            let key = format!("routing.codex.{key}");
            let row = routing_row(&page, &key).unwrap();
            let clear = MiscAction::from_text(MiscTab::Routing, &key, row.field, "")?;
            assert_eq!(clear.value, None);
            clear.run(&page, false)?;
            let page = read_routing_with(Some(dir.path()), None, &[], &no_models)?;
            assert!(routing_row(&page, &key).is_some(), "{key} left the page");
            let table: toml::Table =
                toml::from_str(&std::fs::read_to_string(dir.path().join("routing.toml"))?)?;
            let value = key
                .strip_prefix("routing.codex.")
                .unwrap()
                .split('.')
                .try_fold(table.get("codex").unwrap(), |value, part| value.get(part));
            assert_eq!(value, Some(&expected), "{key}");
        }
        // `models` has no explicit default: clearing is refused and the key stays.
        let page = read_routing_with(Some(dir.path()), None, &[], &no_models)?;
        let row = routing_row(&page, "routing.codex.models").unwrap();
        let clear = MiscAction::from_text(MiscTab::Routing, &row.key, row.field, "")?;
        let error = clear.run(&page, false).unwrap_err();
        assert!(format!("{error:#}").contains("edit the file"), "{error:#}");
        let page = read_routing_with(Some(dir.path()), None, &[], &no_models)?;
        assert!(routing_row(&page, "routing.codex.models").is_some());
        // An account default effort cannot be written empty either.
        let settings_path = dir.path().join("effort.json");
        std::fs::write(&settings_path, r#"{"call_defaults": {"codex": {"effort": "high"}}}"#)?;
        let page = read_routing_with(Some(dir.path()), Some(&settings_path), &[], &no_models)?;
        let row = routing_row(&page, "call_defaults.codex.effort").unwrap();
        let clear = MiscAction::from_text(MiscTab::Routing, &row.key, row.field, "")?;
        assert!(clear.run(&page, false).is_err());
        let saved = SettingsFile::load(&settings_path)?;
        assert_eq!(
            saved.settings().call_defaults["codex"].effort.as_deref(),
            Some("high")
        );
        Ok(())
    }

    #[test]
    fn the_agent_icons_row_sets_every_agent_and_per_agent_styles_stay_possible() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let theme = dir.path().join("theme.toml");
        std::fs::write(&theme, "# mine\n[icons]\nkimi = \"cli\"\n")?;
        let mut file = TomlFile::load(&theme)?;
        assert!(!icons_explicit(&file));
        write_icons(&mut file, Some("ai"), theme_check)?;
        let parsed = Theme::parse(file.text()).unwrap();
        for agent in ICON_AGENTS {
            assert_eq!(
                parsed.icons.get(agent).map(|style| style.key()),
                Some("ai"),
                "{agent}"
            );
        }
        assert_eq!(appearance_value(&parsed, ICONS_KEY), "ai");
        // Theme files keep their shape: the per-agent keys, the other keys and the comment stay.
        assert!(file.text().contains("# mine") && file.text().contains("kimi"));
        assert!(file.get("icons.claude2").is_some());
        assert!(icons_explicit(&file));
        // One agent can still differ in the file; the row then reads mixed.
        file.set("icons.claude2", "cli".into(), theme_check)?;
        let parsed = Theme::parse(file.text()).unwrap();
        assert_eq!(appearance_value(&parsed, ICONS_KEY), MIXED_ICONS);
        write_icons(&mut file, Some("cli"), theme_check)?;
        assert_eq!(
            appearance_value(&Theme::parse(file.text()).unwrap(), ICONS_KEY),
            "cli"
        );
        // Reset removes the agents' keys and leaves the rest.
        write_icons(&mut file, None, theme_check)?;
        assert!(!icons_explicit(&file));
        assert!(file.get("icons.kimi").is_some());
        assert!(write_icons(&mut file, Some("png"), theme_check).is_err());
        // Ten rows became one.
        assert!(APPEARANCE.iter().all(|row| !row.key.starts_with("icons.")));
        assert_eq!(
            APPEARANCE.iter().filter(|row| row.key == ICONS_KEY).count(),
            1
        );
        Ok(())
    }

    #[test]
    fn an_old_hardware_file_with_removed_or_advanced_keys_still_loads() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("hardware.toml");
        std::fs::write(
            &path,
            "level = \"medium\"\n[custom]\ngraph.label_limit = 42\ngraph.shadow_limit = 10\n\
             live.poll_scale = 1.25\nmemory.body_cache = 50\nlegacy.removed = 3\n",
        )?;
        let config = hardware::load(&path);
        assert_eq!(config.level, hardware::HardwareLevel::Medium);
        assert_eq!(config.knobs.graph_label_limit, 42);
        assert_eq!(config.knobs.memory_body_cache, 50);
        // The removed key is a warning, never an error, and the page still opens.
        assert!(
            config.warnings.iter().all(|warning| warning.contains("legacy")),
            "{:?}",
            config.warnings
        );
        let file = TomlFile::load(&path)?;
        assert_eq!(performance_rows(Some(&file)).len(), 8);
        Ok(())
    }

    #[test]
    fn every_advanced_key_core_lists_has_a_row_here() {
        for entry in settings::OTHER_ADVANCED {
            let rows: Vec<&Row> = match entry.file {
                settings::THEME_FILE => APPEARANCE.iter().chain(DEBUG_FIELDS).collect(),
                settings::HARDWARE_FILE => PERFORMANCE.iter().collect(),
                settings::ROUTING_FILE => ROUTING_FIELDS.iter().collect(),
                _ => CALL_DEFAULT_FIELDS.iter().collect(),
            };
            let key = entry.key.replace("ACCOUNT.", "");
            assert!(rows.iter().any(|row| row.key == key), "{key}");
        }
    }

    #[test]
    fn the_default_row_counts_per_page() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        // General: 45 rows before, 24 of them advanced.
        assert_eq!(every_general_row().len(), 45);
        assert_eq!(general_rows(None).len(), 21);
        // Appearance: 27 rows before (ten of them icon rows), the icons now one row.
        assert_eq!(APPEARANCE.len(), 18);
        assert_eq!(appearance_rows(None).len(), 16);
        // Performance: 8 before, 4 now.
        assert_eq!(PERFORMANCE.len(), 8);
        assert_eq!(performance_rows(None).len(), 4);
        // Routing, for a Claude or Codex agent: its two call-default rows and 29 routing rows
        // before; the model row and 17 routing rows now.
        standard_room(dir.path())?;
        let page = read_routing_with(Some(dir.path()), None, &[], &no_models)?;
        for name in ["claude", "codex"] {
            let group = page.groups.iter().find(|group| group.name == name).unwrap();
            assert_eq!(2 + routing_fields(name).count(), 31);
            assert_eq!(group.rows.len(), 18, "{name}");
        }
        Ok(())
    }

    #[test]
    fn typed_values_parse_by_kind() {
        assert_eq!(
            Value::parse(RowKind::Whole, " 1500 "),
            Ok(Value::Whole(1500))
        );
        assert!(Value::parse(RowKind::Whole, "-1").is_err());
        assert!(Value::parse(RowKind::Decimal, "nan").is_err());
        assert_eq!(
            Value::parse(RowKind::List, "jobs, , leader"),
            Ok(Value::List(vec!["jobs".into(), "leader".into()]))
        );
        assert_eq!(
            Value::List(vec!["a".into()]).to_json(),
            serde_json::json!(["a"])
        );
        assert_eq!(Value::Whole(3).to_toml().as_integer(), Some(3));
    }

    #[test]
    fn changing_page_drops_the_edit_and_the_status() {
        let mut view = SettingsView::new();
        view.editing = Some(("poll.room_ms".into(), LineInput::new("1")));
        view.status = Some(Status::Saved("x"));
        view.switch_to = Some("mine".into());
        view.show(Page::General);
        assert!(view.editing.is_some());
        view.show(Page::Appearance);
        assert!(view.editing.is_none() && view.status.is_none());
        assert!(view.switch_to.is_none());
    }

    #[test]
    fn room_rows_follow_core_fields() {
        let chairs = find_row(Page::Room, "room.chairs").unwrap();
        assert_eq!(chairs.kind, RowKind::Whole);
        assert_eq!(chairs.label, "Chairs");
        assert!(find_row(Page::Room, "sandbox.home").unwrap().restart);
        assert!(!find_row(Page::Room, "calls.mode").unwrap().restart);
        assert!(find_row(Page::Room, SAVE_AS).is_none());
        let list = Value::parse(RowKind::List, "a, b").unwrap();
        assert_eq!(room_value(Some(&list.to_toml_value())), "a, b");
        assert_eq!(Value::Whole(3).to_toml_value(), toml::Value::Integer(3));
    }

    /// Runs `action` on the room as `page` read it.
    fn run(action: RoomAction, page: &RoomPage) -> anyhow::Result<()> {
        let current = page.profile.as_deref();
        action.run(&page.room, Some(page.seen.clone()), current)
    }

    /// Reruns one test with a private home and PATH without changing other tests' environment.
    fn isolated_profile_test(test: &str) -> bool {
        const CHILD: &str = "ROOMIA_SETTINGS_PROFILE_TEST";
        if env::var_os(CHILD).is_some() {
            return false;
        }
        let home = tempfile::tempdir().unwrap();
        let output = Command::new(env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .env_clear()
            .env(CHILD, "1")
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path().join("config"))
            .env("XDG_CACHE_HOME", home.path().join("cache"))
            .env("XDG_STATE_HOME", home.path().join("state"))
            .env("XDG_DATA_HOME", home.path().join("data"))
            .env("PATH", home.path().join("bin"))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        true
    }

    #[test]
    fn the_room_picker_shows_invalid_profiles_and_reports_the_reason() -> anyhow::Result<()> {
        if isolated_profile_test(
            "state::settings_view::tests::the_room_picker_shows_invalid_profiles_and_reports_the_reason",
        ) {
            return Ok(());
        }
        let dir = tempfile::tempdir()?;
        let profiles = profile::dir()?;
        fs::create_dir_all(&profiles)?;
        fs::write(profiles.join("broken.toml"), "[room\nchairs = 7\n")?;
        fs::write(profiles.join("ready.toml"), "[room]\nchairs = 7\n")?;

        let page = RoomPage::read(dir.path(), false).map_err(|error| anyhow!(error))?;
        let ready = page.profiles.iter().find(|p| p.name == "ready").unwrap();
        let broken = page.profiles.iter().find(|p| p.name == "broken").unwrap();
        assert!(ready.valid && ready.reason.is_none());
        assert!(!broken.valid);
        let reason = broken.reason.as_deref().unwrap();
        assert!(reason.contains("line 1, column"), "{reason}");

        let mut view = SettingsView::new();
        view.show(Page::Room);
        view.pick_profile(ready, false);
        assert_eq!(view.switch_to.as_deref(), Some("ready"));
        view.pick_profile(broken, false);
        assert_eq!(view.switch_to, None);
        assert_eq!(
            view.status,
            Some(Status::Problem(format!(
                "Profile broken is invalid: {reason}"
            )))
        );
        assert_eq!(fs::read_dir(dir.path())?.count(), 0);
        Ok(())
    }

    #[test]
    fn applying_a_profile_checks_agents_without_writing_status_cache() -> anyhow::Result<()> {
        if isolated_profile_test(
            "state::settings_view::tests::applying_a_profile_checks_agents_without_writing_status_cache",
        ) {
            return Ok(());
        }
        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let standard = Profile::load(profile::STANDARD)?.render(room, |_| Ok(None))?;
        fs::write(room.join("room.toml"), standard.room)?;
        fs::write(room.join("routing.toml"), standard.routing)?;
        fs::write(room.join("sessions.json"), "{}")?;
        let page = RoomPage::read(room, false).map_err(|error| anyhow!(error))?;

        let profiles = profile::dir()?;
        fs::create_dir_all(&profiles)?;
        fs::write(
            profiles.join("next.toml"),
            "agents = [\"cursor\", \"codex\"]\n[room]\nchairs = 7\n",
        )?;
        let bin = PathBuf::from(env::var_os("PATH").unwrap());
        fs::create_dir(&bin)?;
        let cursor = bin.join(cursor::CLI);
        fs::write(&cursor, "#!/bin/sh\nexit 1\n")?;
        fs::set_permissions(&cursor, fs::Permissions::from_mode(0o755))?;
        let cache = PathBuf::from(env::var_os("XDG_CACHE_HOME").unwrap());

        let action = RoomAction::Apply("next".into());
        let error = run(action.clone(), &page).unwrap_err().to_string();
        assert!(
            error.contains("codex") && error.contains("not installed"),
            "{error}"
        );
        assert!(
            error.contains("cursor") && error.contains("not logged in"),
            "{error}"
        );
        assert_eq!(Seen::read(room)?, page.seen);
        assert_eq!(fs::read_dir(room)?.count(), 3);
        assert!(!cache.exists());

        let codex = bin.join("codex");
        fs::write(&codex, "#!/bin/sh\nexit 0\n")?;
        fs::set_permissions(codex, fs::Permissions::from_mode(0o755))?;
        fs::write(&cursor, "#!/bin/sh\n[ \"$1\" = status ]\n")?;
        run(action, &page)?;
        let applied = RoomPage::read(room, false).map_err(|error| anyhow!(error))?;
        assert_eq!(applied.profile.as_deref(), Some("next"));
        assert!(!applied.differs());
        assert!(!cache.exists());
        Ok(())
    }

    #[test]
    fn the_room_page_marks_a_changed_setting_and_writes_through_core() {
        let dir = tempfile::tempdir().unwrap();
        let room = dir.path();
        let standard = Profile::load(profile::STANDARD).unwrap();
        let rendered = standard.render(room, |_| Ok(None)).unwrap();
        std::fs::write(room.join("room.toml"), &rendered.room).unwrap();
        std::fs::write(room.join("routing.toml"), &rendered.routing).unwrap();
        assert_eq!(room_folder(room), room);
        let page = RoomPage::read(room, false).unwrap();
        assert_eq!(page.profile.as_deref(), Some("standard"));
        assert_eq!(page.label, "profile standard");
        assert!(!page.differs());

        let chairs = RoomAction::Set("room.chairs", toml::Value::Integer(7));
        run(chairs, &page).unwrap();
        // A second change from the same read is refused: room.toml changed since.
        let mode = RoomAction::Set("calls.mode", "background".into());
        let error = run(mode, &page).unwrap_err();
        assert!(custom::changed_on_disk(&error), "{error:#}");

        let page = RoomPage::read(room, true).unwrap();
        assert_eq!(page.label, "profile standard (custom)");
        let row = page.rows.iter().find(|row| row.key == "room.chairs");
        let row = row.unwrap();
        assert_eq!(marker(row), Some("(custom)"));
        assert_eq!(row.value, Some(toml::Value::Integer(7)));
        assert_eq!(row.profile_default, Some(toml::Value::Integer(4)));
        assert!(room.join(custom::FILE).is_file());
        assert!(page.last_change["room.chairs"].contains("user (app)"));

        run(RoomAction::Reset("room.chairs".into()), &page).unwrap();
        let page = RoomPage::read(room, true).unwrap();
        assert!(!page.differs());
        assert!(!room.join(custom::FILE).exists());
    }

    #[test]
    fn enter_while_a_save_runs_keeps_the_edit() {
        let mut view = SettingsView::new();
        view.editing = Some(("max_chairs".into(), LineInput::new("7")));
        view.busy = true;
        assert_eq!(view.submit(), None);
        assert_eq!(
            view.editing,
            Some(("max_chairs".into(), LineInput::new("7")))
        );
        view.busy = false;
        assert_eq!(view.submit().as_deref(), Some("7"));
        assert_eq!(view.editing, None);
    }

    #[test]
    fn the_performance_page_lists_level_and_the_custom_knobs() {
        let level = find_row(Page::Performance, "level").unwrap();
        assert_eq!(level.kind, RowKind::Choice(LEVELS));
        let keys: Vec<&str> = PERFORMANCE.iter().map(|row| row.key).collect();
        for key in [
            "custom.graph.label_limit",
            "custom.graph.shadow_limit",
            "custom.motion.animations",
            "custom.effects.shadows",
            "custom.live.poll_scale",
            "custom.terminal.scrollback",
            "custom.memory.body_cache",
        ] {
            assert!(keys.contains(&key), "{key} missing from {keys:?}");
        }
        assert_eq!(
            find_row(Page::Performance, "custom.live.poll_scale")
                .unwrap()
                .kind,
            RowKind::Decimal
        );
        assert_eq!(
            find_row(Page::Performance, "custom.effects.shadows")
                .unwrap()
                .kind,
            RowKind::Choice(&["flat", "soft", "full"])
        );
    }

    #[test]
    fn performance_values_come_from_the_config_in_use() {
        let config = hardware::parse("level = \"light\"\n[custom]\ngraph.label_limit = 42\n");
        assert_eq!(performance_value(&config, "level"), "light");
        assert_eq!(performance_value(&config, "custom.graph.label_limit"), "42");
        assert_eq!(performance_value(&config, "custom.graph.shadow_limit"), "0");
        assert_eq!(
            performance_value(&config, "custom.motion.animations"),
            "false"
        );
        assert_eq!(performance_value(&config, "custom.effects.shadows"), "flat");
        assert_eq!(performance_value(&config, "custom.live.poll_scale"), "2");
        assert_eq!(
            performance_value(&config, "custom.terminal.scrollback"),
            "2000"
        );
        assert_eq!(
            performance_value(&config, "custom.memory.body_cache"),
            "100"
        );
        assert_eq!(
            performance_value(&hardware::HardwareConfig::default(), "level"),
            "auto"
        );
    }

    /// The same TomlFile edits the view's save makes: `level` top-level, the rest under
    /// `[custom]`.
    #[test]
    fn a_performance_edit_saves_into_hardware_toml_and_reset_removes_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hardware.toml");
        let check = |text: &str| {
            toml::from_str::<toml::Table>(text)
                .map(|_| ())
                .map_err(|error| error.to_string())
        };
        let mut file = settings::TomlFile::load(&path).unwrap();
        file.set("custom.graph.label_limit", 42i64.into(), check)
            .unwrap();
        file.set("level", "medium".into(), check).unwrap();
        let config = hardware::load(&path);
        assert_eq!(config.level, hardware::HardwareLevel::Medium);
        assert_eq!(config.knobs.graph_label_limit, 42);
        assert!(config.pinned.contains("graph.label_limit"));
        assert!(config.warnings.is_empty(), "{:?}", config.warnings);
        assert!(file.get("custom.graph.label_limit").is_some());

        file.unset("custom.graph.label_limit", check).unwrap();
        let config = hardware::load(&path);
        assert_eq!(config.knobs.graph_label_limit, 150);
        assert!(!config.pinned.contains("graph.label_limit"));
        assert!(file.get("custom.graph.label_limit").is_none());
    }

    #[test]
    fn a_bad_hardware_file_warns_and_the_page_still_reads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hardware.toml");
        std::fs::write(&path, "level = \"high\"\nlevel = \"max\"\n").unwrap();
        let config = hardware::load(&path);
        assert!(!config.warnings.is_empty(), "{:?}", config.warnings);
        // A syntax error falls back to the defaults; nothing fails.
        let expected = hardware::HardwareConfig {
            warnings: config.warnings.clone(),
            ..hardware::HardwareConfig::default()
        };
        assert_eq!(config, expected);
        assert_eq!(performance_value(&config, "level"), "auto");
        // A bad value warns on its key and keeps the default.
        std::fs::write(&path, "[custom]\ngraph.label_limit = \"many\"\n").unwrap();
        let config = hardware::load(&path);
        assert!(
            config
                .warnings
                .iter()
                .any(|w| w.contains("graph.label_limit")),
            "{:?}",
            config.warnings
        );
        assert_eq!(
            performance_value(&config, "custom.graph.label_limit"),
            "300"
        );
    }
}
