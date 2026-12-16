use roomia_platform::fs::FileLock as _;
use std::{
    collections::BTreeMap,
    env,
    fs::{self, File},
    io,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Local, NaiveDateTime, TimeZone, Utc};
use serde::Serialize;

use super::{Reading, Window};
use crate::settings::{SaveError, TomlFile};

pub const FILE_NAME: &str = "budgets.toml";
const LEGACY_FILE_NAME: &str = "budgets";
const BACKUP_FILE_NAME: &str = "budgets.bak";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Period {
    Weekly,
    FiveHour,
}

impl Period {
    const ALL: [Self; 2] = [Self::Weekly, Self::FiveHour];

    pub fn key(self) -> &'static str {
        match self {
            Self::Weekly => "weekly",
            Self::FiveHour => "five_hour",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Weekly => "Weekly",
            Self::FiveHour => "5 h",
        }
    }

    pub fn parse(text: &str) -> Result<Self> {
        match text {
            "weekly" => Ok(Self::Weekly),
            "five_hour" => Ok(Self::FiveHour),
            _ => bail!("unknown budget window {text:?}: expected five_hour or weekly"),
        }
    }

    pub fn supported(self, adapter: &str) -> bool {
        matches!(adapter, "claude" | "codex") || adapter == "agy" && matches!(self, Self::Weekly)
    }
}

pub fn config_root() -> Option<PathBuf> {
    env::var_os("XDG_CONFIG_HOME")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .map(|path| path.join("roomia"))
}

const UNTIL_FORMAT: &str = "%Y-%m-%dT%H:%M";

fn expiration(text: &str) -> Result<DateTime<Utc>> {
    if let Ok(time) = DateTime::parse_from_rfc3339(text) {
        return Ok(time.to_utc());
    }
    let local = NaiveDateTime::parse_from_str(text, UNTIL_FORMAT)
        .context("until must be RFC 3339 with an offset or local YYYY-MM-DDTHH:MM")?;
    ensure!(
        local.format(UNTIL_FORMAT).to_string() == text,
        "until must be a local time in YYYY-MM-DDTHH:MM format"
    );
    Local
        .from_local_datetime(&local)
        .single()
        .map(|time| time.to_utc())
        .context("until must be an unambiguous local time")
}

fn validate_cap(cap: u8) -> Result<u8> {
    ensure!(
        (1..=100).contains(&cap),
        "cap must be from 1 to 100 (got {cap})"
    );
    Ok(cap)
}

