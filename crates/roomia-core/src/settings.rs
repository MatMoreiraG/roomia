//! The user's general settings: `settings.json` in the roomia config folder
//! (`$XDG_CONFIG_HOME/roomia` or `~/.config/roomia`).
//!
//! The file is strict JSON, with no comments, because a save writes it back with
//! `serde_json::to_string_pretty`. Help text lives in [`FIELDS`], which the app shows next to each
//! setting.
//!
//! - Reading: the text is parsed into a JSON object, each known key is checked against its
//!   [`Field`] (type, range, choices), and the object is then read into [`Settings`], where a
//!   missing key keeps its default. A missing file means every default. Keys this version does not
//!   know are listed by [`SettingsFile::unknown`] and kept on every write.
//! - Writing: [`SettingsFile::set`] and [`SettingsFile::unset`] change one key in the object read
//!   from disk, check the whole result as a read would, and replace the file atomically. When the
//!   file changed on disk since it was read, they refuse with [`SaveError::ChangedOnDisk`] and
//!   write nothing; the caller reloads, then sets the key again if the user wants to keep theirs.
//!
//! On load, any missing `profile`, `posture`, `chairs`, `statusline` and `on_finish` tables
//! are copied from legacy `config.toml` before it is archived as `config.toml.migrated`.
//! Readers use the JSON settings. [`SettingsFile::section_toml`] lets readers share their
//! field handling with room-level TOML overrides.

use roomia_platform::fs::FileLock as _;
use std::{
    collections::{BTreeMap, HashSet},
    fmt, fs, io,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{quota::config_root, room::atomic_write};

pub mod toml_file;

pub use toml_file::TomlFile;

pub const FILE_NAME: &str = "settings.json";
const LEGACY_FILE: &str = "config.toml";
const MIGRATED_FILE: &str = "config.toml.migrated";
pub const THEME_FILE_KEY: &str = "theme_file";

/// `settings.json` in the roomia config folder.
pub fn path() -> Option<PathBuf> {
    config_root().map(|root| root.join(FILE_NAME))
}

/// The roomia config folder for readers handed a home folder: [`config_root`] (which follows
/// `XDG_CONFIG_HOME`) when `home` is the user's `HOME`, else `home/.config/roomia` (a home given
/// by a test or a caller on purpose).
pub fn config_dir_for(home: &Path) -> PathBuf {
    let real_home = std::env::var_os("HOME").map(PathBuf::from);
    if real_home.as_deref() == Some(home)
        && let Some(root) = config_root()
    {
        return root;
    }
    home.join(".config/roomia")
}

/// Every general setting, with its default when the file does not set it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Interface language code (for example `"en"` or `"pt-BR"`). Defaults to `"en"` so it matches
    /// the `Kind::Choice(roomia_i18n::CODES)` validation; empty or unknown codes also fall back to
    /// English when passed to `roomia_i18n::select`.
    pub language: String,
    pub startup: Startup,
    /// A filename in the app's themes folder. Empty selects the default theme file.
    pub theme_file: String,
    /// The roomia binary for leader starts, quota refresh and job cancel. Empty: next to the app,
    /// then `PATH`.
    pub roomia_binary: String,
    pub sidebar: Sidebar,
    pub poll: Poll,
    pub quota: Quota,
    pub jobs: Jobs,
    pub close: Close,
    pub leader: Leader,
    pub switch: Switch,
    pub terminal: Terminal,
    pub render: Render,
    pub editor: Editor,
    /// The command that opens the previewed file from the Project tab, a template like
    /// `editor.command`. Empty: $VISUAL, $EDITOR, then zed, code or subl on `PATH`.
    pub project_editor: String,
    pub profile: ProfileSettings,
    pub posture: PostureSettings,
    /// Maximum running jobs per agent across all rooms.
    pub chairs: BTreeMap<String, usize>,
    /// Per agent and kind: what a call above a limit does, `above_default.<agent>.<kind>`.
    pub above_default: BTreeMap<String, BTreeMap<String, AboveDefault>>,
    /// Per account id: the permission marks of models and efforts. Stored as
    /// `{"model_permissions": {"accounts": {...}}}`. They decide whether a call may start.
    #[serde(with = "accounts_wrapper")]
    pub model_permissions: BTreeMap<String, AccountPermissions>,
    pub statusline: StatuslineSettings,
    pub on_finish: OnFinishSettings,
    pub approvals: Approvals,
    pub garden: Garden,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            language: "en".into(),
            startup: Startup::default(),
            theme_file: String::new(),
            roomia_binary: String::new(),
            sidebar: Sidebar::default(),
            poll: Poll::default(),
            quota: Quota::default(),
            jobs: Jobs::default(),
            close: Close::default(),
            leader: Leader::default(),
            switch: Switch::default(),
            terminal: Terminal::default(),
            render: Render::default(),
            editor: Editor::default(),
            project_editor: String::new(),
            profile: ProfileSettings::default(),
            posture: PostureSettings::default(),
            chairs: BTreeMap::new(),
            above_default: BTreeMap::new(),
            model_permissions: BTreeMap::new(),
            statusline: StatuslineSettings::default(),
            on_finish: OnFinishSettings::default(),
            approvals: Approvals::default(),
            garden: Garden::default(),
        }
    }
}

/// What a call that goes above a limit does. A missing entry is `Ask`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AboveDefault {
    /// The limit is fixed: the call is refused and no card opens.
    Deny,
    /// Ask the user unless a standing account policy decides.
    #[default]
    Ask,
    /// A written reason authorizes the call with no card; the reason is kept with the job.
    Reason,
}

/// The [`AboveDefault`] mode of one agent for each kind of limit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AboveModes {
    pub role: AboveDefault,
    pub caps: AboveDefault,
}

const ABOVE_KINDS: [&str; 2] = ["role", "caps"];
const ABOVE_WORDS: &[&str] = &["ask", "deny", "reason"];

fn parse_above_key(key: &str) -> Option<(&str, &str)> {
    let (agent, kind) = key.strip_prefix("above_default.")?.split_once('.')?;
    (!agent.trim().is_empty() && ABOVE_KINDS.contains(&kind)).then_some((agent, kind))
}

fn check_above_value(key: &str, value: &Value) -> Result<(), String> {
    match value.as_str() {
        Some(word) if ABOVE_WORDS.contains(&word) => Ok(()),
        _ => Err(format!("{key} must be one of {}", ABOVE_WORDS.join(", "))),
    }
}

/// What a model or effort may do when a call names it. A missing mark is `Ask`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelPermission {
    Blocked,
    #[default]
    Ask,
    Direct,
}

impl ModelPermission {
    pub const ALL: [Self; 3] = [Self::Blocked, Self::Ask, Self::Direct];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Blocked => "blocked",
            Self::Ask => "ask",
            Self::Direct => "direct",
        }
    }
}

/// The marks of one account, keyed by exact model id or effort id.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AccountPermissions {
    pub models: BTreeMap<String, ModelPermission>,
    pub efforts: BTreeMap<String, ModelPermission>,
}

/// Serde for `model_permissions`: the accounts map lives under an `accounts` key in the file.
mod accounts_wrapper {
    use super::AccountPermissions;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::collections::BTreeMap;

    type Accounts = BTreeMap<String, AccountPermissions>;

