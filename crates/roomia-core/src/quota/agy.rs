use std::{collections::BTreeMap, io, path::Path, process::Command, time::Duration};

use anyhow::{Context, Result};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Quota, Reading, Window, cache_dir, latest_in, quota, timestamp};
use crate::{
    adapter::{Usage, capture, login_check_command},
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
pub const NO_READING: &str = "No current agy quota reading";
pub const LIMITED_MESSAGE: &str =
    "Try gemini_handoff. Gemini chat has a separate limit from the agy CLI.";

/// Which window of a pool a reading describes. `/usage` names it; the `swarm models` probe does
/// not, so its readings carry `None` and the kind is read from how far away the reset is.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
enum Kind {
    FiveHour,
    Weekly,
}

/// One quota pool window, from `/usage` or from `swarm models` with model variants grouped by
/// family prefix. `resets_at` is `None` for a pool that was never used (no reset scheduled).
#[derive(Clone, Debug, PartialEq)]
struct FamilyReading {
    family: String,
    kind: Option<Kind>,
    remaining: f64,
    resets_at: Option<DateTime<Utc>>,
}

/// Derive a model's pool family from its name prefix (for example `claude-opus-5-5-high` ->
/// `Claude`, `gemini-4-carbon-high` -> `Gemini`). Unknown prefixes keep their own family name
/// rather than being collapsed into another pool. Display names such as `Claude Sonnet 5.5 (High)`
/// (which agy takes with the effort in the name) map to the same family as the id form. GPT models
/// share the Claude pool (`/usage` names it `Claude and GPT models`), so they map to `Claude`.
pub(crate) fn model_family(model: &str) -> Option<String> {
    let prefix = model.trim().split(['-', '_', '/', ' ']).next()?.trim();
    if prefix.is_empty() {
        return None;
    }
    if prefix.eq_ignore_ascii_case("gpt") {
        return Some("Claude".to_owned());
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
    /// `None`: the pool was never used, so no reset is scheduled.
    resets_at: Option<DateTime<Utc>>,
    read_at: DateTime<Utc>,
    /// Absent in older caches and in `swarm models` readings; see `Kind`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kind: Option<Kind>,
}

impl Observation {
    fn is_five_hour(&self) -> bool {
        match self.kind {
            Some(kind) => kind == Kind::FiveHour,
            None => self
                .resets_at
                .is_some_and(|resets_at| five_hour(self.read_at, resets_at)),
        }
    }

    /// An unused pool has no reset, so it never expires; it is only re-read on its interval.
    fn is_live(&self, now: DateTime<Utc>) -> bool {
        self.resets_at.is_none_or(|resets_at| resets_at > now)
    }

    fn effective_remaining(&self) -> f64 {
        // An unused pool is exactly 100%: there is no whole-percent rounding to be careful about.
        if self.is_five_hour() && self.resets_at.is_some() {
            (self.remaining - SAFETY_MARGIN).max(0.0)
        } else {
            self.remaining
        }
    }

    fn read_interval(&self) -> TimeDelta {
        if self.is_five_hour() {
            FIVE_HOUR_READ_INTERVAL
        } else {
            READ_INTERVAL
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
struct FamilyState {
    /// The 5 h window on a paid plan, otherwise the only window read.
    reading: Option<Observation>,
    /// The weekly window, kept next to a 5 h `reading` (only `/usage` reports both).
    weekly: Option<Observation>,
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
    ) -> Window {
        let limited_until = refusal
            .and_then(|refusal| refusal.resets_at)
            .filter(|reset| *reset > now);
        let (used, resets_at, read_at) = if let Some(reset) = limited_until {
            (
                Reading::Limited,
                Some(reset),
                refusal.map(|refusal| refusal.read_at),
            )
        } else if let Some(reading) = reading.filter(|reading| reading.is_live(now)) {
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
            (usage, reading.resets_at, Some(reading.read_at))
        } else {
            (
                Reading::Unknown,
                reading.and_then(|reading| reading.resets_at),
                reading.map(|reading| reading.read_at),
            )
        };
        Window {
            name,
            used,
            resets_at,
            read_at,
            credits: None,
        }
    }

    /// The windows of one family: one per reading (5 h and weekly), plus one for a live refusal
    /// whose kind no reading covers (a weekly 429 on a plan read only through `swarm models`).
    fn family_windows(
        family: &str,
        state: &FamilyState,
        shared_refusal: Option<&Refusal>,
        single_weekly: bool,
        unattributed_cost: f64,
        now: DateTime<Utc>,
    ) -> Vec<Window> {
        let refusal = state
            .refusal
            .iter()
            .chain(shared_refusal)
            .max_by_key(|refusal| refusal.read_at);
        // Whether the refusal's reset is a 5 h or a weekly one; only known for a live reset.
        let refusal_kind = refusal.and_then(|refusal| {
            let resets_at = refusal.resets_at.filter(|reset| *reset > now)?;
            Some(five_hour(refusal.read_at, resets_at))
        });
        // Gemini is only ever the `/usage` number: local calls and unattributed cost never
        // turn it into an estimate.
        let gemini = family == GEMINI;
        let (calls, extra_input, output) = if gemini {
            (0, 0, 0)
        } else {
            (state.calls, state.extra_input(), state.output)
        };
        let unattributed_cost = if gemini { 0.0 } else { unattributed_cost };
        let build = |reading: Option<&Observation>, refusal: Option<&Refusal>, five: bool| {
            let name = if single_weekly && !five {
                window_name(false, None)
            } else {
                window_name(five, Some(family))
            };
            let mut window =
                Self::window_from_state(name, reading, refusal, calls, extra_input, output, now);
            if unattributed_cost > 0.0
                && let Reading::Exact(used) | Reading::Estimate(used) = window.used
            {
                window.used =
                    Reading::Estimate((f64::from(used) + unattributed_cost).min(100.0) as f32);
            }
            window
        };
        let readings: Vec<&Observation> = state.reading.iter().chain(&state.weekly).collect();
        let mut windows = Vec::with_capacity(readings.len() + 1);
        for reading in &readings {
            let five = reading.is_five_hour();
            let applies = refusal_kind.is_none_or(|kind| kind == five)
                && refusal.is_some_and(|refusal| refusal.read_at > reading.read_at);
            windows.push(build(Some(reading), refusal.filter(|_| applies), five));
        }
        match refusal_kind {
            Some(five) if !readings.iter().any(|r| r.is_five_hour() == five) => {
                windows.push(build(None, refusal, five));
            }
            _ if readings.is_empty() => windows.push(build(None, refusal, false)),
            _ => {}
        }
        windows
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
                .filter(|(_, state)| {
                    state.reading.is_some() || state.weekly.is_some() || state.refusal.is_some()
                })
                .collect();
            if !active_families.is_empty() {
                let single_weekly = active_families.len() == 1
                    && active_families[0].1.weekly.is_none()
                    && active_families[0]
                        .1
                        .reading
                        .as_ref()
                        .is_some_and(|reading| !reading.is_five_hour());
                // Unattributed usage recorded when `model` was omitted on a multi-family plan
                // applies conservatively when no per-family reading clears it.
                let unattributed_cost = if self.input > 0 || self.output > 0 {
                    cost::points(self.calls, self.extra_input(), self.output)
                } else {
                    0.0
                };
                let mut windows = Vec::with_capacity(active_families.len() * 2);
                for (family, state) in active_families {
                    windows.extend(Self::family_windows(
                        family,
                        state,
                        shared_refusal,
                        single_weekly,
                        unattributed_cost,
                        now,
                    ));
                }
                let any_paid = windows.iter().any(Window::is_five_hour);
                let error = if windows.iter().any(|w| w.used == Reading::Limited) {
                    Some(LIMITED_MESSAGE)
                } else if windows.iter().all(|w| w.used == Reading::Unknown) {
                    Some(NO_READING)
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
            (_, Some(reading)) => reading.is_five_hour(),
            _ => false,
        };
        let window = Self::window_from_state(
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
            is_five.then(|| "AI Pro or Ultra".to_owned()),
            match used {
                Reading::Limited => Some(LIMITED_MESSAGE),
                Reading::Unknown => Some(NO_READING),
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
    let path = cache.join(CACHE);
    match read_json::<Cache>(&path) {
        Ok(state) => state.status(legacy_refusal(cache, room), now),
        Err(error) => {
            let mut quota = Cache::default().status(legacy_refusal(cache, room), now);
            quota.error = Some(format!(
                "Cannot read agy quota cache {}: {error:#}",
                path.display()
            ));
            quota
        }
    }
}

pub fn refresh_agy(home: &Path, room: &Path) -> Result<()> {
    update(
        &cache_dir(home),
        room,
        Utc::now(),
        None,
        None,
        None,
        read_quota,
    )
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
        read_quota,
    )
}

pub(crate) fn record_agy(
    home: &Path,
    room: &Path,
    usage: Usage,
    refused: Option<Option<DateTime<Utc>>>,
    model: Option<&str>,
) -> Result<()> {
    update(
        &cache_dir(home),
        room,
        Utc::now(),
        Some(usage),
        refused,
        model,
        read_quota,
    )
}

fn update(
    cache: &Path,
    room: &Path,
    now: DateTime<Utc>,
    usage: Option<Usage>,
    refused: Option<Option<DateTime<Utc>>>,
    model: Option<&str>,
    read: impl FnOnce(bool) -> Result<Vec<FamilyReading>>,
) -> Result<()> {
    update_inner(cache, room, now, usage, refused, model, false, read)
}

struct Claim {
    /// False while a live family reading is under five points: the paid probe is skipped then,
    /// but the free `/usage` read still runs for every family.
    probe_allowed: bool,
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
            .flat_map(|family| family.reading.iter().chain(&family.weekly))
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
                    reading.is_live(now) && reading.effective_remaining() < MIN_PROBE_HEADROOM
                })
            });
        }
        self.reading.as_ref().is_some_and(|reading| {
            reading.is_live(now) && reading.effective_remaining() < MIN_PROBE_HEADROOM
        })
    }

    fn is_due(&self, now: DateTime<Utc>) -> bool {
        if self.total_calls() >= CALLS_PER_READ {
            return true;
        }
        let expired_or_stale = |reading: &Observation| {
            !reading.is_live(now) || now - reading.read_at >= reading.read_interval()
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
    read: impl FnOnce(bool) -> Result<Vec<FamilyReading>>,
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
        let probe_allowed = force || !state.below_probe_headroom(now);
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
            probe_allowed,
            calls: state.calls,
            input: state.input,
            output: state.output,
            extra_input: state.extra_input(),
            families,
        }))
    })?;
    if let Some(claim) = claim {
        let readings = read(claim.probe_allowed)?;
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
                // `/usage` reports a 5 h and a weekly window per family. Keep the tighter reading
                // of each kind; the 5 h one is the family's main reading.
                let mut grouped: BTreeMap<String, Vec<Observation>> = BTreeMap::new();
                for entry in readings {
                    grouped.entry(entry.family).or_default().push(Observation {
                        remaining: entry.remaining,
                        resets_at: entry.resets_at,
                        read_at: now,
                        kind: entry.kind,
                    });
                }
                let single_family = grouped.len() == 1;
                let mut updated = BTreeMap::new();
                for (name, observations) in grouped {
                    let tightest = |five: bool| {
                        observations
                            .iter()
                            .filter(|observation| observation.is_five_hour() == five)
                            .min_by(|a, b| a.remaining.total_cmp(&b.remaining))
                            .cloned()
                    };
                    let (five, weekly) = (tightest(true), tightest(false));
                    let mut family = state.families.remove(&name).unwrap_or_default();
                    if let Some(&(calls, input, output, extra_input)) = claim.families.get(&name) {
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
                    (family.reading, family.weekly) = match five {
                        Some(five) => (Some(five), weekly),
                        None => (weekly, None),
                    };
                    updated.insert(name, family);
                }
                // A family the reading does not name keeps its refusal and the usage recorded
                // since, so a 429 is not lost in the read it starts. Its old readings go: they
                // would turn stale and make every later call read again.
                for (name, mut family) in std::mem::take(&mut state.families) {
                    family.reading = None;
                    family.weekly = None;
                    if force && family.refusal.as_ref().is_some_and(|r| r.read_at <= now) {
                        family.refusal = None;
                    }
                    if family.refusal.is_some() || family.calls > 0 {
                        updated.insert(name, family);
                    }
                }
                state.families = updated;
            }
            Ok(())
        })?;
    }
    Ok(())
}

