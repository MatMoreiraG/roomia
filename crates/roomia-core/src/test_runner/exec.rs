use super::*;

/// The first line of every check command's shell (issue 245): on Linux it raises the shell's
/// `oom_score_adj` to 500, never lowering it, so cargo, rustc and the tests it starts inherit it and
/// the kernel's OOM killer takes them before the leader's session, its MCP server or the app.
/// Raising needs no privilege; the shell's own builtin writes it, inside a sandbox too. On other
/// Unix systems the file is missing and the line does nothing; Windows gets no line.
#[cfg(unix)]
const OOM_FIRST: &str = "{ read roomia_oom < /proc/self/oom_score_adj && [ \"$roomia_oom\" -lt 500 ] \
     && echo 500 > /proc/self/oom_score_adj; } 2>/dev/null; unset roomia_oom\n";
#[cfg(not(unix))]
const OOM_FIRST: &str = "";

pub(super) struct Execution {
    pub(super) success: bool,
    pub(super) status: Option<i32>,
    pub(super) timed_out: bool,
    pub(super) program_missing: bool,
    pub(super) killed: bool,
    pub(super) low_memory: bool,
    pub(super) ceiling_hit: Option<String>,
    pub(super) tail: String,
    pub(super) failures: Option<String>,
    pub(super) tests: FailedTests,
}

pub(super) const NO_FAIL_FAST: &str = "--no-fail-fast";

/// The most failed tests retried by name; more than this reruns the whole command.
pub(super) const MAX_RETRIED_TESTS: usize = 50;

/// What `cargo test` said about its failed tests, read line by line from the whole output.
#[derive(Default)]
pub(super) struct FailedTests {
    /// The names listed under `failures:`.
    names: Vec<String>,
    listing: bool,
    /// Passed, failed and ignored totals of the `test result:` lines.
    pub(super) passed: u64,
    pub(super) failed: u64,
    pub(super) ignored: u64,
    failed_results: usize,
    /// N of `error: N targets failed:`, which only a `--no-fail-fast` run prints.
    failed_targets: usize,
    /// A compile error or a test program that stopped: not every failure has a name.
    unnamed: bool,
    /// Cargo said that a test program was killed by SIGKILL.
    signalled: bool,
}

impl FailedTests {
    fn line(&mut self, line: &str) {
        let line = crate::test_output::strip_ansi(line);
        let line = line.trim_end();
        if line == "failures:" {
            self.listing = true;
            return;
        }
        if self.listing {
            if let Some(name) = line.strip_prefix("    ") {
                self.names.push(name.to_owned());
                return;
            }
            self.listing = false;
        }
        if let Some((_, summary)) = line.split_once("test result: ") {
            let total = |label: &str| {
                summary
                    .split(';')
                    .find_map(|part| part.trim().strip_suffix(label))
                    .and_then(|part| part.split_whitespace().last()?.parse::<u64>().ok())
                    .unwrap_or_default()
            };
            let failed = total(" failed");
            self.passed += total(" passed");
            self.failed += failed;
            self.ignored += total(" ignored");
            self.failed_results += usize::from(failed > 0);
        } else if let Some((count, rest)) = line
            .strip_prefix("error: ")
            .and_then(|rest| rest.split_once(' '))
            && rest.starts_with("target")
            && rest.ends_with("failed:")
        {
            self.failed_targets = count.parse().unwrap_or_default();
        } else if line.starts_with("error: could not compile") {
            self.unnamed = true;
        } else if line.contains("process didn't exit successfully") {
            self.unnamed = true;
            self.signalled |= is_sigkill(line);
        }
    }

    /// The names to run again, only when they account for every failure of the run. Doctests
    /// (their names hold spaces) and anything else a shell could misread give `None`.
    pub(super) fn retryable(&self) -> Option<Vec<String>> {
        self.names_if(|c| c.is_alphanumeric() || c == '_' || c == ':')
    }

