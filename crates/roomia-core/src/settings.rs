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
//! `config.toml` folds into this file later. Its tables keep their names here (`profile`,
//! `posture`, `chairs`, `statusline`, see [`RESERVED`]): they are kept as written and not
//! reported as unknown, and [`SettingsFile::section_toml`] gives one back as a TOML table, so the
//! readers that parse `config.toml` today can take it unchanged, with `config.toml` as the
//! fallback when the section is absent.

use std::{
    fmt, fs, io,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{quota::config_root, room::atomic_write};

pub mod toml_file;

pub use toml_file::TomlFile;

pub const FILE_NAME: &str = "settings.json";

/// Top-level tables of `config.toml` that will move here. They are kept and not checked yet.
pub const RESERVED: [&str; 4] = ["profile", "posture", "chairs", "statusline"];

/// `settings.json` in the roomia config folder.
pub fn path() -> Option<PathBuf> {
    config_root().map(|root| root.join(FILE_NAME))
}

/// Every setting the app reads, with its default when the file does not set it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub startup: Startup,
    /// The roomia binary for leader starts, quota refresh and job cancel. Empty: next to the app,
    /// then `PATH`.
    pub roomia_binary: String,
    pub sidebar: Sidebar,
    pub poll: Poll,
    pub quota: Quota,
    pub jobs: Jobs,
    pub close: Close,
    pub leader: Leader,
    pub terminal: Terminal,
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
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Poll {
    pub registry_ms: u64,
    pub room_ms: u64,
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
    pub near_cap_points: u64,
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
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Terminal {
    pub quit_grace_ms: u64,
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
            files_ms: 1000,
            jobs_ms: 2000,
            memory_ms: 2000,
            activity_ms: 800,
        }
    }
}

impl Default for Quota {
    fn default() -> Self {
        Self {
            refresh_timeout_s: 60,
            error_visible_s: 6,
            near_cap_points: 5,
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
            cancel_wait_s: 10,
        }
    }
}

impl Default for Leader {
    fn default() -> Self {
        Self { end_grace_ms: 1500 }
    }
}

