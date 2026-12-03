//! Per-action estimate for the leader: do the work itself, or delegate it to an agent. Computed in
//! code from stored numbers, never by a model, in at most three short lines:
//!
//! 1. The leader's windows: use, burn per hour from its stored readings (`crate::burn`), when it
//!    reaches its cap or share at that rate if that comes before the reset, the reset, and the
//!    session length the leader expects (`Ask`).
//! 2. Doing it: the median job of this room (`costs.log`) as a share of the leader's 5 h window,
//!    and of its week through the ratio of the two burn rates.
//! 3. Delegating: the leader's cost to brief and read, and each agent's median on its paying account.
//!
//! The lines state facts and no threshold; unless the leader already gave one, they end by asking
//! for its judgement and a one-line reason. A token is worth the same on every provider. A task's
//! size is unknown before it runs, so the work is the median of earlier jobs with its middle half.
//! Percent of 5 h comes from the account's own reading against the tokens this room logged for it
//! since the window began, when there are enough; otherwise from the rough
//! [`FIVE_HOUR_PERCENT_PER_MINUTE`] rate over the jobs' median time, marked "rough".

use std::collections::BTreeMap;

use chrono::{DateTime, TimeDelta, Utc};

use crate::{
    cost_summary::tokens,
    posture::{Account, Setup},
    quota::{FIVE_HOUR_PERCENT_PER_MINUTE, Reading},
    room::CostEntry,
};

/// Earlier jobs the estimate looks at, newest first.
const HISTORY: usize = 30;
/// Tokens the leader spends reading an agent's reply, besides writing the task.
const REPLY_TOKENS: u64 = 2_000;
/// Fewest tokens logged in a window before its reading calibrates the account's rate.
const CALIBRATE_TOKENS: u64 = 20_000;

/// Usage recorded for a job, optionally limited to one agent's attempts.
#[derive(Clone, Debug, PartialEq)]
struct Job {
    tokens: u64,
    seconds: f64,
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
        let (time, job) = by_id.entry(id).or_insert((
            entry.time,
            Job {
                tokens: 0,
                seconds: 0.0,
            },
        ));
        *time = (*time).max(entry.time);
        job.tokens = job
            .tokens
            .saturating_add(entry.input_tokens.saturating_add(entry.output_tokens));
        job.seconds += entry.seconds;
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

/// Median tokens and seconds, and the 25th to 75th percentile of tokens.
#[derive(Clone, Copy, Debug)]
struct Typical {
    count: usize,
    tokens: f64,
    seconds: f64,
    low: f64,
    high: f64,
}

fn typical<'a>(jobs: impl Iterator<Item = &'a Job>) -> Option<Typical> {
    let jobs: Vec<_> = jobs.take(HISTORY).collect();
    if jobs.is_empty() {
        return None;
    }
    let mut tokens: Vec<f64> = jobs.iter().map(|job| job.tokens as f64).collect();
    let mut seconds: Vec<f64> = jobs.iter().map(|job| job.seconds).collect();
    Some(Typical {
        count: jobs.len(),
        tokens: quantile(&mut tokens, 0.5),
        seconds: quantile(&mut seconds, 0.5),
        low: quantile(&mut tokens, 0.25),
        high: quantile(&mut tokens, 0.75),
    })
}

/// How a percent of a window was worked out.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Basis {
    /// The account's reading against the tokens this room logged for it in the window.
    Window,
    /// The rough time-based rate, the same for every account.
    Rough,
}

/// Percent of the 5 h window per token for `account`, from its reading against the tokens this
/// room logged for it since the window began. The reading also includes use outside the room,
/// and the room timestamps tokens when each call ends.
fn calibrated(account: &Account, costs: &[CostEntry], now: DateTime<Utc>) -> Option<f64> {
    let window = account.quota.windows.iter().find(|w| w.name == "5 h")?;
    let Reading::Exact(used) = window.used else {
        return None;
    };
    let (reset, read) = (window.resets_at?, window.read_at?);
    let start = reset.checked_sub_signed(TimeDelta::hours(5))?;
    if reset <= now || read < start || read > now {
        return None;
    }
    let logged: u64 = costs
        .iter()
        .filter(|entry| entry.account.as_deref().unwrap_or(&entry.agent) == account.quota.agent)
        .filter(|entry| entry.time >= start && entry.time <= read)
        .map(|entry| entry.input_tokens.saturating_add(entry.output_tokens))
        .fold(0, u64::saturating_add);
    (used >= 1.0 && logged >= CALIBRATE_TOKENS).then(|| f64::from(used) / logged as f64)
}

