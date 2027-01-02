//! Quota readings and limits: one [`Quota`] per account, its windows, and the caps and ask levels
//! that decide whether a call may start.

use std::{
    env, fmt,
    fs::{self, File},
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    time::SystemTime,
};

use anyhow::Result;
use chrono::{DateTime, Local, Utc};
use serde_json::Value;

mod agy;
mod claude;
mod cli_usage;
mod codex;
pub mod copilot;
mod cursor;
mod devin;
pub(crate) mod limits;

pub use limits::{
    Budgets, BudgetsFile, Limit, LimitReached, Limits, Period, config_root, set_budget,
};
mod opencode;

pub use opencode::{
    FreeAllowance, ProviderState, ProviderStatus, clear_provider, free_allowance,
    learn_opencode_providers, model_provider, opencode_providers, read_opencode,
    read_opencode_cached, return_time,
};
pub(crate) use opencode::{
    clear_command, opencode_limited, out_of_balance, provider_out_reason, record_model_busy,
    record_opencode_limit, record_opencode_success, record_provider_limit, record_provider_out,
    record_provider_outcome, refusal_reason,
};

pub(crate) use cursor::record_cursor_limit;
pub use cursor::{read_cursor, refresh_cursor, refresh_cursor_forced};
#[cfg(all(test, unix))]
pub(crate) use cursor::{read_cursor_in, record_cursor_limit_in};
pub use devin::{read_devin, refresh_devin, refresh_devin_forced};

pub(crate) use agy::{agy_usage_succeeds, record_agy};
pub use agy::{read_agy, refresh_agy, refresh_agy_forced};

#[cfg(test)]
pub(crate) use claude::read_claude_cached;
pub use claude::{cache_claude_status, read_claude_account};
pub(crate) use claude::{claude_cache_dir, claude_info, write_claude_cache};

pub use codex::{cache_codex_rates, read_codex_account};
pub(crate) use codex::{codex_sessions, rollouts, worker_sessions};
#[cfg(test)]
pub(crate) use codex::{read_codex_in, write_codex_cache};

/// A rough share of the 5 h window one minute of agent work uses, to tell whether an estimate
/// fits; real use varies widely with the model and effort.
pub const FIVE_HOUR_PERCENT_PER_MINUTE: f64 = 1.0;
/// A Claude or Codex reading older than this may hide work done since.
pub const STALE_READING: chrono::TimeDelta = chrono::TimeDelta::minutes(30);
/// A reading older than this is flagged stale in displays only; routing and warnings keep
/// using `STALE_READING`.
pub const DISPLAY_STALE: chrono::TimeDelta = chrono::TimeDelta::minutes(1);

/// One account's quota: its windows, effective limits, plan name and any reader error.
#[derive(Clone, Debug, PartialEq)]
pub struct Quota {
    pub agent: String,
    pub windows: Vec<Window>,
    pub limits: Limits,
    pub plan: Option<String>,
    pub error: Option<String>,
}

impl Quota {
    /// Attaches limits, adding any windows they name that the reading lacks (except for agy) and merging their errors.
    pub fn with_limits(mut self, limits: Limits) -> Self {
        if self.agent != "agy" || self.windows.is_empty() {
            self.windows
                .extend(limits.missing_windows(&self.windows).collect::<Vec<_>>());
        }
        for diagnostic in limits.error().into_iter().chain(limits.warning()) {
            self.error = Some(match self.error {
                Some(error) => format!("{error}; {diagnostic}"),
                None => diagnostic.to_owned(),
            });
        }
        self.limits = limits;
        self
    }

    /// The limit that applies to this window, if one is configured.
    pub fn limit_for(&self, window: &Window) -> Option<&Limit> {
        limit_in(&self.agent, &self.limits, window)
    }

    /// Narrow multi-family windows (such as `agy`'s `5 h Claude` and `5 h Gemini`) to the pool
    /// matching `model`. Unknown or omitted models fall back to the tightest (lowest remaining)
    /// family window.
    pub fn for_model(&self, model: Option<&str>) -> Self {
        if self.windows.len() <= 1 || !self.windows.iter().any(|window| window.family().is_some()) {
            return self.clone();
        }
        let selected = model
            .and_then(agy::model_family)
            .and_then(|family| {
                let matched: Vec<_> = self
                    .windows
                    .iter()
                    .filter(|window| {
                        window
                            .family()
                            .is_some_and(|name| name.eq_ignore_ascii_case(&family))
                    })
                    .cloned()
                    .collect();
                (!matched.is_empty()).then_some(matched)
            })
            .unwrap_or_else(|| {
                self.windows
                    .iter()
                    .max_by(|a, b| compare_tightest(a, b))
                    .cloned()
                    .into_iter()
                    .collect()
            });
        let mut error = if selected
            .iter()
            .any(|window| window.used == Reading::Limited)
        {
            Some(agy::LIMITED_MESSAGE.to_owned())
        } else if selected
            .iter()
            .all(|window| window.used == Reading::Unknown)
        {
            Some(agy::NO_READING.to_owned())
        } else {
            None
        };
        // The window status and the limit diagnostics are worked out again for the selected
        // windows; any other part of the error (a reader error) is kept.
        let recomputed = [agy::LIMITED_MESSAGE, agy::NO_READING]
            .into_iter()
            .chain(self.limits.error())
            .chain(self.limits.warning())
            .collect::<Vec<_>>();
        let kept = self
            .error
            .iter()
            .flat_map(|error| error.split("; "))
            .filter(|part| !recomputed.contains(part));
        for diagnostic in kept.chain(self.limits.error()).chain(self.limits.warning()) {
            error = Some(match error {
                Some(existing) => format!("{existing}; {diagnostic}"),
                None => diagnostic.to_owned(),
            });
        }
        Self {
            agent: self.agent.clone(),
            windows: selected,
            limits: self.limits.clone(),
            plan: self.plan.clone(),
            error,
        }
    }

