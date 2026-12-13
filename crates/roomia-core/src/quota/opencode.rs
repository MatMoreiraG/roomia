use std::{
    env,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use anyhow::Result;
use chrono::{DateTime, Local, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Quota, Reading, Window, cache_dir, quota};
use crate::{
    adapter::{Config, capture},
    state::{edit_json, read_json},
};

const CACHE: &str = "opencode-quota.json";
const SAMPLES: usize = 5;

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct Cache {
    limited_until: Option<DateTime<Utc>>,
    estimate_for_ms: Option<i64>,
    hit_at: Option<DateTime<Utc>>,
    stats_since: Option<NaiveDate>,
    tokens_at_hit: Option<u64>,
    allowances: Vec<u64>,
    allowance_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    usage: Option<Usage>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
struct Usage {
    tokens: u64,
    read_at: DateTime<Utc>,
}

fn path(config: &Config) -> PathBuf {
    let cache = cache_dir(&config.home);
    config.config_dir.as_ref().map_or_else(
        || cache.join(CACHE),
        |dir| {
            cache
                .join("accounts")
                .join(crate::state::path_digest(dir))
                .join(CACHE)
        },
    )
}

/// When the free credits come back, if a limit is in force. An unreadable cache is an error, not
/// "not limited": the call is refused until the cache can be read, like `free_allowance` reports.
pub(crate) fn opencode_limited(
    config: &Config,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<DateTime<Utc>>> {
    limited_in(&path(config), now)
}

fn limited_in(path: &Path, now: DateTime<Utc>) -> anyhow::Result<Option<DateTime<Utc>>> {
    match allowance_in(path, now) {
        FreeAllowance::Open => Ok(None),
        FreeAllowance::Until(until) => Ok(Some(until)),
        FreeAllowance::Unreadable(reason) => {
            anyhow::bail!("{reason} ({}); fix or remove it", path.display())
        }
    }
}

/// What the free plan allows right now. The provider gives no number, so only the time it said
/// the credits come back (`limited_until`) counts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FreeAllowance {
    Open,
    /// The limit was hit and the free credits return at this time.
    Until(DateTime<Utc>),
    /// The quota cache could not be read.
    Unreadable(String),
}

pub fn free_allowance(config: &Config, now: DateTime<Utc>) -> FreeAllowance {
    allowance_in(&path(config), now)
}

fn allowance_in(path: &Path, now: DateTime<Utc>) -> FreeAllowance {
    match read_json::<Cache>(path) {
        Ok(cache) => cache
            .limited_until
            .filter(|until| *until > now)
            .map_or(FreeAllowance::Open, FreeAllowance::Until),
        Err(error) => {
            FreeAllowance::Unreadable(format!("OpenCode quota cache unreadable: {error:#}"))
        }
    }
}

pub fn read_opencode(config: &Config, now: DateTime<Utc>) -> Quota {
    read_live(&path(config), now, |since| stats(config, since, now))
}

const STATS_UNAVAILABLE: &str = "OpenCode stats unavailable or changed";

fn read_live(
    path: &Path,
    now: DateTime<Utc>,
    stats: impl FnOnce(NaiveDate) -> Option<u64>,
) -> Quota {
    let cache: Cache = read_json(path).unwrap_or_default();
    let hit_at = cache.hit_at;
    build(cache, now, |since| {
        let tokens = stats(since).ok_or(STATS_UNAVAILABLE)?;
        let usage = Usage {
            tokens,
            read_at: now,
        };
        let _ = edit_json(path, |cache: &mut Cache| {
            if cache.hit_at == hit_at
                && cache.stats_since == Some(since)
                && cache.usage.is_none_or(|previous| previous.read_at <= now)
            {
                cache.usage = Some(usage);
            }
            Ok(())
        });
        Ok(usage)
    })
}

/// Use the last successful stats refresh for the current allowance window.
pub fn read_opencode_cached(config: &Config, now: DateTime<Utc>) -> Quota {
    read_cached(&path(config), now)
}

fn read_cached(path: &Path, now: DateTime<Utc>) -> Quota {
    let cache: Cache = read_json(path).unwrap_or_default();
    let usage = cache.usage;
    build(cache, now, |_| {
        usage.ok_or("OpenCode usage is not read in read-only mode")
    })
}

fn build(
    cache: Cache,
    now: DateTime<Utc>,
    usage: impl FnOnce(NaiveDate) -> Result<Usage, &'static str>,
) -> Quota {
    let mut window = Window {
        name: "Free".into(),
        used: Reading::Unknown,
        resets_at: cache.limited_until.filter(|until| *until > now),
        read_at: cache.hit_at,
        credits: None,
    };
    let mut error = None;
    if window.resets_at.is_some() {
        window.used = Reading::Limited;
    } else if !cache.allowances.is_empty()
        && (cache.allowance_at.is_none() || cache.allowance_at != cache.hit_at)
    {
        error =
            Some("OpenCode free allowance unknown: no sample verified for the latest limit hit");
    } else if cache
        .estimate_for_ms
        .zip(cache.limited_until)
        .is_some_and(|(ms, reset)| ms > 0 && (now - reset).num_milliseconds() >= ms)
    {
        error = Some("OpenCode free allowance window may have reset");
    } else if let (Some(since), Some(baseline), Some(allowance)) = (
        cache.stats_since,
        cache.tokens_at_hit,
        median(cache.allowances),
    ) {
        match usage(since).and_then(|usage| {
            let used = usage
                .tokens
                .checked_sub(baseline)
                .ok_or(STATS_UNAVAILABLE)?;
            Ok((used, usage.read_at))
        }) {
            Ok((used, read_at)) => {
                window.used =
                    Reading::Estimate((100.0 * used as f64 / allowance).min(100.0) as f32);
                window.read_at = Some(read_at);
            }
            Err(reason) => error = Some(reason),
        }
    } else {
        error = Some("No learned OpenCode free allowance");
    }
    quota("opencode", vec![window], Some("free".into()), error)
}

pub(crate) struct LimitSample {
    hit_at: DateTime<Utc>,
    since: NaiveDate,
    first: bool,
}

pub(crate) fn record_opencode_limit(
    config: &Config,
    hit_at: DateTime<Utc>,
    until: Option<DateTime<Utc>>,
) -> Result<Option<LimitSample>> {
    record_limit(&path(config), hit_at, until)
}

fn record_limit(
    path: &Path,
    hit_at: DateTime<Utc>,
    until: Option<DateTime<Utc>>,
) -> Result<Option<LimitSample>> {
    edit_json(path, |cache: &mut Cache| {
        if cache.hit_at.is_some_and(|previous| previous >= hit_at)
            || cache
                .limited_until
                .is_some_and(|previous| previous > hit_at)
        {
            return Ok(None);
        }
        // A prediction must expire so an estimated limit cannot keep an agent out indefinitely.
        cache.estimate_for_ms = until.map(|until| {
            cache
                .limited_until
                .map_or(until - hit_at, |previous| until - previous)
                .num_milliseconds()
        });
        cache.limited_until = until;
        cache.hit_at = Some(hit_at);
        cache.usage = None;
        let first = cache.stats_since.is_none();
        Ok(Some(LimitSample {
            hit_at,
            since: *cache.stats_since.get_or_insert_with(|| day(hit_at)),
            first,
        }))
    })
}

impl LimitSample {
    pub(crate) fn collect(self, config: &Config) -> Result<()> {
        let reading = stats(config, self.since, self.hit_at);
        self.store_reading(&path(config), reading)
    }

    fn store_reading(self, path: &Path, reading: Option<u64>) -> Result<()> {
        edit_json(path, |cache: &mut Cache| {
            if cache.hit_at != Some(self.hit_at) {
                return Ok(());
            }
            if let Some(total) = reading {
                let baseline = cache.tokens_at_hit.or_else(|| self.first.then_some(0));
                if let Some(sample) = baseline
                    .and_then(|baseline| total.checked_sub(baseline))
                    .filter(|used| *used > 0)
                {
                    cache.allowances.push(sample);
                    cache.allowance_at = Some(self.hit_at);
                    if cache.allowances.len() > SAMPLES {
                        cache.allowances.remove(0);
                    }
                } else if baseline.is_some_and(|baseline| total < baseline) {
                    cache.allowances.clear();
                    cache.allowance_at = None;
                }
            }
            cache.tokens_at_hit = reading;
            Ok(())
        })
    }
}

fn median(mut allowances: Vec<u64>) -> Option<f64> {
    allowances.sort_unstable();
    let middle = allowances.len() / 2;
    let high = *allowances.get(middle)? as f64;
    if allowances.len().is_multiple_of(2) {
        Some((high + allowances[middle - 1] as f64) / 2.0)
    } else {
        Some(high)
    }
}

fn day(now: DateTime<Utc>) -> NaiveDate {
    now.with_timezone(&Local).date_naive()
}

fn stats(config: &Config, since: NaiveDate, now: DateTime<Utc>) -> Option<u64> {
    // Keep the start day fixed so differences cancel usage preceding each hit.
    let days = (day(now) - since).num_days().saturating_add(1).max(1);
    let cwd = env::temp_dir();
    let mut cmd = Command::new("opencode");
    cmd.current_dir(&cwd).env("PWD", &cwd).args([
        "stats",
        "--json",
        "--days",
        &days.to_string(),
        "--standalone",
    ]);
    config.env_args(&mut cmd, "opencode");
    let output = capture(cmd, Duration::from_secs(5)).ok()?;
    let data: Value = serde_json::from_slice(&output.stdout).ok()?;
    output
        .status
        .success()
        .then(|| stats_tokens(&data))
        .flatten()
}

fn stats_tokens(data: &Value) -> Option<u64> {
    let tokens = data.get("tokens").or_else(|| data.get("totalTokens"))?;
    Some(
        tokens["input"]
            .as_u64()?
            .saturating_add(tokens["output"].as_u64()?)
            .saturating_add(tokens["reasoning"].as_u64().unwrap_or_default()),
    )
}

/// Per provider files sit next to [`CACHE`]: `opencode-provider-NAME.json`.
const PROVIDER_PREFIX: &str = "opencode-provider-";
/// How long a provider stays unavailable when its limit error names no return time.
const PROVIDER_DEFAULT_WAIT: chrono::TimeDelta = chrono::TimeDelta::minutes(60);
const AUTH_TIMEOUT: Duration = Duration::from_secs(5);

/// Whether an OpenCode provider (the model name part before the first `/`) can be called.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderState {
    /// Nothing known against it: the default.
    Available,
    /// A call failed with a limit and the provider said, or roomia assumed, when it comes back.
    Until(DateTime<Utc>),
    /// A call failed with a limit and no return time is known.
    Unavailable,
}

/// One OpenCode provider's state and the tokens roomia spent on it since its last reset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderStatus {
    pub name: String,
    pub state: ProviderState,
    /// From the room's cost log: what roomia itself spent, not a balance.
    pub tokens: u64,
}

