//! Learns how far jobs overrun their estimate, per agent and role, without spending tokens.
//!
//! A job is overdue (orange) once it runs past its margin: a base duration times a factor learned
//! from earlier estimating mistakes. `estimates.json` in the room keeps the last [`WINDOW`]
//! ratios per case. The base ([`History::limit`], chosen by `roomia estimates backtest`):
//! - with a leader estimate: the estimate times the agent's leader factor, the median of
//!   actual / estimate over its last [`WINDOW`] clean jobs with an estimate (the leader guesses
//!   about 3.5x the real time, so it is usually below 1), kept within
//!   [`LEADER_FACTOR_FLOOR`]..=[`LEADER_FACTOR_CEIL`]; the bare estimate below [`MIN_JOBS`] jobs;
//! - without one: the hierarchical blend ([`blend`], k = [`BLEND_K`]) of the room's, the agent's
//!   and the agent+model+effort medians; the agent's median in the role while the room has fewer
//!   than [`MIN_JOBS`] clean jobs.
//!
//! Only clean jobs teach anything ([`clean_seconds`]): finished successfully, with a real
//! duration, not cancelled at merge and not SIGKILLed at the gate.

use std::{collections::BTreeMap, fs, path::Path};

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    jobs::{JobSummary, Status, statusline_jobs},
    room::atomic_write,
    statusline::{Medians, medians},
};

/// How many recent ratios each series keeps; older ones are dropped.
pub const WINDOW: usize = 10;
/// The highest overrun factor or leader factor allowed.
pub const MAX_FACTOR: f64 = 4.0;
/// A leader factor or the blend needs at least this many earlier clean jobs.
pub const MIN_JOBS: usize = 3;
/// The blend weighs a group of n jobs n / (n + k) against its parent.
pub const BLEND_K: f64 = 3.0;
/// Bounds of the leader factor: an estimate is never cut below a tenth nor raised past
/// [`MAX_FACTOR`] times.
pub const LEADER_FACTOR_FLOOR: f64 = 0.1;
/// The highest leader factor, the same cap as [`MAX_FACTOR`].
pub const LEADER_FACTOR_CEIL: f64 = MAX_FACTOR;
const FILE: &str = "estimates.json";

/// Ratios (actual / limit) for one agent and role. `median` follows jobs limited by the history
/// (the blend, formerly the role median), `explicit` jobs limited by the bare leader estimate and
/// `scaled` jobs limited by the estimate times the agent's leader factor. Newest last. Files
/// written before `scaled` existed load with it empty.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Series {
    #[serde(default)]
    pub median: Vec<f64>,
    #[serde(default)]
    pub explicit: Vec<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scaled: Vec<f64>,
}

/// The estimates file: one [`Series`] per agent and role key.
#[derive(Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Estimates(BTreeMap<String, Series>);

/// What a job is measured against.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Limit {
    /// Explicit estimate or median, before learning.
    pub base_s: f64,
    pub factor: f64,
    /// A job running longer than this is overdue.
    pub margin_s: f64,
    pub explicit: bool,
    /// The agent's leader factor already folded into `base_s`, when there was one.
    pub scale: Option<f64>,
}

/// One series per agent and role, regardless of the spelling in older records.
pub fn key(agent: &str, role: Option<&str>) -> String {
    format!("{agent}/{}", role.map_or("-", crate::roles::current_name))
}

/// p80 of the ratios, at least 1 and at most [`MAX_FACTOR`].
pub fn factor(ratios: &[f64]) -> f64 {
    let mut ratios: Vec<f64> = ratios
        .iter()
        .copied()
        .filter(|ratio| ratio.is_finite() && *ratio > 0.0)
        .collect();
    if ratios.is_empty() {
        return 1.0;
    }
    ratios.sort_unstable_by(f64::total_cmp);
    let rank = (ratios.len() as f64 * 0.8).ceil() as usize;
    ratios[rank.clamp(1, ratios.len()) - 1].clamp(1.0, MAX_FACTOR)
}