    /// Checks the configured caps against the readings now, without a forecast.
    pub fn check_limits(&self) -> Result<()> {
        self.check_caps(Default::default(), Utc::now())
    }

    /// Refuse before dispatch when a provider says a window is exhausted, so the work can go to
    /// another agent instead of failing after it starts.
    pub fn check_limited(&self) -> Result<()> {
        for window in &self.windows {
            if window.used == Reading::Limited {
                // OpenCode's account window (`Free`) is the Zen provider's own; a per-provider
                // window (`Free (nvidia)`) carries its provider in the name. Every other agent
                // is its own provider already, so its message stays as it was.
                let (name, provider) = if self.agent == "opencode" {
                    let (name, provider) = window.name_and_provider();
                    (name, Some(provider.unwrap_or("opencode").to_owned()))
                } else {
                    (window.name.as_str(), None)
                };
                let subject = provider.map_or_else(
                    || self.agent.clone(),
                    |provider| format!("{} provider '{provider}'", self.agent),
                );
                return Err(LimitReached(format!(
                    "{subject} {name} quota is {}",
                    window.label(&self.agent, Utc::now())
                ))
                .into());
            }
        }
        Ok(())
    }

    /// Refuses a call when a window is past its cap or its reading is missing, stale or predates the reset.
    pub fn check_caps(
        &self,
        forecast: crate::action_cost::QuotaForecast,
        now: DateTime<Utc>,
    ) -> Result<()> {
        self.check_reported_caps(forecast, now)?;
        if let Some((window, limit, reason)) = self.unverified_cap(now) {
            return Err(LimitReached(format!(
                "{}: cannot verify cap {} because the {} quota reading {reason}. Refresh quota before calling.",
                self.agent, limit.cap, window.name,
            )).into());
        }
        Ok(())
    }

    /// The first capped window whose reading cannot verify its cap, and why. `check_caps` refuses
    /// on it and a refresh counts it as stale, so a refresh is never skipped for a refused reading.
    pub fn unverified_cap(&self, now: DateTime<Utc>) -> Option<(&Window, &Limit, &'static str)> {
        self.windows.iter().find_map(|window| {
            let limit = self.limit_for(window)?;
            let max_age = if self.agent == "agy" {
                agy::read_interval(&window.name)
            } else {
                STALE_READING
            };
            let reason = if window.resets_at.is_some_and(|reset| reset <= now) {
                "predates the window reset"
            } else if window.used == Reading::Unknown || window.read_at.is_none() {
                "is unavailable"
            } else if window
                .read_at
                .is_some_and(|read| read > now || now - read >= max_age)
            {
                "is stale or has an invalid timestamp"
            } else {
                return None;
            };
            Some((window, limit, reason))
        })
    }

    /// Quota refresh is allowed when readings are missing, but respects a reported cap.
    pub fn check_reported_caps(
        &self,
        forecast: crate::action_cost::QuotaForecast,
        now: DateTime<Utc>,
    ) -> Result<()> {
        self.limits.validate(&self.agent)?;
        if let Some(details) = self.crossing(forecast, now) {
            return Err(LimitReached(format!("{}: quota cap {details}.", self.agent)).into());
        }
        Ok(())
    }

    /// The first window at or predicted past its ask level, for a call the cap check let
    /// through. A leader's call then waits for the user's approval (`call_approval`).
    pub fn ask_crossing(
        &self,
        forecast: crate::action_cost::QuotaForecast,
        now: DateTime<Utc>,
    ) -> Option<AskCrossing> {
        self.windows.iter().find_map(|window| {
            let limit = self.limit_for(window)?;
            let status = crossing_status(limit, window, forecast, now, Limit::asks_by)?;
            Some(AskCrossing {
                window: window.name.clone(),
                percent: current_reading(window, now).upper_used(),
                details: format!("{status}: {}", limit.display(window)),
            })
        })
    }

    /// The cap (a hard stop, never asked about), then the ask level: `Some` when the call needs
    /// the user's approval before it starts.
    pub fn check_gate(
        &self,
        forecast: crate::action_cost::QuotaForecast,
        now: DateTime<Utc>,
    ) -> Result<Option<AskCrossing>> {
        self.check_caps(forecast, now)?;
        Ok(self.ask_crossing(forecast, now))
    }

    fn crossing(
        &self,
        forecast: crate::action_cost::QuotaForecast,
        now: DateTime<Utc>,
    ) -> Option<String> {
        self.windows.iter().find_map(|window| {
            let limit = self.limit_for(window)?;
            let status = crossing_status(limit, window, forecast, now, Limit::reached_by)?;
            let routing = limit.routing_cap.as_ref().map_or_else(String::new, |path| {
                format!(", capped by {}", path.display())
            });
            Some(format!(
                "{status}: {} ({} in {}{routing})",
                limit.display(window),
                limit.key,
                limit.path.display()
            ))
        })
    }

    pub(crate) fn five_hour(&self) -> Option<&Window> {
        self.windows
            .iter()
            .filter(|window| window.is_five_hour())
            .max_by(|a, b| compare_tightest(a, b))
    }

    pub(crate) fn five_hour_headroom(&self, now: DateTime<Utc>) -> Option<(f64, bool)> {
        self.window_headroom(self.five_hour()?, now)
    }

    /// Returns the weekly window, preferring the tightest (lowest remaining) among family windows.
    pub(crate) fn weekly(&self) -> Option<&Window> {
        self.windows
            .iter()
            .filter(|window| window.is_weekly())
            .max_by(|a, b| compare_tightest(a, b))
    }

    /// Headroom for the weekly window, in points.
    pub(crate) fn weekly_headroom(&self, now: DateTime<Utc>) -> Option<(f64, bool)> {
        self.window_headroom(self.weekly()?, now)
    }