impl ProviderStatus {
    /// `N tokens today`, the line's usage part.
    pub fn tokens_text(&self) -> String {
        format!("{} tokens today", self.tokens)
    }

    /// Whether the provider can be called now, and the wording the quota displays use:
    /// `Available`, `Not available until 14:30` (`Sun 14:30` on another day) or `Not available`.
    pub fn availability(&self, now: DateTime<Utc>) -> (bool, String) {
        match self.state {
            ProviderState::Until(until) if until > now => {
                let local = until.with_timezone(&Local);
                let format = if local.date_naive() == now.with_timezone(&Local).date_naive() {
                    "%H:%M"
                } else {
                    "%a %H:%M"
                };
                (
                    false,
                    format!("Not available until {}", local.format(format)),
                )
            }
            ProviderState::Unavailable => (false, "Not available".to_owned()),
            ProviderState::Until(_) | ProviderState::Available => (true, "Available".to_owned()),
        }
    }
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
struct ProviderCache {
    limited_at: Option<DateTime<Utc>>,
    until: Option<DateTime<Utc>>,
    /// When a successful call last cleared a limit.
    cleared_at: Option<DateTime<Utc>>,
}

/// The provider of an OpenCode model id, or `None` for Zen (`opencode/...` or no prefix) and for
/// a prefix that is not a plain id.
pub fn model_provider(model: &str) -> Option<&str> {
    let (provider, _) = model.split_once('/')?;
    (!provider.is_empty()
        && provider != "opencode"
        && provider.len() <= 64
        && provider
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.'))
        && !provider.starts_with('.'))
    .then_some(provider)
}

fn cache_folder(config: &Config) -> PathBuf {
    path(config)
        .parent()
        .map_or_else(|| cache_dir(&config.home), Path::to_path_buf)
}

fn provider_path(folder: &Path, provider: &str) -> PathBuf {
    folder.join(format!("{PROVIDER_PREFIX}{provider}.json"))
}

/// A missing or corrupt file reads as available.
fn read_provider(path: &Path) -> ProviderCache {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn write_provider(path: &Path, cache: &ProviderCache) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    crate::room::atomic_write(path, &serde_json::to_vec_pretty(cache)?)
}

fn provider_state(cache: &ProviderCache, now: DateTime<Utc>) -> ProviderState {
    match (cache.limited_at, cache.until) {
        (Some(_), Some(until)) if until > now => ProviderState::Until(until),
        (Some(_), None) => ProviderState::Unavailable,
        _ => ProviderState::Available,
    }
}

/// Whether an error text reads like a provider limit: HTTP 429, a rate limit, a quota, or a
/// request to come back later.
pub(crate) fn limit_like(text: &str) -> bool {
    let lower = text.to_lowercase();
    let has_429 = lower.match_indices("429").any(|(at, _)| {
        let before = lower[..at].chars().next_back();
        let after = lower[at + 3..].chars().next();
        !before.is_some_and(|c| c.is_ascii_digit()) && !after.is_some_and(|c| c.is_ascii_digit())
    });
    has_429
        || [
            "rate limit",
            "rate-limit",
            "ratelimit",
            "quota",
            "too many requests",
            "try again in",
            "retry-after",
            "retry after",
        ]
        .iter()
        .any(|phrase| lower.contains(phrase))
}

/// Records how a call on `model` ended for its provider: a limit-like failure marks it
/// unavailable until the time the error names (or for an hour), a success clears it. Zen models
/// and other failures change nothing.
pub(crate) fn record_provider_outcome(
    config: &Config,
    model: Option<&str>,
    error: Option<&str>,
    now: DateTime<Utc>,
) -> Result<()> {
    record_outcome_in(&cache_folder(config), model, error, now)
}

fn record_outcome_in(
    folder: &Path,
    model: Option<&str>,
    error: Option<&str>,
    now: DateTime<Utc>,
) -> Result<()> {
    let Some(provider) = model.and_then(model_provider) else {
        return Ok(());
    };
    let path = provider_path(folder, provider);
    let exists = path.is_file();
    let mut cache = read_provider(&path);
    match error {
        Some(text) if limit_like(text) => {
            cache.limited_at = Some(now);
            cache.until = Some(return_time(text, now).unwrap_or(now + PROVIDER_DEFAULT_WAIT));
        }
        Some(_) if exists => return Ok(()),
        Some(_) => {}
        None if cache.limited_at.is_some() => {
            cache.limited_at = None;
            cache.until = None;
            cache.cleared_at = Some(now);
        }
        None if exists => return Ok(()),
        None => {}
    }
    write_provider(&path, &cache)
}

/// When a limit error says the provider comes back: `try again in 2m30s`, `in 45 seconds`,
/// `retry-after: N` (seconds), an ISO time, or `resets at HH:MM` (in `now`'s time zone, the next
/// such time). `None` when the text names no time, or names one in the past.
pub fn return_time<Tz: chrono::TimeZone>(text: &str, now: DateTime<Tz>) -> Option<DateTime<Utc>> {
    let lower = text.to_lowercase();
    let now_utc = now.to_utc();
    let ahead = |delta: chrono::TimeDelta| {
        (delta > chrono::TimeDelta::zero() && delta <= chrono::TimeDelta::days(31))
            .then(|| now_utc + delta)
    };
    // retry-after: N
    for key in ["retry-after", "retry after"] {
        for (at, _) in lower.match_indices(key) {
            let rest = lower[at + key.len()..].trim_start_matches([':', '=', ' ', '"']);
            if let Some(delta) = parse_duration(rest, true) {
                return ahead(delta);
            }
        }
    }
    // An ISO time anywhere.
    for word in text.split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '(' | ')' | '"'))
    {
        let word = word.trim_end_matches('.');
        if let Ok(time) = DateTime::parse_from_rfc3339(word) {
            let time = time.to_utc();
            return (time > now_utc).then_some(time);
        }
    }
    // resets at HH:MM
    for key in ["resets at", "reset at"] {
        for (at, _) in lower.match_indices(key) {
            if let Some(time) = clock_time(lower[at + key.len()..].trim_start(), &now) {
                return Some(time);
            }
        }
    }
    // try again in 2m30s / in 45 seconds
    for (at, _) in lower.match_indices("in ") {
        if lower[..at]
            .chars()
            .next_back()
            .is_some_and(char::is_alphanumeric)
        {
            continue;
        }
        if let Some(delta) = parse_duration(&lower[at + 3..], false) {
            return ahead(delta);
        }
    }
    None
}

