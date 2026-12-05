//! Summaries of `results.jsonl` as Markdown tables.

use crate::record::Record;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

/// Reads records from JSON-lines files. Returns the records and how many
/// lines could not be read.
pub fn load(paths: &[&Path]) -> Result<(Vec<Record>, usize), String> {
    let mut records = Vec::new();
    let mut bad = 0;
    for path in paths {
        let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            match serde_json::from_str::<Record>(line) {
                Ok(record) => records.push(record),
                Err(_) => bad += 1,
            }
        }
    }
    Ok((records, bad))
}

fn who(record: &Record) -> String {
    match &record.model {
        Some(model) => format!("{} ({model})", record.agent),
        None => record.agent.clone(),
    }
}

fn median(values: &mut [f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.sort_by(f64::total_cmp);
    let mid = values.len() / 2;
    if values.len() % 2 == 1 {
        values[mid]
    } else {
        (values[mid - 1] + values[mid]) / 2.0
    }
}

fn tokens(total: Option<u64>) -> String {
    match total {
        None => "-".to_string(),
        Some(n) if n >= 10_000 => format!("{}k", n / 1000),
        Some(n) => n.to_string(),
    }
}

fn sum(values: impl Iterator<Item = Option<u64>>) -> Option<u64> {
    values.fold(None, |acc, v| match v {
        Some(v) => Some(acc.unwrap_or(0) + v),
        None => acc,
    })
}

/// Renders an agent table and a task-by-agent table.
pub fn render(records: &[Record]) -> String {
    if records.is_empty() {
        return "No results.\n".to_string();
    }
    let mut by_agent: BTreeMap<String, Vec<&Record>> = BTreeMap::new();
    let mut by_task: BTreeMap<String, BTreeMap<String, Vec<&Record>>> = BTreeMap::new();
    for record in records {
        by_agent.entry(who(record)).or_default().push(record);
        by_task
            .entry(record.task.clone())
            .or_default()
            .entry(who(record))
            .or_default()
            .push(record);
    }

    let mut out = String::from("## Agents\n\n");
    out.push_str("| Agent | Runs | Passed | Mean score | Agent time, median / max | Tokens in / out | Agent errors | Tampered |\n");
    out.push_str("|---|---:|---:|---:|---|---|---:|---:|\n");
    for (agent, runs) in &by_agent {
        let passed = runs.iter().filter(|r| r.pass).count();
        let mean = runs.iter().map(|r| r.score).sum::<f64>() / runs.len() as f64;
        let mut times: Vec<f64> = runs.iter().map(|r| r.agent_seconds).collect();
        let max = times.iter().copied().fold(0.0, f64::max);
        let median = median(&mut times);
        let input = sum(runs.iter().map(|r| r.tokens.input));
        let output = sum(runs.iter().map(|r| r.tokens.output));
        let errors = runs.iter().filter(|r| r.agent_error.is_some()).count();
        let tampered = runs.iter().filter(|r| r.tampered).count();
        out.push_str(&format!(
            "| {agent} | {} | {passed} | {mean:.2} | {median:.0} s / {max:.0} s | {} / {} | {errors} | {tampered} |\n",
            runs.len(),
            tokens(input),
            tokens(output),
        ));
    }

    let agents: Vec<&String> = by_agent.keys().collect();
    out.push_str("\n## Tasks\n\nEach cell: passed runs / runs (mean score).\n\n| Task |");
    for agent in &agents {
        out.push_str(&format!(" {agent} |"));
    }
    out.push_str("\n|---|");
    out.push_str(&"---|".repeat(agents.len()));
    out.push('\n');
    for (task, cells) in &by_task {
        out.push_str(&format!("| {task} |"));
        for agent in &agents {
            match cells.get(*agent) {
                Some(runs) => {
                    let passed = runs.iter().filter(|r| r.pass).count();
                    let mean = runs.iter().map(|r| r.score).sum::<f64>() / runs.len() as f64;
                    out.push_str(&format!(" {passed}/{} ({mean:.2}) |", runs.len()));
                }
                None => out.push_str(" - |"),
            }
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::Tokens;

    fn record(
        agent: &str,
        model: Option<&str>,
        task: &str,
        pass: bool,
        score: f64,
        seconds: f64,
    ) -> Record {
        Record {
            started_unix: 0,
            agent: agent.into(),
            model: model.map(Into::into),
            task: task.into(),
            kind: "k".into(),
            pass,
            score,
            agent_seconds: seconds,
            agent_error: None,
            tampered: false,
            check_seconds: 1.0,
            tests_passed: 1,
            tests_failed: 0,
            notes: String::new(),
            tokens: Tokens {
                input: Some(20_000),
                cached: None,
                output: Some(300),
            },
            logs: String::new(),
        }
    }

    #[test]
    fn groups_by_agent_and_model() {
        let records = vec![
            record("codex", Some("m"), "01-a", true, 1.0, 10.0),
            record("codex", Some("m"), "02-b", false, 0.5, 30.0),
            record("codex", Some("m"), "02-b", true, 1.0, 20.0),
            record("fake", None, "01-a", false, 0.0, 1.0),
        ];
        let table = render(&records);
        assert!(
            table.contains("| codex (m) | 3 | 2 | 0.83 | 20 s / 30 s | 60k / 900 | 0 | 0 |"),
            "{table}"
        );
        assert!(
            table.contains("| fake | 1 | 0 | 0.00 | 1 s / 1 s | 20k / 300 | 0 | 0 |"),
            "{table}"
        );
        assert!(
            table.contains("| 01-a | 1/1 (1.00) | 0/1 (0.00) |"),
            "{table}"
        );
        assert!(table.contains("| 02-b | 1/2 (0.75) | - |"), "{table}");
    }

    #[test]
    fn empty() {
        assert_eq!(render(&[]), "No results.\n");
    }
}
