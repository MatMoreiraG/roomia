//! The leader's windows and measured job costs, for choosing whether to do or delegate work.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

use crate::{
    adapter::{Config, Effort},
    burn::{self, Sample},
    cost_summary::tokens,
    posture::{Account, Setup},
    quota::{Quota, Reading, limits::Period},
    room::CostEntry,
    scores::Cost,
};

/// Earlier jobs the estimate looks at, newest first.
const HISTORY: usize = 30;
/// Tokens the leader spends reading an agent's reply, besides writing the task.
const REPLY_TOKENS: u64 = 2_000;
// Small samples make the 90th percentile unstable. The nearest-rank rule uses the
// largest observation until there are at least ten.
const MIN_JOBS: usize = 3;
const SAMPLE_GAP: TimeDelta = TimeDelta::minutes(1);

/// One adapter attempt. Readings are account-wide and may include other sessions.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct QuotaAttempt {
    agent: String,
    account: String,
    config_dir: Option<PathBuf>,
    model: Option<String>,
    effort: Option<Effort>,
    pub(crate) started: DateTime<Utc>,
    pub(crate) finished: Option<DateTime<Utc>>,
    before: Option<Sample>,
    after: Option<Sample>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    weekly_before: Option<Sample>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    weekly_after: Option<Sample>,
}

impl QuotaAttempt {
    pub(crate) fn start(
        adapter: &str,
        config: &Config,
        quota: &Quota,
        captured: DateTime<Utc>,
        started: DateTime<Utc>,
    ) -> Self {
        Self {
            agent: config.agent(adapter).into(),
            account: quota.agent.clone(),
            config_dir: config.account_dir(adapter),
            model: config.effective_model(adapter),
            effort: config.effort,
            started,
            finished: None,
            before: exact_sample(quota, Period::FiveHour, captured),
            after: None,
            weekly_before: exact_sample(quota, Period::Weekly, captured),
            weekly_after: None,
        }
    }

    pub(crate) fn account(&self) -> &str {
        &self.account
    }

    /// What a reader shows of this attempt: the account, when it ran and the readings around it.
    pub(crate) fn view(&self, names: &crate::names::Names) -> crate::view::QuotaAttemptView {
        let change = |before: &Option<Sample>, after: &Option<Sample>| {
            before.as_ref().map(|before| crate::view::UsageChange {
                before: before.used,
                after: after.as_ref().map(|after| after.used),
            })
        };
        crate::view::QuotaAttemptView {
            account: names.show(&self.account).to_owned(),
            model: self.model.clone(),
            effort: self.effort,
            started: self.started,
            finished: self.finished,
            five_hour: change(&self.before, &self.after),
            weekly: change(&self.weekly_before, &self.weekly_after),
        }
    }

    pub(crate) fn finish(&mut self, quota: &Quota, finished: DateTime<Utc>) {
        self.finished = Some(finished);
        self.after = exact_sample(quota, Period::FiveHour, finished);
        self.weekly_after = exact_sample(quota, Period::Weekly, finished);
    }

    fn points(&self, period: Period) -> Option<f64> {
        let (before, after) = match period {
            Period::FiveHour => (&self.before, &self.after),
            Period::Weekly => (&self.weekly_before, &self.weekly_after),
        };
        let (before, after, finished) = (before.as_ref()?, after.as_ref()?, self.finished?);
        let (reset, next_reset) = (before.resets_at?, after.resets_at?);
        let points = f64::from(after.used) - f64::from(before.used);
        // Judge freshness by when Roomia captured each reading. The provider's event time only
        // has to move forward, so a reading that was not refreshed during the job is rejected.
        let (before_taken, after_taken) = (
            before.captured.unwrap_or(before.at),
            after.captured.unwrap_or(after.at),
        );
        (before_taken <= self.started
            && self.started - before_taken <= SAMPLE_GAP
            && self.started <= after_taken
            && after_taken > before_taken
            && after.at > before.at
            && after_taken <= finished
            && finished - after_taken <= SAMPLE_GAP
            && finished < reset.min(next_reset)
            && burn::same_period(Some(reset), Some(next_reset))
            && points.is_finite()
            && points >= 0.0)
            .then_some(points)
    }
}

fn exact_sample(quota: &Quota, period: Period, captured: DateTime<Utc>) -> Option<Sample> {
    let window = quota
        .windows
        .iter()
        .find(|window| window.period() == Some(period))?;
    if !matches!(window.used, Reading::Exact(_)) {
        return None;
    }
    burn::sample(window).map(|sample| Sample {
        captured: Some(captured),
        ..sample
    })
}

/// Account deltas with enough timing information to use as job history.
#[derive(Clone, Debug, Default)]
pub struct QuotaHistory(Vec<QuotaAttempt>);

impl QuotaHistory {
    pub(crate) fn new(mut attempts: Vec<QuotaAttempt>) -> Self {
        attempts.sort_unstable_by_key(|attempt| std::cmp::Reverse(attempt.started));
        Self(attempts)
    }

    pub fn for_call(&self, adapter: &str, config: &Config) -> Option<Prediction> {
        self.for_period(adapter, config, Period::FiveHour)
    }

    pub fn forecast(&self, adapter: &str, config: &Config) -> QuotaForecast {
        QuotaForecast {
            five_hour: self.for_call(adapter, config),
            weekly: self.for_period(adapter, config, Period::Weekly),
        }
    }

