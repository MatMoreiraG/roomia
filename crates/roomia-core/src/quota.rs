use std::{
    env, fmt,
    fs::{self, File},
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::SystemTime,
};

use anyhow::Result;
use chrono::{DateTime, Local, Utc};
use serde_json::{Value, json};

mod agy;
pub mod copilot;
pub(crate) mod limits;

pub use limits::{Budgets, Limit, LimitReached, Limits, Threshold, config_root};
mod opencode;

pub(crate) use opencode::{opencode_limited, record_opencode_limit};
pub use opencode::{read_opencode, read_opencode_cached};

pub(crate) use agy::record_agy;
pub use agy::{read_agy, refresh_agy};

const CLAUDE_CACHE: &str = "claude-rate.json";
/// A rough share of the 5 h window one minute of agent work uses, to tell whether an estimate
/// fits; real use varies widely with the model and effort.
pub const FIVE_HOUR_PERCENT_PER_MINUTE: f64 = 1.0;
/// A Claude or Codex reading older than this may hide work done since.
pub(crate) const STALE_READING: chrono::TimeDelta = chrono::TimeDelta::minutes(30);
/// A reading older than this is flagged stale in displays only; routing and warnings keep
/// using `STALE_READING`.
pub const DISPLAY_STALE: chrono::TimeDelta = chrono::TimeDelta::minutes(1);
/// The sizing check considers the last ten points of configured 5 h headroom.
const SMALL_HEADROOM: f64 = 10.0;

#[derive(Clone, Debug, PartialEq)]
pub struct Quota {
    pub agent: String,
    pub windows: Vec<Window>,
    pub limits: Limits,
    pub plan: Option<String>,
    pub error: Option<String>,
}

