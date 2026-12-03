//! A short cost summary for a finished job, set against the same agent's earlier jobs in the
//! room, so the leader can see after each call whether the agent spent as usual and note why not.

use std::collections::BTreeMap;

use crate::room::CostEntry;

/// Earlier jobs of the agent the comparison looks at, newest first.
const HISTORY: usize = 30;

#[derive(Clone, Copy, Default)]
struct JobCost {
    input: u64,
    cached: u64,
    output: u64,
    seconds: f64,
}

impl JobCost {
    fn add(&mut self, entry: &CostEntry) {
        self.input = self.input.saturating_add(entry.input_tokens);
        self.cached = self.cached.saturating_add(entry.cached_tokens);
        self.output = self.output.saturating_add(entry.output_tokens);
        self.seconds += entry.seconds;
    }
}

/// The summary for job `id`: the agent that ran it and one line comparing its cost with the
/// median of that agent's earlier jobs. `None` when the job logged no cost.
pub fn summary(costs: &[CostEntry], id: &str) -> Option<(String, String)> {
    let agent = costs
        .iter()
        .rev()
        .find(|entry| entry.job.as_deref() == Some(id))?
        .agent
        .clone();
    let mut jobs: BTreeMap<&str, (chrono::DateTime<chrono::Utc>, JobCost)> = BTreeMap::new();
    for entry in costs.iter().filter(|entry| entry.agent == agent) {
        let Some(job) = entry.job.as_deref() else {
            continue;
        };
        let (time, cost) = jobs.entry(job).or_insert((entry.time, JobCost::default()));
        *time = (*time).max(entry.time);
        cost.add(entry);
    }
    let (finished, this) = jobs.remove(id)?;
    let mut earlier: Vec<_> = jobs
        .into_values()
        .filter(|(time, _)| *time < finished)
        .collect();
    earlier.sort_by_key(|(time, _)| std::cmp::Reverse(*time));
    earlier.truncate(HISTORY);
    let mut line = format!(
        "Cost: {} input ({} cached), {} output, {}.",
        tokens(this.input),
        tokens(this.cached),
        tokens(this.output),
        duration(this.seconds)
    );
    if earlier.is_empty() {
        line.push_str(&format!(" First recorded job for {agent} in this room."));
        return Some((agent, line));
    }
    let median = |value: fn(&JobCost) -> f64| {
        let mut values: Vec<f64> = earlier.iter().map(|(_, cost)| value(cost)).collect();
        values.sort_by(f64::total_cmp);
        let middle = values.len() / 2;
        if values.len().is_multiple_of(2) {
            f64::midpoint(values[middle - 1], values[middle])
        } else {
            values[middle]
        }
    };
    let input = median(|cost| cost.input as f64);
    let output = median(|cost| cost.output as f64);
    let seconds = median(|cost| cost.seconds);
    let ratio = |value: f64, usual: f64| {
        if usual > 0.0 {
            format!("{:.1}x", value / usual)
        } else {
            "n/a".into()
        }
    };
    line.push_str(&format!(
        " {agent}'s median over {} earlier job{}: {} input, {} output, {} (this job: input {}, output {}, time {}).",
        earlier.len(),
        if earlier.len() == 1 { "" } else { "s" },
        tokens(input as u64),
        tokens(output as u64),
        duration(seconds),
        ratio(this.input as f64, input),
        ratio(this.output as f64, output),
        ratio(this.seconds, seconds),
    ));
    Some((agent, line))
}

/// What the leader is asked to do with the summary.
pub fn lesson_request(agent: &str) -> String {
    format!(
        "Note in one line what this job teaches about {agent} (input, cache reads, output and time \
         against the task) with agent_lesson; it shows on {agent}'s manual card in every room."
    )
}

pub(crate) fn tokens(count: u64) -> String {
    match count {
        0..1_000 => count.to_string(),
        1_000..1_000_000 => format!("{:.0}k", count as f64 / 1e3),
        _ => format!("{:.2}M", count as f64 / 1e6),
    }
}

fn duration(seconds: f64) -> String {
    let seconds = seconds.round() as u64;
    if seconds < 60 {
        format!("{seconds}s")
    } else {
        format!("{}m {}s", seconds / 60, seconds % 60)
    }
}

#[cfg(test)]
mod tests {
    use chrono::{TimeDelta, Utc};

    use super::*;
    use crate::adapter::CallMetrics;

    fn entry(agent: &str, job: &str, input: u64, output: u64, seconds: f64, ago: i64) -> CostEntry {
        CostEntry {
            time: Utc::now() - TimeDelta::minutes(ago),
            agent: agent.into(),
            account: None,
            role: None,
            model: None,
            effort: None,
            note: None,
            input_tokens: input,
            cached_tokens: input / 2,
            output_tokens: output,
            seconds,
            session: "s".into(),
            job: Some(job.into()),
            metrics: CallMetrics::default(),
            session_totals: None,
        }
    }

    #[test]
    fn compares_a_job_with_the_agents_earlier_jobs() {
        let costs = vec![
            entry("claude3", "a", 100_000, 2_000, 60.0, 50),
            entry("claude3", "b", 200_000, 4_000, 120.0, 40),
            entry("claude3", "b", 100_000, 0, 0.0, 39),
            entry("codex", "c", 9_000_000, 90_000, 900.0, 30),
            entry("claude3", "d", 600_000, 6_000, 370.0, 10),
            entry("claude3", "e", 12_000_000, 100_000, 1_000.0, 5),
            entry("codex", "f", 12_000_000, 100_000, 1_000.0, 5),
        ];
        let (agent, line) = summary(&costs, "d").unwrap();
        assert_eq!(agent, "claude3");
        assert!(
            line.starts_with("Cost: 600k input (300k cached), 6k output, 6m 10s."),
            "{line}"
        );
        // a = 100k, b = 300k over two calls: median 200k input, 3k output, 90 s.
        assert!(
            line.contains("claude3's median over 2 earlier jobs: 200k input, 3k output, 1m 30s"),
            "{line}"
        );
        assert!(
            line.contains("input 3.0x, output 2.0x, time 4.1x"),
            "{line}"
        );
        let (_, first) = summary(&costs, "c").unwrap();
        assert!(first.contains("First recorded job for codex"), "{first}");
        assert!(summary(&costs, "missing").is_none());
    }
}
