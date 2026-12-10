//! The check gate (issue 88): a writing job only finishes once the room's check passes in its
//! own checkout.
//!
//! The check is the `[tests]` plan for the paths the job changed (fmt, clippy and the tests of
//! the touched crates, as the room configures them). Roomia runs it itself, outside the agent's
//! sandbox, under the same test sandbox the merge queue uses. A failing command runs once more
//! before it counts, because some tests are flaky under load (#39). After two failures in a row
//! roomia resumes the agent's session with a short digest of the failures, within the `[check]`
//! limits; any limit hit returns the job blocked with the digest.

use std::{
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::Result;
use serde::Serialize;
use serde_json::Value;

use crate::{
    action_cost,
    call_policy::RoomPolicy,
    estimates::Estimates,
    platform,
    room::Room,
    test_runner::{self, RunOpts, TestOutcome, TestState},
    trust,
};

/// Output lines kept per command for parsing; the digest keeps far fewer.
const PARSE_LINES: usize = 400;
/// The digest lists at most this many failures.
pub const MAX_FAILURES: usize = 10;
/// The digest never runs longer than this many characters.
pub const DIGEST_CHARS: usize = 1500;
/// A digest line is cut at this many characters.
const LINE_CHARS: usize = 200;

/// Adapters whose headless CLI can resume a session by id.
const RESUMABLE: [&str; 7] = [
    "claude", "codex", "opencode", "copilot", "agy", "cursor", "devin",
];

/// One run of the check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckRun {
    Passed {
        on_retry: bool,
        commands: usize,
    },
    /// Failed twice in a row (or timed out); the digest is what the agent and the leader see.
    Failed {
        digest: String,
    },
    /// The check did not run; the reason says why. The merge queue still tests the job.
    Skipped(String),
}

/// Runs the room's check for `changed` in `checkout`. `retry_failed` is always on: only a
/// command that fails twice in a row counts.
pub fn run(
    room: &Room,
    policy: &RoomPolicy,
    checkout: &Path,
    changed: &[PathBuf],
    error_lines: usize,
    cancelled: impl Fn() -> bool,
) -> CheckRun {
    from_outcome(
        &run_outcome(room, policy, checkout, changed, cancelled),
        error_lines,
    )
}

pub(crate) fn run_outcome(
    room: &Room,
    policy: &RoomPolicy,
    checkout: &Path,
    changed: &[PathBuf],
    cancelled: impl Fn() -> bool,
) -> TestOutcome {
    let cmds = test_runner::plan_for_checkout(room, &policy.tests, checkout, changed);
    if cmds.is_empty() {
        return TestOutcome::unverified("no test command is configured in [tests]");
    }
    match trust::is_trusted(room) {
        Ok(true) => {}
        Ok(false) => {
            return TestOutcome::unverified(format!(
                "the workspace is not trusted, so the check did not run. {}",
                trust::notice(room)
            ));
        }
        Err(error) => return TestOutcome::unverified(format!("{error:#}")),
    }
    let sandbox = if policy.merge.sandbox_tests {
        match platform::test_sandbox(room, checkout) {
            Ok(sandbox) => Some(sandbox),
            Err(error) => {
                return TestOutcome::unverified(format!(
                    "test sandbox unavailable ({error:#}); the check did not run"
                ));
            }
        }
    } else {
        None
    };
    let opts = RunOpts {
        timeout: policy.merge.test_timeout,
        retry_failed: true,
        env: policy.tests.env.clone(),
        tail_lines: PARSE_LINES,
    };
    let mut outcome = test_runner::run_cancellable(
        checkout,
        &cmds,
        &opts,
        sandbox
            .as_ref()
            .map(|wrap| wrap as &dyn Fn(Command) -> Command),
        &cancelled,
    );
    if cancelled() {
        outcome.state = TestState::Unverified;
        outcome.reason = Some("cancelled during the check".into());
    }
    outcome
}