/// `HH:MM` (optionally `:SS`) as the next such time after `now` in its time zone.
fn clock_time<Tz: chrono::TimeZone>(text: &str, now: &DateTime<Tz>) -> Option<DateTime<Utc>> {
    let end = text
        .find(|c: char| !(c.is_ascii_digit() || c == ':'))
        .unwrap_or(text.len());
    let mut parts = text[..end].split(':');
    let hour: u32 = parts.next()?.parse().ok()?;
    let minute: u32 = parts.next()?.parse().ok()?;
    let second: u32 = parts.next().map_or(Some(0), |s| s.parse().ok())?;
    let time = chrono::NaiveTime::from_hms_opt(hour, minute, second)?;
    let today = now.date_naive().and_time(time);
    let candidate = now.timezone().from_local_datetime(&today).earliest()?;
    let candidate = if candidate.to_utc() > now.to_utc() {
        candidate
    } else {
        let tomorrow = (now.date_naive() + chrono::Days::new(1)).and_time(time);
        now.timezone().from_local_datetime(&tomorrow).earliest()?
    };
    Some(candidate.to_utc())
}

/// A duration such as `2m30s`, `1h 5m`, `45 seconds` or `1.5s`. With `bare_seconds`, a lone
/// number counts as seconds (`retry-after: 30`).
fn parse_duration(text: &str, bare_seconds: bool) -> Option<chrono::TimeDelta> {
    let mut rest = text;
    let mut total_ms: f64 = 0.0;
    let mut parts = 0;
    loop {
        let trimmed = rest.trim_start();
        let digits = trimmed
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(trimmed.len());
        if digits == 0 {
            break;
        }
        let Ok(number) = trimmed[..digits].parse::<f64>() else {
            break;
        };
        let after = trimmed[digits..].trim_start();
        let unit_len = after
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(after.len());
        let unit = &after[..unit_len];
        let scale = match unit {
            "ms" | "millisecond" | "milliseconds" => 1.0,
            "s" | "sec" | "secs" | "second" | "seconds" => 1_000.0,
            "m" | "min" | "mins" | "minute" | "minutes" => 60_000.0,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3_600_000.0,
            "" if bare_seconds && parts == 0 => 1_000.0,
            _ => break,
        };
        total_ms += number * scale;
        parts += 1;
        let next = after[unit_len..]
            .trim_start()
            .trim_start_matches(',')
            .trim_start();
        rest = next.strip_prefix("and ").unwrap_or(next);
        if unit.is_empty() {
            break;
        }
    }
    (parts > 0 && total_ms.is_finite())
        .then(|| chrono::TimeDelta::try_milliseconds(total_ms.round() as i64))
        .flatten()
}

