//! The Settings view's state, with no GPUI types: its pages, the rows each page shows, the edit in
//! progress and what the last save did.
//!
//! One page is one file. General lists `roomia_core::settings::FIELDS` (settings.json); Appearance
//! lists [`APPEARANCE`] (the theme file); Room lists `roomia_core::profile::fields` for the
//! selected room's room.toml, compared with the room's profile ([`RoomPage`]). Misc comes with a
//! later step of the plan.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use anyhow::Context as _;
use roomia_core::{
    accounts::account_dir,
    profile::{
        self, Profile,
        custom::{self, Seen},
        fields::{self, FieldKind, FieldOrigin, RoomField, RoomFieldValue},
        leader,
    },
    settings::{self, Applies, Kind, Settings},
};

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
}

/// The row of a page with this key.
pub fn find_row(page: Page, key: &str) -> Option<Row> {
    match page {
        Page::General => general_rows().into_iter().find(|row| row.key == key),
        Page::Appearance => APPEARANCE.iter().copied().find(|row| row.key == key),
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
    /// The profiles the dropdown offers: those that load, by name.
    pub profiles: Vec<String>,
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
        let profiles = profile::list()
            .unwrap_or_default()
            .into_iter()
            .filter(|entry| entry.error.is_none())
            .map(|entry| entry.name)
            .collect();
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
                custom::apply(room, &Profile::load(name)?, account_dir, &seen, by)?;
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
}