impl Series {
    /// The p80 overrun factor of the explicit ratios, or of the median ratios when `explicit` is false.
    pub fn factor(&self, explicit: bool) -> f64 {
        factor(if explicit {
            &self.explicit
        } else {
            &self.median
        })
    }

    /// The overrun ratios that belong to a limit of this kind.
    pub fn ratios(&self, explicit: bool, scaled: bool) -> &[f64] {
        match (explicit, scaled) {
            (true, true) => &self.scaled,
            (true, false) => &self.explicit,
            (false, _) => &self.median,
        }
    }

    /// Adds a ratio to the median or explicit series, capped at [`MAX_FACTOR`] and trimmed to [`WINDOW`].
    pub fn push(&mut self, explicit: bool, ratio: f64) {
        self.push_to(explicit, false, ratio);
    }

    fn push_to(&mut self, explicit: bool, scaled: bool, ratio: f64) {
        if !ratio.is_finite() || ratio <= 0.0 {
            return;
        }
        let ratios = match (explicit, scaled) {
            (true, true) => &mut self.scaled,
            (true, false) => &mut self.explicit,
            (false, _) => &mut self.median,
        };
        ratios.push(ratio.min(MAX_FACTOR));
        let extra = ratios.len().saturating_sub(WINDOW);
        ratios.drain(..extra);
    }
}

impl Estimates {
    /// A missing or corrupt file is ignored.
    pub fn load(room: &Path) -> Self {
        let mut estimates: Self = fs::read(room.join(FILE))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let aliases: Vec<_> = estimates
            .0
            .keys()
            .filter_map(|entry| {
                let (agent, role) = entry.rsplit_once('/')?;
                let canonical = key(agent, Some(role));
                (canonical != *entry).then(|| (entry.clone(), canonical))
            })
            .collect();
        for (alias, canonical) in aliases {
            let mut older = estimates.0.remove(&alias).expect("alias exists");
            if let Some(newer) = estimates.0.remove(&canonical) {
                for (old, new) in [
                    (&mut older.median, newer.median),
                    (&mut older.explicit, newer.explicit),
                    (&mut older.scaled, newer.scaled),
                ] {
                    old.extend(new);
                    old.drain(..old.len().saturating_sub(WINDOW));
                }
            }
            estimates.0.insert(canonical, older);
        }
        estimates
    }

    /// Writes the series to estimates.json in the room, replacing any earlier file.
    pub fn save(&self, room: &Path) -> Result<()> {
        atomic_write(&room.join(FILE), &serde_json::to_vec_pretty(self)?)
    }

    /// The series recorded for this agent and role, if any.
    pub fn series(&self, agent: &str, role: Option<&str>) -> Option<&Series> {
        self.0.get(&key(agent, role))
    }

    /// Adds an actual/limit ratio to this agent and role's median or explicit series.
    pub fn record(&mut self, agent: &str, role: Option<&str>, explicit: bool, ratio: f64) {
        self.0
            .entry(key(agent, role))
            .or_default()
            .push(explicit, ratio);
    }

    /// Records `ratio` (actual / `limit.base_s`) in the series `limit` drew its factor from.
    pub fn record_for(&mut self, agent: &str, role: Option<&str>, limit: &Limit, ratio: f64) {
        self.0.entry(key(agent, role)).or_default().push_to(
            limit.explicit,
            limit.scale.is_some(),
            ratio,
        );
    }

    /// Every agent/role key with its series, in sorted order.
    pub fn rows(&self) -> impl Iterator<Item = (&str, &Series)> {
        self.0.iter().map(|(key, series)| (key.as_str(), series))
    }
}

/// The limit for a job, or `None` when it has neither an estimate nor history.
pub fn limit(
    estimate_minutes: Option<f64>,
    median: Option<f64>,
    series: Option<&Series>,
) -> Option<Limit> {
    let explicit = estimate_minutes.is_some();
    let base_s = estimate_minutes.map(|minutes| minutes * 60.0).or(median)?;
    Some(with_margin(base_s, explicit, None, series))
}