fn validate_window_budget(ask: Option<u8>, cap: Option<u8>, prefix: &str) -> Result<WindowBudget> {
    if let Some(cap) = cap {
        validate_cap(cap).with_context(|| format!("{prefix}_cap"))?;
    }
    if let Some(ask) = ask {
        let cap = cap.with_context(|| format!("{prefix}_ask requires {prefix}_cap"))?;
        ensure!(ask >= 1, "{prefix}_ask must be at least 1 (got {ask})");
        ensure!(
            ask < cap,
            "{prefix}_ask ({ask}) must be less than {prefix}_cap ({cap})"
        );
    }
    Ok(WindowBudget { ask, cap })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct WindowBudget {
    ask: Option<u8>,
    cap: Option<u8>,
}

type Caps = [WindowBudget; 2];
type Entry = Result<Caps, String>;
type RoomCaps = [Option<u8>; 2];
type RoomEntry = Result<RoomCaps, String>;
type ParsedRoomEntry = (RoomCaps, Option<(String, DateTime<Utc>)>);

fn parse_toml_pct(table: &toml::Table, key: &str) -> Result<Option<u8>> {
    let Some(raw) = table.get(key) else {
        return Ok(None);
    };
    raw.as_integer()
        .and_then(|number| u8::try_from(number).ok())
        .with_context(|| format!("{key} must be an integer from 1 to 100"))
        .map(Some)
}

fn parse_toml_entry(name: &str, value: &toml::Value) -> Result<Caps> {
    ensure!(
        crate::route::valid_agent_name(name),
        "invalid account name {name:?}"
    );
    let table = value
        .as_table()
        .context("account budgets must be a table")?;
    // Other keys (notes) are kept, but one that looks like a misspelled budget key, such as
    // `weekly_cop`, would leave the account with no cap and no warning, so it is an error.
    for key in table.keys() {
        let known = matches!(
            key.as_str(),
            "ask" | "weekly_ask" | "weekly_cap" | "five_hour_ask" | "five_hour_cap"
        );
        let lower = key.to_ascii_lowercase();
        let budget_like = ["weekly", "five", "5"]
            .iter()
            .any(|prefix| lower.starts_with(prefix))
            || ["cap", "ask"]
                .iter()
                .any(|word| lower == *word || lower.ends_with(&format!("_{word}")));
        ensure!(
            known || !budget_like,
            "unknown key {key:?}: expected weekly_cap, five_hour_cap, weekly_ask or five_hour_ask"
        );
    }
    let weekly = validate_window_budget(
        parse_toml_pct(table, "weekly_ask")?,
        parse_toml_pct(table, "weekly_cap")?,
        "weekly",
    )?;
    let five_hour = validate_window_budget(
        parse_toml_pct(table, "five_hour_ask")?,
        parse_toml_pct(table, "five_hour_cap")?,
        "five_hour",
    )?;
    Ok([weekly, five_hour])
}

fn parse_room_entry(name: &str, value: &toml::Value) -> Result<ParsedRoomEntry> {
    ensure!(
        crate::route::valid_agent_name(name),
        "invalid account name {name:?}"
    );
    let value = value.as_table().context("account limits must be a table")?;
    for key in value.keys() {
        ensure!(
            matches!(
                key.as_str(),
                "until" | "ask" | "weekly_ask" | "weekly_cap" | "five_hour_ask" | "five_hour_cap"
            ),
            "unknown key {key:?}"
        );
    }
    let until = value
        .get("until")
        .map(|value| {
            let text = value.as_str().context("until must be a quoted datetime")?;
            Ok::<_, anyhow::Error>((text.to_owned(), expiration(text)?))
        })
        .transpose()?;
    let cap = |key| -> Result<Option<u8>> {
        let Some(raw) = value.get(key) else {
            return Ok(None);
        };
        let number = raw
            .as_integer()
            .and_then(|number| u8::try_from(number).ok())
            .and_then(|number| validate_cap(number).ok())
            .with_context(|| format!("{key} must be an integer from 1 to 100"))?;
        Ok(Some(number))
    };
    Ok(([cap("weekly_cap")?, cap("five_hour_cap")?], until))
}

/// Checks `[limits]` in a parsed `room.toml` or profile table.
pub fn validate_room_limits(root: &toml::Table) -> Result<()> {
    let Some(limits) = root.get("limits") else {
        return Ok(());
    };
    let limits = limits.as_table().context("limits must be a table")?;
    for (name, value) in limits {
        parse_room_entry(name, value).with_context(|| format!("[limits.{name}]"))?;
    }
    Ok(())
}

#[derive(Clone, Debug, Default)]
pub struct Budgets {
    path: PathBuf,
    accounts: BTreeMap<String, Entry>,
    error: Option<String>,
    room_path: PathBuf,
    overrides: BTreeMap<String, (RoomEntry, Option<String>)>,
    warnings: BTreeMap<String, String>,
    room_error: Option<String>,
}

impl Budgets {
    pub fn load(room: Option<&Path>) -> Self {
        Self::load_in(config_root().as_deref(), room)
    }

    pub(crate) fn load_in(config_dir: Option<&Path>, room: Option<&Path>) -> Self {
        let mut budgets = Self::default();
        if let Some(dir) = config_dir {
            let toml_path = dir.join(FILE_NAME);
            let legacy_path = dir.join(LEGACY_FILE_NAME);
            match read_optional(&toml_path) {
                Ok(Some(text)) => {
                    budgets.parse_toml(&toml_path, &text);
                    budgets.path = toml_path;
                }
                Ok(None) => match read_optional(&legacy_path) {
                    Ok(Some(text)) => {
                        budgets.parse_general(&legacy_path, &text);
                        budgets.path = legacy_path;
                    }
                    Ok(None) => budgets.path = toml_path,
                    Err(error) => {
                        budgets.error = Some(format!("{error:#}"));
                        budgets.path = legacy_path;
                    }
                },
                Err(error) => {
                    budgets.error = Some(format!("{error:#}"));
                    budgets.path = toml_path;
                }
            }
        }
        if let Some(room) = room {
            let path = room.join("room.toml");
            match read(&path).and_then(|text| {
                text.parse::<toml::Table>()
                    .with_context(|| format!("reading {}", path.display()))
            }) {
                Ok(table) if table.contains_key("limits") => {
                    match crate::room::Room::open(room)
                        .and_then(|room| crate::trust::is_trusted(&room))
                    {
                        Ok(trusted) => budgets.parse_room(&path, &table, Utc::now(), trusted),
                        Err(error) => {
                            budgets.room_error = Some(format!("checking room trust: {error:#}"))
                        }
                    }
                }
                Ok(_) => {}
                Err(error) => budgets.room_error = Some(format!("{error:#}")),
            }
            budgets.room_path = path;
        }
        budgets
    }

    fn parse_toml(&mut self, path: &Path, text: &str) {
        let table = match text.parse::<toml::Table>() {
            Ok(table) => table,
            Err(error) => {
                self.error = Some(format!("reading {}: {error}", path.display()));
                return;
            }
        };
        for (name, value) in &table {
            let location = format!("{} [{name}]", path.display());
            match parse_toml_entry(name, value) {
                Ok(
                    [
                        WindowBudget {
                            ask: None,
                            cap: None,
                        },
                        WindowBudget {
                            ask: None,
                            cap: None,
                        },
                    ],
                ) => {}
                Ok(caps) => {
                    self.accounts.insert(name.clone(), Ok(caps));
                }
                Err(error) => {
                    self.accounts
                        .insert(name.clone(), Err(format!("{location}: {error:#}")));
                }
            }
        }
    }

    fn parse_general(&mut self, path: &Path, text: &str) {
        for (line, text) in text.lines().enumerate() {
            let mut fields = fields(text);
            let Some(name) = fields.next() else { continue };
            let location = format!("{}:{}", path.display(), line + 1);
            if !crate::route::valid_agent_name(name) {
                self.accounts.insert(
                    name.into(),
                    Err(format!("{location}: invalid account name {name:?}")),
                );
                continue;
            }
            let columns: Vec<_> = fields.collect();
            let values = (|| -> Result<_> {
                // Keep the original order for three-column files. In five-column files,
                // only the second and fourth percentage columns matter.
                let (weekly, five_hour) = match columns.as_slice() {
                    [weekly, five_hour] => (*weekly, *five_hour),
                    [_, five_hour, _, weekly] => (*weekly, *five_hour),
                    _ => bail!("expected account weekly_cap five_hour_cap"),
                };
                let cap = |text: &str| -> Result<u8> {
                    validate_cap(text.parse().context("expected integer cap")?)
                };
                Ok([
                    WindowBudget {
                        ask: None,
                        cap: Some(cap(weekly).context("weekly")?),
                    },
                    WindowBudget {
                        ask: None,
                        cap: Some(cap(five_hour).context("5 h")?),
                    },
                ])
            })()
            .map_err(|error| format!("{location}: {name}: {error:#}"));
            match self.accounts.entry(name.into()) {
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(values);
                }
                std::collections::btree_map::Entry::Occupied(mut entry) => {
                    *entry.get_mut() = Err(format!("{location}: duplicate budget for {name}"));
                }
            }
        }
    }

    fn parse_room(&mut self, path: &Path, table: &toml::Table, now: DateTime<Utc>, trusted: bool) {
        let Some(limits) = table.get("limits") else {
            return;
        };
        let Some(limits) = limits.as_table() else {
            if trusted {
                self.room_error = Some(format!("{}: limits must be a table", path.display()));
            } else {
                self.warnings.insert(
                    String::new(),
                    format!(
                        "ignoring limits in {} until the workspace is trusted with `roomia trust`",
                        path.display()
                    ),
                );
            }
            return;
        };
        for (name, value) in limits {
            let location = format!("{} [limits.{name}]", path.display());
            if !trusted {
                self.warnings.insert(
                    name.to_owned(),
                    format!(
                        "ignoring {location} until the workspace is trusted with `roomia trust`"
                    ),
                );
                continue;
            }
            match parse_room_entry(name, value) {
                // An expired temporary limit is dropped silently; the user-wide limit applies.
                Ok((_, Some((_, deadline)))) if deadline <= now => {}
                Ok(([None, None], _)) => {}
                Ok((levels, until)) => {
                    self.overrides
                        .insert(name.to_owned(), (Ok(levels), until.map(|(text, _)| text)));
                }
                Err(error) => {
                    self.overrides.insert(
                        name.to_owned(),
                        (Err(format!("{location}: {error:#}")), None),
                    );
                }
            }
        }
    }

    pub fn accounts(&self) -> impl Iterator<Item = &str> {
        self.accounts
            .keys()
            .chain(self.overrides.keys())
            .chain(self.warnings.keys())
            .map(String::as_str)
            .filter(|name| !name.is_empty())
    }

    pub fn error(&self, account: &str) -> Option<&str> {
        self.error
            .as_deref()
            .or(self.room_error.as_deref())
            .or_else(|| {
                self.accounts
                    .get(account)?
                    .as_ref()
                    .err()
                    .map(String::as_str)
            })
            .or_else(|| {
                self.overrides
                    .get(account)?
                    .0
                    .as_ref()
                    .err()
                    .map(String::as_str)
            })
    }

    pub fn warning(&self, account: &str) -> Option<&str> {
        self.warnings
            .get(account)
            .or_else(|| self.warnings.get(""))
            .map(String::as_str)
    }

    pub fn effective(&self, account: &str, adapter: &str) -> Limits {
        Limits::new(
            Period::ALL
                .into_iter()
                .filter(|period| period.supported(adapter))
                .filter_map(|period| self.limit(account, period).map(|limit| (period, limit)))
                .collect(),
            self,
            account,
        )
    }

    pub fn ask(&self, account: &str, period: Period) -> Option<u8> {
        let levels = self.accounts.get(account)?.as_ref().ok()?;
        levels[period as usize].ask
    }

    pub fn cap(&self, account: &str, period: Period) -> Option<u8> {
        self.limit(account, period).map(|limit| limit.cap)
    }

    /// The active, trusted room override before applying any routing cap.
    pub fn room_override(&self, account: &str, period: Period) -> Option<u8> {
        let (levels, _) = self.overrides.get(account)?;
        levels.as_ref().ok()?[period as usize]
    }

    pub(crate) fn limit(&self, account: &str, period: Period) -> Option<Limit> {
        // The ask level lives in the general file only; a room override keeps it while it stays
        // below the override's cap.
        let general = self
            .accounts
            .get(account)
            .and_then(|entry| entry.as_ref().ok())
            .map(|levels| levels[period as usize]);
        let ask = general.and_then(|budget| budget.ask);
        if let Some((levels, until)) = self.overrides.get(account) {
            let levels = levels.as_ref().ok()?;
            if let Some(cap) = levels[period as usize] {
                return Some(Limit {
                    ask: ask.filter(|&ask| ask < cap),
                    cap,
                    key: format!("{account} {}", period.key()),
                    path: self.room_path.clone(),
                    until: until.clone(),
                    routing_cap: None,
                });
            }
        }
        let cap = general?.cap?;
        Some(Limit {
            ask,
            cap,
            key: format!("{account} {}", period.key()),
            path: self.path.clone(),
            until: None,
            routing_cap: None,
        })
    }

    pub fn set(
        account: &str,
        five_hour: u8,
        weekly: u8,
        room: Option<(&Path, Option<&str>)>,
    ) -> Result<()> {
        ensure!(
            crate::route::valid_agent_name(account),
            "invalid account name {account:?}"
        );
        let five_hour = validate_cap(five_hour).context("5 h")?;
        let weekly = validate_cap(weekly).context("weekly")?;
        if let Some((room, until)) = room {
            let until = until.map(expiration).transpose()?;
            ensure!(
                until.is_none_or(|until| until > Utc::now()),
                "until must be in the future"
            );
            let _lock = directory_lock(room)?;
            let _room_files = crate::profile::leader::lock_log(room)?;
            let path = room.join("room.toml");
            let mut config = read(&path)?.parse::<toml_edit::DocumentMut>()?;
            let entry = config
                .entry("limits")
                .or_insert(toml_edit::Item::Table(toml_edit::Table::new()))
                .as_table_like_mut()
                .context("limits must be a table")?
                .entry(account)
                .or_insert(toml_edit::Item::Table(toml_edit::Table::new()))
                .as_table_like_mut()
                .context("account limits must be a table")?;
            for key in ["ask", "five_hour_ask", "weekly_ask"] {
                entry.remove(key);
            }
            for (key, number) in [("five_hour_cap", five_hour), ("weekly_cap", weekly)] {
                entry.insert(key, toml_edit::value(i64::from(number)));
            }
            if let Some(until) = until {
                entry.insert(
                    "until",
                    toml_edit::value(until.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
                );
            } else {
                entry.remove("until");
            }
            return crate::room::atomic_write(&path, config.to_string().as_bytes());
        }
        let root = config_root().context("HOME or XDG_CONFIG_HOME is required")?;
        let mut file = BudgetsFile::load(&root.join(FILE_NAME))?;
        file.set_caps(account, five_hour, weekly)?;
        Ok(())
    }

    pub fn clear_room(room: &Path, account: &str) -> Result<()> {
        let _lock = directory_lock(room)?;
        let _room_files = crate::profile::leader::lock_log(room)?;
        let path = room.join("room.toml");
        let mut config = read(&path)?.parse::<toml_edit::DocumentMut>()?;
        if let Some(limits) = config.get_mut("limits") {
            let limits = limits
                .as_table_like_mut()
                .context("limits must be a table")?;
            if limits.remove(account).is_some() {
                crate::room::atomic_write(&path, config.to_string().as_bytes())?;
            }
        }
        Ok(())
    }
}

/// `budgets.toml` as read from disk, with migration from an older `budgets` file on first write.
#[derive(Clone, Debug)]
pub struct BudgetsFile {
    toml: TomlFile,
    budgets: Budgets,
    legacy: Option<(PathBuf, String)>,
}

impl BudgetsFile {
    /// Reads `budgets.toml` at `path`. When it does not exist yet and a sibling `budgets` file
    /// does, loads the legacy entries in memory and moves the old file to `budgets.bak` on the
    /// first write.
    pub fn load(path: &Path) -> Result<Self> {
        let mut toml = TomlFile::load(path)?;
        if toml.exists() {
            let mut budgets = Budgets {
                path: path.to_owned(),
                ..Budgets::default()
            };
            budgets.parse_toml(path, toml.text());
            return Ok(Self {
                toml,
                budgets,
                legacy: None,
            });
        }
        let legacy_path = path.with_file_name(LEGACY_FILE_NAME);
        let Some(text) = read_optional(&legacy_path)? else {
            let budgets = Budgets {
                path: path.to_owned(),
                ..Budgets::default()
            };
            return Ok(Self {
                toml,
                budgets,
                legacy: None,
            });
        };
        let mut budgets = Budgets {
            path: legacy_path.clone(),
            ..Budgets::default()
        };
        budgets.parse_general(&legacy_path, &text);
        let document = migrated_document(&budgets, &text)?;
        toml.set_initial_document(document);
        Ok(Self {
            toml,
            budgets,
            legacy: Some((legacy_path, text)),
        })
    }

    pub fn load_default() -> Result<Self> {
        let root = config_root().context("HOME or XDG_CONFIG_HOME is required")?;
        Self::load(&root.join(FILE_NAME))
    }

    pub fn path(&self) -> &Path {
        self.toml.path()
    }

    pub fn exists(&self) -> bool {
        self.toml.exists()
    }

    pub fn budgets(&self) -> &Budgets {
        &self.budgets
    }

    /// The configured value, including one loaded from an unmigrated file.
    pub fn configured(&self, account: &str, key: &str) -> Option<&toml_edit::Value> {
        self.toml.get(&format!("{account}.{key}"))?.as_value()
    }

    /// Whether `budgets.toml` (or an unmigrated `budgets` file) changed on disk since load.
    pub fn changed_on_disk(&self) -> Result<bool> {
        if self.toml.changed_on_disk()? {
            return Ok(true);
        }
        if !self.toml.exists() {
            let legacy_path = self.toml.path().with_file_name(LEGACY_FILE_NAME);
            return Ok(
                read_optional(&legacy_path)?.as_ref() != self.legacy.as_ref().map(|(_, text)| text)
            );
        }
        Ok(false)
    }

    /// Sets one window's `ask` and `cap` for `account` and writes atomically.
    pub fn set_budget(
        &mut self,
        account: &str,
        window: Period,
        ask: Option<u8>,
        cap: u8,
    ) -> Result<(), SaveError> {
        self.set_window(account, window, ask, Some(cap))
    }

    /// Saves the edited window, removing it when both fields are empty.
    pub fn set_window(
        &mut self,
        account: &str,
        window: Period,
        ask: Option<u8>,
        cap: Option<u8>,
    ) -> Result<(), SaveError> {
        let prefix = window.key();
        validate_window_budget(ask, cap, prefix)
            .map_err(|error| SaveError::Invalid(format!("{error:#}")))?;
        let Some(cap) = cap else {
            return self.unset_budget(account, window);
        };
        validate_account_name(account).map_err(SaveError::Invalid)?;
        self.apply_and_save(|document| {
            let entry = ensure_account_table(document, account)?;
            let ask_key = format!("{prefix}_ask");
            let cap_key = format!("{prefix}_cap");
            match ask {
                Some(ask) => {
                    entry.insert(&ask_key, toml_edit::value(i64::from(ask)));
                }
                None => {
                    entry.remove(&ask_key);
                }
            }
            entry.insert(&cap_key, toml_edit::value(i64::from(cap)));
            Ok(())
        })
    }

    /// Removes one window's `ask` and `cap` for `account`, dropping `[account]` if empty.
    pub fn unset_budget(&mut self, account: &str, window: Period) -> Result<(), SaveError> {
        validate_account_name(account).map_err(SaveError::Invalid)?;
        let prefix = window.key();
        self.apply_and_save(|document| {
            let Some(item) = document.get_mut(account) else {
                return Ok(());
            };
            let Some(entry) = item.as_table_like_mut() else {
                return Err(format!("{account} must be a table"));
            };
            entry.remove(&format!("{prefix}_ask"));
            entry.remove(&format!("{prefix}_cap"));
            if entry.is_empty() {
                document.remove(account);
            }
            Ok(())
        })
    }

    /// Sets both caps for `account` (used by `roomia limits set`), keeping existing `ask` values
    /// and unknown keys.
    pub fn set_caps(&mut self, account: &str, five_hour: u8, weekly: u8) -> Result<(), SaveError> {
        validate_account_name(account).map_err(SaveError::Invalid)?;
        validate_cap(five_hour).map_err(|error| SaveError::Invalid(format!("5 h: {error:#}")))?;
        validate_cap(weekly).map_err(|error| SaveError::Invalid(format!("weekly: {error:#}")))?;
        self.apply_and_save(|document| {
            let entry = ensure_account_table(document, account)?;
            entry.insert("five_hour_cap", toml_edit::value(i64::from(five_hour)));
            entry.insert("weekly_cap", toml_edit::value(i64::from(weekly)));
            Ok(())
        })
    }

    fn apply_and_save(
        &mut self,
        apply: impl FnOnce(&mut toml_edit::DocumentMut) -> Result<(), String>,
    ) -> Result<(), SaveError> {
        let path = self.toml.path().to_owned();
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let io = |error: io::Error| SaveError::Io(format!("writing {}: {error}", path.display()));
        fs::create_dir_all(parent).map_err(io)?;
        let _lock = directory_lock(parent).map_err(|error| SaveError::Io(format!("{error:#}")))?;
        if self
            .changed_on_disk()
            .map_err(|error| SaveError::Io(format!("{error:#}")))?
        {
            return Err(SaveError::ChangedOnDisk);
        }
        // The folder lock above is held: a second one from TomlFile would wait on it forever.
        self.toml
            .edit_locked(apply, |text| check_toml_text(&path, text))?;
        if let Some((legacy_path, _)) = self.legacy.take() {
            let backup_path = legacy_path.with_file_name(BACKUP_FILE_NAME);
            fs::rename(&legacy_path, &backup_path).map_err(|error| {
                SaveError::Io(format!(
                    "moving {} to {}: {error}",
                    legacy_path.display(),
                    backup_path.display()
                ))
            })?;
        }
        let mut budgets = Budgets {
            path,
            ..Budgets::default()
        };
        budgets.parse_toml(self.toml.path(), self.toml.text());
        self.budgets = budgets;
        Ok(())
    }
}

/// Sets one window's `ask` and `cap` for `account` in `~/.config/roomia/budgets.toml`, migrating
/// an older `budgets` file to `budgets.bak` on first write.
pub fn set_budget(account: &str, window: Period, ask: Option<u8>, cap: u8) -> Result<()> {
    let root = config_root().context("HOME or XDG_CONFIG_HOME is required")?;
    let mut file = BudgetsFile::load(&root.join(FILE_NAME))?;
    file.set_budget(account, window, ask, cap)?;
    Ok(())
}

fn validate_account_name(account: &str) -> Result<(), String> {
    if crate::route::valid_agent_name(account) {
        Ok(())
    } else {
        Err(format!("invalid account name {account:?}"))
    }
}

fn ensure_account_table<'a>(
    document: &'a mut toml_edit::DocumentMut,
    account: &str,
) -> Result<&'a mut dyn toml_edit::TableLike, String> {
    document
        .entry(account)
        .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()))
        .as_table_like_mut()
        .ok_or_else(|| format!("{account} must be a table"))
}

