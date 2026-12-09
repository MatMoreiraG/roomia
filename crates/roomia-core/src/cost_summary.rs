//! A short cost summary for a finished job, set against the same agent's earlier jobs in the
//! room, so the leader can see after each call whether the agent spent as usual and note why not.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{adapter::Usage, room::CostEntry};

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

pub(crate) struct Comparison {
    pub agent: String,
    cost: JobCost,
    history: usize,
    median: (f64, f64, f64),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct MedianComparison {
    pub earlier_jobs: usize,
    pub input_ratio: Option<f64>,
    pub output_ratio: Option<f64>,
    pub time_ratio: Option<f64>,
}

impl MedianComparison {
    pub(crate) fn outliers(&self) -> impl Iterator<Item = &'static str> {
        [
            (
                self.input_ratio,
                "Input tokens far from this agent's median.",
            ),
            (
                self.output_ratio,
                "Output tokens far from this agent's median.",
            ),
            (
                self.time_ratio,
                "Adapter time far from this agent's median.",
            ),
        ]
        .into_iter()
        .filter_map(|(ratio, text)| {
            ratio
                .is_some_and(|ratio| ratio <= 0.5 || ratio >= 2.0)
                .then_some(text)
        })
    }
}

/// Compare the last logged agent's costs for this job to that agent's earlier jobs.
pub(crate) fn compare(costs: &[CostEntry], id: &str) -> Option<Comparison> {
    compare_with_history(costs, id, |_| true)
}

pub(crate) fn compare_with_history(
    costs: &[CostEntry],
    id: &str,
    include: impl Fn(&str) -> bool,
) -> Option<Comparison> {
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
        .into_iter()
        .filter(|(_, (time, _))| *time < finished)
        .collect();
    earlier.sort_by_key(|(_, (time, _))| std::cmp::Reverse(*time));
    let earlier: Vec<_> = earlier
        .into_iter()
        .filter(|(id, _)| include(id))
        .take(HISTORY)
        .map(|(_, (_, cost))| cost)
        .collect();
    let median = |value: fn(&JobCost) -> f64| {
        let mut values: Vec<f64> = earlier.iter().map(value).collect();
        values.sort_by(f64::total_cmp);
        let middle = values.len() / 2;
        if values.is_empty() {
            0.0
        } else if values.len().is_multiple_of(2) {
            f64::midpoint(values[middle - 1], values[middle])
        } else {
            values[middle]
        }
    };
    Some(Comparison {
        agent,
        cost: this,
        history: earlier.len(),
        median: (
            median(|cost| cost.input as f64),
            median(|cost| cost.output as f64),
            median(|cost| cost.seconds),
        ),
    })
}

/// The agent that ran the job and its cost against that agent's earlier jobs.
pub fn summary(costs: &[CostEntry], id: &str) -> Option<(String, String)> {
    let comparison = compare(costs, id)?;
    let line = comparison.summary();
    Some((comparison.agent, line))
}

fn ratio(value: f64, usual: f64) -> String {
    if usual > 0.0 {
        format!("{:.1}x", value / usual)
    } else {
        "n/a".into()
    }
}

impl Comparison {
    pub(crate) fn summary(&self) -> String {
        let Self {
            agent,
            cost,
            history,
            median: (input, output, seconds),
        } = self;
        let mut line = format!(
            "Cost: {} input ({} cached), {} output, {}.",
            tokens(cost.input),
            tokens(cost.cached),
            tokens(cost.output),
            duration(cost.seconds)
        );
        if *history == 0 {
            line.push_str(&format!(" First recorded job for {agent} in this room."));
        } else {
            line.push_str(&format!(
                " {agent}'s median over {history} earlier job{}: {} input, {} output, {} (this job: input {}, output {}, time {}).",
                if *history == 1 { "" } else { "s" },
                tokens(*input as u64), tokens(*output as u64), duration(*seconds),
                ratio(cost.input as f64, *input), ratio(cost.output as f64, *output),
                ratio(cost.seconds, *seconds),
            ));
        }
        line
    }

    pub(crate) fn usage(&self) -> Usage {
        Usage {
            input_tokens: self.cost.input,
            cached_tokens: self.cost.cached,
            output_tokens: self.cost.output,
        }
    }

    pub(crate) fn median_ratios(&self) -> Option<MedianComparison> {
        let (input, output, seconds) = self.median;
        let compare = |value: f64, median| (median > 0.0).then(|| value / median);
        (self.history > 0).then(|| MedianComparison {
            earlier_jobs: self.history,
            input_ratio: compare(self.cost.input as f64, input),
            output_ratio: compare(self.cost.output as f64, output),
            time_ratio: compare(self.cost.seconds, seconds),
        })
    }
}

pub(crate) fn tokens(count: u64) -> String {
    match count {
        0..1_000 => count.to_string(),
        1_000..1_000_000 => format!("{:.0}k", count as f64 / 1e3),
        _ => format!("{:.2}M", count as f64 / 1e6),
    }
}

pub(crate) fn duration(seconds: f64) -> String {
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
        let comparison = compare(&costs, "d").unwrap();
        let line = comparison.summary();
        assert_eq!(comparison.agent, "claude3");
        assert_eq!(comparison.usage().input_tokens, 600_000);
        assert_eq!(comparison.usage().cached_tokens, 300_000);
        assert_eq!(comparison.usage().output_tokens, 6_000);
        let median = comparison.median_ratios().unwrap();
        assert_eq!(median.input_ratio, Some(3.0));
        assert_eq!(median.output_ratio, Some(2.0));
        assert_eq!(median.outliers().count(), 3);
        // The median is the agent's own (codex jobs are left out), and the text says so.
        assert!(
            median
                .outliers()
                .all(|text| text.ends_with("far from this agent's median.")),
            "{:?}",
            median.outliers().collect::<Vec<_>>()
        );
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
        let first = compare(&costs, "c").unwrap().summary();
        assert!(first.contains("First recorded job for codex"), "{first}");
        assert!(compare(&costs, "missing").is_none());
    }
}