    /// Like [`Self::retryable`] for doctests, whose names a shell can read in single quotes.
    pub(super) fn retryable_doctests(&self) -> Option<Vec<String>> {
        self.names_if(|c| c != '\'' && !c.is_control())
    }

    fn names_if(&self, allowed: impl Fn(char) -> bool) -> Option<Vec<String>> {
        let complete = !self.unnamed
            && self.failed_results > 0
            && self.failed_targets == self.failed_results
            && u64::try_from(self.names.len()) == Ok(self.failed)
            && self.names.len() <= MAX_RETRIED_TESTS
            && self
                .names
                .iter()
                .all(|name| !name.is_empty() && name.chars().all(&allowed));
        complete.then(|| {
            let mut names = self.names.clone();
            names.sort();
            names.dedup();
            names
        })
    }
}

/// How a gate command's output says a process ended by SIGKILL: cargo, Rust's `ExitStatus`
/// (`{}`, then `{:?}`), roomia's own git errors, git, Go and Python's `subprocess`.
const SIGKILL_FORMS: [&str; 7] = [
    "signal: 9, SIGKILL",
    "signal: 9 (SIGKILL)",
    "unix_wait_status(9)",
    "signal 9, SIGKILL",
    "died of signal 9",
    "signal: killed",
    "<Signals.SIGKILL: 9>",
];

pub(super) fn is_sigkill(text: &str) -> bool {
    SIGKILL_FORMS.iter().any(|form| text.contains(form))
}

/// The last line of the output of a command that SIGKILL ended.
pub(super) const KILLED_NOTE: &str =
    "killed by a signal (SIGKILL): most likely the machine ran out of memory, not a failing test\n";

/// Whether free memory is under [`GATE_MEM_FLOOR`] now.
pub(super) fn low_memory() -> bool {
    roomia_platform::memory::available().is_some_and(|free| free < GATE_MEM_FLOOR)
}

/// Keep from the caller's environment only the base allow list and the toolchain variables a
/// build needs, never its credentials. For commands from the room's own files (tests, checks).
pub(crate) fn restrict_build_env(command: &mut Command) {
    let names: Vec<&str> = [
        "RUSTUP_HOME",
        "RUSTUP_TOOLCHAIN",
        "RUSTUP_DIST_SERVER",
        "RUSTUP_UPDATE_ROOT",
        // Other toolchains' homes, so a room's Java, Go, Python or Node tests still build.
        "JAVA_HOME",
        "GOPATH",
        "GOROOT",
        "GOFLAGS",
        "GOMODCACHE",
        "VIRTUAL_ENV",
        "NVM_DIR",
        "PYENV_ROOT",
        // Compilers, linkers and the SDKs they look for.
        "CI",
        "CC",
        "CXX",
        "AR",
        "RUSTFLAGS",
        "RUSTC_WRAPPER",
        "PKG_CONFIG_PATH",
        "LD_LIBRARY_PATH",
        "SDKROOT",
        "DEVELOPER_DIR",
        "MACOSX_DEPLOYMENT_TARGET",
        "INCLUDE",
        "LIB",
        "LIBPATH",
        "CARGO_HOME",
        "CARGO_TARGET_DIR",
        "CARGO_BUILD_JOBS",
        "CARGO_INCREMENTAL",
        "RUST_TEST_THREADS",
    ]
    .to_vec();
    crate::adapter::restrict_env(command, &[], &names);
}

const THREAD_LIMIT_VARS: [&str; 2] = ["RUST_TEST_THREADS", "CARGO_BUILD_JOBS"];

/// The threads of one gate command when `gates` run at once, its own included: an equal share
/// of `cores`, at least 1. `None` for a gate that runs alone, which keeps every core.
pub(super) fn core_share(cores: usize, gates: usize) -> Option<usize> {
    (gates > 1).then(|| (cores / gates).max(1))
}