/// Read the quota: `agy -p "/usage"` first (no model call, both windows), the `swarm models`
/// probe when `/usage` fails or prints nothing parseable.
/// The probe is skipped when `probe_allowed` is false (a family is under five points).
fn read_quota(probe_allowed: bool) -> Result<Vec<FamilyReading>> {
    if probe_allowed {
        read_with(usage, probe)
    } else {
        usage().context("agy /usage failed and the probe is skipped under five points")
    }
}

fn read_with(
    usage: impl FnOnce() -> Result<Vec<FamilyReading>>,
    fallback: impl FnOnce() -> Result<Vec<FamilyReading>>,
) -> Result<Vec<FamilyReading>> {
    usage().or_else(|_| fallback())
}

fn usage() -> Result<Vec<FamilyReading>> {
    let mut cmd = roomia_platform::cli::command("agy");
    cmd.current_dir(std::env::temp_dir());
    crate::adapter::restrict_for(&mut cmd, "agy");
    read_usage(cmd, Duration::from_secs(30))
}

/// Checks only the free quota command. The model call used as a quota fallback is skipped.
pub(crate) fn agy_usage_succeeds(program: &Path, timeout: Duration) -> bool {
    let mut cmd = login_check_command(program.as_os_str());
    cmd.current_dir(std::env::temp_dir());
    read_usage(cmd, timeout).is_ok()
}