impl Quota {
    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.windows
            .extend(limits.missing_windows(&self.windows).collect::<Vec<_>>());
        for diagnostic in limits.error().into_iter().chain(limits.warning()) {
            self.error = Some(match self.error {
                Some(error) => format!("{error}; {diagnostic}"),
                None => diagnostic.to_owned(),
            });
        }
        self.limits = limits;
        self
    }

    pub fn check_limits(&self) -> Result<()> {
        self.check_thresholds(false, Default::default(), Utc::now())
    }

    /// Refuse before dispatch when a provider says a window is exhausted, so the work can go to
    /// another agent instead of failing after it starts.
    pub fn check_limited(&self) -> Result<()> {
        for window in &self.windows {
            if window.used == Reading::Limited {
                return Err(LimitReached(format!(
                    "{} {} quota is {}",
                    self.agent,
                    window.name,
                    window.label(&self.agent, Utc::now())
                ))
                .into());
            }
        }
        Ok(())
    }

    pub fn check_thresholds(
        &self,
        confirmed: bool,
        forecast: crate::action_cost::QuotaForecast,
        now: DateTime<Utc>,
    ) -> Result<()> {
        self.check_caps(forecast, now)?;
        if !confirmed && let Some(details) = self.crossing(forecast, now, Limit::asks_by) {
            return Err(LimitReached(format!(
                "{}: quota ask threshold {details}. Please ask the user; they can rerun the call in their \
                 terminal with `roomia call --confirm-quota`.",
                self.agent,
            )).into());
        }
        Ok(())
    }

    pub(crate) fn check_caps(
        &self,
        forecast: crate::action_cost::QuotaForecast,
        now: DateTime<Utc>,
    ) -> Result<()> {
        self.check_reported_caps(forecast, now)?;
        for window in &self.windows {
            let Some(limit) = self.limits.for_window(window) else {
                continue;
            };
            let max_age = if self.agent == "agy" {
                agy::READ_INTERVAL
            } else {
                STALE_READING
            };
            let reason = if window.resets_at.is_some_and(|reset| reset <= now) {
                "predates the window reset"
            } else if window.used == Reading::Unknown || window.read_at.is_none() {
                "is unavailable"
            } else if window
                .read_at
                .is_some_and(|read| read > now || now - read >= max_age)
            {
                "is stale or has an invalid timestamp"
            } else {
                continue;
            };
            return Err(LimitReached(format!(
                "{}: cannot verify cap {} because the {} quota reading {reason}. Refresh quota before calling.",
                self.agent, limit.cap, window.name,
            )).into());
        }
        Ok(())
    }

    /// Quota refresh is allowed when readings are missing, but respects a reported cap.
    pub fn check_reported_caps(
        &self,
        forecast: crate::action_cost::QuotaForecast,
        now: DateTime<Utc>,
    ) -> Result<()> {
        self.limits.validate(&self.agent)?;
        if let Some(details) = self.crossing(forecast, now, Limit::reached_by) {
            return Err(LimitReached(format!("{}: quota cap {details}.", self.agent)).into());
        }
        Ok(())
    }

    fn crossing(
        &self,
        forecast: crate::action_cost::QuotaForecast,
        now: DateTime<Utc>,
        crosses: fn(&Limit, Reading, f32) -> bool,
    ) -> Option<String> {
        self.windows.iter().find_map(|window| {
            let limit = self.limits.for_window(window)?;
            let used = if window.resets_at.is_some_and(|reset| reset <= now) {
                Reading::Exact(0.0)
            } else {
                window.used
            };
            let prediction = forecast.for_window(&window.name);
            let status = if crosses(limit, used, 0.0) {
                "reached".into()
            } else if let Some(prediction) = prediction
                && crosses(limit, used, prediction.high as f32)
            {
                format!(
                    "would be reached (recent jobs cost {} points)",
                    prediction.range()
                )
            } else {
                return None;
            };
            let routing = limit.routing_cap.as_ref().map_or_else(String::new, |path| {
                format!(", capped by {}", path.display())
            });
            Some(format!(
                "{status}: {} ({} in {}{routing})",
                limit.display(window),
                limit.key,
                limit.path.display()
            ))
        })
    }

    pub(crate) fn five_hour(&self) -> Option<&Window> {
        self.windows.iter().find(|window| window.name == "5 h")
    }

    pub(crate) fn five_hour_headroom(&self, now: DateTime<Utc>) -> Option<(f64, bool)> {
        self.window_headroom(self.five_hour()?, now)
    }

    pub(crate) fn window_headroom(
        &self,
        window: &Window,
        now: DateTime<Utc>,
    ) -> Option<(f64, bool)> {
        if window.resets_at.is_some_and(|reset| reset <= now) {
            return None;
        }
        let limit = self
            .limits
            .for_window(window)
            .filter(|limit| limit.cap < 100);
        let cap = limit.map_or(100.0, |limit| f64::from(limit.cap));
        let left = (cap - f64::from(window.used.upper_used()?)).max(0.0);
        Some((left, limit.is_some()))
    }

    fn predicted_overrun(
        &self,
        prediction: crate::action_cost::Prediction,
        now: DateTime<Utc>,
    ) -> Option<(String, bool)> {
        let (left, capped) = self.five_hour_headroom(now)?;
        if prediction.high <= left {
            return None;
        }
        let budget = if capped { "cap" } else { "window" };
        let message = format!(
            "{}: recent jobs cost {} points of the 5 h window (median to p90). {:.1} points left under the {budget}.",
            self.agent,
            prediction.range(),
            left
        );
        Some((message, capped && left <= SMALL_HEADROOM))
    }

    pub fn check_prediction(
        &self,
        prediction: Option<crate::action_cost::Prediction>,
        now: DateTime<Utc>,
    ) -> Result<()> {
        if let Some((message, true)) =
            prediction.and_then(|prediction| self.predicted_overrun(prediction, now))
        {
            return Err(LimitReached(message).into());
        }
        Ok(())
    }

    /// Warn about stale readings and jobs that may reach the 5 h cap. Use the rough
    /// time-based rate only while measured jobs are unavailable.
    pub fn call_warnings(
        &self,
        estimate: Option<f64>,
        prediction: Option<crate::action_cost::Prediction>,
        now: DateTime<Utc>,
    ) -> Vec<String> {
        let Some(window) = self.five_hour() else {
            return Vec::new();
        };
        let mut warnings = Vec::new();
        let reset = window.resets_at.filter(|&reset| reset > now);
        if self.limits.for_window(window).is_none()
            && let Some(read_at) = window.read_at
            && now - read_at >= STALE_READING
            && window.resets_at.is_none_or(|reset| reset > now)
            && window.used != Reading::Unknown
        {
            warnings.push(format!(
                "{}: the 5 h quota reading is {} old and misses any use since; a short call to this \
                 account refreshes it before a long job.",
                self.agent,
                window.age(now).trim_end_matches(" ago")
            ));
        }
        if let Some(prediction) = prediction {
            if let Some((message, _)) = self.predicted_overrun(prediction, now) {
                warnings.push(message);
            }
            return warnings;
        }
        let cap = self
            .limits
            .for_window(window)
            .map_or(100.0, |limit| f64::from(limit.cap));
        if let Some(minutes) = estimate
            && let Some(used) = window.used.upper_used()
        {
            if f64::from(used) >= cap {
                let resets = reset.map_or_else(String::new, |reset| {
                    format!(" until {}", reset.with_timezone(&Local).format("%H:%M"))
                });
                warnings.push(format!(
                    "{}: the {}% quota share is already reached{}.",
                    self.agent, cap as u8, resets
                ));
                return warnings;
            }
            // Work after the reset counts against a fresh window.
            let until_reset = reset.map_or(minutes, |reset| {
                minutes.min((reset - now).num_seconds() as f64 / 60.0)
            });
            let needed = until_reset * FIVE_HOUR_PERCENT_PER_MINUTE;
            let left = (cap - f64::from(used)).max(0.0);
            if needed > left {
                let of = if cap < 100.0 {
                    format!(" below the {cap:.0}% cap")
                } else {
                    String::new()
                };
                let resets = reset.map_or_else(String::new, |reset| {
                    format!(" (resets {})", reset.with_timezone(&Local).format("%H:%M"))
                });
                warnings.push(format!(
                    "{}: an estimate of {minutes}m may need about {needed:.0}% of the 5 h window (rough rate), \
                     but only {left:.0}% is left{of}{resets}.",
                    self.agent
                ));
            }
        }
        warnings
    }

    pub fn display(&self, window: &Window, now: DateTime<Utc>) -> String {
        self.limits.for_window(window).map_or_else(
            || window.label(&self.agent, now),
            |limit| limit.display(window),
        )
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Window {
    pub name: String,
    pub used: Reading,
    pub resets_at: Option<DateTime<Utc>>,
    pub read_at: Option<DateTime<Utc>>,
    /// Used and total AI credits when the window is counted in credits (Copilot).
    pub credits: Option<Credits>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Credits {
    pub cap: f64,
    pub used: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Reading {
    Exact(f32),
    Range(f32, f32),
    Estimate(f32),
    Limited,
    Unknown,
}

impl Reading {
    pub(crate) fn upper_used(self) -> Option<f32> {
        match self {
            Self::Range(_, high) => Some(high),
            _ => self.minimum_used(),
        }
    }

    pub(crate) fn minimum_used(self) -> Option<f32> {
        match self {
            Self::Exact(value) | Self::Estimate(value) | Self::Range(value, _) => Some(value),
            Self::Limited => Some(100.0),
            Self::Unknown => None,
        }
    }
}

impl fmt::Display for Reading {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exact(value) => write!(f, "{value:.0}%"),
            Self::Range(low, high) => write!(f, "~{}–{}% (estimate)", low.floor(), high.ceil()),
            Self::Estimate(value) => write!(f, "~{}% (estimate)", value.round()),
            Self::Limited => f.write_str("limited"),
            Self::Unknown => f.write_str("—"),
        }
    }
}

pub const GEMINI_HANDOFF_HINT: &str =
    "For text-only work, use gemini_handoff. Gemini chat has a separate quota.";

impl Window {
    pub fn gemini_chat_hint(&self, is_agy: bool) -> Option<&'static str> {
        (is_agy
            && self.name == "Weekly"
            && self.used.minimum_used().is_some_and(|used| used >= 95.0))
        .then_some(GEMINI_HANDOFF_HINT)
    }

    /// Compact age such as `2m ago` or `3h ago`; `None` when the reading has no time.
    pub fn short_age(&self, now: DateTime<Utc>) -> Option<String> {
        let seconds = (now - self.read_at?).num_seconds().max(0);
        Some(match seconds {
            0..=59 => format!("{seconds}s ago"),
            60..=3599 => format!("{}m ago", seconds / 60),
            3600..=86399 => format!("{}h ago", seconds / 3600),
            _ => format!("{}d ago", seconds / 86400),
        })
    }

    /// Whether displays flag the reading as stale (older than `DISPLAY_STALE`).
    pub fn display_stale(&self, now: DateTime<Utc>) -> bool {
        self.read_at
            .is_some_and(|read_at| now - read_at > DISPLAY_STALE)
    }

    pub fn age(&self, now: DateTime<Utc>) -> String {
        self.read_at.map_or_else(
            || "age unknown".into(),
            |read_at| {
                let minutes = (now - read_at).num_minutes().max(0);
                format!("{}h {}m ago", minutes / 60, minutes % 60)
            },
        )
    }

    pub fn label(&self, agent: &str, now: DateTime<Utc>) -> String {
        if self.used == Reading::Limited
            && let Some(reset) = self.resets_at
        {
            // A monthly window ends days away: a clock time alone would be ambiguous.
            let format = if reset - now > chrono::Duration::days(1) {
                "%Y-%m-%d %H:%M"
            } else {
                "%H:%M"
            };
            let word = if agent == "codex" {
                "exhausted"
            } else {
                "limited"
            };
            return format!(
                "{word} until {}",
                reset.with_timezone(&Local).format(format)
            );
        }
        if let Some(credits) = self.credits {
            let reset = self.resets_at.map_or_else(String::new, |reset| {
                format!(", resets {}", reset.format("%Y-%m-%d %H:%M UTC"))
            });
            return format!(
                "{} ({:.1}/{:.0} credits{reset})",
                self.used, credits.used, credits.cap
            );
        }
        if agent == "agy"
            && let Some(read) = self.read_at
        {
            match self.used {
                Reading::Exact(used) => {
                    return format!(
                        "{:.0}% (read {})",
                        100.0 - used,
                        read.with_timezone(&Local).format("%H:%M")
                    );
                }
                Reading::Estimate(used) => {
                    let minutes = (now - read).num_minutes().max(0);
                    let age = if minutes >= 60 {
                        format!("{} h", minutes / 60)
                    } else {
                        format!("{minutes} min")
                    };
                    return format!("~{:.0}% (estimated, last read {age} ago)", 100.0 - used);
                }
                _ => {}
            }
        }
        self.used.to_string()
    }

    pub fn note(&self, agent: &str, now: DateTime<Utc>) -> Option<&'static str> {
        if let Some(hint) = self.gemini_chat_hint(agent == "agy") {
            return Some(hint);
        }
        (agent == "codex"
            && self.used == Reading::Exact(0.0)
            && self.resets_at.is_some_and(|reset| reset <= now))
        .then_some("window reset")
    }
}

