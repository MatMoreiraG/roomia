//! Per-action estimate for the leader: do the work itself, or delegate it to an agent. Both sides
//! come from this room's job history (`costs.log`) and the paying accounts' windows in the
//! posture [`Setup`]. A token is worth the same on every provider, so the comparison is in tokens
//! (input plus output) and in the share of the paying account's 5 h window.
//!
//! The work of a task is unknown before it runs, so the estimate is the median of earlier jobs and
//! always says how little it rests on. Percent of a window comes from the account's own reading
//! against the tokens this room logged for it since the window began, when there are enough;
//! otherwise from the rough [`FIVE_HOUR_PERCENT_PER_MINUTE`] rate over the jobs' median time.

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

fn confidence(count: usize, typical: &Typical) -> &'static str {
    // The task's size is unknown, so a wide spread keeps confidence low however many jobs there are.
    if count >= 15 && typical.high <= 3.0 * typical.low.max(1.0) {
        "medium"
    } else if count >= 5 {
        "low"
    } else {
        "very low"
    }
}

/// A few lines comparing "do it yourself" with each delegate, or one line when history is empty.
/// A delegate's optional flag says whether an explicit model overrides the configured free status.
pub fn estimate<'a>(
    setup: &Setup,
    costs: &[CostEntry],
    delegates: impl IntoIterator<Item = (&'a str, Option<bool>)>,
    task: &str,
    now: DateTime<Utc>,
) -> String {
    let room_jobs = jobs(costs, None);
    let Some(room) = typical(room_jobs.iter()) else {
        return "Cost estimate: no finished jobs in this room yet, so no estimate; the first small delegation gives one.".into();
    };
    // The rough rate turns the jobs' median time into percent of a window, per token.
    let rough = (room.tokens > 0.0)
        .then(|| room.seconds / 60.0 * FIVE_HOUR_PERCENT_PER_MINUTE / room.tokens);
    let leader = setup.leader();
    let mut text = format!(
        "Cost estimate ({} confidence: median of {} earlier job{} here, {}-{} tokens for the middle half; this task's size is not known):",
        confidence(room.count, &room),
        room.count,
        if room.count == 1 { "" } else { "s" },
        tokens(room.low as u64),
        tokens(room.high as u64),
    );
    text.push_str(&format!(
        "\nYourself: ~{} tokens, {}{}.",
        tokens(room.tokens as u64),
        leader.map_or_else(String::new, |leader| format!("{} ", leader.name)),
        share(leader, room.tokens, costs, rough, now)
    ));
    let brief = task.chars().count().div_ceil(4) as u64 + REPLY_TOKENS;
    for (agent, free_model) in delegates {
        let own = typical(jobs(costs, Some(agent)).iter());
        let work = own.map_or(room.tokens, |own| own.tokens);
        let basis = match own {
            Some(own) => format!(
                "its median over {} job{}",
                own.count,
                if own.count == 1 { "" } else { "s" }
            ),
            None => "no jobs of its own yet, room median".into(),
        };
        let paying = account(setup, agent);
        let same = paying.is_some_and(|paying| paying.leader);
        let override_account = paying.zip(free_model).map(|(account, free)| Account {
            free,
            ..account.clone()
        });
        let paying = override_account.as_ref().or(paying);
        text.push_str(&format!(
            "\nDelegate to {agent}: ~{} tokens ({basis}), {}{} + ~{} of yours to brief and read ({}).",
            tokens(work as u64),
            if same { "your account, " } else { "" },
            share(paying, work, costs, rough, now),
            tokens(brief),
            share(leader, brief as f64, costs, rough, now)
        ));
    }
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

    #[test]
    fn without_history_it_says_so_in_one_line() {
        let text = estimate(&setup(vec![]), &[], [("codex", None)], "task", now());
        assert_eq!(text.lines().count(), 1);
        assert!(text.contains("no finished jobs"), "{text}");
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
        let setup = setup(vec![
            account("claude", Some(40.0), true),
            account("codex", Some(10.0), false),
            opencode,
        ]);
        let text = estimate(
            &setup,
            &costs,
            [("codex", None), ("opencode", None)],
            &"x".repeat(4_000),
            now(),
        );
        assert_eq!(text.lines().count(), 4, "{text}");
        assert!(
            text.contains("very low confidence: median of 3 earlier jobs"),
            "{text}"
        );
        // Room median 240k tokens over 10 min: rough rate 10% per 240k for the uncalibrated leader.
        assert!(
            text.contains("Yourself: ~240k tokens, claude ~10% of 5h, 60% left, rough rate."),
            "{text}"
        );
        // codex: median of its own 2 jobs is 170k, at 24k per percent.
        assert!(
            text.contains("Delegate to codex: ~170k tokens (its median over 2 jobs), ~7% of 5h, 90% left + ~3k of yours"),
            "{text}"
        );
        assert!(
            text.contains("Delegate to opencode: ~300k tokens (its median over 1 job), free"),
            "{text}"
        );
        assert!(
            text.contains("of yours to brief and read (<1% of 5h"),
            "{text}"
        );
    }

    #[test]
    fn confidence_grows_only_with_many_similar_jobs() {
        let similar: Vec<_> = (0..20)
            .map(|index| {
                entry(
                    "codex",
                    &index.to_string(),
                    100_000 + index * 2_000,
                    60.0,
                    10,
                )
            })
            .collect();
        let text = estimate(&setup(vec![]), &similar, [], "t", now());
        assert!(
            text.starts_with("Cost estimate (medium confidence"),
            "{text}"
        );
        assert!(
            text.contains("Yourself: ~119k tokens, account unknown."),
            "{text}"
        );
        let spread: Vec<_> = (0..20_u64)
            .map(|index| {
                entry(
                    "codex",
                    &index.to_string(),
                    10_000 * (index + 1).pow(2),
                    60.0,
                    10,
                )
            })
            .collect();
        let text = estimate(&setup(vec![]), &spread, [], "t", now());
        assert!(text.starts_with("Cost estimate (low confidence"), "{text}");
    }

    #[test]
    fn delegating_to_an_agent_on_the_leaders_account_says_so() {
        let costs = vec![entry("claude", "a", 100_000, 60.0, 10)];
        let setup = setup(vec![account("claude", Some(30.0), true)]);
        let text = estimate(&setup, &costs, [("claude", None)], "t", now());
        assert!(text.contains("Delegate to claude: ~100k tokens (its median over 1 job), your account, ~30% of 5h, 70% left + ~2k"), "{text}");
    }
}
