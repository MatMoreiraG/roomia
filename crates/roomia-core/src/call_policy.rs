use std::{fs, io, path::Path, str::FromStr, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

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
    match quoted(value)?.as_str() {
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

#[derive(Debug, Default, PartialEq, Eq)]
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

pub struct RoomPolicy {
    pub timeout: Duration,
    pub hard_timeout: Duration,
    pub mode: Mode,
    pub sync_limit: Duration,
    pub max_block: Option<Duration>,
    pub sessions: SessionOptions,
    pub prompt: PromptOptions,
    pub progress_chars: usize,
}

impl Default for RoomPolicy {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_TIMEOUT,
            hard_timeout: DEFAULT_HARD_TIMEOUT,
            mode: Mode::Sync,
            sync_limit: Duration::from_secs(300),
            max_block: None,
            sessions: SessionOptions::default(),
            prompt: PromptOptions::default(),
            progress_chars: DEFAULT_PROGRESS_CHARS,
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
        let mut section = "";
        for line in text.lines().map(without_comment).map(str::trim) {
            if let Some(name) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                section = name.trim();
                continue;
            }
            if line.is_empty() || !matches!(section, "calls" | "mcp") {
                continue;
            }
            let (key, value) = line.split_once('=').context("expected key = value")?;
            match (section, key.trim()) {
                ("calls", "mode") => policy.mode = quoted(value)?.parse()?,
                ("calls", "timeout") => policy.timeout = parse_duration(&quoted(value)?)?,
                ("calls", "hard_timeout") => policy.hard_timeout = parse_duration(&quoted(value)?)?,
                ("calls", "sync_limit") => policy.sync_limit = parse_duration(&quoted(value)?)?,
                ("calls", "session") => {
                    policy.sessions.continuation = Continue::Latest(parse_session(value)?);
                }
                ("calls", "max_context") => policy.sessions.max_context = value.trim().parse()?,
                ("calls", "on_max_context") => {
                    policy.sessions.on_max_context = quoted(value)?.parse()?;
                }
                ("calls", "notes") => policy.prompt.notes = quoted(value)?.parse()?,
                ("calls", "reply_lines") => policy.prompt.reply_lines = value.trim().parse()?,
                ("mcp", "max_block") => policy.max_block = Some(parse_duration(&quoted(value)?)?),
                ("mcp", "progress_chars") => policy.progress_chars = value.trim().parse()?,
                _ => bail!("unknown setting {section}.{}", key.trim()),
            }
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

pub(crate) fn quoted(value: &str) -> Result<String> {
    let value = value.trim();
    if let Some(literal) = value.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        ensure!(!literal.contains('\''), "unexpected quote");
        return Ok(literal.into());
    }
    serde_json::from_str::<String>(value).context("expected a quoted string")
}

pub(crate) fn without_comment(line: &str) -> &str {
    let mut quote = None;
    let mut escaped = false;
    for (index, c) in line.char_indices() {
        match quote {
            Some('"') if escaped => escaped = false,
            Some('"') if c == '\\' => escaped = true,
            Some(open) if c == open => quote = None,
            None if c == '#' => return &line[..index],
            None if matches!(c, '\'' | '"') => quote = Some(c),
            _ => {}
        }
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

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