/// The provider ids in `opencode models` output: the text before the first `/` of each model.
fn model_prefixes(models: &[String]) -> Vec<String> {
    let mut prefixes: Vec<String> = Vec::new();
    for model in models {
        if let Some(provider) = model_provider(model)
            && !prefixes.iter().any(|known| known == provider)
        {
            prefixes.push(provider.to_owned());
        }
    }
    prefixes
}

fn alphanumeric(word: &str) -> String {
    word.chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_lowercase()
}

/// Provider names in `opencode auth list` text, kept only when a word equals a known provider id.
/// Nothing else of the text is kept.
fn auth_providers(text: &str, prefixes: &[String]) -> Vec<String> {
    let plain = strip_ansi(text);
    let mut found: Vec<String> = Vec::new();
    for word in plain.split_whitespace() {
        let word = alphanumeric(word);
        if word.is_empty() {
            continue;
        }
        if let Some(provider) = prefixes.iter().find(|id| alphanumeric(id) == word)
            && !found.contains(provider)
        {
            found.push(provider.clone());
        }
    }
    found
}

fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        match chars.peek() {
            Some('[') => {
                chars.next();
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                while let Some(c) = chars.next() {
                    if c == '\u{7}' || (c == '\u{1b}' && chars.next_if_eq(&'\\').is_some()) {
                        break;
                    }
                }
            }
            _ => {
                chars.next();
            }
        }
        out.push(' ');
    }
    out
}

