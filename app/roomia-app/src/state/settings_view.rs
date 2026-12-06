//! The Settings view's state, with no GPUI types: its pages, the rows each page shows, the edit in
//! progress and what the last save did.
//!
//! One page is one file. General lists `roomia_core::settings::FIELDS` (settings.json); Appearance
//! lists [`APPEARANCE`] (the theme file). Room and Misc come with later steps of the plan.

use roomia_core::settings::{self, Applies, Kind, Settings};

use super::line_input::LineInput;
use crate::theme::Theme;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    General,
    Room,
    Appearance,
    Misc,
}

impl Page {
    pub const ALL: [Page; 4] = [Page::General, Page::Room, Page::Appearance, Page::Misc];

    pub fn label(self) -> &'static str {
        match self {
            Page::General => "General",
            Page::Room => "Room",
            Page::Appearance => "Appearance",
            Page::Misc => "Misc",
        }
    }
}

/// What a row holds, and so which control edits it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RowKind {
    Toggle,
    Choice(&'static [&'static str]),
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

/// The General page: every field of settings.json, from core's list.
pub fn general_rows() -> Vec<Row> {
    settings::FIELDS
        .iter()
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

/// One agent's icon style. Unset, the agent keeps the icon job's default (`state::icon_style`).
const fn icon_row(key: &'static str, label: &'static str) -> Row {
    row(
        key,
        label,
        RowKind::Choice(&ICON_STYLES),
        "cli: the logo of the CLI tool. ai: the logo of the AI itself.",
    )
}

/// The Appearance page: the common theme keys. Every other key stays editable in the file.
pub const APPEARANCE: &[Row] = &[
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
        "In order: plan, merge_queue, switch_leader (the pane-head menu). Left out is hidden.",
    ),
    row(
        "layout.quota_card",
        "Quota card",
        RowKind::Toggle,
        "In the sidebar.",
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
        "colors.writers",
        "Memory writer colours",
        RowKind::List,
        "Colours separated by commas; each agent writer gets one by its name.",
    ),
    icon_row("icons.claude", "Icon for claude"),
    icon_row("icons.claude2", "Icon for claude2"),
    icon_row("icons.claude3", "Icon for claude3"),
    icon_row("icons.codex", "Icon for codex"),
    icon_row("icons.agy", "Icon for agy"),
    icon_row("icons.opencode", "Icon for opencode"),
    icon_row("icons.copilot", "Icon for copilot"),
    icon_row("icons.cursor", "Icon for cursor"),
    icon_row("icons.devin", "Icon for devin"),
    icon_row("icons.local", "Icon for local"),
    row(
        "terminal.font_size",
        "Terminal font size",
        RowKind::Decimal,
        "4 to 72.",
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
            RowKind::Choice(_) | RowKind::Text => Ok(Value::Text(text.to_owned())),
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
    /// The file changed on disk since it was read; the change waits for Reload or Keep mine.
    Conflict {
        page: Page,
        key: &'static str,
        change: Change,
    },
    Problem(String),
    Reloaded,
}

#[derive(Debug)]
pub struct SettingsView {
    pub page: Page,
    /// The row whose text input is open, and its text.
    pub editing: Option<(&'static str, LineInput)>,
    pub status: Option<Status>,
    /// A save or reload is running.
    pub busy: bool,
}

impl SettingsView {
    pub fn new() -> Self {
        Self {
            page: Page::General,
            editing: None,
            status: None,
            busy: false,
        }
    }

    pub fn show(&mut self, page: Page) {
        if self.page != page {
            self.page = page;
            self.editing = None;
            self.status = None;
        }
    }
}

/// The row of a page with this key.
pub fn find_row(page: Page, key: &str) -> Option<Row> {
    match page {
        Page::General => general_rows().into_iter().find(|row| row.key == key),
        Page::Appearance => APPEARANCE.iter().copied().find(|row| row.key == key),
        Page::Room | Page::Misc => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn general_rows_follow_core_fields() {
        let rows = general_rows();
        assert_eq!(rows.len(), settings::FIELDS.len());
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
        assert_eq!(appearance_value(&theme, "icons.claude2"), "");
        let mut theme = theme;
        for row in APPEARANCE {
            if let Some(agent) = row.key.strip_prefix("icons.") {
                theme
                    .icons
                    .insert(agent.to_owned(), crate::theme::IconStyle::Ai);
            }
        }
        assert_eq!(appearance_value(&theme, "icons.claude2"), "ai");
        for row in APPEARANCE {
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
            "leader, jobs, memory"
        );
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
        view.editing = Some(("poll.room_ms", LineInput::new("1")));
        view.status = Some(Status::Saved("x"));
        view.show(Page::General);
        assert!(view.editing.is_some());
        view.show(Page::Appearance);
        assert!(view.editing.is_none() && view.status.is_none());
    }
}
