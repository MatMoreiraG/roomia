use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
    time::Duration,
};

use anyhow::{Context, Result};
use chrono::{TimeDelta, Utc};
use clap::ValueEnum;
use roomia_core::room::{CostEntry, Room};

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
            self.roles.insert(role.clone());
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
    for ((group, _), totals) in rows {
        let mut name = match by {
            By::Job => format!(
                "{group} / {}",
                totals
                    .agents
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(",")
            ),
            By::Agent => group,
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
