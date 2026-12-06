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

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Period {
    Weekly,
    FiveHour,
}

impl Period {
    const ALL: [Self; 2] = [Self::Weekly, Self::FiveHour];

    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Weekly => "weekly",
            Self::FiveHour => "five_hour",
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Weekly => "Weekly",
            Self::FiveHour => "5 h",
        }
    }

    pub(crate) fn supported(self, adapter: &str) -> bool {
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

type Caps = [u8; 2];
type Entry = Result<Caps, String>;
type RoomCaps = [Option<u8>; 2];
type RoomEntry = Result<RoomCaps, String>;
type ParsedRoomEntry = (RoomCaps, Option<(String, DateTime<Utc>)>);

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
        let mut budgets = Self::default();
        if let Some(path) = config_root().map(|dir| dir.join("budgets")) {
            match read(&path) {
                Ok(text) => budgets.parse_general(&path, &text),
                Err(error) => budgets.error = Some(format!("{error:#}")),
            }
            budgets.path = path;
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
                    cap(weekly).context("weekly")?,
                    cap(five_hour).context("5 h")?,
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

    pub(crate) fn limit(&self, account: &str, period: Period) -> Option<Limit> {
        if let Some((levels, until)) = self.overrides.get(account) {
            let levels = levels.as_ref().ok()?;
            if let Some(cap) = levels[period as usize] {
                return Some(Limit {
                    cap,
                    key: format!("{account} {}", period.key()),
                    path: self.room_path.clone(),
                    until: until.clone(),
                    routing_cap: None,
                });
            }
        }
        let levels = self.accounts.get(account)?.as_ref().ok()?;
        Some(Limit {
            cap: levels[period as usize],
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
        fs::create_dir_all(&root)?;
        let _lock = directory_lock(&root)?;
        let path = root.join("budgets");
        let text = read(&path)?;
        let mut replacement = Some(format!("{account} {weekly} {five_hour}"));
        let mut updated = String::new();
        for line in text.lines() {
            if fields(line).next() == Some(account) {
                if let Some(row) = replacement.take() {
                    updated.push_str(&row);
                    if let Some((_, comment)) = line.split_once('#') {
                        updated.push_str(" #");
                        updated.push_str(comment);
                    }
                    updated.push('\n');
                }
            } else {
                updated.push_str(line);
                updated.push('\n');
            }
        }
        if let Some(row) = replacement {
            updated.push_str(&row);
            updated.push('\n');
        }
        crate::room::atomic_write(&path, updated.as_bytes())
    }

    pub fn clear_room(room: &Path, account: &str) -> Result<()> {
        let _lock = directory_lock(room)?;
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

fn read(path: &Path) -> Result<String> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

fn directory_lock(path: &Path) -> Result<File> {
    let lock = File::open(path)?;
    lock.lock()?;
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
                "{} cap {} [{source}]",
                period.label().to_lowercase(),
                limit.cap
            )
        })
    }

    pub fn for_window(&self, window: &Window) -> Option<&Limit> {
        self.windows
            .iter()
            .find_map(|(period, limit)| (period.label() == window.name).then_some(limit))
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
            "{} {reading} (cap {})",
            window.name.to_lowercase(),
            self.cap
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
}
