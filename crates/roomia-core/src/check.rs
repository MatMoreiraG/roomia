//! The check (issue 88) and what follows when it fails (issue 350).
//! The check is the `[tests]` plan for paths a job changed (fmt, clippy and tests of touched crates, as configured).
//! A finished job is checked once by the merge queue on the exact commit that would land; `roomia check` runs the same
//! plan by hand. A failing command runs once more before it counts, because some tests are flaky under load (#39).
//! After two failures in a row the merge attempt is discarded and roomia resumes the agent's session with a short
//! digest of failures, within `[check]` limits ([`Rounds`]); any limit hit leaves the job blocked with the digest.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    call_policy::RoomPolicy,
    platform,
    room::Room,
    test_output::{self, Runner},
    test_runner::{self, CoveredCmd, RunOpts, TestOutcome, TestState},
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
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CheckRun {
    Passed {
        on_retry: bool,
        commands: usize,
        /// Commands whose output printed a skip note, see [`skip_notes`].
        skipped: Vec<String>,
    },
    /// Failed twice in a row; the digest is what the agent and the leader see.
    Failed { digest: String },
    /// A command hit its time limit; the digest says so and is not a code failure. The agent
    /// is resumed with "run it again" wording instead of a failure digest.
    TimedOut { digest: String },
    /// The check did not run; the reason says why.
    Skipped(String),
    /// A command was killed by a signal on its rerun too: not a code failure, so the agent is
    /// not resumed. The text is the reason the job blocks with.
    Killed(String),
}

/// Runs the room's check for `changed` in `checkout`. `retry_failed` is always on: only a
/// command that fails twice in a row counts. Also returns the configured commands left out
/// because the root command runs them.
pub fn run(
    room: &Room,
    policy: &RoomPolicy,
    checkout: &Path,
    changed: &[PathBuf],
    error_lines: usize,
    cancelled: impl Fn() -> bool,
) -> (CheckRun, Vec<CoveredCmd>) {
    let outcome = run_outcome(room, policy, checkout, changed, cancelled);
    let run = from_outcome(&outcome, error_lines, policy.merge.test_timeout);
    (run, outcome.covered)
}

pub(crate) fn run_outcome(
    room: &Room,
    policy: &RoomPolicy,
    checkout: &Path,
    changed: &[PathBuf],
    cancelled: impl Fn() -> bool,
) -> TestOutcome {
    let (cmds, _, covered) = test_runner::plan_with_closure(room, &policy.tests, checkout, changed);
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
    let opts = run_opts(room, policy);
    let mut outcome = test_runner::run_with_progress(
        checkout,
        &cmds,
        &opts,
        sandbox
            .as_ref()
            .map(|wrap| wrap as &dyn Fn(Command) -> Command),
        &cancelled,
        |_| {},
        |_| {},
        waiting_phase(
            room,
            phase_job(room, crate::jobs::current_id(), |name| {
                std::env::var_os(name)
            }),
        ),
    );
    if cancelled() {
        outcome.state = TestState::Unverified;
        outcome.reason = Some("cancelled during the check".into());
    }
    outcome.covered = covered;
    outcome
}

/// The job whose phase shows the check's wait: the one this thread runs, else (`roomia check`
/// in a process of its own) the one `ROOMIA_JOB` names, when `ROOMIA_JOB_ROOM` is this room.
fn phase_job(
    room: &Room,
    current: Option<String>,
    env: impl Fn(&str) -> Option<OsString>,
) -> Option<String> {
    current.or_else(|| {
        let job = env("ROOMIA_JOB")?.into_string().ok()?;
        (Path::new(&env("ROOMIA_JOB_ROOM")?) == room.path()).then_some(job)
    })
}

/// Shows why a command of the check waits to start as the phase of `job`, as the merge gate
/// does; the next phase of the job replaces it. Outside a job there is nothing to show.
fn waiting_phase(room: &Room, job: Option<String>) -> impl Fn(&str) {
    move |reason| {
        if let Some(job) = &job {
            let _ = crate::jobs::Jobs::new(room).set_phase(job, reason);
        }
    }
}

/// The options the check runs its commands with. The admission gate is the room's ledger,
/// the same one the merge gate uses, so the check's commands reserve memory and its run holds
/// a gate slot toward `max_parallel_gates` like any other gate's. It yields to a waiting
/// merge gate.
fn run_opts(room: &Room, policy: &RoomPolicy) -> RunOpts {
    RunOpts {
        timeout: policy.merge.test_timeout,
        retry_failed: true,
        kill_pause: test_runner::KILL_PAUSE,
        env: policy.tests.env.clone(),
        tail_lines: PARSE_LINES,
        admission: policy
            .admission
            .gate(room.path())
            .map(|gate| crate::admission::Gate {
                yields: true,
                ..gate
            }),
        gate_test_threads: policy.merge.gate_test_threads,
    }
}

