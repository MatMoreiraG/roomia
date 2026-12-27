//! The leader's own readings over time and the burn rate per hour they show.
//!
//! The quota caches keep only an account's latest reading. Each time roomia sees a newer reading of
//! the leader's account (status line, briefing, posture reminder, estimate) it appends it here, one
//! JSON line per window, under `$XDG_CACHE_HOME/roomia/readings/`. The rate of a window is the rise
//! of its percent over the last [`LOOKBACK`] of the current period, per hour.

use roomia_platform::fs::FileLock as _;
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

use crate::quota::{Quota, Reading, Window, cache_dir};

/// How far back the rate looks.
pub const LOOKBACK_HOURS: i64 = 3;
/// The shortest span of readings that gives a rate.
pub const MIN_SPAN_MINUTES: i64 = 20;
/// Reset times that differ by less than this belong to the same period (Codex reports a
/// countdown, so its reset time moves a little between readings).
const SAME_PERIOD_MINUTES: i64 = 10;
/// Lines kept when the file is trimmed, and the size that triggers a trim.
#[cfg(not(test))]
const KEEP: usize = 1_000;
#[cfg(not(test))]
const TRIM_AT: usize = 2_000;
#[cfg(test)]
const KEEP: usize = 10;
#[cfg(test)]
const TRIM_AT: usize = 20;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Sample {
    pub at: DateTime<Utc>,
    pub window: String,
    pub used: f32,
    #[serde(default)]
    pub resets_at: Option<DateTime<Utc>>,
    /// When Roomia took the reading. `at` is the provider's own event time, which can be
    /// older than a reading that was just captured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captured: Option<DateTime<Utc>>,
    /// Only status-line readings carry a session. A first report can seed a baseline
    /// without proving that the session spent anything since the last reading.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leader: Option<LeaderReading>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LeaderReading {
    pub session: String,
    pub activity: bool,
}

pub(crate) fn sample(window: &Window) -> Option<Sample> {
    let used = match window.used {
        Reading::Exact(used) | Reading::Estimate(used) => used,
        _ => return None,
    };
    Some(Sample {
        at: window.read_at?,
        window: window.name.clone(),
        used,
        resets_at: window.resets_at,
        captured: None,
        leader: None,
    })
}

/// The history file of the account whose config dir is `dir` (the adapter's default when `None`).
pub fn path(home: &Path, adapter: &str, dir: Option<&Path>) -> PathBuf {
    path_for_key(home, adapter, &crate::leader_usage::account_key(dir))
}

pub(crate) fn path_for_key(home: &Path, adapter: &str, key: &str) -> PathBuf {
    cache_dir(home)
        .join("readings")
        .join(format!("{adapter}-{key}.jsonl"))
}

pub fn load(path: &Path) -> Vec<Sample> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// Append the windows of `quota` read after the newest sample already kept for them.
/// The status line and the MCP server both record, so the read, append and trim run under a lock
/// on the readings folder; otherwise a sample is appended twice or a trim drops another's append.
pub fn record(path: &Path, quota: &Quota) -> anyhow::Result<()> {
    record_samples(path, quota, None)
}

pub(crate) fn record_leader(
    path: &Path,
    quota: &Quota,
    session_id: &str,
    at: DateTime<Utc>,
    activity: bool,
) -> anyhow::Result<()> {
    let leader = LeaderReading {
        session: crate::state::digest(session_id.as_bytes()),
        activity,
    };
    record_samples(path, quota, Some((at, leader)))
}

fn record_samples(
    path: &Path,
    quota: &Quota,
    leader: Option<(DateTime<Utc>, LeaderReading)>,
) -> anyhow::Result<()> {
    if !quota.windows.iter().any(|window| sample(window).is_some()) {
        return Ok(());
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let lock = roomia_platform::fs::open_dir_lock(parent)?;
    lock.lock_file()?;
    let _guard = crate::state::UnlockOnDrop(lock);
    let old = load(path);
    let new: Vec<_> = quota
        .windows
        .iter()
        .filter_map(sample)
        .map(|mut sample| {
            if let Some((at, reading)) = &leader
                && sample.at == *at
            {
                sample.leader = Some(reading.clone());
            }
            sample
        })
        .filter(|sample| {
            old.iter()
                .filter(|kept| kept.window == sample.window)
                .all(|kept| kept.at < sample.at)
        })
        .collect();
    if new.is_empty() {
        return Ok(());
    }
    if old.len() + new.len() > TRIM_AT {
        let kept = old.len() + new.len() - KEEP;
        let text: String = old
            .iter()
            .chain(&new)
            .skip(kept)
            .filter_map(|sample| serde_json::to_string(sample).ok())
            .map(|line| line + "\n")
            .collect();
        return crate::room::atomic_write(path, text.as_bytes());
    }
    let text: String = new
        .iter()
        .filter_map(|sample| serde_json::to_string(sample).ok())
        .map(|line| line + "\n")
        .collect();
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?
        .write_all(text.as_bytes())?;
    Ok(())
}

pub(crate) fn same_period(a: Option<DateTime<Utc>>, b: Option<DateTime<Utc>>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => (a - b).abs() < TimeDelta::minutes(SAME_PERIOD_MINUTES),
        (None, None) => true,
        _ => false,
    }
}

