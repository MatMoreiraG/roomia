use std::{
    fs, io,
    path::{Path, PathBuf},
    str::FromStr,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{platform::SandboxHome, workspace::Access};

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(600);
pub const DEFAULT_HARD_TIMEOUT: Duration = Duration::from_secs(3600);
pub const DEFAULT_PROGRESS_CHARS: usize = 400;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Notes {
    #[default]
    Pointer,
    Brief,
    None,
}

impl FromStr for Notes {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "pointer" => Ok(Self::Pointer),
            "brief" => Ok(Self::Brief),
            "none" => Ok(Self::None),
            _ => bail!("notes must be pointer, brief, or none"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptOptions {
    pub notes: Notes,
    pub reply_lines: usize,
}

impl Default for PromptOptions {
    fn default() -> Self {
        Self {
            notes: Notes::Pointer,
            reply_lines: 5,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnMaxContext {
    #[default]
    FreshSummary,
    Compact,
}

impl FromStr for OnMaxContext {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "fresh_summary" => Ok(Self::FreshSummary),
            "compact" => Ok(Self::Compact),
            _ => bail!("on_max_context must be fresh_summary or compact"),
        }
    }
}

pub(crate) fn parse_session(value: &str) -> Result<bool> {
    match value {
        "fresh" => Ok(false),
        "continue" => Ok(true),
        _ => bail!("session must be fresh or continue"),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Continue {
    Latest(bool),
    Job(String),
}

impl FromStr for Continue {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        Ok(match value {
            "true" => Self::Latest(true),
            "false" => Self::Latest(false),
            id => Self::Job(id.into()),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionOptions {
    pub continuation: Continue,
    pub max_context: u64,
    pub on_max_context: OnMaxContext,
}

impl Default for SessionOptions {
    fn default() -> Self {
        Self {
            continuation: Continue::Latest(false),
            max_context: 120_000,
            on_max_context: OnMaxContext::FreshSummary,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Sync,
    Background,
    Auto,
}

impl FromStr for Mode {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "sync" => Ok(Self::Sync),
            "background" => Ok(Self::Background),
            "auto" => Ok(Self::Auto),
            _ => bail!("mode must be sync, background, or auto"),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Overrides {
    pub timeout: Option<Duration>,
    pub hard_timeout: Option<Duration>,
    pub mode: Option<Mode>,
    pub resume: Option<bool>,
    pub max_context: Option<u64>,
    pub on_max_context: Option<OnMaxContext>,
    pub notes: Option<Notes>,
    pub reply_lines: Option<usize>,
}

impl Overrides {
    pub(crate) fn take(table: &mut toml::Table) -> Result<Self> {
        Ok(Self {
            timeout: duration(table, "timeout")?,
            hard_timeout: duration(table, "hard_timeout")?,
            mode: parsed(table, "mode")?,
            resume: field::<String>(table, "session")?
                .map(|value| parse_session(&value))
                .transpose()?,
            max_context: field(table, "max_context")?,
            on_max_context: parsed(table, "on_max_context")?,
            notes: parsed(table, "notes")?,
            reply_lines: field(table, "reply_lines")?,
        })
    }
}

pub(crate) fn field<T: DeserializeOwned>(table: &mut toml::Table, key: &str) -> Result<Option<T>> {
    table
        .remove(key)
        .map(toml::Value::try_into)
        .transpose()
        .with_context(|| format!("invalid {key}"))
}

pub(crate) fn parsed<T: FromStr<Err = anyhow::Error>>(
    table: &mut toml::Table,
    key: &str,
) -> Result<Option<T>> {
    field::<String>(table, key)?
        .map(|value| value.parse())
        .transpose()
        .with_context(|| format!("invalid {key}"))
}

fn duration(table: &mut toml::Table, key: &str) -> Result<Option<Duration>> {
    field::<String>(table, key)?
        .map(|value| parse_duration(&value))
        .transpose()
        .with_context(|| format!("invalid {key}"))
}

pub(crate) fn known_fields(table: &toml::Table, section: &str) -> Result<()> {
    if let Some(key) = table.keys().next() {
        bail!("unknown setting {section}.{key}");
    }
    Ok(())
}

pub struct RoomPolicy {
    pub chairs: usize,
    pub account_failover: bool,
    pub timeout: Duration,
    pub hard_timeout: Duration,
    pub mode: Mode,
    pub sync_limit: Duration,
    pub max_block: Option<Duration>,
    pub sessions: SessionOptions,
    pub prompt: PromptOptions,
    pub progress_chars: usize,
    pub notes_path: Option<PathBuf>,
    pub default_junior: Access,
    pub default_senior: Access,
    pub worktrees: bool,
}

impl Default for RoomPolicy {
    fn default() -> Self {
        Self {
            chairs: 4,
            account_failover: false,
            timeout: DEFAULT_TIMEOUT,
            hard_timeout: DEFAULT_HARD_TIMEOUT,
            mode: Mode::Sync,
            sync_limit: Duration::from_secs(300),
            max_block: None,
            sessions: SessionOptions::default(),
            prompt: PromptOptions::default(),
            progress_chars: DEFAULT_PROGRESS_CHARS,
            notes_path: None,
            default_junior: Access::Exclusive,
            default_senior: Access::Shared,
            worktrees: false,
        }
    }
}

impl RoomPolicy {
    pub fn load(room: &Path) -> Result<Self> {
        let path = room.join("room.toml");
        let result = match fs::read_to_string(&path) {
            Ok(text) => Self::parse(&text),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error.into()),
        };
        result.with_context(|| format!("reading {}", path.display()))
    }

    fn parse(text: &str) -> Result<Self> {
        let mut policy = Self::default();
        let mut root: toml::Table = toml::from_str(text)?;
        let mut room = field(&mut root, "room")?.unwrap_or_default();
        policy.chairs = field(&mut room, "chairs")?.unwrap_or(policy.chairs);
        ensure!(policy.chairs > 0, "[room].chairs must be positive");
        let mut accounts = field(&mut root, "accounts")?.unwrap_or_default();
        policy.account_failover = field(&mut accounts, "failover")?.unwrap_or(false);
        known_fields(&accounts, "accounts")?;
        let mut calls = field(&mut root, "calls")?.unwrap_or_default();
        let opts = Overrides::take(&mut calls).context("[calls]")?;
        policy.timeout = opts.timeout.unwrap_or(policy.timeout);
        policy.hard_timeout = opts.hard_timeout.unwrap_or(policy.hard_timeout);
        policy.mode = opts.mode.unwrap_or_default();
        policy.sessions.continuation = Continue::Latest(opts.resume.unwrap_or(false));
        policy.sessions.max_context = opts.max_context.unwrap_or(policy.sessions.max_context);
        policy.sessions.on_max_context = opts.on_max_context.unwrap_or_default();
        policy.prompt.notes = opts.notes.unwrap_or_default();
        policy.prompt.reply_lines = opts.reply_lines.unwrap_or(policy.prompt.reply_lines);
        policy.sync_limit = duration(&mut calls, "sync_limit")?.unwrap_or(policy.sync_limit);
        policy.notes_path = field(&mut calls, "notes_path")?;
        if let Some(path) = &policy.notes_path {
            ensure!(
                !path.as_os_str().is_empty() && !path.is_absolute(),
                "notes_path must be relative to the workspace"
            );
        }
        known_fields(&calls, "calls")?;
        let mut mcp = field(&mut root, "mcp")?.unwrap_or_default();
        policy.max_block = duration(&mut mcp, "max_block")?;
        policy.progress_chars = field(&mut mcp, "progress_chars")?.unwrap_or(policy.progress_chars);
        known_fields(&mcp, "mcp")?;
        if let Some(toml::Value::Table(mut workspace)) = root.remove("workspace") {
            let _: Option<PathBuf> = field(&mut workspace, "path")?;
            policy.default_junior =
                field(&mut workspace, "default_junior")?.unwrap_or(policy.default_junior);
            policy.default_senior =
                field(&mut workspace, "default_senior")?.unwrap_or(policy.default_senior);
            policy.worktrees = field(&mut workspace, "worktrees")?.unwrap_or_default();
            known_fields(&workspace, "workspace")?;
        }
        Ok(policy)
    }

    pub fn background(&self, mode: Mode, hard_timeout: Duration) -> bool {
        match mode {
            Mode::Sync => false,
            Mode::Background => true,
            Mode::Auto => hard_timeout > self.sync_limit,
        }
    }
}

pub fn parse_duration(value: &str) -> Result<Duration> {
    parse_duration_inner(value)
        .with_context(|| format!("invalid duration {value:?}; use e.g. 90s, 5m or 2h"))
}

fn parse_duration_inner(mut value: &str) -> Result<Duration> {
    let mut total = Duration::ZERO;
    while !value.trim().is_empty() {
        value = value.trim_start();
        let digits = value.bytes().take_while(u8::is_ascii_digit).count();
        let count: u64 = value[..digits].parse()?;
        value = value[digits..].trim_start();
        let letters = value.bytes().take_while(u8::is_ascii_alphabetic).count();
        let unit = match &value[..letters] {
            "ms" => Duration::from_millis(1),
            "s" => Duration::from_secs(1),
            "m" => Duration::from_secs(60),
            "h" => Duration::from_secs(3600),
            "d" => Duration::from_secs(86400),
            _ => bail!("expected a duration unit"),
        };
        let part = Duration::from_secs(
            count
                .checked_mul(unit.as_secs())
                .context("duration overflow")?,
        )
        .checked_add(Duration::from_millis(
            count
                .checked_mul(u64::from(unit.subsec_millis()))
                .context("duration overflow")?,
        ))
        .context("duration overflow")?;
        total = total.checked_add(part).context("duration overflow")?;
        value = &value[letters..];
    }
    ensure!(!total.is_zero(), "duration must be positive");
    Ok(total)
}

pub(crate) fn sandbox_home(room: &Path) -> Result<(SandboxHome, Vec<PathBuf>)> {
    let mut root: toml::Table = match fs::read_to_string(room.join("room.toml")) {
        Ok(text) => toml::from_str(&text)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Default::default()),
        Err(error) => return Err(error.into()),
    };
    let mut sandbox = field(&mut root, "sandbox")?.unwrap_or_default();
    let home = field(&mut sandbox, "home")?.unwrap_or_default();
    let hide = field(&mut sandbox, "hide")?.unwrap_or_default();
    known_fields(&sandbox, "sandbox")?;
    Ok((home, hide))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_notes_and_sandbox_settings_as_toml() -> Result<()> {
        let room = tempfile::tempdir()?;
        let config = room.path().join("room.toml");
        fs::write(
            &config,
            r#"
[calls]
notes_path = 'docs/project # notes.md' # filename includes a hash
[sandbox]
home = "private"
hide = [
    '~/.custom',
    "/absolute/path",
]
"#,
        )?;
        assert_eq!(
            RoomPolicy::load(room.path())?.notes_path,
            Some("docs/project # notes.md".into())
        );
        let (home, hide) = sandbox_home(room.path())?;
        assert_eq!(home, SandboxHome::Private);
        assert_eq!(
            hide,
            [PathBuf::from("~/.custom"), PathBuf::from("/absolute/path")]
        );
        fs::write(&config, "[calls]\nnotes_path = '/outside'\n")?;
        assert!(
            format!("{:#}", RoomPolicy::load(room.path()).err().unwrap()).contains("notes_path")
        );
        fs::write(&config, "[calls]\nreply_lines = -1\n")?;
        assert!(
            format!("{:#}", RoomPolicy::load(room.path()).err().unwrap()).contains("reply_lines")
        );
        Ok(())
    }

    #[test]
    fn parses_durations_and_auto_threshold() -> Result<()> {
        assert_eq!(parse_duration("2h 5m90s")?, Duration::from_secs(7590));
        assert_eq!(parse_duration("250ms")?, Duration::from_millis(250));
        for bad in [
            "",
            "0s",
            "5",
            "garbage",
            "-3m",
            "2hours",
            "18446744073709551615h",
        ] {
            assert!(parse_duration(bad).is_err(), "{bad}");
        }
        let policy = RoomPolicy::parse(
            "[calls]\nmode = 'auto'\nsync_limit = '5m'\n[mcp]\nmax_block = '9m'",
        )?;
        assert!(!policy.background(policy.mode, parse_duration("5m")?));
        assert!(policy.background(policy.mode, parse_duration("301s")?));
        assert_eq!(policy.max_block, Some(parse_duration("9m")?));
        Ok(())
    }
}