impl fmt::Display for Window {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.used, self.age(Utc::now()))
    }
}

fn quota(agent: &str, windows: Vec<Window>, plan: Option<String>, error: Option<&str>) -> Quota {
    Quota {
        agent: agent.into(),
        windows,
        limits: Limits::default(),
        plan,
        error: error.map(str::to_owned),
    }
}

fn exact(value: Option<f64>) -> Reading {
    value.map_or(Reading::Unknown, |value| {
        Reading::Exact(value.clamp(0.0, 100.0) as f32)
    })
}

fn timestamp(value: &Value) -> Option<DateTime<Utc>> {
    if let Some(text) = value.as_str() {
        return DateTime::parse_from_rfc3339(text)
            .ok()
            .map(|time| time.to_utc());
    }
    let secs = value.as_f64()?;
    if !(0.0..253_402_214_400.0).contains(&secs) {
        return None;
    }
    DateTime::from_timestamp(secs as i64, (secs.fract() * 1e9) as u32)
}

fn events(path: &Path) -> impl Iterator<Item = Value> {
    File::open(path).into_iter().flat_map(file_events)
}

fn file_events(file: File) -> impl Iterator<Item = Value> {
    BufReader::new(file)
        .split(b'\n')
        .map_while(Result::ok)
        .filter_map(|line| serde_json::from_slice(&line).ok())
}

fn modified(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).ok()?.modified().ok()
}

fn children(path: &Path) -> impl Iterator<Item = (PathBuf, fs::FileType)> {
    fs::read_dir(path)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let entry = entry.ok()?;
            Some((entry.path(), entry.file_type().ok()?))
        })
}

pub(crate) fn rollouts(root: &Path, files: &mut Vec<(SystemTime, PathBuf)>) {
    for (path, kind) in children(root) {
        if kind.is_dir() {
            rollouts(&path, files);
        } else if kind.is_file()
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("rollout-") && name.ends_with(".jsonl"))
            && let Some(time) = modified(&path)
        {
            files.push((time, path));
        }
    }
}

fn last_rates(event: &Value) -> Option<&Value> {
    match event {
        Value::Object(fields) => fields
            .values()
            .rev()
            .find_map(last_rates)
            .or_else(|| fields.get("rate_limits").filter(|rates| rates.is_object())),
        Value::Array(items) => items.iter().rev().find_map(last_rates),
        _ => None,
    }
}

/// The config directory of an account: the selected one, or the primary login's (the CLI's own
/// default under `HOME`) when none is selected. Never the environment's `CLAUDE_CONFIG_DIR` or
/// `CODEX_HOME`: those belong to whichever session started roomia, which may be another account.
pub fn account_dir(adapter: &str, selected: Option<&Path>) -> Option<PathBuf> {
    selected
        .map(Path::to_owned)
        .or_else(|| primary_dir(adapter))
        .map(|path| path.canonicalize().unwrap_or(path))
}