    pub(crate) fn window_headroom(
        &self,
        window: &Window,
        now: DateTime<Utc>,
    ) -> Option<(f64, bool)> {
        if window.resets_at.is_some_and(|reset| reset <= now) {
            return None;
        }
        let limit = self.limit_for(window).filter(|limit| limit.cap < 100);
        let cap = limit.map_or(100.0, |limit| f64::from(limit.cap));
        let left = (cap - f64::from(window.used.upper_used()?)).max(0.0);
        Some((left, limit.is_some()))
    }

    fn predicted_overrun(
        &self,
        prediction: crate::action_cost::Prediction,
        now: DateTime<Utc>,
    ) -> Option<String> {
        let (left, capped) = self.five_hour_headroom(now)?;
        if prediction.high <= left {
            return None;
        }
        let budget = if capped { "cap" } else { "window" };
        Some(format!(
            "{}: recent jobs cost {} points of the 5 h window (median to p90). {:.1} points left under the {budget}.",
            self.agent,
            prediction.range(),
            left
        ))
    }

    /// Warn when a predicted call would exceed the weekly allowance left.
    pub fn weekly_call_warning(
        &self,
        prediction: Option<crate::action_cost::Prediction>,
        now: DateTime<Utc>,
    ) -> Option<String> {
        let prediction = prediction?;
        let (left, capped) = self.weekly_headroom(now)?;
        if prediction.high <= left {
            return None;
        }
        let budget = if capped { "cap" } else { "window" };
        Some(format!(
            "{}: recent jobs cost {} points of the weekly window (median to p90). {:.1} points left under the {budget}.",
            self.agent,
            prediction.range(),
            left
        ))
    }

    /// The two readings used for the call, before it spends any quota.
    pub fn call_usage(&self, now: DateTime<Utc>) -> String {
        let used = |window: Option<&Window>| match window.map(|window| current_reading(window, now))
        {
            None | Some(Reading::Unknown) => "unknown".to_owned(),
            Some(reading) => reading.to_string(),
        };
        format!(
            "5 h {}, weekly {} used",
            used(self.five_hour()),
            used(self.weekly())
        )
    }

    /// Whether a menu choice fits the known headroom. Use the same time-based
    /// estimate as call warnings until there are enough measured jobs.
    pub fn fits_call(
        &self,
        forecast: crate::action_cost::QuotaForecast,
        estimate: Option<f64>,
        now: DateTime<Utc>,
    ) -> bool {
        self.windows.iter().all(|window| {
            let Some((left, _)) = self.window_headroom(window, now) else {
                return true;
            };
            let predicted = forecast
                .for_window(&window.name)
                .map(|prediction| prediction.low)
                .or_else(|| {
                    let minutes = estimate.filter(|_| window.is_five_hour())?;
                    let before_reset = window.resets_at.map_or(minutes, |reset| {
                        minutes.min((reset - now).num_seconds() as f64 / 60.0)
                    });
                    Some(before_reset * FIVE_HOUR_PERCENT_PER_MINUTE)
                });
            left > 0.0 && predicted.is_none_or(|needed| needed <= left)
        })
    }

    /// Warn about stale readings and jobs that may reach the 5 h cap. Use the rough
    /// time-based rate only while measured jobs are unavailable.
    pub fn call_warnings(
        &self,
        estimate: Option<f64>,
        prediction: Option<crate::action_cost::Prediction>,
        now: DateTime<Utc>,
    ) -> Vec<String> {
        let Some(window) = self.five_hour() else {
            return Vec::new();
        };
        let mut warnings = Vec::new();
        let reset = window.resets_at.filter(|&reset| reset > now);
        if self.limit_for(window).is_none()
            && let Some(read_at) = window.read_at
            && now - read_at >= STALE_READING
            && window.resets_at.is_none_or(|reset| reset > now)
            && window.used != Reading::Unknown
        {
            warnings.push(format!(
                "{}: the 5 h quota reading is {} old and misses any use since; a short call to this \
                 account refreshes it before a long job.",
                self.agent,
                window.age(now).trim_end_matches(" ago")
            ));
        }
        if let Some(prediction) = prediction {
            if let Some(message) = self.predicted_overrun(prediction, now) {
                warnings.push(message);
            }
            return warnings;
        }
        let cap = self
            .limit_for(window)
            .map_or(100.0, |limit| f64::from(limit.cap));
        if let Some(minutes) = estimate
            && let Some(used) = window.used.upper_used()
        {
            if f64::from(used) >= cap {
                let resets = reset.map_or_else(String::new, |reset| {
                    format!(" until {}", crate::posture::reset_time(reset, now))
                });
                warnings.push(format!(
                    "{}: the {}% quota share is already reached{}.",
                    self.agent, cap as u8, resets
                ));
                return warnings;
            }
            // Work after the reset counts against a fresh window.
            let until_reset = reset.map_or(minutes, |reset| {
                minutes.min((reset - now).num_seconds() as f64 / 60.0)
            });
            let needed = until_reset * FIVE_HOUR_PERCENT_PER_MINUTE;
            let left = (cap - f64::from(used)).max(0.0);
            if needed > left {
                let of = if cap < 100.0 {
                    format!(" below the {cap:.0}% cap")
                } else {
                    String::new()
                };
                let resets = reset.map_or_else(String::new, |reset| {
                    format!(" (resets {})", crate::posture::reset_time(reset, now))
                });
                warnings.push(format!(
                    "{}: an estimate of {minutes}m may need about {needed:.0}% of the 5 h window (rough rate), \
                     but only {left:.0}% is left{of}{resets}.",
                    self.agent
                ));
            }
        }
        warnings
    }

    /// The window's label with its limit folded in when one applies.
    pub fn display(&self, window: &Window, now: DateTime<Utc>) -> String {
        self.limit_for(window).map_or_else(
            || window.label(&self.agent, now),
            |limit| limit.display(window),
        )
    }
}