    #[derive(Serialize)]
    struct Out<'a> {
        accounts: &'a Accounts,
    }

    #[derive(Deserialize, Default)]
    #[serde(default)]
    struct In {
        accounts: Accounts,
    }

    pub fn serialize<S: Serializer>(accounts: &Accounts, serializer: S) -> Result<S::Ok, S::Error> {
        Out { accounts }.serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Accounts, D::Error> {
        Ok(In::deserialize(deserializer)?.accounts)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Startup {
    /// `none`, `last` (the room selected when the app last closed) or a room folder.
    pub room: String,
    /// The tab a room opens on: `leader`, `jobs` or `memory`.
    pub tab: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Sidebar {
    pub show_temporary: bool,
    pub show_missing: bool,
    /// Rooms the app leaves out of its sidebar list, by room id (the room folder's path for a
    /// room without one). The rooms themselves are not touched. See [`HIDDEN_ROOMS_KEY`].
    pub hidden_rooms: Vec<String>,
}

/// The dotted key of [`Sidebar::hidden_rooms`]: a list of text, edited by the app's Hide and
/// Show or by hand.
pub const HIDDEN_ROOMS_KEY: &str = "sidebar.hidden_rooms";

fn check_hidden_rooms(value: &Value) -> Result<(), String> {
    match value.as_array() {
        Some(ids) if ids.iter().all(Value::is_string) => Ok(()),
        _ => Err(format!(
            "{HIDDEN_ROOMS_KEY} must be a list of room ids ([\"...\"])"
        )),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Poll {
    pub registry_ms: u64,
    pub room_ms: u64,
    pub wake_ms: u64,
    pub files_ms: u64,
    pub jobs_ms: u64,
    pub memory_ms: u64,
    pub activity_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Quota {
    pub refresh_timeout_s: u64,
    pub error_visible_s: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Jobs {
    pub cancel_error_visible_s: u64,
    pub cancel_timeout_s: u64,
    pub reply_preview_kib: u64,
    pub progress_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Close {
    pub confirm_running: bool,
    pub cancel_wait_s: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Leader {
    pub end_grace_ms: u64,
    /// `terminal` or `chat`: how the app shows a leader pane. A room's `[leader] view` wins.
    pub view: String,
    /// Quiet seconds with unread mail before the leader pane says so; 0 turns the notice off.
    pub idle_mail_s: u64,
}

/// How the app shows a leader pane.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LeaderViewMode {
    #[default]
    Terminal,
    Chat,
}

const LEADER_VIEWS: &[&str] = &["terminal", "chat"];

impl std::str::FromStr for LeaderViewMode {
    type Err = anyhow::Error;

    fn from_str(word: &str) -> Result<Self> {
        match word {
            "terminal" => Ok(Self::Terminal),
            "chat" => Ok(Self::Chat),
            _ => anyhow::bail!("the leader view must be one of {}", LEADER_VIEWS.join(", ")),
        }
    }
}

/// The `[leader] view` override in a room.toml's text. `None` when the room sets none, or what it
/// holds cannot be read, so the general setting applies.
pub fn room_leader_view(room_toml: &str) -> Option<LeaderViewMode> {
    let root = toml::from_str::<toml::Table>(room_toml).ok()?;
    root.get("leader")?.get("view")?.as_str()?.parse().ok()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Switch {
    pub timeout_s: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Terminal {
    pub quit_grace_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Render {
    /// The graphics card the app draws on: `auto` (the renderer's own choice, the default),
    /// `integrated` or `discrete`.
    pub gpu: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Editor {
    /// The command that opens a file from the app, as a template split into arguments without a
    /// shell: `{file}`, `{line}` and `{col}` are replaced, and quotes group words. Empty: the
    /// system's default app for the file.
    pub command: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProfileSettings {
    /// Default profile for `roomia init`.
    pub default: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PostureSettings {
    /// `auto`, `conserve`, `balanced` or `spend`.
    pub mode: String,
    /// Account name for the leader when automatic detection picks the wrong one.
    #[serde(deserialize_with = "null_as_empty")]
    pub leader: String,
    pub tight_used: f64,
    pub ahead_of_pace: f64,
    pub spare_left: f64,
    pub spare_within: f64,
    pub avoid_used: f64,
    pub stale_minutes: u64,
    pub remind_minutes: u64,
    #[serde(deserialize_with = "null_as_empty")]
    pub conserve: String,
    #[serde(deserialize_with = "null_as_empty")]
    pub balanced: String,
    #[serde(deserialize_with = "null_as_empty")]
    pub spend: String,
    #[serde(deserialize_with = "null_as_empty")]
    pub unknown: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StatuslineSettings {
    pub keep_prompts: usize,
    pub keep_minutes: f64,
    /// `auto` or `leader`.
    pub dismiss: String,
    pub leader_grace: f64,
    pub quota: bool,
    pub role: bool,
    pub chair: bool,
    pub time: bool,
    pub account: bool,
    /// `auto`, `always` or `never`.
    pub model: String,
    pub default_models: BTreeMap<String, String>,
    /// `text` (the default) or `nerd`.
    pub icons: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OnFinishSettings {
    pub report: bool,
    pub channel: bool,
    pub leave_after: f64,
    /// `short`, `normal` (the default), or `full`.
    pub verbosity: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Garden {
    /// Batches `roomia vault garden --apply` may run at once; the room's free chairs apply too.
    pub max_parallel: usize,
}

/// A standing decision for an account and approval kind.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApprovalTimeout {
    /// Allow this request without prompting.
    Allow,
    /// Refuse this request without prompting.
    #[default]
    Deny,
}

/// Standing decisions in `approvals.accounts` in settings.json.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Approvals {
    /// Standing decisions by account id and request kind. An absent entry asks the user.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub accounts: BTreeMap<String, BTreeMap<String, ApprovalTimeout>>,
}

impl Approvals {
    pub fn policy(
        &self,
        account: &str,
        kind: crate::call_approval::Kind,
    ) -> Option<ApprovalTimeout> {
        self.accounts.get(account)?.get(kind.name()).copied()
    }

    /// A pending request always expires as a refusal.
    pub fn timeout(&self, _kind: crate::call_approval::Kind) -> ApprovalTimeout {
        ApprovalTimeout::Deny
    }
}

fn null_as_empty<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

impl Default for Startup {
    fn default() -> Self {
        Self {
            room: "none".into(),
            tab: "leader".into(),
        }
    }
}

impl Default for Poll {
    fn default() -> Self {
        Self {
            registry_ms: 3000,
            room_ms: 1000,
            wake_ms: 1000,
            files_ms: 2000,
            jobs_ms: 2000,
            memory_ms: 5000,
            activity_ms: 800,
        }
    }
}

impl Default for Quota {
    fn default() -> Self {
        Self {
            refresh_timeout_s: 60,
            error_visible_s: 6,
        }
    }
}

impl Default for Jobs {
    fn default() -> Self {
        Self {
            cancel_error_visible_s: 8,
            cancel_timeout_s: 30,
            reply_preview_kib: 256,
            progress_bytes: 2048,
        }
    }
}

impl Default for Close {
    fn default() -> Self {
        Self {
            confirm_running: true,
            cancel_wait_s: 35,
        }
    }
}

impl Default for Leader {
    fn default() -> Self {
        Self {
            end_grace_ms: 1500,
            view: "terminal".into(),
            idle_mail_s: 60,
        }
    }
}

impl Default for Switch {
    fn default() -> Self {
        Self { timeout_s: 600 }
    }
}

impl Default for Terminal {
    fn default() -> Self {
        Self { quit_grace_ms: 500 }
    }
}

impl Default for Render {
    fn default() -> Self {
        Self { gpu: "auto".into() }
    }
}

impl Default for ProfileSettings {
    fn default() -> Self {
        Self {
            default: crate::profile::STANDARD.into(),
        }
    }
}

impl Default for PostureSettings {
    fn default() -> Self {
        Self {
            mode: "auto".into(),
            leader: String::new(),
            tight_used: 80.0,
            ahead_of_pace: 20.0,
            spare_left: 30.0,
            spare_within: 0.15,
            avoid_used: 90.0,
            stale_minutes: 30,
            remind_minutes: 0,
            conserve: String::new(),
            balanced: String::new(),
            spend: String::new(),
            unknown: String::new(),
        }
    }
}

impl Default for StatuslineSettings {
    fn default() -> Self {
        Self {
            keep_prompts: 5,
            keep_minutes: 15.0,
            dismiss: "auto".into(),
            leader_grace: 120.0,
            quota: true,
            role: true,
            chair: true,
            time: true,
            account: true,
            model: "auto".into(),
            default_models: BTreeMap::new(),
            icons: "text".into(),
        }
    }
}

impl Default for OnFinishSettings {
    fn default() -> Self {
        Self {
            report: true,
            channel: true,
            leave_after: 2.0,
            verbosity: "normal".into(),
        }
    }
}

impl Default for Garden {
    fn default() -> Self {
        Self { max_parallel: 1 }
    }
}

/// What a setting holds, and so which control edits it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Bool,
    /// A whole number in `min..=max`, in `unit`.
    Number {
        min: u64,
        max: u64,
        unit: &'static str,
    },
    /// One of the listed words.
    Choice(&'static [&'static str]),
    Text,
}

/// When a change takes effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Applies {
    Live,
    /// At the next start of the app.
    Restart,
}

/// One row of the General tab.
#[derive(Clone, Copy, Debug)]
pub struct Field {
    /// The dotted key: `poll.room_ms` is `{"poll": {"room_ms": ...}}`.
    pub key: &'static str,
    pub label: &'static str,
    pub kind: Kind,
    pub applies: Applies,
    pub help: &'static str,
    /// Listed on the tab's Advanced sub-tab of the Settings window: only a few people change it.
    pub advanced: bool,
}

const fn number(min: u64, max: u64, unit: &'static str) -> Kind {
    Kind::Number { min, max, unit }
}

/// The file's scalar settings, in display order.
pub const FIELDS: &[Field] = &[
    Field {
        key: "language",
        label: "Language",
        kind: Kind::Choice(roomia_i18n::CODES),
        applies: Applies::Live,
        help: "Choose the interface language. English (`en`) is the default; a text without a translation is shown in English. See `docs/translations.md` for how to add a language.",
        advanced: false,
    },
    Field {
        key: THEME_FILE_KEY,
        label: "Theme file",
        kind: Kind::Text,
        applies: Applies::Live,
        help: "Choose a TOML file from the themes folder in the Roomia config folder.",
        advanced: false,
    },
    Field {
        key: "startup.room",
        label: "Room at start",
        kind: Kind::Text,
        applies: Applies::Restart,
        help: "Choose what the app selects when it opens: `none` opens without a room, `last` restores the room selected when it last closed, or enter an absolute room-folder path. The default is `none`; `--room` takes precedence.",
        advanced: false,
    },
    Field {
        key: "startup.tab",
        label: "Tab a room opens on",
        kind: Kind::Choice(&["leader", "jobs", "memory"]),
        applies: Applies::Live,
        help: "Choose which tab opens with a room: `leader` for its leader controls, `jobs` for its job list, or `memory` for its saved memory. The default is `leader`; choose another value if you usually start on a different tab.",
        advanced: false,
    },
    Field {
        key: "roomia_binary",
        label: "roomia binary",
        kind: Kind::Text,
        applies: Applies::Live,
        help: "Choose which `roomia` program the app runs to start leaders, refresh quota, and cancel jobs. Leave it empty (the default) to search beside the app and then in `PATH`; `--roomia` takes precedence.",
        advanced: true,
    },
    Field {
        key: "sidebar.show_temporary",
        label: "List temporary rooms",
        kind: Kind::Bool,
        applies: Applies::Live,
        help: "Turn this on to include rooms marked for temporary use, such as a room created with `roomia init --temporary`, in the sidebar; turn it off to hide them. It is off by default.",
        advanced: false,
    },
    Field {
        key: "sidebar.show_missing",
        label: "List rooms whose folder is gone",
        kind: Kind::Bool,
        applies: Applies::Live,
        help: "Turn this on to keep rooms in the sidebar after their folder is gone; turn it off to hide those entries. It is off by default, and the sidebar's Show/Hide link can still change this for the current session.",
        advanced: false,
    },
    Field {
        key: "poll.registry_ms",
        label: "Rooms registry read every",
        kind: number(500, 600_000, "ms"),
        applies: Applies::Live,
        help: "Sets how often the app checks the room list and updates the sidebar. Shorter intervals show newly added or changed rooms sooner but trigger more frequent checks; the default is `3000` ms.",
        advanced: true,
    },
    Field {
        key: "poll.room_ms",
        label: "Selected room read every",
        kind: number(200, 600_000, "ms"),
        applies: Applies::Live,
        help: "Sets how often the app refreshes the selected room's details and leader status. Shorter intervals show changes sooner but make the app reread the room more often; the default is `1000` ms.",
        advanced: true,
    },
    Field {
        key: "poll.wake_ms",
        label: "Wake watcher checked every",
        kind: number(200, 600_000, "ms"),
        applies: Applies::Live,
        help: "Sets how often the app checks live leader panes for wake registrations and unread leader mail. Shorter intervals notice unread mail sooner; the default is `1000` ms.",
        advanced: true,
    },
    Field {
        key: "switch.timeout_s",
        label: "Leader handoff timeout",
        kind: number(1, u64::MAX, "s"),
        applies: Applies::Live,
        help: "Sets how long the app waits for the current leader to pass control to the new one before showing that the change has not completed. Increase it if this usually takes longer; the default is `600` seconds.",
        advanced: true,
    },
    Field {
        key: "poll.files_ms",
        label: "Settings and theme files checked every",
        kind: number(200, 600_000, "ms"),
        applies: Applies::Live,
        help: "Sets how often the app checks the settings and theme files for edits made outside the app; the Room page also uses this interval to notice file changes. Shorter intervals show edits sooner but check more often; the default is `2000` ms.",
        advanced: true,
    },
    Field {
        key: "poll.jobs_ms",
        label: "Jobs tab read every",
        kind: number(500, 600_000, "ms"),
        applies: Applies::Live,
        help: "Sets how often the app refreshes the selected room's job list while the Jobs tab is open. Shorter intervals show job updates sooner but read the list more often; the default is `2000` ms.",
        advanced: true,
    },
    Field {
        key: "poll.memory_ms",
        label: "Memory tab read every",
        kind: number(500, 600_000, "ms"),
        applies: Applies::Live,
        help: "Sets how often the app refreshes the selected room's memory while the Memory tab is open. Shorter intervals show changes sooner but read the memory more often; the default is `5000` ms.",
        advanced: true,
    },
    Field {
        key: "poll.activity_ms",
        label: "Leader activity sample",
        kind: number(100, 10_000, "ms"),
        applies: Applies::Live,
        help: "When resuming a room with another running leader, this sets how long the app samples it to judge activity before asking. A longer sample is steadier but waits longer; the default is `800` ms.",
        advanced: true,
    },
    Field {
        key: "quota.refresh_timeout_s",
        label: "Quota refresh timeout",
        kind: number(5, 600, "s"),
        applies: Applies::Live,
        help: "Limits how long Refresh waits for a quota update before showing it as failed. Increase it for slow connections or leave it at the default of `60` seconds.",
        advanced: true,
    },
    Field {
        key: "quota.error_visible_s",
        label: "Quota refresh error shown for",
        kind: number(1, 120, "s"),
        applies: Applies::Live,
        help: "Controls how long a failed quota refresh stays visible. Increase it if the message disappears too quickly; the default is `6` seconds.",
        advanced: true,
    },
    Field {
        key: "jobs.cancel_error_visible_s",
        label: "Cancel error shown for",
        kind: number(1, 120, "s"),
        applies: Applies::Live,
        help: "Controls how long a failed job cancellation stays visible. Increase it if the message disappears too quickly; the default is `8` seconds.",
        advanced: true,
    },
    Field {
        key: "jobs.cancel_timeout_s",
        label: "Job cancel timeout",
        kind: number(5, 600, "s"),
        applies: Applies::Live,
        help: "Limits how long Cancel waits for a job cancellation before reporting a timeout. Increase it for slow systems or leave it at the default of `30` seconds.",
        advanced: true,
    },
    Field {
        key: "jobs.reply_preview_kib",
        label: "Reply preview size",
        kind: number(16, 16_384, "KiB"),
        applies: Applies::Live,
        help: "Sets the maximum amount of a finished job's reply shown in the Jobs panel. A larger value shows more text but can take more memory; the default is `256` KiB.",
        advanced: true,
    },
    Field {
        key: "jobs.progress_bytes",
        label: "Progress excerpt size",
        kind: number(256, 65_536, "bytes"),
        applies: Applies::Live,
        help: "Sets how much of the end of a running job's log is read for its progress line. Larger values show more context but read more data; the default is `2048` bytes.",
        advanced: true,
    },
    Field {
        key: "close.confirm_running",
        label: "Ask before closing with running jobs",
        kind: Kind::Bool,
        applies: Applies::Live,
        help: "When on, closing with running jobs asks what to do instead of closing immediately. Turn it off only if you prefer to leave jobs running without a prompt; the default is `true`.",
        advanced: false,
    },
    Field {
        key: "close.cancel_wait_s",
        label: "Close waits for cancels",
        kind: number(1, 120, "s"),
        applies: Applies::Live,
        help: "When closing jobs from the close dialog, this is how long the app waits for cancellation before closing the window anyway. Increase it for slow cancellations; the default is `35` seconds (30 s per-job cancellation plus a final check).",
        advanced: true,
    },
    Field {
        key: "leader.view",
        label: "Leader pane view",
        kind: Kind::Choice(LEADER_VIEWS),
        applies: Applies::Live,
        help: "Choose how a leader pane shows its session: `terminal` (the default) is the CLI itself; `chat` is a read-only chat mirror of the conversation, for Claude Code leaders whose status line runs `roomia statusline`. Typing still goes to the terminal, and the button in the pane header switches on the spot. A room can override it with `view` under `[leader]` in its room.toml.",
        advanced: false,
    },
    Field {
        key: "leader.end_grace_ms",
        label: "Leader end grace",
        kind: number(0, 10_000, "ms"),
        applies: Applies::Live,
        help: "When closing the window, this sets how long running leaders get to stop before the app ends them. Increase it for slow shutdowns or leave it at the default of `1500` ms.",
        advanced: true,
    },
    Field {
        key: "leader.idle_mail_s",
        label: "Idle leader notice after",
        kind: number(0, 3600, "s"),
        applies: Applies::Live,
        help: "When a leader's terminal stays quiet this long while its mail is unread, its pane shows a notice. `0` turns the notice off; the default is `60` seconds.",
        advanced: true,
    },
    Field {
        key: "terminal.quit_grace_ms",
        label: "Leader grace on quit",
        kind: number(0, 10_000, "ms"),
        applies: Applies::Live,
        help: "When quitting outside the normal window-close flow, this sets how long running leaders get to stop before the app ends them. Increase it for slower shutdowns or use the default of `500` ms.",
        advanced: true,
    },
    Field {
        key: "render.gpu",
        label: "Graphics card",
        kind: Kind::Choice(&["auto", "integrated", "discrete"]),
        applies: Applies::Restart,
        help: "Use `auto` to let the renderer choose, `integrated` to prefer the lower-power card (which can avoid waking a suspended card), or `discrete` for the dedicated card. The default is `auto`.",
        advanced: false,
    },
    Field {
        key: "editor.command",
        label: "Editor command",
        kind: Kind::Text,
        applies: Applies::Live,
        help: "The command that opens a changed file from the Jobs tab and the merge queue, for example `code -g {file}:{line}`. It is split into arguments without a shell, so `;` and `&` are plain characters; use quotes around an argument with spaces. `{file}` is the full path, and `{line}` and `{col}` are replaced with the position (1 when unknown); a command without `{line}` gets nothing appended. Leave it empty (the default) to use the system's default app for the file.",
        advanced: false,
    },
    Field {
        key: "project_editor",
        label: "Project tab editor",
        kind: Kind::Text,
        applies: Applies::Live,
        help: "The command that \"Open in editor\" in the Project tab runs, for example `zed {file}:{line}`, split into arguments without a shell like `editor.command`; leave it empty (the default) to use `$VISUAL`, `$EDITOR`, then `zed`, `code` or `subl` found on `PATH`.",
        advanced: false,
    },
    Field {
        key: "profile.default",
        label: "Default profile",
        kind: Kind::Text,
        applies: Applies::Live,
        help: "Choose the profile used by `roomia init` when no profile name is given. The default is `standard`; change it if new rooms should normally start with another profile.",
        advanced: false,
    },
    Field {
        key: "posture.mode",
        label: "Posture mode",
        kind: Kind::Choice(&["auto", "conserve", "balanced", "spend"]),
        applies: Applies::Live,
        help: "Use `auto` to calculate the stance from quota readings, or force `conserve`, `balanced`, or `spend` to keep the briefing on that stance. The default is `auto`.",
        advanced: false,
    },
    Field {
        key: "posture.leader",
        label: "Default leader account",
        kind: Kind::Text,
        applies: Applies::Live,
        help: "Set an account name when automatic detection chooses the wrong leader. Leave it empty for automatic detection; the default is empty.",
        advanced: false,
    },
    Field {
        key: "posture.stale_minutes",
        label: "Stale quota reading",
        kind: number(0, 43_200, "min"),
        applies: Applies::Live,
        help: "A leader quota reading older than this is stale, which changes the posture briefing to unknown until a fresh reading arrives. The default is `30`; lower it for stricter freshness or raise it to keep older readings longer.",
        advanced: true,
    },
    Field {
        key: "posture.remind_minutes",
        label: "Posture reminder interval",
        kind: number(0, 43_200, "min"),
        applies: Applies::Live,
        help: "Repeat the posture reminder after this many minutes. The default is `0`, which repeats only when the stance changes; set a number of minutes to repeat it as well.",
        advanced: true,
    },
    Field {
        key: "posture.conserve",
        label: "Conserve advice",
        kind: Kind::Text,
        applies: Applies::Live,
        help: "Replace the built-in advice shown when the stance is `conserve`. Leave it empty to use the default text.",
        advanced: true,
    },
    Field {
        key: "posture.balanced",
        label: "Balanced advice",
        kind: Kind::Text,
        applies: Applies::Live,
        help: "Replace the built-in advice shown when the stance is `balanced`. Leave it empty to use the default text.",
        advanced: true,
    },
    Field {
        key: "posture.spend",
        label: "Spend advice",
        kind: Kind::Text,
        applies: Applies::Live,
        help: "Replace the built-in advice shown when the stance is `spend`. Leave it empty to use the default text.",
        advanced: true,
    },
    Field {
        key: "posture.unknown",
        label: "Unknown-posture advice",
        kind: Kind::Text,
        applies: Applies::Live,
        help: "Replace the built-in advice shown when quota is unknown. Leave it empty to use the default, which keeps work conservative until a reading arrives.",
        advanced: true,
    },
    Field {
        key: "statusline.keep_prompts",
        label: "Status line finished prompts",
        kind: number(0, 1_000, "prompts"),
        applies: Applies::Live,
        help: "Controls how many later user prompts keep a successful finished job visible in `auto` dismiss mode; the default is `5`. Set `0` to remove it after the next prompt.",
        advanced: true,
    },
    Field {
        key: "statusline.dismiss",
        label: "Status line dismiss mode",
        kind: Kind::Choice(&["auto", "leader"]),
        applies: Applies::Live,
        help: "`auto` removes finished jobs by prompt and time rules, while `leader` lets the leader remove them with a command; the default is `auto`.",
        advanced: false,
    },
    Field {
        key: "statusline.quota",
        label: "Status line quota",
        kind: Kind::Bool,
        applies: Applies::Live,
        help: "Shows the leader's usage limits and warnings in the status line; the default is `true`. Turn it off with `false` to keep the line shorter.",
        advanced: false,
    },
    Field {
        key: "statusline.role",
        label: "Status line role",
        kind: Kind::Bool,
        applies: Applies::Live,
        help: "Adds each job's assigned role in parentheses to the status line; the default is `true`. Turn it off with `false` when the extra text is distracting.",
        advanced: false,
    },
    Field {
        key: "statusline.chair",
        label: "Status line chair",
        kind: Kind::Bool,
        applies: Applies::Live,
        help: "Shows each job's position number beside its agent icon, such as `#3`; the default is `true`. Turn it off with `false` for a shorter line.",
        advanced: false,
    },
    Field {
        key: "statusline.time",
        label: "Status line elapsed time",
        kind: Kind::Bool,
        applies: Applies::Live,
        help: "Shows how long each job has run, or how long ago a failed job finished; the default is `true`. Turn it off with `false` to hide timing.",
        advanced: false,
    },
    Field {
        key: "statusline.account",
        label: "Status line account number",
        kind: Kind::Bool,
        applies: Applies::Live,
        help: "Adds an account number to the agent icon when several accounts use the same service, such as `cl3`; the default is `true`. Turn it off with `false` to hide the number.",
        advanced: false,
    },
    Field {
        key: "statusline.model",
        label: "Status line model",
        kind: Kind::Choice(&["auto", "always", "never"]),
        applies: Applies::Live,
        help: "Controls model names after job times: `auto` shows them only when they differ from the agent's default, `always` shows them, and `never` hides them; the default is `auto`.",
        advanced: false,
    },
    Field {
        key: "statusline.icons",
        label: "Status line icons",
        kind: Kind::Choice(&["nerd", "text"]),
        applies: Applies::Live,
        help: "Chooses `text` labels such as `cl` for Claude or `nerd` symbols that need a compatible font; the default is `text`. Use `text` if the symbols show incorrectly.",
        advanced: false,
    },
    Field {
        key: "on_finish.report",
        label: "Report unread finishes",
        kind: Kind::Bool,
        applies: Applies::Live,
        help: "At the next interaction, asks the leader to report unread finished jobs together; the default is `true`. Turn it off with `false` to reduce follow-up prompts.",
        advanced: false,
    },
    Field {
        key: "on_finish.channel",
        label: "Claude Code job notices",
        kind: Kind::Bool,
        applies: Applies::Live,
        help: "Tells a Claude Code leader when a background job finishes, so it does not poll; the default is `true`. Turn it off with `false`.",
        advanced: false,
    },
    Field {
        key: "on_finish.verbosity",
        label: "Job notice verbosity",
        kind: Kind::Choice(&["short", "normal", "full"]),
        applies: Applies::Live,
        help: "Sets how much detail background-job notices carry: `short` (job id and state on one line), `normal` (the default), or `full` (normal plus diff stat and check counts).",
        advanced: false,
    },
    Field {
        key: "garden.max_parallel",
        label: "Garden batches at once",
        kind: number(1, 8, ""),
        applies: Applies::Live,
        help: "Sets how many `roomia vault garden --apply` batches may call their gardeners at the same time; the room's free chairs still apply. The default is `1`, which runs batches one after another.",
        advanced: true,
    },
];

/// Floating-point keys in `Settings` outside [`FIELDS`].
struct FloatField {
    key: &'static str,
    min: f64,
    max: Option<f64>,
}

const FLOAT_FIELDS: &[FloatField] = &[
    FloatField {
        key: "posture.tight_used",
        min: 0.0,
        max: Some(100.0),
    },
    FloatField {
        key: "posture.ahead_of_pace",
        min: 0.0,
        max: Some(100.0),
    },
    FloatField {
        key: "posture.spare_left",
        min: 0.0,
        max: Some(100.0),
    },
    FloatField {
        key: "posture.spare_within",
        min: 0.0,
        max: Some(1.0),
    },
    FloatField {
        key: "posture.avoid_used",
        min: 0.0,
        max: Some(100.0),
    },
    FloatField {
        key: "statusline.keep_minutes",
        min: 0.0,
        max: None,
    },
    FloatField {
        key: "statusline.leader_grace",
        min: 0.0,
        max: None,
    },
    FloatField {
        key: "on_finish.leave_after",
        min: 0.0,
        max: None,
    },
];

fn float_field(key: &str) -> Option<&'static FloatField> {
    FLOAT_FIELDS.iter().find(|field| field.key == key)
}

/// Keys that older files may still hold. They are read without an error and are not reported as
/// unknown, but they have no default, no help and no row in the settings listing.
/// `quota.near_cap_points` is ignored since the quota bar colours use fixed 50, 80 and 95%
/// thresholds.
pub const RETIRED_KEYS: &[&str] = &[
    "quota.near_cap_points",
    "approvals.call_default",
    "approvals.quota_ask",
    "approvals.role",
    "approvals.conversation",
];

fn is_known_key(key: &str) -> bool {
    RETIRED_KEYS.contains(&key)
        || field(key).is_some()
        || float_field(key).is_some()
        || key == "statusline.default_models"
        || key == HIDDEN_ROOMS_KEY
        || key == "approvals.accounts"
}

fn is_known_section(section: &str) -> bool {
    let prefix = format!("{section}.");
    FIELDS.iter().any(|field| field.key.starts_with(&prefix))
        || FLOAT_FIELDS
            .iter()
            .any(|field| field.key.starts_with(&prefix))
        || section == "statusline"
        // `approvals.accounts` is a table without a row in FIELDS.
        || section == "approvals"
}

/// The field for a dotted key.
pub fn field(key: &str) -> Option<&'static Field> {
    FIELDS.iter().find(|field| field.key == key)
}

pub const THEME_FILE: &str = "theme.toml";
pub const HARDWARE_FILE: &str = "hardware.toml";
pub const ROUTING_FILE: &str = "routing.toml";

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
    pub advanced: bool,
    pub default: &'static str,
    /// The unit after a number (`ms`, `s`...).
    pub unit: &'static str,
}

const fn row(
    key: &'static str,
    label: &'static str,
    kind: RowKind,
    help: &'static str,
    default: &'static str,
) -> Row {
    Row {
        key,
        label,
        kind,
        restart: false,
        help,
        advanced: false,
        default,
        unit: "",
    }
}

impl Row {
    const fn advanced(mut self) -> Self {
        self.advanced = true;
        self
    }
}

/// The decimal keys of settings.json, which [`FIELDS`] cannot describe. All are advanced.
pub const DECIMAL_ROWS: &[Row] = &[
    row(
        "posture.tight_used",
        "Tight quota threshold",
        RowKind::Decimal,
        "Percent of a quota used from which an account is tight.",
        "80",
    )
    .advanced(),
    row(
        "posture.ahead_of_pace",
        "Ahead of pace margin",
        RowKind::Decimal,
        "Percent points of use above the even pace at which an account is tight.",
        "20",
    )
    .advanced(),
    row(
        "posture.spare_left",
        "Spare quota threshold",
        RowKind::Decimal,
        "Percent of a quota left from which it counts as spare.",
        "30",
    )
    .advanced(),
    row(
        "posture.spare_within",
        "Spare window share",
        RowKind::Decimal,
        "0 to 1: how close to its reset a window must be for what is left to count as spare.",
        "0.15",
    )
    .advanced(),
    row(
        "posture.avoid_used",
        "Avoid account threshold",
        RowKind::Decimal,
        "Percent of a quota used from which an account is avoided.",
        "90",
    )
    .advanced(),
    row(
        "statusline.keep_minutes",
        "Keep finished for minutes",
        RowKind::Decimal,
        "Minutes after the first prompt that a finished job stays on the status line.",
        "15",
    )
    .advanced(),
    row(
        "statusline.leader_grace",
        "Leader dismiss grace minutes",
        RowKind::Decimal,
        "Minutes a finished job waits for the leader to dismiss it before it leaves anyway.",
        "120",
    )
    .advanced(),
    row(
        "on_finish.leave_after",
        "Leave after read minutes",
        RowKind::Decimal,
        "Minutes a finished job stays on the status line after being read.",
        "2",
    )
    .advanced(),
];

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

/// The Appearance page: the theme chooser and the common keys of the chosen file.
pub const APPEARANCE: &[Row] = &[
    row(
        THEME_FILE_KEY,
        "Theme file",
        RowKind::ThemeFile,
        "Choose a TOML file from the themes folder in the Roomia config folder.",
        "(empty)",
    ),
    row(
        "layout.sidebar_open",
        "Sidebar open",
        RowKind::Toggle,
        "At start, and whenever this changes. The sidebar button still hides it for the session.",
        "true",
    ),
    row(
        "layout.sidebar_side",
        "Sidebar side",
        RowKind::Choice(&["left", "right"]),
        "Side of the room sidebar.",
        "left",
    ),
    row(
        "layout.tabs",
        "Room tabs",
        RowKind::List,
        "In order, separated by commas: leader, jobs, memory, project. A tab left out is hidden.",
        "leader, jobs, memory, project",
    ),
    row(
        "layout.top_cards",
        "Cards above the leader",
        RowKind::List,
        "In order: merge_queue, switch_leader (the pane-head menu). Left out is hidden.",
        "merge_queue, switch_leader",
    )
    .advanced(),
    row(
        "layout.quota_card",
        "Quota card",
        RowKind::Toggle,
        "Show the quota card in the sidebar.",
        "true",
    ),
    row(
        "layout.memory_list_open",
        "Memory note list",
        RowKind::Toggle,
        "The list of notes beside the Memory tab. Its button there saves this too.",
        "true",
    ),
    row(
        "layout.jobs_panel",
        "Jobs detail panel side",
        RowKind::Choice(&["right", "left"]),
        "Side of the Jobs detail panel.",
        "right",
    ),
    row(
        "motion.chair_marquee",
        "Scroll long chair lines",
        RowKind::Toggle,
        "Scroll chair lines that are too long to fit.",
        "true",
    ),
    row(
        "layout.project_blame",
        "Project file blame",
        RowKind::Toggle,
        "Open text files in the Project tab in Blame mode.",
        "false",
    )
    .advanced(),
    row(
        "graph.lens",
        "Memory graph lens",
        RowKind::Decimal,
        "0 to 1: how much the middle of the graph looks bigger than the corners. 0 is off.",
        "0.6",
    )
    .advanced(),
    row(
        "graph.density",
        "Memory graph detail",
        RowKind::Choice(&["auto", "light", "medium", "high", "max"]),
        "How much the graph draws and simulates. Auto starts at high and steps down while frames are slow.",
        "auto",
    ),
    row(
        "transparency.enabled",
        "See-through window",
        RowKind::Toggle,
        "Allow the window to be see-through where the desktop supports it.",
        "false",
    ),
    row(
        "transparency.opacity",
        "Window opacity",
        RowKind::Decimal,
        "0 to 1, used when see-through is on.",
        "0.88",
    ),
    row(
        ICONS_KEY,
        "Agent icons",
        RowKind::Choice(&ICON_STYLES),
        "One style for every agent's icon. cli: the logo of the CLI tool. ai: the logo of the AI itself. Unset, each agent keeps its default. A theme file can still give one agent its own style (icons.AGENT).",
        "the agent’s built-in style",
    ),
    row(
        "terminal.font_size",
        "Terminal font size",
        RowKind::Decimal,
        "Terminal text size.",
        "14",
    ),
    row(
        "terminal.cursor_shape",
        "Terminal cursor shape",
        RowKind::Choice(&["beam", "block", "underline"]),
        "Used while the program has not set its own.",
        "beam",
    ),
    Row {
        key: "sizes.window_width",
        label: "Window width",
        kind: RowKind::Decimal,
        restart: true,
        help: "Initial window width in pixels.",
        default: "1440",
        advanced: false,
        unit: "px",
    },
    Row {
        key: "sizes.window_height",
        label: "Window height",
        kind: RowKind::Decimal,
        restart: true,
        help: "Initial window height in pixels.",
        default: "900",
        advanced: false,
        unit: "px",
    },
];

/// The level choices a Performance page `level` row offers.
pub const LEVELS: &[&str] = &["auto", "light", "medium", "high", "max"];

/// The levels `[auto] floor` and `ceiling` take.
const PRESETS: &[&str] = &["light", "medium", "high", "max"];

/// The Performance page: `level` of hardware.toml, then the knobs pinned under `[custom]`.
/// A row's key is the file's dotted path, so `custom.*` rows write into `[custom]`.
pub const PERFORMANCE: &[Row] = &[
    row(
        "level",
        "Level",
        RowKind::Choice(LEVELS),
        "auto bounds the pick between [auto] floor and ceiling; a level picks its preset. \
         [custom] pins single knobs on top.",
        "auto",
    ),
    row(
        "auto.floor",
        "Lowest automatic level",
        RowKind::Choice(PRESETS),
        "auto never picks a level below this one.",
        "light",
    )
    .advanced(),
    row(
        "auto.ceiling",
        "Highest automatic level",
        RowKind::Choice(PRESETS),
        "auto never picks a level above this one.",
        "high",
    )
    .advanced(),
    row(
        "custom.graph.label_limit",
        "Graph label limit",
        RowKind::Whole,
        "Labels drawn on the memory graph.",
        "the level's value",
    )
    .advanced(),
    row(
        "custom.graph.shadow_limit",
        "Graph shadow limit",
        RowKind::Whole,
        "Edges that get a shadow on the memory graph.",
        "the level's value",
    )
    .advanced(),
    row(
        "custom.motion.animations",
        "Animations",
        RowKind::Toggle,
        "Motion in the window.",
        "the level's value",
    ),
    row(
        "custom.effects.shadows",
        "Shadow style",
        RowKind::Choice(&["flat", "soft", "full"]),
        "Shadow style used in the window.",
        "the level's value",
    ),
    row(
        "custom.live.poll_scale",
        "Live poll scale",
        RowKind::Decimal,
        "Multiplier on the live poll intervals; lower polls more often.",
        "the level's value",
    )
    .advanced(),
    row(
        "custom.terminal.scrollback",
        "Terminal scrollback",
        RowKind::Whole,
        "Lines kept per leader terminal.",
        "the level's value",
    ),
    row(
        "custom.memory.body_cache",
        "Memory body cache",
        RowKind::Whole,
        "Note bodies kept in memory.",
        "the level's value",
    )
    .advanced(),
    row(
        "custom.build.scratch",
        "Build scratch",
        RowKind::Choice(BUILD_SCRATCH_CHOICES),
        "Where agents build: disk uses each tool's own folder in the checkout or home; ram \
         points the build folders at a size-capped RAM folder in the job sandbox.",
        "disk",
    ),
    row(
        "custom.build.scratch_ram_mb",
        "Build scratch RAM cap",
        RowKind::Whole,
        "Megabytes the RAM build scratch may hold when build scratch is ram.",
        "4096",
    )
    .advanced(),
];

/// The values of the `build.scratch` row.
pub const BUILD_SCRATCH_CHOICES: &[&str] = &["disk", "ram"];

/// Where a job sandbox puts build output, from `[custom.build]` of hardware.toml.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BuildScratch {
    /// Each toolchain keeps its own default folder in the checkout or home.
    #[default]
    Disk,
    /// A RAM folder in the sandbox, capped at this many megabytes.
    Ram(u64),
}

/// The default of `custom.build.scratch_ram_mb`.
pub const BUILD_SCRATCH_RAM_MB: u64 = 4096;

impl BuildScratch {
    /// Reads `[custom.build]` of a hardware.toml text; anything missing or invalid is `disk`
    /// (and 4096 MB for the cap).
    pub fn parse(text: &str) -> Self {
        let Ok(table) = toml::from_str::<toml::Table>(text) else {
            return Self::Disk;
        };
        let build = table
            .get("custom")
            .and_then(toml::Value::as_table)
            .and_then(|custom| custom.get("build"))
            .and_then(toml::Value::as_table);
        let get = |key: &str| build.and_then(|build| build.get(key));
        match get("scratch").and_then(toml::Value::as_str).map(str::trim) {
            Some(mode) if mode.eq_ignore_ascii_case("ram") => Self::Ram(
                get("scratch_ram_mb")
                    .and_then(toml::Value::as_integer)
                    .and_then(|mb| u64::try_from(mb).ok())
                    .filter(|mb| *mb > 0)
                    .unwrap_or(BUILD_SCRATCH_RAM_MB),
            ),
            _ => Self::Disk,
        }
    }

    /// The setting in the roomia config folder of `home`.
    pub fn load(home: &Path) -> Self {
        std::fs::read_to_string(config_dir_for(home).join(HARDWARE_FILE))
            .map_or(Self::Disk, |text| Self::parse(&text))
    }
}

const ASK_HELP: &str = "From this usage a leader's call needs approval. A standing policy for the \
    account decides, or the user has 60 s to answer. Silence refuses the call. Unattended work is not started.";
const CAP_HELP: &str = "Stop at this usage. No approval passes it.";

pub const BUDGET_FIELDS: &[Row] = &[
    row(
        "five_hour_ask",
        "5 h ask",
        RowKind::Whole,
        ASK_HELP,
        "unset",
    ),
    row(
        "five_hour_cap",
        "5 h cap",
        RowKind::Whole,
        CAP_HELP,
        "unset",
    ),
    row(
        "weekly_ask",
        "Weekly ask",
        RowKind::Whole,
        ASK_HELP,
        "unset",
    ),
    row(
        "weekly_cap",
        "Weekly cap",
        RowKind::Whole,
        CAP_HELP,
        "unset",
    ),
];

const fn above_row(key: &'static str, label: &'static str, help: &'static str) -> Row {
    row(key, label, RowKind::Choice(ABOVE_WORDS), help, "ask")
}

/// The per-agent `above_default` rows.
pub const ABOVE_DEFAULT_FIELDS: &[Row] = &[
    above_row(
        "above_default.role",
        "Role above the highest",
        "A role above the agent's highest role: `ask` opens an approval card (the default mode), `deny` refuses it, `reason` lets it run when role_reason is written.",
    ),
    above_row(
        "above_default.caps",
        "Time limit above the role's",
        "A timeout above the role's time limit: `ask` opens an approval card (the default mode), `deny` refuses it, `reason` lets it run when caps_reason is written.",
    ),
];

pub const ROUTING_FIELDS: &[Row] = &[
    row(
        "tiers",
        "Tiers",
        RowKind::List,
        "Light, medium, and heavy routing tiers.",
        "all tiers if omitted from an agent table",
    )
    .advanced(),
    row(
        "enabled",
        "Enabled",
        RowKind::Toggle,
        "Include this agent in auto routing.",
        "true",
    ),
    row(
        "weight",
        "Weight",
        RowKind::Whole,
        "Higher weights rank first.",
        "the adapter's weight",
    )
    .advanced(),
    row(
        "sandbox",
        "Sandbox",
        RowKind::Choice(&["required", "best-effort", "off"]),
        "Sandbox mode for this agent.",
        "inherited",
    ),
    row(
        "limits.five_hour",
        "5 h routing cap",
        RowKind::Whole,
        "Room-level 5 h usage cap for this account.",
        "\"none\"",
    )
    .advanced(),
    row(
        "limits.weekly",
        "Weekly routing cap",
        RowKind::Whole,
        "Room-level weekly usage cap for this account.",
        "\"none\"",
    )
    .advanced(),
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
        "GitHub Copilot plan.",
        "auto",
    ),
    row(
        "monthly_cap",
        "Monthly cap",
        RowKind::Decimal,
        "Monthly AI credits.",
        "the plan’s value",
    ),
    row(
        "pace_credits",
        "Credit pace",
        RowKind::Decimal,
        "AI credits per day.",
        "9.6",
    ),
    row(
        "overage",
        "Overage",
        RowKind::Toggle,
        "Continue counting usage past 100%.",
        "false",
    ),
    row(
        "backend",
        "Backend",
        RowKind::Choice(&["llamacpp", "lmstudio"]),
        "Local model server backend.",
        "llamacpp",
    ),
    row(
        "url",
        "Server URL",
        RowKind::Text,
        "Base URL of an OpenAI-compatible server, such as `http://127.0.0.1:1234`. Leave it unset to detect LM Studio on port 1234, then llama-server on 8080 and 8085.",
        "(detect)",
    ),
    row(
        "power",
        "Power",
        RowKind::Choice(&["battery_pauses", "always"]),
        "`battery_pauses` makes the local agent unavailable while the machine runs on battery; `always` ignores power.",
        "battery_pauses",
    ),
    row(
        "routes",
        "Routes",
        RowKind::List,
        "Kinds of work sent to this agent.",
        "[]",
    ),
    row(
        "models",
        "Allowed models",
        RowKind::Text,
        "Restrict the models a call may use to this list.",
        "\"any\"",
    )
    .advanced(),
    row(
        "args",
        "Extra arguments",
        RowKind::Text,
        "Pass additional CLI arguments to this agent.",
        "[]",
    )
    .advanced(),
    row(
        "effort",
        "Effort",
        RowKind::Text,
        "Set the routing agent’s default reasoning effort.",
        "unset",
    ),
    row(
        "chairs",
        "Chairs",
        RowKind::Whole,
        "Limit how many chairs this agent can use.",
        "unset",
    ),
    row(
        "role",
        "Role",
        RowKind::Text,
        "Set the agent’s highest role to intern, junior or senior.",
        "the adapter’s value",
    ),
    row(
        "workspace",
        "Workspace lock",
        RowKind::Choice(&["exclusive", "shared"]),
        "Choose shared or exclusive workspace access.",
        "the room’s lock policy",
    ),
    row(
        "timeout",
        "Idle timeout",
        RowKind::Text,
        "Set the idle timeout for a call.",
        "the room's [calls] setting",
    ),
    row(
        "hard_timeout",
        "Hard timeout",
        RowKind::Text,
        "Set the hard timeout for a call.",
        "the room's [calls] setting",
    ),
    row(
        "mode",
        "Call mode",
        RowKind::Choice(&["sync", "background", "auto"]),
        "Choose how a call runs.",
        "the room's [calls] setting",
    ),
    row(
        "session",
        "Session",
        RowKind::Choice(&["inherit", "fresh", "continue"]),
        "Choose whether a call continues the previous session.",
        "the room's [calls] setting",
    )
    .advanced(),
    row(
        "max_context",
        "Maximum context",
        RowKind::Whole,
        "Set the context threshold for starting a new session or compacting.",
        "the room's [calls] setting",
    )
    .advanced(),
    row(
        "on_max_context",
        "At maximum context",
        RowKind::Choice(&["fresh_summary", "compact"]),
        "Choose what happens at the context threshold.",
        "the room's [calls] setting",
    )
    .advanced(),
    row(
        "notes",
        "Notes mode",
        RowKind::Choice(&["pointer", "brief", "none"]),
        "Choose how memory notes are included in the prompt.",
        "the room's [calls] setting",
    ),
    row(
        "reply_lines",
        "Reply lines",
        RowKind::Whole,
        "Set the line count for the call’s final report.",
        "the room's [calls] setting",
    )
    .advanced(),
    row(
        "icon",
        "Status line icon",
        RowKind::Text,
        "Set the agent’s icon in the status line.",
        "the adapter’s value",
    ),
    row(
        "label",
        "Label",
        RowKind::Text,
        "Set the display label for the agent.",
        "the agent name",
    ),
    row(
        "adapter",
        "Adapter",
        RowKind::Text,
        "Select the adapter a named routing instance uses.",
        "the agent name",
    )
    .advanced(),
    row(
        "config_dir",
        "Account directory",
        RowKind::Text,
        "Set the named instance’s login directory.",
        "the adapter’s default login directory",
    )
    .advanced(),
    row(
        "allow_connected_apps",
        "Connected apps",
        RowKind::Toggle,
        "Lets a read-only call use the logged-in account's connected apps and account-level MCP tools, which can send room content to outside services.",
        "false",
    )
    .advanced(),
    row(
        "conversation",
        "Conversation mode",
        RowKind::Toggle,
        "Allow a declared back-and-forth conversation between the leader and this agent.",
        "false",
    )
    .advanced(),
    row(
        "conversation_round_trips",
        "Conversation round trips",
        RowKind::Whole,
        "Maximum leader-and-agent round trips allowed in a conversation (1 to 200).",
        "8",
    )
    .advanced(),
    row(
        "conversation_on_limit",
        "At conversation limit",
        RowKind::Choice(&["cancel", "ask"]),
        "What happens when a conversation reaches its round-trip limit: cancel, or ask for approval per extra round trip.",
        "cancel",
    )
    .advanced(),
];

/// The Debug tab's rows: one section, "Debug options". Every future debug switch is a row here
/// and a field of the app theme.
pub const DEBUG_FIELDS: &[Row] = &[row(
    "debug.fps_overlay",
    "Show FPS overlay",
    RowKind::Toggle,
    "Draw timings in the bottom right corner. The app draws on demand, so 0 renders/s while idle is right. Also: ROOMIA_FPS=1 at start, Ctrl+Shift+F while using.",
        "false",
    ).advanced()];

/// One line of `roomia settings list`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listed {
    pub file: &'static str,
    pub key: String,
    pub advanced: bool,
    pub default: String,
    pub help: String,
}

/// The first sentence of a help text, as one line.
fn one_line(help: &str) -> String {
    let end = help
        .match_indices(". ")
        .next()
        .map_or(help.len(), |(at, _)| at + 1);
    help[..end].trim().to_owned()
}

fn default_text(value: Option<Value>) -> String {
    match value {
        Some(Value::String(text)) if text.is_empty() => "(empty)".into(),
        Some(Value::String(text)) => text,
        Some(other) => other.to_string(),
        None => String::new(),
    }
}

/// Settings window keys, using placeholders for per-account and per-agent entries.
pub fn listing(all: bool) -> Vec<Listed> {
    let mut rows: Vec<Listed> = FIELDS
        .iter()
        .map(|field| Listed {
            file: FILE_NAME,
            key: field.key.to_owned(),
            advanced: field.advanced,
            default: default_text(Settings::default_value(field.key)),
            help: one_line(field.help),
        })
        .collect();
    rows.extend(
        [
            (FILE_NAME, DECIMAL_ROWS),
            (FILE_NAME, ABOVE_DEFAULT_FIELDS),
            (THEME_FILE, APPEARANCE),
            (THEME_FILE, DEBUG_FIELDS),
            (HARDWARE_FILE, PERFORMANCE),
            (ROUTING_FILE, ROUTING_FIELDS),
            ("budgets.toml", BUDGET_FIELDS),
        ]
        .into_iter()
        .flat_map(|(file, fields)| {
            fields
                .iter()
                .filter(|field| field.key != THEME_FILE_KEY)
                .map(move |field| Listed {
                    file,
                    key: match file {
                        FILE_NAME => field.key.replace("above_default.", "above_default.AGENT."),
                        THEME_FILE if field.key == ICONS_KEY => "icons.AGENT".to_owned(),
                        "budgets.toml" => format!("ACCOUNT.{}", field.key),
                        _ => field.key.to_owned(),
                    },
                    advanced: field.advanced,
                    default: field.default.to_owned(),
                    help: one_line(field.help),
                })
        }),
    );
    rows.extend(
        crate::profile::fields::ROOM_FIELDS
            .iter()
            .map(|field| Listed {
                file: "room.toml",
                key: field.key.to_owned(),
                advanced: crate::profile::fields::is_advanced(field.key),
                default: field.default.listing_text(),
                help: one_line(field.help),
            }),
    );
    if !all {
        rows.retain(|row| !row.advanced);
    }
    rows
}

/// The built-in starting mark of `model` for `account`, if it has one. It applies only while the
/// settings file has no mark for that model.
pub fn builtin_model_mark(account: &str, model: &str) -> Option<ModelPermission> {
    let direct = match crate::models::program_of(account) {
        "codex" => model == "gpt-6.3-astra",
        "claude" => matches!(
            model,
            "claude-sonnet-5-5" | "claude-sonnet-5-6" | "claude-haiku-5-5"
        ),
        "agy" => model == "gemini-4-neon" || model.starts_with("gemini-4-neon-"),
        _ => false,
    };
    direct.then_some(ModelPermission::Direct)
}

impl Settings {
    /// The `above_default` modes of an agent. Each kind takes the agent's own entry, else its
    /// account's, else `Ask`.
    pub fn above_modes(&self, agent: &str, account: &str) -> AboveModes {
        let mode = |kind: &str| {
            [agent, account]
                .iter()
                .find_map(|name| self.above_default.get(*name)?.get(kind).copied())
                .unwrap_or_default()
        };
        AboveModes {
            role: mode("role"),
            caps: mode("caps"),
        }
    }

    /// The model of the `local` agent: the first one marked direct for the account `local`, else
    /// the built-in one.
    pub fn local_model(&self) -> &str {
        self.model_permissions
            .get("local")
            .and_then(|entry| {
                entry
                    .models
                    .iter()
                    .find(|(_, mark)| **mark == ModelPermission::Direct)
            })
            .map_or(crate::adapters::local::DEFAULT_MODEL, |(model, _)| model)
    }

    /// The mark of `model` (exact id) for `account`. A mark in the file wins, an explicit `Ask`
    /// included; otherwise the built-in mark, else `Ask`.
    pub fn model_mark(&self, account: &str, model: &str) -> ModelPermission {
        self.model_permissions
            .get(account)
            .and_then(|entry| entry.models.get(model))
            .copied()
            .or_else(|| builtin_model_mark(account, model))
            .unwrap_or_default()
    }

    /// The mark of `effort` (exact id) for `account`; `Ask` when missing.
    pub fn effort_mark(&self, account: &str, effort: &str) -> ModelPermission {
        self.model_permissions
            .get(account)
            .and_then(|entry| entry.efforts.get(effort))
            .copied()
            .unwrap_or_default()
    }

    /// The default of one setting, as it would appear in the file.
    pub fn default_value(key: &str) -> Option<Value> {
        let defaults = serde_json::to_value(Self::default()).ok()?;
        get(defaults.as_object()?, key).cloned()
    }

    /// The value of one setting, from these settings.
    pub fn value(&self, key: &str) -> Option<Value> {
        let value = serde_json::to_value(self).ok()?;
        get(value.as_object()?, key).cloned()
    }
}

/// Why a save wrote nothing.
#[derive(Debug, PartialEq, Eq)]
pub enum SaveError {
    /// The file changed on disk since it was read: reload first.
    ChangedOnDisk,
    /// The new value, or the file with it, would not read back.
    Invalid(String),
    Io(String),
}

impl fmt::Display for SaveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ChangedOnDisk => f.write_str("the file changed on disk since it was read"),
            Self::Invalid(reason) | Self::Io(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for SaveError {}

/// `settings.json` as read from disk, ready to change one key at a time.
#[derive(Clone, Debug)]
pub struct SettingsFile {
    path: PathBuf,
    root: Map<String, Value>,
    settings: Settings,
    unknown: Vec<String>,
    /// The bytes read, `None` when there was no file. A save compares them with the disk.
    read: Option<Vec<u8>>,
}

impl SettingsFile {
    /// Reads the file at `path`. A missing file gives the defaults; a file that is not a JSON
    /// object, or a known key with a bad value, is an error naming the line or the key.
    pub fn load(path: &Path) -> Result<Self> {
        if let Some(legacy) = legacy_path(path) {
            match fs::symlink_metadata(&legacy) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                found => {
                    let migration = found
                        .context("checking for the legacy file")
                        .and_then(|_| Self::migrate(path, &legacy));
                    match migration {
                        Ok(file) => return Ok(file),
                        Err(error) => report_migration_error(&legacy, &error),
                    }
                }
            }
        }
        Self::load_json(path)
    }

    fn load_json(path: &Path) -> Result<Self> {
        let read = match fs::read(path) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error).with_context(|| format!("reading {}", path.display()));
            }
        };
        let mut root = match &read {
            None => Map::new(),
            Some(bytes) => parse_text(bytes).with_context(|| path.display().to_string())?,
        };
        convert_old_defaults(&mut root);
        let (settings, unknown) =
            check(&root).map_err(|reason| anyhow::anyhow!("{}: {reason}", path.display()))?;
        Ok(Self {
            path: path.to_owned(),
            root,
            settings,
            unknown,
            read,
        })
    }

    fn migrate(path: &Path, legacy: &Path) -> Result<Self> {
        let _lock = lock_parent(path)?;
        let mut file = Self::load_json(path)?;
        match fs::symlink_metadata(legacy) {
            Ok(_) => {}
            // Another reader completed migration before we acquired the lock.
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(file),
            Err(error) => return Err(error).context("checking the legacy file"),
        }
        let text = fs::read_to_string(legacy).context("reading the legacy file")?;
        let archive = legacy.with_file_name(MIGRATED_FILE);
        match fs::symlink_metadata(&archive) {
            Ok(_) => anyhow::bail!("{} already exists", archive.display()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("checking the archive path"),
        }
        let mut old: toml::Table = toml::from_str(&text).context("parsing the legacy file")?;
        let mut root = file.root.clone();

        // The old status line also accepted flat keys, overridden by its table.
        if !root.contains_key("statusline") {
            let mut fields: toml::Table = old
                .iter()
                .filter(|(key, _)| is_known_key(&format!("statusline.{key}")))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            if !fields.is_empty() {
                let table = old
                    .entry("statusline".to_owned())
                    .or_insert_with(|| toml::Value::Table(toml::Table::new()));
                let table = table.as_table_mut().context("statusline must be a table")?;
                if let Some(toml::Value::Table(flat)) = fields.get_mut("default_models")
                    && let Some(toml::Value::Table(models)) = table.get_mut("default_models")
                {
                    flat.extend(std::mem::take(models));
                    *models = std::mem::take(flat);
                }
                fields.extend(std::mem::take(table));
                *table = fields;
            }
        }

        for name in ["profile", "posture", "chairs", "statusline", "on_finish"] {
            if !root.contains_key(name)
                && let Some(section) = old.remove(name)
            {
                anyhow::ensure!(section.is_table(), "{name} must be a table");
                root.insert(
                    name.to_owned(),
                    from_toml(section).with_context(|| format!("converting {name} to JSON"))?,
                );
            }
        }
        if root != file.root {
            file.save_locked(root)
                .context("copying tables to settings.json")?;
        }
        fs::rename(legacy, &archive)
            .with_context(|| format!("archiving the legacy file at {}", archive.display()))?;
        Ok(file)
    }

    /// Reads `settings.json` in the roomia config folder.
    pub fn load_default() -> Result<Self> {
        let path = path().context("HOME or XDG_CONFIG_HOME is required to find settings.json")?;
        Self::load(&path)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// Whether the file existed when it was read.
    pub fn exists(&self) -> bool {
        self.read.is_some()
    }

    /// Dotted keys the file has that this version does not read. They are kept on save.
    pub fn unknown(&self) -> &[String] {
        &self.unknown
    }

    /// The value the file itself gives a key, `None` when the default applies.
    pub fn explicit(&self, key: &str) -> Option<&Value> {
        get(&self.root, key)
    }

    /// Whether the file on disk differs from what was read.
    pub fn changed_on_disk(&self) -> Result<bool> {
        Ok(self.disk()? != self.read)
    }

    /// Save a single standing decision, keeping account ids with dots intact.
    pub fn set_approval_policy(
        &mut self,
        account: &str,
        kind: crate::call_approval::Kind,
        decision: Option<ApprovalTimeout>,
    ) -> Result<(), SaveError> {
        if account.trim().is_empty() || kind == crate::call_approval::Kind::Other {
            return Err(SaveError::Invalid(
                "expected an account and approval kind".into(),
            ));
        }
        let mut accounts = self.settings.approvals.accounts.clone();
        if let Some(decision) = decision {
            accounts
                .entry(account.to_owned())
                .or_default()
                .insert(kind.name().to_owned(), decision);
        } else if let Some(entries) = accounts.get_mut(account) {
            entries.remove(kind.name());
            if entries.is_empty() {
                accounts.remove(account);
            }
        }
        let mut root = self.root.clone();
        insert(&mut root, "approvals.accounts", serde_json::json!(accounts))
            .map_err(SaveError::Invalid)?;
        self.save(root)
    }

    /// Sets one known key and saves the file, leaving every other key as it was.
    pub fn set(&mut self, key: &str, value: Value) -> Result<(), SaveError> {
        if let Some(field) = field(key) {
            check_value(field, &value).map_err(SaveError::Invalid)?;
        } else if let Some(field) = float_field(key) {
            check_float_value(field, &value).map_err(SaveError::Invalid)?;
        } else if parse_above_key(key).is_some() {
            check_above_value(key, &value).map_err(SaveError::Invalid)?;
        } else if key == HIDDEN_ROOMS_KEY {
            check_hidden_rooms(&value).map_err(SaveError::Invalid)?;
        } else if agent_key_kind(key).is_none() {
            // A per-agent value is checked with the whole file on save.
            return Err(SaveError::Invalid(format!("no setting {key}")));
        }
        let mut root = self.root.clone();
        insert(&mut root, key, value).map_err(SaveError::Invalid)?;
        self.save(root)
    }

    /// Removes one key from the file so its default applies again, and saves.
    pub fn unset(&mut self, key: &str) -> Result<(), SaveError> {
        if field(key).is_none()
            && float_field(key).is_none()
            && parse_above_key(key).is_none()
            && agent_key_kind(key).is_none()
            && key != HIDDEN_ROOMS_KEY
        {
            return Err(SaveError::Invalid(format!("no setting {key}")));
        }
        if get(&self.root, key).is_none() {
            return Ok(());
        }
        let mut root = self.root.clone();
        remove(&mut root, key);
        self.save(root)
    }

    /// Sets or removes `model_permissions.accounts.<account>.models.<model>` and saves.
    /// Inserts directly by object key so model ids containing `.` stay intact.
    pub fn set_model_permission(
        &mut self,
        account: &str,
        model: &str,
        permission: Option<ModelPermission>,
    ) -> Result<(), SaveError> {
        self.set_permission(account, "models", model, permission)
    }

    /// Sets or removes `model_permissions.accounts.<account>.efforts.<effort>` and saves.
    pub fn set_effort_permission(
        &mut self,
        account: &str,
        effort: &str,
        permission: Option<ModelPermission>,
    ) -> Result<(), SaveError> {
        self.set_permission(account, "efforts", effort, permission)
    }

    fn set_permission(
        &mut self,
        account: &str,
        kind: &str,
        id: &str,
        permission: Option<ModelPermission>,
    ) -> Result<(), SaveError> {
        if account.trim().is_empty() || id.trim().is_empty() {
            return Err(SaveError::Invalid(format!(
                "model_permissions.accounts.{account}.{kind}.{id} must not be empty"
            )));
        }
        let mut root = self.root.clone();
        match permission {
            Some(mark) => {
                fn object_mut<'a>(
                    map: &'a mut Map<String, Value>,
                    key: &str,
                    path: &str,
                ) -> Result<&'a mut Map<String, Value>, SaveError> {
                    map.entry(key.to_owned())
                        .or_insert_with(|| Value::Object(Map::new()))
                        .as_object_mut()
                        .ok_or_else(|| {
                            SaveError::Invalid(format!("{path} must be an object ({{ ... }})"))
                        })
                }
                let perms = object_mut(&mut root, "model_permissions", "model_permissions")?;
                let accounts = object_mut(perms, "accounts", "model_permissions.accounts")?;
                let entry = object_mut(
                    accounts,
                    account,
                    &format!("model_permissions.accounts.{account}"),
                )?;
                let table = object_mut(
                    entry,
                    kind,
                    &format!("model_permissions.accounts.{account}.{kind}"),
                )?;
                table.insert(id.to_owned(), Value::String(mark.as_str().to_owned()));
                self.save(root)
            }
            None => {
                let removed = remove_permission(&mut root, account, kind, id);
                if !removed {
                    return Ok(());
                }
                self.save(root)
            }
        }
    }

    /// One of the file's sections as a TOML table, when the file has it. JSON `null` has no TOML
    /// form and is left out.
    pub fn section_toml(&self, name: &str) -> Option<toml::Table> {
        match to_toml(self.root.get(name)?)? {
            toml::Value::Table(table) => Some(table),
            _ => None,
        }
    }

    fn disk(&self) -> Result<Option<Vec<u8>>> {
        match fs::read(&self.path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).with_context(|| format!("reading {}", self.path.display())),
        }
    }

    fn save(&mut self, root: Map<String, Value>) -> Result<(), SaveError> {
        // Held from the check to the rename, so another writer cannot slip in between.
        let _lock = lock_parent(&self.path)?;
        if let Some(legacy) = legacy_path(&self.path) {
            match fs::symlink_metadata(&legacy) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Ok(_) => {
                    return Err(SaveError::Io(format!(
                        "resolve the pending migration of {} before saving settings",
                        legacy.display()
                    )));
                }
                Err(error) => {
                    return Err(SaveError::Io(format!(
                        "checking {}: {error}",
                        legacy.display()
                    )));
                }
            }
        }
        self.save_locked(root)
    }

    fn save_locked(&mut self, root: Map<String, Value>) -> Result<(), SaveError> {
        let (settings, unknown) = check(&root).map_err(SaveError::Invalid)?;
        let disk = self
            .disk()
            .map_err(|error| SaveError::Io(format!("{error:#}")))?;
        if disk != self.read {
            return Err(SaveError::ChangedOnDisk);
        }
        let mut text = serde_json::to_string_pretty(&Value::Object(root.clone()))
            .map_err(|error| SaveError::Invalid(error.to_string()))?;
        text.push('\n');
        // The written text must read back to the same settings.
        let back =
            parse_text(text.as_bytes()).map_err(|error| SaveError::Invalid(error.to_string()))?;
        if check(&back).map(|(read, _)| read).as_ref() != Ok(&settings) {
            return Err(SaveError::Invalid(
                "the saved file would not read back to the same settings".into(),
            ));
        }
        let io = |error: anyhow::Error| {
            SaveError::Io(format!("writing {}: {error:#}", self.path.display()))
        };
        atomic_write(&self.path, text.as_bytes()).map_err(io)?;
        self.root = root;
        self.settings = settings;
        self.unknown = unknown;
        self.read = Some(text.into_bytes());
        Ok(())
    }
}

/// Why a typed text is not a value of its row's kind. Each front end words it itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextError {
    Whole,
    Decimal,
    Toggle,
}