/// The primary account's config directory: `~/.claude` or `~/.codex`, unless the user moved their
/// main login and says so with `ROOMIA_PRIMARY_CLAUDE_DIR` or `ROOMIA_PRIMARY_CODEX_DIR`.
pub fn primary_dir(adapter: &str) -> Option<PathBuf> {
    let path = primary_override(adapter).or_else(|| default_dir(adapter))?;
    Some(path.canonicalize().unwrap_or(path))
}

/// The CLI's own default config directory, used when its variable is unset.
pub fn default_dir(adapter: &str) -> Option<PathBuf> {
    let default = match adapter {
        "codex" => ".codex",
        "claude" => ".claude",
        _ => return None,
    };
    Some(PathBuf::from(env::var_os("HOME")?).join(default))
}

/// The main login's directory when the user moved it (`ROOMIA_PRIMARY_CLAUDE_DIR`,
/// `ROOMIA_PRIMARY_CODEX_DIR`); `None` means the CLI's default.
pub fn primary_override(adapter: &str) -> Option<PathBuf> {
    let variable = match adapter {
        "codex" => "ROOMIA_PRIMARY_CODEX_DIR",
        "claude" => "ROOMIA_PRIMARY_CLAUDE_DIR",
        _ => return None,
    };
    env::var_os(variable)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
}

/// The variable a CLI reads its config directory from.
pub fn dir_variable(adapter: &str) -> Option<&'static str> {
    match adapter {
        "codex" => Some("CODEX_HOME"),
        "claude" => Some("CLAUDE_CONFIG_DIR"),
        _ => None,
    }
}

/// The config directory of the session that started this process (the leader's, for MCP and the
/// status line): its `CLAUDE_CONFIG_DIR` or `CODEX_HOME`, else the primary's.
pub fn session_dir(adapter: &str) -> Option<PathBuf> {
    env::var_os(dir_variable(adapter)?)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .map(|path| path.canonicalize().unwrap_or(path))
        .or_else(|| primary_dir(adapter))
}

pub fn read_codex_account(home: &Path, dir: Option<&Path>, now: DateTime<Utc>) -> Quota {
    let sessions = dir.map_or_else(|| codex_sessions(home), |dir| dir.join("sessions"));
    read_codex_in(&sessions, &account_cache_dir(home, dir, "codex"), now)
}

pub(crate) fn read_codex_in(sessions: &Path, cache: &Path, now: DateTime<Utc>) -> Quota {
    let from_sessions = read_codex_sessions(sessions, now);
    let newest = from_sessions
        .windows
        .iter()
        .filter_map(|window| window.read_at)
        .max();
    // A reading from the app-server wins when it is newer than the last session event.
    match read_codex_cache(cache) {
        Some((rates, read_at)) if newest.is_none_or(|seen| read_at >= seen) => {
            let windows = codex_windows(&rates, Some(read_at), now);
            if windows.is_empty() {
                return from_sessions;
            }
            let plan = rates["plan_type"].as_str().map(str::to_owned);
            quota("codex", windows, plan, None)
        }
        _ => from_sessions,
    }
}

const CODEX_CACHE: &str = "codex-rate.json";

fn read_codex_cache(cache: &Path) -> Option<(Value, DateTime<Utc>)> {
    let event: Value = serde_json::from_slice(&fs::read(cache.join(CODEX_CACHE)).ok()?).ok()?;
    let read_at = timestamp(&event["read_at"])?;
    event["rate_limits"]
        .is_object()
        .then(|| (event["rate_limits"].clone(), read_at))
}

/// Save the app-server's reading of an account (`dir` is its `CODEX_HOME`; `None` is the primary).
/// `rates` has the session-file shape: `primary` and `secondary` with `used_percent` and
/// `resets_at`, plus `plan_type`.
pub fn cache_codex_rates(
    home: &Path,
    dir: Option<&Path>,
    rates: &Value,
    now: DateTime<Utc>,
) -> Result<()> {
    write_codex_cache(&account_cache_dir(home, dir, "codex"), rates, now)
}

pub(crate) fn write_codex_cache(cache: &Path, rates: &Value, now: DateTime<Utc>) -> Result<()> {
    fs::create_dir_all(cache)?;
    let bytes = serde_json::to_vec(&json!({"read_at": now, "rate_limits": rates}))?;
    crate::room::atomic_write(&cache.join(CODEX_CACHE), &bytes)
}

/// The primary Codex account's sessions.
pub(crate) fn codex_sessions(home: &Path) -> PathBuf {
    primary_override("codex")
        .unwrap_or_else(|| home.join(".codex"))
        .join("sessions")
}

pub fn read_codex(home: &Path, now: DateTime<Utc>) -> Quota {
    read_codex_account(home, None, now)
}

const ROLLOUT_TAIL_BYTES: u64 = 64 * 1024;

fn last_rollout_rates(path: &Path) -> Option<(Value, Option<DateTime<Utc>>)> {
    let rates = |event: Value| Some((last_rates(&event)?.clone(), timestamp(&event["timestamp"])));
    let mut file = File::open(path).ok()?;
    if let Ok(metadata) = file.metadata()
        && metadata.len() > ROLLOUT_TAIL_BYTES
        && file
            .seek(SeekFrom::Start(metadata.len() - ROLLOUT_TAIL_BYTES))
            .is_ok()
    {
        let mut tail = Vec::new();
        if (&mut file)
            .take(ROLLOUT_TAIL_BYTES)
            .read_to_end(&mut tail)
            .is_ok()
        {
            let mut lines = tail.split(|&byte| byte == b'\n');
            // The first line can start in the middle of a record.
            lines.next();
            if let Some(found) = lines
                .rev()
                .find_map(|line| serde_json::from_slice(line).ok().and_then(rates))
            {
                return Some(found);
            }
        }
        // Older readings and records longer than the tail need the full scan.
        file.rewind().ok()?;
    }
    file_events(file).filter_map(rates).last()
}