/// Learns which providers OpenCode is logged in to: runs `opencode auth list` (5 s) and keeps
/// only the words that equal a provider id from `opencode models`, then makes an empty state file
/// for each new one so later read-only views list it. The command's output is dropped at once.
pub fn learn_opencode_providers(config: &Config) {
    let Some(models) = crate::adapters::opencode::models(&config.home) else {
        return;
    };
    let prefixes = model_prefixes(&models);
    if prefixes.is_empty() {
        return;
    }
    let names = {
        let cwd = env::temp_dir();
        let mut cmd = Command::new("opencode");
        cmd.current_dir(&cwd)
            .env("PWD", &cwd)
            .env("NO_COLOR", "1")
            .args(["auth", "list"]);
        config.env_args(&mut cmd, "opencode");
        match capture(cmd, AUTH_TIMEOUT) {
            Ok(output) if output.status.success() => {
                auth_providers(&String::from_utf8_lossy(&output.stdout), &prefixes)
            }
            _ => Vec::new(),
        }
    };
    let folder = cache_folder(config);
    for name in names {
        let path = provider_path(&folder, &name);
        if !path.is_file() {
            let _ = write_provider(&path, &ProviderCache::default());
        }
    }
}

/// Every provider roomia knows for this OpenCode account (a state file, or a call in the room's
/// cost log), with its state and the tokens roomia spent on it since its last reset. Runs no
/// command.
pub fn opencode_providers(config: &Config, room: &Path, now: DateTime<Utc>) -> Vec<ProviderStatus> {
    providers_in(&cache_folder(config), room, now)
}

