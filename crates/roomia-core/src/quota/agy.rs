use std::{io, path::Path, process::Command, time::Duration};

use anyhow::{Context, Result};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Quota, Reading, Window, cache_dir, latest_in, quota, timestamp};
use crate::{
    adapter::{Usage, capture},
    state::{edit_json, read_json},
};

#[allow(
    dead_code,
    reason = "The preflight API is wired by the quota caller separately"
)]
mod cost;

#[allow(
    unused_imports,
    reason = "The quota caller will expose the preflight API"
)]
pub use cost::{CostRange, Fit, Thinking, estimate_call_cost, fits};

const CACHE: &str = "agy-quota.json";
pub(super) const READ_INTERVAL: TimeDelta = TimeDelta::hours(6);
// Paid plans (AI Pro and Ultra) have a rolling 5 h window instead of the free weekly one.
const FIVE_HOUR_READ_INTERVAL: TimeDelta = TimeDelta::hours(1);
const FIVE_HOUR_WINDOW: TimeDelta = TimeDelta::hours(6);
const RETRY_INTERVAL: TimeDelta = TimeDelta::minutes(10);
const CALLS_PER_READ: u64 = 8;
// The low-effort probe itself spends about one weekly point.
const MIN_PROBE_HEADROOM: f64 = 5.0;
const PROMPT: &str = "Use your swarm tool with action \"models\". Reply with ONLY the raw JSON it returned, nothing else, minified on one line, keeping only the quotas object.";
pub const LIMITED_MESSAGE: &str =
    "Try gemini_handoff. Gemini chat has a separate limit from the agy CLI.";

/// The window kind is read from how far away the reset is: a reset within hours is the 5 h window
/// of a paid plan, a reset days away is the weekly window of the free plan (and AI Plus).
fn five_hour(read_at: DateTime<Utc>, resets_at: DateTime<Utc>) -> bool {
    resets_at - read_at <= FIVE_HOUR_WINDOW
}

fn window_name(five_hour: bool) -> &'static str {
    if five_hour { "5 h" } else { "Weekly" }
}

