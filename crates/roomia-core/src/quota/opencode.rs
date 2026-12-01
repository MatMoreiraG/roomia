use std::{env, path::PathBuf, process::Command, time::Duration};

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

pub(crate) fn opencode_limited(config: &Config, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    read_json::<Cache>(&path(config))
        .ok()?
        .limited_until
        .filter(|until| *until > now)
}

pub fn read_opencode(config: &Config, now: DateTime<Utc>) -> Quota {
    let cache = read_json::<Cache>(&path(config)).unwrap_or_default();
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
        if let Some(used) =
            stats(config, since, now).and_then(|tokens| tokens.checked_sub(baseline))
        {
            window.used = Reading::Estimate((100.0 * used as f64 / allowance).min(100.0) as f32);
            window.read_at = Some(now);
        } else {
            error = Some("OpenCode stats unavailable or changed");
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
    edit_json(&path(config), |cache: &mut Cache| {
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
        edit_json(&path(config), |cache: &mut Cache| {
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
                    if cache.allowances.len() > SAMPLES {
                        cache.allowances.remove(0);
                    }
                } else if baseline.is_some_and(|baseline| total < baseline) {
                    cache.allowances.clear();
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