/// `roomia check`: runs the room's check in `dir` (default: the room's workspace) for the paths
/// changed there against `base` (default `HEAD`, plus untracked files). Outside Git, or with
/// nothing changed, the plan falls back to the root `[tests] command`.
pub fn run_in(room: &Room, dir: Option<&Path>, base: Option<&str>) -> Result<CheckRun> {
    let policy = RoomPolicy::load(room.path())?;
    let dir = match dir {
        Some(dir) => dir.canonicalize()?,
        None => room.workspace(),
    };
    let changed = match base {
        Some(_) => crate::workspace::changed_in_checkout(&dir, base)?,
        None => crate::workspace::changed_in_checkout(&dir, None).unwrap_or_default(),
    };
    Ok(run(
        room,
        &policy,
        &dir,
        &changed,
        policy.check.error_lines,
        || false,
    ))
}

/// Turns a test runner outcome into a check run: passed, skipped with the runner's reason, or
/// failed with a digest of the failures.
pub fn from_outcome(outcome: &TestOutcome, error_lines: usize) -> CheckRun {
    match outcome.state {
        TestState::Passed | TestState::PassedOnRetry => CheckRun::Passed {
            on_retry: outcome.state == TestState::PassedOnRetry,
            commands: outcome.commands.len(),
        },
        TestState::Unverified => CheckRun::Skipped(
            outcome
                .reason
                .clone()
                .unwrap_or_else(|| "the check did not run".into()),
        ),
        TestState::Failed | TestState::TimedOut => CheckRun::Failed {
            digest: digest(outcome, error_lines),
        },
    }
}

/// A short digest of the failing commands: per failure its name (a test name, a compiler
/// error, a file rustfmt would change) and at most `error_lines` lines after it, never the full
/// output. At most [`MAX_FAILURES`] failures and [`DIGEST_CHARS`] characters.
pub fn digest(outcome: &TestOutcome, error_lines: usize) -> String {
    let mut lines = Vec::new();
    let mut shown = 0;
    let mut more = 0;
    for command in outcome
        .commands
        .iter()
        .filter(|command| matches!(command.state, TestState::Failed | TestState::TimedOut))
    {
        let place = if command.folder.as_os_str().is_empty() {
            String::new()
        } else {
            format!(" in {}", command.folder.display())
        };
        let how = match (command.timed_out, command.status) {
            (true, _) => "timed out".to_owned(),
            (false, Some(code)) => format!("failed twice (exit {code})"),
            (false, None) => "failed twice".to_owned(),
        };
        lines.push(cut(&format!("`{}`{place} {how}", command.command)));
        for item in failures(&command.excerpt, error_lines) {
            if shown == MAX_FAILURES {
                more += 1;
                continue;
            }
            shown += 1;
            for (index, line) in item.iter().enumerate() {
                let marker = if index == 0 { "- " } else { "  " };
                lines.push(cut(&format!("{marker}{line}")));
            }
        }
    }
    if more > 0 {
        lines.push(format!("and {more} more failures"));
    }
    let mut out = String::new();
    for line in lines {
        let extra = line.chars().count() + usize::from(!out.is_empty());
        if out.chars().count() + extra > DIGEST_CHARS {
            out.push_str("\n(digest cut)");
            break;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&line);
    }
    out
}

fn cut(line: &str) -> String {
    if line.chars().count() <= LINE_CHARS {
        return line.to_owned();
    }
    let mut out: String = line.chars().take(LINE_CHARS - 3).collect();
    out.push_str("...");
    out
}

struct Item {
    lines: Vec<String>,
    limit: usize,
    stop_at_blank: bool,
}

