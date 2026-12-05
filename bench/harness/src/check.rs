//! Grading a finished work copy with the task's hidden check.

use crate::fsutil;
use crate::proc::{self, Spec, Status};
use crate::task::Task;
use std::path::Path;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq)]
pub struct Grade {
    pub pass: bool,
    /// From 0 to 1: a `BENCH_SCORE=` line printed by the check if there is
    /// one, otherwise the share of tests that passed.
    pub score: f64,
    pub tests_passed: u64,
    pub tests_failed: u64,
    pub notes: String,
    pub seconds: f64,
}

/// Copies `work` into `check_dir`, puts back the task's protected files,
/// adds the hidden files and runs the check commands there. Command output
/// goes to `log`.
pub fn grade(task: &Task, work: &Path, check_dir: &Path, log: &Path) -> Result<Grade, String> {
    let io = |e: std::io::Error| format!("{}: preparing the check: {e}", task.id);
    fsutil::copy_tree(work, check_dir).map_err(io)?;
    fsutil::restore(&task.repo(), check_dir, &task.check.restore).map_err(io)?;
    fsutil::copy_tree(&task.hidden(), check_dir).map_err(io)?;

    let budget = Duration::from_secs(task.check.timeout);
    let mut used = 0.0;
    let mut output = String::new();
    let mut failure = None;
    let part = log.with_extension("part");
    for argv in &task.check.commands {
        let left = budget.saturating_sub(Duration::from_secs_f64(used));
        let outcome = proc::run(&Spec {
            argv,
            cwd: check_dir,
            env_set: vec![
                (
                    "CARGO_TARGET_DIR".into(),
                    check_dir.join("target").display().to_string(),
                ),
                ("CARGO_TERM_COLOR".into(), "never".into()),
            ],
            env_remove: vec!["RUSTFLAGS".into(), "CARGO_BUILD_TARGET_DIR".into()],
            timeout: left,
            output: &part,
        });
        used += outcome.seconds;
        output.push_str(&format!("$ {}\n", argv.join(" ")));
        output.push_str(&proc::read_lossy(&part));
        if let Some(error) = outcome.status.error() {
            output.push_str(&format!("[{error}]\n"));
            if failure.is_none() {
                failure = Some(match outcome.status {
                    Status::TimedOut => format!("check timed out after {}s", task.check.timeout),
                    _ => format!("`{}` failed: {error}", argv.join(" ")),
                });
            }
            if outcome.status == Status::TimedOut {
                break;
            }
        }
    }
    let _ = std::fs::remove_file(&part);
    std::fs::write(log, &output).map_err(|e| format!("{}: {e}", log.display()))?;

    let summary = summarize(&output);
    let pass = failure.is_none();
    let score = match summary.score {
        Some(score) => score.clamp(0.0, 1.0),
        None if summary.passed + summary.failed > 0 => {
            summary.passed as f64 / (summary.passed + summary.failed) as f64
        }
        None => 0.0,
    };
    let mut notes = format!(
        "{} of {} tests passed",
        summary.passed,
        summary.passed + summary.failed
    );
    if let Some(failure) = failure {
        notes.push_str(&format!("; {failure}"));
    }
    if !summary.failing.is_empty() {
        notes.push_str(&format!("; failing: {}", summary.failing.join(", ")));
    }
    Ok(Grade {
        pass,
        score,
        tests_passed: summary.passed,
        tests_failed: summary.failed,
        notes,
        seconds: used,
    })
}

#[derive(Debug, Default, PartialEq)]
pub struct Summary {
    pub passed: u64,
    pub failed: u64,
    pub score: Option<f64>,
    /// Up to five failing test names.
    pub failing: Vec<String>,
}

/// Reads libtest summaries (`test result: ... N passed; M failed; ...`),
/// failing test lines and the last `BENCH_SCORE=` line.
pub fn summarize(output: &str) -> Summary {
    let mut summary = Summary::default();
    for line in output.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("test result: ") {
            for part in rest.split(';') {
                let mut words = part.split_whitespace().rev();
                let (Some(label), Some(count)) = (words.next(), words.next()) else {
                    continue;
                };
                let Ok(count) = count.parse::<u64>() else {
                    continue;
                };
                match label {
                    "passed" => summary.passed += count,
                    "failed" => summary.failed += count,
                    _ => {}
                }
            }
        } else if let Some(rest) = line.strip_prefix("BENCH_SCORE=") {
            summary.score = rest.trim().parse().ok().filter(|s: &f64| s.is_finite());
        } else if let Some(name) = line
            .strip_prefix("test ")
            .and_then(|l| l.strip_suffix(" ... FAILED"))
            && summary.failing.len() < 5
        {
            summary.failing.push(name.to_string());
        }
    }
    summary
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_libtest_output() {
        let output = "running 3 tests\ntest a ... ok\ntest b ... FAILED\n\
            test result: FAILED. 2 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n\
            test result: ok. 4 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.00s\n";
        let summary = summarize(output);
        assert_eq!(summary.passed, 6);
        assert_eq!(summary.failed, 1);
        assert_eq!(summary.failing, vec!["b".to_string()]);
        assert_eq!(summary.score, None);
    }

    #[test]
    fn last_score_line_wins_and_bad_ones_are_ignored() {
        assert_eq!(
            summarize("BENCH_SCORE=0.5\nBENCH_SCORE=0.833\n").score,
            Some(0.833)
        );
        assert_eq!(summarize("BENCH_SCORE=NaN\n").score, None);
        assert_eq!(summarize("BENCH_SCORE=high\n").score, None);
    }
}
