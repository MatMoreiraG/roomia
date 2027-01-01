use roomia_platform::fs::FileLock as _;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::Result;
use chrono::{DateTime, Local, NaiveDate, Utc};
use serde::{Deserialize, Serialize};

use super::{Quota, Reading, Window, cache_dir, quota};
use crate::{
    adapter::{Config, capture_model_catalog},
    adapters::opencode::{self, CAPACITY_SAMPLES, ProviderClass, ProviderOverrides},
    jobs::tokens_short,
    room::CostEntry,
    state::{edit_json, read_json},
};

const CACHE: &str = "opencode-quota.json";
const SAMPLES: usize = 5;
/// Model-list prefixes that are not quota providers: `github-copilot` fails at launch and `local`
/// is llama.cpp.
const UNUSABLE_PROVIDERS: &[&str] = &["github-copilot", opencode::LOCAL_PROVIDER];

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct Cache {
    limited_until: Option<DateTime<Utc>>,
    /// The wait `limited_until` stands for, as in [`ProviderCache::wait_ms`].
    #[serde(skip_serializing_if = "Option::is_none")]
    wait_ms: Option<i64>,
    /// When a call last succeeded; a success after `hit_at` ends the repeat streak.
    #[serde(skip_serializing_if = "Option::is_none")]
    succeeded_at: Option<DateTime<Utc>>,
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

/// When free credits return while limited. An unreadable cache errors instead of reading as "not
/// limited", so the call is refused until the cache can be read, like `free_allowance` reports.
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

/// Records a free plan limit. Returns when the mark in force ends, which can be later than
/// `until` (see [`mark_provider`]), and the capacity sample to collect for a new hit.
pub(crate) fn record_opencode_limit(
    config: &Config,
    hit_at: DateTime<Utc>,
    until: Option<DateTime<Utc>>,
) -> Result<(Option<DateTime<Utc>>, Option<LimitSample>)> {
    record_limit(&path(config), hit_at, until)
}

/// Ends the free plan's repeat streak after a successful call.
pub(crate) fn record_opencode_success(config: &Config, now: DateTime<Utc>) -> Result<()> {
    record_success(&path(config), now)
}

fn record_success(path: &Path, now: DateTime<Utc>) -> Result<()> {
    // Nothing to end without a mark, so most successes write nothing.
    if read_json::<Cache>(path)?.limited_until.is_none() {
        return Ok(());
    }
    edit_json(path, |cache: &mut Cache| {
        cache.succeeded_at = cache.succeeded_at.max(Some(now));
        Ok(())
    })
}

fn record_limit(
    path: &Path,
    hit_at: DateTime<Utc>,
    until: Option<DateTime<Utc>>,
) -> Result<(Option<DateTime<Utc>>, Option<LimitSample>)> {
    edit_json(path, |cache: &mut Cache| {
        if cache.hit_at.is_some_and(|previous| previous >= hit_at)
            || cache
                .limited_until
                .is_some_and(|previous| previous > hit_at)
        {
            return Ok((cache.limited_until, None));
        }
        // A prediction must expire so an estimated limit cannot keep an agent out indefinitely.
        cache.estimate_for_ms = until.map(|until| {
            cache
                .limited_until
                .map_or(until - hit_at, |previous| until - previous)
                .num_milliseconds()
        });
        let mut mark = ProviderCache::default();
        if cache.succeeded_at.is_none_or(|at| Some(at) < cache.hit_at) {
            mark.limited_at = cache.hit_at;
            mark.until = cache.limited_until;
            mark.wait_ms = cache.wait_ms;
        }
        cache.limited_until = until.and_then(|stated| {
            mark_provider(&mut mark, hit_at, stated);
            mark.until
        });
        cache.wait_ms = until.and(mark.wait_ms);
        cache.hit_at = Some(hit_at);
        cache.usage = None;
        let first = cache.stats_since.is_none();
        let sample = LimitSample {
            hit_at,
            since: *cache.stats_since.get_or_insert_with(|| day(hit_at)),
            first,
        };
        Ok((cache.limited_until, Some(sample)))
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
    let mut cmd = roomia_platform::cli::command("opencode");
    cmd.args([
        "stats",
        "--json",
        "--days",
        &days.to_string(),
        "--standalone",
    ]);
    config.env_args(&mut cmd, "opencode");
    let (cmd, _scratch) = crate::adapters::opencode::own_run(cmd, config).ok()?;
    let output = capture_model_catalog(cmd, Duration::from_secs(5)).ok()?;
    output
        .status
        .success()
        .then(|| stats_tokens(&output.stdout))
        .flatten()
}

fn stats_tokens(stats: &[u8]) -> Option<u64> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Stats {
        tokens: Option<Tokens>,
        total_tokens: Option<Tokens>,
    }

    #[derive(Deserialize)]
    struct Tokens {
        input: u64,
        output: u64,
        reasoning: Option<u64>,
    }

    let stats: Stats = serde_json::from_slice(stats).ok()?;
    let tokens = stats.tokens.or(stats.total_tokens)?;
    Some(
        tokens
            .input
            .saturating_add(tokens.output)
            .saturating_add(tokens.reasoning.unwrap_or_default()),
    )
}

/// Per provider files sit next to [`CACHE`]: `opencode-provider-NAME.json`.
const PROVIDER_PREFIX: &str = "opencode-provider-";
/// How long a provider stays unavailable when its limit error names no return time.
const PROVIDER_DEFAULT_WAIT: chrono::TimeDelta = chrono::TimeDelta::minutes(60);
/// How long a busy model is left alone when its error names no delay.
const MODEL_BUSY_WAIT: chrono::TimeDelta = chrono::TimeDelta::minutes(1);
/// A limit this soon after a mark expired (or within the mark's own wait, if that is longer)
/// repeats it, so the wait doubles.
const PROVIDER_REPEAT_WINDOW: chrono::TimeDelta = chrono::TimeDelta::hours(1);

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

/// One OpenCode provider's state, class and observed daily capacity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderStatus {
    pub name: String,
    pub state: ProviderState,
    pub class: ProviderClass,
    pub tokens: u64,
    pub capacity: Option<u64>,
    pub samples: usize,
    pub zero_cost_models: Vec<String>,
    /// The last call to the provider hit a limit and none has succeeded since.
    pub last_try_failed: bool,
    handled: Option<Handled>,
}

impl ProviderStatus {
    #[cfg(test)]
    pub(crate) fn for_test(name: &str, state: ProviderState) -> Self {
        Self {
            name: name.into(),
            state,
            class: ProviderClass::Free,
            tokens: 0,
            capacity: None,
            samples: 0,
            zero_cost_models: Vec::new(),
            last_try_failed: false,
            handled: None,
        }
    }

    /// Class and room usage for quota displays.
    pub fn tokens_text(&self) -> String {
        format!("{} · {} tokens today", self.class.label(), self.tokens)
    }

    pub fn capacity_text(&self) -> String {
        self.capacity.map_or_else(
            || "unknown".to_owned(),
            |tokens| format!("~{tokens} tokens/day, {} samples", self.samples),
        )
    }

    /// Whether the provider can be called now, with its capacity and any active cooldown.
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
                    format!(
                        "Not available until {} · {}",
                        local.format(format),
                        self.capacity_text()
                    ),
                )
            }
            ProviderState::Unavailable => {
                (false, format!("Not available · {}", self.capacity_text()))
            }
            ProviderState::Until(_) | ProviderState::Available if self.last_try_failed => {
                (true, format!("Last try failed · {}", self.capacity_text()))
            }
            ProviderState::Until(_) | ProviderState::Available => (true, self.capacity_text()),
        }
    }

    /// Quota window: `Free (<provider>)`, or `Limited` when unavailable. One row per provider, so a
    /// limit marks only that provider, not the whole OpenCode account.
    pub fn window(&self, now: DateTime<Utc>) -> Window {
        let resets_at = match self.state {
            ProviderState::Until(until) if until > now => Some(until),
            _ => None,
        };
        Window {
            name: format!("Free ({})", self.name),
            used: if self.availability(now).0 {
                Reading::Unknown
            } else {
                Reading::Limited
            },
            resets_at,
            read_at: None,
            credits: None,
        }
    }

    /// Briefing window: `window` plus `<tokens> today` when available and used today. OpenCode
    /// gives no percentage, so tokens are the only reading. Quota displays keep `window`.
    pub fn briefing_window(&self, now: DateTime<Utc>) -> Window {
        let mut window = self.window(now);
        if self.availability(now).0 && self.tokens > 0 {
            window.name = format!("{} {} today", window.name, tokens_short(self.tokens));
        }
        window
    }
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
struct ProviderCache {
    limited_at: Option<DateTime<Utc>>,
    until: Option<DateTime<Utc>>,
    /// The wait the current mark stands for, before the daily reset cap; the next repeat doubles
    /// it. Absent in older files, where it is `until - limited_at`.
    #[serde(skip_serializing_if = "Option::is_none")]
    wait_ms: Option<i64>,
    /// When a successful call last cleared a limit.
    cleared_at: Option<DateTime<Utc>>,
    /// The provider's own words for a mark with no return time, shown in the refusal.
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    samples: Vec<CapacitySample>,
    handled: Option<Handled>,
    /// Busy models (shared upstream pool or overloaded) with their retry time; only the model is
    /// blocked, not the provider.
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    busy: std::collections::BTreeMap<String, DateTime<Utc>>,
}