/// A window at its ask level, as `Quota::ask_crossing` found it.
#[derive(Clone, Debug, PartialEq)]
pub struct AskCrossing {
    pub window: String,
    /// The reading's high end, when there is one.
    pub percent: Option<f32>,
    /// Such as `reached: 5 h 72% (ask 70, cap 85)`.
    pub details: String,
}

/// A window past its reset counts as empty.
fn current_reading(window: &Window, now: DateTime<Utc>) -> Reading {
    if window.resets_at.is_some_and(|reset| reset <= now) {
        Reading::Exact(0.0)
    } else {
        window.used
    }
}

/// `reached`, or `would be reached (...)` when recent jobs predict crossing the level `crosses`
/// tests (the cap or the ask level); `None` below it.
fn crossing_status(
    limit: &Limit,
    window: &Window,
    forecast: crate::action_cost::QuotaForecast,
    now: DateTime<Utc>,
    crosses: fn(&Limit, Reading, f32) -> bool,
) -> Option<String> {
    let used = current_reading(window, now);
    if crosses(limit, used, 0.0) {
        return Some("reached".into());
    }
    let prediction = forecast.for_window(&window.name)?;
    crosses(limit, used, prediction.high as f32).then(|| {
        format!(
            "would be reached (recent jobs cost {} points)",
            prediction.range()
        )
    })
}

pub(crate) fn limit_in<'a>(agent: &str, limits: &'a Limits, window: &Window) -> Option<&'a Limit> {
    if let Some(limit) = limits.for_window(window) {
        return Some(limit);
    }
    if let Some(period) = window.period()
        && let Some(limit) = limits
            .windows
            .iter()
            .find_map(|(candidate, limit)| (*candidate == period).then_some(limit))
    {
        return Some(limit);
    }
    if agent == "agy" && window.is_five_hour() {
        return limits.windows.iter().find_map(|(candidate, limit)| {
            (*candidate == limits::Period::Weekly).then_some(limit)
        });
    }
    None
}

fn compare_tightest(a: &Window, b: &Window) -> std::cmp::Ordering {
    let rank = |window: &Window| match window.used {
        Reading::Limited => (2_u8, 100.0_f32),
        Reading::Exact(u) | Reading::Estimate(u) | Reading::Range(_, u) => (1_u8, u),
        Reading::Unknown => (0_u8, 0.0_f32),
    };
    let (at, au) = rank(a);
    let (bt, bu) = rank(b);
    at.cmp(&bt)
        .then_with(|| au.total_cmp(&bu))
        .then_with(|| match (a.resets_at, b.resets_at) {
            (Some(ar), Some(br)) => br.cmp(&ar),
            (Some(_), None) => std::cmp::Ordering::Greater,
            (None, Some(_)) => std::cmp::Ordering::Less,
            (None, None) => std::cmp::Ordering::Equal,
        })
}

/// One quota window: its reading, reset and read times, and credits when counted in credits.
#[derive(Clone, Debug, PartialEq)]
pub struct Window {
    pub name: String,
    pub used: Reading,
    pub resets_at: Option<DateTime<Utc>>,
    pub read_at: Option<DateTime<Utc>>,
    /// Used and total AI credits when the window is counted in credits (Copilot).
    pub credits: Option<Credits>,
}

/// Used and total AI credits for a window counted in credits, as Copilot reports.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Credits {
    pub cap: f64,
    pub used: f64,
}

/// How much of a window is used: exact, a range, an estimate, limited, or unknown.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Reading {
    Exact(f32),
    Range(f32, f32),
    Estimate(f32),
    Limited,
    Unknown,
}

impl Reading {
    pub(crate) fn upper_used(self) -> Option<f32> {
        match self {
            Self::Range(_, high) => Some(high),
            _ => self.minimum_used(),
        }
    }

    pub(crate) fn minimum_used(self) -> Option<f32> {
        match self {
            Self::Exact(value) | Self::Estimate(value) | Self::Range(value, _) => Some(value),
            Self::Limited => Some(100.0),
            Self::Unknown => None,
        }
    }
}

impl fmt::Display for Reading {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exact(value) => write!(f, "{value:.0}%"),
            Self::Range(low, high) => write!(f, "~{}–{}% (estimate)", low.floor(), high.ceil()),
            Self::Estimate(value) => write!(f, "~{}% (estimate)", value.round()),
            Self::Limited => f.write_str("limited"),
            Self::Unknown => f.write_str("—"),
        }
    }
}

/// The note shown when agy's weekly Gemini quota is nearly spent, pointing at the chat handoff.
pub const GEMINI_HANDOFF_HINT: &str =
    "For text-only work, use gemini_handoff. Gemini chat has a separate quota.";

impl Window {
    /// Whether this is a 5 h window, including named family windows such as `5 h Claude`.
    pub fn is_five_hour(&self) -> bool {
        self.name == "5 h" || self.name.starts_with("5 h ")
    }

    /// Whether this is a weekly window, including named family windows such as `Weekly Gemini`.
    pub fn is_weekly(&self) -> bool {
        self.name == "Weekly" || self.name.starts_with("Weekly ")
    }

    pub(crate) fn period(&self) -> Option<limits::Period> {
        if self.is_five_hour() {
            Some(limits::Period::FiveHour)
        } else if self.is_weekly() {
            Some(limits::Period::Weekly)
        } else {
            None
        }
    }

    pub(crate) fn family(&self) -> Option<&str> {
        self.name
            .strip_prefix("5 h ")
            .or_else(|| self.name.strip_prefix("Weekly "))
    }

    /// The window name without a trailing ` (provider)` suffix, and that provider when present
    /// (OpenCode provider windows such as `Free (nvidia)`).
    fn name_and_provider(&self) -> (&str, Option<&str>) {
        let name = self.name.as_str();
        if let Some(start) = name.rfind(" (")
            && name.ends_with(')')
        {
            return (&name[..start], Some(&name[start + 2..name.len() - 1]));
        }
        (name, None)
    }