    fn for_period(&self, adapter: &str, config: &Config, period: Period) -> Option<Prediction> {
        self.predict(
            period,
            config.account_name(adapter),
            config.account_dir(adapter).as_deref(),
            Some(config.agent(adapter)),
            config.model.as_deref(),
            config.effort,
        )
    }

    fn predict(
        &self,
        period: Period,
        account: &str,
        dir: Option<&Path>,
        agent: Option<&str>,
        model: Option<&str>,
        effort: Option<Effort>,
    ) -> Option<Prediction> {
        let mut recent = Vec::new();
        let mut matching = Vec::new();
        for attempt in &self.0 {
            if attempt.account != account
                || attempt.config_dir.as_deref() != dir
                || agent.is_some_and(|agent| attempt.agent != agent)
            {
                continue;
            }
            let Some(points) = attempt.points(period) else {
                continue;
            };
            let finished = attempt.finished?;
            if self.0.iter().any(|other| {
                !std::ptr::eq(attempt, other)
                    && (if dir.is_some() {
                        other.config_dir.as_deref() == dir
                    } else {
                        other.account == account
                    })
                    && other.started < finished
                    && other.finished.is_none_or(|end| end > attempt.started)
            }) {
                continue;
            }
            recent.push(points);
            if agent.is_some() && attempt.model.as_deref() == model && attempt.effort == effort {
                matching.push(points);
            }
            if recent.len() == HISTORY {
                break;
            }
        }
        let mut points = if matching.len() >= MIN_JOBS {
            matching
        } else {
            recent
        };
        if points.len() < MIN_JOBS {
            return None;
        }
        // Round the upper end up to the precision shown in both the estimate and the fit check.
        let low = quantile(&mut points, 0.5);
        let high = points[(points.len() * 9).div_ceil(10) - 1];
        Some(Prediction {
            low,
            high: (high * 10.0).ceil() / 10.0,
        })
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct QuotaForecast {
    pub five_hour: Option<Prediction>,
    pub weekly: Option<Prediction>,
}

impl QuotaForecast {
    pub fn for_dispatch(mut self, override_five_hour: bool) -> Self {
        if override_five_hour {
            self.five_hour = None;
        }
        self
    }

    pub(crate) fn for_window(self, window: &str) -> Option<Prediction> {
        if window == "5 h" || window.starts_with("5 h ") {
            self.five_hour
        } else if window == "Weekly" || window.starts_with("Weekly ") {
            self.weekly
        } else {
            None
        }
    }

    /// What one delegation would take from `quota`, already narrowed to the model, and what is
    /// left there. The cost is the median of the forecast the receipt shows.
    pub fn outlook(self, quota: &Quota, free: bool, now: DateTime<Utc>) -> Outlook {
        let windows = || {
            quota.windows.iter().filter_map(|window| {
                let (left, _) = quota.window_headroom(window, now)?;
                Some((window, left))
            })
        };
        let tightest = windows().min_by(|(_, a), (_, b)| a.total_cmp(b));
        let measured = windows()
            .filter_map(|(window, left)| Some((window, self.for_window(&window.name)?.low, left)))
            .max_by(|(_, a, a_left), (_, b, b_left)| {
                let share = |points: f64, left: f64| points / left.max(f64::MIN_POSITIVE);
                share(*a, *a_left).total_cmp(&share(*b, *b_left))
            });
        let (cost, window) = match measured {
            _ if free => (Cost::Free, None),
            Some((window, predicted, remaining)) => (
                Cost::Points {
                    predicted,
                    remaining,
                },
                Some(short(&window.name)),
            ),
            None => (Cost::Unknown, None),
        };
        Outlook {
            cost,
            window,
            left: tightest.map(|(window, left)| (left, short(&window.name))),
            resets_at: tightest.and_then(|(window, _)| window.resets_at),
            exhausted: tightest.is_some_and(|(_, left)| left <= 0.0)
                || quota.check_reported_caps(self, now).is_err(),
        }
    }
}

/// The cost of one delegation and the state of its account, for the menu of models.
#[derive(Clone, Debug, PartialEq)]
pub struct Outlook {
    pub cost: Cost,
    /// The window `cost` is measured in, such as `5h`.
    pub window: Option<String>,
    /// Points left in the tightest window, and that window.
    pub left: Option<(f64, String)>,
    /// When the tightest window resets.
    pub resets_at: Option<DateTime<Utc>>,
    /// Nothing is left, or the call would cross the cap.
    pub exhausted: bool,
}

/// Forecast in percentage points, from the median through the 90th percentile.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Prediction {
    pub(crate) low: f64,
    pub(crate) high: f64,
}

impl Prediction {
    pub(crate) fn range(self) -> String {
        format!("{:.1}–{:.1}", self.low, self.high)
    }
}

/// Usage recorded for a job, optionally limited to one agent's attempts.
#[derive(Clone, Debug, PartialEq)]
struct Job {
    tokens: u64,
}

/// Jobs from the cost log, newest first, with calls of the same job summed.
fn jobs(costs: &[CostEntry], agent: Option<&str>) -> Vec<Job> {
    let mut by_id: BTreeMap<&str, (DateTime<Utc>, Job)> = BTreeMap::new();
    for entry in costs
        .iter()
        .filter(|entry| agent.is_none_or(|agent| entry.agent == agent))
    {
        let Some(id) = entry.job.as_deref() else {
            continue;
        };
        let (time, job) = by_id.entry(id).or_insert((entry.time, Job { tokens: 0 }));
        *time = (*time).max(entry.time);
        job.tokens = job
            .tokens
            .saturating_add(entry.input_tokens.saturating_add(entry.output_tokens));
    }
    let mut jobs: Vec<_> = by_id
        .into_values()
        .filter(|(_, job)| job.tokens > 0)
        .collect();
    jobs.sort_by_key(|(time, _)| std::cmp::Reverse(*time));
    jobs.into_iter().map(|(_, job)| job).collect()
}

fn quantile(values: &mut [f64], q: f64) -> f64 {
    values.sort_by(f64::total_cmp);
    let position = q * (values.len() - 1) as f64;
    let (low, high) = (position.floor() as usize, position.ceil() as usize);
    values[low] + (values[high] - values[low]) * (position - low as f64)
}

fn median_tokens(jobs: &[Job]) -> Option<u64> {
    let mut tokens: Vec<_> = jobs
        .iter()
        .take(HISTORY)
        .map(|job| job.tokens as f64)
        .collect();
    (!tokens.is_empty()).then(|| quantile(&mut tokens, 0.5) as u64)
}

fn share(
    setup: &Setup,
    account: Option<&Account>,
    agent: Option<&str>,
    model: Option<&str>,
    effort: Option<Effort>,
    week_ratio: Option<f64>,
    now: DateTime<Utc>,
) -> String {
    let Some(account) = account else {
        return "account unknown".into();
    };
    if account.free {
        return "free".into();
    }
    let scoped = account.quota.for_model(model);
    let predict = |period| {
        setup.quota_history.predict(
            period,
            &account.quota.agent,
            account.config_dir.as_deref(),
            agent,
            model,
            effort,
        )
    };
    let five = predict(Period::FiveHour);
    let mut text = match five {
        Some(prediction) => format!("{} points of 5h", prediction.range()),
        None if scoped.five_hour().is_some() => "5h cost unmeasured".into(),
        None => "no 5h window to measure".into(),
    };
    let weekly = predict(Period::Weekly);
    if let Some(prediction) = weekly {
        text.push_str(&format!(", {} points of week", prediction.range()));
    } else if let Some((prediction, ratio)) = five.zip(week_ratio) {
        text.push_str(&format!(", week {}", percent(prediction.high * ratio)));
    }
    if five.is_some()
        && let Some((left, _)) = scoped.five_hour_headroom(now)
    {
        text.push_str(&format!(", {left:.1} points left"));
    }
    if weekly.is_some()
        && let Some(window) = scoped.windows.iter().find(|window| window.is_weekly())
        && let Some((left, _)) = scoped.window_headroom(window, now)
    {
        text.push_str(&format!(", {left:.1} points left this week"));
    }
    text
}

fn account<'a>(setup: &'a Setup, agent: &str) -> Option<&'a Account> {
    setup
        .accounts
        .iter()
        .find(|account| account.agents.iter().any(|name| name == agent))
}