/// How long a reading of this kind stays fresh; `quota.rs` uses it for the stale-reading check.
pub(super) fn read_interval(window: &str) -> TimeDelta {
    if window == "5 h" {
        FIVE_HOUR_READ_INTERVAL
    } else {
        READ_INTERVAL
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Observation {
    remaining: f64,
    resets_at: DateTime<Utc>,
    read_at: DateTime<Utc>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default)]
struct Cache {
    reading: Option<Observation>,
    last_attempt: Option<DateTime<Utc>>,
    refusal: Option<Refusal>,
    calls: u64,
    input: u64,
    output: u64,
    extra_input: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Refusal {
    read_at: DateTime<Utc>,
    resets_at: Option<DateTime<Utc>>,
}

impl Cache {
    fn extra_input(&self) -> u64 {
        // Older caches only have totals. Approximate by removing one base prompt per call.
        self.extra_input
            .unwrap_or_else(|| cost::extra_input(self.input, self.calls))
    }

    fn status(&self, legacy: Option<Refusal>, now: DateTime<Utc>) -> Quota {
        let reading = self.reading.as_ref();
        let refusal = self
            .refusal
            .iter()
            .chain(legacy.iter())
            .max_by_key(|refusal| refusal.read_at)
            .filter(|refusal| reading.is_none_or(|reading| refusal.read_at > reading.read_at));
        let limited_until = refusal
            .and_then(|refusal| refusal.resets_at)
            .filter(|reset| *reset > now);
        let (used, resets_at, read_at) = if let Some(reset) = limited_until {
            (
                Reading::Limited,
                Some(reset),
                refusal.map(|refusal| refusal.read_at),
            )
        } else if let Some(reading) = reading.filter(|reading| reading.resets_at > now) {
            let used = 100.0 - reading.remaining;
            let usage = if reading.remaining == 0.0 {
                Reading::Limited
            } else if self.calls == 0 {
                Reading::Exact(used as f32)
            } else {
                let cost = cost::points(self.calls, self.extra_input(), self.output);
                Reading::Estimate((used + cost).min(100.0) as f32)
            };
            (usage, Some(reading.resets_at), Some(reading.read_at))
        } else {
            (
                Reading::Unknown,
                reading.map(|reading| reading.resets_at),
                reading.map(|reading| reading.read_at),
            )
        };
        let paid = match (read_at, resets_at) {
            (Some(read_at), Some(resets_at)) => five_hour(read_at, resets_at),
            _ => false,
        };
        quota(
            "agy",
            vec![Window {
                name: window_name(paid).into(),
                used,
                resets_at,
                read_at,
                credits: None,
            }],
            paid.then(|| "AI Pro or Ultra".to_owned()),
            match used {
                Reading::Limited => Some(LIMITED_MESSAGE),
                Reading::Unknown => Some("No current agy quota reading"),
                _ => None,
            },
        )
    }
}

fn legacy_refusal(cache: &Path, room: &Path) -> Option<Refusal> {
    [room, cache]
        .into_iter()
        .filter_map(|dir| {
            latest_in(&dir.join(CACHE), |event| {
                event["status"].as_u64() == Some(429) && timestamp(&event["resets_at"]).is_some()
            })
        })
        .filter_map(|(event, read_at)| {
            Some(Refusal {
                resets_at: timestamp(&event["resets_at"]),
                read_at: read_at?,
            })
        })
        .max_by_key(|refusal| refusal.read_at)
}

pub fn read_agy(home: &Path, room: &Path, now: DateTime<Utc>) -> Quota {
    let cache = cache_dir(home);
    read_agy_cached(&cache, room, now)
}

fn read_agy_cached(cache: &Path, room: &Path, now: DateTime<Utc>) -> Quota {
    let state = read_json::<Cache>(&cache.join(CACHE)).unwrap_or_default();
    state.status(legacy_refusal(cache, room), now)
}

pub fn refresh_agy(home: &Path, room: &Path) {
    let _ = update(&cache_dir(home), room, Utc::now(), None, None, probe);
}

/// A manual refresh: reads the quota now, even under the five point guard, the retry interval or
/// an old refusal. Used after a plan change, when the cached reading no longer describes the plan.
pub fn refresh_agy_forced(home: &Path, room: &Path) -> Result<()> {
    update_inner(&cache_dir(home), room, Utc::now(), None, None, true, probe)
}

pub(crate) fn record_agy(
    home: &Path,
    room: &Path,
    usage: Usage,
    refused: Option<Option<DateTime<Utc>>>,
) {
    let _ = update(
        &cache_dir(home),
        room,
        Utc::now(),
        Some(usage),
        refused,
        probe,
    );
}

fn update(
    cache: &Path,
    room: &Path,
    now: DateTime<Utc>,
    usage: Option<Usage>,
    refused: Option<Option<DateTime<Utc>>>,
    read: impl FnOnce() -> Result<(f64, DateTime<Utc>)>,
) -> Result<()> {
    update_inner(cache, room, now, usage, refused, false, read)
}

fn update_inner(
    cache: &Path,
    room: &Path,
    now: DateTime<Utc>,
    usage: Option<Usage>,
    refused: Option<Option<DateTime<Utc>>>,
    force: bool,
    read: impl FnOnce() -> Result<(f64, DateTime<Utc>)>,
) -> Result<()> {
    let path = cache.join(CACHE);
    let legacy = legacy_refusal(cache, room);
    let claim = edit_json(&path, |state: &mut Cache| {
        if let Some(legacy) = legacy
            && state
                .refusal
                .as_ref()
                .is_none_or(|old| old.read_at < legacy.read_at)
        {
            state.refusal = Some(legacy);
        }
        if let Some(usage) = usage {
            state.extra_input = Some(
                state
                    .extra_input()
                    .saturating_add(cost::extra_input(usage.input_tokens, 1)),
            );
            state.calls = state.calls.saturating_add(1);
            state.input = state.input.saturating_add(usage.input_tokens);
            state.output = state.output.saturating_add(usage.output_tokens);
        }
        let new_refusal = refused.is_some()
            && state.refusal.as_ref().is_none_or(|previous| {
                state
                    .reading
                    .as_ref()
                    .is_some_and(|reading| reading.read_at > previous.read_at)
                    || now - previous.read_at >= RETRY_INTERVAL
            });
        if let Some(reset) = refused {
            let reset = reset.or_else(|| {
                state
                    .refusal
                    .as_ref()
                    .and_then(|previous| previous.resets_at)
                    .filter(|reset| *reset > now)
            });
            state.refusal = Some(Refusal {
                read_at: now,
                resets_at: reset,
            });
        }
        if !force
            && state.reading.as_ref().is_some_and(|reading| {
                reading.resets_at > now && reading.remaining < MIN_PROBE_HEADROOM
            })
        {
            return Ok(None);
        }
        let due = force
            || state.reading.as_ref().is_none_or(|reading| {
                let name = window_name(five_hour(reading.read_at, reading.resets_at));
                reading.resets_at <= now || now - reading.read_at >= read_interval(name)
            })
            || state.calls >= CALLS_PER_READ;
        let recent_attempt = state
            .last_attempt
            .is_some_and(|attempt| now - attempt < RETRY_INTERVAL);
        let attempted_since_reading = state.last_attempt.is_some_and(|attempt| {
            state
                .reading
                .as_ref()
                .is_none_or(|reading| attempt > reading.read_at)
        });
        if (!new_refusal && !due) || (!force && recent_attempt && attempted_since_reading) {
            return Ok(None);
        }
        state.last_attempt = Some(now);
        Ok(Some((
            state.calls,
            state.input,
            state.output,
            state.extra_input(),
        )))
    })?;
    if let Some((calls, input, output, extra_input)) = claim {
        let (remaining, resets_at) = read()?;
        edit_json(&path, |state: &mut Cache| {
            if state.last_attempt == Some(now) {
                state.reading = Some(Observation {
                    remaining,
                    resets_at,
                    read_at: now,
                });
                state.calls = state.calls.saturating_sub(calls);
                state.input = state.input.saturating_sub(input);
                state.output = state.output.saturating_sub(output);
                if let Some(total) = &mut state.extra_input {
                    *total = total.saturating_sub(extra_input);
                }
            }
            Ok(())
        })?;
    }
    Ok(())
}

fn probe() -> Result<(f64, DateTime<Utc>)> {
    let mut cmd = Command::new("agy");
    cmd.current_dir("/tmp")
        .args(["-p", PROMPT, "--effort", "low"]);
    let output = capture(cmd, Duration::from_secs(120))?;
    if !output.status.success() {
        return Err(io::Error::other("agy quota command failed").into());
    }
    parse(&output.stdout).context("agy did not return a quota reading")
}

fn parse(bytes: &[u8]) -> Option<(f64, DateTime<Utc>)> {
    let text = std::str::from_utf8(bytes).ok()?;
    // The reply can be fenced or preceded by CLI status lines.
    text.match_indices('{').find_map(|(start, _)| {
        let value = serde_json::Deserializer::from_str(&text[start..])
            .into_iter::<Value>()
            .next()?
            .ok()?;
        value["quotas"]
            .as_object()?
            .values()
            .filter_map(|entry| {
                let remaining = &entry["quota_remaining"];
                let remaining = remaining.as_f64().or_else(|| {
                    remaining
                        .as_str()?
                        .trim()
                        .trim_end_matches('%')
                        .parse()
                        .ok()
                })?;
                (0.0..=100.0)
                    .contains(&remaining)
                    .then_some((remaining, timestamp(&entry["quota_resets"])?))
            })
            .min_by(|a, b| a.0.total_cmp(&b.0).then(b.1.cmp(&a.1)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, fs};

    const SAMPLE: &[u8] = include_bytes!("../../tests/fixtures/agy-quota.json");

    #[test]
    fn parses_swarm_fixture_and_uses_its_reset() {
        let output = [b"CLI status\n```json\n".as_slice(), SAMPLE, b"```\n"].concat();
        let (remaining, reset) = parse(&output).unwrap();
        assert_eq!(remaining, 94.0);
        assert_eq!(reset.to_rfc3339(), "2026-12-08T20:07:57+00:00");
        assert!(parse(br#"{"quotas":{"bad":{"quota_remaining":101,"quota_resets":0}}}"#).is_none());
    }

    #[test]
    fn a_paid_plan_reports_its_five_hour_window_and_refreshes_hourly() -> Result<()> {
        let paid = include_bytes!("../../tests/fixtures/agy-quota-paid.json");
        let (remaining, reset) = parse(paid).unwrap();
        assert_eq!(remaining, 99.0);
        assert_eq!(reset.to_rfc3339(), "2026-12-06T08:04:08+00:00");

        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let cache = room.join("cache");
        let start: DateTime<Utc> = "2026-12-06T03:05:00Z".parse()?;
        let probes = Cell::new(0);
        let read = || {
            probes.set(probes.get() + 1);
            Ok((remaining, reset))
        };
        update(&cache, room, start, None, None, read)?;
        let quota = read_agy_cached(&cache, room, start);
        assert_eq!(quota.windows[0].name, "5 h");
        assert_eq!(quota.windows[0].used, Reading::Exact(1.0));
        assert_eq!(quota.plan.as_deref(), Some("AI Pro or Ultra"));
        update(
            &cache,
            room,
            start + TimeDelta::minutes(59),
            None,
            None,
            read,
        )?;
        assert_eq!(probes.get(), 1);
        update(&cache, room, start + TimeDelta::hours(1), None, None, read)?;
        assert_eq!(probes.get(), 2);

        // The free plan keeps its weekly name and its six hour interval.
        let free = tempfile::tempdir()?;
        let cache = free.path().join("cache");
        let (_, week) = parse(SAMPLE).unwrap();
        update(&cache, free.path(), start, None, None, || Ok((94.0, week)))?;
        let quota = read_agy_cached(&cache, free.path(), start);
        assert_eq!(quota.windows[0].name, "Weekly");
        assert_eq!(quota.plan, None);
        Ok(())
    }

    #[test]
    fn a_forced_refresh_reads_the_quota_under_the_five_point_guard() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let cache = room.join("cache");
        let start: DateTime<Utc> = "2026-12-03T10:00:00Z".parse()?;
        let reset = parse(SAMPLE).unwrap().1;
        update(&cache, room, start, None, None, || Ok((4.0, reset)))?;
        let refused = start + TimeDelta::seconds(30);
        update(&cache, room, refused, None, Some(Some(reset)), || {
            anyhow::bail!("the guard must keep this probe from running")
        })?;
        assert_eq!(
            read_agy_cached(&cache, room, refused).windows[0].used,
            Reading::Limited
        );
        let now = start + TimeDelta::minutes(1);
        let (paid, _) = parse(include_bytes!("../../tests/fixtures/agy-quota-paid.json")).unwrap();
        let paid_reset = now + TimeDelta::hours(5);
        update_inner(&cache, room, now, None, None, true, || {
            Ok((paid, paid_reset))
        })?;
        let quota = read_agy_cached(&cache, room, now);
        assert_eq!(quota.windows[0].used, Reading::Exact(1.0));
        assert_eq!(quota.windows[0].name, "5 h");
        Ok(())
    }

    #[test]
    fn refreshes_after_eight_calls_six_hours_or_a_refusal() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let cache = room.join("cache");
        let start: DateTime<Utc> = "2026-12-01T17:20:00Z".parse()?;
        let reset = parse(SAMPLE).unwrap().1;
        let probes = Cell::new(0);
        let read = || {
            probes.set(probes.get() + 1);
            Ok(parse(SAMPLE).unwrap())
        };
        update(&cache, room, start, None, None, read)?;
        let window = |now| read_agy_cached(&cache, room, now).windows.remove(0);
        assert_eq!(window(start).used, Reading::Exact(6.0));
        assert_eq!(window(start).resets_at, Some(reset));
        assert!(window(start).label("agy", start).starts_with("94% (read "));
        let call = Usage {
            input_tokens: 19_000,
            cached_tokens: 0,
            output_tokens: 5_000,
        };
        let later = start + TimeDelta::hours(2);
        update(&cache, room, later, Some(call), None, read)?;
        assert_eq!(window(later).used, Reading::Estimate(9.0));
        assert_eq!(
            window(later).label("agy", later),
            "~91% (estimated, last read 2 h ago)"
        );
        for _ in 1..7 {
            update(&cache, room, later, Some(call), None, read)?;
        }
        assert_eq!(probes.get(), 1);
        update(&cache, room, later, Some(call), None, read)?;
        assert_eq!(probes.get(), 2);
        assert_eq!(window(later).used, Reading::Exact(6.0));

        let quick = later + TimeDelta::seconds(10);
        for _ in 0..8 {
            update(&cache, room, quick, Some(call), None, read)?;
        }
        assert_eq!(probes.get(), 3);
        let stale = quick + READ_INTERVAL;
        update(
            &cache,
            room,
            stale - TimeDelta::seconds(1),
            None,
            None,
            read,
        )?;
        assert_eq!(probes.get(), 3);
        update(&cache, room, stale, None, None, read)?;
        assert_eq!(probes.get(), 4);
        let refused = stale + TimeDelta::seconds(1);
        let forced = update(
            &cache,
            room,
            refused,
            Some(Usage::default()),
            Some(Some(reset)),
            || anyhow::bail!("fake probe refusal"),
        );
        assert!(forced.is_err());
        let limited = read_agy_cached(&cache, room, refused);
        assert_eq!(limited.windows[0].used, Reading::Limited);
        assert_eq!(limited.error.as_deref(), Some(LIMITED_MESSAGE));
        assert_eq!(window(reset).used, Reading::Unknown);
        Ok(())
    }

    #[test]
    fn skips_every_probe_trigger_below_five_until_the_reading_expires() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let cache = room.join("cache");
        let start: DateTime<Utc> = "2026-12-03T10:00:00Z".parse()?;
        let reset = parse(SAMPLE).unwrap().1;
        update(&cache, room, start, None, None, || Ok((4.99, reset)))?;

        let now = start + READ_INTERVAL;
        let no_probe = || panic!("a live reading under five points must prevent the probe");
        update(&cache, room, now, None, None, no_probe)?;
        for _ in 0..8 {
            update(&cache, room, now, Some(Usage::default()), None, no_probe)?;
        }
        update(&cache, room, now, None, Some(Some(reset)), no_probe)?;
        let limited = read_agy_cached(&cache, room, now);
        assert_eq!(limited.windows[0].used, Reading::Limited);
        assert_eq!(limited.error.as_deref(), Some(LIMITED_MESSAGE));

        let next_reset = reset + TimeDelta::days(7);
        update(&cache, room, reset, None, None, || Ok((5.0, next_reset)))?;
        let later = reset + READ_INTERVAL;
        update(&cache, room, later, None, None, || Ok((4.0, next_reset)))?;
        assert_eq!(
            read_agy_cached(&cache, room, later).windows[0].used,
            Reading::Exact(96.0)
        );
        Ok(())
    }

    #[test]
    fn keeps_usage_recorded_during_a_probe_of_an_older_cache() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let cache = room.join("cache");
        let path = cache.join(CACHE);
        let start: DateTime<Utc> = "2026-12-02T00:00:00Z".parse()?;
        let (remaining, reset) = parse(SAMPLE).unwrap();
        // Legacy aggregate, with recorded tokens from agy job 2b0nj.
        fs::create_dir(&cache)?;
        fs::write(
            &path,
            serde_json::json!({
                "reading": { "remaining": remaining, "resets_at": reset, "read_at": start },
                "calls": 1, "input": 11_089, "output": 196,
            })
            .to_string(),
        )?;
        assert_eq!(
            read_agy_cached(&cache, room, start).windows[0].used,
            Reading::Estimate(7.15202)
        );

        let stale = start + READ_INTERVAL;
        update(&cache, room, stale, None, None, || {
            // This record arrives after the probe claim. The retry interval keeps it from
            // launching a second probe. Token totals are from agy job 8fzq0.
            update(
                &cache,
                room,
                stale + TimeDelta::seconds(1),
                Some(Usage {
                    input_tokens: 22_736,
                    cached_tokens: 43_375,
                    output_tokens: 947,
                }),
                None,
                || panic!("a probe is already in flight"),
            )?;
            Ok((90.0, reset))
        })?;
        assert_eq!(
            read_agy_cached(&cache, room, stale).windows[0].used,
            Reading::Estimate(12.48194)
        );
        Ok(())
    }

    #[test]
    fn legacy_refusal_expires_without_inventing_a_new_window() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cache = dir.path().join("cache");
        let now: DateTime<Utc> = "2026-12-01T17:20:00Z".parse()?;
        let reset = now + TimeDelta::hours(2);
        fs::write(
            dir.path().join(CACHE),
            serde_json::json!({
                "status": 429, "read_at": now, "resets_at": reset,
            })
            .to_string(),
        )?;
        assert_eq!(
            read_agy_cached(&cache, dir.path(), now).windows[0].used,
            Reading::Limited
        );
        let after = read_agy_cached(&cache, dir.path(), reset);
        assert_eq!(after.windows[0].used, Reading::Unknown);
        assert!(after.windows[0].resets_at.is_none());
        Ok(())
    }
}