impl ProviderCache {
    /// Whether no clearing and no limit is recorded after `now`.
    fn settled_by(&self, now: DateTime<Utc>) -> bool {
        self.cleared_at.is_none_or(|at| at <= now) && self.limited_at.is_none_or(|at| at <= now)
    }
}

#[derive(Clone, Deserialize, Serialize)]
struct CapacitySample {
    at: DateTime<Utc>,
    tokens: u64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
struct Handled {
    model: String,
    tokens: u64,
}

/// Provider part of an OpenCode model id; `None` for Zen (`opencode/...` or no prefix) and a
/// non-plain prefix.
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

// Keep existing OpenRouter credit marks on the paid cache. The plus cannot occur in a provider
// id, so the free pool cannot collide with another provider; it is also legal in a file name on
// Windows, unlike a colon.
const OPENROUTER_FREE: &str = "openrouter+free";

fn model_cache_key(model: &str) -> Option<&str> {
    let provider = model_provider(model)?;
    let id = model.split('#').next()?;
    Some(if provider == "openrouter" && id.ends_with(":free") {
        OPENROUTER_FREE
    } else {
        provider
    })
}

/// A missing or corrupt file reads as available.
fn read_provider(path: &Path) -> ProviderCache {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn provider_state(cache: &ProviderCache, now: DateTime<Utc>) -> ProviderState {
    match (cache.limited_at, cache.until) {
        (Some(_), Some(until)) if until > now => ProviderState::Until(until),
        (Some(_), None) => ProviderState::Unavailable,
        _ => ProviderState::Available,
    }
}

impl ProviderStatus {
    pub(crate) fn limit_error(text: &str) -> bool {
        limit_like(text) || out_of_balance(text) || daily_cap(text)
    }

    pub(crate) fn limit_return_time(text: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        // No credit has no reset: the provider stays out until a call succeeds.
        if out_of_balance(text) {
            return None;
        }
        return_time(text, now.with_timezone(&Local))
            .or_else(|| daily_cap(text).then(|| next_day(now)).flatten())
    }

    pub(crate) fn for_model(
        config: &Config,
        model: &str,
        now: DateTime<Utc>,
    ) -> Option<ProviderState> {
        let provider = model_cache_key(model)?;
        let cache = read_provider(&provider_path(&cache_folder(config), provider));
        Some(match provider_state(&cache, now) {
            ProviderState::Available => cache
                .busy
                .get(model)
                .filter(|until| **until > now)
                .map_or(ProviderState::Available, |until| {
                    ProviderState::Until(*until)
                }),
            state => state,
        })
    }

    /// Whether a limit-like error is a busy model (shared upstream pool or overloaded), not the
    /// account's own limit.
    pub(crate) fn model_busy(text: &str) -> bool {
        let lower = text.to_lowercase();
        limit_like(text)
            && (lower.contains("upstream_provider_shared_pool")
                || lower.contains("rate-limited upstream")
                || (lower.contains("provider_error_code") && lower.contains("overloaded")))
    }

    /// When a busy model is tried again: `retry_after_seconds` from the error, else a minute.
    pub(crate) fn busy_until(text: &str, now: DateTime<Utc>) -> DateTime<Utc> {
        let seconds = text.find("retry_after_seconds").and_then(|at| {
            let rest = &text[at + "retry_after_seconds".len()..];
            let rest = rest.trim_start_matches(|c: char| !c.is_ascii_digit());
            let end = rest
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len());
            rest[..end].parse::<i64>().ok()
        });
        now + seconds.map_or(MODEL_BUSY_WAIT, |seconds| {
            chrono::TimeDelta::seconds(seconds.clamp(1, 86_400))
        })
    }

    pub(crate) fn quota_for_model(
        config: &Config,
        model: &str,
        now: DateTime<Utc>,
    ) -> Option<Quota> {
        let provider = model_provider(model)?;
        let state = Self::for_model(config, model, now)?;
        let class =
            opencode::cached_catalog(config).class(&ProviderOverrides::load(&config.home), model);
        let resets_at = match state {
            ProviderState::Until(until) => Some(until),
            _ => None,
        };
        let used = if state == ProviderState::Available {
            Reading::Unknown
        } else {
            Reading::Limited
        };
        Some(quota(
            "opencode",
            vec![Window {
                // The provider is part of the name so a refusal names what is limited.
                name: format!("{} ({provider})", class.label()),
                used,
                resets_at,
                read_at: None,
                credits: None,
            }],
            class.counts_as_free().then(|| "free".into()),
            None,
        ))
    }
}

/// A provider account with no credit left. It has no reset time; see [`record_provider_out`].
pub(crate) fn out_of_balance(text: &str) -> bool {
    let lower = text.to_lowercase();
    [
        "payment required",
        "http 402",
        "insufficient balance",
        "insufficient credits",
        "requires more credits",
    ]
    .iter()
    .any(|phrase| lower.contains(phrase))
}

/// A cap that counts per day.
fn daily_cap(text: &str) -> bool {
    let lower = text.to_lowercase();
    [
        "daily cap",
        "daily limit",
        "daily quota",
        "daily free",
        "used today",
        "per day",
        "per-day",
    ]
    .iter()
    .any(|phrase| lower.contains(phrase))
}

/// The longest provider reason a refusal shows, in characters.
const REASON_CHARS: usize = 120;

/// One-line refusal message without links. Untrusted input: control characters are dropped and a
/// long message is cut at a word.
pub(crate) fn refusal_reason(message: &str) -> Option<String> {
    let mut reason = String::new();
    let mut length = 0;
    let words = message
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|word| !word.is_empty() && !is_link(word));
    for word in words {
        let separator = usize::from(length > 0);
        let chars = word.chars().count();
        if length + separator + chars > REASON_CHARS {
            // Room for the ellipsis.
            if length == 0 {
                reason.extend(word.chars().take(REASON_CHARS - 1));
            } else if length == REASON_CHARS {
                reason.pop();
            }
            reason.push('…');
            break;
        }
        if separator == 1 {
            reason.push(' ');
        }
        reason.push_str(word);
        length += separator + chars;
    }
    (!reason.is_empty()).then_some(reason)
}