    /// A handoff hint when this is agy's weekly window and at least 95% is used.
    pub fn gemini_chat_hint(&self, is_agy: bool) -> Option<&'static str> {
        (is_agy && self.is_weekly() && self.used.minimum_used().is_some_and(|used| used >= 95.0))
            .then_some(GEMINI_HANDOFF_HINT)
    }

    /// Compact age such as `2m ago` or `3h ago`; `None` when the reading has no time.
    pub fn short_age(&self, now: DateTime<Utc>) -> Option<String> {
        let seconds = (now - self.read_at?).num_seconds().max(0);
        Some(match seconds {
            0..=59 => format!("{seconds}s ago"),
            60..=3599 => format!("{}m ago", seconds / 60),
            3600..=86399 => format!("{}h ago", seconds / 3600),
            _ => format!("{}d ago", seconds / 86400),
        })
    }

    /// Whether displays flag the reading as stale (older than `DISPLAY_STALE`).
    pub fn display_stale(&self, now: DateTime<Utc>) -> bool {
        self.read_at
            .is_some_and(|read_at| now - read_at > DISPLAY_STALE)
    }

    /// A readable age such as `2h 30m ago`, or `age unknown` when the reading has no time.
    pub fn age(&self, now: DateTime<Utc>) -> String {
        self.read_at.map_or_else(
            || "age unknown".into(),
            |read_at| {
                let minutes = (now - read_at).num_minutes().max(0);
                format!("{}h {}m ago", minutes / 60, minutes % 60)
            },
        )
    }

    /// The display text for a window, covering limited, credit, agy and plain percentage readings.
    pub fn label(&self, agent: &str, now: DateTime<Utc>) -> String {
        if self.used == Reading::Limited
            && let Some(reset) = self.resets_at
        {
            let word = if agent == "codex" {
                "exhausted"
            } else {
                "limited"
            };
            return format!("{word} until {}", crate::posture::reset_time(reset, now));
        }
        if let Some(credits) = self.credits {
            let reset = self.resets_at.map_or_else(String::new, |reset| {
                format!(", resets {}", reset.format("%Y-%m-%d %H:%M UTC"))
            });
            return format!(
                "{} ({:.1}/{:.0} credits{reset})",
                self.used, credits.used, credits.cap
            );
        }
        if agent == "agy"
            && let Some(read) = self.read_at
        {
            match self.used {
                Reading::Exact(used) => {
                    return format!(
                        "{:.0}% (read {})",
                        used,
                        read.with_timezone(&Local).format("%H:%M")
                    );
                }
                Reading::Estimate(used) => {
                    let minutes = (now - read).num_minutes().max(0);
                    let age = if minutes >= 60 {
                        format!("{} h", minutes / 60)
                    } else {
                        format!("{minutes} min")
                    };
                    return format!("~{:.0}% (estimated, last read {age} ago)", used);
                }
                _ => {}
            }
        }
        self.used.to_string()
    }

    /// A short note: the Gemini handoff hint for agy, or `window reset` for a codex window.
    pub fn note(&self, agent: &str, now: DateTime<Utc>) -> Option<&'static str> {
        if let Some(hint) = self.gemini_chat_hint(agent == "agy") {
            return Some(hint);
        }
        (agent == "codex"
            && self.used == Reading::Exact(0.0)
            && self.resets_at.is_some_and(|reset| reset <= now))
        .then_some("window reset")
    }
}

impl fmt::Display for Window {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.used, self.age(Utc::now()))
    }
}

fn quota(agent: &str, windows: Vec<Window>, plan: Option<String>, error: Option<&str>) -> Quota {
    Quota {
        agent: agent.into(),
        windows,
        limits: Limits::default(),
        plan,
        error: error.map(str::to_owned),
    }
}

fn exact(value: Option<f64>) -> Reading {
    value.map_or(Reading::Unknown, |value| {
        Reading::Exact(value.clamp(0.0, 100.0) as f32)
    })
}

pub(crate) fn timestamp(value: &Value) -> Option<DateTime<Utc>> {
    if let Some(text) = value.as_str() {
        return DateTime::parse_from_rfc3339(text)
            .ok()
            .map(|time| time.to_utc());
    }
    let secs = value.as_f64()?;
    if !(0.0..253_402_214_400.0).contains(&secs) {
        return None;
    }
    DateTime::from_timestamp(secs as i64, (secs.fract() * 1e9) as u32)
}

fn events(path: &Path) -> impl Iterator<Item = Value> {
    File::open(path).into_iter().flat_map(file_events)
}

fn file_events(file: File) -> impl Iterator<Item = Value> {
    BufReader::new(file)
        .split(b'\n')
        .map_while(Result::ok)
        .filter_map(|line| serde_json::from_slice(&line).ok())
}

fn modified(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).ok()?.modified().ok()
}

fn children(path: &Path) -> impl Iterator<Item = (PathBuf, fs::FileType)> {
    fs::read_dir(path)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let entry = entry.ok()?;
            Some((entry.path(), entry.file_type().ok()?))
        })
}

/// The config directory of an account: the selected one, or the primary login's (the CLI's own
/// default under `HOME`) when none is selected. Never the environment's `CLAUDE_CONFIG_DIR` or
/// `CODEX_HOME`: those belong to whichever session started roomia, which may be another account.
pub fn account_dir(adapter: &str, selected: Option<&Path>) -> Option<PathBuf> {
    selected
        .map(Path::to_owned)
        .or_else(|| primary_dir(adapter))
        .map(|path| roomia_platform::fs::canonicalize(&path).unwrap_or(path))
}

