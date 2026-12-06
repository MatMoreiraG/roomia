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

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeDelta;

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