/// The value typed for a row of `kind`, as the file holds it. A list is split at commas.
pub fn parse_row_text(kind: RowKind, text: &str) -> Result<Value, TextError> {
    let text = text.trim();
    match kind {
        RowKind::Whole => text
            .parse::<u64>()
            .map(Value::from)
            .map_err(|_| TextError::Whole),
        RowKind::Decimal => text
            .parse::<f64>()
            .ok()
            .filter(|number| number.is_finite())
            .map(Value::from)
            .ok_or(TextError::Decimal),
        RowKind::List => Ok(Value::from(
            text.split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .collect::<Vec<_>>(),
        )),
        RowKind::Toggle => match text {
            "true" => Ok(Value::Bool(true)),
            "false" => Ok(Value::Bool(false)),
            _ => Err(TextError::Toggle),
        },
        RowKind::Choice(_) | RowKind::ThemeFile | RowKind::Text => Ok(Value::from(text)),
    }
}

/// The kind of a key [`SettingsFile::set`] takes.
fn key_kind(key: &str) -> Option<RowKind> {
    if let Some(field) = field(key) {
        Some(match field.kind {
            Kind::Bool => RowKind::Toggle,
            Kind::Number { .. } => RowKind::Whole,
            Kind::Choice(words) => RowKind::Choice(words),
            Kind::Text => RowKind::Text,
        })
    } else if float_field(key).is_some() {
        Some(RowKind::Decimal)
    } else if parse_above_key(key).is_some() {
        Some(RowKind::Choice(ABOVE_WORDS))
    } else if key == HIDDEN_ROOMS_KEY {
        Some(RowKind::List)
    } else {
        agent_key_kind(key)
    }
}