/// Applies the overrun factor learned for this kind of limit to `base_s`.
fn with_margin(base_s: f64, explicit: bool, scale: Option<f64>, series: Option<&Series>) -> Limit {
    let factor = series.map_or(1.0, |series| {
        factor(series.ratios(explicit, scale.is_some()))
    });
    // The factor only raises a limit; rounding up applies once it does.
    let margin_s = if factor > 1.0 {
        (base_s * factor).ceil().max(base_s)
    } else {
        base_s
    };
    Limit {
        base_s,
        factor,
        margin_s,
        explicit,
        scale,
    }
}

/// The median as `statusline::medians` takes it: the mean of the two middle values.
pub fn median(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut values = values.to_vec();
    values.sort_unstable_by(f64::total_cmp);
    let mid = values.len() / 2;
    Some((values[(values.len() - 1) / 2] + values[mid]) / 2.0)
}

/// The leader factor from an agent's actual / estimate ratios, oldest first: the median of the
/// last [`WINDOW`], within the floor and ceiling; `None` below [`MIN_JOBS`] ratios.
pub fn leader_factor(ratios: &[f64]) -> Option<f64> {
    let ratios: Vec<f64> = ratios
        .iter()
        .copied()
        .filter(|ratio| ratio.is_finite() && *ratio > 0.0)
        .collect();
    let recent = &ratios[ratios.len().saturating_sub(WINDOW)..];
    if recent.len() < MIN_JOBS {
        return None;
    }
    median(recent).map(|m| m.clamp(LEADER_FACTOR_FLOOR, LEADER_FACTOR_CEIL))
}

/// Hierarchical blend in log space: the room's median, shrunk toward the agent's median, then
/// toward the agent+model+effort median, each by n / (n + k). `None` while the room has fewer
/// than [`MIN_JOBS`] durations; an empty level stops the descent.
pub fn blend(room: &[f64], agent: &[f64], group: &[f64], k: f64) -> Option<f64> {
    if room.len() < MIN_JOBS {
        return None;
    }
    let mut log = median(room)?.ln();
    for level in [agent, group] {
        let Some(level_median) = median(level) else {
            break;
        };
        let n = level.len() as f64;
        let weight = n / (n + k);
        log = weight * level_median.ln() + (1.0 - weight) * log;
    }
    Some(log.exp())
}

/// Why a job that finished as `done` still teaches nothing, if it does not: its gate was
/// SIGKILLed or its merge was cancelled. Shared with the backtest.
pub fn dirty_done(error: &str, merge_state: &str) -> Option<&'static str> {
    if error.to_ascii_lowercase().contains("sigkill") {
        Some("blocked: gate SIGKILLed")
    } else if merge_state == "cancelled" {
        Some("cancelled")
    } else {
        None
    }
}