pub(crate) fn read_codex_sessions(sessions: &Path, now: DateTime<Utc>) -> Quota {
    let mut files = Vec::new();
    rollouts(sessions, &mut files);
    files.sort_unstable_by(|a, b| b.cmp(a));
    for (_, path) in files {
        let Some((rates, read_at)) = last_rollout_rates(&path) else {
            continue;
        };

        let windows = codex_windows(&rates, read_at, now);
        let windows = if windows.is_empty() {
            exhausted_window(&rates, read_at, now).into_iter().collect()
        } else {
            windows
        };
        let error = windows
            .is_empty()
            .then_some("Rate-limit event has no windows");
        return quota(
            "codex",
            windows,
            rates["plan_type"].as_str().map(str::to_owned),
            error,
        );
    }
    quota("codex", vec![], None, Some("No rate-limit event found"))
}

fn codex_windows(rates: &Value, read_at: Option<DateTime<Utc>>, now: DateTime<Utc>) -> Vec<Window> {
    [("primary", "5 h"), ("secondary", "Weekly")]
        .into_iter()
        .filter(|(key, _)| rates[*key].is_object())
        .map(|(key, name)| {
            let resets_at = timestamp(&rates[key]["resets_at"]);
            let used = if resets_at.is_some_and(|reset| reset <= now) {
                Reading::Exact(0.0)
            } else {
                exact(rates[key]["used_percent"].as_f64())
            };
            Window {
                name: name.into(),
                used,
                resets_at,
                read_at,
                credits: None,
            }
        })
        .collect()
}

/// A rate-limit event with no window objects means the 5 h limit ran out: the reset comes as
/// `resets_at` or `resets_in_seconds` on the event itself.
fn exhausted_window(
    rates: &Value,
    read_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Option<Window> {
    let resets_at = timestamp(&rates["resets_at"]).or_else(|| {
        let seconds = rates["resets_in_seconds"].as_f64()?;
        Some(read_at? + chrono::Duration::seconds(seconds as i64))
    })?;
    (resets_at > now).then_some(Window {
        name: "5 h".into(),
        used: Reading::Limited,
        resets_at: Some(resets_at),
        read_at,
        credits: None,
    })
}

pub(crate) fn claude_info(event: &Value) -> Option<&Value> {
    (event["type"] == "rate_limit_event" && event["rate_limit_info"].is_object())
        .then_some(&event["rate_limit_info"])
}

pub(crate) fn cache_dir(home: &Path) -> PathBuf {
    env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home.join(".cache"))
        .join("roomia")
}

pub(crate) fn claude_cache_dir(home: &Path, config_dir: Option<&Path>) -> PathBuf {
    account_cache_dir(home, config_dir, "claude")
}

fn account_cache_dir(home: &Path, config_dir: Option<&Path>, adapter: &str) -> PathBuf {
    let cache = cache_dir(home);
    let Some(selected) = config_dir.map(Path::to_owned) else {
        return cache;
    };
    let selected = selected.canonicalize().unwrap_or(selected);
    let default = home.join(format!(".{adapter}"));
    let primary = primary_override(adapter).unwrap_or(default);
    if selected == primary.canonicalize().unwrap_or(primary) {
        return cache;
    }
    cache
        .join("accounts")
        .join(crate::state::path_digest(&selected))
}

fn read_at(event: &Value) -> Option<DateTime<Utc>> {
    timestamp(&event["read_at"]).or_else(|| timestamp(&event["written_at"]))
}

fn latest_in(
    path: &Path,
    valid: impl Fn(&Value) -> bool,
) -> Option<(Value, Option<DateTime<Utc>>)> {
    let fallback = modified(path).map(Into::into);
    events(path)
        .filter(valid)
        .map(|event| {
            let time = read_at(&event);
            (event, time)
        })
        .max_by_key(|(_, time)| *time)
        .map(|(event, time)| (event, time.or(fallback)))
}

pub(crate) fn write_claude_cache(cache: &Path, event: &Value) -> Result<()> {
    fs::create_dir_all(cache)?;
    let lock = File::open(cache)?;
    lock.lock()?;
    let _guard = crate::state::UnlockOnDrop(lock);
    let path = cache.join(CLAUDE_CACHE);
    let mut windows = claude_windows(&path);
    merge_claude(&mut windows, event);
    save_claude_windows(&path, &windows)
}

const CLAUDE_WINDOWS: [(&str, &str); 2] = [("five_hour", "5 h"), ("seven_day", "Weekly")];

#[derive(Clone)]
struct ClaudeWindow {
    data: Value,
    observed: Option<DateTime<Utc>>,
}

fn claude_windows(path: &Path) -> [Option<ClaudeWindow>; 2] {
    let mut windows = [None, None];
    for event in events(path) {
        merge_claude(&mut windows, &event);
    }
    let fallback = modified(path).map(Into::into);
    for window in windows.iter_mut().flatten() {
        window.observed = window.observed.or(fallback);
    }
    windows
}

fn merge_claude(windows: &mut [Option<ClaudeWindow>; 2], event: &Value) {
    let Some(info) = claude_info(event) else {
        return;
    };
    let observed = read_at(event);
    for ((key, _), window) in CLAUDE_WINDOWS.into_iter().zip(windows) {
        let unified = &info["unifiedWindows"][key];
        let data = if unified.is_object() {
            unified
        } else if info["rateLimitType"] == key {
            info
        } else {
            continue;
        };
        if window.as_ref().is_none_or(|old| old.observed <= observed) {
            *window = Some(ClaudeWindow {
                data: data.clone(),
                observed,
            });
        }
    }
}

fn save_claude_windows(path: &Path, windows: &[Option<ClaudeWindow>; 2]) -> Result<()> {
    let mut bytes = Vec::new();
    for ((key, _), window) in CLAUDE_WINDOWS.into_iter().zip(windows) {
        if let Some(window) = window {
            let mut data = window.data.clone();
            data["rateLimitType"] = key.into();
            if let Some(data) = data.as_object_mut() {
                data.remove("unifiedWindows");
            }
            serde_json::to_writer(
                &mut bytes,
                &json!({
                    "type": "rate_limit_event", "written_at": window.observed, "rate_limit_info": data
                }),
            )?;
            bytes.push(b'\n');
        }
    }
    crate::room::atomic_write(path, &bytes)
}