/// The kind of a per-agent key, `chairs.AGENT` or `statusline.default_models.AGENT`.
fn agent_key_kind(key: &str) -> Option<RowKind> {
    let (agent, kind) = if let Some(agent) = key.strip_prefix("chairs.") {
        (agent, RowKind::Whole)
    } else {
        let agent = key.strip_prefix("statusline.default_models.")?;
        (agent, RowKind::Text)
    };
    (!agent.is_empty() && !agent.contains('.')).then_some(kind)
}

/// `model_permissions.accounts.ACCOUNT.models.ID` (or `.efforts.ID`) as account, table and id.
/// The id is the rest of the key, so model ids containing `.` stay intact.
fn parse_permission_key(key: &str) -> Option<(&str, &str, &str)> {
    let rest = key.strip_prefix("model_permissions.accounts.")?;
    let (at, table) = ["models", "efforts"]
        .into_iter()
        .filter_map(|table| Some((rest.find(&format!(".{table}."))?, table)))
        .min()?;
    let account = &rest[..at];
    let id = &rest[at + table.len() + 2..];
    (!account.trim().is_empty() && !id.trim().is_empty()).then_some((account, table, id))
}

fn no_setting(key: &str) -> SaveError {
    SaveError::Invalid(format!("no setting {key}"))
}