fn check_toml_text(path: &Path, text: &str) -> Result<(), String> {
    let mut budgets = Budgets::default();
    budgets.parse_toml(path, text);
    if let Some(error) = budgets.error {
        return Err(error);
    }
    for entry in budgets.accounts.into_values() {
        entry?;
    }
    Ok(())
}

fn migrated_document(budgets: &Budgets, legacy_text: &str) -> Result<toml_edit::DocumentMut> {
    for entry in budgets.accounts.values() {
        if let Err(error) = entry {
            bail!("{error}");
        }
    }
    let mut document = toml_edit::DocumentMut::new();
    for line in legacy_text.lines() {
        let Some(name) = fields(line).next() else {
            continue;
        };
        let Ok(caps) = budgets.accounts[name] else {
            continue;
        };
        let mut table = toml_edit::Table::new();
        if let Some(five_hour) = caps[Period::FiveHour as usize].cap {
            table.insert("five_hour_cap", toml_edit::value(i64::from(five_hour)));
        }
        if let Some(weekly) = caps[Period::Weekly as usize].cap {
            table.insert("weekly_cap", toml_edit::value(i64::from(weekly)));
        }
        document.insert(name, toml_edit::Item::Table(table));
    }
    Ok(document)
}

fn read_optional(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

fn read(path: &Path) -> Result<String> {
    Ok(read_optional(path)?.unwrap_or_default())
}

fn directory_lock(path: &Path) -> Result<File> {
    let lock = roomia_platform::fs::open_dir_lock(path)?;
    lock.lock_file()?;
    Ok(lock)
}

fn fields(text: &str) -> impl Iterator<Item = &str> {
    text.split('#')
        .next()
        .unwrap_or_default()
        .split_whitespace()
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Limit {
    /// From this usage a leader's call waits for the user's approval in the app
    /// (`call_approval`); unattended work is not started.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask: Option<u8>,
    pub cap: u8,
    pub key: String,
    pub path: PathBuf,
    pub until: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub routing_cap: Option<PathBuf>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Limits {
    pub(crate) windows: Vec<(Period, Limit)>,
    pub(crate) error: Option<String>,
    pub(crate) warning: Option<String>,
}

impl Limits {
    pub(crate) fn new(windows: Vec<(Period, Limit)>, budgets: &Budgets, account: &str) -> Self {
        Self {
            windows,
            error: budgets.error(account).map(str::to_owned),
            warning: budgets.warning(account).map(str::to_owned),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.windows.is_empty()
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub(crate) fn validate(&self, account: &str) -> Result<()> {
        if let Some(error) = self.error() {
            return Err(LimitReached(format!("{account}: invalid quota limits: {error}")).into());
        }
        Ok(())
    }

    pub fn warning(&self) -> Option<&str> {
        self.warning.as_deref()
    }

    pub fn descriptions(&self) -> impl Iterator<Item = String> + '_ {
        self.windows.iter().map(|(period, limit)| {
            let mut source = limit.room_source().unwrap_or_else(|| {
                if limit.path.ends_with("routing.toml") {
                    "routing.toml".into()
                } else {
                    "general".into()
                }
            });
            if limit.routing_cap.is_some() {
                source.push_str(", cap from routing.toml");
            }
            format!(
                "{} {} [{source}]",
                period.label().to_lowercase(),
                limit.levels()
            )
        })
    }

    pub fn for_window(&self, window: &Window) -> Option<&Limit> {
        self.windows
            .iter()
            .find_map(|(period, limit)| (period.label() == window.name).then_some(limit))
    }

    pub fn for_period(&self, period: Period) -> Option<&Limit> {
        self.windows
            .iter()
            .find_map(|(window, limit)| (*window == period).then_some(limit))
    }

    pub(crate) fn missing_windows<'a>(
        &'a self,
        windows: &'a [Window],
    ) -> impl Iterator<Item = Window> + 'a {
        self.windows
            .iter()
            .filter(|(period, _)| !windows.iter().any(|window| window.name == period.label()))
            .map(|(period, _)| Window {
                name: period.label().into(),
                used: Reading::Unknown,
                resets_at: None,
                read_at: None,
                credits: None,
            })
    }

    pub(crate) fn periods() -> impl Iterator<Item = Period> {
        Period::ALL.into_iter()
    }
}

impl Limit {
    pub(crate) fn routing(path: &Path, instance: &str, period: Period, cap: u8) -> Self {
        Self {
            ask: None,
            cap,
            key: format!("{instance}.limits.{}", period.key()),
            path: path.join("routing.toml"),
            until: None,
            routing_cap: None,
        }
    }

    fn is_room_override(&self) -> bool {
        self.path.ends_with("room.toml")
    }

    pub(crate) fn room_source(&self) -> Option<String> {
        self.is_room_override().then(|| {
            self.until.as_ref().map_or_else(
                || "room override, no expiry".into(),
                |until| format!("room override until {until}"),
            )
        })
    }

    pub fn reached(&self, reading: Reading) -> bool {
        self.reached_by(reading, 0.0)
    }

    pub(crate) fn reached_by(&self, reading: Reading, ahead: f32) -> bool {
        self.cap == 0
            || reading
                .upper_used()
                .is_some_and(|used| used + ahead >= f32::from(self.cap))
    }

    /// Whether `reading`, plus `ahead` predicted points, reaches the ask level.
    pub(crate) fn asks_by(&self, reading: Reading, ahead: f32) -> bool {
        self.ask.is_some_and(|ask| {
            reading
                .upper_used()
                .is_some_and(|used| used + ahead >= f32::from(ask))
        })
    }

    /// `cap 85`, or `ask 70, cap 85` with an ask level.
    pub fn levels(&self) -> String {
        match self.ask {
            Some(ask) => format!("ask {ask}, cap {}", self.cap),
            None => format!("cap {}", self.cap),
        }
    }

    pub fn share_used(&self, reading: Reading) -> Option<f32> {
        let used = reading.minimum_used()?;
        (self.cap > 0).then(|| 100.0 * used / f32::from(self.cap))
    }

    pub fn display(&self, window: &Window) -> String {
        let reading = match window.used {
            Reading::Exact(value) => format!("{value:.0}%"),
            Reading::Estimate(value) => format!("~{value:.0}%"),
            Reading::Range(low, high) => format!("~{:.0}–{:.0}%", low.floor(), high.ceil()),
            Reading::Limited => "100%".into(),
            Reading::Unknown => "unknown".into(),
        };
        format!(
            "{} {reading} ({})",
            window.name.to_lowercase(),
            self.levels()
        )
    }
}

#[derive(Debug)]
pub struct LimitReached(pub(crate) String);

impl std::fmt::Display for LimitReached {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for LimitReached {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{quota::quota, route::Settings};

    #[test]
    fn reads_legacy_and_cap_only_rows_and_rejects_invalid_caps() {
        let mut budgets = Budgets::default();
        budgets.parse_general(
            Path::new("budgets"),
            "# comment\nclaude2 70 60 # cap only\nclaude3 ignored 62 999 73\n\
             zero 0 70\ntiny 1 70\nfull 100 100\nbad/name 70 50\nlarge 50 101\n\
             duplicate 70 50\nduplicate 70 40\n",
        );
        for (account, five_hour, weekly) in [
            ("claude2", 60, 70),
            ("claude3", 62, 73),
            ("full", 100, 100),
            ("tiny", 70, 1),
        ] {
            assert!(budgets.error(account).is_none());
            assert_eq!(
                budgets.limit(account, Period::FiveHour).unwrap().cap,
                five_hour
            );
            assert_eq!(budgets.limit(account, Period::Weekly).unwrap().cap, weekly);
        }
        for name in ["zero", "bad/name", "large", "duplicate"] {
            assert!(budgets.error(name).unwrap().contains(name));
        }
    }

    #[test]
    fn caps_require_fresh_readings_and_use_estimated_usage() -> Result<()> {
        let room = tempfile::tempdir()?;
        fs::write(
            room.path().join("routing.toml"),
            "[agy]\nlimits = { weekly = 10 }",
        )?;
        let settings = Settings::load(room.path())?;
        let limits = settings.account_limits(room.path(), "agy", "agy", None, &Budgets::default());
        let mut quota = quota("agy", vec![], None, None).with_limits(limits);
        assert_eq!(quota.windows[0].used, Reading::Unknown);
        let error = quota.check_limits().unwrap_err().to_string();
        assert!(error.contains("cannot verify cap 10") && error.contains("is unavailable"));
        quota.windows[0].used = Reading::Exact(4.0);
        let now = Utc::now();
        quota.windows[0].read_at = Some(now - chrono::TimeDelta::hours(7));
        assert!(
            quota
                .check_limits()
                .unwrap_err()
                .to_string()
                .contains("stale")
        );
        quota.windows[0].read_at = Some(now);
        quota.windows[0].resets_at = Some(now - chrono::TimeDelta::minutes(1));
        assert!(
            quota
                .check_limits()
                .unwrap_err()
                .to_string()
                .contains("predates")
        );
        quota.windows[0].resets_at = None;
        let label =
            |quota: &crate::quota::Quota| quota.display(&quota.windows[0], chrono::Utc::now());
        assert_eq!(label(&quota), "weekly 4% (cap 10)");
        quota.windows[0].used = Reading::Estimate(9.9);
        assert!(label(&quota).contains("~10%"));
        quota.check_limits()?;
        quota.windows[0].used = Reading::Estimate(10.0);
        let error = quota.check_limits().unwrap_err().to_string();
        assert!(error.contains("~10%") && error.contains("agy.limits.weekly"));
        Ok(())
    }

    #[test]
    fn room_limits_from_profile_override_per_window_only_when_trusted() -> Result<()> {
        let mut budgets = Budgets {
            path: PathBuf::from("budgets"),
            room_path: PathBuf::from("room.toml"),
            ..Budgets::default()
        };
        budgets.parse_general(Path::new("budgets"), "claude 80 60\n");
        let table: toml::Table = toml::from_str(
            "[limits.claude]\nweekly_cap = 50\n[limits.codex]\nfive_hour_cap = 40\n",
        )?;
        validate_room_limits(&table)?;

        // Untrusted room ignores [limits] and warns.
        let mut untrusted = budgets.clone();
        untrusted.parse_room(Path::new("room.toml"), &table, Utc::now(), false);
        assert!(untrusted.warning("claude").is_some());
        assert_eq!(untrusted.limit("claude", Period::Weekly).unwrap().cap, 80);
        assert_eq!(untrusted.limit("claude", Period::FiveHour).unwrap().cap, 60);
        assert!(untrusted.limit("codex", Period::FiveHour).is_none());

        // Trusted room overrides only the windows set in [limits.ACCT], keeping general for others.
        budgets.parse_room(Path::new("room.toml"), &table, Utc::now(), true);
        assert!(budgets.warning("claude").is_none());
        let weekly = budgets.limit("claude", Period::Weekly).unwrap();
        assert_eq!(weekly.cap, 50);
        assert!(weekly.is_room_override());
        let five_hour = budgets.limit("claude", Period::FiveHour).unwrap();
        assert_eq!(five_hour.cap, 60);
        assert!(!five_hour.is_room_override());
        assert_eq!(budgets.limit("codex", Period::FiveHour).unwrap().cap, 40);
        assert!(budgets.limit("codex", Period::Weekly).is_none());

        for bad in [
            "limits = 1\n",
            "[limits.claude]\nweekly_cap = 0\n",
            "[limits.claude]\nfive_hour_cap = 101\n",
            "[limits.claude]\nunknown = 1\n",
            "[limits.claude]\nuntil = \"soon\"\n",
        ] {
            let table: toml::Table = toml::from_str(bad)?;
            assert!(validate_room_limits(&table).is_err(), "{bad}");
        }
        Ok(())
    }

    #[test]
    fn validates_routing_window_names_and_percentages() -> Result<()> {
        let room = tempfile::tempdir()?;
        let path = room.path().join("routing.toml");
        fs::write(&path, "[codex]\nlimits = { five_hour = 0, weekly = 100 }")?;
        Settings::load(room.path())?;
        for (adapter, entry, key) in [
            ("claude", "month = 50", "month"),
            ("agy", "five_hour = 50", "five_hour"),
            ("codex", "weekly = -1", "weekly"),
            ("codex", "weekly = 101", "weekly"),
            ("codex", "weekly = '50'", "weekly"),
        ] {
            fs::write(&path, format!("[{adapter}]\nlimits = {{ {entry} }}"))?;
            let error = Settings::load(room.path()).err().unwrap();
            let message = format!("{error:#}");
            assert!(message.contains("routing.toml") && message.contains(&format!("limits.{key}")));
        }
        Ok(())
    }

    #[test]
    fn reads_toml_first_falls_back_to_legacy_and_toml_wins() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let legacy = dir.path().join("budgets");
        let toml_path = dir.path().join("budgets.toml");

        // Legacy fallback when budgets.toml is absent.
        fs::write(&legacy, "claude 70 60\ncodex 50 40\n")?;
        let loaded = Budgets::load_in(Some(dir.path()), None);
        assert!(loaded.error("claude").is_none());
        assert_eq!(loaded.cap("claude", Period::Weekly), Some(70));
        assert_eq!(loaded.cap("claude", Period::FiveHour), Some(60));
        assert_eq!(loaded.ask("claude", Period::FiveHour), None);
        assert_eq!(loaded.cap("codex", Period::FiveHour), Some(40));

        // When both exist, budgets.toml wins completely.
        fs::write(
            &toml_path,
            "[claude]\nfive_hour_ask = 45\nfive_hour_cap = 55\nweekly_ask = 75\nweekly_cap = 90\n\
             [agy]\nweekly_cap = 30\n",
        )?;
        let loaded = Budgets::load_in(Some(dir.path()), None);
        assert!(loaded.error("claude").is_none());
        assert_eq!(loaded.ask("claude", Period::FiveHour), Some(45));
        assert_eq!(loaded.cap("claude", Period::FiveHour), Some(55));
        assert_eq!(loaded.ask("claude", Period::Weekly), Some(75));
        assert_eq!(loaded.cap("claude", Period::Weekly), Some(90));
        assert_eq!(loaded.cap("agy", Period::Weekly), Some(30));
        assert_eq!(loaded.cap("agy", Period::FiveHour), None);
        assert_eq!(loaded.cap("codex", Period::FiveHour), None);

        // Even an empty budgets.toml beats the legacy file.
        fs::write(&toml_path, "")?;
        let loaded = Budgets::load_in(Some(dir.path()), None);
        assert!(loaded.error("").is_none());
        assert_eq!(loaded.cap("claude", Period::FiveHour), None);
        Ok(())
    }

    #[test]
    fn refuses_invalid_ask_and_cap_on_read_and_write() -> Result<()> {
        for (text, account) in [
            (
                "[claude]\nfive_hour_ask = 0\nfive_hour_cap = 60\n",
                "claude",
            ),
            (
                "[claude]\nfive_hour_ask = 60\nfive_hour_cap = 60\n",
                "claude",
            ),
            (
                "[claude]\nfive_hour_ask = 70\nfive_hour_cap = 60\n",
                "claude",
            ),
            ("[claude]\nfive_hour_ask = 50\n", "claude"),
            ("[claude]\nfive_hour_cap = 0\n", "claude"),
            ("[claude]\nfive_hour_cap = 101\n", "claude"),
            ("[claude]\nweekly_ask = 0\nweekly_cap = 80\n", "claude"),
            ("[claude]\nweekly_ask = 80\nweekly_cap = 80\n", "claude"),
            ("[claude]\nweekly_ask = 90\nweekly_cap = 80\n", "claude"),
            ("[claude]\nweekly_ask = 50\n", "claude"),
            ("[claude]\nweekly_cap = 0\n", "claude"),
            ("[claude]\nweekly_cap = 101\n", "claude"),
            ("[claude]\nfive_hour_cap = \"60\"\n", "claude"),
            (
                "[claude]\nfive_hour_ask = 40.5\nfive_hour_cap = 60\n",
                "claude",
            ),
            ("claude = 60\n", "claude"),
            ("[\"bad/name\"]\nfive_hour_cap = 60\n", "bad/name"),
            // A typo in a key is an error, not an account with no cap.
            ("[claude]\nweekly_cop = 50\n", "claude"),
            ("[claude]\nweekly_cap = 80\nfive_hour_cop = 50\n", "claude"),
        ] {
            let mut budgets = Budgets::default();
            budgets.parse_toml(Path::new("budgets.toml"), text);
            assert!(
                budgets.error(account).is_some(),
                "expected error for:\n{text}"
            );
        }

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("budgets.toml");
        fs::write(&path, "[claude]\nfive_hour_ask = 40\nfive_hour_cap = 60\n")?;
        let mut file = BudgetsFile::load(&path)?;
        for bad in [
            file.set_budget("claude", Period::FiveHour, Some(0), 60),
            file.set_budget("claude", Period::FiveHour, Some(60), 60),
            file.set_budget("claude", Period::FiveHour, Some(70), 60),
            file.set_budget("claude", Period::FiveHour, None, 0),
            file.set_budget("claude", Period::FiveHour, None, 101),
            file.set_budget("bad/name", Period::FiveHour, Some(20), 60),
            file.set_caps("claude", 40, 80),
        ] {
            assert!(matches!(bad, Err(SaveError::Invalid(_))), "{bad:?}");
        }
        assert_eq!(
            fs::read_to_string(&path)?,
            "[claude]\nfive_hour_ask = 40\nfive_hour_cap = 60\n"
        );
        Ok(())
    }

    #[test]
    fn migrates_legacy_budgets_on_first_write_and_keeps_bak() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let legacy = dir.path().join("budgets");
        let toml_path = dir.path().join("budgets.toml");
        let bak_path = dir.path().join("budgets.bak");
        let original = "# header\nclaude 70 60\ncodex ignored 55 999 80 # note\n";
        fs::write(&legacy, original)?;

        let mut file = BudgetsFile::load(&toml_path)?;
        assert!(!file.exists());
        assert!(!toml_path.exists());
        assert!(legacy.exists());
        assert_eq!(file.budgets().cap("claude", Period::FiveHour), Some(60));
        assert_eq!(file.budgets().cap("codex", Period::Weekly), Some(80));

        // First write migrates to budgets.toml and moves budgets -> budgets.bak.
        file.set_budget("codex", Period::FiveHour, Some(40), 75)?;
        assert!(toml_path.exists());
        assert!(!legacy.exists());
        assert_eq!(fs::read_to_string(&bak_path)?, original);
        assert_eq!(file.budgets().cap("claude", Period::Weekly), Some(70));
        assert_eq!(file.budgets().cap("claude", Period::FiveHour), Some(60));
        assert_eq!(file.budgets().ask("codex", Period::FiveHour), Some(40));
        assert_eq!(file.budgets().cap("codex", Period::FiveHour), Some(75));
        assert_eq!(file.budgets().cap("codex", Period::Weekly), Some(80));

        // A second write updates budgets.toml without touching budgets.bak.
        file.set_caps("claude", 65, 85)?;
        assert_eq!(fs::read_to_string(&bak_path)?, original);
        let reloaded = Budgets::load_in(Some(dir.path()), None);
        assert_eq!(reloaded.cap("claude", Period::FiveHour), Some(65));
        assert_eq!(reloaded.cap("claude", Period::Weekly), Some(85));
        Ok(())
    }

    #[test]
    fn keeps_unknown_keys_and_comments_on_write() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("budgets.toml");
        fs::write(
            &path,
            "# keep header\n[claude]\nfive_hour_ask = 40\nfive_hour_cap = 60\n\
             note = \"work\" # inline\n\n[extra]\nflag = true\n",
        )?;
        let mut file = BudgetsFile::load(&path)?;
        assert!(file.budgets().error("extra").is_none());
        assert!(file.budgets().error("claude").is_none());
        file.set_budget("claude", Period::FiveHour, Some(45), 70)?;
        file.set_caps("codex", 50, 80)?;

        let written = fs::read_to_string(&path)?;
        assert!(written.contains("# keep header"), "{written}");
        assert!(written.contains("note = \"work\" # inline"), "{written}");
        assert!(written.contains("[extra]\nflag = true"), "{written}");
        let reloaded = Budgets::load_in(Some(dir.path()), None);
        assert_eq!(reloaded.ask("claude", Period::FiveHour), Some(45));
        assert_eq!(reloaded.cap("claude", Period::FiveHour), Some(70));
        assert_eq!(reloaded.cap("codex", Period::FiveHour), Some(50));
        assert_eq!(reloaded.cap("codex", Period::Weekly), Some(80));

        // Clearing ask with None drops five_hour_ask while keeping the unknown key.
        file.set_budget("claude", Period::FiveHour, None, 72)?;
        let reloaded = Budgets::load_in(Some(dir.path()), None);
        assert_eq!(reloaded.ask("claude", Period::FiveHour), None);
        assert_eq!(reloaded.cap("claude", Period::FiveHour), Some(72));
        assert!(fs::read_to_string(&path)?.contains("note = \"work\" # inline"));

        // Unsetting the only window drops empty [codex], while [claude] keeps note.
        file.unset_budget("codex", Period::FiveHour)?;
        file.unset_budget("codex", Period::Weekly)?;
        assert!(!fs::read_to_string(&path)?.contains("[codex]"));
        file.unset_budget("claude", Period::FiveHour)?;
        assert!(fs::read_to_string(&path)?.contains("note = \"work\" # inline"));
        Ok(())
    }

    #[test]
    fn refuses_external_edit_to_toml_or_unmigrated_legacy() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("budgets.toml");
        fs::write(&path, "[claude]\nfive_hour_cap = 60\n")?;
        let mut file = BudgetsFile::load(&path)?;
        assert!(!file.changed_on_disk()?);
        fs::write(&path, "[claude]\nfive_hour_cap = 75\n")?;
        assert!(file.changed_on_disk()?);
        assert_eq!(
            file.set_budget("claude", Period::Weekly, Some(60), 80),
            Err(SaveError::ChangedOnDisk)
        );
        assert_eq!(
            file.set_caps("claude", 50, 80),
            Err(SaveError::ChangedOnDisk)
        );
        assert_eq!(
            file.unset_budget("claude", Period::FiveHour),
            Err(SaveError::ChangedOnDisk)
        );
        assert_eq!(fs::read_to_string(&path)?, "[claude]\nfive_hour_cap = 75\n");

        // External edit to unmigrated legacy budgets is also refused.
        let legacy_dir = tempfile::tempdir()?;
        let legacy = legacy_dir.path().join("budgets");
        let migrated = legacy_dir.path().join("budgets.toml");
        fs::write(&legacy, "claude 70 60\n")?;
        let mut legacy_file = BudgetsFile::load(&migrated)?;
        fs::write(&legacy, "claude 80 50\n")?;
        assert!(legacy_file.changed_on_disk()?);
        assert_eq!(
            legacy_file.set_budget("claude", Period::FiveHour, Some(30), 50),
            Err(SaveError::ChangedOnDisk)
        );
        assert!(!migrated.exists());
        assert_eq!(fs::read_to_string(&legacy)?, "claude 80 50\n");

        // External creation of budgets.toml after loading from missing file is refused.
        let fresh_dir = tempfile::tempdir()?;
        let fresh = fresh_dir.path().join("budgets.toml");
        let mut empty = BudgetsFile::load(&fresh)?;
        fs::write(&fresh, "[codex]\nweekly_cap = 50\n")?;
        assert_eq!(
            empty.set_budget("claude", Period::FiveHour, Some(40), 60),
            Err(SaveError::ChangedOnDisk)
        );
        assert_eq!(fs::read_to_string(&fresh)?, "[codex]\nweekly_cap = 50\n");
        Ok(())
    }

    #[test]
    fn refuses_to_shadow_legacy_budgets_created_after_the_read() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(FILE_NAME);
        let mut file = BudgetsFile::load(&path)?;
        fs::write(dir.path().join(LEGACY_FILE_NAME), "codex 70 60\n")?;
        assert_eq!(
            file.set_budget("codex", Period::Weekly, Some(40), 60),
            Err(SaveError::ChangedOnDisk)
        );
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn the_ask_level_comes_from_the_general_file_and_stays_below_the_cap() -> Result<()> {
        let mut budgets = Budgets {
            path: PathBuf::from("budgets.toml"),
            room_path: PathBuf::from("room.toml"),
            ..Budgets::default()
        };
        budgets.parse_toml(
            Path::new("budgets.toml"),
            "[claude]\nfive_hour_ask = 70\nfive_hour_cap = 85\nweekly_cap = 90\n",
        );
        let five_hour = budgets.limit("claude", Period::FiveHour).unwrap();
        assert_eq!((five_hour.ask, five_hour.cap), (Some(70), 85));
        assert_eq!(five_hour.levels(), "ask 70, cap 85");
        assert!(five_hour.asks_by(Reading::Exact(70.0), 0.0));
        assert!(!five_hour.asks_by(Reading::Exact(60.0), 0.0));
        assert!(five_hour.asks_by(Reading::Exact(60.0), 10.0));
        assert!(!five_hour.reached(Reading::Exact(70.0)));
        assert_eq!(budgets.limit("claude", Period::Weekly).unwrap().ask, None);
        assert_eq!(
            budgets.limit("claude", Period::Weekly).unwrap().levels(),
            "cap 90"
        );

        // A room override above the ask keeps it; one at or under it drops it.
        let table: toml::Table = toml::from_str("[limits.claude]\nfive_hour_cap = 95\n")?;
        let mut raised = budgets.clone();
        raised.parse_room(Path::new("room.toml"), &table, Utc::now(), true);
        assert_eq!(
            raised.limit("claude", Period::FiveHour).unwrap().ask,
            Some(70)
        );
        let table: toml::Table = toml::from_str("[limits.claude]\nfive_hour_cap = 60\n")?;
        budgets.parse_room(Path::new("room.toml"), &table, Utc::now(), true);
        assert_eq!(budgets.limit("claude", Period::FiveHour).unwrap().ask, None);
        Ok(())
    }

    /// W5: a room override write waits for the lock the profile writers hold, so a leader
    /// change and `limits set --room` cannot both read, edit and replace room.toml at once.
    #[test]
    fn room_override_writes_wait_for_the_profile_lock() -> Result<()> {
        use std::{sync::mpsc, thread, time::Duration};

        let dir = tempfile::tempdir()?;
        fs::write(
            dir.path().join("room.toml"),
            "[limits.claude]\nfive_hour_cap = 60\nweekly_cap = 70\n",
        )?;
        let held = crate::profile::leader::lock_log(dir.path())?;
        let room = dir.path().to_owned();
        let (done, finished) = mpsc::channel();
        let writer = thread::spawn(move || {
            let result = Budgets::clear_room(&room, "claude");
            let _ = done.send(());
            result
        });
        assert!(
            finished.recv_timeout(Duration::from_millis(300)).is_err(),
            "room.toml was written while the profile lock was held"
        );
        assert!(fs::read_to_string(dir.path().join("room.toml"))?.contains("weekly_cap"));
        drop(held);
        finished.recv_timeout(Duration::from_secs(10))?;
        writer.join().expect("writer thread")?;
        assert!(!fs::read_to_string(dir.path().join("room.toml"))?.contains("weekly_cap"));
        Ok(())
    }
}
