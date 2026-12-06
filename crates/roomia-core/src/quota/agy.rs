use std::{collections::BTreeMap, io, path::Path, process::Command, time::Duration};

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
// Paid plans (AI Pro and Ultra) have a rolling 5 h window per model family instead of the
// free/Plus weekly one.
const FIVE_HOUR_READ_INTERVAL: TimeDelta = TimeDelta::hours(1);
const FIVE_HOUR_WINDOW: TimeDelta = TimeDelta::hours(6);
const RETRY_INTERVAL: TimeDelta = TimeDelta::minutes(10);
const CALLS_PER_READ: u64 = 8;
// The low-effort probe itself spends about one point of the default model's pool.
const MIN_PROBE_HEADROOM: f64 = 5.0;
/// `swarm models` reports whole-percent remaining values, and entries within one family pool
/// (different variants or effort levels) can differ by a point. Subtract this margin from 5 h
/// family readings so caps and routing stay conservative.
pub const SAFETY_MARGIN: f64 = 2.0;
const PROMPT: &str = "Use your swarm tool with action \"models\". Reply with ONLY the raw JSON it returned, nothing else, minified on one line, keeping only the quotas object.";
pub const LIMITED_MESSAGE: &str =
    "Try gemini_handoff. Gemini chat has a separate limit from the agy CLI.";

/// One quota pool reported by `swarm models` after grouping model variants by family prefix.
#[derive(Clone, Debug, PartialEq)]
struct FamilyReading {
    family: String,
    remaining: f64,
    resets_at: DateTime<Utc>,
}

/// Derive a model's pool family from its name prefix (for example `claude-opus-5-5-high` ->
/// `Claude`, `gemini-4-carbon-high` -> `Gemini`). Unknown prefixes keep their own family name
/// rather than being collapsed into another pool.
pub(crate) fn model_family(model: &str) -> Option<String> {
    let prefix = model.trim().split(['-', '_', '/']).next()?.trim();
    if prefix.is_empty() {
        return None;
    }
    let mut chars = prefix.chars();
    let first = chars.next()?;
    let mut family = String::new();
    family.extend(first.to_uppercase());
    family.push_str(&chars.as_str().to_lowercase());
    Some(family)
}

/// The window kind is read from how far away the reset is: a reset within hours is the 5 h window
/// of a paid plan (one pool per model family), a reset days away is the weekly window of the free
/// plan (and AI Plus).
fn five_hour(read_at: DateTime<Utc>, resets_at: DateTime<Utc>) -> bool {
    resets_at - read_at <= FIVE_HOUR_WINDOW
}

fn window_name(five_hour: bool, family: Option<&str>) -> String {
    match (five_hour, family) {
        (true, Some(family)) => format!("5 h {family}"),
        (true, None) => "5 h".into(),
        (false, Some(family)) => format!("Weekly {family}"),
        (false, None) => "Weekly".into(),
    }
}