impl SettingsFile {
    /// Marks `model` for `account` and saves. The built-in mark is stored as no key. Returns
    /// whether the file was written.
    pub fn choose_model_permission(
        &mut self,
        account: &str,
        model: &str,
        mark: ModelPermission,
    ) -> Result<bool, SaveError> {
        let builtin = builtin_model_mark(account, model).unwrap_or_default();
        let current = self
            .settings
            .model_permissions
            .get(account)
            .and_then(|entry| entry.models.get(model).copied());
        let target = (mark != builtin).then_some(mark);
        if current == target {
            return Ok(false);
        }
        self.set_model_permission(account, model, target)?;
        Ok(true)
    }

    /// The same for an effort, whose built-in mark is always `Ask`.
    pub fn choose_effort_permission(
        &mut self,
        account: &str,
        effort: &str,
        mark: ModelPermission,
    ) -> Result<bool, SaveError> {
        let current = self
            .settings
            .model_permissions
            .get(account)
            .and_then(|entry| entry.efforts.get(effort).copied());
        let target = (mark != ModelPermission::Ask).then_some(mark);
        if current == target {
            return Ok(false);
        }
        self.set_effort_permission(account, effort, target)?;
        Ok(true)
    }

    /// The value in use for `key`, as text [`SettingsFile::set_text`] reads back.
    pub fn get_text(&self, key: &str) -> Result<String, SaveError> {
        if let Some((account, table, id)) = parse_permission_key(key) {
            let mark = if table == "models" {
                self.settings.model_mark(account, id)
            } else {
                self.settings.effort_mark(account, id)
            };
            return Ok(mark.as_str().to_owned());
        }
        key_kind(key).ok_or_else(|| no_setting(key))?;
        Ok(match self.settings.value(key) {
            // An agent without its own `above_default` entry asks.
            None if parse_above_key(key).is_some() => "ask".to_owned(),
            None | Some(Value::Null) => String::new(),
            Some(Value::String(text)) => text,
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", "),
            Some(other) => other.to_string(),
        })
    }

    /// Sets `key` from typed text and saves, with the checks of the Settings window.
    pub fn set_text(&mut self, key: &str, text: &str) -> Result<(), SaveError> {
        if let Some((account, table, id)) = parse_permission_key(key) {
            let mark = ModelPermission::ALL
                .into_iter()
                .find(|mark| mark.as_str() == text.trim())
                .ok_or_else(|| {
                    SaveError::Invalid(format!("{key} must be one of blocked, ask, direct"))
                })?;
            if table == "models" {
                self.choose_model_permission(account, id, mark)?;
            } else {
                self.choose_effort_permission(account, id, mark)?;
            }
            return Ok(());
        }
        let kind = key_kind(key).ok_or_else(|| no_setting(key))?;
        let value = parse_row_text(kind, text).map_err(|error| {
            let wanted = match error {
                TextError::Whole => "a whole number",
                TextError::Decimal => "a number",
                TextError::Toggle => "true or false",
            };
            SaveError::Invalid(format!("{key} must be {wanted}"))
        })?;
        self.set(key, value)
    }

    /// Removes `key`, a mark included, so its default applies again, and saves.
    pub fn unset_key(&mut self, key: &str) -> Result<(), SaveError> {
        match parse_permission_key(key) {
            Some((account, "models", id)) => self.set_model_permission(account, id, None),
            Some((account, _, id)) => self.set_effort_permission(account, id, None),
            None => self.unset(key),
        }
    }
}

fn legacy_path(path: &Path) -> Option<PathBuf> {
    (path.file_name()? == FILE_NAME).then(|| path.with_file_name(LEGACY_FILE))
}

fn report_migration_error(legacy: &Path, error: &anyhow::Error) {
    static REPORTED: LazyLock<Mutex<HashSet<PathBuf>>> =
        LazyLock::new(|| Mutex::new(HashSet::new()));
    if REPORTED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(legacy.to_owned())
    {
        eprintln!("roomia: could not migrate {}: {error:#}", legacy.display());
    }
}

/// Creates the folder holding `path` and locks it, so the changed-on-disk check and the write
/// of a settings file happen as one step for every roomia writer. Released when dropped.
pub(crate) fn lock_parent(path: &Path) -> Result<fs::File, SaveError> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let io = |error: io::Error| SaveError::Io(format!("locking {}: {error}", parent.display()));
    fs::create_dir_all(parent).map_err(io)?;
    let lock = roomia_platform::fs::open_dir_lock(parent).map_err(io)?;
    lock.lock_file().map_err(io)?;
    Ok(lock)
}

fn parse_text(bytes: &[u8]) -> Result<Map<String, Value>> {
    match serde_json::from_slice::<Value>(bytes) {
        Ok(Value::Object(root)) => Ok(root),
        Ok(_) => anyhow::bail!("the file must hold one JSON object ({{ ... }})"),
        Err(error) => anyhow::bail!(
            "line {} column {}: {}",
            error.line(),
            error.column(),
            // serde_json appends " at line L column C"; it is already in front.
            error
                .to_string()
                .split(" at line ")
                .next()
                .unwrap_or_default()
        ),
    }
}

/// Older files hold `call_defaults`, a default model and effort per account, and
/// `above_default.<agent>.model|effort`. Each default becomes a `direct` mark where the account
/// has none for it, and the old keys are dropped.
fn convert_old_defaults(root: &mut Map<String, Value>) {
    if let Some(Value::Object(accounts)) = root.remove("call_defaults") {
        for (account, entry) in &accounts {
            let list = |key: &str| {
                let rows = entry.get(key).and_then(Value::as_array);
                rows.into_iter().flatten().filter_map(Value::as_str)
            };
            let models = entry
                .get("model")
                .and_then(Value::as_str)
                .into_iter()
                .chain(list("models"))
                .chain(list("approved_models"));
            for model in models {
                // `provider/model#variant` marks the model.
                let id = model.split_once('#').map_or(model, |(id, _)| id);
                add_direct_mark(root, account, "models", id);
            }
            if let Some(effort) = entry.get("effort").and_then(Value::as_str) {
                add_direct_mark(root, account, "efforts", effort);
            }
        }
    }
    if let Some(Value::Object(above)) = root.get_mut("above_default") {
        above.retain(|_, entry| {
            let Value::Object(kinds) = entry else {
                return true;
            };
            let old = kinds.remove("model").is_some() | kinds.remove("effort").is_some();
            !(old && kinds.is_empty())
        });
        if above.is_empty() {
            root.remove("above_default");
        }
    }
}