/// What the leader says about its own side in `route` or `call_agent`.
#[derive(Clone, Copy, Debug, Default)]
pub struct Ask {
    /// How much longer the leader expects its session to run, in hours.
    pub session_hours: Option<f64>,
    /// The leader already gave its one-line reason, so the closing request is left out.
    pub reasoned: bool,
}

/// One agent the work could go to: its id (as history records it), the name to show, and
/// whether an explicit model overrides the configured free status.
#[derive(Clone, Copy, Debug)]
pub struct Delegate<'a> {
    pub agent: &'a str,
    pub name: &'a str,
    pub free: Option<bool>,
    pub model: Option<&'a str>,
    pub effort: Option<Effort>,
}

fn short(window: &str) -> String {
    match window {
        "5 h" => "5h".into(),
        "Weekly" => "week".into(),
        other if other.starts_with("5 h ") => format!("5h {}", &other[4..]),
        other if other.starts_with("Weekly ") => format!("week {}", &other[7..]),
        other => other.into(),
    }
}

/// Hours as the estimate prints them: minutes under an hour, days from two days on.
fn span(hours: f64) -> String {
    if hours < 1.0 {
        format!("{:.0} min", (hours * 60.0).max(1.0))
    } else if hours < 10.0 {
        format!("{hours:.1} h")
    } else if hours < 48.0 {
        format!("{hours:.0} h")
    } else {
        format!("{:.0} d", hours / 24.0)
    }
}

fn percent(value: f64) -> String {
    if value < 1.0 {
        "<1%".into()
    } else {
        format!("~{value:.0}%")
    }
}

fn per_hour(rate: f64) -> String {
    if rate < 10.0 {
        format!("+{rate:.1}%/h")
    } else {
        format!("+{rate:.0}%/h")
    }
}