/// How long a reading of this kind stays fresh; `quota.rs` uses it for the stale-reading check.
pub(super) fn read_interval(window: &str) -> TimeDelta {
    if window == "5 h" || window.starts_with("5 h ") {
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

impl Observation {
    fn effective_remaining(&self) -> f64 {
        if five_hour(self.read_at, self.resets_at) {
            (self.remaining - SAFETY_MARGIN).max(0.0)
        } else {
            self.remaining
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
struct FamilyState {
    reading: Option<Observation>,
    refusal: Option<Refusal>,
    calls: u64,
    input: u64,
    output: u64,
    extra_input: Option<u64>,
}

impl FamilyState {
    fn extra_input(&self) -> u64 {
        self.extra_input
            .unwrap_or_else(|| cost::extra_input(self.input, self.calls))
    }

    fn record_usage(&mut self, usage: Usage) {
        self.extra_input = Some(
            self.extra_input()
                .saturating_add(cost::extra_input(usage.input_tokens, 1)),
        );
        self.calls = self.calls.saturating_add(1);
        self.input = self.input.saturating_add(usage.input_tokens);
        self.output = self.output.saturating_add(usage.output_tokens);
    }

    fn subtract_usage(&mut self, calls: u64, input: u64, output: u64, extra_input: u64) {
        self.calls = self.calls.saturating_sub(calls);
        self.input = self.input.saturating_sub(input);
        self.output = self.output.saturating_sub(output);
        if let Some(total) = &mut self.extra_input {
            *total = total.saturating_sub(extra_input);
        }
    }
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
    families: BTreeMap<String, FamilyState>,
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

    fn window_from_state(
        name: String,
        reading: Option<&Observation>,
        refusal: Option<&Refusal>,
        calls: u64,
        extra_input: u64,
        output: u64,
        now: DateTime<Utc>,
    ) -> (Window, bool) {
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
            let remaining = reading.effective_remaining();
            let used = 100.0 - remaining;
            let usage = if remaining == 0.0 {
                Reading::Limited
            } else if calls == 0 {
                Reading::Exact(used as f32)
            } else {
                let cost = cost::points(calls, extra_input, output);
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
            _ => reading.is_some_and(|reading| five_hour(reading.read_at, reading.resets_at)),
        };
        (
            Window {
                name,
                used,
                resets_at,
                read_at,
                credits: None,
            },
            paid,
        )
    }

    fn status(&self, legacy: Option<Refusal>, now: DateTime<Utc>) -> Quota {
        let shared_refusal = self
            .refusal
            .iter()
            .chain(legacy.iter())
            .max_by_key(|refusal| refusal.read_at);

        if !self.families.is_empty() {
            let active_families: Vec<_> = self
                .families
                .iter()
                .filter(|(_, state)| state.reading.is_some() || state.refusal.is_some())
                .collect();
            if !active_families.is_empty() {
                let single_weekly = active_families.len() == 1
                    && active_families[0]
                        .1
                        .reading
                        .as_ref()
                        .is_some_and(|reading| !five_hour(reading.read_at, reading.resets_at));
                // Unattributed usage recorded when `model` was omitted on a multi-family plan
                // applies conservatively when no per-family reading clears it.
                let unattributed_cost = if self.input > 0 || self.output > 0 {
                    cost::points(self.calls, self.extra_input(), self.output)
                } else {
                    0.0
                };
                let mut windows = Vec::with_capacity(active_families.len());
                let mut any_paid = false;
                for (family, state) in active_families {
                    let reading = state.reading.as_ref();
                    let refusal = state
                        .refusal
                        .iter()
                        .chain(shared_refusal)
                        .max_by_key(|refusal| refusal.read_at)
                        .filter(|refusal| {
                            reading.is_none_or(|reading| refusal.read_at > reading.read_at)
                        });
                    let is_five = match (
                        refusal.and_then(|r| Some((r.read_at, r.resets_at?))),
                        reading,
                    ) {
                        (Some((read_at, resets_at)), _) if resets_at > now => {
                            five_hour(read_at, resets_at)
                        }
                        (_, Some(reading)) => five_hour(reading.read_at, reading.resets_at),
                        _ => false,
                    };
                    let name = if single_weekly && !is_five {
                        window_name(false, None)
                    } else {
                        window_name(is_five, Some(family))
                    };
                    let (mut window, paid) = Self::window_from_state(
                        name,
                        reading,
                        refusal,
                        state.calls,
                        state.extra_input(),
                        state.output,
                        now,
                    );
                    if unattributed_cost > 0.0
                        && let Reading::Exact(used) | Reading::Estimate(used) = window.used
                    {
                        window.used = Reading::Estimate(
                            (f64::from(used) + unattributed_cost).min(100.0) as f32,
                        );
                    }
                    any_paid |= paid;
                    windows.push(window);
                }
                let error = if windows.iter().any(|w| w.used == Reading::Limited) {
                    Some(LIMITED_MESSAGE)
                } else if windows.iter().all(|w| w.used == Reading::Unknown) {
                    Some("No current agy quota reading")
                } else {
                    None
                };
                return quota(
                    "agy",
                    windows,
                    any_paid.then(|| "AI Pro or Ultra".to_owned()),
                    error,
                );
            }
        }

        let reading = self.reading.as_ref();
        let refusal = shared_refusal
            .filter(|refusal| reading.is_none_or(|reading| refusal.read_at > reading.read_at));
        let is_five = match (
            refusal.and_then(|r| Some((r.read_at, r.resets_at?))),
            reading,
        ) {
            (Some((read_at, resets_at)), _) if resets_at > now => five_hour(read_at, resets_at),
            (_, Some(reading)) => five_hour(reading.read_at, reading.resets_at),
            _ => false,
        };
        let (window, paid) = Self::window_from_state(
            window_name(is_five, None),
            reading,
            refusal,
            self.calls,
            self.extra_input(),
            self.output,
            now,
        );
        let used = window.used;
        quota(
            "agy",
            vec![window],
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
    let _ = update(&cache_dir(home), room, Utc::now(), None, None, None, probe);
}

/// A manual refresh: reads the quota now, even under the five point guard, the retry interval or
/// an old refusal. Used after a plan change, when the cached reading no longer describes the plan.
pub fn refresh_agy_forced(home: &Path, room: &Path) -> Result<()> {
    update_inner(
        &cache_dir(home),
        room,
        Utc::now(),
        None,
        None,
        None,
        true,
        probe,
    )
}

pub(crate) fn record_agy(
    home: &Path,
    room: &Path,
    usage: Usage,
    refused: Option<Option<DateTime<Utc>>>,
    model: Option<&str>,
) {
    let _ = update(
        &cache_dir(home),
        room,
        Utc::now(),
        Some(usage),
        refused,
        model,
        probe,
    );
}

fn update(
    cache: &Path,
    room: &Path,
    now: DateTime<Utc>,
    usage: Option<Usage>,
    refused: Option<Option<DateTime<Utc>>>,
    model: Option<&str>,
    read: impl FnOnce() -> Result<Vec<FamilyReading>>,
) -> Result<()> {
    update_inner(cache, room, now, usage, refused, model, false, read)
}

struct Claim {
    calls: u64,
    input: u64,
    output: u64,
    extra_input: u64,
    families: BTreeMap<String, (u64, u64, u64, u64)>,
}

impl Cache {
    fn total_calls(&self) -> u64 {
        self.calls
            .saturating_add(self.families.values().map(|family| family.calls).sum())
    }

    fn latest_read_at(&self) -> Option<DateTime<Utc>> {
        self.families
            .values()
            .filter_map(|family| family.reading.as_ref())
            .chain(self.reading.as_ref())
            .map(|reading| reading.read_at)
            .max()
    }

    fn record_usage(&mut self, usage: Usage, model: Option<&str>) {
        if !self.families.is_empty() {
            if let Some(family) = model.and_then(model_family) {
                self.families.entry(family).or_default().record_usage(usage);
                return;
            }
            if self.families.len() == 1
                && let Some(family) = self.families.values_mut().next()
            {
                family.record_usage(usage);
                return;
            }
        }
        self.extra_input = Some(
            self.extra_input()
                .saturating_add(cost::extra_input(usage.input_tokens, 1)),
        );
        self.calls = self.calls.saturating_add(1);
        self.input = self.input.saturating_add(usage.input_tokens);
        self.output = self.output.saturating_add(usage.output_tokens);
    }

    fn record_refusal(
        &mut self,
        reset: Option<DateTime<Utc>>,
        model: Option<&str>,
        now: DateTime<Utc>,
    ) -> bool {
        if let Some(family) = model
            .and_then(model_family)
            .filter(|_| !self.families.is_empty())
        {
            let entry = self.families.entry(family).or_default();
            let new_refusal = entry.refusal.as_ref().is_none_or(|previous| {
                entry
                    .reading
                    .as_ref()
                    .is_some_and(|reading| reading.read_at > previous.read_at)
                    || now - previous.read_at >= RETRY_INTERVAL
            });
            let reset = reset.or_else(|| {
                entry
                    .refusal
                    .as_ref()
                    .and_then(|previous| previous.resets_at)
                    .filter(|reset| *reset > now)
            });
            entry.refusal = Some(Refusal {
                read_at: now,
                resets_at: reset,
            });
            return new_refusal;
        }
        let latest = self.latest_read_at();
        let new_refusal = self.refusal.as_ref().is_none_or(|previous| {
            latest.is_some_and(|read_at| read_at > previous.read_at)
                || now - previous.read_at >= RETRY_INTERVAL
        });
        let reset = reset.or_else(|| {
            self.refusal
                .as_ref()
                .and_then(|previous| previous.resets_at)
                .filter(|reset| *reset > now)
        });
        self.refusal = Some(Refusal {
            read_at: now,
            resets_at: reset,
        });
        new_refusal
    }

    fn below_probe_headroom(&self, now: DateTime<Utc>) -> bool {
        if !self.families.is_empty() {
            return self.families.values().any(|family| {
                family.reading.as_ref().is_some_and(|reading| {
                    reading.resets_at > now && reading.effective_remaining() < MIN_PROBE_HEADROOM
                })
            });
        }
        self.reading.as_ref().is_some_and(|reading| {
            reading.resets_at > now && reading.effective_remaining() < MIN_PROBE_HEADROOM
        })
    }

    fn is_due(&self, now: DateTime<Utc>) -> bool {
        if self.total_calls() >= CALLS_PER_READ {
            return true;
        }
        let expired_or_stale = |reading: &Observation| {
            let interval = if five_hour(reading.read_at, reading.resets_at) {
                FIVE_HOUR_READ_INTERVAL
            } else {
                READ_INTERVAL
            };
            reading.resets_at <= now || now - reading.read_at >= interval
        };
        if !self.families.is_empty() {
            let mut has_reading = false;
            for family in self.families.values() {
                if let Some(reading) = &family.reading {
                    has_reading = true;
                    if expired_or_stale(reading) {
                        return true;
                    }
                }
            }
            return !has_reading;
        }
        self.reading.as_ref().is_none_or(expired_or_stale)
    }
}

#[allow(clippy::too_many_arguments)]
fn update_inner(
    cache: &Path,
    room: &Path,
    now: DateTime<Utc>,
    usage: Option<Usage>,
    refused: Option<Option<DateTime<Utc>>>,
    model: Option<&str>,
    force: bool,
    read: impl FnOnce() -> Result<Vec<FamilyReading>>,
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
            state.record_usage(usage, model);
        }
        let new_refusal = refused
            .map(|reset| state.record_refusal(reset, model, now))
            .unwrap_or(false);
        if !force && state.below_probe_headroom(now) {
            return Ok(None);
        }
        let due = force || state.is_due(now);
        let recent_attempt = state
            .last_attempt
            .is_some_and(|attempt| now - attempt < RETRY_INTERVAL);
        let attempted_since_reading = state.last_attempt.is_some_and(|attempt| {
            state
                .latest_read_at()
                .is_none_or(|read_at| attempt > read_at)
        });
        if (!new_refusal && !due) || (!force && recent_attempt && attempted_since_reading) {
            return Ok(None);
        }
        state.last_attempt = Some(now);
        let families = state
            .families
            .iter()
            .map(|(name, family)| {
                (
                    name.clone(),
                    (
                        family.calls,
                        family.input,
                        family.output,
                        family.extra_input(),
                    ),
                )
            })
            .collect();
        Ok(Some(Claim {
            calls: state.calls,
            input: state.input,
            output: state.output,
            extra_input: state.extra_input(),
            families,
        }))
    })?;
    if let Some(claim) = claim {
        let readings = read()?;
        edit_json(&path, |state: &mut Cache| {
            if state.last_attempt == Some(now) {
                state.reading = None;
                state.calls = state.calls.saturating_sub(claim.calls);
                state.input = state.input.saturating_sub(claim.input);
                state.output = state.output.saturating_sub(claim.output);
                if let Some(total) = &mut state.extra_input {
                    *total = total.saturating_sub(claim.extra_input);
                }
                if force && state.refusal.as_ref().is_some_and(|r| r.read_at <= now) {
                    state.refusal = None;
                }
                let single_family = readings.len() == 1;
                let mut updated = BTreeMap::new();
                for entry in readings {
                    let mut family = state.families.remove(&entry.family).unwrap_or_default();
                    if let Some(&(calls, input, output, extra_input)) =
                        claim.families.get(&entry.family)
                    {
                        family.subtract_usage(calls, input, output, extra_input);
                    }
                    if single_family && (state.calls > 0 || state.input > 0 || state.output > 0) {
                        let base_extra = family.extra_input();
                        let extra = state.extra_input();
                        family.calls = family.calls.saturating_add(state.calls);
                        family.input = family.input.saturating_add(state.input);
                        family.output = family.output.saturating_add(state.output);
                        family.extra_input = Some(base_extra.saturating_add(extra));
                        state.calls = 0;
                        state.input = 0;
                        state.output = 0;
                        state.extra_input = None;
                    }
                    if force && family.refusal.as_ref().is_some_and(|r| r.read_at <= now) {
                        family.refusal = None;
                    }
                    family.reading = Some(Observation {
                        remaining: entry.remaining,
                        resets_at: entry.resets_at,
                        read_at: now,
                    });
                    updated.insert(entry.family, family);
                }
                state.families = updated;
            }
            Ok(())
        })?;
    }
    Ok(())
}

fn probe() -> Result<Vec<FamilyReading>> {
    let mut cmd = Command::new("agy");
    cmd.current_dir(std::env::temp_dir())
        .args(["-p", PROMPT, "--effort", "low"]);
    let output = capture(cmd, Duration::from_secs(120))?;
    if !output.status.success() {
        return Err(io::Error::other("agy quota command failed").into());
    }
    parse_families(&output.stdout).context("agy did not return a quota reading")
}

/// Group `swarm models` quota entries by model family prefix and keep the lowest remaining
/// percentage (with its reset time) per family.
fn parse_families(bytes: &[u8]) -> Option<Vec<FamilyReading>> {
    let text = std::str::from_utf8(bytes).ok()?;
    // The reply can be fenced or preceded by CLI status lines.
    text.match_indices('{').find_map(|(start, _)| {
        let value = serde_json::Deserializer::from_str(&text[start..])
            .into_iter::<Value>()
            .next()?
            .ok()?;
        let quotas = value["quotas"].as_object()?;
        let mut by_family: BTreeMap<String, (f64, DateTime<Utc>)> = BTreeMap::new();
        for (model, entry) in quotas {
            let remaining = &entry["quota_remaining"];
            let Some(remaining) = remaining.as_f64().or_else(|| {
                remaining
                    .as_str()?
                    .trim()
                    .trim_end_matches('%')
                    .parse()
                    .ok()
            }) else {
                continue;
            };
            if !(0.0..=100.0).contains(&remaining) {
                continue;
            }
            let Some(resets_at) = timestamp(&entry["quota_resets"]) else {
                continue;
            };
            let Some(family) = model_family(model) else {
                continue;
            };
            by_family
                .entry(family)
                .and_modify(|current| {
                    if remaining < current.0 || (remaining == current.0 && resets_at < current.1) {
                        *current = (remaining, resets_at);
                    }
                })
                .or_insert((remaining, resets_at));
        }
        (!by_family.is_empty()).then(|| {
            by_family
                .into_iter()
                .map(|(family, (remaining, resets_at))| FamilyReading {
                    family,
                    remaining,
                    resets_at,
                })
                .collect()
        })
    })
}

#[cfg(test)]
fn parse(bytes: &[u8]) -> Option<(f64, DateTime<Utc>)> {
    parse_families(bytes)?
        .into_iter()
        .min_by(|a, b| {
            a.remaining
                .total_cmp(&b.remaining)
                .then(b.resets_at.cmp(&a.resets_at))
        })
        .map(|reading| (reading.remaining, reading.resets_at))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, fs};

    const SAMPLE: &[u8] = include_bytes!("../../tests/fixtures/agy-quota.json");
    const PAID: &[u8] = include_bytes!("../../tests/fixtures/agy-quota-paid.json");

    fn single(remaining: f64, resets_at: DateTime<Utc>) -> Vec<FamilyReading> {
        vec![FamilyReading {
            family: "Gemini".into(),
            remaining,
            resets_at,
        }]
    }

    #[test]
    fn parses_swarm_fixture_and_uses_its_reset() {
        let output = [b"CLI status\n```json\n".as_slice(), SAMPLE, b"```\n"].concat();
        let (remaining, reset) = parse(&output).unwrap();
        assert_eq!(remaining, 94.0);
        assert_eq!(reset.to_rfc3339(), "2026-12-08T20:07:57+00:00");
        assert!(parse(br#"{"quotas":{"bad":{"quota_remaining":101,"quota_resets":0}}}"#).is_none());
    }

    #[test]
    fn groups_entries_by_family_prefix_including_unknown_families() {
        let families = parse_families(PAID).unwrap();
        assert_eq!(families.len(), 2);
        assert_eq!(families[0].family, "Claude");
        assert_eq!(families[0].remaining, 100.0);
        assert_eq!(
            families[0].resets_at.to_rfc3339(),
            "2026-12-06T08:05:52+00:00"
        );
        assert_eq!(families[1].family, "Gemini");
        assert_eq!(families[1].remaining, 99.0);
        assert_eq!(
            families[1].resets_at.to_rfc3339(),
            "2026-12-06T08:04:08+00:00"
        );

        let mixed = br#"{"quotas":{
            "claude-opus-5-5-high":{"quota_remaining":"96%","quota_resets":"2026-12-06T08:05:52Z"},
            "claude-sonnet-5-5-low":{"quota_remaining":"95%","quota_resets":"2026-12-06T08:05:52Z"},
            "mystery-pro-medium":{"quota_remaining":"88%","quota_resets":"2026-12-06T09:00:00Z"}
        }}"#;
        let families = parse_families(mixed).unwrap();
        assert_eq!(families.len(), 2);
        assert_eq!(families[0].family, "Claude");
        assert_eq!(families[0].remaining, 95.0);
        assert_eq!(families[1].family, "Mystery");
        assert_eq!(families[1].remaining, 88.0);
    }

    #[test]
    fn a_paid_plan_reports_per_family_five_hour_windows_with_margin_and_refreshes_hourly()
    -> Result<()> {
        let families = parse_families(PAID).unwrap();
        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let cache = room.join("cache");
        let start: DateTime<Utc> = "2026-12-06T03:05:00Z".parse()?;
        let probes = Cell::new(0);
        let read = || {
            probes.set(probes.get() + 1);
            Ok(families.clone())
        };
        update(&cache, room, start, None, None, None, read)?;
        let quota = read_agy_cached(&cache, room, start);
        assert_eq!(quota.windows.len(), 2);
        assert_eq!(quota.windows[0].name, "5 h Claude");
        // 100% remaining minus SAFETY_MARGIN (2) -> 98% remaining -> 2% used.
        assert_eq!(quota.windows[0].used, Reading::Exact(2.0));
        assert_eq!(
            quota.windows[0].resets_at,
            Some("2026-12-06T08:05:52Z".parse()?)
        );
        assert_eq!(quota.windows[1].name, "5 h Gemini");
        // 99% remaining minus SAFETY_MARGIN (2) -> 97% remaining -> 3% used.
        assert_eq!(quota.windows[1].used, Reading::Exact(3.0));
        assert_eq!(
            quota.windows[1].resets_at,
            Some("2026-12-06T08:04:08Z".parse()?)
        );
        assert_eq!(quota.plan.as_deref(), Some("AI Pro or Ultra"));

        // Per-family reset: after Gemini resets at 08:04:08Z, Gemini is Unknown while Claude stays active.
        let between_resets: DateTime<Utc> = "2026-12-06T08:04:30Z".parse()?;
        let partial = read_agy_cached(&cache, room, between_resets);
        assert_eq!(partial.windows[0].name, "5 h Claude");
        assert_eq!(partial.windows[0].used, Reading::Exact(2.0));
        assert_eq!(partial.windows[1].name, "5 h Gemini");
        assert_eq!(partial.windows[1].used, Reading::Unknown);

        update(
            &cache,
            room,
            start + TimeDelta::minutes(59),
            None,
            None,
            None,
            read,
        )?;
        assert_eq!(probes.get(), 1);
        update(
            &cache,
            room,
            start + TimeDelta::hours(1),
            None,
            None,
            None,
            read,
        )?;
        assert_eq!(probes.get(), 2);

        // The free plan keeps its weekly name, exact reading without margin, and six hour interval.
        let free = tempfile::tempdir()?;
        let cache = free.path().join("cache");
        let week = parse_families(SAMPLE).unwrap();
        update(&cache, free.path(), start, None, None, None, || {
            Ok(week.clone())
        })?;
        let quota = read_agy_cached(&cache, free.path(), start);
        assert_eq!(quota.windows.len(), 1);
        assert_eq!(quota.windows[0].name, "Weekly");
        assert_eq!(quota.windows[0].used, Reading::Exact(6.0));
        assert_eq!(quota.plan, None);
        Ok(())
    }

    #[test]
    fn records_usage_and_refusals_per_family_on_a_paid_plan() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let cache = room.join("cache");
        let start: DateTime<Utc> = "2026-12-06T03:05:00Z".parse()?;
        let families = parse_families(PAID).unwrap();
        update(&cache, room, start, None, None, None, || {
            Ok(families.clone())
        })?;

        let call = Usage {
            input_tokens: 19_000,
            cached_tokens: 0,
            output_tokens: 5_000,
        };
        let later = start + TimeDelta::minutes(10);
        update(
            &cache,
            room,
            later,
            Some(call),
            None,
            Some("claude-opus-5-5-high"),
            || panic!("probe should not run"),
        )?;
        let quota = read_agy_cached(&cache, room, later);
        assert_eq!(quota.windows[0].name, "5 h Claude");
        assert_eq!(quota.windows[0].used, Reading::Estimate(5.0));
        assert_eq!(quota.windows[1].name, "5 h Gemini");
        assert_eq!(quota.windows[1].used, Reading::Exact(3.0));

        // A 429 on Gemini marks only Gemini as Limited; Claude stays usable.
        let gemini_reset = families[1].resets_at;
        let refused_at = later + TimeDelta::minutes(1);
        let err = update(
            &cache,
            room,
            refused_at,
            Some(Usage::default()),
            Some(Some(gemini_reset)),
            Some("gemini-4-carbon-high"),
            || anyhow::bail!("fake probe refusal"),
        );
        assert!(err.is_err());
        let quota = read_agy_cached(&cache, room, refused_at);
        assert_eq!(quota.windows[0].used, Reading::Estimate(5.0));
        assert_eq!(quota.windows[1].used, Reading::Limited);
        Ok(())
    }

    #[test]
    fn a_forced_refresh_reads_the_quota_under_the_five_point_guard() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let cache = room.join("cache");
        let start: DateTime<Utc> = "2026-12-03T10:00:00Z".parse()?;
        let reset = parse(SAMPLE).unwrap().1;
        update(&cache, room, start, None, None, None, || {
            Ok(single(4.0, reset))
        })?;
        let refused = start + TimeDelta::seconds(30);
        update(&cache, room, refused, None, Some(Some(reset)), None, || {
            anyhow::bail!("the guard must keep this probe from running")
        })?;
        assert_eq!(
            read_agy_cached(&cache, room, refused).windows[0].used,
            Reading::Limited
        );
        let now = start + TimeDelta::minutes(1);
        let paid_reset = now + TimeDelta::hours(5);
        let paid_families: Vec<_> = parse_families(PAID)
            .unwrap()
            .into_iter()
            .map(|entry| FamilyReading {
                resets_at: paid_reset,
                ..entry
            })
            .collect();
        update_inner(&cache, room, now, None, None, None, true, || {
            Ok(paid_families.clone())
        })?;
        let quota = read_agy_cached(&cache, room, now);
        assert_eq!(quota.windows.len(), 2);
        assert_eq!(quota.windows[0].name, "5 h Claude");
        assert_eq!(quota.windows[0].used, Reading::Exact(2.0));
        assert_eq!(quota.windows[1].name, "5 h Gemini");
        assert_eq!(quota.windows[1].used, Reading::Exact(3.0));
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
            Ok(parse_families(SAMPLE).unwrap())
        };
        update(&cache, room, start, None, None, None, read)?;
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
        update(&cache, room, later, Some(call), None, None, read)?;
        assert_eq!(window(later).used, Reading::Estimate(9.0));
        assert_eq!(
            window(later).label("agy", later),
            "~91% (estimated, last read 2 h ago)"
        );
        for _ in 1..7 {
            update(&cache, room, later, Some(call), None, None, read)?;
        }
        assert_eq!(probes.get(), 1);
        update(&cache, room, later, Some(call), None, None, read)?;
        assert_eq!(probes.get(), 2);
        assert_eq!(window(later).used, Reading::Exact(6.0));

        let quick = later + TimeDelta::seconds(10);
        for _ in 0..8 {
            update(&cache, room, quick, Some(call), None, None, read)?;
        }
        assert_eq!(probes.get(), 3);
        let stale = quick + READ_INTERVAL;
        update(
            &cache,
            room,
            stale - TimeDelta::seconds(1),
            None,
            None,
            None,
            read,
        )?;
        assert_eq!(probes.get(), 3);
        update(&cache, room, stale, None, None, None, read)?;
        assert_eq!(probes.get(), 4);
        let refused = stale + TimeDelta::seconds(1);
        let forced = update(
            &cache,
            room,
            refused,
            Some(Usage::default()),
            Some(Some(reset)),
            None,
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
        update(&cache, room, start, None, None, None, || {
            Ok(single(4.99, reset))
        })?;

        let now = start + READ_INTERVAL;
        let no_probe = || panic!("a live reading under five points must prevent the probe");
        update(&cache, room, now, None, None, None, no_probe)?;
        for _ in 0..8 {
            update(
                &cache,
                room,
                now,
                Some(Usage::default()),
                None,
                None,
                no_probe,
            )?;
        }
        update(&cache, room, now, None, Some(Some(reset)), None, no_probe)?;
        let limited = read_agy_cached(&cache, room, now);
        assert_eq!(limited.windows[0].used, Reading::Limited);
        assert_eq!(limited.error.as_deref(), Some(LIMITED_MESSAGE));

        let next_reset = reset + TimeDelta::days(7);
        update(&cache, room, reset, None, None, None, || {
            Ok(single(5.0, next_reset))
        })?;
        let later = reset + READ_INTERVAL;
        update(&cache, room, later, None, None, None, || {
            Ok(single(4.0, next_reset))
        })?;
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
        update(&cache, room, stale, None, None, None, || {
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
                None,
                || panic!("a probe is already in flight"),
            )?;
            Ok(single(90.0, reset))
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