/// Marks `id` direct for `account` unless it has a mark. A `model_permissions` of another shape
/// is left for [`check`] to report.
fn add_direct_mark(root: &mut Map<String, Value>, account: &str, kind: &str, id: &str) {
    if account.trim().is_empty() || id.trim().is_empty() {
        return;
    }
    let mut table = root;
    for key in ["model_permissions", "accounts", account, kind] {
        let entry = table
            .entry(key.to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        let Value::Object(next) = entry else {
            return;
        };
        table = next;
    }
    table
        .entry(id.to_owned())
        .or_insert_with(|| ModelPermission::Direct.as_str().into());
}

/// Checks every known key in `root` and reads it into [`Settings`]. Returns the settings and the
/// unknown keys.
fn check(root: &Map<String, Value>) -> Result<(Settings, Vec<String>), String> {
    for field in FIELDS {
        let mut parts = field.key.split('.');
        let section = parts.next().unwrap_or_default();
        if parts.next().is_some()
            && let Some(value) = root.get(section)
            && !value.is_object()
        {
            return Err(format!("{section} must be an object ({{ ... }})"));
        }
        if let Some(value) = get(root, field.key) {
            // `render.gpu` keeps a word an older version wrote: it loads as it is and the app
            // shows it as Other. `set` still refuses a word outside the list.
            if field.key != "render.gpu" {
                check_value(field, value)?;
            }
        }
    }
    for field in FLOAT_FIELDS {
        let mut parts = field.key.split('.');
        let section = parts.next().unwrap_or_default();
        if parts.next().is_some()
            && let Some(value) = root.get(section)
            && !value.is_object()
        {
            return Err(format!("{section} must be an object ({{ ... }})"));
        }
        if let Some(value) = get(root, field.key) {
            check_float_value(field, value)?;
        }
    }
    if let Some(chairs) = root.get("chairs") {
        let Some(table) = chairs.as_object() else {
            return Err("chairs must be an object ({ ... })".into());
        };
        for (agent, value) in table {
            let valid = value
                .as_u64()
                .and_then(|cap| usize::try_from(cap).ok())
                .is_some_and(|cap| cap > 0);
            if !valid {
                return Err(format!("chairs.{agent} must be a positive whole number"));
            }
        }
    }
    if let Some(above) = root.get("above_default") {
        let Some(table) = above.as_object() else {
            return Err("above_default must be an object ({ ... })".into());
        };
        for (agent, value) in table {
            let Some(entry) = value.as_object() else {
                return Err(format!("above_default.{agent} must be an object"));
            };
            for (kind, value) in entry {
                if !ABOVE_KINDS.contains(&kind.as_str()) {
                    return Err(format!("above_default.{agent}.{kind} is not a setting"));
                }
                check_above_value(&format!("above_default.{agent}.{kind}"), value)?;
            }
        }
    }
    if let Some(permissions) = root.get("model_permissions") {
        check_model_permissions(permissions)?;
    }
    if let Some(models) = get(root, "statusline.default_models") {
        let Some(table) = models.as_object() else {
            return Err("statusline.default_models must be an object ({ ... })".into());
        };
        for (agent, value) in table {
            if !value.is_string() {
                return Err(format!("statusline.default_models.{agent} must be text"));
            }
        }
    }
    if let Some(hidden) = get(root, HIDDEN_ROOMS_KEY) {
        check_hidden_rooms(hidden)?;
    }
    let settings: Settings =
        serde_json::from_value(Value::Object(root.clone())).map_err(|error| error.to_string())?;
    let mut unknown = Vec::new();
    for (key, value) in root {
        if key == "chairs"
            || key == "above_default"
            || key == "model_permissions"
            || FIELDS.iter().any(|field| field.key == key)
        {
            continue;
        }
        match value {
            Value::Object(table) if is_known_section(key) => unknown.extend(
                table
                    .keys()
                    .map(|sub| format!("{key}.{sub}"))
                    .filter(|full| !is_known_key(full)),
            ),
            _ => unknown.push(key.clone()),
        }
    }
    Ok((settings, unknown))
}

fn check_model_permissions(value: &Value) -> Result<(), String> {
    let Some(table) = value.as_object() else {
        return Err("model_permissions must be an object ({ ... })".into());
    };
    if let Some(key) = table.keys().find(|key| *key != "accounts") {
        return Err(format!("model_permissions.{key} is not a setting"));
    }
    let Some(accounts) = table.get("accounts").and_then(Value::as_object) else {
        return Err("model_permissions.accounts must be an object ({ ... })".into());
    };
    for (account, entry) in accounts {
        let path = format!("model_permissions.accounts.{account}");
        let Some(entry) = entry.as_object() else {
            return Err(format!("{path} must be an object"));
        };
        for (key, marks) in entry {
            if key != "models" && key != "efforts" {
                return Err(format!("{path}.{key} is not a setting"));
            }
            let Some(marks) = marks.as_object() else {
                return Err(format!("{path}.{key} must be an object"));
            };
            for (id, mark) in marks {
                if !matches!(mark.as_str(), Some("blocked" | "ask" | "direct")) {
                    return Err(format!(
                        "{path}.{key}.{id} must be \"blocked\", \"ask\" or \"direct\""
                    ));
                }
            }
        }
    }
    Ok(())
}

fn check_value(field: &Field, value: &Value) -> Result<(), String> {
    let key = field.key;
    match field.kind {
        Kind::Bool if !value.is_boolean() => Err(format!("{key} must be true or false")),
        Kind::Number { min, max, .. } => match value.as_u64() {
            Some(number) if (min..=max).contains(&number) => Ok(()),
            _ => Err(format!("{key} must be a whole number from {min} to {max}")),
        },
        Kind::Choice(words) => match value.as_str() {
            Some(word) if words.contains(&word) => Ok(()),
            _ => Err(format!("{key} must be one of {}", words.join(", "))),
        },
        Kind::Text => match value.as_str() {
            None if value.is_null() && is_nullable_text(key) => Ok(()),
            None => Err(format!("{key} must be text")),
            Some(text) if key == "startup.room" => check_room(text),
            Some(text) if key == "profile.default" => check_profile_name(text),
            Some(text) if key == "editor.command" || key == "project_editor" => {
                check_editor_command(text).map_err(|error| error.replacen("editor.command", key, 1))
            }
            Some(text)
                if key == THEME_FILE_KEY && !text.is_empty() && !is_theme_file_name(text) =>
            {
                Err(format!(
                    "{key} must be a .toml filename in the themes folder"
                ))
            }
            Some(_) => Ok(()),
        },
        Kind::Bool => Ok(()),
    }
}

pub fn is_theme_file_name(name: &str) -> bool {
    let path = Path::new(name);
    !name.contains('\0')
        && path.file_name() == Some(path.as_os_str())
        && path.extension().is_some_and(|ext| ext == "toml")
}

/// The theme files offered beside `default` (the default theme file), from its `themes` folder,
/// in display order.
pub fn theme_files(default: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(default.with_file_name("themes")) else {
        return Vec::new();
    };
    let mut files: Vec<_> = entries
        .filter_map(std::result::Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            (is_theme_file_name(&name) && entry.path().is_file()).then_some(name)
        })
        .collect();
    files.sort_unstable_by(|left, right| file_label(left).cmp(file_label(right)));
    files
}

/// A theme file's name as shown: without `.toml`.
pub fn file_label(name: &str) -> &str {
    name.strip_suffix(".toml").unwrap_or(name)
}

/// The check before a write of hardware.toml. Its reader is lenient (a bad value warns and keeps
/// the default), so only text that is not TOML is refused.
pub fn check_hardware_text(text: &str) -> Result<(), String> {
    toml::from_str::<toml::Table>(text)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// The value typed for the hardware.toml key `key` (a [`PERFORMANCE`] row), as the file holds it.
pub fn hardware_value(key: &str, text: &str) -> Result<toml_edit::Value, String> {
    let row = PERFORMANCE
        .iter()
        .find(|row| row.key == key)
        .ok_or_else(|| {
            let keys: Vec<&str> = PERFORMANCE.iter().map(|row| row.key).collect();
            format!(
                "no hardware setting {key}; the keys are {}",
                keys.join(", ")
            )
        })?;
    let value = parse_row_text(row.kind, text).map_err(|error| {
        let wanted = match error {
            TextError::Whole => "a whole number",
            TextError::Decimal => "a number",
            TextError::Toggle => "true or false",
        };
        format!("{key} must be {wanted}")
    })?;
    // The app's dropdown only offers these words.
    if let RowKind::Choice(words) = row.kind
        && !value.as_str().is_some_and(|word| words.contains(&word))
    {
        return Err(format!("{key} must be one of {}", words.join(", ")));
    }
    Ok(match value {
        Value::Bool(flag) => flag.into(),
        Value::Number(number) => match number.as_u64() {
            Some(whole) => i64::try_from(whole).unwrap_or(i64::MAX).into(),
            None => number.as_f64().unwrap_or_default().into(),
        },
        other => other.as_str().unwrap_or_default().into(),
    })
}

/// A light check of the editor template, so a save refuses what the app could never run: an
/// unclosed quote or an unknown `{placeholder}`. The app splits the template itself.
fn check_editor_command(text: &str) -> Result<(), String> {
    let mut quote = None;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match (quote, ch) {
            (None, '"' | '\'') => quote = Some(ch),
            (Some(open), ch) if ch == open => quote = None,
            // Inside double quotes `\"` and `\\` are escapes.
            (Some('"'), '\\') if matches!(chars.peek(), Some('"' | '\\')) => {
                chars.next();
            }
            _ => {}
        }
    }
    if quote.is_some() {
        return Err("editor.command has a quote that is never closed".into());
    }
    let mut rest = text;
    while let Some(start) = rest.find('{') {
        let Some(end) = rest[start..].find('}') else {
            return Err("editor.command has a `{` without a closing `}`".into());
        };
        let name = &rest[start + 1..start + end];
        if !matches!(name, "file" | "line" | "col") {
            return Err(format!(
                "editor.command has an unknown placeholder {{{name}}}; use {{file}}, {{line}} or {{col}}"
            ));
        }
        rest = &rest[start + end + 1..];
    }
    if !text.trim().is_empty() && !text.contains("{file}") {
        return Err("editor.command needs {file}, or leave it empty for the default app".into());
    }
    Ok(())
}

fn is_nullable_text(key: &str) -> bool {
    matches!(
        key,
        "posture.leader"
            | "posture.conserve"
            | "posture.balanced"
            | "posture.spend"
            | "posture.unknown"
    )
}

fn check_float_value(field: &FloatField, value: &Value) -> Result<(), String> {
    let key = field.key;
    let Some(number) = value.as_f64().filter(|number| number.is_finite()) else {
        return Err(format!("{key} must be a number"));
    };
    if number < field.min {
        return Err(format!("{key} must be at least {}", field.min));
    }
    if let Some(max) = field.max
        && number > max
    {
        return Err(format!("{key} must be from {} to {max}", field.min));
    }
    Ok(())
}

fn check_profile_name(text: &str) -> Result<(), String> {
    if crate::profile::valid_name(text) {
        Ok(())
    } else {
        Err(
            "profile.default must be a valid profile name (lowercase letters, digits, - and _)"
                .into(),
        )
    }
}

fn check_room(text: &str) -> Result<(), String> {
    if matches!(text, "none" | "last") || Path::new(text).is_absolute() {
        Ok(())
    } else {
        Err("startup.room must be none, last or an absolute folder path".into())
    }
}

fn get<'a>(root: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    let (section, rest) = match key.split_once('.') {
        Some((section, rest)) => (section, Some(rest)),
        None => (key, None),
    };
    let value = root.get(section)?;
    match rest {
        None => Some(value),
        Some(rest) => get(value.as_object()?, rest),
    }
}

fn insert(root: &mut Map<String, Value>, key: &str, value: Value) -> Result<(), String> {
    match key.split_once('.') {
        None => {
            root.insert(key.to_owned(), value);
            Ok(())
        }
        Some((section, rest)) => {
            let entry = root
                .entry(section.to_owned())
                .or_insert_with(|| Value::Object(Map::new()));
            match entry {
                Value::Object(table) => insert(table, rest, value),
                _ => Err(format!("{section} must be an object ({{ ... }})")),
            }
        }
    }
}

/// Removes a key, and the tables it leaves empty.
fn remove(root: &mut Map<String, Value>, key: &str) {
    match key.split_once('.') {
        None => {
            root.remove(key);
        }
        Some((section, rest)) => {
            if let Some(Value::Object(table)) = root.get_mut(section) {
                remove(table, rest);
                if table.is_empty() {
                    root.remove(section);
                }
            }
        }
    }
}

/// Removes `model_permissions.accounts.<account>.<kind>.<id>` without splitting on `.`,
/// pruning any tables left empty.
fn remove_permission(root: &mut Map<String, Value>, account: &str, kind: &str, id: &str) -> bool {
    let Some(Value::Object(perms)) = root.get_mut("model_permissions") else {
        return false;
    };
    let Some(Value::Object(accounts)) = perms.get_mut("accounts") else {
        return false;
    };
    let Some(Value::Object(entry)) = accounts.get_mut(account) else {
        return false;
    };
    let Some(Value::Object(table)) = entry.get_mut(kind) else {
        return false;
    };
    if table.remove(id).is_none() {
        return false;
    }
    if table.is_empty() {
        entry.remove(kind);
    }
    if entry.is_empty() {
        accounts.remove(account);
    }
    if accounts.is_empty() {
        perms.remove("accounts");
    }
    if perms.is_empty() {
        root.remove("model_permissions");
    }
    true
}

fn to_toml(value: &Value) -> Option<toml::Value> {
    Some(match value {
        Value::Null => return None,
        Value::Bool(flag) => toml::Value::Boolean(*flag),
        Value::Number(number) => match number.as_i64() {
            Some(whole) => toml::Value::Integer(whole),
            None => toml::Value::Float(number.as_f64()?),
        },
        Value::String(text) => toml::Value::String(text.clone()),
        Value::Array(items) => toml::Value::Array(items.iter().filter_map(to_toml).collect()),
        Value::Object(table) => toml::Value::Table(
            table
                .iter()
                .filter_map(|(key, value)| Some((key.clone(), to_toml(value)?)))
                .collect(),
        ),
    })
}