/// The leader's windows: use, burn per hour from its stored readings, when it reaches its cap or
/// share at that rate (if before the reset) and when it resets. Returns the rates by window.
fn leader_line(
    leader: Option<&Account>,
    setup: &Setup,
    ask: Ask,
    now: DateTime<Utc>,
) -> (String, BTreeMap<String, f64>) {
    let mut rates = BTreeMap::new();
    let Some(leader) = leader else {
        return ("Your account is unknown.".into(), rates);
    };
    let mut parts = Vec::new();
    for window in &leader.quota.windows {
        let Some(used) = window.used.upper_used() else {
            continue;
        };
        let mut part = format!("{} {used:.0}%", short(&window.name));
        if window.resets_at.is_some_and(|reset| reset <= now) {
            part.push_str(" (reading expired)");
            parts.push(part);
            continue;
        }
        match window.read_at {
            Some(at) if at <= now => {
                if window.display_stale(now) {
                    part.push_str(&format!(
                        " (read {})",
                        window.short_age(now).unwrap_or_default()
                    ));
                }
            }
            _ => part.push_str(" (reading time unknown)"),
        }
        let resets = window
            .resets_at
            .filter(|reset| *reset > now)
            .map(|reset| (reset - now).num_minutes() as f64 / 60.0);
        let rate = window
            .read_at
            .filter(|at| *at <= now && now - *at < crate::quota::STALE_READING)
            .and_then(|_| crate::burn::rate(&setup.leader_readings, window, now));
        match rate {
            Some(rate) => {
                rates.insert(window.name.clone(), rate);
                part.push_str(&format!(" {}", per_hour(rate)));
                let limit = leader.quota.limit_for(window);
                let cap = limit.map_or(100.0, |limit| f64::from(limit.cap));
                let what = if limit.is_some() { "share" } else { "cap" };
                if f64::from(used) >= cap {
                    part.push_str(&format!(", {what} already reached"));
                } else {
                    let reach = (rate > 0.0).then(|| (cap - f64::from(used)) / rate);
                    if let Some(reach) =
                        reach.filter(|reach| resets.is_none_or(|reset| *reach < reset))
                    {
                        part.push_str(&format!(", {what} in {}", span(reach)));
                        if ask.session_hours.is_some_and(|hours| reach <= hours) {
                            part.push_str(" (during session)");
                        }
                    }
                }
            }
            None => part.push_str(" (no rate yet)"),
        }
        if let Some(resets) = resets {
            part.push_str(&format!(", resets in {}", span(resets)));
        }
        parts.push(part);
    }
    let mut text = format!("{}: ", leader.label());
    text.push_str(&if parts.is_empty() {
        "no quota reading".to_owned()
    } else {
        parts.join("; ")
    });
    match ask.session_hours {
        Some(hours) => text.push_str(&format!("; session ~{} left.", span(hours))),
        None => text.push_str("; session length not given."),
    }
    if let Some(usage) = setup.leader_usage {
        text.push(' ');
        text.push_str(&usage.session_summary());
    }
    (text, rates)
}

fn delegate_summary(
    setup: &Setup,
    costs: &[CostEntry],
    room: Option<u64>,
    week_ratio: Option<f64>,
    Delegate {
        agent,
        name,
        free,
        model,
        effort,
    }: Delegate<'_>,
    now: DateTime<Utc>,
) -> String {
    let paying = account(setup, agent);
    let same = paying.is_some_and(|paying| paying.leader);
    let override_account = paying.zip(free).map(|(account, free)| Account {
        free,
        ..account.clone()
    });
    let paying = override_account.as_ref().or(paying);
    let impact = share(
        setup,
        paying,
        Some(agent),
        model,
        effort,
        week_ratio.filter(|_| same),
        now,
    );
    let work = match (median_tokens(&jobs(costs, Some(agent))), room) {
        (Some(count), _) => format!("~{} tok, ", tokens(count)),
        (None, Some(count)) => format!("~{} tok (room median), ", tokens(count)),
        (None, None) => String::new(),
    };
    let account = if same { "your account, " } else { "" };
    format!("{name}: {work}{account}{impact}")
}

/// One-line cost summary for a single delegate, used in the default `call_agent` receipt.
pub fn summary(
    setup: &Setup,
    costs: &[CostEntry],
    delegate: Delegate<'_>,
    now: DateTime<Utc>,
) -> String {
    let room = median_tokens(&jobs(costs, None));
    delegate_summary(setup, costs, room, None, delegate, now)
}