/// A URL, or a host name followed by a path.
fn is_link(word: &str) -> bool {
    let lower = word.to_lowercase();
    lower.contains("://")
        || lower.contains("www.")
        || lower.split_once('/').is_some_and(|(host, _)| {
            host.rsplit_once('.').is_some_and(|(name, domain)| {
                !name.is_empty()
                    && domain.len() > 1
                    && domain.chars().all(|c| c.is_ascii_alphabetic())
            })
        })
}

/// The next midnight in `now`'s time zone.
fn next_day<Tz: chrono::TimeZone>(now: DateTime<Tz>) -> Option<DateTime<Utc>> {
    let midnight = (now.date_naive() + chrono::Days::new(1)).and_time(chrono::NaiveTime::MIN);
    now.timezone()
        .from_local_datetime(&midnight)
        .earliest()
        .map(|time| time.to_utc())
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
            "usage limit",
            "quota",
            "too many requests",
            "try again in",
            "retry-after",
            "retry after",
        ]
        .iter()
        .any(|phrase| lower.contains(phrase))
}

/// Marks `model`'s provider unavailable until the error's time (or an hour) and returns when the
/// mark ends; a repeat makes it later than `stated`. `None` for Zen.
pub(crate) fn record_provider_limit(
    config: &Config,
    model: &str,
    stated: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Result<Option<DateTime<Utc>>> {
    let Some(provider) = model_cache_key(model) else {
        return Ok(None);
    };
    let folder = cache_folder(config);
    std::fs::create_dir_all(&folder)?;
    record_mark(&provider_path(&folder, provider), now, stated)
}

/// Marks `model`'s provider out with no return time until a call succeeds or the user clears
/// `opencode-provider-NAME.json`. `None` for Zen.
pub(crate) fn record_provider_out(
    config: &Config,
    model: &str,
    reason: Option<&str>,
    now: DateTime<Utc>,
) -> Result<Option<DateTime<Utc>>> {
    let Some(provider) = model_cache_key(model) else {
        return Ok(None);
    };
    let folder = cache_folder(config);
    std::fs::create_dir_all(&folder)?;
    record_out(&provider_path(&folder, provider), reason, now)
}

fn record_out(
    path: &Path,
    reason: Option<&str>,
    now: DateTime<Utc>,
) -> Result<Option<DateTime<Utc>>> {
    edit_json(path, |cache: &mut ProviderCache| {
        if cache.settled_by(now) {
            cache.limited_at = Some(now);
            cache.until = None;
            cache.wait_ms = None;
            cache.reason = reason.map(str::to_owned);
        }
        Ok(None)
    })
}

/// The reason the provider of `model` gave when it was marked out, if it is still out.
pub(crate) fn provider_out_reason(config: &Config, model: &str) -> Option<String> {
    let provider = model_cache_key(model)?;
    out_reason(&provider_path(&cache_folder(config), provider))
}

fn out_reason(path: &Path) -> Option<String> {
    let cache = read_provider(path);
    cache.until.is_none().then_some(cache.reason).flatten()
}

/// The command that clears a provider that was marked out.
pub(crate) fn clear_command(provider: &str) -> String {
    format!("roomia quota --clear-provider {provider}")
}

/// Clears `provider`'s limit mark, as a call that succeeded would. Returns whether it was
/// limited. A name that is not a plain provider id changes nothing.
pub fn clear_provider(config: &Config, provider: &str, now: DateTime<Utc>) -> Result<bool> {
    let probe = format!("{provider}/x");
    let Some(provider) = model_provider(&probe) else {
        return Ok(false);
    };
    let folder = cache_folder(config);
    let mut cleared = clear_at(&provider_path(&folder, provider), now)?;
    if provider == "openrouter" {
        cleared |= clear_at(&provider_path(&folder, OPENROUTER_FREE), now)?;
    }
    Ok(cleared)
}

fn clear_at(path: &Path, now: DateTime<Utc>) -> Result<bool> {
    if !path.is_file() {
        return Ok(false);
    }
    edit_json(path, |cache: &mut ProviderCache| {
        let was = cache.limited_at.is_some();
        cache.limited_at = None;
        cache.until = None;
        cache.wait_ms = None;
        cache.reason = None;
        cache.cleared_at = Some(now);
        Ok(was)
    })
}

/// Records how a call on `model` ended: a limit-like failure (already marked by
/// [`record_provider_limit`]) takes a capacity sample unless `no_balance`; a success clears the
/// mark. Zen models and other failures change nothing.
#[allow(clippy::too_many_arguments)]
pub(crate) fn record_provider_outcome(
    config: &Config,
    room: &Path,
    agent: &str,
    model: Option<&str>,
    limited: bool,
    no_balance: bool,
    handled: Option<u64>,
    now: DateTime<Utc>,
) -> Result<()> {
    let Some(model) = model else {
        return Ok(());
    };
    let Some(provider) = model_provider(model) else {
        return Ok(());
    };
    let folder = cache_folder(config);
    let Some(key) = model_cache_key(model) else {
        return Ok(());
    };
    let path = provider_path(&folder, key);
    std::fs::create_dir_all(&folder)?;
    if limited {
        let costs = read_costs(room);
        let tokens = (!no_balance).then(|| {
            daily_tokens(&costs, config, agent, provider, now, |id| {
                model_cache_key(id) == Some(key)
            })
        });
        record_sample(&path, now, tokens)?;
        update_provider_note(config, room, key)?;
    } else if let Some(tokens) = handled {
        let sampled = record_provider_success(&path, now, model, tokens)?;
        if sampled {
            update_provider_note(config, room, key)?;
        }
    }
    Ok(())
}

/// Blocks `model` alone until `until`; the provider and its capacity samples stay as they are.
pub(crate) fn record_model_busy(
    config: &Config,
    model: &str,
    until: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<()> {
    let Some(provider) = model_cache_key(model) else {
        return Ok(());
    };
    let folder = cache_folder(config);
    std::fs::create_dir_all(&folder)?;
    edit_json(
        &provider_path(&folder, provider),
        |cache: &mut ProviderCache| {
            cache.busy.retain(|_, until| *until > now);
            cache.busy.insert(model.to_owned(), until);
            Ok(())
        },
    )
}

fn record_mark(
    path: &Path,
    now: DateTime<Utc>,
    stated: Option<DateTime<Utc>>,
) -> Result<Option<DateTime<Utc>>> {
    edit_json(path, |cache: &mut ProviderCache| {
        if cache.settled_by(now) {
            mark_provider(cache, now, stated.unwrap_or(now + PROVIDER_DEFAULT_WAIT));
        }
        Ok(cache.until)
    })
}

fn record_sample(path: &Path, now: DateTime<Utc>, tokens: Option<u64>) -> Result<()> {
    edit_json(path, |cache: &mut ProviderCache| {
        cache
            .samples
            .extend(tokens.map(|tokens| CapacitySample { at: now, tokens }));
        cache.samples.sort_by_key(|sample| sample.at);
        let excess = cache.samples.len().saturating_sub(CAPACITY_SAMPLES);
        cache.samples.drain(..excess);
        Ok(())
    })
}

/// Marks the provider limited at `now` until at least `stated`. A limit soon after the last mark
/// expired doubles the wait, capped at the next daily reset.
fn mark_provider(cache: &mut ProviderCache, now: DateTime<Utc>, stated: DateTime<Utc>) {
    let mut until = stated;
    let mut wait = stated - now;
    if let Some((limited_at, previous)) = cache.limited_at.zip(cache.until) {
        let last = cache
            .wait_ms
            .and_then(chrono::TimeDelta::try_milliseconds)
            .unwrap_or(previous - limited_at);
        if previous > now {
            // A call made while the mark is in force is not a new repeat.
            until = stated.max(previous);
            wait = wait.max(last);
        } else if now - previous <= last.max(PROVIDER_REPEAT_WINDOW) {
            let doubled = last
                .checked_add(&last)
                .unwrap_or(last)
                .min(chrono::TimeDelta::days(1));
            let reset = next_day(now.with_timezone(&Local));
            let capped = reset.map_or(now + doubled, |reset| reset.min(now + doubled));
            until = stated.max(capped);
            wait = wait.max(doubled);
        }
    }
    cache.limited_at = Some(now);
    cache.until = Some(until);
    cache.wait_ms = Some(wait.num_milliseconds());
}

fn record_provider_success(
    path: &Path,
    now: DateTime<Utc>,
    model: &str,
    tokens: u64,
) -> Result<bool> {
    edit_json(path, |cache: &mut ProviderCache| {
        if cache.settled_by(now) {
            cache.limited_at = None;
            cache.until = None;
            cache.wait_ms = None;
            cache.reason = None;
            cache.cleared_at = Some(now);
        }
        cache.busy.remove(model);
        if cache
            .handled
            .as_ref()
            .is_none_or(|handled| handled.tokens < tokens)
        {
            cache.handled = Some(Handled {
                model: model.to_owned(),
                tokens,
            });
        }
        Ok(!cache.samples.is_empty())
    })
}

/// Return time named by a limit error: `try again in 2m30s`, `in 45 seconds`, `retry-after: N`
/// (seconds), an ISO time, `at HH:MM UTC` or `resets at HH:MM` in `now`'s zone (next such time).
/// `None` when no future time is named.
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
    // at HH:MM UTC
    for (at, _) in lower.match_indices("at ") {
        if lower[..at]
            .chars()
            .next_back()
            .is_some_and(char::is_alphanumeric)
        {
            continue;
        }
        let rest = lower[at + 3..].trim_start();
        let zone = rest
            .trim_start_matches(|c: char| c.is_ascii_digit() || c == ':')
            .trim_start();
        if zone
            .strip_prefix("utc")
            .is_some_and(|after| !after.starts_with(char::is_alphanumeric))
            && let Some(time) = clock_time(rest, &now_utc)
        {
            return Some(time);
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

/// Duration such as `2m30s`, `1h 5m`, `45 seconds` or `1.5s`; `bare_seconds` accepts a lone
/// number as seconds (`retry-after: 30`).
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

/// Removes providers that are known to be unusable (e.g., their models fail at launch).
fn filter_usable_providers(names: Vec<String>) -> Vec<String> {
    names
        .into_iter()
        .filter(|name| !UNUSABLE_PROVIDERS.contains(&name.as_str()))
        .collect()
}

/// Refreshes the cached OpenCode model catalog, which supplies the provider prefixes.
pub fn learn_opencode_providers(config: &Config) {
    let _ = opencode::refresh_catalog(config);
}

/// Lists provider prefixes from the cached catalog and reads their state and room usage, with
/// OpenRouter's free pool apart as `openrouter:free`.
pub fn opencode_providers(config: &Config, room: &Path, now: DateTime<Utc>) -> Vec<ProviderStatus> {
    let agent = config.instance.as_deref().unwrap_or("opencode");
    let catalog = opencode::cached_catalog(config);
    let overrides = ProviderOverrides::load(&config.home);
    let mut names = filter_usable_providers(model_prefixes(&catalog.models));
    names.sort_unstable();
    let costs = read_costs(room);
    // The free pool has its own row once a call has recorded something for it.
    let free_pool = names.iter().any(|name| name == "openrouter")
        && provider_path(&cache_folder(config), OPENROUTER_FREE).is_file();
    if free_pool {
        names.push(OPENROUTER_FREE.to_owned());
    }
    names
        .into_iter()
        .map(|key| {
            let pool = key == OPENROUTER_FREE;
            let provider = if pool { "openrouter" } else { key.as_str() }.to_owned();
            let mut status = provider_status(config, &catalog, &overrides, key, now);
            status.tokens = daily_tokens(&costs, config, agent, &provider, now, |model| {
                let in_pool = model_cache_key(model) == Some(OPENROUTER_FREE);
                if pool {
                    in_pool
                } else {
                    !(free_pool && in_pool)
                        && catalog.class(&overrides, model).counts_as_free()
                            == status.class.counts_as_free()
                }
            });
            status
        })
        .collect()
}

/// The status kept under the cache key `key`: a provider id, or [`OPENROUTER_FREE`].
fn provider_status(
    config: &Config,
    catalog: &opencode::Models,
    overrides: &ProviderOverrides,
    key: String,
    now: DateTime<Utc>,
) -> ProviderStatus {
    let cache = read_provider(&provider_path(&cache_folder(config), &key));
    let pool = key == OPENROUTER_FREE;
    let samples: Vec<_> = cache.samples.iter().map(|sample| sample.tokens).collect();
    let zero_cost_models: Vec<_> = catalog
        .zero_cost
        .iter()
        .filter(|model| {
            if pool {
                model_cache_key(model) == Some(OPENROUTER_FREE)
            } else {
                model_provider(model) == Some(key.as_str())
            }
        })
        .cloned()
        .collect();
    let (free, other) = catalog
        .models
        .iter()
        .filter(|model| model_provider(model) == Some(key.as_str()))
        .fold((false, false), |(free, other), model| {
            let is_free = catalog.class(overrides, model) == ProviderClass::Free;
            (free || is_free, other || !is_free)
        });
    let catalog_class = match (free, other) {
        (true, false) => Some(ProviderClass::Free),
        (true, true) => Some(ProviderClass::FreeTier),
        _ => None,
    };
    let (name, class) = if pool {
        ("openrouter:free".to_owned(), ProviderClass::Free)
    } else {
        let class = overrides.provider_with_catalog(&key, catalog_class);
        (key, class)
    };
    ProviderStatus {
        state: provider_state(&cache, now),
        class,
        tokens: 0,
        capacity: opencode::median(&samples),
        samples: samples.len().min(CAPACITY_SAMPLES),
        zero_cost_models,
        last_try_failed: cache.limited_at.is_some(),
        handled: cache.handled,
        name,
    }
}

fn read_costs(room: &Path) -> Vec<CostEntry> {
    let Ok(text) = std::fs::read_to_string(room.join("costs.log")) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| serde_json::from_str::<CostEntry>(line).ok())
        .filter(|entry| entry.job.is_some())
        .collect()
}

fn daily_tokens(
    costs: &[CostEntry],
    config: &Config,
    agent: &str,
    provider: &str,
    now: DateTime<Utc>,
    include: impl Fn(&str) -> bool,
) -> u64 {
    let today = day(now);
    costs
        .iter()
        .filter(|entry| {
            entry.time <= now
                && day(entry.time) == today
                && entry
                    .model
                    .as_deref()
                    .is_some_and(|model| model_provider(model) == Some(provider) && include(model))
                && match (&entry.account, &config.account) {
                    (Some(recorded), Some(account)) => recorded == account,
                    (None, _) => entry.agent == agent,
                    (Some(recorded), None) => recorded == agent && entry.agent == agent,
                }
        })
        .fold(0u64, |sum, entry| {
            sum.saturating_add(entry.input_tokens)
                .saturating_add(entry.output_tokens)
        })
}

impl ProviderStatus {
    /// Refreshes the managed bullets in the same room notes the OpenCode manual card reads.
    pub(crate) fn update_notes(room: &Path, providers: &[Self]) -> Result<()> {
        const PREFIX: &str = "- OpenCode provider `";
        let sampled: Vec<_> = providers
            .iter()
            .filter(|provider| provider.samples != 0)
            .collect();
        if sampled.is_empty() {
            return Ok(());
        }
        let directory = room.join("agents");
        std::fs::create_dir_all(&directory)?;
        let lock = roomia_platform::fs::open_dir_lock(&directory)?;
        lock.lock_file()?;
        let path = directory.join("opencode.md");
        let old = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(error.into()),
        };
        let updates: Vec<_> = sampled
            .into_iter()
            .map(|provider| {
                let key = format!("{PREFIX}{}`", provider.name);
                let handled = provider.handled.as_ref().map_or_else(
                    || "no successful calls observed".to_owned(),
                    |handled| {
                        format!(
                            "handled `{}` with {} tokens in one call",
                            handled.model, handled.tokens
                        )
                    },
                );
                let line = format!(
                    "{key} · {} · {} · {handled}\n",
                    provider.class.label(),
                    provider.capacity_text()
                );
                (key, line)
            })
            .collect();
        let mut next = String::new();
        for line in old.split_inclusive('\n') {
            if !updates.iter().any(|(key, _)| line.starts_with(key)) {
                next.push_str(line);
            }
        }
        if !next.is_empty() && !next.ends_with('\n') {
            next.push('\n');
        }
        for (_, line) in updates {
            next.push_str(&line);
        }
        if old != next {
            crate::room::atomic_write(&path, next.as_bytes())?;
        }
        Ok(())
    }
}

fn update_provider_note(config: &Config, room: &Path, provider: &str) -> Result<()> {
    let overrides = ProviderOverrides::load(&config.home);
    let catalog = opencode::cached_catalog(config);
    let status = provider_status(
        config,
        &catalog,
        &overrides,
        provider.to_owned(),
        Utc::now(),
    );
    ProviderStatus::update_notes(room, &[status])
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeDelta;

    fn at(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text).unwrap().to_utc()
    }

    /// The mark and the sample of one limit, as a call records them.
    fn record_limit_sample(
        path: &Path,
        now: DateTime<Utc>,
        until: Option<DateTime<Utc>>,
        tokens: Option<u64>,
    ) -> Result<()> {
        record_mark(path, now, until)?;
        record_sample(path, now, tokens)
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
        // Without a time to come there is none.
        for text in [
            "",
            "rate limit reached, try again later",
            "resets at noon in a while",
            "ended 2026-12-11T09:00:00Z",
        ] {
            assert_eq!(return_time(text, now), None, "{text:?}");
        }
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

    const BUSY_BODY: &str = r#"{"status":429,"message":"openrouter/z-ai/glm-5.3:free is temporarily rate-limited upstream","limit_source":"upstream_provider_shared_pool","provider_error_code":"overloaded","retry_after_seconds":5}"#;
    const OWN_LIMIT_BODY: &str =
        r#"{"status":429,"message":"You have reached your usage limit","limit_source":"account"}"#;

    #[test]
    fn a_busy_shared_model_blocks_only_that_model() -> Result<()> {
        let now = at("2026-12-12T10:00:00Z");
        assert!(ProviderStatus::limit_error(BUSY_BODY));
        assert!(ProviderStatus::model_busy(BUSY_BODY));
        assert!(!ProviderStatus::model_busy(OWN_LIMIT_BODY));
        assert!(!ProviderStatus::model_busy("HTTP 429 Too Many Requests"));
        assert_eq!(
            ProviderStatus::busy_until(BUSY_BODY, now),
            now + TimeDelta::seconds(5)
        );
        assert_eq!(
            ProviderStatus::busy_until("429 overloaded", now),
            now + MODEL_BUSY_WAIT
        );

        let dir = tempfile::tempdir()?;
        let path = provider_path(dir.path(), "openrouter");
        let mut cache = ProviderCache::default();
        cache.busy.insert(
            "openrouter/z-ai/glm-5.3:free".into(),
            now + TimeDelta::seconds(5),
        );
        std::fs::write(&path, serde_json::to_vec(&cache)?)?;
        let cache = read_provider(&path);
        // The provider stays available and no capacity sample was taken.
        assert_eq!(provider_state(&cache, now), ProviderState::Available);
        assert!(cache.samples.is_empty());
        assert!(cache.busy["openrouter/z-ai/glm-5.3:free"] > now);
        Ok(())
    }

    #[test]
    fn an_own_limit_error_still_limits_the_provider() -> Result<()> {
        let now = at("2026-12-12T10:00:00Z");
        assert!(ProviderStatus::limit_error(OWN_LIMIT_BODY));
        assert!(!ProviderStatus::model_busy(OWN_LIMIT_BODY));
        let dir = tempfile::tempdir()?;
        let path = provider_path(dir.path(), "openrouter");
        record_limit_sample(&path, now, None, Some(10))?;
        let cache = read_provider(&path);
        assert_eq!(
            provider_state(&cache, now),
            ProviderState::Until(now + PROVIDER_DEFAULT_WAIT)
        );
        assert_eq!(cache.samples.len(), 1);
        Ok(())
    }

    #[test]
    fn provider_names_come_from_model_prefixes() {
        let models = [
            "groq/m1",
            "groq/m2",
            "google/gemini",
            "opencode/free",
            "invalid",
        ]
        .map(str::to_owned);
        assert_eq!(model_prefixes(&models), ["groq", "google"]);
    }

    #[test]
    fn unusable_providers_are_skipped() {
        let models = [
            "github-copilot/gpt",
            "cloudflare-workers-ai/@cf/meta/llama-3.1-8b-instruct",
            "cloudflare-workers-ai/@hf/thebloke/llama-2-13b-chat-awq",
            "groq/llama",
        ]
        .map(str::to_owned);
        assert_eq!(
            filter_usable_providers(model_prefixes(&models)),
            ["cloudflare-workers-ai", "groq"]
        );
        // The local provider is not a quota provider.
        let models = ["local/local", "groq/llama", "github-copilot/gpt"].map(str::to_owned);
        assert_eq!(filter_usable_providers(model_prefixes(&models)), ["groq"]);
    }

    #[test]
    fn catalogs_classify_providers_by_their_free_or_zero_cost_models() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let config = Config {
            home: dir.path().to_owned(),
            ..Config::default()
        };
        let mut plain = opencode::Models::default();
        plain.models = [
            "openrouter/vendor/model",
            "openrouter/vendor/model:free",
            "kenari/paid",
            "kenari/free:free",
            "tokenharbor/paid",
            "tokenharbor/free:free",
            "all-free/a:free",
            "all-free/b:free",
            "cloudflare-workers-ai/@cf/meta/llama-3.1-8b-instruct",
            "groq/llama",
            "paid/model",
        ]
        .map(str::to_owned)
        .to_vec();
        // A catalog with costs goes by the zero-cost models.
        let mut priced = opencode::Models::default();
        priced.has_catalog_costs = true;
        priced.models = [
            "cheapllm/a",
            "cheapllm/b",
            "inferall/nvidia/nemotron",
            "mixed/free",
            "mixed/priced",
            "priced/a",
            "unpriced/a",
        ]
        .map(str::to_owned)
        .to_vec();
        priced.zero_cost = [
            "cheapllm/a",
            "cheapllm/b",
            "inferall/nvidia/nemotron",
            "mixed/free",
        ]
        .map(str::to_owned)
        .to_vec();
        let overrides = ProviderOverrides::default();
        let now = at("2026-12-12T10:00:00Z");
        for (catalog, name, class) in [
            (&plain, "openrouter", ProviderClass::FreeTier),
            (&plain, "kenari", ProviderClass::FreeTier),
            (&plain, "tokenharbor", ProviderClass::FreeTier),
            (&plain, "all-free", ProviderClass::Free),
            (&plain, "cloudflare-workers-ai", ProviderClass::FreeTier),
            (&plain, "groq", ProviderClass::FreeTier),
            (&plain, "paid", ProviderClass::Paid),
            (&priced, "cheapllm", ProviderClass::Free),
            (&priced, "inferall", ProviderClass::Free),
            (&priced, "mixed", ProviderClass::FreeTier),
            (&priced, "priced", ProviderClass::Paid),
            (&priced, "unpriced", ProviderClass::Paid),
        ] {
            let status = provider_status(&config, catalog, &overrides, name.to_owned(), now);
            assert_eq!(status.class, class, "{name}");
        }
        Ok(())
    }

    #[test]
    fn a_provider_quota_names_the_provider() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let config = Config {
            home: dir.path().to_owned(),
            ..Config::default()
        };
        let now = at("2026-12-13T10:00:00Z");
        let quota =
            ProviderStatus::quota_for_model(&config, "nvidia/moonshotai/kimi-k3.1-pro", now)
                .expect("a provider model has its own quota");
        assert!(
            quota.windows[0].name.contains("nvidia"),
            "{:?}",
            quota.windows[0]
        );
        Ok(())
    }

    #[test]
    fn only_the_accounts_own_free_window_holds_a_model_of_another_provider() -> Result<()> {
        let dir = tempfile::tempdir()?;
        // An isolated `config_dir` puts the account and provider caches in their own folder
        // (keyed by the temp path), so the shared root caches are never read or written.
        let config = Config {
            home: dir.path().to_owned(),
            config_dir: Some(dir.path().to_owned()),
            ..Config::default()
        };
        let now = at("2026-12-13T10:00:00Z");
        // The account's own free window is spent.
        let account = path(&config);
        std::fs::create_dir_all(account.parent().expect("a cache folder"))?;
        let spent = Cache {
            limited_until: Some(now + TimeDelta::hours(2)),
            hit_at: Some(now),
            ..Cache::default()
        };
        std::fs::write(&account, serde_json::to_vec(&spent)?)?;
        // The quota that decides a call, exactly as `Instance::quota_at` picks it: the named
        // model's own provider, else the account's free window.
        let quota_for = |model: Option<&str>| {
            model
                .and_then(|model| ProviderStatus::quota_for_model(&config, model, now))
                .unwrap_or_else(|| read_cached(&account, now))
        };

        // No model and an OpenCode (Zen) model are the account's own free window: blocked, and
        // the refusal names the provider.
        let error = quota_for(None).check_limited().unwrap_err().to_string();
        assert!(error.contains("provider 'opencode'"), "{error}");
        let zen = "opencode/deepseek-v4.1-flash-free";
        assert!(ProviderStatus::quota_for_model(&config, zen, now).is_none());
        assert!(quota_for(Some(zen)).check_limited().is_err());

        // Another provider with no limit of its own is allowed although the account window is spent.
        let model = "nvidia/moonshotai/kimi-k3.1-pro";
        assert!(quota_for(Some(model)).check_limited().is_ok());

        // That provider's own limit blocks the call, and the refusal names it.
        let nvidia = provider_path(&cache_folder(&config), "nvidia");
        record_limit_sample(&nvidia, now, Some(now + TimeDelta::hours(2)), None)?;
        let error = quota_for(Some(model))
            .check_limited()
            .unwrap_err()
            .to_string();
        assert!(error.contains("provider 'nvidia'"), "{error}");
        Ok(())
    }

    #[test]
    fn a_balance_error_keeps_the_provider_out_until_a_call_succeeds() -> Result<()> {
        let now = at("2026-12-13T10:00:00Z");
        let error = r#"{"message":"Insufficient balance"}"#;
        assert!(ProviderStatus::limit_error(error));
        assert_eq!(ProviderStatus::limit_return_time(error, now), None);

        let dir = tempfile::tempdir()?;
        let path = provider_path(dir.path(), "kenari");
        assert_eq!(record_out(&path, Some("no credit"), now)?, None);
        let later = now + TimeDelta::days(30);
        assert_eq!(
            provider_state(&read_provider(&path), later),
            ProviderState::Unavailable
        );
        assert_eq!(out_reason(&path).as_deref(), Some("no credit"));
        // The user clears it after buying credits.
        assert!(clear_at(&path, now + TimeDelta::hours(1))?);
        assert_eq!(out_reason(&path), None);
        assert_eq!(
            provider_state(&read_provider(&path), later),
            ProviderState::Available
        );
        assert!(!clear_at(&path, later)?);
        record_out(&path, None, now + TimeDelta::days(2))?;
        record_provider_success(&path, later, "kenari/m", 5)?;
        let cache = read_provider(&path);
        assert_eq!(provider_state(&cache, later), ProviderState::Available);
        // No balance says nothing about the daily capacity.
        assert!(cache.samples.is_empty());
        Ok(())
    }

    const NO_CREDITS: &str = "This request requires more credits, or fewer max_tokens. You requested up to 256000 tokens, but can only afford 35609. To increase, visit https://openrouter.ai/settings/credits and add more credits";
    const DAILY_CALLS: &str = "25/25 free calls used today. Cap is per account, not per model (model=\"nvidia/nemotron-3-ultra-550b-a55b\"). 25 more at 00:00 UTC, or $5 raises it to 50/day.";

    #[test]
    fn openrouter_free_and_paid_limits_recover_independently() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let config = Config {
            home: dir.path().to_owned(),
            config_dir: Some(dir.path().to_owned()),
            ..Config::default()
        };
        let now = at("2026-12-28T10:00:00Z");
        let paid = "openrouter/vendor/a";
        let free = "openrouter/vendor/a:free";
        let state = |id| ProviderStatus::for_model(&config, id, now).unwrap();
        record_provider_out(&config, paid, Some(NO_CREDITS), now)?;
        assert_eq!(state("openrouter/vendor/b"), ProviderState::Unavailable);
        assert_eq!(state(free), ProviderState::Available);
        assert_eq!(provider_out_reason(&config, free), None);

        assert!(ProviderStatus::limit_error(DAILY_CALLS));
        let reset = ProviderStatus::limit_return_time(DAILY_CALLS, now);
        record_provider_limit(&config, free, reset, now)?;
        assert_eq!(
            state("openrouter/vendor/b:free#high"),
            ProviderState::Until(reset.unwrap())
        );
        assert_eq!(state(paid), ProviderState::Unavailable);
        record_provider_outcome(
            &config,
            dir.path(),
            "opencode",
            Some(free),
            false,
            false,
            Some(5),
            now + TimeDelta::seconds(1),
        )?;
        assert_eq!(state(free), ProviderState::Available);
        assert_eq!(
            provider_out_reason(&config, paid).as_deref(),
            Some(NO_CREDITS)
        );
        assert_eq!(state(paid), ProviderState::Unavailable);
        Ok(())
    }

    #[test]
    fn the_openrouter_free_pool_cache_has_a_name_windows_accepts() {
        let key = model_cache_key("openrouter/vendor/a:free").unwrap();
        let path = provider_path(Path::new("cache"), key);
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(!name.contains(['<', '>', ':', '"', '/', '\\', '|', '?', '*']));
        assert_eq!(model_provider(&format!("{key}/model")), None);
    }

    #[test]
    fn a_free_pool_limit_shows_in_the_providers_and_the_note() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let config = Config {
            home: dir.path().to_owned(),
            config_dir: Some(dir.path().to_owned()),
            ..Config::default()
        };
        let now = Utc::now();
        let free = "openrouter/vendor/a:free";
        record_provider_limit(&config, free, None, now)?;
        record_provider_outcome(
            &config,
            dir.path(),
            "opencode",
            Some(free),
            true,
            false,
            None,
            now,
        )?;
        let note = std::fs::read_to_string(dir.path().join("agents/opencode.md"))?;
        assert!(
            note.contains("OpenCode provider `openrouter:free`"),
            "{note}"
        );

        let status = provider_status(
            &config,
            &opencode::Models::default(),
            &ProviderOverrides::default(),
            OPENROUTER_FREE.to_owned(),
            now,
        );
        assert_eq!(status.name, "openrouter:free");
        assert_eq!(status.samples, 1);
        assert!(matches!(status.state, ProviderState::Until(_)));
        Ok(())
    }

    #[test]
    fn payment_required_marks_a_balance_failure() {
        assert!(ProviderStatus::limit_error("HTTP 402"));
        assert!(out_of_balance("Payment Required"));
    }

    #[test]
    fn a_refusal_limits_until_the_time_its_message_gives() {
        let now = at("2026-12-28T10:00:00Z");
        let midnight = at("2026-12-29T00:00:00Z");
        let until = |text: &str| ProviderStatus::limit_return_time(text, now);
        assert_eq!(until(DAILY_CALLS), Some(midnight));
        assert_eq!(
            until("25 more at 14:30 UTC"),
            Some(at("2026-12-28T14:30:00Z"))
        );
        assert_eq!(
            until("resets at 09:00 UTC."),
            Some(at("2026-12-29T09:00:00Z"))
        );
        assert_eq!(until("Daily limit reached"), Some(midnight));
        assert_eq!(until("Payment required"), None);
        assert_eq!(until("at 99:99 UTC, at UTC, at é"), None);
        assert!(out_of_balance(NO_CREDITS));
        assert!(!out_of_balance(DAILY_CALLS));
        assert_eq!(until(NO_CREDITS), None, "no credits: no reset at all");
    }

    #[test]
    fn a_refusal_reason_is_short_and_has_no_links() {
        assert_eq!(
            refusal_reason(NO_CREDITS).unwrap(),
            "This request requires more credits, or fewer max_tokens. You requested up to 256000 tokens, but can only afford 35609.…"
        );
        let daily = refusal_reason(DAILY_CALLS).unwrap();
        assert!(daily.starts_with("25/25 free calls used today."), "{daily}");
        assert!(daily.chars().count() <= REASON_CHARS, "{daily}");
        assert_eq!(
            refusal_reason("see\u{1b}\nopenrouter.ai/credits (https://x.test) now").unwrap(),
            "see now"
        );
        let long = refusal_reason(&"é".repeat(500)).unwrap();
        assert_eq!(long.chars().count(), REASON_CHARS);
        let full = format!("{} more", "a".repeat(REASON_CHARS));
        assert_eq!(refusal_reason(&full).unwrap().chars().count(), REASON_CHARS);
        assert_eq!(refusal_reason(" https://x.test "), None);
    }

    #[test]
    fn provider_state_and_capacity_follow_failures_and_successes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = provider_path(dir.path(), "fakeprov");
        let now = at("2026-12-12T10:00:00Z");
        record_limit_sample(&path, now, Some(now + TimeDelta::minutes(5)), Some(20))?;
        assert_eq!(
            provider_state(&read_provider(&path), now),
            ProviderState::Until(now + TimeDelta::minutes(5))
        );
        record_limit_sample(&path, now + TimeDelta::seconds(1), None, Some(100))?;
        assert_eq!(
            provider_state(&read_provider(&path), now),
            ProviderState::Until(now + TimeDelta::seconds(1) + PROVIDER_DEFAULT_WAIT)
        );
        record_provider_success(&path, now + TimeDelta::seconds(2), "fakeprov/m1", 30)?;
        let cache = read_provider(&path);
        assert_eq!(provider_state(&cache, now), ProviderState::Available);
        assert_eq!(
            opencode::median(
                &cache
                    .samples
                    .iter()
                    .map(|sample| sample.tokens)
                    .collect::<Vec<_>>()
            ),
            Some(60)
        );
        assert_eq!(cache.handled.unwrap().tokens, 30);
        std::fs::write(&path, "not json")?;
        assert_eq!(
            provider_state(&read_provider(&path), now),
            ProviderState::Available
        );
        Ok(())
    }

    /// 01:00 local time, far from the daily reset that caps a doubled wait.
    fn early_in_the_day() -> DateTime<Utc> {
        let now = at("2026-12-12T10:00:00Z").with_timezone(&Local);
        next_day(now).unwrap() + TimeDelta::hours(1)
    }

    #[test]
    fn a_second_failure_after_expiry_doubles_the_wait() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = provider_path(dir.path(), "fakeprov");
        let first = early_in_the_day();
        let wait = TimeDelta::minutes(5);
        record_limit_sample(&path, first, Some(first + wait), None)?;
        let second = first + TimeDelta::minutes(6);
        record_limit_sample(&path, second, Some(second + wait), None)?;
        assert_eq!(read_provider(&path).until, Some(second + wait * 2));
        // While the mark is in force, another failure neither doubles nor shortens it.
        let forced = second + TimeDelta::minutes(1);
        record_limit_sample(&path, forced, Some(forced + wait), None)?;
        assert_eq!(read_provider(&path).until, Some(second + wait * 2));
        let third = second + TimeDelta::minutes(11);
        record_limit_sample(&path, third, Some(third + wait), None)?;
        assert_eq!(read_provider(&path).until, Some(third + wait * 4));
        // Long after the mark expired, the message's own time is used again.
        let later = third + TimeDelta::hours(3);
        record_limit_sample(&path, later, Some(later + wait), None)?;
        assert_eq!(read_provider(&path).until, Some(later + wait));
        Ok(())
    }

    #[test]
    fn a_doubled_wait_is_capped_at_the_daily_reset() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = provider_path(dir.path(), "fakeprov");
        let now = at("2026-12-12T10:00:00Z").with_timezone(&Local);
        let reset = next_day(now).unwrap();
        let wait = TimeDelta::hours(2);
        let first = reset - TimeDelta::hours(3);
        record_limit_sample(&path, first, Some(first + wait), None)?;
        let second = reset - TimeDelta::minutes(50);
        record_limit_sample(&path, second, Some(second + TimeDelta::minutes(5)), None)?;
        assert_eq!(read_provider(&path).until, Some(reset));

        // A message that names a later time is never shortened by the cap.
        let third = reset + TimeDelta::minutes(1);
        let stated = third + TimeDelta::hours(30);
        record_limit_sample(&path, third, Some(stated), None)?;
        assert_eq!(read_provider(&path).until, Some(stated));
        Ok(())
    }

    #[test]
    fn a_success_resets_the_streak_and_the_failed_mark() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = provider_path(dir.path(), "fakeprov");
        let first = early_in_the_day();
        let wait = TimeDelta::minutes(5);
        record_limit_sample(&path, first, Some(first + wait), None)?;
        let second = first + TimeDelta::minutes(6);
        record_limit_sample(&path, second, Some(second + wait), None)?;
        record_provider_success(&path, second + TimeDelta::minutes(11), "fakeprov/m1", 1)?;
        assert!(read_provider(&path).limited_at.is_none());
        let third = second + TimeDelta::minutes(12);
        record_limit_sample(&path, third, Some(third + wait), None)?;
        assert_eq!(read_provider(&path).until, Some(third + wait));
        Ok(())
    }

    #[test]
    fn a_cache_without_a_stored_wait_loads_and_doubles() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = provider_path(dir.path(), "fakeprov");
        let first = early_in_the_day();
        let old = serde_json::json!({
            "limited_at": first,
            "until": first + TimeDelta::minutes(10),
            "cleared_at": null,
            "samples": [],
            "handled": null,
        });
        std::fs::write(&path, serde_json::to_vec(&old)?)?;
        let second = first + TimeDelta::minutes(15);
        assert_eq!(
            provider_state(&read_provider(&path), second),
            ProviderState::Available
        );
        record_limit_sample(&path, second, Some(second + TimeDelta::minutes(10)), None)?;
        assert_eq!(
            read_provider(&path).until,
            Some(second + TimeDelta::minutes(20))
        );
        Ok(())
    }

    #[test]
    fn a_repeated_limit_returns_the_mark_that_was_set() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = provider_path(dir.path(), "fakeprov");
        let first = early_in_the_day();
        let wait = TimeDelta::minutes(5);
        record_mark(&path, first, Some(first + wait))?;
        let second = first + TimeDelta::minutes(6);
        assert_eq!(
            record_mark(&path, second, Some(second + wait))?,
            Some(second + wait * 2)
        );
        Ok(())
    }

    #[test]
    fn a_repeated_free_limit_doubles_the_wait_until_a_success() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(CACHE);
        let first = early_in_the_day();
        let wait = TimeDelta::minutes(5);
        let hit = |now: DateTime<Utc>| record_limit(&path, now, Some(now + wait));
        assert_eq!(hit(first)?.0, Some(first + wait));
        let second = first + TimeDelta::minutes(6);
        assert_eq!(hit(second)?.0, Some(second + wait * 2));
        // A hit while the mark is in force reports that mark and takes no sample.
        let forced = hit(second + TimeDelta::minutes(1))?;
        assert_eq!(forced.0, Some(second + wait * 2));
        assert!(forced.1.is_none());
        let third = second + TimeDelta::minutes(11);
        assert_eq!(hit(third)?.0, Some(third + wait * 4));
        record_success(&path, third + TimeDelta::minutes(21))?;
        let fourth = third + TimeDelta::minutes(22);
        assert_eq!(hit(fourth)?.0, Some(fourth + wait));
        Ok(())
    }

    #[test]
    fn a_free_limit_cache_without_a_stored_wait_loads_and_doubles() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(CACHE);
        let first = early_in_the_day();
        let old = serde_json::json!({
            "hit_at": first,
            "limited_until": first + TimeDelta::minutes(10),
        });
        std::fs::write(&path, serde_json::to_vec(&old)?)?;
        let second = first + TimeDelta::minutes(15);
        let (mark, _) = record_limit(&path, second, Some(second + TimeDelta::minutes(10)))?;
        assert_eq!(mark, Some(second + TimeDelta::minutes(20)));
        Ok(())
    }

    #[test]
    fn a_provider_row_says_the_last_try_failed_after_the_mark_expires() {
        let now = at("2026-12-13T10:00:00Z");
        let mut status = ProviderStatus::for_test("groq", ProviderState::Available);
        assert_eq!(status.availability(now), (true, "unknown".to_owned()));
        status.last_try_failed = true;
        assert_eq!(
            status.availability(now),
            (true, "Last try failed · unknown".to_owned())
        );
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
        let sample = record_limit(&path, hit, None)?.1.expect("new limit hit");
        sample.store_reading(&path, Some(2 * baseline))?;
        assert_eq!(read_cached(&path, hit).windows[0].used, Reading::Unknown);
        Ok(())
    }

    #[test]
    fn a_provider_window_marks_only_its_own_provider() {
        use ProviderState::{Available, Unavailable, Until};
        let now = at("2026-12-13T10:00:00Z");
        let available = ProviderStatus::for_test("groq", Available).window(now);
        assert_eq!(available.name, "Free (groq)");
        assert_eq!(available.used, Reading::Unknown);
        assert_eq!(available.resets_at, None);

        let until = now + TimeDelta::minutes(40);
        let limited = ProviderStatus::for_test("nvidia", Until(until)).window(now);
        assert_eq!(limited.name, "Free (nvidia)");
        assert_eq!(limited.used, Reading::Limited);
        assert_eq!(limited.resets_at, Some(until));

        let gone = ProviderStatus::for_test("cheapllm", Unavailable).window(now);
        assert_eq!(gone.used, Reading::Limited);
        assert_eq!(gone.resets_at, None);
        // A cooldown that already passed reads as available again.
        let back =
            ProviderStatus::for_test("nvidia", Until(now - TimeDelta::minutes(1))).window(now);
        assert_eq!(back.used, Reading::Unknown);
        assert_eq!(back.resets_at, None);
    }

    #[test]
    fn a_briefing_window_names_the_tokens_an_available_provider_handled_today() {
        use ProviderState::{Available, Until};
        let now = at("2026-12-13T10:00:00Z");
        let mut nvidia = ProviderStatus::for_test("nvidia", Available);
        nvidia.tokens = 1_200_000;
        let window = nvidia.briefing_window(now);
        assert_eq!(window.name, "Free (nvidia) 1.2M today");
        assert_eq!(window.used, Reading::Unknown);

        // No tokens today: the name stays bare, as `window` gives it.
        let quiet = ProviderStatus::for_test("groq", Available).briefing_window(now);
        assert_eq!(quiet.name, "Free (groq)");

        // A limited provider reads as limited, with no tokens in the name.
        let mut limited = ProviderStatus::for_test("nvidia", Until(now + TimeDelta::minutes(40)));
        limited.tokens = 1_200_000;
        let limited = limited.briefing_window(now);
        assert_eq!(limited.name, "Free (nvidia)");
        assert_eq!(limited.used, Reading::Limited);

        // `window`, which quota displays use, never carries the tokens.
        assert_eq!(nvidia.window(now).name, "Free (nvidia)");
    }
}
