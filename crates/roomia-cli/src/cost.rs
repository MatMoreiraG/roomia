use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fmt::Write,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, NaiveTime, TimeDelta, Utc};
use clap::ValueEnum;
use roomia_core::{
    cost_summary::tokens,
    leader_usage::{self, Entry},
    names::Names,
    room::{CostEntry, Room},
    usage::{self, Owners, Report, Spans, Tally},
};

/// How one room's table is grouped.
#[derive(Clone, Copy, ValueEnum)]
pub enum By {
    Job,
    Agent,
}

/// `--by` as typed: `job` and `agent` for one room, `room` and `account` with `--all-rooms`.
#[derive(Clone, Copy, ValueEnum)]
pub enum CostBy {
    Job,
    Agent,
    Room,
    Account,
}

/// How the all-rooms table is grouped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupBy {
    Room,
    Account,
}

impl CostBy {
    pub fn in_room(by: Option<Self>) -> Result<By> {
        match by {
            None | Some(Self::Job) => Ok(By::Job),
            Some(Self::Agent) => Ok(By::Agent),
            Some(Self::Room | Self::Account) => {
                bail!("--by room and --by account need --all-rooms")
            }
        }
    }

    pub fn across_rooms(by: Option<Self>) -> Result<GroupBy> {
        match by {
            None | Some(Self::Room) => Ok(GroupBy::Room),
            Some(Self::Account) => Ok(GroupBy::Account),
            Some(Self::Job | Self::Agent) => bail!("--all-rooms groups --by room or account"),
        }
    }
}

/// The tokens of `rooms` (name and folder), jobs and ended leader sessions together, over the
/// last 24 hours and all time.
pub fn all_rooms_table(rooms: &[(String, PathBuf)], by: GroupBy) -> String {
    let sessions = leader_usage::sessions_dir().ok();
    let report = usage::build(rooms, Utc::now(), sessions.as_deref(), &Owners::load());
    report_table(&report, by)
}

fn report_table(report: &Report, by: GroupBy) -> String {
    let (label, rows): (_, Vec<(String, Spans)>) = match by {
        GroupBy::Room => (
            "Room",
            report
                .rooms
                .iter()
                .map(|room| (room.name.clone(), room.usage.total()))
                .collect(),
        ),
        GroupBy::Account => (
            "Account",
            report
                .accounts
                .iter()
                .map(|row| {
                    let name = match &row.account {
                        Some(account) if *account == row.agent => account.clone(),
                        Some(account) => format!("{account} ({})", row.agent),
                        None => format!("Unknown account ({})", row.agent),
                    };
                    (name, row.usage.total())
                })
                .collect(),
        ),
    };
    let width = rows
        .iter()
        .map(|(name, _)| name.chars().count())
        .max()
        .unwrap_or(0)
        .max(18);
    let text = |tally: Tally| {
        tally.render("Unknown", "None recorded", |tokens| {
            format!("{tokens} + unknown")
        })
    };
    let line =
        |name: &str, day: &str, all: &str| format!("{name:<width$} {day:>16} {all:>16}\n");
    let mut output = line(label, "24h", "All time");
    let total = ("TOTAL".to_owned(), report.total.total());
    for (name, spans) in rows.iter().chain([&total]) {
        output.push_str(&line(name, &text(spans.day), &text(spans.all)));
    }
    if report.unread_rooms > 0 {
        output.push_str(&format!(
            "\nRooms not read in full: {}. Their tokens may be missing above.\n",
            report.unread_rooms
        ));
    }
    output
}

#[derive(Default)]
struct Totals {
    agents: BTreeSet<String>,
    roles: BTreeSet<String>,
    read: u64,
    cached: u64,
    written: u64,
    start: Option<u64>,
    end: Option<u64>,
    steps: Option<u64>,
}

impl Totals {
    fn add(&mut self, entry: &CostEntry) {
        self.agents.insert(entry.agent.clone());
        if let Some(role) = &entry.role {
            self.roles
                .insert(roomia_core::roles::current_name(role).to_owned());
        }
        self.read = self.read.saturating_add(entry.input_tokens);
        self.cached = self.cached.saturating_add(entry.cached_tokens);
        self.written = self.written.saturating_add(entry.output_tokens);
        self.start = self.start.or(entry.metrics.context_start);
        self.end = entry.metrics.context_end.or(self.end);
        if let Some(steps) = entry.metrics.steps {
            let total = self.steps.get_or_insert(0);
            *total = total.saturating_add(steps);
        }
    }