/// The primary account's config directory: `~/.claude` or `~/.codex`, unless the user moved their
/// main login and says so with `ROOMIA_PRIMARY_CLAUDE_DIR` or `ROOMIA_PRIMARY_CODEX_DIR`.
pub fn primary_dir(adapter: &str) -> Option<PathBuf> {
    let path = primary_override(adapter).or_else(|| default_dir(adapter))?;
    Some(roomia_platform::fs::canonicalize(&path).unwrap_or(path))
}

/// The CLI's own default config directory, used when its variable is unset.
pub fn default_dir(adapter: &str) -> Option<PathBuf> {
    let default = match adapter {
        "codex" => ".codex",
        "claude" => ".claude",
        _ => return None,
    };
    Some(roomia_platform::dirs::home()?.join(default))
}

/// The main login's directory when the user moved it (`ROOMIA_PRIMARY_CLAUDE_DIR`,
/// `ROOMIA_PRIMARY_CODEX_DIR`); `None` means the CLI's default.
pub fn primary_override(adapter: &str) -> Option<PathBuf> {
    let variable = match adapter {
        "codex" => "ROOMIA_PRIMARY_CODEX_DIR",
        "claude" => "ROOMIA_PRIMARY_CLAUDE_DIR",
        _ => return None,
    };
    env::var_os(variable)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
}

/// The variable a CLI reads its config directory from.
pub fn dir_variable(adapter: &str) -> Option<&'static str> {
    match adapter {
        "codex" => Some("CODEX_HOME"),
        "claude" => Some("CLAUDE_CONFIG_DIR"),
        _ => None,
    }
}

/// The config directory of the session that started this process (the leader's, for MCP and the
/// status line): its `CLAUDE_CONFIG_DIR` or `CODEX_HOME`, else the primary's.
pub fn session_dir(adapter: &str) -> Option<PathBuf> {
    env::var_os(dir_variable(adapter)?)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .map(|path| roomia_platform::fs::canonicalize(&path).unwrap_or(path))
        .or_else(|| primary_dir(adapter))
}

pub(crate) fn cache_dir(home: &Path) -> PathBuf {
    env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home.join(".cache"))
        .join("roomia")
}

fn account_cache_dir(home: &Path, config_dir: Option<&Path>, adapter: &str) -> PathBuf {
    let cache = cache_dir(home);
    let Some(selected) = config_dir.map(Path::to_owned) else {
        return cache;
    };
    let selected = roomia_platform::fs::canonicalize(&selected).unwrap_or(selected);
    let default = home.join(format!(".{adapter}"));
    let primary = primary_override(adapter).unwrap_or(default);
    if selected == roomia_platform::fs::canonicalize(&primary).unwrap_or(primary) {
        return cache;
    }
    cache
        .join("accounts")
        .join(crate::state::path_digest(&selected))
}

fn read_at(event: &Value) -> Option<DateTime<Utc>> {
    timestamp(&event["read_at"]).or_else(|| timestamp(&event["written_at"]))
}