fn read_usage(mut cmd: Command, timeout: Duration) -> Result<Vec<FamilyReading>> {
    cmd.args(["-p", "/usage"]);
    let output = capture(cmd, timeout)?;
    if !output.status.success() {
        return Err(io::Error::other("agy /usage failed").into());
    }
    parse_usage(&output.stdout).context("agy /usage printed no quota lines")
}

/// The pool name's first word is its family: `Gemini Models` -> `Gemini`, `Claude and GPT
/// models` -> `Claude`.
fn pool_family(pool: &str) -> Option<String> {
    model_family(pool.split_whitespace().next()?)
}

/// Parse the tab-separated lines of `/usage`: pool, window, remaining percent, reset time.
/// Lines that do not fit (status text, other windows) are skipped; `None` when nothing fits.
/// A reset of 1970-01-01 means the pool was never used and has no reset scheduled.
fn parse_usage(bytes: &[u8]) -> Option<Vec<FamilyReading>> {
    let text = std::str::from_utf8(bytes).ok()?;
    let readings: Vec<_> = text
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\t').map(str::trim);
            let (pool, window, remaining, reset) = (
                fields.next()?,
                fields.next()?,
                fields.next()?,
                fields.next()?,
            );
            let window = window.to_ascii_lowercase();
            let kind = if window.starts_with("weekly") {
                Kind::Weekly
            } else if window.starts_with("five hour") || window.starts_with("5 hour") {
                Kind::FiveHour
            } else {
                return None;
            };
            let remaining: f64 = remaining.trim_end_matches('%').trim().parse().ok()?;
            if !(0.0..=100.0).contains(&remaining) {
                return None;
            }
            // An empty reset means the pool is unused and has no reset scheduled, like 1970.
            let resets_at = if reset.is_empty() {
                None
            } else {
                let at = DateTime::parse_from_rfc3339(reset).ok()?.to_utc();
                (at.timestamp() > 0).then_some(at)
            };
            Some(FamilyReading {
                family: pool_family(pool)?,
                kind: Some(kind),
                remaining,
                resets_at,
            })
        })
        .collect();
    (!readings.is_empty()).then_some(readings)
}

