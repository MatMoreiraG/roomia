//! Test selection and execution for the merge queue.
//!
//! Selection and execution take paths and commands. [`detect_config`] turns detected commands
//! into room configuration.

use roomia_platform::fs::FileLock as _;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs, io,
    path::{Component, Path, PathBuf},
    process::Command,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use toml_edit::{DocumentMut, Item, Table, TableLike, value};

use crate::{
    adapter::{CallTimeout, spawn_checked_observed},
    admission, admission_costs,
    call_policy::TestPolicy,
    languages::{self, CommandTrust, LanguageSet},
    room::{Room, atomic_write},
};

mod closure;
mod detect;
mod exec;
mod nextest;
mod plan;
mod run;
#[cfg(test)]
mod test_support;

use closure::*;
use detect::*;
pub use detect::*;
pub(crate) use exec::*;
pub(crate) use nextest::{CASE_TIMED_OUT, CUT_OUTPUT};
pub use nextest::{NEXTEST_INSTALL, nextest_hint_wanted};
pub use plan::*;
pub use run::*;

/// One command to run in a folder relative to the checkout (or an absolute folder).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TestCmd {
    pub folder: PathBuf,
    pub command: String,
}

/// The tests of one command that failed, to run by themselves before the whole plan runs again.
/// Such a run can only repeat the failure: it never stands for a pass.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Probe {
    /// The folder and command of the [`TestCmd`] they failed in.
    pub folder: PathBuf,
    pub command: String,
    /// Binary and test name, as cargo-nextest names them.
    pub cases: BTreeSet<(String, String)>,
    pub doctests: Vec<String>,
}

/// How long a gate command killed by a signal waits before its one rerun, so the other gates
/// that were filling the memory can finish.
pub const KILL_PAUSE: Duration = Duration::from_secs(5);

/// Free memory (`MemAvailable`, bytes) under which a gate does not start beside another gate, and
/// under which a gate command killed by SIGKILL or timed out is reported as out of memory
/// (issue 245).
pub const GATE_MEM_FLOOR: u64 = 2 << 30;

/// Per-command execution settings.
#[derive(Debug, Clone, PartialEq)]
pub struct RunOpts {
    pub timeout: Duration,
    /// Retry a command once after a nonzero exit. Timeouts are never retried.
    pub retry_failed: bool,
    /// Pause before a command killed by a signal runs once more (see [`KILL_PAUSE`]).
    pub kill_pause: Duration,
    pub env: BTreeMap<String, String>,
    /// Keep at most this many trailing output lines.
    pub tail_lines: usize,
    /// Wait for memory and CPU before each command starts. `None` skips the check.
    pub admission: Option<admission::Gate>,
    /// Optional thread limit (`[merge] gate_test_threads`): adds `RUST_TEST_THREADS` and
    /// `CARGO_BUILD_JOBS` to each command unless already set, and is how many tests
    /// cargo-nextest runs at a time. When `None` and other gates run under `admission`, the
    /// limit is this gate's share of the cores.
    pub gate_test_threads: Option<usize>,
}

impl Default for RunOpts {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(600),
            retry_failed: true,
            kill_pause: KILL_PAUSE,
            env: BTreeMap::new(),
            tail_lines: 40,
            admission: None,
            gate_test_threads: None,
        }
    }
}

/// The overall result of a test run, or of one command in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestState {
    Passed,
    PassedOnRetry,
    Failed,
    TimedOut,
    Skipped,
    Unverified,
}

/// Test totals read from the output of a runner roomia knows (`test_output::counts`); a
/// command of no known runner leaves them out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TestCounts {
    pub passed: u64,
    pub failed: u64,
    pub ignored: u64,
}

impl std::fmt::Display for TestCounts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} passed, {} failed, {} ignored",
            self.passed, self.failed, self.ignored
        )
    }
}

/// One command's result, including a retry when one ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestCommandOutcome {
    pub folder: PathBuf,
    pub command: String,
    pub state: TestState,
    /// Exit code, or `None` on a timeout, a spawn failure, or a skipped command.
    pub status: Option<i32>,
    pub timed_out: bool,
    /// The command was killed by SIGKILL (comms C12): on a busy machine that is almost always
    /// the kernel's out-of-memory killer, not a failing test.
    pub killed: bool,
    /// `MemAvailable` was under [`GATE_MEM_FLOOR`] when the command ended (issue 245); read
    /// only for a command that was killed or timed out.
    pub low_memory: bool,
    /// Confirmed cgroup memory kill, independent of the host's free memory.
    pub ceiling_hit: Option<String>,
    pub retried: bool,
    /// The first run's failure excerpt when the command was retried.
    pub first_failure: Option<String>,
    pub excerpt: String,
    pub counts: Option<TestCounts>,
    /// Why this command was not run ([`TestState::Skipped`]).
    pub skip_reason: Option<String>,
}

impl TestCommandOutcome {
    pub(crate) fn skipped(cmd: &TestCmd, reason: impl Into<String>) -> Self {
        Self {
            folder: cmd.folder.clone(),
            command: cmd.command.clone(),
            state: TestState::Skipped,
            status: None,
            timed_out: false,
            killed: false,
            low_memory: false,
            ceiling_hit: None,
            retried: false,
            first_failure: None,
            excerpt: String::new(),
            counts: None,
            skip_reason: Some(reason.into()),
        }
    }
}

/// The combined result for every command in a [`plan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestOutcome {
    pub state: TestState,
    pub counts: Option<TestCounts>,
    /// Failing tail, or cargo's `failures:` block for a failing cargo run.
    pub excerpt: String,
    /// Set only for [`TestState::Unverified`].
    pub reason: Option<String>,
    pub commands: Vec<TestCommandOutcome>,
    /// Configured commands the plan left out because the root command runs them.
    pub covered: Vec<CoveredCmd>,
}

/// A configured folder command left out of the plan, and why.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CoveredCmd {
    pub folder: PathBuf,
    pub command: String,
    pub reason: String,
}

impl CoveredCmd {
    /// One line for the merge log and `roomia check`.
    pub fn line(&self) -> String {
        format!(
            "skipped `{}` in {}: {}",
            self.command,
            // Workspace-relative, with `/` on every platform.
            self.folder.display().to_string().replace('\\', "/"),
            self.reason
        )
    }
}

impl TestOutcome {
    pub fn unverified(reason: impl Into<String>) -> Self {
        Self {
            state: TestState::Unverified,
            counts: None,
            excerpt: String::new(),
            reason: Some(reason.into()),
            commands: Vec::new(),
            covered: Vec::new(),
        }
    }

    /// At least one planned command was skipped without running.
    pub fn has_skipped(&self) -> bool {
        self.state == TestState::Skipped
            || self
                .commands
                .iter()
                .any(|command| command.state == TestState::Skipped)
    }

    pub fn is_passed(&self) -> bool {
        matches!(self.state, TestState::Passed | TestState::PassedOnRetry) && !self.has_skipped()
    }

    /// A failed run whose failing commands were all killed by SIGKILL: most likely out of
    /// memory, so the job's change is not to blame.
    pub fn killed(&self) -> bool {
        let failed = self
            .commands
            .iter()
            .filter(|command| command.state == TestState::Failed)
            .collect::<Vec<_>>();
        self.state == TestState::Failed
            && !failed.is_empty()
            && failed.iter().all(|command| command.killed)
    }

    /// A command was killed by SIGKILL or timed out while memory was under [`GATE_MEM_FLOOR`].
    pub fn out_of_memory(&self) -> bool {
        self.commands
            .iter()
            .any(|command| (command.killed || command.timed_out) && command.low_memory)
    }
}