/// `roomia check`: runs the room's check in `dir` (default: the room's workspace) for the paths
/// changed there against `base` (default `HEAD`, plus untracked files). Outside Git, or with
/// nothing changed, the plan falls back to the root `[tests] command`.
pub fn run_in(
    room: &Room,
    dir: Option<&Path>,
    base: Option<&str>,
) -> Result<(CheckRun, Vec<CoveredCmd>)> {
    let policy = RoomPolicy::load(room.path())?;
    let dir = match dir {
        Some(dir) => roomia_platform::fs::canonicalize(dir)?,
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

/// Turns a test runner outcome into a check run: passed, skipped with the runner's reason,
/// failed with a digest of the failures, or timed out with a digest that names the limit.
/// A run that skipped any planned command can never count as passed or skipped-unverified.
pub fn from_outcome(outcome: &TestOutcome, error_lines: usize, timeout: Duration) -> CheckRun {
    match outcome.state {
        TestState::Passed | TestState::PassedOnRetry if !outcome.has_skipped() => {
            CheckRun::Passed {
                on_retry: outcome.state == TestState::PassedOnRetry,
                commands: outcome.commands.len(),
                skipped: skip_notes(outcome),
            }
        }
        TestState::Unverified if !outcome.has_skipped() => CheckRun::Skipped(
            outcome
                .reason
                .clone()
                .unwrap_or_else(|| "the check did not run".into()),
        ),
        TestState::Failed if outcome.killed() => CheckRun::Killed(
            "the check was killed by a signal (SIGKILL) on two runs in a row; most likely memory \
             pressure, not a code failure, so the agent was not asked to fix anything. Run the \
             check again once memory is free"
                .into(),
        ),
        TestState::TimedOut => CheckRun::TimedOut {
            digest: timeout_digest(outcome, timeout),
        },
        TestState::Failed
        | TestState::Skipped
        | TestState::Passed
        | TestState::PassedOnRetry
        | TestState::Unverified => CheckRun::Failed {
            digest: digest(outcome, error_lines),
        },
    }
}

/// The digest of a timed-out check: one line per command that hit its limit, saying it is
/// not a code failure, followed by any commands skipped after it. A timeout has no failing test
/// to list, so no failure lines follow.
fn timeout_digest(outcome: &TestOutcome, timeout: Duration) -> String {
    let secs = timeout.as_secs_f64();
    let mut lines: Vec<String> = outcome
        .commands
        .iter()
        .filter(|command| command.timed_out || command.state == TestState::TimedOut)
        .map(|command| {
            let place = command_place(&command.folder);
            format!(
                "the check command `{}`{place} hit its time limit of {secs} s; this is not a \
                 code failure unless the code made it slow; run it again, and only change code \
                 if it times out again alone",
                command.command
            )
        })
        .collect();
    if lines.is_empty() {
        lines.push(format!(
            "the check command hit its time limit of {secs} s; this is not a code failure \
             unless the code made it slow; run it again, and only change code if it times out \
             again alone"
        ));
    }
    lines.extend(skipped_digest_lines(outcome));
    lines.join("\n")
}

fn command_place(folder: &Path) -> String {
    if folder.as_os_str().is_empty() || folder == Path::new(".") {
        String::new()
    } else {
        format!(" in {}", folder.display().to_string().replace('\\', "/"))
    }
}

/// One digest line per planned command that did not run because an earlier command failed.
fn skipped_digest_lines(outcome: &TestOutcome) -> Vec<String> {
    outcome
        .commands
        .iter()
        .filter(|command| command.state == TestState::Skipped)
        .map(|command| {
            let place = command_place(&command.folder);
            match command.skip_reason.as_deref() {
                Some(reason) => cut(&format!(
                    "`{}`{place} was not run ({reason})",
                    command.command
                )),
                None => cut(&format!(
                    "`{}`{place} was not run (skipped)",
                    command.command
                )),
            }
        })
        .collect()
}

/// At most this many commands are named in [`GateOutcome::skipped`].
const MAX_SKIP_NOTES: usize = 5;

/// The commands whose output has a line containing "skipping" or "skipped", each as the
/// command and that line (cut like a digest line). At most [`MAX_SKIP_NOTES`] entries.
fn skip_notes(outcome: &TestOutcome) -> Vec<String> {
    outcome
        .commands
        .iter()
        .filter_map(|command| {
            let line = command.excerpt.lines().map(str::trim).find(|line| {
                let line = line.to_lowercase();
                line.contains("skipping") || line.contains("skipped")
            })?;
            let line: String = line.chars().take(LINE_CHARS).collect();
            Some(format!("{}: {line}", command.command))
        })
        .take(MAX_SKIP_NOTES)
        .collect()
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
        let place = command_place(&command.folder);
        let how = match (command.timed_out, command.status) {
            (true, _) => "timed out".to_owned(),
            (false, Some(code)) => format!("failed twice (exit {code})"),
            (false, None) => "failed twice".to_owned(),
        };
        lines.push(cut(&format!("`{}`{place} {how}", command.command)));
        for item in failures(
            &command.excerpt,
            error_lines,
            &digest_runners(&command.command),
        ) {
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
    let skipped = skipped_digest_lines(outcome);
    let skipped_chars = if skipped.is_empty() {
        0
    } else {
        skipped
            .iter()
            .map(|line| line.chars().count())
            .sum::<usize>()
            + skipped.len()
    };
    let body_budget = DIGEST_CHARS.saturating_sub(skipped_chars);
    let mut out = String::new();
    for line in lines {
        let extra = line.chars().count() + usize::from(!out.is_empty());
        if out.chars().count() + extra > body_budget {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str("(digest cut)");
            break;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&line);
    }
    let max_total = DIGEST_CHARS + "\n(digest cut)".len();
    for line in skipped {
        let extra = line.chars().count() + usize::from(!out.is_empty());
        if out.chars().count() + extra > max_total {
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

/// One failure being read: its lines so far and how many it may keep.
struct Item {
    lines: Vec<String>,
    limit: usize,
    stop_at_blank: bool,
    /// Which lines under the first are worth keeping (stack frames are not).
    keep: fn(&str) -> bool,
    /// A mocha title spread over several lines, closed by the line ending in `:`.
    title_open: bool,
}

impl Item {
    /// A failing test: its name and up to `error_lines` lines after it.
    fn test(name: impl Into<String>, error_lines: usize) -> Self {
        Self {
            lines: vec![name.into()],
            limit: 1 + error_lines,
            stop_at_blank: false,
            keep: any_line,
            title_open: false,
        }
    }

    /// A compiler error: the line itself and the lines under it, `error_lines` in all, up to
    /// the next blank line.
    fn error(line: &str, error_lines: usize) -> Self {
        Self {
            lines: vec![line.to_owned()],
            limit: error_lines.max(1),
            stop_at_blank: true,
            keep: any_line,
            title_open: false,
        }
    }

    fn stop_at_blank(mut self) -> Self {
        self.stop_at_blank = true;
        self
    }

    fn keep(mut self, keep: fn(&str) -> bool) -> Self {
        self.keep = keep;
        self
    }
}

fn any_line(_: &str) -> bool {
    true
}

fn no_stack(line: &str) -> bool {
    !line.starts_with("at ")
}

/// What a test runner's line means for the digest.
enum Start {
    /// A failure starts here; the key names its test, to match it with summary lists.
    Block(Item, Option<String>),
    /// A summary list names a failing test, as (key, text); shown when no block has that name.
    Name(String, String),
    /// The line closes the failure being read.
    End,
    /// The line is used up (a go test's log, kept until the test fails).
    Skip,
}

/// What the digest remembers between lines of one output.
#[derive(Default)]
struct Scan {
    /// go -v: the test whose output is being printed, and each test's log lines.
    go_test: Option<String>,
    go_logs: BTreeMap<String, Vec<String>>,
    /// mocha: past `N failing`, where the numbered failures are written out.
    mocha_failing: bool,
    /// maven: inside the `Failures:` or `Errors:` list under `Results:`.
    maven_list: bool,
    /// ctest: inside the `The following tests FAILED:` list.
    ctest_list: bool,
}

/// The runners whose shapes the digest reads for `command`: the ones it may run, or every
/// known one for a command of no known runner (`make check`, a script).
fn digest_runners(command: &str) -> Vec<Runner> {
    let runners = test_output::runners(command);
    if runners.is_empty() {
        Runner::ALL.to_vec()
    } else {
        runners
    }
}

/// The failures in one command's output, each as its first line and up to `error_lines` more.
/// Cargo's and rustc's shapes are read for every command; `runners` adds those of the other
/// test runners (pytest, go test, jest, vitest, mocha, maven, gradle, ctest, dotnet test).
fn failures(text: &str, error_lines: usize, runners: &[Runner]) -> Vec<Vec<String>> {
    let text = test_output::strip_ansi(text);
    let mut items: Vec<Vec<String>> = Vec::new();
    let mut current: Option<Item> = None;
    let mut blocks: Vec<String> = Vec::new();
    let mut named: Vec<(String, String)> = Vec::new();
    let mut scan = Scan::default();
    let maven = runners.contains(&Runner::Maven);
    let flush = |current: &mut Option<Item>, items: &mut Vec<Vec<String>>| {
        if let Some(item) = current.take() {
            items.push(item.lines);
        }
    };
    for raw in text.lines() {
        let line = if maven {
            test_output::maven_line(raw.trim())
        } else {
            raw.trim()
        };
        if let Some(name) = line.strip_prefix("---- ").and_then(|rest| {
            rest.strip_suffix(" stdout ----")
                .or_else(|| rest.strip_suffix(" stderr ----"))
        }) {
            flush(&mut current, &mut items);
            blocks.push(name.to_owned());
            current = Some(Item::test(name, error_lines));
            continue;
        }
        if error_start(line) {
            flush(&mut current, &mut items);
            current = Some(Item::error(line, error_lines));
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
            named.push((name.to_owned(), name.to_owned()));
            continue;
        }
        if line == "failures:" || line.starts_with("test result:") {
            flush(&mut current, &mut items);
            continue;
        }
        // Every runner sees the line (some keep state); the first that starts something wins.
        let mut ended = false;
        let mut start = None;
        for runner in runners {
            match runner_line(*runner, line, &mut scan, error_lines) {
                Some(Start::End) => ended = true,
                Some(found) => {
                    start = Some(found);
                    break;
                }
                None => {}
            }
        }
        match start {
            Some(Start::Block(item, key)) => {
                flush(&mut current, &mut items);
                blocks.extend(key);
                current = Some(item);
                continue;
            }
            Some(Start::Name(key, text)) => {
                flush(&mut current, &mut items);
                named.push((key, text));
                continue;
            }
            Some(Start::Skip) => continue,
            Some(Start::End) | None if ended => {
                flush(&mut current, &mut items);
                continue;
            }
            Some(Start::End) | None => {}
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
        if item.title_open {
            let (part, closed) = match line.strip_suffix(':') {
                Some(part) => (part, true),
                None => (line, false),
            };
            item.lines[0].push(' ');
            item.lines[0].push_str(part);
            item.title_open = !closed;
            continue;
        }
        if !noise(line) && (item.keep)(line) && item.lines.len() < item.limit {
            item.lines.push(line.to_owned());
        }
    }
    flush(&mut current, &mut items);
    for (key, text) in named {
        if !blocks.iter().any(|block| same_test(block, &key)) {
            items.push(vec![text]);
        }
    }
    // A failure printed twice (msbuild repeats its errors, jest its failing tests) shows once.
    let mut unique: Vec<Vec<String>> = Vec::new();
    for item in items {
        if !unique.contains(&item) {
            unique.push(item);
        }
    }
    let mut items = unique;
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

/// Whether a block and a summary line name the same test: equal, or one is the other with a
/// module, class or file path in front (`tests/x.py::T::t` and `T.t`).
fn same_test(block: &str, name: &str) -> bool {
    let normal = |text: &str| {
        text.replace("::", ".")
            .replace(" > ", ".")
            .replace(" \u{203a} ", ".")
            .replace('/', ".")
    };
    let (block, name) = (normal(block), normal(name));
    let (long, short) = if block.len() >= name.len() {
        (&block, &name)
    } else {
        (&name, &block)
    };
    long == short || long.ends_with(&format!(".{short}"))
}

/// What `line` means in the output of `runner`.
fn runner_line(runner: Runner, line: &str, scan: &mut Scan, error_lines: usize) -> Option<Start> {
    match runner {
        // Cargo's shapes are read for every command, before the runners.
        Runner::Cargo => None,
        Runner::Pytest => pytest_line(line, error_lines),
        Runner::Go => go_line(line, scan, error_lines),
        Runner::Jest => jest_line(line, error_lines),
        Runner::Vitest => vitest_line(line, error_lines),
        Runner::Mocha => mocha_line(line, scan, error_lines),
        Runner::Maven => maven_line(line, scan, error_lines),
        Runner::Gradle => gradle_line(line, error_lines),
        Runner::Ctest => ctest_line(line, scan, error_lines),
        Runner::Dotnet => dotnet_line(line, error_lines),
    }
}

/// pytest: `____ test_div ____` opens a failure (only its `E` lines and the `file.py:8:` line
/// are kept); `FAILED tests/x.py::test_div - msg` in the short summary names one.
fn pytest_line(line: &str, error_lines: usize) -> Option<Start> {
    if line.starts_with("==") {
        return Some(Start::End);
    }
    let inner = line.trim_matches('_');
    if line.starts_with('_')
        && line.ends_with('_')
        && inner.starts_with(' ')
        && inner.ends_with(' ')
        && !inner.trim().is_empty()
    {
        let name = inner.trim();
        let key = [
            "ERROR at setup of ",
            "ERROR at teardown of ",
            "ERROR collecting ",
        ]
        .iter()
        .find_map(|prefix| name.strip_prefix(prefix))
        .unwrap_or(name);
        return Some(Start::Block(
            Item::test(name, error_lines).keep(pytest_keep),
            Some(key.to_owned()),
        ));
    }
    let rest = line
        .strip_prefix("FAILED ")
        .or_else(|| line.strip_prefix("ERROR "))?;
    let id = rest.split_once(" - ").map_or(rest, |(id, _)| id);
    Some(Start::Name(id.to_owned(), rest.to_owned()))
}

fn pytest_keep(line: &str) -> bool {
    line.starts_with("E ")
        || line.split_once(": ").is_some_and(|(place, _)| {
            place
                .rsplit_once(".py:")
                .is_some_and(|(_, number)| number.parse::<u64>().is_ok())
        })
}

/// go test: `--- FAIL: TestX (0.00s)` opens a failure. Under `-v` a test's log comes before that
/// line, after `=== RUN   TestX`, so it is kept per test until the test fails. `panic:` and
/// compiler errors (`./x.go:9:2: undefined: y`) are failures too.
fn go_line(line: &str, scan: &mut Scan, error_lines: usize) -> Option<Start> {
    for marker in ["=== RUN", "=== CONT", "=== PAUSE", "=== NAME"] {
        if let Some(name) = line.strip_prefix(marker) {
            scan.go_test = Some(name.trim().to_owned());
            return Some(Start::End);
        }
    }
    if let Some(rest) = line.strip_prefix("--- FAIL: ") {
        let name = rest.rsplit_once(" (").map_or(rest, |(name, _)| name).trim();
        let mut item = Item::test(name, error_lines).stop_at_blank();
        for log in scan.go_logs.remove(name).unwrap_or_default() {
            if item.lines.len() < item.limit {
                item.lines.push(log);
            }
        }
        scan.go_test = None;
        return Some(Start::Block(item, Some(name.to_owned())));
    }
    if line.starts_with("--- PASS: ")
        || line.starts_with("--- SKIP: ")
        || matches!(line, "PASS" | "FAIL")
        || line.starts_with("ok ")
        || line.starts_with("FAIL\t")
        || line.starts_with("? ")
    {
        scan.go_test = None;
        return Some(Start::End);
    }
    if line.starts_with("panic: ") {
        scan.go_test = None;
        return Some(Start::Block(
            Item::test(line, error_lines).stop_at_blank(),
            None,
        ));
    }
    if go_compile_error(line) {
        return Some(Start::Block(Item::error(line, error_lines), None));
    }
    if let Some(test) = &scan.go_test
        && !line.is_empty()
    {
        let logs = scan.go_logs.entry(test.clone()).or_default();
        if logs.len() < error_lines {
            logs.push(line.to_owned());
        }
        return Some(Start::Skip);
    }
    None
}

/// `./calc_test.go:9:2: undefined: Mul`: a go file, a line and a column.
fn go_compile_error(line: &str) -> bool {
    let Some((place, _)) = line.split_once(": ") else {
        return false;
    };
    let mut parts = place.rsplitn(3, ':');
    let (Some(column), Some(row), Some(file)) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    file.ends_with(".go") && row.parse::<u64>().is_ok() && column.parse::<u64>().is_ok()
}

/// jest: `● Suite › test` opens a failure; the code frame and stack are left out.
fn jest_line(line: &str, error_lines: usize) -> Option<Start> {
    if let Some(name) = line.strip_prefix("\u{25cf} ") {
        let name = name.trim();
        return Some(Start::Block(
            Item::test(name, error_lines).keep(jest_keep),
            Some(name.to_owned()),
        ));
    }
    [
        "Test Suites:",
        "Tests:",
        "PASS ",
        "FAIL ",
        "Summary of all failing tests",
    ]
    .iter()
    .any(|prefix| line.starts_with(prefix))
    .then_some(Start::End)
}

fn jest_keep(line: &str) -> bool {
    no_stack(line) && !noise(line.trim_start_matches('>').trim_start())
}

/// vitest: `FAIL  file > suite > test` opens a failure; `× suite > test 3ms` in the run list
/// names one.
fn vitest_line(line: &str, error_lines: usize) -> Option<Start> {
    if let Some(name) = line.strip_prefix("FAIL ").map(str::trim)
        && name.contains(" > ")
    {
        return Some(Start::Block(
            Item::test(name, error_lines).keep(vitest_keep),
            Some(name.to_owned()),
        ));
    }
    if let Some(rest) = line.strip_prefix("\u{d7} ") {
        let name = rest
            .rsplit_once(' ')
            .filter(|(_, time)| {
                time.ends_with("ms") && time.starts_with(|c: char| c.is_ascii_digit())
            })
            .map_or(rest, |(name, _)| name)
            .trim();
        return Some(Start::Name(name.to_owned(), name.to_owned()));
    }
    (line.starts_with('\u{23af}') || line.starts_with("Test Files ") || line.starts_with("Tests "))
        .then_some(Start::End)
}

fn vitest_keep(line: &str) -> bool {
    no_stack(line) && line != "- Expected" && line != "+ Received"
}

/// mocha: after `N failing`, `1) Suite` opens a failure whose title runs to the line ending in
/// `:`.
fn mocha_line(line: &str, scan: &mut Scan, error_lines: usize) -> Option<Start> {
    let mut words = line.split_whitespace();
    if let (Some(count), Some(label)) = (words.next(), words.next())
        && count.parse::<u64>().is_ok()
        && matches!(label, "passing" | "failing" | "pending")
    {
        scan.mocha_failing |= label == "failing";
        return Some(Start::End);
    }
    if !scan.mocha_failing {
        return None;
    }
    let (number, title) = line.split_once(") ")?;
    number.parse::<u64>().ok()?;
    let (title, closed) = match title.strip_suffix(':') {
        Some(title) => (title, true),
        None => (title, false),
    };
    let mut item = Item::test(title, error_lines).keep(mocha_keep);
    item.title_open = !closed;
    Some(Start::Block(item, None))
}

fn mocha_keep(line: &str) -> bool {
    no_stack(line) && line != "+ expected - actual"
}

/// maven surefire (log levels already removed): `Class.test -- Time elapsed: ... <<< FAILURE!`
/// (surefire 3) or `test(Class)  Time elapsed: ... <<< ERROR!` (surefire 2) opens a failure;
/// the `Failures:` and `Errors:` lists under `Results:` name them; javac errors
/// (`Calc.java:[12,16] cannot find symbol`) are failures too.
fn maven_line(line: &str, scan: &mut Scan, error_lines: usize) -> Option<Start> {
    if matches!(line, "Failures:" | "Errors:") {
        scan.maven_list = true;
        return Some(Start::End);
    }
    if line.is_empty() {
        scan.maven_list = false;
        return None;
    }
    if line.starts_with("Tests run:")
        || line == "Results:"
        || line.starts_with("BUILD ")
        || line.starts_with("Failed to execute goal")
        || line.starts_with("Running ")
    {
        scan.maven_list = false;
        return Some(Start::End);
    }
    if scan.maven_list {
        let key = line.split_once(':').map_or(line, |(key, _)| key).trim();
        return Some(Start::Name(key.to_owned(), line.to_owned()));
    }
    if line.contains(" <<< FAILURE!") || line.contains(" <<< ERROR!") {
        let name = line
            .split("Time elapsed")
            .next()
            .unwrap_or(line)
            .trim()
            .trim_end_matches('-')
            .trim();
        let key = match name.strip_suffix(')').and_then(|name| name.split_once('(')) {
            Some((method, class)) => format!("{class}.{method}"),
            None => name.to_owned(),
        };
        return Some(Start::Block(
            Item::test(key.clone(), error_lines)
                .stop_at_blank()
                .keep(no_stack),
            Some(key),
        ));
    }
    (line.contains(".java:[") || line.contains(".kt:["))
        .then(|| Start::Block(Item::error(line, error_lines), None))
}

/// gradle: `Class > test() FAILED` opens a failure; javac (`Calc.java:12: error: ...`) and
/// kotlinc (`e: file.kt:12:5 ...`) errors are failures too.
fn gradle_line(line: &str, error_lines: usize) -> Option<Start> {
    if !line.starts_with("> ") && line.contains(" > ") {
        if let Some(name) = line.strip_suffix(" FAILED") {
            return Some(Start::Block(
                Item::test(name, error_lines).stop_at_blank().keep(no_stack),
                Some(name.to_owned()),
            ));
        }
        if line.ends_with(" PASSED") || line.ends_with(" SKIPPED") {
            return Some(Start::End);
        }
    }
    if line.starts_with("e: ") || (line.contains(".java:") && line.contains(": error: ")) {
        return Some(Start::Block(Item::error(line, error_lines), None));
    }
    (line.starts_with("FAILURE: ")
        || line.starts_with("* What went wrong")
        || line.contains(" tests completed")
        || line.contains(" test completed"))
    .then_some(Start::End)
}

/// ctest: a result line with a failing status opens a failure (with `--output-on-failure` the
/// test's output follows); the `The following tests FAILED:` list names them.
fn ctest_line(line: &str, scan: &mut Scan, error_lines: usize) -> Option<Start> {
    if let Some((name, status)) = test_output::ctest_line(line) {
        scan.ctest_list = false;
        if status.starts_with("Passed") || test_output::ctest_not_run(status) {
            return Some(Start::End);
        }
        let status = status.split("  ").next().unwrap_or(status).trim();
        return Some(Start::Block(
            Item::test(format!("{name} ({status})"), error_lines).stop_at_blank(),
            Some(name.to_owned()),
        ));
    }
    if line == "The following tests FAILED:" {
        scan.ctest_list = true;
        return Some(Start::End);
    }
    if scan.ctest_list {
        if let Some((number, rest)) = line.split_once(" - ")
            && number.trim().parse::<u64>().is_ok()
        {
            let key = rest.rsplit_once(" (").map_or(rest, |(name, _)| name);
            return Some(Start::Name(key.to_owned(), rest.to_owned()));
        }
        scan.ctest_list = false;
    }
    let start = line
        .strip_prefix("Start ")
        .and_then(|rest| rest.split_once(':'));
    (start.is_some_and(|(number, _)| number.trim().parse::<u64>().is_ok())
        || line.contains("% tests passed, ")
        || line.starts_with("The following tests did not run")
        || line.starts_with("Total Test time"))
    .then_some(Start::End)
}

/// dotnet test: `Failed Namespace.Class.Test [4 ms]` opens a failure, up to `Stack Trace:`;
/// compiler errors (`Calc.cs(12,16): error CS0103: ...`, also tsc's) are failures too.
fn dotnet_line(line: &str, error_lines: usize) -> Option<Start> {
    if let Some(rest) = line.strip_prefix("Failed ")
        && rest.ends_with(']')
        && let Some((name, _)) = rest.rsplit_once(" [")
    {
        return Some(Start::Block(
            Item::test(name, error_lines).keep(dotnet_keep),
            Some(name.to_owned()),
        ));
    }
    if line.contains("): error ") {
        return Some(Start::Block(Item::error(line, error_lines), None));
    }
    (matches!(line, "Stack Trace:" | "Standard Output Messages:")
        || line.starts_with("Passed!")
        || line.starts_with("Failed!")
        || line.starts_with("Passed ")
        || line.starts_with("Build FAILED")
        || line.ends_with("Warning(s)")
        || line.ends_with("Error(s)"))
    .then_some(Start::End)
}

fn dotnet_keep(line: &str) -> bool {
    no_stack(line) && line != "Error Message:"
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

/// The least the fix rounds of one check may spend in total, whatever the first run used: a
/// fix round re-reads the failure and the touched files, so even a small job needs room for one.
pub const FIX_ALLOWANCE_FLOOR: u64 = 300_000;
/// The fix rounds of one check may spend up to the first run's tokens divided by this. A big
/// job re-reads more context per round, so its allowance grows with it, but the rounds fix a
/// short failure digest and should cost well under the work itself.
pub const FIX_ALLOWANCE_DIVISOR: u64 = 2;

/// Tokens the fix rounds of one check may spend in total, the first run left out:
/// `max(FIX_ALLOWANCE_FLOOR, first_run / FIX_ALLOWANCE_DIVISOR)`. The first run is not counted
/// against it, so a job that passes the first time costs nothing for tests, and a big job is not
/// refused a fix round just for being big.
pub fn fix_allowance(first_run: u64) -> u64 {
    FIX_ALLOWANCE_FLOOR.max(first_run / FIX_ALLOWANCE_DIVISOR)
}

/// The prompt that resumes the agent for one fix round.
pub fn fix_prompt(digest: &str, round: usize, max: usize) -> String {
    format!(
        "Roomia ran the room's check in the merge queue, on your work merged onto the room's \
         branch. It failed twice in a row, so these failures are not flaky, and nothing landed. \
         Your checkout holds your own work, not what landed on the branch after you started. Fix \
         the failures here and finish again; roomia merges and tests your work again after you \
         (fix round {round} of {max}). Do not skip or weaken the failing checks.\n\n{digest}"
    )
}

/// The prompt that resumes the agent after a check command hit its time limit: a timeout is
/// not a code failure, so the agent runs the check again and only touches code on a repeat.
pub fn timeout_prompt(digest: &str, round: usize, max: usize) -> String {
    format!(
        "Roomia ran the room's check in the merge queue, on your work merged onto the room's \
         branch. A check command hit its time limit, which is not a code failure unless the code \
         made it slow. Nothing landed. Run the check again here if you can and finish again; \
         roomia merges and tests your work again after you (fix round {round} of {max}). Only \
         change code if the same command times out again on its own.\n\n{digest}"
    )
}

/// The `[check]` limits for one job.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Limits {
    pub max_resumes: usize,
    pub stop_without_progress: bool,
    /// Tokens the fix rounds of this check may spend together, the first run left out (see
    /// [`fix_allowance`]); `None` for no limit. A round that starts always finishes; the next
    /// one starts only while the rounds so far stay under it.
    pub budget: Option<u64>,
}

/// How the check ended: it passed, it was skipped, or it blocked the job.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateState {
    Passed,
    Skipped,
    Blocked,
}

/// The end of a job's check, stored on the job result as `check`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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
    /// Commands of a passing check whose output printed a skip note, so a green check does not
    /// hide a skipped case.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<String>,
    /// Input plus output tokens of the job, fix rounds included.
    pub tokens: u64,
    /// Input plus output tokens of the fix rounds alone.
    pub fix_tokens: u64,
    /// The fix-round allowance (`Limits::budget`), not a whole-job budget.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget: Option<u64>,
    /// The block came from a check command's time limit, not a code failure.
    #[serde(default, skip_serializing_if = "is_false")]
    pub timed_out: bool,
}

impl GateOutcome {
    /// The outcome as JSON, the form roomia stores on the job result.
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or_default()
    }

    /// The blocked job's error for the leader: the reason and the digest.
    pub fn blocked_text(&self) -> String {
        match &self.digest {
            Some(digest) => format!("Check: {}\n{digest}", self.reason),
            None => format!("Check: {}", self.reason),
        }
    }
}

/// The queue test runs and fix rounds of one job so far. They live on the job record, so the
/// limits also count across a leader review, a `roomia merge retry` and a new roomia process.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Rounds {
    /// How often the queue tested the job.
    pub runs: usize,
    /// How often the agent's session was resumed.
    pub resumes: usize,
    /// Input plus output tokens the job used before its first fix round.
    pub tokens: u64,
    /// Input plus output tokens of the fix rounds alone.
    pub fix_tokens: u64,
    /// The failures the last fix round was asked to fix.
    pub digest: Option<String>,
    /// The session was resumed once because the job only wrote under `deliverables/` (#390).
    pub sent_back: bool,
}

/// What follows a test run: the agent's session resumes with this prompt, or the rounds are over.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Next {
    Resume(String),
    Ended(GateOutcome),
}

impl Rounds {
    /// Counts one test run and decides what follows: a pass, a skip or a limit ends the rounds,
    /// any other failure resumes the agent. Only the fix rounds count against `limits.budget`.
    pub fn after(&mut self, limits: &Limits, cannot_resume: Option<&str>, run: CheckRun) -> Next {
        self.runs += 1;
        let mut outcome = GateOutcome {
            state: GateState::Passed,
            reason: String::new(),
            digest: None,
            runs: self.runs,
            resumes: self.resumes,
            passed_on_retry: false,
            skipped: Vec::new(),
            tokens: self.tokens.saturating_add(self.fix_tokens),
            fix_tokens: self.fix_tokens,
            budget: limits.budget,
            timed_out: false,
        };
        let (digest, timed_out) = match run {
            CheckRun::Skipped(reason) => {
                outcome.state = GateState::Skipped;
                outcome.reason = reason;
                return Next::Ended(outcome);
            }
            CheckRun::Passed {
                on_retry,
                commands,
                skipped,
            } => {
                outcome.passed_on_retry = on_retry;
                outcome.skipped = skipped;
                outcome.reason = match (outcome.resumes, on_retry) {
                    (0, false) => format!("passed ({commands} command{})", plural(commands)),
                    (0, true) => "passed on the retry".into(),
                    (rounds, _) => format!("passed after {rounds} fix round{}", plural(rounds)),
                };
                return Next::Ended(outcome);
            }
            CheckRun::Killed(reason) => {
                outcome.state = GateState::Blocked;
                outcome.reason = reason;
                return Next::Ended(outcome);
            }
            CheckRun::Failed { digest } => (digest, false),
            CheckRun::TimedOut { digest } => (digest, true),
        };
        let (resumes, spent) = (self.resumes, self.fix_tokens);
        let stop = if let Some(why) = cannot_resume {
            Some(if timed_out {
                format!("the check hit its time limit and the agent cannot try again ({why})")
            } else {
                format!("the check failed twice in a row and the agent cannot fix it ({why})")
            })
        } else if limits.stop_without_progress && self.digest.as_deref() == Some(digest.as_str()) {
            Some(format!(
                "no progress: the same {} after fix round {resumes} \
                 (stop_without_progress)",
                if timed_out { "timeout" } else { "failures" }
            ))
        } else if resumes >= limits.max_resumes {
            Some(format!(
                "the check {} after {resumes} fix round{} (max_resumes = {})",
                if timed_out {
                    "still hit its time limit"
                } else {
                    "still fails"
                },
                plural(resumes),
                limits.max_resumes
            ))
        } else if let Some(allowance) = limits.budget
            && spent >= allowance
        {
            Some(format!(
                "the check {} after {resumes} fix round{} and they used {spent} of \
                 their {allowance}-token fix allowance (the larger of {FIX_ALLOWANCE_FLOOR} and \
                 the first run's tokens / {FIX_ALLOWANCE_DIVISOR}), so no further round started",
                if timed_out {
                    "still hit its time limit"
                } else {
                    "still fails"
                },
                plural(resumes)
            ))
        } else {
            None
        };
        if let Some(reason) = stop {
            outcome.state = GateState::Blocked;
            outcome.reason = reason;
            outcome.digest = Some(digest);
            outcome.timed_out = timed_out;
            return Next::Ended(outcome);
        }
        self.resumes += 1;
        let prompt = if timed_out {
            timeout_prompt(&digest, self.resumes, limits.max_resumes)
        } else {
            fix_prompt(&digest, self.resumes, limits.max_resumes)
        };
        self.digest = Some(digest);
        Next::Resume(prompt)
    }
}

fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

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
            skipped: Vec::new(),
        }
    }

    /// Plays back check results and records each fix prompt.
    fn play(
        limits: &Limits,
        cannot_resume: Option<&str>,
        runs: Vec<CheckRun>,
    ) -> (GateOutcome, Vec<String>) {
        let mut rounds = Rounds::default();
        let mut prompts = Vec::new();
        for run in runs {
            match rounds.after(limits, cannot_resume, run) {
                Next::Resume(prompt) => {
                    prompts.push(prompt);
                    rounds.fix_tokens += 100;
                }
                Next::Ended(outcome) => return (outcome, prompts),
            }
        }
        panic!("the rounds did not end: {rounds:?}");
    }

    fn outcome(state: TestState, command: &str, excerpt: &str) -> TestOutcome {
        TestOutcome {
            state,
            counts: None,
            excerpt: excerpt.into(),
            reason: None,
            commands: vec![TestCommandOutcome {
                killed: false,
                low_memory: false,
                ceiling_hit: None,
                folder: PathBuf::new(),
                command: command.into(),
                state,
                status: Some(101),
                timed_out: false,
                retried: true,
                first_failure: None,
                excerpt: excerpt.into(),
                counts: None,
                skip_reason: None,
            }],
            covered: Vec::new(),
        }
    }

    #[test]
    fn a_command_that_fails_once_then_passes_lets_the_job_finish() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let script = "if [ -f marker ]; then exit 0; else touch marker; echo flaky; exit 1; fi";
        // Git for Windows' `sh` can take seconds to start on a loaded runner, and a timeout is
        // never retried: the limit only bounds a hang.
        let timeout = Duration::from_secs(60);
        let run = test_runner::run(
            dir.path(),
            &[TestCmd {
                folder: PathBuf::new(),
                command: script.into(),
            }],
            &RunOpts {
                timeout,
                retry_failed: true,
                kill_pause: Duration::ZERO,
                env: Default::default(),
                tail_lines: PARSE_LINES,
                admission: None,
                gate_test_threads: None,
            },
        );
        let check = from_outcome(&run, 3, timeout);
        assert_eq!(
            check,
            CheckRun::Passed {
                on_retry: true,
                commands: 1,
                skipped: Vec::new(),
            }
        );
        let (outcome, prompts) = play(&limits(2), None, vec![check]);
        assert_eq!(outcome.state, GateState::Passed);
        assert!(outcome.passed_on_retry);
        assert_eq!((outcome.runs, outcome.resumes), (1, 0));
        assert!(prompts.is_empty());
        Ok(())
    }

    /// The commands of `roomia check` take ledger entries through the room's admission gate, the
    /// same one the merge gate builds, so they count toward `max_parallel_gates` (issue 268).
    #[test]
    fn the_check_builds_run_opts_with_the_rooms_admission_gate() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path().join("room"))?;
        let opts = run_opts(&room, &RoomPolicy::default());
        let gate = opts
            .admission
            .expect("the check admits through the room's ledger");
        assert_eq!(gate.dir, room.path().join("admission"));
        assert!(gate.yields);
        assert_eq!(opts.gate_test_threads, None);
        let mut policy = RoomPolicy::default();
        policy.admission.enabled = false;
        policy.merge.gate_test_threads = Some(2);
        let opts = run_opts(&room, &policy);
        assert!(opts.admission.is_none());
        assert_eq!(opts.gate_test_threads, Some(2));
        Ok(())
    }

    #[test]
    fn a_waiting_check_shows_the_reason_as_the_job_phase() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path().join("room"))?;
        let record = room.path().join("jobs");
        std::fs::create_dir_all(&record)?;
        std::fs::write(
            record.join("abcde.json"),
            serde_json::json!({
                "id": "abcde",
                "agent": "codex",
                "task": "t",
                "status": "running",
                "pid": std::process::id(),
                "started": "2026-01-01T00:00:00Z",
            })
            .to_string(),
        )?;
        let reason = "waiting for memory: needs 4096 MB";
        waiting_phase(&room, None)(reason);
        waiting_phase(&room, Some("abcde".into()))(reason);
        let job: Value = serde_json::from_slice(&std::fs::read(record.join("abcde.json"))?)?;
        assert_eq!(job["phase"], reason);
        Ok(())
    }

    /// `roomia check` has no job on its thread, so the job comes from the call's variables.
    #[test]
    fn a_check_outside_the_job_process_takes_the_job_from_its_environment() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path().join("room"))?;
        let env = |job_room: PathBuf| {
            move |name: &str| match name {
                "ROOMIA_JOB" => Some(OsString::from("abcde")),
                "ROOMIA_JOB_ROOM" => Some(job_room.clone().into_os_string()),
                _ => None,
            }
        };
        let own = env(room.path().to_owned());
        assert_eq!(phase_job(&room, None, &own).as_deref(), Some("abcde"));
        assert_eq!(
            phase_job(&room, Some("fghij".into()), &own).as_deref(),
            Some("fghij")
        );
        assert_eq!(phase_job(&room, None, env(dir.path().join("other"))), None);
        assert_eq!(phase_job(&room, None, |_| None), None);
        Ok(())
    }

    /// A check killed by a signal twice blocks the job without a fix round or fix tokens.
    #[test]
    #[cfg_attr(not(unix), ignore = "POSIX signals; Windows has no kill -9")]
    fn a_check_killed_by_a_signal_blocks_without_resuming_the_agent() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let run = test_runner::run(
            dir.path(),
            &[TestCmd {
                folder: PathBuf::new(),
                command: "kill -9 $$".into(),
            }],
            &RunOpts {
                timeout: Duration::from_secs(5),
                retry_failed: true,
                kill_pause: Duration::ZERO,
                env: Default::default(),
                tail_lines: PARSE_LINES,
                admission: None,
                gate_test_threads: None,
            },
        );
        let check = from_outcome(&run, 3, Duration::from_secs(600));
        assert!(matches!(check, CheckRun::Killed(_)), "{check:?}");
        let (outcome, prompts) = play(&limits(2), None, vec![check, passed()]);
        assert_eq!(outcome.state, GateState::Blocked);
        assert_eq!(
            (outcome.runs, outcome.resumes, outcome.fix_tokens),
            (1, 0, 0)
        );
        assert!(prompts.is_empty());
        assert!(outcome.digest.is_none());
        assert!(
            outcome.reason.contains("killed by a signal"),
            "{}",
            outcome.reason
        );
        assert!(outcome.reason.contains("memory"), "{}", outcome.reason);
        assert_eq!(
            crate::estimates::dirty_done(&outcome.blocked_text(), ""),
            Some("blocked: gate SIGKILLed")
        );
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

    /// Plays the runs with `first` tokens before them and every fix round costing `round`.
    fn play_tokens(
        limits: &Limits,
        first: u64,
        round: u64,
        runs: Vec<CheckRun>,
    ) -> (GateOutcome, usize) {
        let mut rounds = Rounds {
            tokens: first,
            ..Rounds::default()
        };
        for run in runs {
            match rounds.after(limits, None, run) {
                Next::Resume(_) => rounds.fix_tokens += round,
                Next::Ended(outcome) => return (outcome, rounds.resumes),
            }
        }
        panic!("the rounds did not end: {rounds:?}");
    }

    #[test]
    fn the_fix_allowance_is_a_floor_or_half_the_first_run() {
        assert_eq!(fix_allowance(0), FIX_ALLOWANCE_FLOOR);
        assert_eq!(fix_allowance(55_000), 300_000);
        assert_eq!(fix_allowance(3_810_983), 1_905_491);
    }

    #[test]
    fn a_job_far_over_its_old_budget_still_gets_its_first_fix_round() {
        // Job 80j9c: the old whole-job budget was 683110; five times that used to block it.
        let first = 5 * 683_110;
        let mut big = limits(2);
        big.budget = Some(fix_allowance(first));
        let (outcome, rounds) = play_tokens(&big, first, 200_000, vec![failed("- a"), passed()]);
        assert_eq!(rounds, 1);
        assert_eq!(outcome.state, GateState::Passed);
        assert_eq!(outcome.tokens, first + 200_000);
        assert_eq!(outcome.fix_tokens, 200_000);
        assert_eq!(outcome.budget, Some(1_707_775));
    }

    #[test]
    fn the_fix_allowance_stops_the_rounds_once_spent() {
        // A small first run gets the floor; the round that crosses it still finishes.
        let mut small = limits(5);
        small.budget = Some(fix_allowance(10_000));
        let (outcome, rounds) = play_tokens(
            &small,
            10_000,
            200_000,
            vec![failed("- a"), failed("- b"), failed("- c")],
        );
        assert_eq!(rounds, 2);
        assert_eq!(outcome.state, GateState::Blocked);
        assert_eq!(outcome.fix_tokens, 400_000);
        assert_eq!(outcome.tokens, 410_000);
        assert!(
            outcome.reason.contains("fix allowance"),
            "{}",
            outcome.reason
        );
        assert_eq!(outcome.digest.as_deref(), Some("- c"));

        // `None` means no limit: max_resumes stops instead.
        let (outcome, rounds) = play_tokens(
            &limits(3),
            10_000,
            10_000_000,
            vec![failed("- a"), failed("- b"), failed("- c"), failed("- d")],
        );
        assert_eq!(rounds, 3);
        assert!(
            outcome.reason.contains("max_resumes = 3"),
            "{}",
            outcome.reason
        );
    }

    #[test]
    fn max_resumes_and_the_same_failure_still_stop_under_the_allowance() {
        let mut roomy = limits(2);
        roomy.budget = Some(fix_allowance(4_000_000));
        let (outcome, rounds) = play_tokens(
            &roomy,
            4_000_000,
            1_000,
            vec![failed("- one"), failed("- two"), failed("- three")],
        );
        assert_eq!(rounds, 2);
        assert_eq!(outcome.state, GateState::Blocked);
        assert!(
            outcome.reason.contains("max_resumes = 2"),
            "{}",
            outcome.reason
        );

        let (outcome, rounds) = play_tokens(
            &roomy,
            4_000_000,
            1_000,
            vec![failed("- same"), failed("- same")],
        );
        assert_eq!(rounds, 1);
        assert_eq!(outcome.state, GateState::Blocked);
        assert!(outcome.reason.contains("no progress"), "{}", outcome.reason);
        assert!(
            outcome.reason.contains("stop_without_progress"),
            "{}",
            outcome.reason
        );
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

    /// The rounds come back from the job record, so a retry in another process does not start
    /// the count, or the search for progress, again.
    #[test]
    fn saved_rounds_keep_their_limits() -> Result<()> {
        let mut rounds = Rounds::default();
        assert!(matches!(
            rounds.after(&limits(2), None, failed("- a")),
            Next::Resume(_)
        ));
        let mut saved: Rounds = serde_json::from_value(serde_json::to_value(&rounds)?)?;
        assert_eq!(saved, rounds);
        let Next::Ended(outcome) = saved.after(&limits(2), None, failed("- a")) else {
            panic!("the same failures resumed the agent again");
        };
        assert_eq!((outcome.runs, outcome.resumes), (2, 1));
        assert!(outcome.reason.contains("no progress"), "{}", outcome.reason);
        Ok(())
    }

    #[test]
    fn a_green_check_lists_commands_that_printed_a_skip_note() {
        let command = |name: &str, excerpt: &str| crate::test_runner::TestCommandOutcome {
            folder: Default::default(),
            command: name.into(),
            state: TestState::Passed,
            status: Some(0),
            timed_out: false,
            killed: false,
            low_memory: false,
            ceiling_hit: None,
            retried: false,
            first_failure: None,
            excerpt: excerpt.into(),
            counts: None,
            skip_reason: None,
        };
        let run = TestOutcome {
            state: TestState::Passed,
            counts: None,
            excerpt: String::new(),
            reason: None,
            commands: vec![
                command("make a", "ok\n  Skipping the slow case\ndone"),
                command("make b", "all fine"),
                command("make c", "1 test skipped"),
            ],
            covered: Vec::new(),
        };
        let check = from_outcome(&run, 3, Duration::from_secs(600));
        let (outcome, _) = play(&limits(2), None, vec![check]);
        assert_eq!(outcome.state, GateState::Passed);
        assert_eq!(
            outcome.skipped,
            ["make a: Skipping the slow case", "make c: 1 test skipped"]
        );
    }

    #[test]
    fn a_skipped_check_does_not_resume_the_agent() {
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

    /// The digest of one failing command, without its header line.
    fn failure_digest(command: &str, excerpt: &str) -> String {
        let text = digest(&outcome(TestState::Failed, command, excerpt), 3);
        let (header, rest) = text.split_once('\n').unwrap_or((&text, ""));
        assert_eq!(header, format!("`{command}` failed twice (exit 101)"));
        rest.to_owned()
    }

    #[test]
    fn the_digest_points_at_the_failing_test_of_each_runner() {
        use crate::test_output::fixtures::*;
        let cases: &[(&str, &str, &str)] = &[
            (
                "python -m pytest",
                PYTEST_FAILED,
                "- test_div\n  \
                 E       assert 3.0 == 2\n  \
                 E        +  where 3.0 = div(6, 2)\n  \
                 tests/test_calc.py:8: AssertionError\n\
                 - TestCalc.test_sub\n  \
                 E       assert 2 == 1\n  \
                 E        +  where 2 = sub(3, 1)\n  \
                 tests/test_calc.py:13: AssertionError",
            ),
            (
                "pytest",
                PYTEST_MIXED,
                "- ERROR at setup of test_query\n  \
                 E       ConnectionRefusedError: [Errno 111] Connection refused\n  \
                 tests/conftest.py:6: ConnectionRefusedError\n\
                 - test_div\n  \
                 E       assert 3.0 == 2\n  \
                 tests/test_calc.py:8: AssertionError",
            ),
            (
                "go test -v ./...",
                GO_MIXED,
                "- TestDiv\n\
                 - TestDiv/by_two\n  \
                 calc_test.go:21: Div(6, 2) = 3, want 2",
            ),
            (
                "go test ./...",
                GO_QUIET_FAILED,
                "- TestDiv\n  calc_test.go:14: Div(6, 2) = 3, want 2",
            ),
            (
                "go test ./...",
                GO_BUILD_FAILED,
                "- ./calc_test.go:9:2: undefined: Mul",
            ),
            (
                "npx jest",
                JEST_FAILED,
                "- Calculator \u{203a} divides\n  \
                 expect(received).toBe(expected) // Object.is equality\n  \
                 Expected: 2\n  \
                 Received: 3",
            ),
            (
                "npx vitest run",
                VITEST_FAILED,
                "- src/calc.test.ts > Calculator > divides\n  \
                 AssertionError: expected 3 to be 2 // Object.is equality\n  \
                 - 2\n  \
                 + 3",
            ),
            (
                "npx mocha",
                MOCHA_MIXED,
                "- Calculator divides\n  \
                 AssertionError [ERR_ASSERTION]: Expected values to be strictly equal:\n  \
                 3 !== 2\n\
                 - Parser rejects letters\n  \
                 Error: expected parse to throw",
            ),
            (
                "mvn test",
                MAVEN_FAILED,
                "- com.example.CalculatorTest.testDivide\n  \
                 org.opentest4j.AssertionFailedError: expected: <2> but was: <3>\n\
                 - com.example.CalculatorTest.testSubtract\n  \
                 org.opentest4j.AssertionFailedError: expected: <1> but was: <2>",
            ),
            (
                "./mvnw test",
                MAVEN_MIXED,
                "- com.example.CalculatorTest.testDivide\n  \
                 org.opentest4j.AssertionFailedError: expected: <2> but was: <3>\n\
                 - com.example.CalculatorTest.testParse\n  \
                 java.lang.NumberFormatException: For input string: \"x\"",
            ),
            (
                "mvn -q test",
                MAVEN_COMPILE_FAILED,
                "- /work/calc/src/main/java/com/example/Calculator.java:[12,16] cannot find \
                 symbol\n  \
                 symbol:   variable y\n  \
                 location: class com.example.Calculator",
            ),
            (
                "./gradlew test",
                GRADLE_FAILED,
                "- CalculatorTest > testDivide()\n  \
                 org.opentest4j.AssertionFailedError at CalculatorTest.java:27\n\
                 - CalculatorTest > testSubtract()\n  \
                 org.opentest4j.AssertionFailedError at CalculatorTest.java:33",
            ),
            (
                "ctest --output-on-failure",
                CTEST_FAILED,
                "- div (Failed)\n  \
                 div(6, 2) = 3, want 2\n  \
                 /work/calc/tests/div.c:14: assertion failed\n\
                 - parse (Exception: SegFault)",
            ),
            ("ctest", CTEST_MIXED, "- div (Failed)\n- slow (Timeout)"),
            (
                "dotnet test",
                DOTNET_FAILED,
                "- Calc.Tests.CalculatorTests.Divide\n  \
                 Assert.Equal() Failure: Values differ\n  \
                 Expected: 2\n  \
                 Actual:   3",
            ),
            (
                // msbuild prints the error twice; the digest once.
                "dotnet test",
                DOTNET_BUILD_FAILED,
                "- /work/calc/src/Calc/Calculator.cs(12,16): error CS0103: The name 'y' does \
                 not exist in the current context [/work/calc/src/Calc/Calc.csproj]",
            ),
        ];
        for (command, excerpt, expected) in cases {
            assert_eq!(failure_digest(command, excerpt), *expected, "{command}");
        }
    }

    #[test]
    fn the_digest_reads_every_runner_for_an_unknown_command() {
        use crate::test_output::fixtures::*;
        // `make test` may run anything: the shapes of every runner are read.
        assert_eq!(
            failure_digest("make test", GO_MIXED),
            failure_digest("go test -v ./...", GO_MIXED)
        );
        assert_eq!(
            failure_digest("make test", JEST_FAILED),
            failure_digest("npx jest", JEST_FAILED)
        );
        assert_eq!(
            failure_digest("make test", PYTEST_FAILED),
            failure_digest("pytest", PYTEST_FAILED)
        );
        // A package script reads jest, vitest and mocha.
        assert_eq!(
            failure_digest("npm test", VITEST_FAILED),
            failure_digest("npx vitest run", VITEST_FAILED)
        );
        // A cargo command reads cargo's shapes only, as before.
        assert_eq!(
            failure_digest("cargo test", CARGO_FAILED),
            "- tests::divides\n  \
             thread 'tests::divides' panicked at src/lib.rs:20:9:\n  \
             assertion `left == right` failed\n  \
             left: 3"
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

    /// A command that sleeps past a tiny limit is a timeout, not a code failure: the digest
    /// and the fix-round prompt say so, and a repeat timeout blocks with `timed_out` set.
    #[test]
    fn a_timed_out_command_gets_timeout_wording_not_a_failure_digest() -> Result<()> {
        let timeout = Duration::from_secs(1);
        let dir = tempfile::tempdir()?;
        let run = test_runner::run(
            dir.path(),
            &[TestCmd {
                folder: PathBuf::new(),
                command: "sleep 5".into(),
            }],
            &RunOpts {
                timeout,
                retry_failed: true,
                kill_pause: Duration::ZERO,
                env: Default::default(),
                tail_lines: PARSE_LINES,
                admission: None,
                gate_test_threads: None,
            },
        );
        assert_eq!(run.state, TestState::TimedOut);
        let check = from_outcome(&run, 3, timeout);
        let CheckRun::TimedOut { digest } = &check else {
            panic!("expected a timeout, got {check:?}");
        };
        assert!(
            digest.contains("the check command `sleep 5` hit its time limit of 1 s"),
            "{digest}"
        );
        assert!(digest.contains("not a code failure"), "{digest}");
        assert!(!digest.contains("failed twice"), "{digest}");

        let (gate, prompts) = play(&limits(2), None, vec![check.clone(), passed()]);
        assert_eq!(gate.state, GateState::Passed);
        assert_eq!(gate.resumes, 1);
        assert_eq!(prompts.len(), 1);
        assert!(
            prompts[0].contains("hit its time limit of 1 s"),
            "{}",
            prompts[0]
        );
        assert!(prompts[0].contains("not a code failure"), "{}", prompts[0]);
        assert!(!prompts[0].contains("failed twice"), "{}", prompts[0]);

        // The same timeout again is no progress: the job blocks with the timeout flagged.
        let (gate, _) = play(&limits(2), None, vec![check.clone(), check]);
        assert_eq!(gate.state, GateState::Blocked);
        assert!(gate.timed_out);
        assert!(gate.reason.contains("timeout"), "{}", gate.reason);
        assert!(
            gate.blocked_text().contains("time limit of 1 s"),
            "{}",
            gate.blocked_text()
        );

        // An ordinary failure keeps its failure wording.
        let failed_run = outcome(TestState::Failed, "cargo test", "failures:\nboom\n");
        let check = from_outcome(&failed_run, 3, timeout);
        assert!(matches!(check, CheckRun::Failed { .. }), "{check:?}");
        let (gate, prompts) = play(&limits(2), None, vec![check, passed()]);
        assert_eq!(gate.state, GateState::Passed);
        assert!(prompts[0].contains("failed twice"), "{}", prompts[0]);
        assert!(!gate.timed_out);
        Ok(())
    }

    #[test]
    fn the_digest_names_commands_skipped_after_a_failure_and_never_passes() {
        let mut failed = outcome(
            TestState::Failed,
            "cargo test",
            "---- a::breaks stdout ----\nboom\n",
        );
        failed.commands[0].folder = PathBuf::from("app");
        failed.commands.push(TestCommandOutcome::skipped(
            &TestCmd {
                folder: PathBuf::new(),
                command: "cargo test --workspace".into(),
            },
            "earlier command `cargo test` in app failed",
        ));
        let CheckRun::Failed { digest: text } = from_outcome(&failed, 3, Duration::from_secs(60))
        else {
            panic!("expected Failed");
        };
        assert!(
            text.contains("`cargo test` in app failed twice (exit 101)"),
            "{text}"
        );
        assert!(
            text.contains(
                "`cargo test --workspace` was not run (earlier command `cargo test` in app failed)"
            ),
            "{text}"
        );

        // Even with a huge failing output, the skipped command line stays in the digest.
        let mut huge = String::from("failures:\n\n");
        for test in 0..20 {
            huge.push_str(&format!("---- tests::case_{test} stdout ----\n"));
            for line in 0..5 {
                huge.push_str(&format!("detail {test}-{line} {}\n", "x".repeat(60)));
            }
            huge.push('\n');
        }
        failed.commands[0].excerpt = huge;
        let cut_text = digest(&failed, 3);
        assert!(cut_text.chars().count() <= DIGEST_CHARS + "\n(digest cut)".len());
        assert!(
            cut_text.contains("`cargo test --workspace` was not run"),
            "{cut_text}"
        );

        // Timeouts also name skipped commands.
        let mut timed_out = outcome(TestState::TimedOut, "cargo test", "");
        timed_out.commands[0].folder = PathBuf::from("app");
        timed_out.commands[0].timed_out = true;
        timed_out.commands[0].status = None;
        timed_out.commands.push(TestCommandOutcome::skipped(
            &TestCmd {
                folder: PathBuf::new(),
                command: "cargo test --workspace".into(),
            },
            "earlier command `cargo test` in app timed out",
        ));
        let CheckRun::TimedOut { digest: text } =
            from_outcome(&timed_out, 3, Duration::from_secs(60))
        else {
            panic!("expected TimedOut");
        };
        assert!(
            text.contains(
                "`cargo test --workspace` was not run (earlier command `cargo test` in app timed out)"
            ),
            "{text}"
        );

        // Defense in depth: a run with a skipped command never maps to Passed or Skipped.
        for state in [
            TestState::Passed,
            TestState::PassedOnRetry,
            TestState::Unverified,
            TestState::Skipped,
        ] {
            let run = TestOutcome {
                state,
                counts: None,
                excerpt: String::new(),
                reason: Some("unverified".into()),
                commands: vec![TestCommandOutcome::skipped(
                    &TestCmd {
                        folder: PathBuf::new(),
                        command: "cargo test --workspace".into(),
                    },
                    "earlier command failed",
                )],
                covered: Vec::new(),
            };
            assert!(
                matches!(
                    from_outcome(&run, 3, Duration::from_secs(60)),
                    CheckRun::Failed { .. }
                ),
                "state {state:?} with a skipped command must fail"
            );
        }
    }
}