/// The family name `model_family` gives Gemini models.
const GEMINI: &str = "Gemini";

fn probe() -> Result<Vec<FamilyReading>> {
    let mut cmd = roomia_platform::cli::command("agy");
    cmd.current_dir(std::env::temp_dir())
        .args(["-p", PROMPT, "--effort", "low"]);
    crate::adapter::restrict_for(&mut cmd, "agy");
    let output = capture(cmd, Duration::from_secs(120))?;
    if !output.status.success() {
        return Err(io::Error::other("agy quota command failed").into());
    }
    let readings = parse_families(&output.stdout).context("agy did not return a quota reading")?;
    without_gemini(readings)
}

/// `/usage` is the only source of the Gemini numbers; the probe never supplies them.
fn without_gemini(mut readings: Vec<FamilyReading>) -> Result<Vec<FamilyReading>> {
    readings.retain(|reading| reading.family != GEMINI);
    anyhow::ensure!(!readings.is_empty(), "agy probe had no non-Gemini quota");
    Ok(readings)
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
                    kind: None,
                    remaining,
                    resets_at: Some(resets_at),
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
        .and_then(|reading| Some((reading.remaining, reading.resets_at?)))
}

#[cfg(test)]
mod tests {
    #[test]
    fn display_names_with_effort_map_to_the_pool_family() {
        assert_eq!(
            super::model_family("Claude Sonnet 5.5 (High)").as_deref(),
            Some("Claude")
        );
        assert_eq!(
            super::model_family("Gemini 4 Neon (Low)").as_deref(),
            Some("Gemini")
        );
        assert_eq!(
            super::model_family("claude-opus-5-5-high").as_deref(),
            Some("Claude")
        );
    }

    use super::*;
    use std::{cell::Cell, fs};

    const SAMPLE: &[u8] = include_bytes!("../../tests/fixtures/agy-quota.json");
    const PAID: &[u8] = include_bytes!("../../tests/fixtures/agy-quota-paid.json");
    const USAGE: &[u8] = include_bytes!("../../tests/fixtures/agy-usage-paid.txt");