/// The failures in one command's output, each as its first line and up to `error_lines` more.
fn failures(text: &str, error_lines: usize) -> Vec<Vec<String>> {
    let mut items: Vec<Vec<String>> = Vec::new();
    let mut current: Option<Item> = None;
    let mut blocks: Vec<String> = Vec::new();
    let mut failed_tests: Vec<String> = Vec::new();
    let flush = |current: &mut Option<Item>, items: &mut Vec<Vec<String>>| {
        if let Some(item) = current.take() {
            items.push(item.lines);
        }
    };
    for raw in text.lines() {
        let line = raw.trim();
        if let Some(name) = line.strip_prefix("---- ").and_then(|rest| {
            rest.strip_suffix(" stdout ----")
                .or_else(|| rest.strip_suffix(" stderr ----"))
        }) {
            flush(&mut current, &mut items);
            blocks.push(name.to_owned());
            current = Some(Item {
                lines: vec![name.to_owned()],
                limit: 1 + error_lines,
                stop_at_blank: false,
            });
            continue;
        }
        if error_start(line) {
            flush(&mut current, &mut items);
            current = Some(Item {
                lines: vec![line.to_owned()],
                limit: error_lines.max(1),
                stop_at_blank: true,
            });
            continue;
        }
        if line.starts_with("Diff in ") {
            flush(&mut current, &mut items);
            items.push(vec![line.to_owned()]);
            continue;
        }
        if let Some(name) = line
            .strip_prefix("test ")
            .and_then(|rest| rest.strip_suffix(" ... FAILED"))
        {
            failed_tests.push(name.to_owned());
            continue;
        }
        if line == "failures:" || line.starts_with("test result:") {
            flush(&mut current, &mut items);
            continue;
        }
        let Some(item) = current.as_mut() else {
            continue;
        };
        if line.is_empty() {
            if item.stop_at_blank {
                flush(&mut current, &mut items);
            }
            continue;
        }
        if !noise(line) && item.lines.len() < item.limit {
            item.lines.push(line.to_owned());
        }
    }
    flush(&mut current, &mut items);
    for name in failed_tests {
        if !blocks.contains(&name) {
            items.push(vec![name]);
        }
    }
    if items.is_empty() {
        // Output in no shape we know: its last lines, still capped.
        let mut last: Vec<String> = text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !noise(line))
            .rev()
            .take(error_lines.max(1))
            .map(str::to_owned)
            .collect();
        last.reverse();
        if !last.is_empty() {
            items.push(last);
        }
    }
    items
}

/// A compiler or clippy error, leaving out cargo's closing summaries.
fn error_start(line: &str) -> bool {
    (line.starts_with("error:") || line.starts_with("error["))
        && ![
            "error: could not compile",
            "error: aborting due to",
            "error: test failed",
            "error: process didn't exit",
        ]
        .iter()
        .any(|prefix| line.starts_with(prefix))
        && !line.ends_with("target failed:")
}

fn noise(line: &str) -> bool {
    line.starts_with("note: run with `RUST_BACKTRACE")
        || line.starts_with("note: Some details are omitted")
        || line.starts_with("stack backtrace:")
        || line.starts_with('|')
        || line
            .split_once('|')
            .is_some_and(|(number, _)| number.trim().chars().all(|c| c.is_ascii_digit()))
}

/// Why the agent's session cannot be resumed for a fix round, or `None` when it can.
pub fn cannot_resume(adapter: &str, session: &str, session_continue: bool) -> Option<String> {
    if !RESUMABLE.contains(&adapter) {
        return Some(format!("{adapter} cannot resume a headless session"));
    }
    if session.trim().is_empty() {
        return Some("the agent reported no session id".into());
    }
    if !session_continue {
        return Some("its role does not allow session continuation".into());
    }
    None
}

/// The job's token budget: the median input plus output tokens of this agent's recent jobs
/// (else the room's), times the overrun factor roomia learned for the agent and role. `None`
/// without history. The job itself is left out of the median.
pub fn token_budget(
    room: &Room,
    job: &str,
    agent: &str,
    role: Option<&str>,
    explicit: bool,
) -> Option<u64> {
    let mut costs = room.costs().ok()?;
    costs.retain(|entry| entry.job.as_deref() != Some(job));
    let (median, _) = action_cost::median_job_tokens(&costs, Some(agent))
        .or_else(|| action_cost::median_job_tokens(&costs, None))?;
    let factor = Estimates::load(room.path())
        .series(agent, role)
        .map_or(1.0, |series| series.factor(explicit));
    Some((median as f64 * factor).ceil() as u64)
}

/// The prompt that resumes the agent for one fix round.
pub fn fix_prompt(digest: &str, round: usize, max: usize) -> String {
    format!(
        "Roomia ran the room's check in your checkout after you finished. It failed twice in a \
         row, so these failures are not flaky. Fix them here and finish again; roomia runs the \
         check again after you (fix round {round} of {max}). Do not skip or weaken the failing \
         checks.\n\n{digest}"
    )
}