/// What one side of the choice costs its paying account.
fn share(
    account: Option<&Account>,
    amount: f64,
    costs: &[CostEntry],
    rough: Option<f64>,
    now: DateTime<Utc>,
) -> String {
    let Some(account) = account else {
        return "account unknown".into();
    };
    if account.free {
        return "free".into();
    }
    let Some(window) = account.quota.windows.iter().find(|w| w.name == "5 h") else {
        return "no 5h window to measure".into();
    };
    let rate = calibrated(account, costs, now)
        .map(|rate| (rate, Basis::Window))
        .or(rough.map(|rate| (rate, Basis::Rough)));
    let Some((rate, basis)) = rate else {
        return "share unknown".into();
    };
    let percent = amount * rate;
    let mut text = if percent < 1.0 {
        "<1% of 5h".to_owned()
    } else {
        format!("~{percent:.0}% of 5h")
    };
    let current = window.resets_at.is_none_or(|reset| reset > now);
    let cap = account
        .quota
        .limits
        .for_window(window)
        .map_or(100, |limit| limit.percent);
    let remaining = match window.used {
        _ if cap == 0 => Some(0.0),
        Reading::Exact(used) | Reading::Estimate(used) if current => {
            Some((f32::from(cap) - used).max(0.0))
        }
        Reading::Limited if current => Some(0.0),
        _ => None,
    };
    if let Some(remaining) = remaining {
        let basis = if cap < 100 {
            " left under the share"
        } else {
            " left"
        };
        text.push_str(&format!(", {remaining:.0}%{basis}"));
    }
    if basis == Basis::Rough {
        text.push_str(", rough rate");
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
}

fn short(window: &str) -> &str {
    match window {
        "5 h" => "5h",
        "Weekly" => "week",
        other => other,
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
        let used = match window.used {
            Reading::Exact(used) | Reading::Estimate(used) => used,
            Reading::Limited => 100.0,
            _ => continue,
        };
        let mut part = format!("{} {used:.0}%", short(&window.name));
        let resets = window
            .resets_at
            .filter(|reset| *reset > now)
            .map(|reset| (reset - now).num_minutes() as f64 / 60.0);
        match crate::burn::rate(&setup.leader_readings, window, now) {
            Some(rate) => {
                rates.insert(window.name.clone(), rate);
                part.push_str(&format!(" {}", per_hour(rate)));
                let limit = leader.quota.limits.for_window(window);
                let cap = limit.map_or(100.0, |limit| f64::from(limit.percent));
                let reach = (rate > 0.0).then(|| (cap - f64::from(used)).max(0.0) / rate);
                if let Some(reach) = reach.filter(|reach| resets.is_none_or(|reset| *reach < reset))
                {
                    let what = if limit.is_some() { "share" } else { "cap" };
                    part.push_str(&format!(", {what} in {}", span(reach)));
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
    (text, rates)
}

/// At most three short lines for a delegate-or-do choice, computed without any model call: the
/// leader's windows and burn rate, what doing the work itself would take from its 5 h and weekly
/// windows, and what delegating takes from its own and the agent's. Facts only, no threshold:
/// the leader decides and gives a one-line reason.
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
    let Some(room) = typical(room_jobs.iter()) else {
        text.push_str("\nDo it: no finished jobs here yet to size the work.");
        text.push_str(closing);
        return text;
    };
    // The rough rate turns the jobs' median time into percent of a window, per token.
    let rough = (room.tokens > 0.0)
        .then(|| room.seconds / 60.0 * FIVE_HOUR_PERCENT_PER_MINUTE / room.tokens);
    // The leader's own share per token of 5 h, and of the week through the ratio of its burn rates.
    let own = leader.filter(|leader| !leader.free).and_then(|leader| {
        calibrated(leader, costs, now)
            .map(|rate| (rate, false))
            .or(rough.map(|rate| (rate, true)))
    });
    let week_ratio = match (rates.get("5 h"), rates.get("Weekly")) {
        (Some(&five), Some(&week)) if five > 0.0 => Some(week / five),
        _ => None,
    };
    let cost = |amount: f64| -> String {
        if leader.is_some_and(|leader| leader.free) {
            return "free".into();
        }
        let Some((rate, rough)) = own else {
            return "share unknown".into();
        };
        let five = amount * rate;
        // Without both burn rates the week's share is not known, so it is left out.
        let week = week_ratio.map_or_else(String::new, |ratio| {
            format!(", week {}", percent(five * ratio))
        });
        format!(
            "5h {}{week}{}",
            percent(five),
            if rough { " (rough)" } else { "" }
        )
    };
    text.push_str(&format!(
        "\nDo it: ~{} tok (median of {} job{} here, {}-{}) = {}.",
        tokens(room.tokens as u64),
        room.count,
        if room.count == 1 { "" } else { "s" },
        tokens(room.low as u64),
        tokens(room.high as u64),
        cost(room.tokens)
    ));
    let brief = task.chars().count().div_ceil(4) as u64 + REPLY_TOKENS;
    let mut others = Vec::new();
    for Delegate { agent, name, free } in delegates {
        let mine = typical(jobs(costs, Some(agent)).iter());
        let work = mine.map_or(room.tokens, |mine| mine.tokens);
        let paying = account(setup, agent);
        let same = paying.is_some_and(|paying| paying.leader);
        let override_account = paying.zip(free).map(|(account, free)| Account {
            free,
            ..account.clone()
        });
        let paying = override_account.as_ref().or(paying);
        others.push(format!(
            "{name} ~{}{}, {}{}",
            tokens(work as u64),
            if mine.is_none() { " (room median)" } else { "" },
            if same { "your account: " } else { "" },
            if same {
                cost(work)
            } else {
                share(paying, work, costs, rough, now)
            },
        ));
    }
    if !others.is_empty() {
        text.push_str(&format!(
            "\nDelegate: ~{} of yours ({}); {}.",
            tokens(brief),
            cost(brief as f64),
            others.join("; ")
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
        assert_eq!((found[1].tokens, found[1].seconds), (180_000, 110.0));
        let codex = jobs(&costs, Some("codex"));
        assert_eq!(codex.len(), 1);
        assert_eq!((codex[0].tokens, codex[0].seconds), (150_000, 90.0));
        let claude = jobs(&costs, Some("claude2"));
        assert_eq!(
            claude.iter().map(|job| job.tokens).collect::<Vec<_>>(),
            [10_000, 30_000]
        );
    }

    #[test]
    fn calibrates_against_the_paying_account_and_shows_share_headroom() {
        let mut account = account("codex", Some(75.0), true);
        account.agents.push("reviewer".into());
        let mut previous = entry("reviewer", "first", 300_000, 120.0, 60);
        previous.account = Some("codex2".into());
        let mut shared = entry("other_alias", "second", 100_000, 20.0, 50);
        shared.account = Some("codex".into());
        let costs = [previous, shared];
        assert_eq!(calibrated(&account, &costs, now()), Some(75.0 / 100_000.0));
        let reset = account.quota.windows[0].resets_at.unwrap();
        assert_eq!(calibrated(&account, &costs, reset), None);

        let dir = std::path::Path::new("room");
        account.quota.limits = Limits(vec![(
            crate::quota::limits::Period::FiveHour,
            crate::quota::Limit::routing(dir, "codex", crate::quota::limits::Period::FiveHour, 80),
        )]);
        let text = share(Some(&account), 10_000.0, &costs, None, now());
        assert!(text.contains("5% left under the share"), "{text}");
    }

    fn delegate(agent: &str) -> Delegate<'_> {
        Delegate {
            agent,
            name: agent,
            free: None,
        }
    }

    fn sample(window: &str, used: f32, ago: i64, reset_in: TimeDelta) -> crate::burn::Sample {
        crate::burn::Sample {
            at: now() - TimeDelta::minutes(ago),
            window: window.into(),
            used,
            resets_at: Some(now() + reset_in),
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
        // codex logged 240k tokens in its current window and reads 10%: 24k tokens per percent.
        let costs = vec![
            entry("codex", "a", 100_000, 600.0, 400),
            entry("codex", "b", 240_000, 600.0, 60),
            entry("opencode", "c", 300_000, 600.0, 30),
        ];
        let mut opencode = account("opencode", None, false);
        opencode.free = true;
        let setup = leader_setup(vec![account("codex", Some(10.0), false), opencode]);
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
        // Room median 240k tokens over 10 min: rough rate 10% of 5 h per 240k for the leader,
        // and the week burns 1/12 of what 5 h does.
        assert!(
            text.contains(
                "\nDo it: ~240k tok (median of 3 jobs here, 170k-270k) = 5h ~10%, week <1% (rough)."
            ),
            "{text}"
        );
        // codex: median of its own 2 jobs is 170k, at 24k per percent.
        assert!(
            text.contains("\nDelegate: ~3k of yours (5h <1%, week <1% (rough)); codex ~170k, ~7% of 5h, 90% left; opencode ~300k, free."),
            "{text}"
        );
        assert!(text.ends_with("give a one-line reason."), "{text}");
        // Under 150 tokens with the leader's own reason and guess (about four characters a token).
        assert!(text.len() / 4 + 30 < 150, "{} chars: {text}", text.len());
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
                session_hours: None,
                reasoned: true,
            },
            now(),
        );
        assert!(
            text.contains("5h 70% +42%/h, cap in 43 min, resets in 3.0 h"),
            "{text}"
        );
        assert!(text.contains("session length not given."), "{text}");
        assert!(!text.contains("one-line reason"), "{text}");
        assert_eq!(text.lines().count(), 2, "{text}");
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
                free: None,
            }],
            "t",
            Ask::default(),
            now(),
        );
        // The leader's 40% against the 100k its account logged in this window: 0.4% per 1k.
        assert!(
            text.contains("; work ~100k, your account: 5h ~40%, week ~3%."),
            "{text}"
        );
    }
}