fn from_toml(value: toml::Value) -> Result<Value> {
    Ok(match value {
        toml::Value::String(text) => Value::String(text),
        toml::Value::Integer(number) => Value::from(number),
        toml::Value::Float(number) => Value::Number(
            serde_json::Number::from_f64(number).context("non-finite numbers have no JSON form")?,
        ),
        toml::Value::Boolean(flag) => Value::Bool(flag),
        toml::Value::Datetime(date) => Value::String(date.to_string()),
        toml::Value::Array(items) => {
            Value::Array(items.into_iter().map(from_toml).collect::<Result<_>>()?)
        }
        toml::Value::Table(table) => Value::Object(
            table
                .into_iter()
                .map(|(key, value)| Ok((key, from_toml(value)?)))
                .collect::<Result<_>>()?,
        ),
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn hardware_values_are_checked_like_the_app_rows() {
        let value = |key, text| super::hardware_value(key, text).map(|value| value.to_string());
        assert_eq!(value("level", "max"), Ok("\"max\"".to_owned()));
        assert_eq!(value("custom.graph.label_limit", "42"), Ok("42".to_owned()));
        assert_eq!(
            value("custom.motion.animations", "false"),
            Ok("false".to_owned())
        );
        for (key, text) in [
            ("level", "ultra"),
            ("custom.graph.label_limit", "-1"),
            ("custom.motion.animations", "yes"),
            ("no.such", "1"),
        ] {
            assert!(value(key, text).is_err(), "{key} {text}");
        }
    }

    #[test]
    fn builtin_model_marks() {
        let mut settings = Settings::default();
        for (account, model) in [
            ("codex", "gpt-6.3-astra"),
            ("claude", "claude-sonnet-5-5"),
            ("claude", "claude-sonnet-5-6"),
            ("claude", "claude-haiku-5-5"),
            ("claude3", "claude-sonnet-5-5"),
            ("claude2", "claude-haiku-5-5"),
            ("agy", "gemini-4-neon"),
            ("agy", "gemini-4-neon-high"),
        ] {
            assert_eq!(settings.model_mark(account, model), ModelPermission::Direct);
            assert_eq!(
                builtin_model_mark(account, model),
                Some(ModelPermission::Direct)
            );
        }
        for (account, model) in [
            ("codex", "gpt-6.3"),
            ("claude", "claude-opus-5-5"),
            ("agy", "gemini-4-carbon"),
            ("agy", "gemini-4-neonx"),
            ("cursor", "claude-sonnet-5-5"),
        ] {
            assert_eq!(settings.model_mark(account, model), ModelPermission::Ask);
            assert_eq!(builtin_model_mark(account, model), None);
        }
        assert_eq!(settings.effort_mark("claude", "high"), ModelPermission::Ask);
        for (mark, wanted) in [
            (ModelPermission::Ask, ModelPermission::Ask),
            (ModelPermission::Blocked, ModelPermission::Blocked),
        ] {
            let entry = settings
                .model_permissions
                .entry("claude".into())
                .or_default();
            entry.models.insert("claude-sonnet-5-5".into(), mark);
            assert_eq!(settings.model_mark("claude", "claude-sonnet-5-5"), wanted);
            // Another model of the same account still gets its built-in mark.
            assert_eq!(
                settings.model_mark("claude", "claude-haiku-5-5"),
                ModelPermission::Direct
            );
        }
    }

    use serde_json::json;

    use super::*;

    #[test]
    fn build_scratch_defaults_to_disk_and_reads_the_ram_cap() {
        assert_eq!(BuildScratch::parse(""), BuildScratch::Disk);
        assert_eq!(BuildScratch::parse("level = \"high\""), BuildScratch::Disk);
        assert_eq!(BuildScratch::parse("not toml ["), BuildScratch::Disk);
        assert_eq!(
            BuildScratch::parse("[custom.build]\nscratch = \"disk\"\nscratch_ram_mb = 10\n"),
            BuildScratch::Disk
        );
        assert_eq!(
            BuildScratch::parse("[custom.build]\nscratch = \"bogus\"\n"),
            BuildScratch::Disk
        );
        assert_eq!(
            BuildScratch::parse("[custom.build]\nscratch = \"ram\"\n"),
            BuildScratch::Ram(BUILD_SCRATCH_RAM_MB)
        );
        assert_eq!(
            BuildScratch::parse("[custom.build]\nscratch = \"ram\"\nscratch_ram_mb = 512\n"),
            BuildScratch::Ram(512)
        );
        assert_eq!(
            BuildScratch::parse("[custom.build]\nscratch = \"ram\"\nscratch_ram_mb = -1\n"),
            BuildScratch::Ram(BUILD_SCRATCH_RAM_MB)
        );
        assert_eq!(
            BuildScratch::parse("custom.build.scratch = \"ram\"\n"),
            BuildScratch::Ram(BUILD_SCRATCH_RAM_MB)
        );
        let row = PERFORMANCE
            .iter()
            .find(|row| row.key == "custom.build.scratch")
            .unwrap();
        assert_eq!(row.default, "disk");
        assert_eq!(row.kind, RowKind::Choice(&["disk", "ram"]));
    }

    fn file(text: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        fs::write(&path, text).unwrap();
        (dir, path)
    }

    #[test]
    fn the_keys_few_people_change_are_advanced() {
        assert!(field("poll.room_ms").unwrap().advanced);
        assert!(field("poll.registry_ms").unwrap().advanced);
        assert!(field("poll.wake_ms").unwrap().advanced);
        assert!(field("close.confirm_running").is_some_and(|field| !field.advanced));
    }

    #[test]
    fn idle_mail_delay_defaults_to_a_minute_and_zero_is_allowed() {
        assert_eq!(Settings::default().leader.idle_mail_s, 60);
        let (_dir, path) = file("{}");
        let mut loaded = SettingsFile::load(&path).unwrap();
        loaded.set("leader.idle_mail_s", json!(0)).unwrap();
        assert_eq!(loaded.settings().leader.idle_mail_s, 0);
        assert!(loaded.set("leader.idle_mail_s", json!(3601)).is_err());
    }

    #[test]
    fn the_listing_marks_advanced_keys_with_their_defaults() {
        let default = listing(false);
        assert!(default.iter().all(|row| !row.advanced));
        assert!(default.iter().any(|row| row.key == "startup.tab"));
        assert!(default.iter().all(|row| row.key != "poll.room_ms"));
        let all = listing(true);
        let room = all.iter().find(|row| row.key == "poll.room_ms").unwrap();
        assert!(room.advanced);
        assert_eq!(room.default, "1000");
        assert!(!room.help.is_empty() && !room.help.contains('\n'));
        let wake = all.iter().find(|row| row.key == "poll.wake_ms").unwrap();
        assert!(wake.advanced);
        assert_eq!(wake.default, "1000");
        assert!(!wake.help.is_empty() && !wake.help.contains('\n'));
        let binary = all.iter().find(|row| row.key == "roomia_binary").unwrap();
        assert_eq!(binary.default, "(empty)");
        for key in [
            "debug.fps_overlay",
            "custom.graph.label_limit",
            "tiers",
            "limits.weekly",
        ] {
            assert!(
                all.iter().any(|row| row.key == key && row.advanced),
                "{key}"
            );
        }
        assert!(
            all.iter()
                .any(|row| row.key == "graph.lens" && row.advanced)
        );
        assert!(
            all.iter()
                .any(|row| row.key == "layout.tabs" && !row.advanced)
        );
    }

    #[test]
    fn above_default_modes_default_to_ask_and_are_checked() {
        let (_dir, path) = file(r#"{"above_default": {"claude": {"role": "deny"}}}"#);
        let mut loaded = SettingsFile::load(&path).unwrap();
        assert!(loaded.unknown().is_empty());
        let modes = loaded.settings().above_modes("claude", "claude");
        assert_eq!(modes.role, AboveDefault::Deny);
        assert_eq!(modes.caps, AboveDefault::Ask);
        // An agent without an entry takes its account's; with neither, every kind asks.
        assert_eq!(loaded.settings().above_modes("review", "claude"), modes);
        assert_eq!(
            loaded.settings().above_modes("codex", "codex"),
            AboveModes::default()
        );
        loaded
            .set("above_default.codex.caps", json!("reason"))
            .unwrap();
        assert_eq!(
            loaded.settings().above_modes("codex", "codex").caps,
            AboveDefault::Reason
        );
        assert!(
            loaded
                .set("above_default.codex.caps", json!("allow"))
                .is_err()
        );
        assert!(
            loaded
                .set("above_default.codex.tokens", json!("ask"))
                .is_err()
        );
        loaded.unset("above_default.codex.caps").unwrap();
        assert!(!loaded.settings().above_default.contains_key("codex"));
        // An agent entry for one kind keeps the account's other kinds.
        loaded
            .set("above_default.review.caps", json!("reason"))
            .unwrap();
        let review = loaded.settings().above_modes("review", "claude");
        assert_eq!(review.caps, AboveDefault::Reason);
        assert_eq!(review.role, AboveDefault::Deny);
        let (_dir, path) = file(r#"{"above_default": {"claude": {"role": "never"}}}"#);
        let error = format!("{:#}", SettingsFile::load(&path).unwrap_err());
        assert!(
            error.contains("above_default.claude.role must be one of"),
            "{error}"
        );
    }

    #[test]
    fn editor_command_is_checked_on_read_and_on_save() {
        assert_eq!(Settings::default().editor.command, "");
        let (_dir, path) = file(r#"{"editor": {"command": "code -g {file}:{line}"}}"#);
        let loaded = SettingsFile::load(&path).unwrap();
        assert_eq!(loaded.settings().editor.command, "code -g {file}:{line}");
        assert!(loaded.unknown().is_empty());
        for good in ["", "ed {file}", r#"ed --t "a \" b" '{file}' ;x"#] {
            assert_eq!(check_editor_command(good), Ok(()), "{good}");
        }
        for (bad, why) in [
            (r#"ed "{file}"#, "never closed"),
            ("ed {file", "without a closing"),
            ("ed {path}", "unknown placeholder"),
            ("ed --wait", "needs {file}"),
        ] {
            let error = check_editor_command(bad).unwrap_err();
            assert!(error.contains(why), "{bad}: {error}");
        }
        let dir = tempfile::tempdir().unwrap();
        let mut file = SettingsFile::load(&dir.path().join(FILE_NAME)).unwrap();
        assert!(file.set("editor.command", json!("ed {path}")).is_err());
        assert!(file.set("editor.command", json!("ed {file}")).is_ok());
    }

    #[test]
    fn old_default_models_and_efforts_become_direct_marks() {
        let old = r#"{"above_default": {"claude": {"model": "deny", "effort": "reason"},
                                        "codex": {"effort": "deny", "caps": "reason"}},
                      "call_defaults": {
                        "claude": {"model": "sonnet", "effort": "high", "approved_models": ["haiku"]},
                        "codex": {"model": "", "effort": ""},
                        "opencode": {"models": ["a/x", "b/y:free#high"]}}}"#;
        let (_dir, path) = file(old);
        let loaded = SettingsFile::load(&path).unwrap();
        assert!(loaded.unknown().is_empty());
        let marks = &loaded.settings().model_permissions;
        let direct = |ids: &[&str]| {
            ids.iter()
                .map(|id| ((*id).to_owned(), ModelPermission::Direct))
                .collect::<BTreeMap<_, _>>()
        };
        assert_eq!(marks["claude"].models, direct(&["haiku", "sonnet"]));
        assert_eq!(marks["claude"].efforts, direct(&["high"]));
        assert_eq!(marks["opencode"].models, direct(&["a/x", "b/y:free"]));
        // Empty text converts to nothing.
        assert!(!marks.contains_key("codex"));
        assert!(loaded.explicit("call_defaults").is_none());
        assert!(!loaded.settings().above_default.contains_key("claude"));
        assert_eq!(
            loaded.settings().above_modes("codex", "codex").caps,
            AboveDefault::Reason
        );
    }

    #[test]
    fn a_mark_wins_over_an_old_default_and_a_saved_conversion_stays() {
        let old = r#"{"call_defaults": {"claude": {"model": "sonnet", "effort": "high",
                                                  "approved_models": ["haiku", "opus"]}},
                      "model_permissions": {"accounts": {"claude": {
                        "models": {"sonnet": "blocked", "haiku": "ask"},
                        "efforts": {"high": "ask"}}}}}"#;
        let (_dir, path) = file(old);
        let mut loaded = SettingsFile::load(&path).unwrap();
        let settings = loaded.settings().clone();
        assert_eq!(
            settings.model_mark("claude", "sonnet"),
            ModelPermission::Blocked
        );
        assert_eq!(settings.model_mark("claude", "haiku"), ModelPermission::Ask);
        assert_eq!(settings.effort_mark("claude", "high"), ModelPermission::Ask);
        assert_eq!(
            settings.model_mark("claude", "opus"),
            ModelPermission::Direct
        );
        assert!(
            loaded
                .set("call_defaults.claude.model", json!("x"))
                .is_err()
        );
        loaded.set("poll.wake_ms", json!(500)).unwrap();
        let saved = fs::read_to_string(&path).unwrap();
        assert!(!saved.contains("call_defaults"), "{saved}");
        let again = SettingsFile::load(&path).unwrap();
        assert_eq!(
            again.settings().model_permissions,
            settings.model_permissions
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), saved);
    }

    #[test]
    fn the_local_model_is_the_first_one_marked_direct() {
        let (_dir, path) = file(
            r#"{"model_permissions": {"accounts": {"local": {"models":
                {"local/a": "blocked", "local/b": "direct", "local/c": "direct"}}}}}"#,
        );
        let loaded = SettingsFile::load(&path).unwrap();
        assert_eq!(loaded.settings().local_model(), "local/b");
        assert_eq!(
            Settings::default().local_model(),
            crate::adapters::local::DEFAULT_MODEL
        );
    }

    #[test]
    fn a_missing_file_gives_the_defaults_and_a_save_creates_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("roomia").join(FILE_NAME);
        let mut file = SettingsFile::load(&path).unwrap();
        assert!(!file.exists());
        assert_eq!(file.settings(), &Settings::default());
        assert!(file.unknown().is_empty());
        file.set("poll.room_ms", json!(500)).unwrap();
        assert_eq!(file.settings().poll.room_ms, 500);
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text, "{\n  \"poll\": {\n    \"room_ms\": 500\n  }\n}\n");
        assert_eq!(
            SettingsFile::load(&path).unwrap().settings(),
            file.settings()
        );
    }

    #[test]
    fn migrates_all_legacy_tables_once_and_preserves_unknown_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let legacy = dir.path().join(LEGACY_FILE);
        let archive = dir.path().join(MIGRATED_FILE);
        let original = r#"
keep_minutes = 8.5
keep_prompts = 9
default_models = { codex = "gpt", claude = "haiku" }