/// The `[check]` limits for one job.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Limits {
    pub max_resumes: usize,
    pub stop_without_progress: bool,
    /// Tokens the job may use in total, fix rounds included; `None` for no budget.
    pub budget: Option<u64>,
}

/// How the check gate ended: the check passed, it was skipped, or it blocked the job.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GateState {
    Passed,
    Skipped,
    Blocked,
}

/// The test results the merge queue can reuse on the same commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PassedCheck {
    pub run: TestOutcome,
    pub sandboxed: bool,
}

/// How the gate ended, stored on the job result as `check`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct GateOutcome {
    pub state: GateState,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    /// How often the check ran (a failing command retries once within a run).
    pub runs: usize,
    /// Fix rounds: how often the agent's session was resumed.
    pub resumes: usize,
    pub passed_on_retry: bool,
    /// Input plus output tokens of the job, fix rounds included.
    pub tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget: Option<u64>,
    #[serde(skip)]
    pub(crate) passed: Option<PassedCheck>,
}

impl GateOutcome {
    /// The outcome as JSON, the form roomia stores on the job result.
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or_default()
    }

    /// The blocked job's error for the leader: the reason and the digest.
    pub fn blocked_text(&self) -> String {
        match &self.digest {
            Some(digest) => format!("Check gate: {}\n{digest}", self.reason),
            None => format!("Check gate: {}", self.reason),
        }
    }
}

/// Runs the check until it passes or a limit stops it. `tokens` is what the job used before
/// the gate. `fix` resumes the agent with a prompt and returns the tokens that round used; its
/// errors (a timeout, a cancellation, a violation) end the job as they would any call.
pub fn gate(
    limits: &Limits,
    cannot_resume: Option<&str>,
    tokens: u64,
    mut check: impl FnMut() -> CheckRun,
    mut fix: impl FnMut(&str) -> Result<u64>,
) -> Result<GateOutcome> {
    let mut outcome = GateOutcome {
        state: GateState::Passed,
        reason: String::new(),
        digest: None,
        runs: 0,
        resumes: 0,
        passed_on_retry: false,
        tokens,
        budget: limits.budget,
        passed: None,
    };
    let mut previous: Option<String> = None;
    loop {
        outcome.runs += 1;
        let digest = match check() {
            CheckRun::Skipped(reason) => {
                outcome.state = GateState::Skipped;
                outcome.reason = reason;
                return Ok(outcome);
            }
            CheckRun::Passed { on_retry, commands } => {
                outcome.passed_on_retry = on_retry;
                outcome.reason = match (outcome.resumes, on_retry) {
                    (0, false) => format!("passed ({commands} command{})", plural(commands)),
                    (0, true) => "passed on the retry".into(),
                    (rounds, _) => format!("passed after {rounds} fix round{}", plural(rounds)),
                };
                return Ok(outcome);
            }
            CheckRun::Failed { digest } => digest,
        };
        let (resumes, tokens) = (outcome.resumes, outcome.tokens);
        let stop = if let Some(why) = cannot_resume {
            Some(format!(
                "the check failed twice in a row and the agent cannot fix it ({why})"
            ))
        } else if limits.stop_without_progress && previous.as_deref() == Some(digest.as_str()) {
            Some(format!(
                "no progress: the same failures after fix round {resumes}"
            ))
        } else if resumes >= limits.max_resumes {
            Some(format!(
                "the check still fails after {resumes} fix round{} (max_resumes = {})",
                plural(resumes),
                limits.max_resumes
            ))
        } else if let Some(budget) = limits.budget
            && tokens >= budget
        {
            Some(format!(
                "the job used {tokens} of its {budget} token budget (median job tokens times \
                 the overrun factor), so no fix round started"
            ))
        } else {
            None
        };
        if let Some(reason) = stop {
            outcome.state = GateState::Blocked;
            outcome.reason = reason;
            outcome.digest = Some(digest);
            return Ok(outcome);
        }
        outcome.resumes += 1;
        let prompt = fix_prompt(&digest, outcome.resumes, limits.max_resumes);
        previous = Some(digest);
        outcome.tokens = outcome.tokens.saturating_add(fix(&prompt)?);
    }
}

fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, collections::VecDeque, time::Duration};

    use super::*;
    use crate::test_runner::{TestCmd, TestCommandOutcome};

    fn limits(max_resumes: usize) -> Limits {
        Limits {
            max_resumes,
            stop_without_progress: true,
            budget: None,
        }
    }

    fn failed(digest: &str) -> CheckRun {
        CheckRun::Failed {
            digest: digest.into(),
        }
    }

    fn passed() -> CheckRun {
        CheckRun::Passed {
            on_retry: false,
            commands: 1,
        }
    }

    /// Plays back check results and records each fix prompt.
    fn play(
        limits: &Limits,
        cannot_resume: Option<&str>,
        runs: Vec<CheckRun>,
    ) -> (GateOutcome, Vec<String>) {
        let runs = RefCell::new(VecDeque::from(runs));
        let mut prompts = Vec::new();
        let outcome = gate(
            limits,
            cannot_resume,
            0,
            || runs.borrow_mut().pop_front().expect("an extra check run"),
            |prompt| {
                prompts.push(prompt.to_owned());
                Ok(100)
            },
        )
        .unwrap();
        (outcome, prompts)
    }

    fn outcome(state: TestState, command: &str, excerpt: &str) -> TestOutcome {
        TestOutcome {
            state,
            counts: None,
            excerpt: excerpt.into(),
            reason: None,
            commands: vec![TestCommandOutcome {
                killed: false,
                folder: PathBuf::new(),
                command: command.into(),
                state,
                status: Some(101),
                timed_out: false,
                retried: true,
                excerpt: excerpt.into(),
                counts: None,
            }],
        }
    }

    #[test]
    fn a_command_that_fails_once_then_passes_lets_the_job_finish() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let script = "if [ -f marker ]; then exit 0; else touch marker; echo flaky; exit 1; fi";
        let run = test_runner::run(
            dir.path(),
            &[TestCmd {
                folder: PathBuf::new(),
                command: script.into(),
            }],
            &RunOpts {
                timeout: Duration::from_secs(5),
                retry_failed: true,
                env: Default::default(),
                tail_lines: PARSE_LINES,
            },
        );
        let check = from_outcome(&run, 3);
        assert_eq!(
            check,
            CheckRun::Passed {
                on_retry: true,
                commands: 1
            }
        );
        let (outcome, prompts) = play(&limits(2), None, vec![check]);
        assert_eq!(outcome.state, GateState::Passed);
        assert!(outcome.passed_on_retry);
        assert_eq!((outcome.runs, outcome.resumes), (1, 0));
        assert!(prompts.is_empty());
        Ok(())
    }

    #[test]
    fn two_failures_in_a_row_resume_the_agent_with_the_digest() {
        let (outcome, prompts) = play(
            &limits(2),
            None,
            vec![failed("- tests::a\n  boom"), passed()],
        );
        assert_eq!(outcome.state, GateState::Passed);
        assert_eq!((outcome.runs, outcome.resumes), (2, 1));
        assert_eq!(outcome.tokens, 100);
        assert_eq!(prompts.len(), 1);
        assert!(prompts[0].contains("- tests::a\n  boom"), "{}", prompts[0]);
        assert!(prompts[0].contains("fix round 1 of 2"));
        assert!(outcome.reason.contains("after 1 fix round"));
    }

    #[test]
    fn the_same_digest_after_a_fix_round_stops_without_progress() {
        let (outcome, prompts) = play(
            &limits(5),
            None,
            vec![failed("- tests::a"), failed("- tests::a")],
        );
        assert_eq!(outcome.state, GateState::Blocked);
        assert_eq!(outcome.resumes, 1);
        assert_eq!(prompts.len(), 1);
        assert!(outcome.reason.contains("no progress"), "{}", outcome.reason);
        assert_eq!(outcome.digest.as_deref(), Some("- tests::a"));

        let mut patient = limits(2);
        patient.stop_without_progress = false;
        let (outcome, prompts) = play(
            &patient,
            None,
            vec![failed("- a"), failed("- a"), failed("- a")],
        );
        assert_eq!(outcome.state, GateState::Blocked);
        assert_eq!(prompts.len(), 2);
        assert!(outcome.reason.contains("max_resumes = 2"));
    }

    #[test]
    fn max_resumes_stops_and_returns_the_last_digest() {
        let (outcome, prompts) = play(
            &limits(2),
            None,
            vec![failed("- one"), failed("- two"), failed("- three")],
        );
        assert_eq!(outcome.state, GateState::Blocked);
        assert_eq!((outcome.runs, outcome.resumes), (3, 2));
        assert_eq!(prompts.len(), 2);
        assert!(
            outcome.reason.contains("max_resumes = 2"),
            "{}",
            outcome.reason
        );
        assert_eq!(outcome.digest.as_deref(), Some("- three"));
        assert!(outcome.blocked_text().contains("- three"));

        let (outcome, prompts) = play(&limits(0), None, vec![failed("- one")]);
        assert_eq!(outcome.state, GateState::Blocked);
        assert!(prompts.is_empty());
    }

    #[test]
    fn the_token_budget_stops_fix_rounds() {
        let budget = Limits {
            max_resumes: 3,
            stop_without_progress: true,
            budget: Some(150),
        };
        let runs = RefCell::new(VecDeque::from(vec![failed("- a"), failed("- b")]));
        let mut rounds = 0;
        let outcome = gate(
            &budget,
            None,
            60,
            || runs.borrow_mut().pop_front().unwrap(),
            |_| {
                rounds += 1;
                Ok(100)
            },
        )
        .unwrap();
        assert_eq!(rounds, 1);
        assert_eq!(outcome.state, GateState::Blocked);
        assert_eq!(outcome.tokens, 160);
        assert!(
            outcome.reason.contains("token budget"),
            "{}",
            outcome.reason
        );
    }

    #[test]
    fn the_budget_is_median_job_tokens_times_the_overrun_factor() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        assert_eq!(token_budget(&room, "now", "codex", None, false), None);
        let entry = |job: &str, tokens: u64| crate::room::CostEntry {
            role: None,
            time: chrono::Utc::now(),
            agent: "codex".into(),
            account: None,
            model: None,
            effort: None,
            note: None,
            input_tokens: tokens,
            cached_tokens: 0,
            output_tokens: 0,
            seconds: 1.0,
            session: "s".into(),
            job: Some(job.into()),
            metrics: Default::default(),
            session_totals: None,
        };
        for (job, tokens) in [("a", 1000), ("b", 2000), ("c", 3000), ("now", 900_000)] {
            room.log_cost(entry(job, tokens))?;
        }
        // The running job is left out: the median of a, b and c.
        assert_eq!(token_budget(&room, "now", "codex", None, false), Some(2000));
        let mut estimates = Estimates::load(room.path());
        for _ in 0..5 {
            estimates.record("codex", None, false, 1.5);
        }
        estimates.save(room.path())?;
        assert_eq!(token_budget(&room, "now", "codex", None, false), Some(3000));
        Ok(())
    }

    #[test]
    fn an_agent_that_cannot_resume_stays_blocked_without_a_fix_round() {
        let why = cannot_resume("local", "s1", true).unwrap();
        assert!(why.contains("cannot resume"), "{why}");
        assert!(cannot_resume("codex", "", true).is_some());
        assert!(cannot_resume("claude", "s1", false).is_some());
        assert_eq!(cannot_resume("claude", "s1", true), None);

        let (outcome, prompts) = play(&limits(2), Some(&why), vec![failed("- tests::a")]);
        assert_eq!(outcome.state, GateState::Blocked);
        assert_eq!(outcome.resumes, 0);
        assert!(prompts.is_empty());
        assert!(
            outcome.reason.contains("cannot fix it"),
            "{}",
            outcome.reason
        );
        assert_eq!(outcome.digest.as_deref(), Some("- tests::a"));
    }

    #[test]
    fn a_fix_round_error_ends_the_gate_with_that_error() {
        let error = gate(
            &limits(2),
            None,
            0,
            || failed("- a"),
            |_| anyhow::bail!("timed out"),
        )
        .unwrap_err();
        assert!(error.to_string().contains("timed out"));
    }

    #[test]
    fn a_skipped_check_lets_the_merge_queue_decide() {
        let (outcome, _) = play(
            &limits(2),
            None,
            vec![CheckRun::Skipped("no test command".into())],
        );
        assert_eq!(outcome.state, GateState::Skipped);
    }

    #[test]
    fn the_digest_names_failing_tests_and_their_first_lines() {
        let excerpt = "\
failures:

---- tests::adds stdout ----

thread 'tests::adds' panicked at src/lib.rs:10:5:
assertion `left == right` failed
  left: 1
 right: 2
 extra: 3
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace

---- tests::subtracts stdout ----
thread 'tests::subtracts' panicked at src/lib.rs:20:5:
boom

failures:
    tests::adds
    tests::subtracts

test result: FAILED. 3 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out

error: test failed, to rerun pass `--lib`
";
        let text = digest(
            &outcome(TestState::Failed, "cargo test -p demo", excerpt),
            3,
        );
        assert_eq!(
            text,
            "`cargo test -p demo` failed twice (exit 101)\n\
             - tests::adds\n  \
             thread 'tests::adds' panicked at src/lib.rs:10:5:\n  \
             assertion `left == right` failed\n  \
             left: 1\n\
             - tests::subtracts\n  \
             thread 'tests::subtracts' panicked at src/lib.rs:20:5:\n  \
             boom"
        );
    }

    #[test]
    fn the_digest_reads_clippy_and_rustfmt_failures() {
        let excerpt = "\
    Checking demo v0.1.0
error: unused variable: `x`
 --> src/lib.rs:3:9
  |
3 |     let x = 1;
  |         ^ help: if this is intentional, prefix it with an underscore: `_x`
  |
  = note: `-D unused-variables` implied by `-D warnings`

error: could not compile `demo` (lib) due to 1 previous error
Diff in /work/src/main.rs:12:
";
        let text = digest(
            &outcome(
                TestState::Failed,
                "cargo fmt --check && cargo clippy",
                excerpt,
            ),
            3,
        );
        assert_eq!(
            text,
            "`cargo fmt --check && cargo clippy` failed twice (exit 101)\n\
             - error: unused variable: `x`\n  \
             --> src/lib.rs:3:9\n  \
             = note: `-D unused-variables` implied by `-D warnings`\n\
             - Diff in /work/src/main.rs:12:"
        );
    }

    #[test]
    fn the_digest_never_contains_the_full_output() {
        let mut excerpt = String::from("failures:\n\n");
        for test in 0..40 {
            excerpt.push_str(&format!("---- tests::case_{test} stdout ----\n"));
            for line in 0..30 {
                excerpt.push_str(&format!("detail {test}-{line} {}\n", "x".repeat(50)));
            }
            excerpt.push('\n');
        }
        let text = digest(&outcome(TestState::Failed, "cargo test", &excerpt), 3);
        assert!(text.chars().count() <= DIGEST_CHARS + "\n(digest cut)".len());
        assert!(text.len() * 10 < excerpt.len());
        assert!(text.contains("tests::case_0"));
        assert!(text.contains("detail 0-2 "));
        // Only the first lines of each failure, and at most MAX_FAILURES failures.
        assert!(!text.contains("detail 0-3 "));
        assert!(!text.contains(&format!("tests::case_{MAX_FAILURES}\n")));
        assert!(text.lines().all(|line| line.chars().count() <= LINE_CHARS));

        // Unknown output keeps only its last lines.
        let noise: String = (0..500).map(|line| format!("line {line}\n")).collect();
        let text = digest(&outcome(TestState::Failed, "make check", &noise), 3);
        assert_eq!(
            text,
            "`make check` failed twice (exit 101)\n- line 497\n  line 498\n  line 499"
        );
    }

    #[test]
    fn a_timeout_is_named_in_the_digest() {
        let mut timed_out = outcome(TestState::TimedOut, "cargo test", "running 3 tests\n");
        timed_out.commands[0].timed_out = true;
        timed_out.commands[0].status = None;
        let text = digest(&timed_out, 3);
        assert!(text.starts_with("`cargo test` timed out\n"), "{text}");
    }
}