    fn write(&self, output: &mut String, name: &str, show_context: bool) -> std::fmt::Result {
        let number = |value: Option<u64>| value.map_or_else(|| "-".into(), |v| v.to_string());
        let context = if show_context && (self.start.is_some() || self.end.is_some()) {
            format!("{}->{}", number(self.start), number(self.end))
        } else {
            "-".into()
        };
        writeln!(
            output,
            "{name:<18} {:>12} {:>12} {:>10} {context:>21} {:>5}",
            self.read,
            self.cached,
            self.written,
            number(self.steps)
        )
    }
}

pub fn table(room: &Room, since: Option<Duration>, by: By) -> Result<String> {
    let mut output = named_table(room, since, by, &Names::load())?;
    output.push_str(&leader_section(Utc::now()));
    Ok(output)
}

fn named_table(room: &Room, since: Option<Duration>, by: By, names: &Names) -> Result<String> {
    let cutoff = since
        .map(|duration| {
            Utc::now()
                .checked_sub_signed(TimeDelta::from_std(duration)?)
                .context("--since is outside the supported date range")
        })
        .transpose()?;
    let mut rows = BTreeMap::<_, Totals>::new();
    let mut total = Totals::default();
    for (index, entry) in room.cost_history()?.into_iter().enumerate() {
        if cutoff.is_some_and(|cutoff| entry.time < cutoff) {
            continue;
        }
        let key = match by {
            By::Agent => {
                // Historical account rows used the adapter as the agent.
                let name = if crate::Agent::parse(&entry.agent).is_ok() {
                    entry.account.as_ref().unwrap_or(&entry.agent)
                } else {
                    &entry.agent
                };
                (name.clone(), 0)
            }
            By::Job => (
                entry.job.clone().unwrap_or_else(|| "-".into()),
                if entry.job.is_some() { 0 } else { index },
            ),
        };
        rows.entry(key).or_default().add(&entry);
        total.add(&entry);
    }

    let label = match by {
        By::Job => "Job / Agent (Role)",
        By::Agent => "Agent",
    };
    let mut output = format!(
        "{label:<18} {:>12} {:>12} {:>10} {:>21} {:>5}\n",
        "Read", "Cached", "Written", "Context start->end", "Steps"
    );
    // Rows stay grouped by id, so a renamed account keeps its history; they show its new name.
    for ((group, _), totals) in rows {
        let mut name = match by {
            By::Job => format!(
                "{group} / {}",
                totals
                    .agents
                    .iter()
                    .map(|agent| names.show(agent))
                    .collect::<Vec<_>>()
                    .join(",")
            ),
            By::Agent => names.show(&group).to_owned(),
        };
        if !totals.roles.is_empty() {
            name.push_str(&format!(
                " ({})",
                totals.roles.iter().cloned().collect::<Vec<_>>().join(", ")
            ));
        }
        totals.write(&mut output, &name, true)?;
    }
    total.write(&mut output, "TOTAL", false)?;
    Ok(output)
}

#[derive(Default)]
struct LeaderTotals {
    input: u64,
    cache_read: u64,
    output: u64,
}

fn add_leader_tokens(totals: &mut LeaderTotals, entry: &Entry) {
    totals.input = totals.input.saturating_add(entry.tokens.input_tokens);
    totals.cache_read = totals
        .cache_read
        .saturating_add(entry.tokens.cache_read_input_tokens);
    totals.output = totals.output.saturating_add(entry.tokens.output_tokens);
}

/// `(today, last 7 days)` token sums over `entries`, or `None` when there are no entries.
fn leader_windows(entries: &[Entry], now: DateTime<Utc>) -> Option<(LeaderTotals, LeaderTotals)> {
    if entries.is_empty() {
        return None;
    }
    let today = now.date_naive().and_time(NaiveTime::MIN).and_utc();
    let week = now - TimeDelta::days(7);
    let mut day = LeaderTotals::default();
    let mut seven = LeaderTotals::default();
    for entry in entries {
        let Some(at) = DateTime::from_timestamp(entry.updated_at, 0) else {
            continue;
        };
        if at < week || at > now {
            continue;
        }
        add_leader_tokens(&mut seven, entry);
        if at >= today {
            add_leader_tokens(&mut day, entry);
        }
    }
    Some((day, seven))
}

fn leader_path() -> Option<PathBuf> {
    let home = env::var_os("HOME").map(PathBuf::from);
    if home.is_none()
        && !env::var_os("XDG_CACHE_HOME").is_some_and(|dir| Path::new(&dir).is_absolute())
    {
        return None;
    }
    Some(leader_usage::path(
        home.as_deref().unwrap_or_else(|| Path::new("")),
    ))
}

