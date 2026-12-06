use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
    time::Duration,
};

use anyhow::{Context, Result};
use chrono::{TimeDelta, Utc};
use clap::ValueEnum;
use roomia_core::{
    names::Names,
    room::{CostEntry, Room},
};

#[derive(Clone, Copy, ValueEnum)]
pub enum By {
    Job,
    Agent,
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
    named_table(room, since, by, &Names::load())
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
}