/// Percent of `window` used per hour over the last [`LOOKBACK_HOURS`] of its current period,
/// from `samples` and the window's own reading. `None` without two readings at least
/// [`MIN_SPAN_MINUTES`] apart, or once the window has reset.
pub fn rate(samples: &[Sample], window: &Window, now: DateTime<Utc>) -> Option<f64> {
    if window.resets_at.is_some_and(|reset| reset <= now) {
        return None;
    }
    let current = sample(window);
    let period: Vec<_> = samples
        .iter()
        .chain(current.as_ref())
        .filter(|sample| sample.window == window.name)
        .filter(|sample| same_period(sample.resets_at, window.resets_at))
        .filter(|sample| sample.at <= now && now - sample.at <= TimeDelta::hours(LOOKBACK_HOURS))
        .collect();
    let first = period.iter().min_by_key(|sample| sample.at)?;
    let last = period.iter().max_by_key(|sample| sample.at)?;
    let span = last.at - first.at;
    if span < TimeDelta::minutes(MIN_SPAN_MINUTES) {
        return None;
    }
    let hours = span.num_seconds() as f64 / 3600.0;
    Some((f64::from(last.used - first.used) / hours).max(0.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quota::Limits;

    fn now() -> DateTime<Utc> {
        "2026-12-03T12:00:00Z".parse().unwrap()
    }

    fn window(name: &str, used: f32, read_ago: i64, reset_in: i64) -> Window {
        Window {
            name: name.into(),
            used: Reading::Exact(used),
            resets_at: Some(now() + TimeDelta::minutes(reset_in)),
            read_at: Some(now() - TimeDelta::minutes(read_ago)),
            credits: None,
        }
    }

    fn quota(windows: Vec<Window>) -> Quota {
        Quota {
            agent: "claude2".into(),
            windows,
            limits: Limits::default(),
            plan: None,
            error: None,
        }
    }

    #[test]
    fn records_newer_readings_once_and_reads_the_rate_per_hour() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("readings.jsonl");
        record(&path, &quota(vec![window("5 h", 40.0, 60, 120)])).unwrap();
        // The same reading again adds nothing.
        record(&path, &quota(vec![window("5 h", 40.0, 60, 120)])).unwrap();
        record(&path, &quota(vec![window("5 h", 52.0, 30, 121)])).unwrap();
        let samples = load(&path);
        assert_eq!(samples.len(), 2);
        // 40% an hour ago, 61% now: 21 points in one hour.
        let current = window("5 h", 61.0, 0, 120);
        let rate = rate(&samples, &current, now()).unwrap();
        assert!((rate - 21.0).abs() < 0.01, "{rate}");
    }

    #[test]
    fn concurrent_records_keep_each_sample_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("readings.jsonl");
        for round in 0..15 {
            std::thread::scope(|threads| {
                for _ in 0..8 {
                    threads.spawn(|| {
                        let reading = window("5 h", round as f32, 60 - round, 120);
                        record(&path, &quota(vec![reading])).unwrap();
                    });
                }
            });
        }
        // 15 distinct readings, each kept once, trimmed to KEEP after passing TRIM_AT.
        let samples = load(&path);
        let mut used: Vec<_> = samples.iter().map(|sample| sample.used as i64).collect();
        used.dedup();
        assert_eq!(used.len(), samples.len(), "{samples:?}");
        assert_eq!(*used.last().unwrap(), 14);
    }

    #[test]
    fn needs_two_readings_of_the_same_period_far_enough_apart() {
        let current = window("5 h", 30.0, 0, 200);
        let near = sample(&window("5 h", 25.0, 10, 200)).unwrap();
        assert_eq!(rate(&[near], &current, now()), None);
        // A reading from before the last reset belongs to another period.
        let before_reset = sample(&window("5 h", 90.0, 120, -60)).unwrap();
        assert_eq!(rate(&[before_reset], &current, now()), None);
        // Older than the lookback.
        let old = sample(&window("5 h", 5.0, 4 * 60, 200)).unwrap();
        assert_eq!(rate(&[old], &current, now()), None);
        let weekly = sample(&window("Weekly", 20.0, 90, 3 * 24 * 60)).unwrap();
        let rate = rate(&[weekly], &window("Weekly", 23.0, 0, 3 * 24 * 60), now()).unwrap();
        assert!((rate - 2.0).abs() < 0.01, "{rate}");
    }

    #[test]
    fn trims_the_file_to_the_newest_readings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("readings.jsonl");
        for minute in (0..TRIM_AT as i64 + 1).rev() {
            record(&path, &quota(vec![window("5 h", 1.0, minute, 300)])).unwrap();
        }
        let samples = load(&path);
        assert_eq!(samples.len(), KEEP);
        assert_eq!(samples.last().unwrap().at, now());
    }
}