fn latest_in(
    path: &Path,
    valid: impl Fn(&Value) -> bool,
) -> Option<(Value, Option<DateTime<Utc>>)> {
    let fallback = modified(path).map(Into::into);
    events(path)
        .filter(valid)
        .map(|event| {
            let time = read_at(&event);
            (event, time)
        })
        .max_by_key(|(_, time)| *time)
        .map(|(event, time)| (event, time.or(fallback)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn time(text: &str) -> DateTime<Utc> {
        text.parse().unwrap()
    }

    fn five_hour(used: Reading, read_ago: i64, reset_in: i64, share: Option<u8>) -> Quota {
        let now = time("2026-12-02T12:00:00Z");
        let window = Window {
            name: "5 h".into(),
            used,
            resets_at: Some(now + chrono::TimeDelta::minutes(reset_in)),
            read_at: Some(now - chrono::TimeDelta::minutes(read_ago)),
            credits: None,
        };
        let mut quota = quota("claude3", vec![window], None, None);
        if let Some(percent) = share {
            quota.limits.windows = vec![(
                limits::Period::FiveHour,
                Limit::routing(
                    Path::new("/r"),
                    "claude3",
                    limits::Period::FiveHour,
                    percent,
                ),
            )];
        }
        quota
    }

    #[test]
    fn gemini_hint_only_for_agy_with_a_nearly_spent_weekly_window() {
        let window = |name: &str, used: f32| Window {
            name: name.into(),
            used: Reading::Exact(used),
            resets_at: None,
            read_at: None,
            credits: None,
        };
        let now = time("2026-12-02T12:00:00Z");
        assert_eq!(
            window("Weekly", 96.0).gemini_chat_hint(true),
            Some(GEMINI_HANDOFF_HINT)
        );
        assert_eq!(
            window("Weekly", 96.0).note("agy", now),
            Some(GEMINI_HANDOFF_HINT)
        );
        assert_eq!(window("Weekly", 94.0).gemini_chat_hint(true), None);
        assert_eq!(window("5 h", 99.0).gemini_chat_hint(true), None);
        assert_eq!(window("Weekly", 99.0).gemini_chat_hint(false), None);
    }

    #[test]
    fn a_limited_window_is_refused_before_dispatch() {
        let error = five_hour(Reading::Limited, 1, 60, None)
            .check_limited()
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("claude3 5 h quota is limited until"),
            "{error}"
        );
    }

    #[test]
    fn an_opencode_refusal_names_the_provider() {
        let now = time("2026-12-02T12:00:00Z");
        let window = |name: &str| Window {
            name: name.into(),
            used: Reading::Limited,
            resets_at: Some(now + chrono::TimeDelta::minutes(60)),
            read_at: None,
            credits: None,
        };
        let account = quota("opencode", vec![window("Free")], Some("free".into()), None);
        let error = account.check_limited().unwrap_err().to_string();
        assert!(
            error.contains("opencode provider 'opencode' Free quota is limited until"),
            "{error}"
        );
        let provider = quota(
            "opencode",
            vec![window("Free (nvidia)")],
            Some("free".into()),
            None,
        );
        let error = provider.check_limited().unwrap_err().to_string();
        assert!(
            error.contains("opencode provider 'nvidia' Free quota is limited until"),
            "{error}"
        );
        // Agents that are their own provider keep the old wording.
        assert!(
            five_hour(Reading::Limited, 1, 60, None)
                .check_limited()
                .unwrap_err()
                .to_string()
                .starts_with("claude3 5 h quota is limited until"),
        );
    }

    #[test]
    fn a_menu_uses_measurements_before_task_minutes_and_checks_both_windows() {
        use crate::action_cost::{Prediction, QuotaForecast};
        let now = time("2026-12-02T12:00:00Z");
        let mut quota = five_hour(Reading::Exact(60.0), 0, 25, Some(80));
        assert!(!quota.fits_call(Default::default(), Some(30.0), now));
        quota.windows[0].resets_at = Some(now + chrono::TimeDelta::minutes(15));
        assert!(quota.fits_call(Default::default(), Some(30.0), now));
        quota.windows.push(Window {
            name: "Weekly".into(),
            used: Reading::Exact(95.0),
            resets_at: None,
            read_at: Some(now),
            credits: None,
        });
        let mut forecast = QuotaForecast {
            five_hour: Some(Prediction {
                low: 10.0,
                high: 15.0,
            }),
            weekly: Some(Prediction {
                low: 6.0,
                high: 7.0,
            }),
        };
        assert!(!quota.fits_call(forecast, Some(30.0), now));
        forecast.weekly = None;
        quota.windows[0].resets_at = None;
        assert!(quota.fits_call(forecast, Some(30.0), now));
        assert_eq!(quota.call_usage(now), "5 h 60%, weekly 95% used");
    }

    #[test]
    fn a_passed_quota_share_says_it_is_already_reached() {
        let now = time("2026-12-02T12:00:00Z");
        let passed = five_hour(Reading::Exact(101.0), 5, 200, Some(80));
        let warnings = passed.call_warnings(Some(1.0), None, now);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("80% quota share is already reached"),
            "{warnings:?}"
        );
        assert!(!warnings[0].contains("one minute"), "{warnings:?}");
    }

    #[test]
    fn warns_when_the_estimate_does_not_fit_the_five_hour_share_or_the_reading_is_old() {
        let now = time("2026-12-02T12:00:00Z");
        // 72% used of an 80% share leaves 8%; 45 minutes needs about 45%.
        let full = five_hour(Reading::Exact(72.0), 5, 200, Some(80));
        let warnings = full.call_warnings(Some(45.0), None, now);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("about 45%")
                && warnings[0].contains("8% is left below the 80% cap")
        );
        assert!(full.call_warnings(Some(5.0), None, now).is_empty());
        assert!(full.call_warnings(None, None, now).is_empty());
        // Only the minutes before the reset count.
        let resets_soon = five_hour(Reading::Exact(72.0), 5, 4, Some(80));
        assert!(resets_soon.call_warnings(Some(45.0), None, now).is_empty());
        // Without a share the whole window counts.
        let plain = five_hour(Reading::Exact(40.0), 5, 200, None);
        assert!(plain.call_warnings(Some(45.0), None, now).is_empty());
        let warnings = plain.call_warnings(Some(90.0), None, now);
        assert!(warnings[0].contains("only 60% is left"), "{warnings:?}");
        // A reading from 2h 30m ago is flagged, even without an estimate.
        let old = five_hour(Reading::Exact(10.0), 150, 100, None);
        let warnings = old.call_warnings(None, None, now);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("2h 30m old"), "{warnings:?}");
        // Not when the window has reset since, or nothing was ever read.
        assert!(
            five_hour(Reading::Exact(10.0), 400, -10, None)
                .call_warnings(None, None, now)
                .is_empty()
        );
        assert!(
            five_hour(Reading::Unknown, 150, 100, None)
                .call_warnings(Some(500.0), None, now)
                .is_empty()
        );
    }

    #[test]
    fn a_measured_overrun_warns_with_cap_headroom() {
        use crate::action_cost::Prediction;
        let now = time("2026-12-02T12:00:00Z");
        let prediction = Some(Prediction {
            low: 4.0,
            high: 16.0,
        });
        let tight = five_hour(Reading::Exact(84.0), 5, 200, Some(90));
        let warnings = tight.call_warnings(None, prediction, now);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("4.0–16.0 points"));
        assert!(warnings[0].contains("6.0 points left under the cap"));
    }

    #[test]
    fn weekly_call_warning_at_95_percent_used_with_prediction() {
        use crate::action_cost::Prediction;
        let now = time("2026-12-02T12:00:00Z");
        // Create a quota with a weekly window at 95% used, cap at 100
        let prediction = Some(Prediction {
            low: 5.0,
            high: 10.0,
        });
        let mut quota = quota(
            "test-agent",
            vec![Window {
                name: "Weekly".into(),
                used: Reading::Exact(95.0),
                resets_at: Some(now + chrono::TimeDelta::days(7)),
                read_at: Some(now - chrono::TimeDelta::minutes(5)),
                credits: None,
            }],
            None,
            None,
        );
        // Add a weekly limit with cap 100
        quota.limits.windows = vec![(
            limits::Period::Weekly,
            Limit::routing(Path::new("/r"), "test-agent", limits::Period::Weekly, 100),
        )];
        let warning = quota.weekly_call_warning(prediction, now);
        assert!(
            warning.is_some(),
            "Expected warning at 95% used with 10 point prediction"
        );
        let msg = warning.unwrap();
        assert!(
            msg.contains("weekly"),
            "Message should mention weekly: {msg}"
        );
        assert!(
            msg.contains("points left"),
            "Message should show points left: {msg}"
        );
        // At 95% used with cap 100, left = 5 points. Prediction high = 10 > 5, so warning.
        assert!(
            msg.contains("5.0 points left"),
            "Should show 5.0 points left: {msg}"
        );

        // At 10% used, no warning
        let mut quota_low = quota.clone();
        quota_low.windows[0].used = Reading::Exact(10.0);
        let warning_low = quota_low.weekly_call_warning(prediction, now);
        assert!(
            warning_low.is_none(),
            "Expected no warning at 10% used, got: {warning_low:?}"
        );

        // No prediction -> no warning
        let warning_none = quota.weekly_call_warning(None, now);
        assert!(
            warning_none.is_none(),
            "Expected no warning without prediction"
        );

        // No weekly window -> no warning
        let mut quota_no_weekly = quota.clone();
        quota_no_weekly.windows[0].name = "5 h".into();
        let warning_no_weekly = quota_no_weekly.weekly_call_warning(prediction, now);
        assert!(
            warning_no_weekly.is_none(),
            "Expected no warning without weekly window"
        );
    }

    /// A 5 h window with ask 70 and cap 85, read a minute before `now`.
    fn asking(used: f32) -> Quota {
        let mut quota = five_hour(Reading::Exact(used), 1, 200, Some(85));
        quota.limits.windows[0].1.ask = Some(70);
        quota
    }

    #[test]
    fn the_ask_level_asks_for_approval_and_the_cap_refuses_without_asking() {
        use crate::action_cost::{Prediction, QuotaForecast};
        let now = time("2026-12-02T12:00:00Z");
        let none = QuotaForecast::default();
        assert_eq!(asking(60.0).check_gate(none, now).unwrap(), None);

        let hit = asking(72.0).check_gate(none, now).unwrap().unwrap();
        assert_eq!(hit.window, "5 h");
        assert_eq!(hit.percent, Some(72.0));
        assert_eq!(hit.details, "reached: 5 h 72% (ask 70, cap 85)");

        // Recent jobs that would take the window past the ask level ask too.
        let forecast = QuotaForecast {
            five_hour: Some(Prediction {
                low: 4.0,
                high: 12.0,
            }),
            weekly: None,
        };
        let predicted = asking(60.0).check_gate(forecast, now).unwrap().unwrap();
        assert!(
            predicted.details.starts_with("would be reached"),
            "{predicted:?}"
        );
        assert_eq!(
            asking(60.0)
                .check_gate(forecast.for_dispatch(true), now)
                .unwrap(),
            None
        );

        // At the cap there is no request: the call is refused outright.
        let error = asking(86.0).check_gate(none, now).unwrap_err();
        assert!(error.is::<LimitReached>(), "{error:#}");
        assert!(error.to_string().contains("quota cap reached"), "{error:#}");
        // A window past its reset counts as empty: no ask.
        let mut reset = asking(72.0);
        reset.windows[0].resets_at = Some(now - chrono::TimeDelta::minutes(1));
        assert_eq!(reset.ask_crossing(none, now), None);
    }

    #[test]
    fn agy_caps_and_model_selection_use_the_matching_family_or_lowest() {
        let now = time("2026-12-06T03:10:00Z");
        let limits = Limits {
            windows: vec![(
                limits::Period::Weekly,
                Limit::routing(Path::new("/r"), "agy", limits::Period::Weekly, 50),
            )],
            ..Limits::default()
        };
        let agy = quota(
            "agy",
            vec![
                Window {
                    name: "5 h Claude".into(),
                    used: Reading::Exact(2.0),
                    resets_at: Some(now + chrono::TimeDelta::hours(4)),
                    read_at: Some(now - chrono::TimeDelta::minutes(5)),
                    credits: None,
                },
                Window {
                    name: "5 h Gemini".into(),
                    used: Reading::Exact(60.0),
                    resets_at: Some(now + chrono::TimeDelta::hours(4)),
                    read_at: Some(now - chrono::TimeDelta::minutes(5)),
                    credits: None,
                },
            ],
            Some("AI Pro or Ultra".into()),
            None,
        )
        .with_limits(limits);
        // Paid agy has 5 h windows only; with_limits must not inject a phantom Weekly window.
        assert_eq!(agy.windows.len(), 2);

        // Claude model checks 5 h Claude (2% < cap 50) and passes.
        let claude = agy.for_model(Some("claude-opus-5-5-high"));
        assert_eq!(claude.windows.len(), 1);
        assert_eq!(claude.windows[0].name, "5 h Claude");
        assert!(claude.check_caps(Default::default(), now).is_ok());

        // Gemini model checks 5 h Gemini (60% >= cap 50) and is refused.
        let gemini = agy.for_model(Some("gemini-4-carbon-high"));
        assert_eq!(gemini.windows.len(), 1);
        assert_eq!(gemini.windows[0].name, "5 h Gemini");
        assert!(gemini.check_caps(Default::default(), now).is_err());

        // Unknown or omitted model picks the lowest-remaining family (5 h Gemini at 60% used).
        for model in [None, Some("unknown-model-1")] {
            let fallback = agy.for_model(model);
            assert_eq!(fallback.windows[0].name, "5 h Gemini");
            assert!(fallback.check_caps(Default::default(), now).is_err());
        }

        // A reader error survives the narrowing; the window status is worked out again.
        let mut broken = agy.clone();
        broken.windows[1].used = Reading::Limited;
        broken.error = Some(format!("cache unreadable; {}", agy::LIMITED_MESSAGE));
        let claude = broken.for_model(Some("claude-opus-5-5-high"));
        assert_eq!(claude.error.as_deref(), Some("cache unreadable"));
        let gemini = broken.for_model(Some("gemini-4-carbon-high"));
        assert_eq!(
            gemini.error,
            Some(format!("{}; cache unreadable", agy::LIMITED_MESSAGE))
        );
    }
}