[profile]
default = "mine"
future = { nested = ["kept", "also kept"] }
[posture]
tight_used = 70.5
[chairs]
codex = 2
[statusline]
keep_prompts = 3
[statusline.default_models]
claude = "sonnet"
[on_finish]
report = false
"#;
        fs::write(&legacy, original).unwrap();

        let mut file = SettingsFile::load(&path).unwrap();
        let settings = file.settings();
        assert_eq!(settings.profile.default, "mine");
        assert_eq!(settings.posture.tight_used, 70.5);
        assert_eq!(settings.chairs["codex"], 2);
        assert_eq!(settings.statusline.keep_prompts, 3);
        assert_eq!(settings.statusline.keep_minutes, 8.5);
        assert_eq!(settings.statusline.default_models["claude"], "sonnet");
        assert_eq!(settings.statusline.default_models["codex"], "gpt");
        assert!(!settings.on_finish.report);
        assert_eq!(file.unknown(), ["profile.future"]);
        assert_eq!(fs::read_to_string(&archive).unwrap(), original);
        assert!(!legacy.exists());

        file.unset("profile.default").unwrap();
        let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            saved["profile"]["future"],
            json!({"nested": ["kept", "also kept"]})
        );
        assert!(
            SettingsFile::load(&path)
                .unwrap()
                .explicit("profile.default")
                .is_none()
        );
        assert_eq!(fs::read_to_string(archive).unwrap(), original);
    }

    #[test]
    fn migration_keeps_an_existing_json_table_in_full() {
        let (dir, path) = file(r#"{"chairs":{"codex":4},"profile":{},"future":{"keep":true}}"#);
        let legacy = dir.path().join(LEGACY_FILE);
        fs::write(
            &legacy,
            "[chairs]\ncodex = 2\nclaude = 3\n[profile]\ndefault = 'legacy'\n[on_finish]\nreport = false\n",
        )
        .unwrap();

        let settings = SettingsFile::load(&path).unwrap();
        assert_eq!(
            settings.settings().chairs,
            BTreeMap::from([("codex".to_owned(), 4)])
        );
        assert!(settings.explicit("profile.default").is_none());
        assert!(!settings.settings().on_finish.report);
        assert_eq!(settings.explicit("future.keep"), Some(&json!(true)));
        assert!(!legacy.exists());
        assert!(dir.path().join(MIGRATED_FILE).is_file());
    }

    #[test]
    fn failed_migration_leaves_both_files_untouched() {
        for original in ["[profile\n", "[profile]\ndefault = '../invalid'\n"] {
            let json = r#"{"future":{"keep":true}}"#;
            let (dir, path) = file(json);
            let legacy = dir.path().join(LEGACY_FILE);
            fs::write(&legacy, original).unwrap();

            let mut settings = SettingsFile::load(&path).unwrap();
            assert!(settings.explicit("profile.default").is_none());
            assert!(settings.set("profile.default", json!("mine")).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), json);
            assert_eq!(fs::read_to_string(&legacy).unwrap(), original);
            assert!(!dir.path().join(MIGRATED_FILE).exists());
        }
    }

    #[test]
    fn migration_preserves_an_existing_archive() {
        let json = r#"{"future":true}"#;
        let (dir, path) = file(json);
        let legacy = dir.path().join(LEGACY_FILE);
        let archive = dir.path().join(MIGRATED_FILE);
        fs::write(&legacy, "[chairs]\ncodex = 2\n").unwrap();
        fs::write(&archive, "# earlier archive\n").unwrap();

        assert!(
            SettingsFile::load(&path)
                .unwrap()
                .settings()
                .chairs
                .is_empty()
        );
        assert_eq!(fs::read_to_string(path).unwrap(), json);
        assert_eq!(fs::read_to_string(legacy).unwrap(), "[chairs]\ncodex = 2\n");
        assert_eq!(fs::read_to_string(archive).unwrap(), "# earlier archive\n");
    }

    #[test]
    fn unknown_keys_are_listed_and_kept_on_save() {
        let (_dir, path) = file(
            r#"{"future": {"a": 1}, "poll": {"room_ms": 1500, "later_ms": 4},
                "posture": {"mode": "auto"}, "close": {"confirm_running": false}}"#,
        );
        let mut file = SettingsFile::load(&path).unwrap();
        assert_eq!(file.unknown(), ["future", "poll.later_ms"]);
        assert_eq!(file.settings().poll.room_ms, 1500);
        assert!(!file.settings().close.confirm_running);
        assert_eq!(file.settings().poll.jobs_ms, Poll::default().jobs_ms);
        file.set("quota.error_visible_s", json!(10)).unwrap();
        let back: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(back["future"], json!({"a": 1}));
        assert_eq!(back["poll"], json!({"room_ms": 1500, "later_ms": 4}));
        assert_eq!(back["posture"], json!({"mode": "auto"}));
        assert_eq!(back["quota"], json!({"error_visible_s": 10}));
        assert_eq!(back["close"], json!({"confirm_running": false}));
    }

    #[test]
    fn an_edit_made_on_disk_after_the_read_is_not_overwritten() {
        let (_dir, path) = file("{\"poll\": {\"room_ms\": 1500}}\n");
        let mut file = SettingsFile::load(&path).unwrap();
        assert!(!file.changed_on_disk().unwrap());
        fs::write(&path, "{\"poll\": {\"room_ms\": 2500}}\n").unwrap();
        assert!(file.changed_on_disk().unwrap());
        assert_eq!(
            file.set("poll.jobs_ms", json!(3000)),
            Err(SaveError::ChangedOnDisk)
        );
        assert_eq!(file.unset("poll.room_ms"), Err(SaveError::ChangedOnDisk));
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "{\"poll\": {\"room_ms\": 2500}}\n"
        );
        // Keep mine: read again, then set the key on top of the other edit.
        let mut file = SettingsFile::load(&path).unwrap();
        file.set("poll.jobs_ms", json!(3000)).unwrap();
        let settings = SettingsFile::load(&path).unwrap().settings().clone();
        assert_eq!((settings.poll.room_ms, settings.poll.jobs_ms), (2500, 3000));
        // A file created after a read of no file counts as a change too.
        let dir = tempfile::tempdir().unwrap();
        let fresh = dir.path().join(FILE_NAME);
        let mut empty = SettingsFile::load(&fresh).unwrap();
        fs::write(&fresh, "{}").unwrap();
        assert_eq!(
            empty.set("poll.room_ms", json!(500)),
            Err(SaveError::ChangedOnDisk)
        );
    }

    #[test]
    fn bad_values_are_refused_on_read_and_on_save() {
        for (text, wanted) in [
            (
                "{\"poll\": {\"room_ms\": \"fast\"}}",
                "poll.room_ms must be a whole number",
            ),
            ("{\"poll\": {\"room_ms\": 5}}", "from 200 to 600000"),
            ("{\"poll\": 3}", "poll must be an object"),
            (
                "{\"startup\": {\"tab\": \"plans\"}}",
                "leader, jobs, memory",
            ),
            (
                "{\"startup\": {\"room\": \"relative/dir\"}}",
                "absolute folder path",
            ),
            ("{\"close\": {\"confirm_running\": 1}}", "true or false"),
            (
                "{\"profile\": {\"default\": \"../bad\"}}",
                "valid profile name",
            ),
            ("{\"posture\": {\"spare_within\": 2.0}}", "from 0 to 1"),
            ("{\"chairs\": {\"codex\": 0}}", "positive whole number"),
            (
                "{\"chairs\": {\"codex\": \"two\"}}",
                "positive whole number",
            ),
            ("{\"statusline\": {\"keep_minutes\": -1}}", "at least 0"),
            (
                "{\"statusline\": {\"default_models\": {\"claude\": 1}}}",
                "must be text",
            ),
            ("{\"on_finish\": {\"leave_after\": -2}}", "at least 0"),
            (
                "{\"on_finish\": {\"verbosity\": \"verbose\"}}",
                "must be one of short, normal, full",
            ),
            (
                "{\"on_finish\": {\"report\": \"yes\"}}",
                "must be true or false",
            ),
            ("[1, 2]", "one JSON object"),
            ("{\"poll\": {\n  \"room_ms\": 1000,\n}", "line 3"),
        ] {
            let (_dir, path) = file(text);
            let error = format!("{:#}", SettingsFile::load(&path).unwrap_err());
            assert!(error.contains(wanted), "{text}: {error}");
        }
        let (_dir, path) = file("{}");
        let mut file = SettingsFile::load(&path).unwrap();
        assert!(matches!(
            file.set("poll.room_ms", json!(-1)),
            Err(SaveError::Invalid(_))
        ));
        assert!(matches!(
            file.set("poll.nothing", json!(1)),
            Err(SaveError::Invalid(_))
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), "{}");
    }

    #[test]
    fn unset_drops_the_key_and_empty_tables() {
        let (_dir, path) = file("{\"poll\": {\"room_ms\": 1500}, \"roomia_binary\": \"/x\"}");
        let mut file = SettingsFile::load(&path).unwrap();
        assert_eq!(file.explicit("roomia_binary"), Some(&json!("/x")));
        file.unset("poll.room_ms").unwrap();
        assert_eq!(file.explicit("poll.room_ms"), None);
        assert_eq!(file.settings().poll.room_ms, 1000);
        let back: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(back, json!({"roomia_binary": "/x"}));
    }

    #[test]
    fn typed_text_sets_reads_and_unsets_keys_and_marks() {
        let (_dir, path) = file("{}");
        let mut settings = SettingsFile::load(&path).unwrap();
        let mark = "model_permissions.accounts.codex.models.gpt-6.3-astra";
        for (key, text) in [("poll.room_ms", "2000"), (mark, "blocked")] {
            settings.set_text(key, text).unwrap();
            assert_eq!(settings.get_text(key).unwrap(), text, "{key}");
        }
        assert!(settings.set_text("poll.room_ms", "soon").is_err());
        assert!(settings.set_text("startup.tab", "nowhere").is_err());
        assert!(settings.set_text(mark, "always").is_err());
        assert!(settings.set_text("no.such", "1").is_err());
        settings.unset_key("poll.room_ms").unwrap();
        // The built-in mark is stored as no key.
        settings.set_text(mark, "direct").unwrap();
        assert!(settings.settings().model_permissions.is_empty());
        assert_eq!(settings.get_text("poll.room_ms").unwrap(), "1000");
        assert_eq!(fs::read_to_string(&path).unwrap().trim(), "{}");
    }

    #[test]
    fn hidden_rooms_are_a_list_of_ids_kept_beside_the_other_sidebar_keys() {
        let (_dir, path) = file(r#"{"sidebar": {"show_missing": true}}"#);
        let mut settings = SettingsFile::load(&path).unwrap();
        assert!(settings.settings().sidebar.hidden_rooms.is_empty());
        settings
            .set(HIDDEN_ROOMS_KEY, json!(["id-a", "/w/b/.roomia"]))
            .unwrap();
        let again = SettingsFile::load(&path).unwrap();
        assert_eq!(
            again.settings().sidebar.hidden_rooms,
            ["id-a", "/w/b/.roomia"]
        );
        assert!(again.settings().sidebar.show_missing);
        assert!(again.unknown().is_empty());
        assert!(settings.set(HIDDEN_ROOMS_KEY, json!("id-a")).is_err());
        assert!(settings.set(HIDDEN_ROOMS_KEY, json!([1])).is_err());
        settings.unset(HIDDEN_ROOMS_KEY).unwrap();
        assert!(settings.settings().sidebar.hidden_rooms.is_empty());
        let (_other, bad) = file(r#"{"sidebar": {"hidden_rooms": {"a": 1}}}"#);
        assert!(SettingsFile::load(&bad).is_err());
    }

    #[test]
    fn every_field_has_a_default_that_passes_its_own_check() {
        for field in FIELDS {
            let value = Settings::default_value(field.key)
                .unwrap_or_else(|| panic!("{} has no default", field.key));
            check_value(field, &value).unwrap();
            assert_eq!(Settings::default().value(field.key), Some(value));
        }
        // Every key of the struct is known to check() and none shows up as unknown.
        let defaults = serde_json::to_value(Settings::default()).unwrap();
        let root = defaults.as_object().unwrap();
        let (parsed, unknown) = check(root).unwrap();
        assert_eq!(parsed, Settings::default());
        assert!(unknown.is_empty(), "{unknown:?}");
        for (key, value) in root {
            if ["chairs", "above_default", "model_permissions"].contains(&key.as_str()) {
                continue;
            }
            match value {
                Value::Object(table) => {
                    for sub in table.keys() {
                        assert!(is_known_key(&format!("{key}.{sub}")), "{key}.{sub}");
                    }
                }
                _ => assert!(field(key).is_some(), "{key}"),
            }
        }
    }

    #[test]
    fn leader_view_defaults_to_the_terminal_and_a_room_can_override_it() {
        let default = Settings::default().leader.view;
        assert_eq!(
            default.parse::<LeaderViewMode>().ok(),
            Some(LeaderViewMode::Terminal)
        );
        for word in LEADER_VIEWS {
            assert!(word.parse::<LeaderViewMode>().is_ok(), "{word}");
        }
        assert_eq!(
            room_leader_view("[leader]\nview = \"chat\"\n"),
            Some(LeaderViewMode::Chat)
        );
        assert_eq!(
            room_leader_view("[leader]\nview = \"terminal\"\n"),
            Some(LeaderViewMode::Terminal)
        );
        for none in [
            "",
            "[leader]\nmax_unread = 1\n",
            "[leader]\nview = \"split\"\n",
            "[leader]\nview = 1\n",
            "not toml [",
        ] {
            assert_eq!(room_leader_view(none), None, "{none}");
        }
    }

    #[test]
    fn approval_policies_are_scoped_to_account_and_kind() {
        use crate::call_approval::Kind;
        let (_dir, path) = file(r#"{"approvals":{"role":"allow"}}"#);
        let mut file = SettingsFile::load(&path).unwrap();
        file.set_approval_policy("a.b", Kind::Caps, Some(ApprovalTimeout::Allow))
            .unwrap();
        file.set_approval_policy("a.b", Kind::Role, Some(ApprovalTimeout::Deny))
            .unwrap();
        let mut file = SettingsFile::load(&path).unwrap();
        let approvals = &file.settings().approvals;
        assert_eq!(
            approvals.policy("a.b", Kind::Caps),
            Some(ApprovalTimeout::Allow)
        );
        assert_eq!(
            approvals.policy("a.b", Kind::Role),
            Some(ApprovalTimeout::Deny)
        );
        assert_eq!(approvals.policy("a.b", Kind::QuotaAsk), None);
        assert_eq!(approvals.policy("a", Kind::Caps), None);
        assert_eq!(approvals.timeout(Kind::Role), ApprovalTimeout::Deny);
        file.set_approval_policy("a.b", Kind::Caps, None).unwrap();
        assert_eq!(file.settings().approvals.policy("a.b", Kind::Caps), None);
    }

    #[test]
    fn config_sections_parse_into_typed_settings_and_come_back_as_toml() {
        let (_dir, path) = file(
            r#"{"profile": {"default": "mine"},
                "posture": {"mode": "auto", "tight_used": 70.5, "leader": null},
                "chairs": {"claude": 2},
                "statusline": {"keep_prompts": 3, "keep_minutes": 8.5, "icons": "text",
                    "default_models": {"claude": "sonnet"}},
                "on_finish": {"report": false, "leave_after": 4.5, "verbosity": "short"}}"#,
        );
        let file = SettingsFile::load(&path).unwrap();
        assert!(file.unknown().is_empty());
        assert_eq!(file.settings().profile.default, "mine");
        assert_eq!(file.settings().posture.tight_used, 70.5);
        assert!(file.settings().posture.leader.is_empty());
        assert_eq!(file.settings().chairs.get("claude"), Some(&2));
        assert_eq!(file.settings().statusline.keep_prompts, 3);
        assert_eq!(file.settings().statusline.keep_minutes, 8.5);
        assert_eq!(file.settings().statusline.icons, "text");
        assert_eq!(file.settings().on_finish.verbosity, "short");
        assert_eq!(OnFinishSettings::default().verbosity, "normal");
        assert_eq!(
            file.settings()
                .statusline
                .default_models
                .get("claude")
                .map(String::as_str),
            Some("sonnet")
        );
        assert!(!file.settings().on_finish.report);
        assert_eq!(file.settings().on_finish.leave_after, 4.5);
        let posture = file.section_toml("posture").unwrap();
        assert_eq!(posture["mode"].as_str(), Some("auto"));
        assert_eq!(posture["tight_used"].as_float(), Some(70.5));
        assert!(!posture.contains_key("leader"));
        assert!(file.section_toml("statusline").is_some());
    }

    #[test]
    fn unknown_keys_inside_config_sections_are_reported_and_kept_on_save() {
        let (_dir, path) = file(
            r#"{"posture": {"mode": "balanced", "later": 1},
                "statusline": {"icons": "text", "future": true},
                "profile": {"default": "mine", "extra": "x"}}"#,
        );
        let mut file = SettingsFile::load(&path).unwrap();
        let mut unknown = file.unknown().to_vec();
        unknown.sort();
        assert_eq!(
            unknown,
            ["posture.later", "profile.extra", "statusline.future"]
        );
        file.set("profile.default", json!("other")).unwrap();
        file.set("posture.tight_used", json!(72.5)).unwrap();
        let back: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(back["profile"], json!({"default": "other", "extra": "x"}));
        assert_eq!(
            back["posture"],
            json!({"mode": "balanced", "later": 1, "tight_used": 72.5})
        );
        assert_eq!(back["statusline"], json!({"icons": "text", "future": true}));
    }

    #[test]
    fn the_graphics_card_defaults_to_auto_and_takes_only_its_choices() {
        assert_eq!(Settings::default().render.gpu, "auto");
        let (_dir, path) = file("{\"render\": {\"gpu\": \"discrete\"}}");
        let mut file = SettingsFile::load(&path).unwrap();
        assert_eq!(file.settings().render.gpu, "discrete");
        file.set("render.gpu", json!("auto")).unwrap();
        assert_eq!(file.settings().render.gpu, "auto");
        assert!(file.set("render.gpu", json!("fastest")).is_err());
        assert_eq!(field("render.gpu").unwrap().applies, Applies::Restart);
        // A word outside the list, written by an older version, still loads.
        let old_dir = tempfile::tempdir().unwrap();
        let old = old_dir.path().join(FILE_NAME);
        fs::write(&old, r#"{"render": {"gpu": "fastest"}}"#).unwrap();
        assert_eq!(
            SettingsFile::load(&old).unwrap().settings().render.gpu,
            "fastest"
        );
    }

    #[test]
    fn model_and_effort_permissions_save_preserve_dots_unknowns_and_refuse_stale() {
        let (_dir, path) = file(r#"{"future": {"keep": 1}}"#);
        let mut file = SettingsFile::load(&path).unwrap();
        file.set_model_permission("codex", "gpt-6.3-astra", Some(ModelPermission::Ask))
            .unwrap();
        file.set_model_permission(
            "opencode",
            "opencode/big-pickle",
            Some(ModelPermission::Direct),
        )
        .unwrap();
        file.set_effort_permission("codex", "max", Some(ModelPermission::Blocked))
            .unwrap();
        let reloaded = SettingsFile::load(&path).unwrap();
        assert_eq!(
            reloaded.settings().model_mark("codex", "gpt-6.3-astra"),
            ModelPermission::Ask
        );
        assert_eq!(
            reloaded
                .settings()
                .model_mark("opencode", "opencode/big-pickle"),
            ModelPermission::Direct
        );
        assert_eq!(
            reloaded.settings().effort_mark("codex", "max"),
            ModelPermission::Blocked
        );
        assert_eq!(reloaded.explicit("future.keep"), Some(&json!(1)));

        // Stale edit is refused.
        let mut stale = reloaded.clone();
        file.set_model_permission("codex", "gpt-6.3-astra", None)
            .unwrap();
        assert_eq!(
            stale.set_effort_permission("codex", "high", Some(ModelPermission::Direct)),
            Err(SaveError::ChangedOnDisk)
        );

        // Removing the remaining marks cleans up empty tables cleanly.
        file.set_model_permission("opencode", "opencode/big-pickle", None)
            .unwrap();
        file.set_effort_permission("codex", "max", None).unwrap();
        let back: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(back, json!({"future": {"keep": 1}}));
    }

    #[test]
    fn poll_wake_ms_defaults_to_1000_validates_range_and_round_trips() {
        assert_eq!(Settings::default().poll.wake_ms, 1000);
        let wake = field("poll.wake_ms").unwrap();
        assert!(wake.advanced);
        assert_eq!(wake.applies, Applies::Live);

        let (_dir, path) = file("{}");
        let mut loaded = SettingsFile::load(&path).unwrap();
        assert_eq!(loaded.settings().poll.wake_ms, 1000);

        loaded.set("poll.wake_ms", json!(500)).unwrap();
        assert_eq!(loaded.settings().poll.wake_ms, 500);
        assert_eq!(
            SettingsFile::load(&path).unwrap().settings().poll.wake_ms,
            500
        );

        assert!(loaded.set("poll.wake_ms", json!(199)).is_err());
        assert!(loaded.set("poll.wake_ms", json!(600_001)).is_err());
        assert!(loaded.set("poll.wake_ms", json!("fast")).is_err());

        loaded.unset("poll.wake_ms").unwrap();
        assert_eq!(loaded.explicit("poll.wake_ms"), None);
        assert_eq!(loaded.settings().poll.wake_ms, 1000);
    }
}