/// Save a status line reading for the account whose config directory is `dir` (the primary's
/// when `None`).
pub fn cache_claude_status(
    home: &Path,
    dir: Option<&Path>,
    limits: &Value,
    now: DateTime<Utc>,
) -> Result<()> {
    cache_claude_status_in(&claude_cache_dir(home, dir), limits, now)
}

fn cache_claude_status_in(cache: &Path, limits: &Value, now: DateTime<Utc>) -> Result<()> {
    let readings = CLAUDE_WINDOWS.map(|(key, _)| {
        let usage = limits[key]["used_percentage"]
            .as_f64()
            .filter(|value| (0.0..=100.0).contains(value))
            .map(|value| value / 100.0);
        let reset = timestamp(&limits[key]["resets_at"]);
        (usage, reset)
    });
    if readings
        .iter()
        .all(|&(usage, reset)| usage.is_none() && reset.is_none())
    {
        return Ok(());
    }

    fs::create_dir_all(cache)?;
    let lock = File::open(cache)?;
    // A status line can wait for the next refresh if another process owns the cache.
    if let Err(error) = lock.try_lock() {
        return match error {
            std::fs::TryLockError::WouldBlock => Ok(()),
            _ => Err(error.into()),
        };
    }
    let _guard = crate::state::UnlockOnDrop(lock);
    let path = cache.join(CLAUDE_CACHE);
    let mut windows = claude_windows(&path);
    let mut changed = false;
    for (window, (usage, reset)) in windows.iter_mut().zip(readings) {
        if usage.is_none() && reset.is_none() {
            continue;
        }
        if window.as_ref().is_some_and(|old| {
            old.observed.is_some_and(|observed| {
                let age = now - observed;
                age < chrono::TimeDelta::zero()
                    || (age < chrono::TimeDelta::seconds(60)
                        && old.data["utilization"].as_f64() == usage
                        && timestamp(&old.data["resetsAt"]) == reset)
            })
        }) {
            continue;
        }
        *window = Some(ClaudeWindow {
            data: json!({"utilization": usage, "resetsAt": reset}),
            observed: Some(now),
        });
        changed = true;
    }
    if changed {
        save_claude_windows(&path, &windows)?;
    }
    Ok(())
}

pub fn read_claude(home: &Path, room: &Path, now: DateTime<Utc>) -> Quota {
    read_claude_account(home, room, None, now)
}

pub(crate) fn read_claude_cached(cache: &Path, room: &Path, now: DateTime<Utc>) -> Quota {
    read_claude_windows(cache, Some(room), now)
}

pub fn read_claude_account(
    home: &Path,
    room: &Path,
    dir: Option<&Path>,
    now: DateTime<Utc>,
) -> Quota {
    let cache = claude_cache_dir(home, dir);
    if cache == cache_dir(home) {
        read_claude_cached(&cache, room, now)
    } else {
        read_claude_windows(&cache, None, now)
    }
}

/// The account's saved status line and event readings only, without any room's legacy cache.
pub fn read_claude_saved(home: &Path, dir: Option<&Path>, now: DateTime<Utc>) -> Quota {
    read_claude_windows(&claude_cache_dir(home, dir), None, now)
}

