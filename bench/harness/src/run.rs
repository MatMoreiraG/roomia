//! Running an agent on a task, and checking the tasks themselves.

use crate::agent::{self, Agent};
use crate::check::{self, Grade};
use crate::fsutil;
use crate::proc::{self, Spec};
use crate::record::Record;
use crate::task::Task;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone)]
pub struct Options {
    /// Temporary work and check copies go under here.
    pub work_root: PathBuf,
    /// Logs go under `out_dir/logs`; results are appended by the caller.
    pub out_dir: PathBuf,
    /// Overrides each task's agent time limit, in seconds.
    pub timeout: Option<u64>,
    /// Keep the work and check copies instead of deleting them.
    pub keep: bool,
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn safe(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Runs `agent` on a fresh copy of the task's starting repository and grades
/// the result.
pub fn run_task(task: &Task, agent: &Agent, options: &Options) -> Result<Record, String> {
    let started = now_unix();
    let prompt = task.prompt()?;
    let io = |what: &str, e: std::io::Error| format!("{}: {what}: {e}", task.id);
    let scratch = fsutil::fresh_dir(&options.work_root, "run").map_err(|e| io("work dir", e))?;
    let work = scratch.join("work");
    fsutil::copy_tree(&task.repo(), &work).map_err(|e| io("copying the repo", e))?;

    let label = format!("{}-{}-{}", started, safe(agent.label()), task.id);
    let logs =
        fsutil::fresh_dir(&options.out_dir.join("logs"), &label).map_err(|e| io("log dir", e))?;

    let before = fsutil::fingerprint(&task.dir).map_err(|e| io("reading the task", e))?;
    let argv = agent.argv(&prompt);
    let (env_set, env_remove) = agent.env(&work);
    let agent_log = logs.join("agent.log");
    let outcome = proc::run(&Spec {
        argv: &argv,
        cwd: &work,
        env_set,
        env_remove,
        timeout: Duration::from_secs(options.timeout.unwrap_or(task.timeout)),
        output: &agent_log,
    });
    let after = fsutil::fingerprint(&task.dir).map_err(|e| io("reading the task", e))?;
    let tampered = before != after;
    let tokens = agent::tokens(agent.label(), &proc::read_lossy(&agent_log));

    let graded = check::grade(task, &work, &scratch.join("check"), &logs.join("check.log"));
    if !options.keep {
        let _ = fs::remove_dir_all(&scratch);
    }
    let grade = graded?;
    let mut notes = grade.notes;
    if tampered {
        notes = format!("the agent changed the task directory; {notes}");
    }
    Ok(Record {
        started_unix: started,
        agent: agent.label().to_string(),
        model: agent.model().map(str::to_string),
        task: task.id.clone(),
        kind: task.kind.clone(),
        pass: grade.pass && !tampered,
        score: if tampered { 0.0 } else { grade.score },
        agent_seconds: outcome.seconds,
        agent_error: outcome.status.error(),
        tampered,
        check_seconds: grade.seconds,
        tests_passed: grade.tests_passed,
        tests_failed: grade.tests_failed,
        notes,
        tokens,
        logs: logs.display().to_string(),
    })
}

#[derive(Debug, Clone)]
pub struct DryRun {
    pub task: String,
    /// The untouched starting repository.
    pub start: Grade,
    /// The starting repository with the reference solution laid over it.
    pub solution: Grade,
    pub problems: Vec<String>,
}

impl DryRun {
    pub fn ok(&self) -> bool {
        self.problems.is_empty()
    }
}

/// Files under `dir`, relative to it.
fn files(dir: &Path) -> Vec<PathBuf> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(root, &path, out);
            } else if let Ok(relative) = path.strip_prefix(root) {
                out.push(relative.to_path_buf());
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out
}

/// Checks a task without an agent: the starting repository must fail its
/// check and the reference solution must pass it with a full score. Also
/// checks that no hidden file is visible in the starting repository.
pub fn dry_run(task: &Task, options: &Options) -> Result<DryRun, String> {
    task.prompt()?;
    let io = |what: &str, e: std::io::Error| format!("{}: {what}: {e}", task.id);
    let scratch = fsutil::fresh_dir(&options.work_root, "dry").map_err(|e| io("work dir", e))?;
    let label = format!("{}-dry-run-{}", now_unix(), task.id);
    let logs =
        fsutil::fresh_dir(&options.out_dir.join("logs"), &label).map_err(|e| io("log dir", e))?;

    let mut problems = Vec::new();
    for hidden in files(&task.hidden()) {
        if task.repo().join(&hidden).exists() {
            problems.push(format!("hidden file {} is also in repo/", hidden.display()));
        }
    }

    let start_work = scratch.join("start");
    fsutil::copy_tree(&task.repo(), &start_work).map_err(|e| io("copying the repo", e))?;
    let start = check::grade(
        task,
        &start_work,
        &scratch.join("start-check"),
        &logs.join("start.log"),
    );

    let solution_work = scratch.join("solution");
    fsutil::copy_tree(&task.repo(), &solution_work).map_err(|e| io("copying the repo", e))?;
    fsutil::copy_tree(&task.solution(), &solution_work)
        .map_err(|e| io("copying the solution", e))?;
    let solution = check::grade(
        task,
        &solution_work,
        &scratch.join("solution-check"),
        &logs.join("solution.log"),
    );
    if !options.keep {
        let _ = fs::remove_dir_all(&scratch);
    }
    let (start, solution) = (start?, solution?);
    if start.pass {
        problems.push("the starting repository passes the check".to_string());
    }
    if !solution.pass {
        problems.push(format!("the reference solution fails: {}", solution.notes));
    } else if solution.score < 1.0 {
        problems.push(format!(
            "the reference solution scores {:.3}",
            solution.score
        ));
    }
    Ok(DryRun {
        task: task.id.clone(),
        start,
        solution,
        problems,
    })
}

/// Appends one JSON line to `path`.
pub fn append(path: &Path, record: &Record) -> Result<(), String> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let line = serde_json::to_string(record).map_err(|e| e.to_string())?;
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    writeln!(file, "{line}").map_err(|e| format!("{}: {e}", path.display()))
}