/// A "Leader" section with the leader's own recorded tokens, today and the last 7 days.
/// Prints nothing when `leader-usage.jsonl` has no entries.
fn leader_section(now: DateTime<Utc>) -> String {
    let Some(path) = leader_path() else {
        return String::new();
    };
    let Some((today, week)) = leader_windows(&leader_usage::load(&path), now) else {
        return String::new();
    };
    let line = |label: &str, totals: &LeaderTotals| {
        format!(
            "  {label:<7} {:>8} {:>10} {:>8}\n",
            tokens(totals.input),
            tokens(totals.cache_read),
            tokens(totals.output),
        )
    };
    format!(
        "\nLeader\n  {:<7} {:>8} {:>10} {:>8}\n{}{}",
        "",
        "input",
        "cache read",
        "output",
        line("today", &today),
        line("7 days", &week),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeDelta;

    fn entry(
        agent: &str,
        account: Option<&str>,
        input: u64,
        cached: u64,
        output: u64,
        time: chrono::DateTime<Utc>,
    ) -> CostEntry {
        CostEntry {
            time,
            agent: agent.into(),
            account: account.map(Into::into),
            role: None,
            model: None,
            effort: None,
            note: None,
            input_tokens: input,
            cached_tokens: cached,
            output_tokens: output,
            seconds: 0.0,
            session: "test-session".into(),
            job: Some("test-job".into()),
            metrics: Default::default(),
            session_totals: None,
        }
    }

    #[test]
    fn groups_and_sums_per_agent_rows() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let _state = crate::temp_state();
        let room = Room::init(dir.path())?;
        let now = Utc::now();
        room.log_cost(entry("codex", None, 100, 20, 10, now))?;
        room.log_cost(entry("codex", None, 50, 5, 8, now))?;
        room.log_cost(entry("claude", None, 30, 7, 4, now))?;

        let output = named_table(&room, None, By::Agent, &Names::default())?;

        assert!(output.lines().any(|line| {
            line.starts_with("claude")
                && line.contains("30")
                && line.contains("7")
                && line.contains("4")
        }));
        assert!(output.lines().any(|line| {
            line.starts_with("codex")
                && line.contains("150")
                && line.contains("25")
                && line.contains("18")
        }));
        Ok(())
    }

    #[test]
    fn account_field_creates_a_separate_agent_row() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let _state = crate::temp_state();
        let room = Room::init(dir.path())?;
        let now = Utc::now();
        room.log_cost(entry("codex", Some("work"), 80, 10, 12, now))?;
        room.log_cost(entry("codex", Some("personal"), 40, 5, 6, now))?;

        let output = named_table(&room, None, By::Agent, &Names::default())?;

        assert!(output.lines().any(|line| line.starts_with("work")));
        let renamed = named_table(
            &room,
            None,
            By::Agent,
            &Names::from_pairs([("work", "job"), ("personal", "mine")]),
        )?;
        // History recorded under the id shows the name chosen later.
        assert!(renamed.lines().any(|line| line.starts_with("job ")));
        assert!(renamed.lines().any(|line| line.starts_with("mine ")));
        assert!(!renamed.lines().any(|line| line.starts_with("work")));
        assert!(output.lines().any(|line| line.starts_with("personal")));
        assert!(!output.lines().any(|line| line.starts_with("codex")));
        Ok(())
    }

    #[test]
    fn adds_a_total_row_across_all_entries() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let _state = crate::temp_state();
        let room = Room::init(dir.path())?;
        let now = Utc::now();
        room.log_cost(entry("codex", None, 100, 20, 10, now))?;
        room.log_cost(entry("claude", None, 30, 7, 4, now))?;

        let output = named_table(&room, None, By::Agent, &Names::default())?;

        assert!(output.lines().any(|line| {
            line.starts_with("TOTAL")
                && line.contains("130")
                && line.contains("27")
                && line.contains("14")
        }));
        Ok(())
    }

    #[test]
    fn since_excludes_entries_before_the_cutoff() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let _state = crate::temp_state();
        let room = Room::init(dir.path())?;
        let now = Utc::now();
        room.log_cost(entry("codex", None, 999, 99, 99, now - TimeDelta::hours(2)))?;
        room.log_cost(entry(
            "claude",
            None,
            30,
            7,
            4,
            now - TimeDelta::minutes(30),
        ))?;

        let output = named_table(
            &room,
            Some(Duration::from_secs(60 * 60)),
            By::Agent,
            &Names::default(),
        )?;

        assert!(!output.lines().any(|line| line.starts_with("codex")));
        assert!(output.lines().any(|line| line.starts_with("claude")));
        assert!(output.lines().any(|line| {
            line.starts_with("TOTAL")
                && line.contains("30")
                && line.contains("7")
                && line.contains("4")
        }));
        Ok(())
    }

    fn leader_entry(session: &str, input: u64, cache_read: u64, output: u64, at: &str) -> Entry {
        Entry {
            session_id: session.into(),
            adapter: "claude".into(),
            account_key: "default".into(),
            room_key: None,
            tokens: leader_usage::TokenTotals {
                input_tokens: input,
                cache_read_input_tokens: cache_read,
                cache_creation_input_tokens: 0,
                output_tokens: output,
            },
            updated_at: DateTime::parse_from_rfc3339(at).unwrap().timestamp(),
        }
    }

    #[test]
    fn all_rooms_table_groups_by_room_or_account_and_keeps_unknown() {
        let recorded = Tally {
            tokens: 1_500,
            recorded: true,
            unknown: false,
        };
        let lost = Tally {
            unknown: true,
            ..Tally::default()
        };
        let spans = |day, all| usage::Split {
            leader: Spans::default(),
            jobs: Spans {
                day,
                week: day,
                all,
            },
        };
        let report = Report {
            total: spans(
                lost,
                Tally {
                    unknown: true,
                    ..recorded
                },
            ),
            rooms: vec![usage::RoomFigures {
                name: "project".into(),
                path: PathBuf::new(),
                usage: spans(lost, recorded),
            }],
            accounts: vec![usage::AccountFigures {
                account: None,
                agent: "codex".into(),
                usage: spans(Tally::default(), recorded),
            }],
            unread_rooms: 1,
        };

        let rooms = report_table(&report, GroupBy::Room);
        let row = |table: &str, start: &str| {
            table
                .lines()
                .find(|line| line.starts_with(start))
                .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        };
        assert_eq!(
            row(&rooms, "project").as_deref(),
            Some("project Unknown 1.5K")
        );
        assert_eq!(
            row(&rooms, "TOTAL").as_deref(),
            Some("TOTAL Unknown 1.5K + unknown")
        );
        assert!(rooms.contains("Rooms not read in full: 1."));

        let accounts = report_table(&report, GroupBy::Account);
        assert_eq!(
            row(&accounts, "Unknown account").as_deref(),
            Some("Unknown account (codex) None recorded 1.5K")
        );
    }

    #[test]
    fn by_is_checked_against_the_scope() {
        assert!(matches!(CostBy::in_room(None), Ok(By::Job)));
        assert!(CostBy::in_room(Some(CostBy::Room)).is_err());
        assert_eq!(CostBy::across_rooms(None).unwrap(), GroupBy::Room);
        assert!(CostBy::across_rooms(Some(CostBy::Agent)).is_err());
    }

    #[test]
    fn leader_windows_sum_today_and_the_last_7_days() {
        let now = DateTime::parse_from_rfc3339("2026-12-19T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let entries = vec![
            // Today: counts in both windows.
            leader_entry("s1", 100, 1_000, 10, "2026-12-19T08:00:00Z"),
            // Inside the last 7 days but before today: counts in the week only.
            leader_entry("s2", 200, 2_000, 20, "2026-12-17T12:00:00Z"),
            // Older than 7 days: counts in neither.
            leader_entry("s3", 9_999, 9_999, 9_999, "2026-12-01T12:00:00Z"),
        ];

        let (today, week) = leader_windows(&entries, now).unwrap();

        assert_eq!(
            (today.input, today.cache_read, today.output),
            (100, 1_000, 10)
        );
        assert_eq!((week.input, week.cache_read, week.output), (300, 3_000, 30));
        assert!(leader_windows(&[], now).is_none());
    }

    #[test]
    fn leader_windows_skip_future_and_invalid_timestamps_and_keep_the_cutoff() {
        let now = DateTime::parse_from_rfc3339("2026-12-19T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let mut entries = vec![
            leader_entry("now", 1, 10, 100, "2026-12-19T12:00:00Z"),
            leader_entry("cutoff", 2, 20, 200, "2026-12-12T12:00:00Z"),
            leader_entry("too-old", 4, 40, 400, "2026-12-12T11:59:59Z"),
            leader_entry("next-second", 8, 80, 800, "2026-12-19T12:00:01Z"),
            leader_entry("next-day", 16, 160, 1_600, "2026-12-20T12:00:00Z"),
        ];
        for updated_at in [i64::MIN, i64::MAX] {
            let mut invalid = leader_entry("invalid", 32, 320, 3_200, "2026-12-19T12:00:00Z");
            invalid.updated_at = updated_at;
            entries.push(invalid);
        }

        let (today, week) = leader_windows(&entries, now).unwrap();

        assert_eq!((today.input, today.cache_read, today.output), (1, 10, 100));
        assert_eq!((week.input, week.cache_read, week.output), (3, 30, 300));
    }
}