/// The duration of a clean job finished by `now`, else `None`. Failed, cancelled, quota-limited,
/// timed out and blocked jobs are not `done`; a `done` job is still left out by [`dirty_done`]
/// or when it has no real duration.
pub fn clean_seconds(job: &JobSummary, now: DateTime<Utc>) -> Option<f64> {
    if job.status != Status::Done {
        return None;
    }
    let finished = job.finished.filter(|&finished| finished <= now)?;
    let error = job.error.as_ref().and_then(Value::as_str).unwrap_or("");
    let merge_state = job
        .merge
        .as_ref()
        .and_then(|merge| merge.get("state"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if dirty_done(error, merge_state).is_some() {
        return None;
    }
    let seconds = (finished - job.started).num_milliseconds() as f64 / 1000.0;
    (seconds > 0.0).then_some(seconds)
}

struct Clean {
    agent: String,
    model: Option<String>,
    effort: Option<String>,
    estimate_s: Option<f64>,
    seconds: f64,
}

/// The room's clean finished jobs up to a moment, oldest finish first: what [`History::limit`]
/// learns from.
pub struct History {
    jobs: Vec<Clean>,
    medians: Medians,
}

impl History {
    /// Builds the history from the room's jobs: the clean ones up to `now`, oldest finish first.
    pub fn new(jobs: &[JobSummary], now: DateTime<Utc>) -> Self {
        let mut clean: Vec<(DateTime<Utc>, Clean)> = jobs
            .iter()
            .filter_map(|job| {
                let seconds = clean_seconds(job, now)?;
                let clean = Clean {
                    agent: job.agent.clone(),
                    model: job.model.clone(),
                    effort: job
                        .effort
                        .as_ref()
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    estimate_s: job
                        .estimate
                        .filter(|minutes| *minutes > 0.0)
                        .map(|minutes| minutes * 60.0),
                    seconds,
                };
                Some((job.finished?, clean))
            })
            .collect();
        clean.sort_by_key(|(finished, _)| *finished);
        Self {
            jobs: clean.into_iter().map(|(_, job)| job).collect(),
            medians: medians(jobs, now),
        }
    }

    /// The agent's leader factor, or `None` below [`MIN_JOBS`] clean jobs with an estimate.
    pub fn leader_factor(&self, agent: &str) -> Option<f64> {
        let ratios: Vec<f64> = self
            .jobs
            .iter()
            .filter(|job| job.agent == agent)
            .filter_map(|job| job.estimate_s.map(|estimate| job.seconds / estimate))
            .collect();
        leader_factor(&ratios)
    }

    /// The blend for a job of this agent, model and effort.
    pub fn blend(&self, agent: &str, model: Option<&str>, effort: Option<&str>) -> Option<f64> {
        let room: Vec<f64> = self.jobs.iter().map(|job| job.seconds).collect();
        let own: Vec<&Clean> = self.jobs.iter().filter(|job| job.agent == agent).collect();
        let group: Vec<f64> = own
            .iter()
            .filter(|job| job.model.as_deref() == model && job.effort.as_deref() == effort)
            .map(|job| job.seconds)
            .collect();
        let own: Vec<f64> = own.iter().map(|job| job.seconds).collect();
        blend(&room, &own, &group, BLEND_K)
    }

    /// The limit for a job, or `None` when it has neither an estimate nor history.
    pub fn limit(
        &self,
        agent: &str,
        role: Option<&str>,
        model: Option<&str>,
        effort: Option<&str>,
        estimate_minutes: Option<f64>,
        series: Option<&Series>,
    ) -> Option<Limit> {
        if let Some(minutes) = estimate_minutes {
            let scale = self.leader_factor(agent);
            let base_s = minutes * 60.0 * scale.unwrap_or(1.0);
            return Some(with_margin(base_s, true, scale, series));
        }
        let base_s = self.blend(agent, model, effort).or_else(|| {
            self.medians
                .get(&(agent.to_owned(), role.map(str::to_owned)))
                .copied()
        })?;
        Some(with_margin(base_s, false, None, series))
    }

    /// [`History::limit`] for a job the status line shows.
    pub fn limit_for(&self, job: &JobSummary, estimates: &Estimates) -> Option<Limit> {
        self.limit(
            &job.agent,
            job.role.as_deref(),
            job.model.as_deref(),
            job.effort.as_ref().and_then(Value::as_str),
            job.estimate,
            estimates.series(&job.agent, job.role.as_deref()),
        )
    }
}

/// The table `roomia estimates` prints: per agent and role, the current median, the learned
/// factor and the margin that follows from them.
pub fn table(room: &Path) -> String {
    let estimates = Estimates::load(room);
    let jobs = statusline_jobs(room);
    let now = Utc::now();
    let medians = medians(&jobs, now);
    let history = History::new(&jobs, now);
    let mut keys: BTreeMap<String, (Option<f64>, Series)> = BTreeMap::new();
    for ((agent, role), median) in &medians {
        keys.entry(key(agent, role.as_deref())).or_default().0 = Some(*median);
    }
    for (name, series) in estimates.rows() {
        keys.entry(name.to_owned()).or_default().1 = series.clone();
    }
    if keys.is_empty() {
        return "No finished jobs yet.\n".into();
    }
    let ratios = |ratios: &[f64]| {
        let list: Vec<_> = ratios.iter().map(|ratio| format!("{ratio:.1}")).collect();
        format!("[{}]", list.join(" "))
    };
    let mut out = format!(
        "{:<24} {:>8} {:>7} {:>8}  ratios (newest last)\n",
        "agent/role", "median", "factor", "margin"
    );
    for (name, (median, series)) in keys {
        let factor = series.factor(false);
        out.push_str(&format!(
            "{name:<24} {:>8} {factor:>7.2} {:>8}  {}\n",
            median.map_or("-".into(), |median| format!("{median:.0}s")),
            median.map_or("-".into(), |median| format!(
                "{:.0}s",
                limit(None, Some(median), Some(&series)).map_or(median, |limit| limit.margin_s)
            )),
            ratios(&series.median),
        ));
        if !series.explicit.is_empty() {
            out.push_str(&format!(
                "{:<24} {:>8} {:>7.2} {:>8}  {}\n",
                format!("  {name} (leader estimate)"),
                "-",
                series.factor(true),
                "x estimate",
                ratios(&series.explicit),
            ));
        }
        if !series.scaled.is_empty() {
            out.push_str(&format!(
                "{:<24} {:>8} {:>7.2} {:>8}  {}\n",
                format!("  {name} (estimate x agent factor)"),
                "-",
                self::factor(&series.scaled),
                "x limit",
                ratios(&series.scaled),
            ));
        }
    }
    let mut agents: Vec<&str> = history.jobs.iter().map(|job| job.agent.as_str()).collect();
    agents.sort_unstable();
    agents.dedup();
    let factors: Vec<String> = agents
        .iter()
        .filter_map(|agent| {
            history
                .leader_factor(agent)
                .map(|scale| format!("{agent} {scale:.2}"))
        })
        .collect();
    if !factors.is_empty() {
        out.push_str(&format!(
            "\nLeader estimate x agent factor (median actual/estimate, last {WINDOW} clean jobs): {}\n",
            factors.join(", ")
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn factor_is_p80_floored_at_one_and_capped_at_four() {
        assert_eq!(factor(&[]), 1.0);
        assert_eq!(factor(&[0.5, 1.0, 1.0]), 1.0);
        assert_eq!(factor(&[1.0, 1.0, 1.0, 1.0, 2.0]), 1.0);
        assert_eq!(factor(&[1.0, 1.0, 1.0, 2.0, 2.0]), 2.0);
        assert_eq!(factor(&[9.0; 5]), MAX_FACTOR);
        assert_eq!(factor(&[f64::NAN, -1.0]), 1.0);
    }

    #[test]
    fn keeps_only_the_last_ten_ratios_and_caps_each() {
        let mut series = Series::default();
        series.push(false, 3.0);
        for _ in 0..WINDOW {
            series.push(false, 1.0);
        }
        assert_eq!(series.median, [1.0; WINDOW]);
        series.push(true, 50.0);
        assert_eq!(series.explicit, [MAX_FACTOR]);
    }

    #[test]
    fn explicit_limits_are_never_lowered_and_use_their_own_factor() {
        let series = Series {
            median: vec![3.0; 5],
            ..Series::default()
        };
        let explicit = limit(Some(2.0), Some(10.0), Some(&series)).unwrap();
        assert_eq!((explicit.base_s, explicit.margin_s), (120.0, 120.0));
        let median = limit(None, Some(10.0), Some(&series)).unwrap();
        assert_eq!((median.factor, median.margin_s), (3.0, 30.0));
        assert!(limit(None, None, Some(&series)).is_none());
    }

    const NOW: i64 = 1_800_000_000;

    fn at(seconds_ago: i64) -> DateTime<Utc> {
        DateTime::from_timestamp_secs(NOW - seconds_ago).unwrap()
    }

    /// A job record as the status line reads it, finished `ago` seconds before [`NOW`].
    fn job(
        id: &str,
        agent: &str,
        effort: &str,
        estimate: Option<f64>,
        seconds: i64,
        ago: i64,
    ) -> serde_json::Value {
        serde_json::json!({
            "id": id, "agent": agent, "role": "senior", "model": "m", "effort": effort,
            "status": "done", "estimate": estimate, "timeout_seconds": 3600.0,
            "started": at(ago + seconds), "finished": at(ago), "error": null,
        })
    }

    fn summaries(values: &[serde_json::Value]) -> Vec<JobSummary> {
        values
            .iter()
            .map(|value| serde_json::from_value(value.clone()).unwrap())
            .collect()
    }

    #[test]
    fn estimates_with_an_explicit_estimate_scale_it_by_the_agents_leader_factor() {
        // Twelve codex jobs against 10-minute estimates: only the last ten count. Their ratios
        // are 0.2..=0.65 (the first two, 3.0, are too old), so the median is 0.425.
        let values: Vec<_> = (0..12)
            .map(|i| {
                let seconds = if i < 2 { 1800 } else { 120 + 30 * (i - 2) };
                job(
                    &format!("c{i}"),
                    "codex",
                    "high",
                    Some(10.0),
                    seconds,
                    1000 - i * 10,
                )
            })
            .collect();
        let history = History::new(&summaries(&values), at(0));
        assert!((history.leader_factor("codex").unwrap() - 0.425).abs() < 1e-9);
        let found = history
            .limit(
                "codex",
                Some("senior"),
                Some("m"),
                Some("high"),
                Some(10.0),
                None,
            )
            .unwrap();
        assert!(found.explicit);
        assert_eq!(found.scale, Some(history.leader_factor("codex").unwrap()));
        assert!((found.base_s - 255.0).abs() < 1e-9);
        // No overrun learned yet for this kind of limit: the margin is the base.
        assert_eq!((found.factor, found.margin_s), (1.0, found.base_s));
        // The overrun factor of a scaled limit comes from its own series only.
        let mut table = Estimates::default();
        for _ in 0..5 {
            table.record_for("codex", Some("senior"), &found, 2.0);
        }
        table.record("codex", Some("senior"), true, 3.0);
        let series = table.series("codex", Some("senior"));
        let again = history
            .limit(
                "codex",
                Some("senior"),
                Some("m"),
                Some("high"),
                Some(10.0),
                series,
            )
            .unwrap();
        assert_eq!(again.factor, 2.0);
        assert_eq!(again.margin_s, (found.base_s * 2.0).ceil());
        // The factor stays within its floor and ceiling.
        assert_eq!(leader_factor(&[0.01; 5]), Some(LEADER_FACTOR_FLOOR));
        assert_eq!(leader_factor(&[50.0; 5]), Some(LEADER_FACTOR_CEIL));
    }

    #[test]
    fn estimates_without_an_estimate_use_the_blend_with_k_three() {
        let values = [
            job("a", "claude", "high", None, 1000, 500),
            job("b", "claude", "high", None, 1000, 400),
            job("c", "codex", "high", None, 100, 300),
            job("d", "codex", "high", None, 200, 200),
            job("e", "codex", "low", None, 400, 100),
        ];
        let history = History::new(&summaries(&values), at(0));
        // Room median 400; codex (n=3) median 200 weighs 3/6; codex+m+high (n=2) median 150
        // weighs 2/5.
        let agent = (0.5 * 200f64.ln() + 0.5 * 400f64.ln()).exp();
        let expected = (0.4 * 150f64.ln() + 0.6 * agent.ln()).exp();
        let found = history
            .limit("codex", Some("senior"), Some("m"), Some("high"), None, None)
            .unwrap();
        assert!(!found.explicit && found.scale.is_none());
        assert!((found.base_s - expected).abs() < 1e-6, "{}", found.base_s);
        // An agent with no history of its own gets the room's median.
        let new = history
            .limit("gemini", None, None, None, None, None)
            .unwrap();
        assert!((new.base_s - 400.0).abs() < 1e-9);
    }

    #[test]
    fn estimates_with_too_few_jobs_fall_back() {
        // Two clean jobs: no leader factor and no blend yet.
        let values = [
            job("a", "codex", "high", Some(10.0), 100, 300),
            job("b", "codex", "high", Some(10.0), 300, 200),
        ];
        let history = History::new(&summaries(&values), at(0));
        assert_eq!(history.leader_factor("codex"), None);
        assert_eq!(history.blend("codex", Some("m"), Some("high")), None);
        // The bare estimate.
        let explicit = history
            .limit(
                "codex",
                Some("senior"),
                Some("m"),
                Some("high"),
                Some(10.0),
                None,
            )
            .unwrap();
        assert_eq!((explicit.base_s, explicit.scale), (600.0, None));
        // The agent's median in the role, else nothing (80% of the timeout downstream).
        let median = history
            .limit("codex", Some("senior"), Some("m"), Some("high"), None, None)
            .unwrap();
        assert_eq!(median.base_s, 200.0);
        assert!(
            history
                .limit("codex", Some("intern"), None, None, None, None)
                .is_none()
        );
    }

    #[test]
    fn estimates_ignore_dirty_jobs() {
        let clean = [
            job("a", "codex", "high", Some(10.0), 300, 900),
            job("b", "codex", "high", Some(10.0), 300, 800),
            job("c", "codex", "high", Some(10.0), 300, 700),
        ];
        let mut dirty = Vec::new();
        for (id, status) in [
            ("f", "failed"),
            ("t", "timeout"),
            ("q", "limit_hit"),
            ("b", "blocked"),
            ("r", "running"),
        ] {
            let mut value = job(id, "codex", "high", Some(1.0), 5000, 600);
            value["status"] = status.into();
            dirty.push(value);
        }
        let mut cancelled = job("x", "codex", "high", Some(1.0), 5000, 500);
        cancelled["error"] = "cancelled".into();
        cancelled["status"] = "failed".into();
        dirty.push(cancelled);
        let mut killed = job("k", "codex", "high", Some(1.0), 5000, 400);
        killed["error"] = "Check gate: git ls-files failed (signal: 9 (SIGKILL))".into();
        dirty.push(killed);
        let mut unmerged = job("u", "codex", "high", Some(1.0), 5000, 300);
        unmerged["merge"] = serde_json::json!({"state": "cancelled"});
        dirty.push(unmerged);
        // Finished after the moment the limit is taken: not known yet.
        dirty.push(job("late", "codex", "high", Some(1.0), 5000, -100));
        let jobs = summaries(&dirty);
        assert!(jobs.iter().all(|job| clean_seconds(job, at(0)).is_none()));
        let all: Vec<_> = clean.iter().chain(&dirty).cloned().collect();
        let history = History::new(&summaries(&all), at(0));
        assert_eq!(history.leader_factor("codex"), Some(0.5));
        let blend = history.blend("codex", Some("m"), Some("high")).unwrap();
        assert!((blend - 300.0).abs() < 1e-9, "{blend}");
        assert_eq!(medians(&summaries(&all), at(0)).len(), 1);
    }

    #[test]
    fn estimates_files_from_before_the_agent_factor_still_load() {
        let room = tempfile::tempdir().unwrap();
        fs::write(
            room.path().join(FILE),
            r#"{"codex/operator": {"median": [1.5], "explicit": [2.0]}, "codex/senior": {"median": [1.8]}, "claude/-": {}}"#,
        )
        .unwrap();
        let table = Estimates::load(room.path());
        let series = table.series("codex", Some("senior")).unwrap();
        assert_eq!(series.median, [1.5, 1.8]);
        assert_eq!(series.explicit, [2.0]);
        assert!(series.scaled.is_empty());
        assert!(table.series("claude", None).is_some());
        table.save(room.path()).unwrap();
        let saved = fs::read_to_string(room.path().join(FILE)).unwrap();
        assert!(!saved.contains("scaled"), "{saved}");
        assert!(!saved.contains("codex/operator"), "{saved}");
    }
}