/// Adds `RUST_TEST_THREADS` and `CARGO_BUILD_JOBS` to `command` when `threads` is set,
/// leaving any variable already set in `command`'s environment untouched (issue 268).
fn apply_thread_limit(command: &mut Command, threads: Option<usize>) {
    let Some(threads) = threads else {
        return;
    };
    let value = threads.to_string();
    for var in THREAD_LIMIT_VARS {
        set_env_default(command, var, &value);
    }
}

/// Sets `var` on `command` unless its environment already holds it.
fn set_env_default(command: &mut Command, var: &str, value: &str) {
    let windows = cfg!(windows);
    let already_set = command.get_envs().any(|(key, val)| {
        val.is_some()
            && if windows {
                key.eq_ignore_ascii_case(var)
            } else {
                key == var
            }
    });
    if !already_set {
        command.env(var, value);
    }
}

pub(super) fn execute(
    dir: &Path,
    script: &str,
    opts: &RunOpts,
    sandbox: Option<&dyn Fn(Command) -> Command>,
    cancelled: &impl Fn() -> bool,
    // With the command to learn under, which may differ from `script` by an added flag.
    learn: Option<(admission_costs::Learn<'_>, &str)>,
) -> Execution {
    execute_capturing(dir, script, opts, sandbox, cancelled, learn, None)
}

/// [`execute`] for a script that runs cargo-nextest: `capture` takes nextest's report out of the
/// output, and stops the tests that outlive a run cut short.
pub(super) fn execute_capturing(
    dir: &Path,
    script: &str,
    opts: &RunOpts,
    sandbox: Option<&dyn Fn(Command) -> Command>,
    cancelled: &impl Fn() -> bool,
    learn: Option<(admission_costs::Learn<'_>, &str)>,
    mut capture: Option<&mut nextest::Capture>,
) -> Execution {
    let mut command = roomia_platform::shell::posix();
    // Merge streams before executing so the output tail keeps its original order.
    command
        .arg("-c")
        .arg(format!("{OOM_FIRST}exec 2>&1\n{script}"))
        .current_dir(dir);
    // Merge tests must not see the caller's credentials: the room's own `opts.env`, then the
    // filter (base allow list and the toolchain variables a build needs), which also strips a
    // proxy login from the room's values.
    command.envs(&opts.env);
    restrict_build_env(&mut command);
    apply_thread_limit(&mut command, opts.gate_test_threads);
    // Incremental state slows a gate build and fills the target folder (#339).
    set_env_default(&mut command, "CARGO_INCREMENTAL", "0");
    if let Some(sandbox) = sandbox {
        command = sandbox(command);
    }

    let policy = opts
        .admission
        .as_ref()
        .map(|gate| gate.policy.clone())
        .unwrap_or_default();
    let cost = learn.map_or_else(
        || admission::default_cost(admission::command_language(script)),
        |(learn, name)| {
            admission_costs::learned_cost(learn.room_state, learn.folder, dir, name, &opts.env)
        },
    );
    let ceiling = admission::ceiling::Ceiling::prepare(&mut command, "gate", &policy, &cost);

    // Cold or warm is decided as the command starts: a rerun finds the build folder the first
    // run made and is warm.
    let learn = learn.map(|(learn, name)| {
        (
            learn.room_state,
            admission_costs::key_for(learn.folder, dir, name, &opts.env),
        )
    });
    let mut tests = FailedTests::default();
    let mut sampler = None;
    let limit = opts.tail_lines;
    let mut lines: VecDeque<String> = VecDeque::new();
    let mut failures: Option<String> = None;
    let result = spawn_checked_observed(
        command,
        opts.timeout,
        |pid| {
            if learn.is_some() {
                sampler = Some(admission_costs::Sampler::start(pid));
            }
        },
        |line| {
            let text = String::from_utf8_lossy(line).into_owned();
            if capture.as_mut().is_some_and(|capture| capture.take(&text)) {
                return Ok(());
            }
            if limit > 0 {
                if lines.len() == limit {
                    lines.pop_front();
                }
                lines.push_back(text.clone());
            }
            collect_failures(&mut failures, &text);
            tests.line(&text);
            Ok(())
        },
        || {
            ensure!(!cancelled(), "merge cancelled");
            Ok(())
        },
    );
    let peak_mb = sampler.and_then(admission_costs::Sampler::finish);
    if let Some(capture) = &capture {
        capture.stop_leftovers();
    }

    // POSIX shells use 127 when a program cannot be found. A missing executable can also
    // prevent the shell from starting, so recognize ENOENT when its working directory exists.
    let program_missing = match &result {
        Ok(output) => output.status.code() == Some(127),
        Err(error) => {
            dir.is_dir()
                && error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|error| error.kind() == io::ErrorKind::NotFound)
        }
    };
    let stopped = ceiling.and_then(|limit| limit.stopped("gate"));
    let mut killed = false;
    let (success, status, timed_out, mut tail) = match result {
        Ok(output) => {
            killed = !output.status.success()
                && (roomia_platform::process::exit_signal(&output.status).is_some()
                    || output.status.code() == Some(137));
            // The launcher can write to stderr before the shell merges the two streams.
            for line in String::from_utf8_lossy(&output.stderr).split_inclusive('\n') {
                if limit == 0 {
                    break;
                }
                if lines.len() == limit {
                    lines.pop_front();
                }
                lines.push_back(line.to_owned());
            }
            (
                output.status.success(),
                output.status.code(),
                false,
                lines.into_iter().collect(),
            )
        }
        Err(error) => {
            let timed_out = error.downcast_ref::<CallTimeout>().is_some();
            let mut tail: String = lines.into_iter().collect();
            if !timed_out {
                if !tail.is_empty() && !tail.ends_with('\n') {
                    tail.push('\n');
                }
                tail.push_str(&format!("{error:#}\n"));
            }
            (false, None, timed_out, tail)
        }
    };
    // A child killed under the shell (cargo's `signal: 9`, git's `died of signal 9`) leaves the
    // shell alive, so the kill shows only in the output. The targets `--no-fail-fast` runs after
    // a failure can push it out of the tail, so cargo's `failures:` block is read too.
    if !success
        && !timed_out
        && (is_sigkill(&tail) || failures.as_deref().is_some_and(is_sigkill) || tests.signalled)
    {
        killed = true;
    }
    let success = success && stopped.is_none();
    killed |= stopped.is_some();
    // Read as the command ends, before the kill pause lets other gates finish.
    let low_memory = (killed || timed_out) && low_memory();
    if timed_out && tail.trim().is_empty() {
        tail = format!("timed out after {:.3} s\n", opts.timeout.as_secs_f64());
    }
    if killed {
        if !tail.is_empty() && !tail.ends_with('\n') {
            tail.push('\n');
        }
        if let Some(reason) = &stopped {
            failures = None;
            tail.push_str(reason);
            tail.push('\n');
        } else {
            tail.push_str(KILLED_NOTE);
        }
    }

    // A run that was cut short (out of memory, timeout, cancel) did not reach its real peak, so
    // it teaches nothing. Learning is best effort: a failed write does not fail the test run.
    if let (Some((room_state, key)), Some(peak_mb)) = (&learn, peak_mb)
        && !killed
        && !timed_out
        && !cancelled()
    {
        let _ = admission_costs::record(room_state, key, peak_mb);
    }

    Execution {
        success,
        status,
        timed_out,
        program_missing,
        killed,
        low_memory,
        ceiling_hit: stopped,
        tail,
        failures,
        tests,
    }
}

/// Bytes of cargo's `failures:` block kept per execution. Callers cut the excerpt much shorter;
/// this only bounds memory when a suite prints a lot after a failure.
pub(crate) const FAILURES_BYTES: usize = 64 * 1024;

/// Appends `line` to the `failures:` block once it has started, up to [`FAILURES_BYTES`].
fn collect_failures(failures: &mut Option<String>, line: &str) {
    if failures.is_none() && !line.trim_start().starts_with("failures:") {
        return;
    }
    // The targets that ran after the failing one (`--no-fail-fast`) must not fill the block.
    let test = line.trim_end();
    if test.starts_with("test ") && (test.ends_with(" ... ok") || test.ends_with(" ... ignored")) {
        return;
    }
    let block = failures.get_or_insert_with(String::new);
    if block.len() + line.len() <= FAILURES_BYTES {
        block.push_str(line);
    }
}

pub(super) fn is_cargo_test(command: &str) -> bool {
    let mut words = command.split_whitespace();
    matches!(words.next(), Some("cargo")) && words.any(|word| word == "test")
}

pub(super) fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        if component != Component::CurDir {
            out.push(component.as_os_str());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;

    #[test]
    fn the_failures_block_is_capped() {
        let mut failures = None;
        collect_failures(&mut failures, "before\n");
        assert_eq!(failures, None);
        collect_failures(&mut failures, "failures:\n");
        let line = "x".repeat(1023) + "\n";
        for _ in 0..1000 {
            collect_failures(&mut failures, &line);
        }
        let block = failures.unwrap_or_default();
        assert!(block.starts_with("failures:\n"));
        assert!(block.len() <= FAILURES_BYTES, "kept {} bytes", block.len());
    }

    /// Comms C12: a gate command the kernel kills (SIGKILL, as the OOM killer does) is told
    /// apart from a failing test.
    #[test]
    #[cfg_attr(not(unix), ignore = "POSIX signals; Windows has no kill -9")]
    fn a_sigkilled_command_reads_as_out_of_memory() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let outcome = run(
            dir.path(),
            &[cmd("", "echo building; kill -9 $$")],
            &opts(Duration::from_secs(5), false, 40),
        );
        assert_eq!(outcome.state, TestState::Failed);
        assert!(outcome.commands[0].killed);
        assert!(outcome.killed());
        assert!(
            outcome.excerpt.contains("ran out of memory"),
            "{}",
            outcome.excerpt
        );
        let failed = run(
            dir.path(),
            &[cmd("", "exit 1")],
            &opts(Duration::from_secs(5), false, 40),
        );
        assert!(!failed.commands[0].killed && !failed.killed());
        Ok(())
    }

    /// Issue 245: what a gate command starts is the OOM killer's first choice, never lowered.
    #[test]
    #[cfg_attr(not(target_os = "linux"), ignore = "oom_score_adj is Linux only")]
    fn gate_commands_raise_their_oom_score_adj() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let outcome = run(
            dir.path(),
            &[cmd(
                "",
                "cat /proc/self/oom_score_adj; echo \"left:${roomia_oom-unset}\"",
            )],
            &opts(Duration::from_secs(5), false, 40),
        );
        assert_eq!(outcome.state, TestState::Passed, "{}", outcome.excerpt);
        let excerpt = &outcome.commands[0].excerpt;
        let adj: i32 = excerpt.lines().next().unwrap_or("").trim().parse().unwrap();
        let before: i32 = std::fs::read_to_string("/proc/self/oom_score_adj")?
            .trim()
            .parse()
            .unwrap();
        assert_eq!(adj, before.max(500), "{excerpt}");
        assert!(excerpt.contains("left:unset"), "{excerpt}");
        Ok(())
    }

    /// A child killed under the shell shows only as `signal: 9` in the output.
    #[test]
    fn a_child_killed_by_signal_9_is_told_from_a_failing_test() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        for line in [
            "error: process exited unexpectedly (signal: 9, SIGKILL: kill)",
            "git -c failed (signal: 9 (SIGKILL))",
            "status: ExitStatus(unix_wait_status(9))",
            "git was killed by a signal (signal 9, SIGKILL).",
            "error: git-upload-pack died of signal 9",
            "go: signal: killed",
            "CalledProcessError: died with <Signals.SIGKILL: 9>.",
        ] {
            let script = format!("echo '{line}'; exit 101");
            let outcome = run(
                dir.path(),
                &[cmd("", &script)],
                &opts(Duration::from_secs(5), true, 40),
            );
            assert_eq!(outcome.state, TestState::Failed);
            assert!(outcome.commands[0].killed && !outcome.commands[0].retried);
            assert!(outcome.killed());
        }
        Ok(())
    }

    #[test]
    fn a_kill_pushed_out_of_the_tail_is_read_from_the_failures_block() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let script = "echo 'failures:'; echo 'git failed (signal: 9 (SIGKILL))'; \
                      echo one; echo two; echo three; exit 101";
        let outcome = run(
            dir.path(),
            &[cmd("", script)],
            &opts(Duration::from_secs(5), false, 2),
        );
        assert!(outcome.commands[0].killed, "{}", outcome.excerpt);
        Ok(())
    }

    #[test]
    fn gates_side_by_side_share_the_cores() {
        assert_eq!(core_share(16, 0), None);
        assert_eq!(core_share(16, 1), None);
        assert_eq!(core_share(16, 2), Some(8));
        assert_eq!(core_share(16, 3), Some(5));
        assert_eq!(core_share(1, 2), Some(1));
    }

    #[test]
    fn a_gate_beside_another_limits_its_commands() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let room = tempfile::tempdir()?;
        let options = gate_in(room.path());
        let gate = options.admission.as_ref().unwrap();
        // The slot of another live gate, which `cat` keeps alive until it is killed. No ledger
        // entry: with no other command running, admission never waits for the host's memory.
        fs::create_dir_all(&gate.dir)?;
        let mut other = Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .spawn()?;
        fs::write(gate.dir.join(format!("{}.slot", other.id())), "0 0\n")?;

        let script =
            "printf 'T=%s J=%s\\n' \"${RUST_TEST_THREADS-unset}\" \"${CARGO_BUILD_JOBS-unset}\"";
        let outcome = run(dir.path(), &[cmd("", script)], &options);
        other.kill()?;
        other.wait()?;

        let share = core_share(std::thread::available_parallelism()?.get(), 2)
            .unwrap_or_default()
            .to_string();
        let expected = |name: &str| std::env::var(name).unwrap_or_else(|_| share.clone());
        assert_eq!(
            outcome.excerpt.trim(),
            format!(
                "T={} J={}",
                expected("RUST_TEST_THREADS"),
                expected("CARGO_BUILD_JOBS")
            )
        );
        Ok(())
    }

    fn command_env(command: &Command, name: &str) -> Option<String> {
        command
            .get_envs()
            .find(|(key, _)| *key == name)
            .and_then(|(_, val)| val.map(|v| v.to_string_lossy().into_owned()))
    }

    #[test]
    fn apply_thread_limit_sets_missing_vars_and_keeps_existing_ones() {
        let mut unset = Command::new("sh");
        apply_thread_limit(&mut unset, None);
        assert_eq!(command_env(&unset, "RUST_TEST_THREADS"), None);
        assert_eq!(command_env(&unset, "CARGO_BUILD_JOBS"), None);

        let mut capped = Command::new("sh");
        apply_thread_limit(&mut capped, Some(3));
        assert_eq!(
            command_env(&capped, "RUST_TEST_THREADS").as_deref(),
            Some("3")
        );
        assert_eq!(
            command_env(&capped, "CARGO_BUILD_JOBS").as_deref(),
            Some("3")
        );

        let mut partial = Command::new("sh");
        partial.env("RUST_TEST_THREADS", "7");
        partial.env_remove("CARGO_BUILD_JOBS");
        apply_thread_limit(&mut partial, Some(3));
        assert_eq!(
            command_env(&partial, "RUST_TEST_THREADS").as_deref(),
            Some("7")
        );
        assert_eq!(
            command_env(&partial, "CARGO_BUILD_JOBS").as_deref(),
            Some("3")
        );

        let mut jobs_set = Command::new("sh");
        jobs_set.env("CARGO_BUILD_JOBS", "5");
        jobs_set.env_remove("RUST_TEST_THREADS");
        apply_thread_limit(&mut jobs_set, Some(3));
        assert_eq!(
            command_env(&jobs_set, "RUST_TEST_THREADS").as_deref(),
            Some("3")
        );
        assert_eq!(
            command_env(&jobs_set, "CARGO_BUILD_JOBS").as_deref(),
            Some("5")
        );
    }

    #[test]
    fn gate_commands_build_without_incremental_unless_it_is_set() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let script = "printf 'I=%s\\n' \"${CARGO_INCREMENTAL-unset}\"";

        // The user's own value wins; CI sets it to 0.
        let inherited = std::env::var("CARGO_INCREMENTAL").ok();
        let mut options = opts(Duration::from_secs(5), false, 40);
        let outcome = run(dir.path(), &[cmd("", script)], &options);
        assert_eq!(outcome.state, TestState::Passed);
        assert_eq!(
            outcome.excerpt.trim(),
            format!("I={}", inherited.as_deref().unwrap_or("0"))
        );

        // The room's value wins over both.
        options
            .env
            .insert("CARGO_INCREMENTAL".to_string(), "1".to_string());
        let outcome = run(dir.path(), &[cmd("", script)], &options);
        assert_eq!(outcome.state, TestState::Passed);
        assert_eq!(outcome.excerpt.trim(), "I=1");
        Ok(())
    }

    #[test]
    fn gate_test_threads_sets_child_env_unless_already_present() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let script =
            "printf 'T=%s J=%s\\n' \"${RUST_TEST_THREADS-unset}\" \"${CARGO_BUILD_JOBS-unset}\"";
        // Set when the user sets them, or when this test runs in a gate beside another.
        let inherited_threads = std::env::var("RUST_TEST_THREADS").ok();
        let inherited_jobs = std::env::var("CARGO_BUILD_JOBS").ok();

        let unset = opts(Duration::from_secs(5), false, 40);
        let outcome = run(dir.path(), &[cmd("", script)], &unset);
        assert_eq!(outcome.state, TestState::Passed);
        let expected_unset = format!(
            "T={} J={}",
            inherited_threads.as_deref().unwrap_or("unset"),
            inherited_jobs.as_deref().unwrap_or("unset")
        );
        assert_eq!(outcome.excerpt.trim(), expected_unset);

        let mut capped = opts(Duration::from_secs(5), false, 40);
        capped.gate_test_threads = Some(3);
        let outcome = run(dir.path(), &[cmd("", script)], &capped);
        assert_eq!(outcome.state, TestState::Passed);
        let expected_capped = format!(
            "T={} J={}",
            inherited_threads.as_deref().unwrap_or("3"),
            inherited_jobs.as_deref().unwrap_or("3")
        );
        assert_eq!(outcome.excerpt.trim(), expected_capped);

        let mut preset = opts(Duration::from_secs(5), false, 40);
        preset.gate_test_threads = Some(3);
        preset
            .env
            .insert("RUST_TEST_THREADS".to_owned(), "7".to_owned());
        preset
            .env
            .insert("CARGO_BUILD_JOBS".to_owned(), "5".to_owned());
        let outcome = run(dir.path(), &[cmd("", script)], &preset);
        assert_eq!(outcome.state, TestState::Passed);
        assert_eq!(outcome.excerpt.trim(), "T=7 J=5");
        Ok(())
    }
}