impl Default for Terminal {
    fn default() -> Self {
        Self { quit_grace_ms: 500 }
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
}

const fn number(min: u64, max: u64, unit: &'static str) -> Kind {
    Kind::Number { min, max, unit }
}

/// Every setting of the file, in the order the General tab shows them.
pub const FIELDS: &[Field] = &[
    Field {
        key: "startup.room",
        label: "Room at start",
        kind: Kind::Text,
        applies: Applies::Restart,
        help: "none, last (the room selected when the app closed) or a room folder. --room wins.",
    },
    Field {
        key: "startup.tab",
        label: "Tab a room opens on",
        kind: Kind::Choice(&["leader", "jobs", "memory"]),
        applies: Applies::Live,
        help: "The tab shown when a room is selected.",
    },
    Field {
        key: "roomia_binary",
        label: "roomia binary",
        kind: Kind::Text,
        applies: Applies::Live,
        help: "Runs leaders, quota refresh and job cancel. Empty: next to the app, then PATH. --roomia wins.",
    },
    Field {
        key: "sidebar.show_temporary",
        label: "List temporary rooms",
        kind: Kind::Bool,
        applies: Applies::Live,
        help: "Rooms in scratch or job checkouts (roomia init --temporary).",
    },
    Field {
        key: "sidebar.show_missing",
        label: "List rooms whose folder is gone",
        kind: Kind::Bool,
        applies: Applies::Live,
        help: "The sidebar's Show and Hide links still change this for the session.",
    },
    Field {
        key: "poll.registry_ms",
        label: "Rooms registry read every",
        kind: number(500, 600_000, "ms"),
        applies: Applies::Live,
        help: "Each read parses every registry entry, so keep it slow on a busy machine.",
    },
    Field {
        key: "poll.room_ms",
        label: "Selected room read every",
        kind: number(200, 600_000, "ms"),
        applies: Applies::Live,
        help: "Chairs, cards, leader status and quota of the selected room.",
    },
    Field {
        key: "poll.files_ms",
        label: "Settings and theme files checked every",
        kind: number(200, 600_000, "ms"),
        applies: Applies::Live,
        help: "How soon an edit made outside the app shows up.",
    },
    Field {
        key: "poll.jobs_ms",
        label: "Jobs tab read every",
        kind: number(500, 600_000, "ms"),
        applies: Applies::Live,
        help: "Only while the Jobs tab is shown.",
    },
    Field {
        key: "poll.memory_ms",
        label: "Memory tab read every",
        kind: number(500, 600_000, "ms"),
        applies: Applies::Live,
        help: "Only while the Memory tab is shown.",
    },
    Field {
        key: "poll.activity_ms",
        label: "Leader activity sample",
        kind: number(100, 10_000, "ms"),
        applies: Applies::Live,
        help: "How long the app watches another leader before asking to end it.",
    },
    Field {
        key: "quota.refresh_timeout_s",
        label: "Quota refresh timeout",
        kind: number(5, 600, "s"),
        applies: Applies::Live,
        help: "The Refresh button stops waiting for roomia quota after this.",
    },
    Field {
        key: "quota.error_visible_s",
        label: "Quota refresh error shown for",
        kind: number(1, 120, "s"),
        applies: Applies::Live,
        help: "",
    },
    Field {
        key: "quota.near_cap_points",
        label: "Quota bar turns amber within",
        kind: number(0, 50, "points"),
        applies: Applies::Live,
        help: "Percentage points below an account's cap.",
    },
    Field {
        key: "jobs.cancel_error_visible_s",
        label: "Cancel error shown for",
        kind: number(1, 120, "s"),
        applies: Applies::Live,
        help: "",
    },
    Field {
        key: "jobs.cancel_timeout_s",
        label: "Job cancel timeout",
        kind: number(5, 600, "s"),
        applies: Applies::Live,
        help: "How long Cancel waits for roomia job cancel.",
    },
    Field {
        key: "jobs.reply_preview_kib",
        label: "Reply preview size",
        kind: number(16, 16_384, "KiB"),
        applies: Applies::Live,
        help: "The most of a job's final reply the Jobs panel reads.",
    },
    Field {
        key: "jobs.progress_bytes",
        label: "Progress excerpt size",
        kind: number(256, 65_536, "bytes"),
        applies: Applies::Live,
        help: "Bytes read from the end of a running job's log for its last progress line.",
    },
    Field {
        key: "close.confirm_running",
        label: "Ask before closing with running jobs",
        kind: Kind::Bool,
        applies: Applies::Live,
        help: "Off: closing leaves the jobs running without asking.",
    },
    Field {
        key: "close.cancel_wait_s",
        label: "Close waits for cancels",
        kind: number(1, 120, "s"),
        applies: Applies::Live,
        help: "After Cancel jobs and close, the window closes anyway after this.",
    },
    Field {
        key: "leader.end_grace_ms",
        label: "Leader end grace",
        kind: number(0, 10_000, "ms"),
        applies: Applies::Live,
        help: "Between SIGHUP and SIGKILL when the window closes with leaders running.",
    },
    Field {
        key: "terminal.quit_grace_ms",
        label: "Leader grace on quit",
        kind: number(0, 10_000, "ms"),
        applies: Applies::Live,
        help: "The same on a platform quit, where the app cannot wait long.",
    },
];

/// The field for a dotted key.
pub fn field(key: &str) -> Option<&'static Field> {
    FIELDS.iter().find(|field| field.key == key)
}