    fn single(remaining: f64, resets_at: DateTime<Utc>) -> Vec<FamilyReading> {
        vec![FamilyReading {
            family: "Claude".into(),
            kind: None,
            remaining,
            resets_at: Some(resets_at),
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
            families[0].resets_at.unwrap().to_rfc3339(),
            "2026-12-06T08:05:52+00:00"
        );
        assert_eq!(families[1].family, "Gemini");
        assert_eq!(families[1].remaining, 99.0);
        assert_eq!(
            families[1].resets_at.unwrap().to_rfc3339(),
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
        let read = |_| {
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
        update(&cache, free.path(), start, None, None, None, |_| {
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
        update(&cache, room, start, None, None, None, |_| {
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
            |_| panic!("probe should not run"),
        )?;
        let quota = read_agy_cached(&cache, room, later);
        assert_eq!(quota.windows[0].name, "5 h Claude");
        assert_eq!(quota.windows[0].used, Reading::Estimate(5.0));
        assert_eq!(quota.windows[1].name, "5 h Gemini");
        assert_eq!(quota.windows[1].used, Reading::Exact(3.0));

        // A 429 on Gemini marks only Gemini as Limited; Claude stays usable.
        let gemini_reset = families[1].resets_at.unwrap();
        let refused_at = later + TimeDelta::minutes(1);
        let err = update(
            &cache,
            room,
            refused_at,
            Some(Usage::default()),
            Some(Some(gemini_reset)),
            Some("gemini-4-carbon-high"),
            |_| anyhow::bail!("fake probe refusal"),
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
        update(&cache, room, start, None, None, None, |_| {
            Ok(single(4.0, reset))
        })?;
        let refused = start + TimeDelta::seconds(30);
        // The refusal starts a read, but under five points only the free `/usage` read runs.
        let read = update(
            &cache,
            room,
            refused,
            None,
            Some(Some(reset)),
            None,
            |probe| {
                assert!(!probe, "the guard must keep the probe from running");
                anyhow::bail!("agy /usage failed")
            },
        );
        assert!(read.is_err());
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
                resets_at: Some(paid_reset),
                ..entry
            })
            .collect();
        update_inner(&cache, room, now, None, None, None, true, |_| {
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
        let read = |_| {
            probes.set(probes.get() + 1);
            // Claude, not Gemini: only Claude gets local call estimates.
            let mut readings = parse_families(SAMPLE).unwrap();
            for reading in &mut readings {
                reading.family = "Claude".into();
            }
            Ok(readings)
        };
        update(&cache, room, start, None, None, None, read)?;
        let window = |now| read_agy_cached(&cache, room, now).windows.remove(0);
        assert_eq!(window(start).used, Reading::Exact(6.0));
        assert_eq!(window(start).resets_at, Some(reset));
        assert!(window(start).label("agy", start).starts_with("6% (read "));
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
            "~9% (estimated, last read 2 h ago)"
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
            |_| anyhow::bail!("fake probe refusal"),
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
        update(&cache, room, start, None, None, None, |_| {
            Ok(single(4.99, reset))
        })?;

        let now = start + READ_INTERVAL;
        let reads = Cell::new(0);
        let no_probe = |probe: bool| -> Result<Vec<FamilyReading>> {
            assert!(
                !probe,
                "a live reading under five points must prevent the probe"
            );
            reads.set(reads.get() + 1);
            anyhow::bail!("agy /usage failed")
        };
        assert!(update(&cache, room, now, None, None, None, no_probe).is_err());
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
        // The retry interval keeps the failed read from repeating.
        assert_eq!(reads.get(), 1);
        let limited = read_agy_cached(&cache, room, now);
        assert_eq!(limited.windows[0].used, Reading::Limited);
        assert_eq!(limited.error.as_deref(), Some(LIMITED_MESSAGE));

        let next_reset = reset + TimeDelta::days(7);
        update(&cache, room, reset, None, None, None, |probe| {
            assert!(probe);
            Ok(single(5.0, next_reset))
        })?;
        let later = reset + READ_INTERVAL;
        update(&cache, room, later, None, None, None, |_| {
            Ok(single(4.0, next_reset))
        })?;
        assert_eq!(
            read_agy_cached(&cache, room, later).windows[0].used,
            Reading::Exact(96.0)
        );
        Ok(())
    }

    #[test]
    fn one_family_under_five_points_still_reads_usage_for_every_family() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let cache = room.join("cache");
        let start: DateTime<Utc> = "2026-12-06T03:05:00Z".parse()?;
        let five = |family: &str, remaining| FamilyReading {
            family: family.into(),
            kind: Some(Kind::FiveHour),
            remaining,
            resets_at: Some(start + TimeDelta::hours(4)),
        };
        update(&cache, room, start, None, None, None, |_| {
            Ok(vec![five("Claude", 90.0), five("Gemini", 3.0)])
        })?;
        let later = start + FIVE_HOUR_READ_INTERVAL;
        let probe_allowed = Cell::new(None);
        update(&cache, room, later, None, None, None, |probe| {
            probe_allowed.set(Some(probe));
            Ok(vec![five("Claude", 80.0), five("Gemini", 3.0)])
        })?;
        assert_eq!(probe_allowed.get(), Some(false));
        let quota = read_agy_cached(&cache, room, later);
        assert_eq!(quota.windows[0].name, "5 h Claude");
        assert_eq!(quota.windows[0].read_at, Some(later));
        assert_eq!(quota.windows[0].used, Reading::Exact(22.0));
        Ok(())
    }

    #[test]
    fn a_refusal_on_a_family_the_reading_omits_survives_the_read() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let cache = room.join("cache");
        let start: DateTime<Utc> = "2026-12-06T03:05:00Z".parse()?;
        let readings = parse_usage(USAGE).unwrap();
        update(&cache, room, start, None, None, None, |_| {
            Ok(readings.clone())
        })?;
        // GPT models draw from the Claude pool, so their 429 limits that pool.
        assert_eq!(model_family("gpt-6-luna").as_deref(), Some("Claude"));
        let refused_at = start + TimeDelta::minutes(5);
        let reset = start + TimeDelta::hours(3);
        let read = update(
            &cache,
            room,
            refused_at,
            Some(Usage::default()),
            Some(Some(reset)),
            Some("gpt-6-luna"),
            |_| anyhow::bail!("agy /usage failed"),
        );
        assert!(read.is_err());
        let quota = read_agy_cached(&cache, room, refused_at);
        assert_eq!(quota.windows[0].name, "5 h Claude");
        assert_eq!(
            quota.for_model(Some("gpt-6-luna")).error.as_deref(),
            Some(LIMITED_MESSAGE)
        );

        // A reading that leaves out a family keeps that family's refusal.
        let later = refused_at + RETRY_INTERVAL;
        let read = Cell::new(false);
        update(
            &cache,
            room,
            later,
            Some(Usage::default()),
            Some(Some(reset)),
            Some("mystery-pro"),
            |_| {
                read.set(true);
                Ok(readings.clone())
            },
        )?;
        assert!(read.get(), "the refusal must start a read");
        let quota = read_agy_cached(&cache, room, later);
        let mystery = quota.for_model(Some("mystery-pro"));
        assert!(mystery.windows.iter().all(|w| w.name.contains("Mystery")));
        assert_eq!(mystery.windows[0].used, Reading::Limited);
        Ok(())
    }

    #[test]
    fn a_corrupt_cache_names_the_cause() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cache = dir.path().join("cache");
        fs::create_dir(&cache)?;
        fs::write(cache.join(CACHE), "{not json")?;
        let quota = read_agy_cached(&cache, dir.path(), Utc::now());
        let error = quota.error.unwrap();
        assert!(error.starts_with("Cannot read agy quota cache"), "{error}");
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
        update(&cache, room, stale, None, None, None, |_| {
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
                |_| panic!("a probe is already in flight"),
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
    fn the_probe_never_supplies_gemini_and_local_calls_never_estimate_it() -> Result<()> {
        let mut readings = parse_families(SAMPLE).unwrap();
        readings.push(FamilyReading {
            family: "Claude".into(),
            kind: None,
            remaining: 80.0,
            resets_at: readings[0].resets_at,
        });
        let kept = without_gemini(readings)?;
        assert!(kept.iter().all(|reading| reading.family == "Claude"));
        assert!(without_gemini(parse_families(SAMPLE).unwrap()).is_err());

        let now: DateTime<Utc> = "2026-12-01T17:20:00Z".parse()?;
        let observation = Observation {
            remaining: 90.0,
            resets_at: Some(now + TimeDelta::hours(3)),
            read_at: now,
            kind: Some(Kind::FiveHour),
        };
        let state = |calls| FamilyState {
            reading: Some(observation.clone()),
            calls,
            input: 40_000 * calls,
            output: 5_000 * calls,
            ..FamilyState::default()
        };
        let used = |family: &str, calls| {
            Cache::family_windows(family, &state(calls), None, false, 4.0, now)[0].used
        };
        assert_eq!(used("Gemini", 3), Reading::Exact(12.0)); // 10 used + the 2-point margin
        assert!(matches!(used("Claude", 3), Reading::Estimate(_)));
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

    #[test]
    fn parses_paid_usage_output_into_both_windows_per_family() {
        let readings = parse_usage(USAGE).unwrap();
        assert_eq!(readings.len(), 4);
        let find = |family: &str, kind| {
            readings
                .iter()
                .find(|reading| reading.family == family && reading.kind == Some(kind))
                .unwrap()
        };
        let weekly = find("Gemini", Kind::Weekly);
        assert_eq!(weekly.remaining, 95.0);
        assert_eq!(
            weekly.resets_at.unwrap().to_rfc3339(),
            "2026-12-13T03:04:08+00:00"
        );
        let five = find("Gemini", Kind::FiveHour);
        assert_eq!(five.remaining, 86.0);
        assert_eq!(
            five.resets_at.unwrap().to_rfc3339(),
            "2026-12-06T08:04:08+00:00"
        );
        // The Claude and GPT pool is the Claude family.
        assert_eq!(find("Claude", Kind::Weekly).remaining, 100.0);
        assert_eq!(find("Claude", Kind::FiveHour).remaining, 100.0);
    }

    #[test]
    fn parses_free_and_plus_usage_with_a_weekly_line_only() {
        let text = b"Gemini Models\tWeekly Limit Remaining\t94%\t2026-12-08T20:07:57Z\n";
        let readings = parse_usage(text).unwrap();
        assert_eq!(
            readings,
            vec![FamilyReading {
                family: "Gemini".into(),
                kind: Some(Kind::Weekly),
                remaining: 94.0,
                resets_at: Some("2026-12-08T20:07:57Z".parse().unwrap()),
            }]
        );
    }

    #[test]
    fn a_usage_reset_in_1970_means_never_used() {
        let readings = parse_usage(USAGE).unwrap();
        let claude: Vec<_> = readings
            .iter()
            .filter(|reading| reading.family == "Claude")
            .collect();
        assert_eq!(claude.len(), 2);
        assert!(claude.iter().all(|reading| reading.resets_at.is_none()));
        assert!(
            readings
                .iter()
                .filter(|reading| reading.family == "Gemini")
                .all(|reading| reading.resets_at.is_some())
        );
    }

    #[test]
    fn an_empty_usage_reset_keeps_the_pool_as_never_used() {
        let text = b"Gemini Models\tWeekly Limit Remaining\t89%\t2026-12-20T03:04:08Z\n\
Claude and GPT models\tWeekly Limit Remaining\t100%\t\n\
Claude and GPT models\tFive Hour Limit Remaining\t100%\t\n";
        let readings = parse_usage(text).unwrap();
        let claude: Vec<_> = readings
            .iter()
            .filter(|reading| reading.family == "Claude")
            .collect();
        assert_eq!(claude.len(), 2);
        assert!(claude.iter().all(|reading| reading.resets_at.is_none()));
        assert_eq!(readings.len(), 3);
    }

    #[test]
    fn garbage_usage_output_is_not_a_reading_and_falls_back_to_the_probe() -> Result<()> {
        for garbage in [
            b"".as_slice(),
            b"Error: not logged in\n",
            b"Gemini Models\tSomething Else\t95%\t2026-12-13T03:04:08Z\n",
            b"Gemini Models\tWeekly Limit Remaining\tmany\t2026-12-13T03:04:08Z\n",
            b"Gemini Models\tWeekly Limit Remaining\t150%\t2026-12-13T03:04:08Z\n",
            b"Gemini Models\tWeekly Limit Remaining\t95%\tsoon\n",
            b"Gemini Models\tWeekly Limit Remaining\t95%\n",
            &[0xff, 0xfe, b'\t'],
        ] {
            assert!(parse_usage(garbage).is_none(), "{garbage:?}");
        }
        // A status line before the table does not hide it.
        let noisy = [b"Loading...\n".as_slice(), USAGE].concat();
        assert_eq!(parse_usage(&noisy).unwrap().len(), 4);

        let probe_readings = parse_families(PAID).unwrap();
        let probed = Cell::new(0);
        let fallback = || {
            probed.set(probed.get() + 1);
            Ok(probe_readings.clone())
        };
        let read = read_with(
            || parse_usage(b"garbage").context("agy /usage printed no quota lines"),
            fallback,
        )?;
        assert_eq!(probed.get(), 1);
        assert_eq!(read, probe_readings);
        // A usable /usage reply never reaches the probe.
        let read = read_with(
            || parse_usage(USAGE).context("no lines"),
            || panic!("the probe costs quota and must not run"),
        )?;
        assert_eq!(read.len(), 4);
        // A failing /usage command falls back too.
        let read = read_with(|| anyhow::bail!("agy /usage failed"), fallback)?;
        assert_eq!(probed.get(), 2);
        assert_eq!(read, probe_readings);
        Ok(())
    }

    #[test]
    fn usage_gives_a_paid_plan_both_windows_per_family() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let cache = room.join("cache");
        let start: DateTime<Utc> = "2026-12-06T03:05:00Z".parse()?;
        let readings = parse_usage(USAGE).unwrap();
        update(&cache, room, start, None, None, None, |_| {
            Ok(readings.clone())
        })?;
        let quota = read_agy_cached(&cache, room, start);
        let names: Vec<_> = quota.windows.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(
            names,
            ["5 h Claude", "Weekly Claude", "5 h Gemini", "Weekly Gemini"]
        );
        // Remaining becomes used. The 5 h window of a used pool keeps the 2 point margin:
        // 86% remaining -> 84% effective -> 16% used. A never-used pool has no reset and
        // reads 0% used; the weekly window has no margin.
        assert_eq!(quota.windows[0].used, Reading::Exact(0.0));
        assert_eq!(quota.windows[0].resets_at, None);
        assert_eq!(quota.windows[1].used, Reading::Exact(0.0));
        assert_eq!(quota.windows[1].resets_at, None);
        assert_eq!(quota.windows[2].used, Reading::Exact(16.0));
        assert_eq!(
            quota.windows[2].resets_at,
            Some("2026-12-06T08:04:08Z".parse()?)
        );
        assert_eq!(quota.windows[3].used, Reading::Exact(5.0));
        assert_eq!(
            quota.windows[3].resets_at,
            Some("2026-12-13T03:04:08Z".parse()?)
        );
        assert_eq!(quota.plan.as_deref(), Some("AI Pro or Ultra"));
        assert_eq!(quota.error, None);

        // Both windows of a family follow the call's model.
        let gemini = quota.for_model(Some("gemini-4-carbon-high"));
        assert_eq!(gemini.windows.len(), 2);
        assert_eq!(gemini.windows[0].name, "5 h Gemini");
        assert_eq!(gemini.windows[1].name, "Weekly Gemini");

        // After the 5 h reset only that window goes unknown; the weekly one stays.
        let after = read_agy_cached(&cache, room, "2026-12-06T08:05:00Z".parse()?);
        assert_eq!(after.windows[2].used, Reading::Unknown);
        assert_eq!(after.windows[3].used, Reading::Exact(5.0));
        // The unused pool never expires, but it is read again after the hour.
        assert_eq!(after.windows[0].used, Reading::Exact(0.0));
        let probes = Cell::new(0);
        let read = |_| {
            probes.set(probes.get() + 1);
            Ok(readings.clone())
        };
        update(
            &cache,
            room,
            start + TimeDelta::minutes(59),
            None,
            None,
            None,
            read,
        )?;
        assert_eq!(probes.get(), 0);
        update(
            &cache,
            room,
            start + TimeDelta::hours(1),
            None,
            None,
            None,
            read,
        )?;
        assert_eq!(probes.get(), 1);

        // A weekly 429 limits the weekly window of that family only.
        let refused_at = start + TimeDelta::hours(1) + TimeDelta::minutes(1);
        let weekly_reset: DateTime<Utc> = "2026-12-13T03:04:08Z".parse()?;
        let _ = update(
            &cache,
            room,
            refused_at,
            Some(Usage::default()),
            Some(Some(weekly_reset)),
            Some("gemini-4-carbon-high"),
            |_| anyhow::bail!("fake probe refusal"),
        );
        let quota = read_agy_cached(&cache, room, refused_at);
        assert_eq!(quota.windows[2].name, "5 h Gemini");
        // Gemini is only the `/usage` number: the recorded call does not estimate it.
        assert_eq!(quota.windows[2].used, Reading::Exact(16.0));
        assert_eq!(quota.windows[3].name, "Weekly Gemini");
        assert_eq!(quota.windows[3].used, Reading::Limited);
        assert_eq!(quota.windows[1].used, Reading::Exact(0.0));
        Ok(())
    }

    #[test]
    fn usage_on_a_weekly_only_plan_keeps_the_single_weekly_window() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let cache = room.join("cache");
        let start: DateTime<Utc> = "2026-12-06T03:05:00Z".parse()?;
        let readings =
            parse_usage(b"Gemini Models\tWeekly Limit Remaining\t94%\t2026-12-08T20:07:57Z\n")
                .unwrap();
        update(&cache, room, start, None, None, None, |_| {
            Ok(readings.clone())
        })?;
        let quota = read_agy_cached(&cache, room, start);
        assert_eq!(quota.windows.len(), 1);
        assert_eq!(quota.windows[0].name, "Weekly");
        assert_eq!(quota.windows[0].used, Reading::Exact(6.0));
        assert_eq!(quota.plan, None);
        Ok(())
    }
}