/// At most three short lines for a delegate-or-do choice, computed without any model call: the
/// leader's windows and burn rate, what doing the work itself would take from its 5 h and weekly
/// windows, and what delegation costs the leader in briefing tokens and the agent in quota.
/// The leader decides and gives a one-line reason.
pub fn estimate<'a>(
    setup: &Setup,
    costs: &[CostEntry],
    delegates: impl IntoIterator<Item = Delegate<'a>>,
    task: &str,
    ask: Ask,
    now: DateTime<Utc>,
) -> String {
    let leader = setup.leader();
    let (mut text, rates) = leader_line(leader, setup, ask, now);
    let closing = if ask.reasoned {
        ""
    } else {
        " Your call: weigh these and give a one-line reason."
    };
    let room_jobs = jobs(costs, None);
    let room = median_tokens(&room_jobs);
    if room.is_none() && setup.quota_history.0.is_empty() {
        text.push_str("\nDo it: no finished jobs here yet to size the work.");
        text.push_str(closing);
        return text;
    }
    let week_ratio = match (rates.get("5 h"), rates.get("Weekly")) {
        (Some(&five), Some(&week)) if five > 0.0 => Some(week / five),
        _ => None,
    };
    let own = share(setup, leader, None, None, None, week_ratio, now);
    if let Some(room) = room {
        text.push_str(&format!(
            "\nDo it: ~{} tok (room median) = {own}.",
            tokens(room),
        ));
    } else {
        text.push_str(&format!("\nDo it: {own}."));
    }
    let brief = task.chars().count().div_ceil(4) as u64 + REPLY_TOKENS;
    let others: Vec<_> = delegates
        .into_iter()
        .map(|delegate| delegate_summary(setup, costs, room, week_ratio, delegate, now))
        .collect();
    if !others.is_empty() {
        text.push_str(&format!(
            "\nDelegate: ~{} tok of yours to brief/read. {}.",
            tokens(brief),
            others.join(", ")
        ));
    }
    text.push_str(closing);
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        adapter::CallMetrics,
        quota::{Limits, Quota, Window},
    };

    fn now() -> DateTime<Utc> {
        "2026-12-02T12:00:00Z".parse().unwrap()
    }

    fn entry(agent: &str, job: &str, tokens: u64, seconds: f64, ago: i64) -> CostEntry {
        CostEntry {
            time: now() - TimeDelta::minutes(ago),
            agent: agent.into(),
            account: None,
            role: None,
            model: None,
            effort: None,
            note: None,
            input_tokens: tokens * 9 / 10,
            cached_tokens: tokens / 2,
            output_tokens: tokens / 10,
            seconds,
            session: "s".into(),
            job: Some(job.into()),
            metrics: CallMetrics::default(),
            session_totals: None,
        }
    }

    fn account(name: &str, used: Option<f32>, leader: bool) -> Account {
        Account {
            quota: Quota {
                agent: name.into(),
                windows: used
                    .map(|used| Window {
                        name: "5 h".into(),
                        used: Reading::Exact(used),
                        resets_at: Some(now() + TimeDelta::hours(3)),
                        read_at: Some(now()),
                        credits: None,
                    })
                    .into_iter()
                    .collect(),
                limits: Limits::default(),
                plan: None,
                error: None,
            },
            name: name.into(),
            agents: vec![name.into()],
            config_dir: None,
            free: false,
            leader,
            primary: false,
        }
    }

    fn setup(accounts: Vec<Account>) -> Setup {
        Setup {
            accounts,
            leader_adapter: Some("claude".into()),
            ..Setup::default()
        }
    }

    #[test]
    fn an_outlook_measures_the_window_a_call_presses_most() {
        let window = |name: &str, used: Reading| Window {
            name: name.into(),
            used,
            resets_at: Some(now() + TimeDelta::hours(3)),
            read_at: Some(now()),
            credits: None,
        };
        let mut quota = account("claude", None, false).quota;
        quota.windows = vec![
            window("5 h", Reading::Exact(20.0)),
            window("Weekly", Reading::Exact(90.0)),
        ];
        let prediction = |low| Some(Prediction { low, high: low });
        let forecast = QuotaForecast {
            five_hour: prediction(8.0),
            weekly: prediction(2.0),
        };
        let outlook = forecast.outlook(&quota, false, now());
        // 2 of 10 points weigh more than 8 of 80.
        assert_eq!(
            outlook.cost,
            Cost::Points {
                predicted: 2.0,
                remaining: 10.0
            }
        );
        assert_eq!(outlook.window.as_deref(), Some("week"));
        assert_eq!(outlook.left, Some((10.0, "week".to_owned())));
        assert!(!outlook.exhausted);

        let none = QuotaForecast::default();
        assert_eq!(none.outlook(&quota, true, now()).cost, Cost::Free);
        assert_eq!(none.outlook(&quota, false, now()).cost, Cost::Unknown);
        quota.windows[0].used = Reading::Limited;
        assert!(none.outlook(&quota, false, now()).exhausted);
        // A window past its reset says nothing about what is left.
        quota.windows[0].resets_at = Some(now());
        assert!(!none.outlook(&quota, false, now()).exhausted);
    }

    #[test]
    fn groups_calls_by_job_newest_first() {
        let costs = vec![
            entry("codex", "a", 100_000, 60.0, 50),
            entry("codex", "a", 50_000, 30.0, 49),
            entry("claude2", "a", 30_000, 20.0, 48),
            entry("claude2", "b", 10_000, 10.0, 40),
        ];
        let found = jobs(&costs, None);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].tokens, 10_000);
        assert_eq!(found[1].tokens, 180_000);
        let codex = jobs(&costs, Some("codex"));
        assert_eq!(codex.len(), 1);
        assert_eq!(codex[0].tokens, 150_000);
        let claude = jobs(&costs, Some("claude2"));
        assert_eq!(
            claude.iter().map(|job| job.tokens).collect::<Vec<_>>(),
            [10_000, 30_000]
        );
    }

    fn attempt(agent: &str, account: &str, minutes_ago: i64, points: f32) -> QuotaAttempt {
        let started = now() - TimeDelta::minutes(minutes_ago);
        let reset = Some(now() + TimeDelta::hours(1));
        QuotaAttempt {
            agent: agent.into(),
            account: account.into(),
            config_dir: None,
            model: Some("sonnet".into()),
            effort: None,
            started,
            finished: Some(started + TimeDelta::seconds(20)),
            before: Some(Sample {
                at: started - TimeDelta::seconds(1),
                window: "5 h".into(),
                used: 40.0,
                resets_at: reset,
                captured: None,
                leader: None,
            }),
            after: Some(Sample {
                at: started + TimeDelta::seconds(19),
                window: "5 h".into(),
                used: 40.0 + points,
                resets_at: reset,
                captured: None,
                leader: None,
            }),
            weekly_before: None,
            weekly_after: None,
        }
    }

    #[test]
    fn uses_the_upper_tail_for_the_same_agent_and_account_and_prefers_the_model() {
        let mut wrong_dir = attempt("chair", "claude3", 6, 45.0);
        wrong_dir.config_dir = Some("/other/login".into());
        let mut opus = attempt("chair", "claude3", 8, 32.0);
        opus.model = Some("opus".into());
        let history = QuotaHistory::new(vec![
            attempt("chair", "claude3", 10, 16.0),
            attempt("chair", "claude3", 12, 4.0),
            attempt("chair", "claude3", 14, 2.0),
            attempt("chair", "claude2", 3, 30.0),
            attempt("other", "claude3", 4, 40.0),
            wrong_dir,
            opus,
        ]);
        let predict = |model| {
            history.predict(
                Period::FiveHour,
                "claude3",
                None,
                Some("chair"),
                model,
                None,
            )
        };
        assert_eq!(
            predict(Some("sonnet")),
            Some(Prediction {
                low: 4.0,
                high: 16.0
            })
        );
        assert_eq!(
            predict(Some("opus")),
            Some(Prediction {
                low: 10.0,
                high: 32.0
            })
        );
        assert!(
            history
                .predict(Period::FiveHour, "claude2", None, Some("chair"), None, None)
                .is_none()
        );
    }

    #[test]
    fn forecasts_weekly_points_separately_from_the_five_hour_window() {
        let mut attempts = Vec::new();
        for (minutes, points) in [(10, 1.0), (12, 3.0), (14, 6.0)] {
            let mut job = attempt("chair", "claude3", minutes, 15.0);
            let weekly_sample = |sample: &Option<Sample>, used| {
                sample.as_ref().map(|sample| Sample {
                    window: "Weekly".into(),
                    used,
                    ..sample.clone()
                })
            };
            job.weekly_before = weekly_sample(&job.before, 40.0);
            job.weekly_after = weekly_sample(&job.after, 40.0 + points);
            attempts.push(job);
        }
        let history = QuotaHistory::new(attempts);
        let weekly = history.predict(Period::Weekly, "claude3", None, Some("chair"), None, None);
        assert_eq!(
            weekly,
            Some(Prediction {
                low: 3.0,
                high: 6.0
            })
        );
    }

    #[test]
    fn skips_reset_stale_and_overlapping_measurements() {
        let mut stale = attempt("chair", "claude3", 10, 30.0);
        stale.before.as_mut().unwrap().at -= TimeDelta::minutes(2);
        let mut unchanged = attempt("chair", "claude3", 12, 30.0);
        unchanged.after.clone_from(&unchanged.before);
        let mut reset = attempt("chair", "claude3", 14, 30.0);
        reset.before.as_mut().unwrap().resets_at = Some(reset.started);
        let running = attempt("room-alias", "claude3", 16, 0.0);
        let mut overlap = attempt("chair", "claude3", 16, 30.0);
        overlap.started += TimeDelta::seconds(2);
        let history = QuotaHistory::new(vec![
            stale,
            unchanged,
            reset,
            running,
            overlap,
            attempt("chair", "claude3", 18, 4.0),
            attempt("chair", "claude3", 20, 5.0),
            attempt("chair", "claude3", 22, 6.0),
        ]);
        assert_eq!(
            history.predict(Period::FiveHour, "claude3", None, Some("chair"), None, None),
            Some(Prediction {
                low: 5.0,
                high: 6.0
            })
        );
    }

    #[test]
    fn judges_samples_by_capture_time_not_the_providers_event_time() {
        // The provider's last event is ten minutes old, but Roomia read it just before the call.
        let mut fresh = attempt("chair", "claude3", 10, 7.0);
        let (started, finished) = (fresh.started, fresh.finished.unwrap());
        let before = fresh.before.as_mut().unwrap();
        before.at = started - TimeDelta::minutes(10);
        before.captured = Some(started - TimeDelta::seconds(1));
        let after = fresh.after.as_mut().unwrap();
        after.captured = Some(finished - TimeDelta::seconds(1));
        assert_eq!(fresh.points(Period::FiveHour), Some(7.0));

        // A reading captured long before the call is stale however recent its event looks.
        let mut stale = fresh.clone();
        stale.before.as_mut().unwrap().captured = Some(started - TimeDelta::minutes(2));
        assert_eq!(stale.points(Period::FiveHour), None);

        // A capture after the job ended cannot belong to it.
        let mut late = fresh.clone();
        late.after.as_mut().unwrap().captured = Some(finished + TimeDelta::seconds(1));
        assert_eq!(late.points(Period::FiveHour), None);

        // The provider reported nothing new during the job, so the delta would be a guess.
        let mut unchanged = fresh;
        unchanged.after.as_mut().unwrap().at = unchanged.before.as_ref().unwrap().at;
        assert_eq!(unchanged.points(Period::FiveHour), None);
    }

    fn delegate(agent: &str) -> Delegate<'_> {
        Delegate {
            agent,
            name: agent,
            free: None,
            model: None,
            effort: None,
        }
    }

    fn sample(window: &str, used: f32, ago: i64, reset_in: TimeDelta) -> crate::burn::Sample {
        crate::burn::Sample {
            at: now() - TimeDelta::minutes(ago),
            window: window.into(),
            used,
            resets_at: Some(now() + reset_in),
            captured: None,
            leader: None,
        }
    }

    /// The leader on claude2: 5 h at 40% after 28% an hour ago, the week at 21% after 20%.
    fn leader_setup(others: Vec<Account>) -> Setup {
        let mut leader = account("claude2", Some(40.0), true);
        leader.quota.windows.push(Window {
            name: "Weekly".into(),
            used: Reading::Exact(21.0),
            resets_at: Some(now() + TimeDelta::days(4)),
            read_at: Some(now()),
            credits: None,
        });
        let mut setup = setup(std::iter::once(leader).chain(others).collect());
        setup.leader_readings = vec![
            sample("5 h", 28.0, 60, TimeDelta::hours(3)),
            sample("Weekly", 20.0, 60, TimeDelta::days(4)),
        ];
        setup
    }

    #[test]
    fn without_history_it_gives_the_leader_line_and_says_so() {
        let text = estimate(
            &leader_setup(vec![]),
            &[],
            [delegate("codex")],
            "task",
            Ask::default(),
            now(),
        );
        assert_eq!(text.lines().count(), 2, "{text}");
        assert!(text.contains("no finished jobs"), "{text}");
        assert!(text.ends_with("give a one-line reason."), "{text}");
        let text = estimate(&setup(vec![]), &[], [], "t", Ask::default(), now());
        assert!(text.starts_with("Your account is unknown."), "{text}");
    }

    #[test]
    fn compares_yourself_with_each_agent_on_its_paying_account() {
        let costs = vec![
            entry("codex", "a", 100_000, 600.0, 400),
            entry("codex", "b", 240_000, 600.0, 60),
            entry("opencode", "c", 300_000, 600.0, 30),
        ];
        let mut opencode = account("opencode", None, false);
        opencode.free = true;
        let mut setup = leader_setup(vec![account("codex", Some(10.0), false), opencode]);
        setup.quota_history = QuotaHistory::new(vec![
            attempt("codex", "codex", 10, 16.0),
            attempt("codex", "codex", 12, 4.0),
            attempt("codex", "codex", 14, 2.0),
            attempt("claude2", "claude2", 15, 12.0),
            attempt("claude2", "claude2", 17, 6.0),
            attempt("claude2", "claude2", 19, 3.0),
        ]);
        let text = estimate(
            &setup,
            &costs,
            [delegate("codex"), delegate("opencode")],
            &"x".repeat(4_000),
            Ask {
                session_hours: Some(4.0),
                reasoned: false,
            },
            now(),
        );
        assert_eq!(text.lines().count(), 3, "{text}");
        // 12 points an hour on 5 h: 60% left lasts 5 h, past the reset in 3 h, so no cap time.
        assert!(
            text.starts_with(
                "claude2 (leader): 5h 40% +12%/h, resets in 3.0 h; week 21% +1.0%/h, cap in 3 d, resets in 4 d; session ~4.0 h left."
            ),
            "{text}"
        );
        assert!(
            text.contains("\nDo it: ~240k tok (room median) = 6.0–12.0 points of 5h, week ~1%, 60.0 points left."),
            "{text}"
        );
        assert!(
            text.contains("\nDelegate: ~3k tok of yours to brief/read. codex: ~170k tok, 4.0–16.0 points of 5h, 90.0 points left, opencode: ~300k tok, free."),
            "{text}"
        );
        assert!(text.ends_with("give a one-line reason."), "{text}");
        // Under 150 tokens with the leader's own reason and guess (about four characters a token).
        assert!(text.len() / 4 + 30 < 150, "{} chars: {text}", text.len());
    }

    /// The estimate tells presets apart by effort only, from the points measured at each one.
    #[test]
    fn the_low_preset_costs_less_than_standard_and_high() {
        let mut setup = leader_setup(vec![account("codex", Some(10.0), false)]);
        let attempts = crate::call_policy::CALL_PRESETS
            .iter()
            .zip([2.0, 6.0, 12.0])
            .zip([10, 20, 30])
            .flat_map(|((preset, points), ago)| {
                (0..3).map(move |n| QuotaAttempt {
                    effort: Some(preset.effort),
                    ..attempt("codex", "codex", ago + 2 * n, points)
                })
            })
            .collect();
        setup.quota_history = QuotaHistory::new(attempts);
        let costs = vec![entry("codex", "a", 100_000, 60.0, 10)];
        let cost = |name: &str| {
            let preset: crate::call_policy::CallPreset = name.parse().unwrap();
            let delegate = Delegate {
                model: Some("sonnet"),
                effort: preset.effort_for("codex", Some("sonnet")),
                ..delegate("codex")
            };
            let ask = Ask::default();
            let text = estimate(&setup, &costs, [delegate], "task", ask, now());
            let (_, delegated) = text.split_once("Delegate:").unwrap();
            let (range, _) = delegated.split_once(" points of 5h").unwrap();
            let (_, high) = range.rsplit_once('–').unwrap();
            high.parse::<f64>().unwrap()
        };
        assert!(cost("low") < cost("standard"));
        assert!(cost("low") < cost("high"));
    }

    #[test]
    fn shows_when_the_cap_comes_before_the_reset_and_drops_the_request_once_reasoned() {
        let mut setup = leader_setup(vec![]);
        // 5 h rose from 28% to 70% in an hour: 42 points an hour, the cap in about 43 minutes.
        setup.accounts[0].quota.windows[0].used = Reading::Exact(70.0);
        let costs = vec![entry("codex", "a", 100_000, 60.0, 10)];
        let text = estimate(
            &setup,
            &costs,
            [],
            "t",
            Ask {
                session_hours: Some(1.0),
                reasoned: true,
            },
            now(),
        );
        assert!(
            text.contains("5h 70% +42%/h, cap in 43 min (during session), resets in 3.0 h"),
            "{text}"
        );
        assert!(text.contains("session ~1.0 h left."), "{text}");
        assert!(!text.contains("one-line reason"), "{text}");
        assert_eq!(text.lines().count(), 2, "{text}");
    }

    #[test]
    fn the_leaders_own_cost_uses_measured_weekly_points_and_discloses_stale_usage() {
        let mut setup = leader_setup(vec![]);
        let leader = &mut setup.accounts[0];
        leader.quota.windows[0].read_at = Some(now() - TimeDelta::minutes(40));
        setup.quota_history = QuotaHistory::new(
            [(10, 2.0), (12, 3.0), (14, 4.0)]
                .into_iter()
                .map(|(minutes, points)| {
                    let mut job = attempt("claude2", "claude2", minutes, 12.0);
                    let weekly = |sample: &Option<Sample>, used| {
                        sample.clone().map(|sample| Sample {
                            window: "Weekly".into(),
                            used,
                            resets_at: Some(now() + TimeDelta::days(4)),
                            ..sample
                        })
                    };
                    job.weekly_before = weekly(&job.before, 10.0);
                    job.weekly_after = weekly(&job.after, 10.0 + points);
                    job
                })
                .collect(),
        );
        let text = estimate(&setup, &[], [], "task", Ask::default(), now());
        assert!(
            text.contains("5h 40% (read 40m ago) (no rate yet)"),
            "{text}"
        );
        assert!(
            text.contains("3.0–4.0 points of week") && text.contains("79.0 points left this week"),
            "{text}"
        );
    }

    #[test]
    fn says_the_cap_is_already_reached_instead_of_reaching_it_in_a_minute() {
        let mut setup = leader_setup(vec![]);
        setup.accounts[0].quota.windows[0].used = Reading::Exact(100.0);
        let costs = vec![entry("codex", "a", 100_000, 60.0, 10)];
        let ask = Ask {
            session_hours: None,
            reasoned: true,
        };
        let text = estimate(&setup, &costs, [], "t", ask, now());
        assert!(text.contains("5h 100%"), "{text}");
        assert!(text.contains("cap already reached"), "{text}");
        assert!(!text.contains("5h 100% +72%/h, cap in"), "{text}");
        assert!(!text.contains("cap in 1 min"), "{text}");
    }

    #[test]
    fn the_leader_line_shows_the_sessions_tokens_and_observed_quota_use() {
        use crate::leader_usage::{RoomUsage, SessionShare, TokenTotals};
        let mut setup = leader_setup(vec![]);
        let session = TokenTotals {
            input_tokens: 12_000,
            cache_read_input_tokens: 340_000,
            cache_creation_input_tokens: 0,
            output_tokens: 8_000,
        };
        let usage = RoomUsage {
            session,
            session_share: SessionShare {
                five_hour: Some(7.0),
                weekly: Some(1.0),
            },
            session_updated_at: now().timestamp(),
            today: session,
            week: session,
        };
        setup.leader_usage = Some(usage);
        let text = estimate(&setup, &[], [], "task", Ask::default(), now());
        let leader = text.lines().next().unwrap();
        assert!(leader.ends_with(&usage.session_summary()), "{text}");
        assert!(leader.contains("5 h 7.0% · weekly 1.0%"), "{text}");
    }

    #[test]
    fn delegating_to_an_agent_on_the_leaders_account_says_so_by_its_name() {
        let costs = vec![entry("claude2", "a", 100_000, 60.0, 10)];
        let setup = leader_setup(vec![]);
        let text = estimate(
            &setup,
            &costs,
            [Delegate {
                agent: "claude2",
                name: "work",
                ..delegate("claude2")
            }],
            "t",
            Ask::default(),
            now(),
        );
        assert!(
            text.contains("work: ~100k tok, your account, 5h cost unmeasured."),
            "{text}"
        );
    }

    #[test]
    fn summary_returns_one_line_for_a_delegate() {
        let costs = vec![entry("claude2", "a", 100_000, 60.0, 10)];
        let setup = leader_setup(vec![]);
        let line = summary(
            &setup,
            &costs,
            Delegate {
                agent: "claude2",
                name: "work",
                ..delegate("claude2")
            },
            now(),
        );
        assert!(!line.contains('\n'), "{line}");
        assert_eq!(line, "work: ~100k tok, your account, 5h cost unmeasured");
    }
}