fn read_claude_windows(cache: &Path, room: Option<&Path>, now: DateTime<Utc>) -> Quota {
    let room = room
        .map(|room| claude_windows(&room.join(CLAUDE_CACHE)))
        .unwrap_or_default();
    let cache = claude_windows(&cache.join(CLAUDE_CACHE));
    let windows: Vec<_> = CLAUDE_WINDOWS
        .into_iter()
        .zip(room.into_iter().zip(cache))
        .filter_map(|((_, name), (room, cache))| {
            let window = room
                .into_iter()
                .chain(cache)
                .max_by_key(|window| window.observed)?;
            let resets_at = timestamp(&window.data["resetsAt"]);
            let used = if resets_at.is_some_and(|reset| reset <= now) {
                Reading::Exact(0.0)
            } else {
                exact(
                    window.data["utilization"]
                        .as_f64()
                        .map(|value| value * 100.0),
                )
            };
            Some(Window {
                name: name.into(),
                used,
                resets_at,
                read_at: window.observed,
                credits: None,
            })
        })
        .collect();
    let error = windows
        .is_empty()
        .then_some("No Claude rate-limit windows found");
    quota("claude", windows, None, error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;
    use serde_json::json;

    fn time(text: &str) -> DateTime<Utc> {
        text.parse().unwrap()
    }

    fn fixture(root: &Path, name: &str, lines: &[Value]) -> Result<()> {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap())?;
        let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
        fs::write(path, text)?;
        Ok(())
    }

    fn five_hour(used: Reading, read_ago: i64, reset_in: i64, share: Option<u8>) -> Quota {
        let now = time("2026-12-02T12:00:00Z");
        let window = Window {
            name: "5 h".into(),
            used,
            resets_at: Some(now + chrono::TimeDelta::minutes(reset_in)),
            read_at: Some(now - chrono::TimeDelta::minutes(read_ago)),
            credits: None,
        };
        let mut quota = quota("claude3", vec![window], None, None);
        if let Some(percent) = share {
            quota.limits.windows = vec![(
                limits::Period::FiveHour,
                Limit::routing(
                    Path::new("/r"),
                    "claude3",
                    limits::Period::FiveHour,
                    percent,
                ),
            )];
        }
        quota
    }

    #[test]
    fn gemini_hint_only_for_agy_with_a_nearly_spent_weekly_window() {
        let window = |name: &str, used: f32| Window {
            name: name.into(),
            used: Reading::Exact(used),
            resets_at: None,
            read_at: None,
            credits: None,
        };
        let now = time("2026-12-02T12:00:00Z");
        assert_eq!(
            window("Weekly", 96.0).gemini_chat_hint(true),
            Some(GEMINI_HANDOFF_HINT)
        );
        assert_eq!(
            window("Weekly", 96.0).note("agy", now),
            Some(GEMINI_HANDOFF_HINT)
        );
        assert_eq!(window("Weekly", 94.0).gemini_chat_hint(true), None);
        assert_eq!(window("5 h", 99.0).gemini_chat_hint(true), None);
        assert_eq!(window("Weekly", 99.0).gemini_chat_hint(false), None);
    }

    #[test]
    fn a_limited_window_is_refused_before_dispatch() {
        let error = five_hour(Reading::Limited, 1, 60, None)
            .check_limited()
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("claude3 5 h quota is limited until"),
            "{error}"
        );
    }

    #[test]
    fn a_passed_quota_share_says_it_is_already_reached() {
        let now = time("2026-12-02T12:00:00Z");
        let passed = five_hour(Reading::Exact(101.0), 5, 200, Some(80));
        let warnings = passed.call_warnings(Some(1.0), None, now);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("80% quota share is already reached"),
            "{warnings:?}"
        );
        assert!(!warnings[0].contains("one minute"), "{warnings:?}");
    }

    #[test]
    fn warns_when_the_estimate_does_not_fit_the_five_hour_share_or_the_reading_is_old() {
        let now = time("2026-12-02T12:00:00Z");
        // 72% used of an 80% share leaves 8%; 45 minutes needs about 45%.
        let full = five_hour(Reading::Exact(72.0), 5, 200, Some(80));
        let warnings = full.call_warnings(Some(45.0), None, now);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("about 45%")
                && warnings[0].contains("8% is left below the 80% cap")
        );
        assert!(full.call_warnings(Some(5.0), None, now).is_empty());
        assert!(full.call_warnings(None, None, now).is_empty());
        // Only the minutes before the reset count.
        let resets_soon = five_hour(Reading::Exact(72.0), 5, 4, Some(80));
        assert!(resets_soon.call_warnings(Some(45.0), None, now).is_empty());
        // Without a share the whole window counts.
        let plain = five_hour(Reading::Exact(40.0), 5, 200, None);
        assert!(plain.call_warnings(Some(45.0), None, now).is_empty());
        let warnings = plain.call_warnings(Some(90.0), None, now);
        assert!(warnings[0].contains("only 60% is left"), "{warnings:?}");
        // A reading from 2h 30m ago is flagged, even without an estimate.
        let old = five_hour(Reading::Exact(10.0), 150, 100, None);
        let warnings = old.call_warnings(None, None, now);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("2h 30m old"), "{warnings:?}");
        // Not when the window has reset since, or nothing was ever read.
        assert!(
            five_hour(Reading::Exact(10.0), 400, -10, None)
                .call_warnings(None, None, now)
                .is_empty()
        );
        assert!(
            five_hour(Reading::Unknown, 150, 100, None)
                .call_warnings(Some(500.0), None, now)
                .is_empty()
        );
    }

    #[test]
    fn a_measured_overrun_blocks_only_when_the_share_is_tight() {
        use crate::action_cost::Prediction;
        let now = time("2026-12-02T12:00:00Z");
        let prediction = Some(Prediction {
            low: 4.0,
            high: 16.0,
        });
        let tight = five_hour(Reading::Exact(84.0), 5, 200, Some(90));
        let error = tight
            .check_prediction(prediction, now)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("4.0–16.0 points") && error.contains("6.0 points left"),
            "{error}"
        );
        assert_eq!(tight.call_warnings(Some(1.0), prediction, now), [error]);
        let roomy = five_hour(Reading::Exact(75.0), 5, 200, Some(90));
        assert!(roomy.check_prediction(prediction, now).is_ok());
        assert_eq!(roomy.call_warnings(None, prediction, now).len(), 1);
        let at_reset = five_hour(Reading::Exact(84.0), 5, 0, Some(90));
        let uncapped = five_hour(Reading::Exact(94.0), 5, 200, Some(100));
        assert!(at_reset.check_prediction(prediction, now).is_ok());
        assert!(uncapped.check_prediction(prediction, now).is_ok());
        assert!(
            tight
                .check_prediction(
                    Some(Prediction {
                        low: 4.0,
                        high: 6.0
                    }),
                    now
                )
                .is_ok()
        );
        assert!(tight.check_prediction(None, now).is_ok());
    }

    #[test]
    fn codex_reads_last_rates_and_applies_reset() -> Result<()> {
        let home = tempfile::tempdir()?;
        fixture(
            home.path(),
            ".codex/sessions/2026/12/01/rollout-test.jsonl",
            &[
                json!({"rate_limits":{"primary":{"used_percent":2}}}),
                json!({"timestamp":"2026-12-01T03:48:00Z","payload":{"rate_limits":{
                    "primary":{"used_percent":42,"resets_at": "2026-12-01T06:00:00Z"},
                    "secondary":{"used_percent":81,"resets_at": "2026-12-07T06:00:00Z"},
                    "plan_type":"fixture"
                }}}),
            ],
        )?;
        let now = time("2026-12-01T07:00:00Z");
        let quota = read_codex_in(
            &home.path().join(".codex/sessions"),
            &home.path().join("cache"),
            now,
        );
        assert_eq!(quota.plan.as_deref(), Some("fixture"));
        assert_eq!(quota.windows[0].used, Reading::Exact(0.0));
        assert_eq!(quota.windows[0].note("codex", now), Some("window reset"));
        assert_eq!(quota.windows[1].used.to_string(), "81%");
        assert_eq!(quota.windows[1].age(now), "3h 12m ago");
        Ok(())
    }

    #[test]
    fn codex_without_windows_is_exhausted_until_reset() -> Result<()> {
        let home = tempfile::tempdir()?;
        fixture(
            home.path(),
            ".codex/sessions/2026/12/01/rollout-test.jsonl",
            &[
                json!({"timestamp":"2026-12-01T17:34:00Z","payload":{"rate_limits":{
                    "primary":null,"secondary":null,"resets_in_seconds":4680
                }}}),
            ],
        )?;
        let now = time("2026-12-01T17:40:00Z");
        let quota = read_codex_in(
            &home.path().join(".codex/sessions"),
            &home.path().join("cache"),
            now,
        );
        assert_eq!(quota.error, None);
        assert_eq!(quota.windows[0].used, Reading::Limited);
        assert_eq!(
            quota.windows[0].resets_at,
            Some(time("2026-12-01T18:52:00Z"))
        );
        assert!(
            quota.windows[0]
                .label("codex", now)
                .starts_with("exhausted until")
        );
        Ok(())
    }

    #[test]
    fn codex_rollout_tail_finds_recent_rates_and_falls_back_to_older_rates() -> Result<()> {
        use std::io::Write;

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rollout-test.jsonl");
        let event = |used| json!({"payload":{"rate_limits":{"primary":{"used_percent":used}}}});
        let notes = json!({"note": "x".repeat(ROLLOUT_TAIL_BYTES as usize + 1)});
        fs::write(&path, format!("{}\n{notes}\n", event(12)))?;
        let now = Utc::now();
        let used = || read_codex_sessions(dir.path(), now).windows[0].used;
        assert_eq!(used(), Reading::Exact(12.0));

        let mut file = fs::OpenOptions::new().append(true).open(&path)?;
        writeln!(file, "{}", event(34))?;
        writeln!(file, "{{invalid json")?;
        write!(file, "{}", event(56))?;
        assert_eq!(used(), Reading::Exact(56.0));
        Ok(())
    }

    #[test]
    fn status_cache_preserves_separate_windows_and_refreshes_after_a_minute() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cache = dir.path().join("cache");
        let room = dir.path().join("room");
        let now = time("2026-12-01T07:00:00Z");
        let five = time("2026-12-01T09:00:00Z");
        let seven = time("2026-12-04T09:00:00Z");
        let limits = json!({
            "five_hour": {"used_percentage": 42, "resets_at": five.timestamp()},
            "seven_day": {"used_percentage": 81, "resets_at": seven},
        });
        cache_claude_status_in(&cache, &limits, now)?;
        let initial = fs::read(cache.join(CLAUDE_CACHE))?;
        let within = now + chrono::TimeDelta::seconds(59);
        cache_claude_status_in(&cache, &limits, within)?;
        assert_eq!(fs::read(cache.join(CLAUDE_CACHE))?, initial);
        let minute = now + chrono::TimeDelta::seconds(60);
        cache_claude_status_in(&cache, &json!({"five_hour":limits["five_hour"]}), minute)?;
        let quota = read_claude_cached(&cache, &room, minute);
        assert_eq!(quota.windows[0].resets_at, Some(five));
        assert_eq!(quota.windows[0].read_at, Some(minute));
        assert_eq!(quota.windows[1].resets_at, Some(seven));
        assert_eq!(quota.windows[1].read_at, Some(now));

        write_claude_cache(
            &cache,
            &json!({
                "type":"rate_limit_event", "read_at":minute,
                "rate_limit_info":{"rateLimitType":"five_hour","utilization":0.43}
            }),
        )?;
        let quota = read_claude_cached(&cache, &room, minute);
        assert_eq!(quota.windows[0].used, Reading::Exact(43.0));
        assert_eq!(quota.windows[1].used, Reading::Exact(81.0));
        Ok(())
    }

    #[test]
    fn claude_reads_latest_cached_event() -> Result<()> {
        let root = tempfile::tempdir()?;
        fixture(
            root.path(),
            CLAUDE_CACHE,
            &[
                json!({"type":"rate_limit_event","rate_limit_info":{"rateLimitType":"five_hour","utilization":0.12}}),
                json!({"type":"rate_limit_event","written_at":"2026-12-01T03:48:00Z",
                "rate_limit_info":{"rateLimitType":"five_hour","utilization":0.42,
                "unifiedWindows":{"seven_day":{"utilization":0.81,"resetsAt":1796515200}}}}),
                json!({"type":"result"}),
            ],
        )?;
        let quota = read_claude_cached(
            &root.path().join("cache"),
            root.path(),
            time("2026-12-01T07:00:00Z"),
        );
        assert_eq!(quota.windows[0].used, Reading::Exact(42.0));
        assert_eq!(quota.windows[1].used, Reading::Exact(81.0));
        assert_eq!(quota.windows[1].read_at, Some(time("2026-12-01T03:48:00Z")));
        assert_eq!(
            quota.windows[1].resets_at,
            DateTime::from_timestamp_secs(1796515200)
        );
        Ok(())
    }

    #[test]
    fn migration_compares_shared_and_legacy_observation_times() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = dir.path().join("room");
        let cache = dir.path().join("cache");
        let now = time("2026-12-02T07:00:00Z");
        let older = time("2026-12-02T05:00:00Z");
        let newer = time("2026-12-02T06:00:00Z");
        fixture(
            &room,
            CLAUDE_CACHE,
            &[json!({
                "type": "rate_limit_event", "written_at": newer,
                "rate_limit_info": {"rateLimitType": "five_hour", "utilization": 0.35}
            })],
        )?;
        let claude = |read_at| {
            json!({
                "type": "rate_limit_event", "read_at": read_at,
                "rate_limit_info": {"rateLimitType": "five_hour", "utilization": 0.60}
            })
        };
        write_claude_cache(&cache, &claude(older))?;
        assert_eq!(
            read_claude_cached(&cache, &room, now).windows[0].used,
            Reading::Exact(35.0)
        );
        write_claude_cache(&cache, &claude(now))?;
        write_claude_cache(&cache, &claude(older))?;
        for room in [&room, &dir.path().join("other")] {
            let quota = read_claude_cached(&cache, room, now);
            assert_eq!(quota.windows[0].used, Reading::Exact(60.0));
            assert_eq!(quota.windows[0].read_at, Some(now));
        }

        Ok(())
    }
}