fn providers_in(folder: &Path, room: &Path, now: DateTime<Utc>) -> Vec<ProviderStatus> {
    let mut names: Vec<String> = std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let provider = name.strip_prefix(PROVIDER_PREFIX)?.strip_suffix(".json")?;
            model_provider(&format!("{provider}/x")).map(str::to_owned)
        })
        .collect();
    let costs = provider_costs(&room.join("costs.log"));
    for (provider, _, _) in &costs {
        if !names.contains(provider) {
            names.push(provider.clone());
        }
    }
    names.sort();
    names
        .into_iter()
        .map(|name| {
            let cache = read_provider(&provider_path(folder, &name));
            let since = provider_reset(&cache, now);
            let tokens = costs
                .iter()
                .filter(|(provider, time, _)| *provider == name && *time >= since)
                .map(|(_, _, tokens)| tokens)
                .sum();
            ProviderStatus {
                state: provider_state(&cache, now),
                name,
                tokens,
            }
        })
        .collect()
}

/// The start of the provider's current period: today's local midnight, or a later clear or past
/// return time.
fn provider_reset(cache: &ProviderCache, now: DateTime<Utc>) -> DateTime<Utc> {
    let midnight = day(now)
        .and_hms_opt(0, 0, 0)
        .and_then(|time| time.and_local_timezone(Local).earliest())
        .map_or(now, |time| time.to_utc());
    [
        Some(midnight),
        cache.cleared_at.filter(|at| *at <= now),
        cache.until.filter(|until| *until <= now),
    ]
    .into_iter()
    .flatten()
    .max()
    .unwrap_or(midnight)
}