impl Settings {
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
        let read = match fs::read(path) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error).with_context(|| format!("reading {}", path.display()));
            }
        };
        let root = match &read {
            None => Map::new(),
            Some(bytes) => parse_text(bytes).with_context(|| path.display().to_string())?,
        };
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

    /// Sets one known key and saves the file, leaving every other key as it was.
    pub fn set(&mut self, key: &str, value: Value) -> Result<(), SaveError> {
        let field = field(key).ok_or_else(|| SaveError::Invalid(format!("no setting {key}")))?;
        check_value(field, &value).map_err(SaveError::Invalid)?;
        let mut root = self.root.clone();
        insert(&mut root, key, value).map_err(SaveError::Invalid)?;
        self.save(root)
    }

    /// Removes one key from the file so its default applies again, and saves.
    pub fn unset(&mut self, key: &str) -> Result<(), SaveError> {
        if field(key).is_none() {
            return Err(SaveError::Invalid(format!("no setting {key}")));
        }
        if get(&self.root, key).is_none() {
            return Ok(());
        }
        let mut root = self.root.clone();
        remove(&mut root, key);
        self.save(root)
    }

    /// One of the [`RESERVED`] `config.toml` tables, as TOML, when the file has it. JSON `null`
    /// has no TOML form and is left out.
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
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(|error| io(error.into()))?;
        }
        atomic_write(&self.path, text.as_bytes()).map_err(io)?;
        self.root = root;
        self.settings = settings;
        self.unknown = unknown;
        self.read = Some(text.into_bytes());
        Ok(())
    }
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
            check_value(field, value)?;
        }
    }
    let settings: Settings =
        serde_json::from_value(Value::Object(root.clone())).map_err(|error| error.to_string())?;
    let mut unknown = Vec::new();
    for (key, value) in root {
        if RESERVED.contains(&key.as_str()) || FIELDS.iter().any(|field| field.key == key) {
            continue;
        }
        let prefix = format!("{key}.");
        let section = FIELDS.iter().any(|field| field.key.starts_with(&prefix));
        match value {
            Value::Object(table) if section => unknown.extend(
                table
                    .keys()
                    .map(|sub| format!("{key}.{sub}"))
                    .filter(|full| field(full).is_none()),
            ),
            _ => unknown.push(key.clone()),
        }
    }
    Ok((settings, unknown))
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
            None => Err(format!("{key} must be text")),
            Some(text) if key == "startup.room" => check_room(text),
            Some(_) => Ok(()),
        },
        Kind::Bool => Ok(()),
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn file(text: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        fs::write(&path, text).unwrap();
        (dir, path)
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
        file.set("quota.near_cap_points", json!(10)).unwrap();
        let back: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(back["future"], json!({"a": 1}));
        assert_eq!(back["poll"], json!({"room_ms": 1500, "later_ms": 4}));
        assert_eq!(back["posture"], json!({"mode": "auto"}));
        assert_eq!(back["quota"], json!({"near_cap_points": 10}));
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
    fn every_field_has_a_default_that_passes_its_own_check() {
        for field in FIELDS {
            let value = Settings::default_value(field.key)
                .unwrap_or_else(|| panic!("{} has no default", field.key));
            check_value(field, &value).unwrap();
            assert_eq!(Settings::default().value(field.key), Some(value));
        }
        // Every key of the struct is in the field list.
        let defaults = serde_json::to_value(Settings::default()).unwrap();
        for (key, value) in defaults.as_object().unwrap() {
            match value {
                Value::Object(table) => {
                    for sub in table.keys() {
                        assert!(field(&format!("{key}.{sub}")).is_some(), "{key}.{sub}");
                    }
                }
                _ => assert!(field(key).is_some(), "{key}"),
            }
        }
    }

    #[test]
    fn reserved_config_tables_come_back_as_toml() {
        let (_dir, path) = file(
            r#"{"posture": {"mode": "auto", "tight_used": 70.5, "leader": null},
                "chairs": {"claude": 2}}"#,
        );
        let file = SettingsFile::load(&path).unwrap();
        assert!(file.unknown().is_empty());
        let posture = file.section_toml("posture").unwrap();
        assert_eq!(posture["mode"].as_str(), Some("auto"));
        assert_eq!(posture["tight_used"].as_float(), Some(70.5));
        assert!(!posture.contains_key("leader"));
        // The table reads the same way config.toml's [chairs] does today.
        let text = toml::to_string(&toml::Table::from_iter([(
            "chairs".to_owned(),
            toml::Value::Table(file.section_toml("chairs").unwrap()),
        )]))
        .unwrap();
        assert_eq!(crate::registry::parse_caps(&text)["claude"], 2);
        assert_eq!(file.section_toml("statusline"), None);
    }
}
