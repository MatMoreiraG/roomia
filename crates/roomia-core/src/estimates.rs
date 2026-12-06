//! Learns how far jobs overrun their estimate, per agent and role, without spending tokens.
//!
//! A job is overdue (orange) once it runs past its margin: the leader's explicit estimate, or the
//! median of that agent's recent jobs in the same role, times a factor learned from earlier
//! estimating mistakes. `estimates.json` in the room keeps the last [`WINDOW`] ratios per case.

use std::{collections::BTreeMap, fs, path::Path};

use anyhow::Result;
use chrono::Utc;
use serde::{Deserialize, Serialize};

use crate::{jobs::statusline_jobs, room::atomic_write, statusline::medians};

pub const WINDOW: usize = 10;
pub const MAX_FACTOR: f64 = 4.0;
const FILE: &str = "estimates.json";

/// Ratios (actual / limit) for one agent and role. `median` follows jobs limited by the median of
/// past jobs, `explicit` follows jobs whose leader gave an estimate. Newest last.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Series {
    #[serde(default)]
    pub median: Vec<f64>,
    #[serde(default)]
    pub explicit: Vec<f64>,
}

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
}

/// One series per agent and role. A role recorded under its name from before #98 (`senior`)
/// counts as the role it became (`operator`).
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
    pub fn factor(&self, explicit: bool) -> f64 {
        factor(if explicit {
            &self.explicit
        } else {
            &self.median
        })
    }

    pub fn push(&mut self, explicit: bool, ratio: f64) {
        if !ratio.is_finite() || ratio <= 0.0 {
            return;
        }
        let ratios = if explicit {
            &mut self.explicit
        } else {
            &mut self.median
        };
        ratios.push(ratio.min(MAX_FACTOR));
        let extra = ratios.len().saturating_sub(WINDOW);
        ratios.drain(..extra);
    }
}

impl Estimates {
    /// A missing or corrupt file is ignored.
    pub fn load(room: &Path) -> Self {
        fs::read(room.join(FILE))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, room: &Path) -> Result<()> {
        atomic_write(&room.join(FILE), &serde_json::to_vec_pretty(self)?)
    }

    pub fn series(&self, agent: &str, role: Option<&str>) -> Option<&Series> {
        self.0.get(&key(agent, role))
    }

    pub fn record(&mut self, agent: &str, role: Option<&str>, explicit: bool, ratio: f64) {
        self.0
            .entry(key(agent, role))
            .or_default()
            .push(explicit, ratio);
    }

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
    let factor = series.map_or(1.0, |series| series.factor(explicit));
    // The factor only raises a limit; rounding up applies once it does.
    let margin_s = if factor > 1.0 {
        (base_s * factor).ceil().max(base_s)
    } else {
        base_s
    };
    Some(Limit {
        base_s,
        factor,
        margin_s,
        explicit,
    })
}

/// The table `roomia estimates` prints: per agent and role, the current median, the learned
/// factor and the margin that follows from them.
pub fn table(room: &Path) -> String {
    let estimates = Estimates::load(room);
    let medians = medians(&statusline_jobs(room), Utc::now());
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
            explicit: vec![],
        };
        let explicit = limit(Some(2.0), Some(10.0), Some(&series)).unwrap();
        assert_eq!((explicit.base_s, explicit.margin_s), (120.0, 120.0));
        let median = limit(None, Some(10.0), Some(&series)).unwrap();
        assert_eq!((median.factor, median.margin_s), (3.0, 30.0));
        assert!(limit(None, None, Some(&series)).is_none());
    }
}