/// `(provider, time, tokens)` for each OpenCode call on a provider model in a cost log.
fn provider_costs(path: &Path) -> Vec<(String, DateTime<Utc>, u64)> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| serde_json::from_str::<crate::room::CostEntry>(line).ok())
        .filter_map(|entry| {
            let provider = model_provider(entry.model.as_deref()?)?.to_owned();
            Some((
                provider,
                entry.time,
                entry.input_tokens.saturating_add(entry.output_tokens),
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeDelta;

    fn at(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text).unwrap().to_utc()
    }

    #[test]
    fn return_time_reads_each_phrase() {
        let now = at("2026-12-12T10:00:00Z");
        assert_eq!(
            return_time("Rate limited, try again in 2m30s", now),
            Some(now + TimeDelta::seconds(150))
        );
        assert_eq!(
            return_time("quota exceeded; please retry in 45 seconds.", now),
            Some(now + TimeDelta::seconds(45))
        );
        assert_eq!(
            return_time("HTTP 429 Too Many Requests (retry-after: 30)", now),
            Some(now + TimeDelta::seconds(30))
        );
        assert_eq!(
            return_time("limit reached until 2026-12-12T12:15:00Z", now),
            Some(at("2026-12-12T12:15:00Z"))
        );
        assert_eq!(
            return_time("Daily quota used, resets at 14:30", now),
            Some(at("2026-12-12T14:30:00Z"))
        );
        // A clock time already past today is tomorrow's.
        assert_eq!(
            return_time("resets at 09:00", now),
            Some(at("2026-12-13T09:00:00Z"))
        );
    }

    #[test]
    fn return_time_is_none_without_a_time() {
        let now = at("2026-12-12T10:00:00Z");
        assert_eq!(return_time("", now), None);
        assert_eq!(
            return_time("rate limit reached, try again later", now),
            None
        );
        assert_eq!(return_time("resets at noon in a while", now), None);
        assert_eq!(return_time("ended 2026-12-11T09:00:00Z", now), None);
    }

    #[test]
    fn limit_like_errors_and_providers() {
        assert!(limit_like("OpenCode reported an error: HTTP 429"));
        assert!(limit_like("Too Many Requests"));
        assert!(!limit_like("used 14290 tokens"));
        assert!(!limit_like("model not found"));
        assert_eq!(model_provider("groq/llama-4"), Some("groq"));
        assert_eq!(model_provider("opencode/deepseek-v4.1-flash-free"), None);
        assert_eq!(model_provider("deepseek"), None);
        assert_eq!(model_provider("../x/y"), None);
    }

    #[test]
    fn auth_list_keeps_only_known_provider_words() {
        let prefixes = vec![
            "groq".to_owned(),
            "fakeprov".to_owned(),
            "open-router".to_owned(),
        ];
        let text =
            "\u{1b}[1m● Groq\u{1b}[0m api\n  FakeProv oauth\n  Open-Router: api\n  credentials ~/x";
        assert_eq!(
            auth_providers(text, &prefixes),
            vec!["groq", "fakeprov", "open-router"]
        );
        assert!(auth_providers("", &prefixes).is_empty());
    }

    #[test]
    fn provider_state_follows_failures_and_successes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let folder = dir.path().join("cache");
        let room = dir.path().join("room");
        let now = at("2026-12-12T10:00:00Z");
        record_outcome_in(
            &folder,
            Some("fakeprov/m1"),
            Some("429 try again in 5m"),
            now,
        )?;
        let state = |now| {
            providers_in(&folder, &room, now)
                .into_iter()
                .find(|status| status.name == "fakeprov")
                .map(|status| status.state)
        };
        assert_eq!(
            state(now),
            Some(ProviderState::Until(now + TimeDelta::minutes(5)))
        );
        record_outcome_in(&folder, Some("fakeprov/m1"), Some("quota exceeded"), now)?;
        assert_eq!(
            state(now),
            Some(ProviderState::Until(now + PROVIDER_DEFAULT_WAIT))
        );
        record_outcome_in(&folder, Some("fakeprov/m1"), None, now)?;
        assert_eq!(state(now), Some(ProviderState::Available));
        std::fs::write(provider_path(&folder, "fakeprov"), "not json")?;
        assert_eq!(state(now), Some(ProviderState::Available));
        record_outcome_in(&folder, Some("opencode/free"), Some("429"), now)?;
        assert!(!provider_path(&folder, "opencode").exists());
        Ok(())
    }

    fn stored_sample() -> Cache {
        serde_json::from_str(
            r#"{
                "limited_until": "2026-12-04T00:33:35.481718879Z",
                "estimate_for_ms": 60170000,
                "hit_at": "2026-12-03T07:50:45.481718879Z",
                "stats_since": "2026-12-03",
                "tokens_at_hit": 1798466,
                "allowances": [1798466]
            }"#,
        )
        .unwrap()
    }

    #[test]
    fn legacy_sample_preserves_reported_cooldown_but_cannot_verify_a_percentage() {
        let cache = stored_sample();
        let now = cache.limited_until.unwrap();
        let quota = build(cache, now - TimeDelta::seconds(1), |_| panic!("read stats"));
        assert_eq!(quota.windows[0].used, Reading::Limited);
        let quota = build(stored_sample(), now, |_| panic!("read stats"));
        assert_eq!(quota.windows[0].used, Reading::Unknown);
        assert!(quota.error.unwrap().contains("free allowance unknown"));
    }

    #[test]
    fn free_allowance_follows_limited_until_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CACHE);
        let now = stored_sample().limited_until.unwrap();
        // No file yet: nothing was ever limited.
        assert_eq!(allowance_in(&path, now), FreeAllowance::Open);
        std::fs::write(&path, serde_json::to_vec(&stored_sample()).unwrap()).unwrap();
        let before = now - TimeDelta::seconds(1);
        assert_eq!(allowance_in(&path, before), FreeAllowance::Until(now));
        assert_eq!(allowance_in(&path, now), FreeAllowance::Open);
        assert_eq!(
            allowance_in(&path, now + TimeDelta::hours(1)),
            FreeAllowance::Open
        );
        std::fs::write(&path, "not json").unwrap();
        assert!(matches!(
            allowance_in(&path, now),
            FreeAllowance::Unreadable(_)
        ));
        // The dispatch check fails closed on the same unreadable cache.
        assert!(limited_in(&path, now).is_err());
        std::fs::write(&path, serde_json::to_vec(&stored_sample()).unwrap()).unwrap();
        assert_eq!(limited_in(&path, before).unwrap(), Some(now));
        assert_eq!(limited_in(&path, now).unwrap(), None);
    }

    #[test]
    fn latest_limit_hit_requires_a_fresh_positive_sample() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CACHE);
        let mut cache = stored_sample();
        cache.allowance_at = cache.hit_at;
        let reset = cache.limited_until.unwrap();
        let baseline = cache.tokens_at_hit.unwrap();
        std::fs::write(&path, serde_json::to_vec(&cache).unwrap()).unwrap();
        let quota = build(cache, reset, |_| {
            Ok(Usage {
                tokens: baseline + baseline / 2,
                read_at: reset,
            })
        });
        assert_eq!(quota.windows[0].used, Reading::Estimate(50.0));

        let new_hit = reset + TimeDelta::hours(1);
        let new_reset = new_hit + TimeDelta::hours(2);
        edit_json(&path, |cache: &mut Cache| {
            cache.hit_at = Some(new_hit);
            cache.limited_until = Some(new_reset);
            Ok(())
        })
        .unwrap();
        let quota = build(read_json(&path).unwrap(), new_reset, |_| {
            panic!("read stale stats")
        });
        assert_eq!(quota.windows[0].used, Reading::Unknown);
        assert!(quota.error.unwrap().contains("latest limit hit"));

        let since = read_json::<Cache>(&path).unwrap().stats_since.unwrap();
        let sample = || LimitSample {
            hit_at: new_hit,
            since,
            first: false,
        };
        sample().store_reading(&path, Some(baseline)).unwrap();
        let quota = build(read_json(&path).unwrap(), new_reset, |_| {
            panic!("read stale stats")
        });
        assert_eq!(quota.windows[0].used, Reading::Unknown);

        sample().store_reading(&path, Some(2 * baseline)).unwrap();
        let quota = build(read_json(&path).unwrap(), new_reset, |_| {
            Ok(Usage {
                tokens: 2 * baseline + baseline / 2,
                read_at: new_reset,
            })
        });
        assert_eq!(quota.windows[0].used, Reading::Estimate(50.0));
    }

    #[test]
    fn cached_read_uses_the_last_refresh_until_a_new_limit_hit() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(CACHE);
        let mut cache = stored_sample();
        cache.allowance_at = cache.hit_at;
        let reset = cache.limited_until.unwrap();
        let baseline = cache.tokens_at_hit.unwrap();
        std::fs::write(&path, serde_json::to_vec(&cache)?)?;

        let missing = read_cached(&path, reset);
        assert_eq!(missing.windows[0].used, Reading::Unknown);
        assert_eq!(
            missing.error.as_deref(),
            Some("OpenCode usage is not read in read-only mode")
        );
        let live = read_live(&path, reset, |_| Some(baseline + baseline / 2));
        let cached = read_cached(&path, reset + TimeDelta::minutes(1));
        assert_eq!(live.windows[0].used, Reading::Estimate(50.0));
        assert_eq!(cached.windows[0].used, live.windows[0].used);
        assert_eq!(cached.windows[0].read_at, Some(reset));

        let hit = reset + TimeDelta::hours(1);
        let sample = record_limit(&path, hit, None)?.expect("new limit hit");
        sample.store_reading(&path, Some(2 * baseline))?;
        assert_eq!(read_cached(&path, hit).windows[0].used, Reading::Unknown);
        Ok(())
    }
}
