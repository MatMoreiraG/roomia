use super::*;

/// Run the planned commands in order and combine their results.
///
/// A failing command is retried once when [`RunOpts::retry_failed`] is set; a pass on the retry
/// gives [`TestState::PassedOnRetry`]. A timeout is never retried. Once a command ends in a final
/// failure or timeout, the remaining commands are not run and are recorded as
/// [`TestState::Skipped`] with the reason (issue #339). No commands gives
/// [`TestState::Unverified`].
///
/// A plain `cargo test` command then runs with `--no-fail-fast`, so that every target runs, and
/// its retry runs only the failed tests when the output names each of them. With cargo-nextest
/// installed it runs through nextest instead (see the `nextest` module).
pub fn run(checkout: &Path, cmds: &[TestCmd], opts: &RunOpts) -> TestOutcome {
    run_cancellable(checkout, cmds, opts, None, || false)
}

pub(crate) fn run_cancellable(
    checkout: &Path,
    cmds: &[TestCmd],
    opts: &RunOpts,
    sandbox: Option<&dyn Fn(Command) -> Command>,
    cancelled: impl Fn() -> bool,
) -> TestOutcome {
    run_with_progress(
        checkout,
        cmds,
        opts,
        sandbox,
        cancelled,
        |_| {},
        |_| {},
        |_| {},
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_with_progress(
    checkout: &Path,
    cmds: &[TestCmd],
    opts: &RunOpts,
    sandbox: Option<&dyn Fn(Command) -> Command>,
    cancelled: impl Fn() -> bool,
    starting: impl Fn(&TestCmd),
    finished: impl Fn(&TestCmd),
    waiting: impl Fn(&str),
) -> TestOutcome {
    run_plan(
        checkout,
        CommandPlan {
            normal: cmds,
            ..CommandPlan::default()
        },
        opts,
        sandbox,
        cancelled,
        starting,
        finished,
        waiting,
    )
}

#[derive(Default)]
pub(crate) struct CommandPlan<'a> {
    pub quick: &'a [TestCmd],
    pub normal: &'a [TestCmd],
    pub quick_timeout: Duration,
    /// On a job's own checkout, a timeout or a missing tool is left to the candidate.
    pub defer_unavailable: bool,
    /// Tests that failed before. They run first, by themselves, when their command is planned and
    /// can be filtered. If they fail again nothing else runs; otherwise the whole plan runs.
    pub probe: Option<&'a Probe>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_plan(
    checkout: &Path,
    plan: CommandPlan<'_>,
    opts: &RunOpts,
    sandbox: Option<&dyn Fn(Command) -> Command>,
    cancelled: impl Fn() -> bool,
    starting: impl Fn(&TestCmd),
    finished: impl Fn(&TestCmd),
    waiting: impl Fn(&str),
) -> TestOutcome {
    // Remove any waiting mark left before the run (e.g. by a slot or memory wait) even when
    // the run returns early because it was cancelled before `admission::acquire` ran.
    let _waiting = opts.admission.as_ref().and_then(admission::waiting_guard);
    let _queued = opts.admission.as_ref().and_then(admission::queued_guard);
    let command_count = plan.quick.len() + plan.normal.len();
    if command_count == 0 {
        return TestOutcome::unverified("no test command configured or detected");
    }

    // One place in the admission queue for the whole run, not one per command.
    let arrived = admission::arrival_now();
    // One slot for the whole run too: the parallel-gate cap counts gates, and taking it under
    // the ledger lock keeps two gates from passing the count before either registers (#268).
    let _slot = match &opts.admission {
        Some(gate) => match admission::acquire_slot(
            gate,
            arrived,
            &waiting,
            &cancelled,
            (admission::MIN_BACKOFF, admission::MAX_BACKOFF),
        ) {
            admission::Admission::Admitted(slot) => slot,
            admission::Admission::Cancelled => {
                return TestOutcome::unverified("cancelled before the gate took its slot");
            }
        },
        None => None,
    };
    // The probed command's place in the plan and its outcome, when its tests failed again.
    let mut probed: Option<(usize, TestCommandOutcome)> = None;
    if let Some(probe) = plan.probe
        && let Some((index, cmd)) = plan
            .quick
            .iter()
            .chain(plan.normal)
            .enumerate()
            .find(|(_, cmd)| cmd.folder == probe.folder && cmd.command == probe.command)
        && !cancelled()
    {
        let reservation = match &opts.admission {
            Some(gate) => match admission::acquire(
                gate,
                &command_cost(checkout, cmd, opts, gate),
                arrived,
                admission::Snapshot::read,
                &waiting,
                &cancelled,
                (admission::MIN_BACKOFF, admission::MAX_BACKOFF),
            ) {
                admission::Admission::Admitted(reservation) => Some(reservation),
                admission::Admission::Cancelled => None,
            },
            None => Some(None),
        };
        if let Some(_reservation) = reservation {
            starting(cmd);
            let share = opts.admission.as_ref().and_then(|gate| {
                let cores = std::thread::available_parallelism().ok()?;
                core_share(cores.get(), admission::held_gate_slots(gate))
            });
            let test_threads = nextest::test_threads(opts, share);
            let opts = RunOpts {
                timeout: if index < plan.quick.len() {
                    plan.quick_timeout
                } else {
                    opts.timeout
                },
                gate_test_threads: opts.gate_test_threads.or(share),
                ..opts.clone()
            };
            let folder = command_folder(checkout, cmd);
            let root = checkout.join(cargo_root(checkout, &cmd.folder));
            if let nextest::Choice::Nextest(steps) =
                nextest::steps(&cmd.command, &folder, &root, &opts, sandbox, &cancelled)
            {
                let runner = nextest::Runner {
                    cmd,
                    dir: &folder,
                    steps,
                    opts: &opts,
                    threads: test_threads,
                    sandbox,
                    cancelled: &cancelled,
                    // A few tests need less than the whole command, so they teach nothing.
                    learn: None,
                };
                probed = runner.probe(probe).map(|outcome| (index, outcome));
            }
            finished(cmd);
        }
    }
    let mut commands = Vec::with_capacity(command_count);
    let mut stop_reason: Option<String> = None;
    for (index, cmd) in plan.quick.iter().chain(plan.normal).enumerate() {
        if let Some((at, outcome)) = &probed {
            commands.push(if index == *at {
                outcome.clone()
            } else {
                TestCommandOutcome::skipped(
                    cmd,
                    format!(
                        "tests of `{}` that failed before failed again",
                        outcome.command
                    ),
                )
            });
            continue;
        }
        if let Some(reason) = &stop_reason {
            commands.push(TestCommandOutcome::skipped(cmd, reason.clone()));
            continue;
        }
        if cancelled() {
            break;
        }
        // Held until the command ends. A cancel while waiting skips the command.
        let _reservation = match &opts.admission {
            Some(gate) => match admission::acquire(
                gate,
                &command_cost(checkout, cmd, opts, gate),
                arrived,
                admission::Snapshot::read,
                &waiting,
                &cancelled,
                (admission::MIN_BACKOFF, admission::MAX_BACKOFF),
            ) {
                admission::Admission::Admitted(reservation) => reservation,
                admission::Admission::Cancelled => break,
            },
            None => None,
        };
        starting(cmd);
        // Counted as the command starts; a gate already running keeps what it started with.
        let share = opts.admission.as_ref().and_then(|gate| {
            let cores = std::thread::available_parallelism().ok()?;
            core_share(cores.get(), admission::held_gate_slots(gate))
        });
        let test_threads = nextest::test_threads(opts, share);
        let quick = index < plan.quick.len();
        let opts = RunOpts {
            timeout: if quick {
                plan.quick_timeout
            } else {
                opts.timeout
            },
            gate_test_threads: opts.gate_test_threads.or(share),
            ..opts.clone()
        };
        let outcome = run_one(
            checkout,
            cmd,
            &opts,
            test_threads,
            sandbox,
            &cancelled,
            quick && plan.defer_unavailable,
        );
        finished(cmd);
        if matches!(outcome.state, TestState::Failed | TestState::TimedOut) && !cancelled() {
            stop_reason = Some(skip_reason_for(&outcome));
        }
        commands.push(outcome);
    }
    // A cancel that stopped before every command ran must not read as a pass, nor may a run with
    // any skipped command.
    let cancelled_short = commands.len() < command_count;
    let has_skipped = commands.iter().any(|cmd| cmd.state == TestState::Skipped);

    let state = if commands.iter().any(|cmd| cmd.state == TestState::TimedOut) {
        TestState::TimedOut
    } else if commands.iter().any(|cmd| cmd.state == TestState::Failed) {
        TestState::Failed
    } else if cancelled_short {
        TestState::Unverified
    } else if has_skipped {
        TestState::Skipped
    } else if commands
        .iter()
        .any(|cmd| cmd.state == TestState::PassedOnRetry)
    {
        TestState::PassedOnRetry
    } else {
        TestState::Passed
    };

    let mut counts: Option<TestCounts> = None;
    for command in &commands {
        if let Some(command_counts) = command.counts {
            let total = counts.get_or_insert_with(TestCounts::default);
            total.passed += command_counts.passed;
            total.failed += command_counts.failed;
            total.ignored += command_counts.ignored;
        }
    }

    let excerpt = commands
        .iter()
        .map(|command| command.excerpt.trim_end())
        .filter(|excerpt| !excerpt.is_empty())
        .collect::<Vec<_>>()
        .join("\n");

    let reason = (state == TestState::Unverified).then(|| {
        format!(
            "cancelled after {} of {command_count} test commands",
            commands.len(),
        )
    });

    TestOutcome {
        state,
        counts,
        excerpt,
        reason,
        commands,
        covered: Vec::new(),
    }
}

fn command_folder(checkout: &Path, cmd: &TestCmd) -> PathBuf {
    if cmd.folder.is_absolute() {
        cmd.folder.clone()
    } else {
        checkout.join(&cmd.folder)
    }
}

/// What the gate reserves for `cmd`: what the room learned about it (cold or warm, by whether
/// its build folder exists now), else the language default.
fn command_cost(
    checkout: &Path,
    cmd: &TestCmd,
    opts: &RunOpts,
    gate: &admission::Gate,
) -> admission::Cost {
    match gate.room_state() {
        Some(room_state) => admission_costs::learned_cost(
            room_state,
            &cmd.folder,
            &command_folder(checkout, cmd),
            &cmd.command,
            &opts.env,
        ),
        None => admission::default_cost(admission::command_language(&cmd.command)),
    }
}

fn run_one(
    checkout: &Path,
    cmd: &TestCmd,
    opts: &RunOpts,
    // How many tests cargo-nextest runs at a time.
    test_threads: usize,
    sandbox: Option<&dyn Fn(Command) -> Command>,
    cancelled: &impl Fn() -> bool,
    defer_unavailable: bool,
) -> TestCommandOutcome {
    let folder = command_folder(checkout, cmd);
    let cargo = is_cargo_test(&cmd.command);
    // Only a gate with a room state folder learns what its commands cost.
    let learn = opts
        .admission
        .as_ref()
        .and_then(admission::Gate::room_state)
        .map(|room_state| admission_costs::Learn {
            room_state,
            folder: &cmd.folder,
        });

    let learn = learn.map(|learn| (learn, cmd.command.as_str()));
    let root = checkout.join(cargo_root(checkout, &cmd.folder));
    let as_written = match nextest::steps(&cmd.command, &folder, &root, opts, sandbox, cancelled) {
        nextest::Choice::Nextest(steps) => {
            let mut outcome = nextest::Runner {
                cmd,
                dir: &folder,
                steps,
                opts,
                threads: test_threads,
                sandbox,
                cancelled,
                learn,
            }
            .run();
            if defer_unavailable && outcome.timed_out {
                outcome.state = TestState::Skipped;
                outcome.timed_out = false;
                outcome.skip_reason = Some(format!(
                    "timed out after {} s on the job checkout; deferred to the candidate",
                    opts.timeout.as_secs_f64()
                ));
            }
            return outcome;
        }
        nextest::Choice::AsWritten(why) => why,
    };
    // A retry of only the failed tests needs a first run that ran every test target, so that
    // none goes untested: cargo stops at the first failing one without `--no-fail-fast`.
    let targeted = opts.retry_failed && cargo_test_step(&cmd.command).is_some();
    let script = if targeted && !cmd.command.split_whitespace().any(|w| w == NO_FAIL_FAST) {
        format!("{} {NO_FAIL_FAST}", cmd.command.trim_end())
    } else {
        cmd.command.clone()
    };

    let mut execution = execute(&folder, &script, opts, sandbox, cancelled, learn);
    // A command the kernel killed did not fail a test: run it once more after a pause, without
    // marking it as a retry. A second kill leaves `killed` set for the caller to block on.
    if execution.killed && execution.ceiling_hit.is_none() && !execution.timed_out && !cancelled() {
        std::thread::sleep(opts.kill_pause);
        execution = execute(&folder, &script, opts, sandbox, cancelled, learn);
    }
    let mut retried = false;
    let mut first_failure: Option<String> = None;
    let mut counts = None;
    if !execution.success
        && !execution.timed_out
        && !execution.killed
        && !(defer_unavailable && execution.program_missing)
        && opts.retry_failed
        && !cancelled()
    {
        retried = true;
        let mut first = failure_excerpt(cargo, &execution);
        let mut rerun = None;
        if targeted && let Some(names) = execution.tests.retryable() {
            let only = format!("{script} -- --exact {}", names.join(" "));
            // Not learned from: a few tests need less than the whole command.
            let again = execute(&folder, &only, opts, sandbox, cancelled, None);
            // A pass counts only when at least as many tests passed as had failed. A failure
            // that names no test (a harness that rejects the filter) says nothing either.
            let usable = if again.success {
                again.tests.passed >= names.len() as u64
            } else {
                again.timed_out || again.killed || again.tests.retryable().is_some()
            };
            if usable {
                if !first.ends_with('\n') {
                    first.push('\n');
                }
                first.push_str(&format!(
                    "retried only the failed tests: {}\n",
                    names.join(", ")
                ));
                // The totals of the whole run, with the retried tests moved over.
                counts =
                    crate::test_output::counts(&cmd.command, &execution.tail).map(|mut all| {
                        let recovered = all.failed.min(again.tests.passed);
                        all.passed += recovered;
                        all.failed -= recovered;
                        all
                    });
                rerun = Some(again);
            }
        }
        first_failure = Some(first);
        execution = match rerun {
            Some(again) => again,
            None if !cancelled() => execute(&folder, &cmd.command, opts, sandbox, cancelled, learn),
            None => execution,
        };
    }

    let skip_reason = if defer_unavailable && execution.timed_out {
        Some(format!(
            "timed out after {} s on the job checkout; deferred to the candidate",
            opts.timeout.as_secs_f64()
        ))
    } else if defer_unavailable && execution.program_missing {
        Some("program not found on the job checkout; deferred to the candidate".into())
    } else {
        None
    };
    let state = if skip_reason.is_some() {
        TestState::Skipped
    } else if execution.timed_out {
        TestState::TimedOut
    } else if execution.success {
        if retried {
            TestState::PassedOnRetry
        } else {
            TestState::Passed
        }
    } else {
        TestState::Failed
    };

    let counts = counts.or_else(|| crate::test_output::counts(&cmd.command, &execution.tail));
    let mut excerpt = failure_excerpt(cargo, &execution);
    if let Some(why) = as_written {
        nextest::push_line(
            &mut excerpt,
            &format!("roomia: ran this command as written, without cargo-nextest: {why}"),
        );
    }

    TestCommandOutcome {
        folder: cmd.folder.clone(),
        command: cmd.command.clone(),
        state,
        status: execution.status,
        timed_out: execution.timed_out && skip_reason.is_none(),
        killed: execution.killed,
        low_memory: execution.low_memory,
        ceiling_hit: execution.ceiling_hit,
        retried,
        first_failure,
        excerpt,
        counts,
        skip_reason,
    }
}

/// Why later commands in the same run were skipped after `command` ended in a final failure.
fn skip_reason_for(command: &TestCommandOutcome) -> String {
    let place = if command.folder.as_os_str().is_empty() || command.folder == Path::new(".") {
        String::new()
    } else {
        format!(
            " in {}",
            command.folder.display().to_string().replace('\\', "/")
        )
    };
    let how = if command.timed_out {
        "timed out"
    } else if command.killed {
        "was killed by a signal"
    } else {
        "failed"
    };
    format!("earlier command `{}`{place} {how}", command.command)
}

/// The excerpt for a run: for a failing cargo test command the `failures` block when there is
/// one, otherwise the output tail.
fn failure_excerpt(cargo: bool, execution: &Execution) -> String {
    if cargo && !execution.success {
        execution
            .failures
            .clone()
            .unwrap_or_else(|| execution.tail.clone())
    } else {
        execution.tail.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_cancel_before_every_command_ran_is_unverified() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let options = opts(Duration::from_secs(5), false, 40);

        let none_ran = run_cancellable(dir.path(), &[cmd("", "true")], &options, None, || true);
        assert_eq!(none_ran.state, TestState::Unverified);
        assert!(none_ran.commands.is_empty());
        assert!(!none_ran.is_passed());
        assert!(
            none_ran
                .reason
                .is_some_and(|reason| reason.contains("cancelled"))
        );

        let all_ran = run_cancellable(
            dir.path(),
            &[cmd("", "true"), cmd("", "true")],
            &options,
            None,
            || false,
        );
        assert_eq!(all_ran.state, TestState::Passed);
        assert_eq!(all_ran.reason, None);
        Ok(())
    }

    #[test]
    fn cancel_before_acquire_removes_waiting_mark() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let gate = admission::Gate {
            dir: dir.path().join("admission"),
            policy: admission::Policy::default(),
            max_parallel: 1,
            yields: false,
        };
        assert_eq!(admission::running_gates(&gate), 0);
        let mark = gate.dir.join(format!("{}.waiting", std::process::id()));
        assert!(mark.exists());

        let mut options = opts(Duration::from_secs(5), false, 40);
        options.admission = Some(gate);
        let outcome = run_cancellable(dir.path(), &[cmd("", "true")], &options, None, || true);
        assert_eq!(outcome.state, TestState::Unverified);
        assert!(outcome.commands.is_empty());
        assert!(!mark.exists());
        Ok(())
    }

    /// Another gate holds the only slot before each command, so both commands queue.
    #[cfg(unix)]
    #[test]
    fn a_run_keeps_its_admission_place_across_commands() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let gate = admission::Gate {
            dir: dir.path().join("admission"),
            policy: admission::Policy::default(),
            max_parallel: 1,
            yields: true,
        };
        fs::create_dir_all(&gate.dir)?;
        let mut holder = Command::new("sleep").arg("30").spawn()?;
        let entry = gate.dir.join(holder.id().to_string());
        let queued = gate.dir.join(format!("{}.queued", std::process::id()));
        let hold = || fs::write(&entry, "1 0\n").unwrap();
        let places = std::cell::RefCell::new(Vec::new());
        let ended = std::cell::Cell::new(0);
        let mut options = opts(Duration::from_secs(5), false, 40);
        options.admission = Some(gate);
        hold();

        let outcome = run_with_progress(
            dir.path(),
            &[cmd("", "true"), cmd("", "true")],
            &options,
            None,
            || false,
            |_| hold(),
            |_| ended.set(ended.get() + 1),
            |_| {
                let mark = fs::read_to_string(&queued).unwrap();
                let arrived = mark.split_whitespace().nth(3).map(str::to_owned);
                places.borrow_mut().push(arrived);
                fs::remove_file(&entry).unwrap();
            },
        );
        holder.kill()?;
        holder.wait()?;

        assert_eq!(outcome.state, TestState::Passed);
        let places = places.borrow();
        assert_eq!(places.len(), 2);
        assert!(places[0].is_some());
        assert_eq!(places[0], places[1]);
        assert_eq!(ended.get(), 2);
        Ok(())
    }

    /// The gate takes one slot for the whole run: it is held when every command starts and
    /// freed when the run ends, so several commands cannot deadlock on their own slot and the
    /// cap counts the gate once, not once per command (issue 268).
    #[test]
    fn a_gate_holds_one_slot_for_all_its_commands() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let room = tempfile::tempdir()?;
        let mut options = gate_in(room.path());
        options.admission.as_mut().unwrap().max_parallel = 1;
        let slot = options
            .admission
            .as_ref()
            .unwrap()
            .dir
            .join(format!("{}.slot", std::process::id()));
        let held_at_start = std::cell::Cell::new(0);
        let outcome = run_plan(
            dir.path(),
            CommandPlan {
                quick: &[cmd("", "true")],
                normal: &[cmd("", "true")],
                quick_timeout: Duration::from_secs(5),
                defer_unavailable: false,
                probe: None,
            },
            &options,
            None,
            || false,
            |_| {
                if slot.exists() {
                    held_at_start.set(held_at_start.get() + 1);
                }
            },
            |_| {},
            |_| {},
        );
        assert_eq!(outcome.state, TestState::Passed);
        assert_eq!(held_at_start.get(), 2);
        assert!(!slot.exists());
        Ok(())
    }

    #[test]
    fn a_cancel_between_commands_is_unverified() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let stop = dir.path().join("stop");
        let outcome = run_cancellable(
            dir.path(),
            &[cmd("", "touch stop"), cmd("", "true")],
            &opts(Duration::from_secs(5), false, 40),
            None,
            || stop.exists(),
        );
        assert_eq!(outcome.commands.len(), 1);
        // The cancel can also land while `touch` is still running, which fails that command.
        assert!(
            matches!(outcome.state, TestState::Unverified | TestState::Failed),
            "state was {:?}",
            outcome.state
        );
        assert!(!outcome.is_passed());
        Ok(())
    }

    #[test]
    fn run_passes() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let outcome = run(
            dir.path(),
            &[cmd("", "true")],
            &opts(Duration::from_secs(5), true, 40),
        );
        assert_eq!(outcome.state, TestState::Passed);
        assert_eq!(outcome.commands.len(), 1);
        assert_eq!(outcome.commands[0].status, Some(0));
        assert!(outcome.commands[0].first_failure.is_none());
        Ok(())
    }

    #[test]
    fn fail_then_pass_is_passed_on_retry() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let outcome = run(
            dir.path(),
            &[cmd(
                "",
                "if [ -f marker ]; then exit 0; else touch marker; echo first-broke; exit 1; fi",
            )],
            &opts(Duration::from_secs(5), true, 40),
        );
        assert_eq!(outcome.state, TestState::PassedOnRetry);
        assert!(outcome.commands[0].retried);
        assert_eq!(outcome.commands[0].status, Some(0));
        let first = outcome.commands[0]
            .first_failure
            .clone()
            .unwrap_or_default();
        assert!(first.contains("first-broke"), "{first:?}");
        assert!(!outcome.commands[0].excerpt.contains("first-broke"));
        Ok(())
    }

    /// A gate command killed once by a signal runs again without counting as a retry.
    #[test]
    #[cfg_attr(not(unix), ignore = "POSIX signals; Windows has no kill -9")]
    fn a_command_killed_once_passes_on_the_rerun_without_a_retry() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let script = "if [ -f marker ]; then echo ok; else touch marker; kill -9 $$; fi";
        let outcome = run(
            dir.path(),
            &[cmd("", script)],
            &opts(Duration::from_secs(5), true, 40),
        );
        assert_eq!(outcome.state, TestState::Passed);
        assert!(!outcome.commands[0].retried);
        assert!(!outcome.killed());
        Ok(())
    }

    /// Runs `cargo test` with a fake cargo that logs its arguments to `args`. It fails with
    /// `failure` unless the arguments filter by name, and then does `rerun`.
    #[cfg(unix)]
    fn retry_with_fake_cargo(
        failure: &str,
        rerun: &str,
    ) -> std::io::Result<(TestOutcome, Vec<String>)> {
        let dir = tempfile::tempdir()?;
        let bin = tempfile::tempdir()?;
        let cargo = bin.path().join("cargo");
        fs::write(
            &cargo,
            format!(
                "#!/bin/sh\necho \"$*\" >> args\ncase \"$*\" in\n*--exact*)\n{rerun}\n;;\n\
                 *)\ncat <<'END'\n{failure}\nEND\nexit 101\n;;\nesac\n"
            ),
        )?;
        fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755))?;
        let path = std::env::var("PATH").unwrap_or_default();
        let mut options = opts(Duration::from_secs(5), true, 40);
        options.env.insert(
            "PATH".to_string(),
            format!("{}:{path}", bin.path().display()),
        );
        let outcome = run(dir.path(), &[cmd("", "cargo test --workspace")], &options);
        let args = fs::read_to_string(dir.path().join("args"))?;
        // The question whether cargo-nextest is installed, which this cargo answers with a failure.
        let asked = |line: &&str| *line == "nextest --version";
        assert_eq!(args.lines().filter(asked).count(), 1);
        let args = args.lines().filter(|line| !asked(line));
        Ok((outcome, args.map(str::to_owned).collect()))
    }

    #[cfg(unix)]
    const ONE_FAILED: &str = "failures:

---- a::breaks stdout ----
boom

failures:
    a::breaks

test result: FAILED. 4 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out
error: 1 target failed:
    `--lib`";

    #[cfg(unix)]
    #[test]
    fn only_the_failed_tests_are_retried() -> std::io::Result<()> {
        let (outcome, args) = retry_with_fake_cargo(
            ONE_FAILED,
            "echo 'test result: ok. 1 passed; 0 failed; 0 ignored'",
        )?;
        assert_eq!(outcome.state, TestState::PassedOnRetry);
        assert_eq!(
            args,
            [
                "test --workspace --no-fail-fast",
                "test --workspace --no-fail-fast -- --exact a::breaks"
            ]
        );
        assert_eq!(
            outcome.counts,
            Some(TestCounts {
                passed: 5,
                failed: 0,
                ignored: 0,
            })
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_retry_that_fails_again_stays_failed() -> std::io::Result<()> {
        let (outcome, args) = retry_with_fake_cargo(
            ONE_FAILED,
            &format!("cat <<'END'\n{ONE_FAILED}\nEND\nexit 101"),
        )?;
        assert_eq!(outcome.state, TestState::Failed);
        assert_eq!(args.len(), 2);
        Ok(())
    }

    /// A retry that ran no test is no pass, and a failure without names cannot be filtered:
    /// both rerun the whole command.
    #[cfg(unix)]
    #[test]
    fn the_whole_command_is_retried_when_the_names_do_not_do() -> std::io::Result<()> {
        let (_, args) = retry_with_fake_cargo(
            ONE_FAILED,
            "echo 'test result: ok. 0 passed; 0 failed; 0 ignored'",
        )?;
        assert_eq!(args.last().map(String::as_str), Some("test --workspace"));
        assert_eq!(args.len(), 3);

        for failure in [
            "error: could not compile `a` due to 1 previous error".to_owned(),
            // A second target died without naming its tests.
            ONE_FAILED.replace("1 target failed", "2 targets failed"),
            ONE_FAILED.replace("a::breaks", "src/lib.rs - a (line 3)"),
        ] {
            let (_, args) = retry_with_fake_cargo(&failure, "exit 0")?;
            assert_eq!(
                args,
                ["test --workspace --no-fail-fast", "test --workspace"],
                "{failure}"
            );
        }
        Ok(())
    }

    #[test]
    #[cfg_attr(not(unix), ignore = "POSIX signals; Windows has no kill -9")]
    fn a_command_killed_every_time_stays_killed() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let outcome = run(
            dir.path(),
            &[cmd("", "echo run >> runs; kill -9 $$")],
            &opts(Duration::from_secs(5), true, 40),
        );
        assert!(outcome.killed());
        assert!(!outcome.commands[0].retried);
        assert_eq!(
            fs::read_to_string(dir.path().join("runs"))?.lines().count(),
            2
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_gate_command_records_its_peak_memory() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let room = tempfile::tempdir()?;
        let outcome = run(dir.path(), &[cmd(".", "sleep 1")], &gate_in(room.path()));
        assert_eq!(outcome.state, TestState::Passed);
        let costs = admission_costs::load(room.path());
        let entry = costs.get(".|sleep 1|warm").expect("a recorded peak");
        assert_eq!(entry.samples, 1);
        assert!(entry.peaks[0] > 0, "{entry:?}");
        Ok(())
    }

    #[test]
    #[cfg_attr(not(unix), ignore = "POSIX signals; Windows has no kill -9")]
    fn a_command_cut_short_by_a_signal_records_nothing() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let room = tempfile::tempdir()?;
        let outcome = run(
            dir.path(),
            &[cmd(".", "sleep 1; kill -9 $$")],
            &gate_in(room.path()),
        );
        assert!(outcome.killed());
        assert_eq!(admission_costs::load(room.path()), Default::default());
        Ok(())
    }

    #[test]
    fn the_gate_reserves_what_the_room_learned() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let room = tempfile::tempdir()?;
        let mut opts = gate_in(room.path());
        // An empty value ignores a CARGO_TARGET_DIR of the machine running the test.
        opts.env
            .insert("CARGO_TARGET_DIR".to_owned(), String::new());
        let gate = opts.admission.as_ref().unwrap();
        let command = cmd(".", "cargo test");
        assert_eq!(
            command_cost(dir.path(), &command, &opts, gate),
            admission::default_cost("rust")
        );
        // No target folder yet: cold.
        let key = admission_costs::key(Path::new("."), "cargo test", true);
        for _ in 0..3 {
            admission_costs::record(room.path(), &key, 2000).unwrap();
        }
        let cost = command_cost(dir.path(), &command, &opts, gate);
        assert_eq!((cost.peak_mb, cost.learned_runs), (2200, 3));
        // With a target folder the same command is warm, with no history of its own.
        fs::create_dir(dir.path().join("target"))?;
        assert_eq!(
            command_cost(dir.path(), &command, &opts, gate),
            admission::default_cost("rust")
        );
        Ok(())
    }

    #[test]
    fn a_normal_failure_is_retried_and_not_killed() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let outcome = run(
            dir.path(),
            &[cmd("", "echo run >> runs; exit 1")],
            &opts(Duration::from_secs(5), true, 40),
        );
        assert_eq!(outcome.state, TestState::Failed);
        assert!(outcome.commands[0].retried && !outcome.commands[0].killed);
        assert!(!outcome.killed());
        assert_eq!(
            fs::read_to_string(dir.path().join("runs"))?.lines().count(),
            2
        );
        Ok(())
    }

    #[test]
    fn fail_twice_is_failed() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let outcome = run(
            dir.path(),
            &[cmd("", "echo boom; exit 1")],
            &opts(Duration::from_secs(5), true, 40),
        );
        assert_eq!(outcome.state, TestState::Failed);
        assert!(outcome.commands[0].retried);
        assert!(outcome.excerpt.contains("boom"));
        assert_eq!(outcome.counts, None);
        Ok(())
    }

    #[test]
    fn timeout_is_not_retried() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let outcome = run(
            dir.path(),
            &[cmd("", "echo before; sleep 5")],
            &opts(Duration::from_millis(150), true, 40),
        );
        assert_eq!(outcome.state, TestState::TimedOut);
        assert!(outcome.commands[0].timed_out);
        assert!(!outcome.commands[0].retried);
        assert!(outcome.excerpt.contains("before"));
        Ok(())
    }

    #[test]
    fn tail_keeps_order_with_merged_streams() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let outcome = run(
            dir.path(),
            &[cmd("", "echo one; echo two >&2; echo three; exit 1")],
            &opts(Duration::from_secs(5), false, 10),
        );
        assert_eq!(outcome.state, TestState::Failed);
        let one = outcome.excerpt.find("one").unwrap();
        let two = outcome.excerpt.find("two").unwrap();
        let three = outcome.excerpt.find("three").unwrap();
        assert!(one < two && two < three, "tail was: {}", outcome.excerpt);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn cargo_counts_and_failures_excerpt() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let bin = tempfile::tempdir()?;
        let cargo = bin.path().join("cargo");
        fs::write(
            &cargo,
            "#!/bin/sh\n\
             echo 'running 1 test'\n\
             echo 'test result: ok. 1 passed; 1 failed; 2 ignored; 0 measured; 0 filtered out'\n\
             echo 'failures:'\n\
             echo ''\n\
             echo '---- my_test stdout ----'\n\
             echo 'boom'\n\
             exit 1\n",
        )?;
        let mut permissions = fs::metadata(&cargo)?.permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&cargo, permissions)?;

        let mut env = BTreeMap::new();
        let path = std::env::var("PATH").unwrap_or_default();
        env.insert(
            "PATH".to_string(),
            format!("{}:{path}", bin.path().display()),
        );
        let options = RunOpts {
            timeout: Duration::from_secs(5),
            retry_failed: false,
            kill_pause: Duration::ZERO,
            env,
            tail_lines: 40,
            admission: None,
            gate_test_threads: None,
        };
        let outcome = run(dir.path(), &[cmd("", "cargo test")], &options);
        assert_eq!(outcome.state, TestState::Failed);
        assert_eq!(
            outcome.counts,
            Some(TestCounts {
                passed: 1,
                failed: 1,
                ignored: 2,
            })
        );
        assert!(outcome.excerpt.contains("failures:"));
        assert!(outcome.excerpt.contains("my_test"));
        assert!(outcome.excerpt.contains("boom"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn other_runners_fill_in_counts() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let bin = tempfile::tempdir()?;
        let pytest = bin.path().join("pytest");
        fs::write(
            &pytest,
            "#!/bin/sh\n\
             echo 'tests/test_calc.py .F.s'\n\
             echo '==== 1 failed, 2 passed, 1 skipped in 0.04s ===='\n\
             exit 1\n",
        )?;
        fs::set_permissions(&pytest, fs::Permissions::from_mode(0o755))?;
        let mut env = BTreeMap::new();
        let path = std::env::var("PATH").unwrap_or_default();
        env.insert(
            "PATH".to_string(),
            format!("{}:{path}", bin.path().display()),
        );
        let options = RunOpts {
            timeout: Duration::from_secs(5),
            retry_failed: false,
            kill_pause: Duration::ZERO,
            env,
            tail_lines: 40,
            admission: None,
            gate_test_threads: None,
        };
        let outcome = run(dir.path(), &[cmd("", "pytest -q")], &options);
        assert_eq!(outcome.state, TestState::Failed);
        assert_eq!(
            outcome.counts,
            Some(TestCounts {
                passed: 2,
                failed: 1,
                ignored: 1,
            })
        );
        Ok(())
    }

    #[test]
    fn unknown_runner_output_has_no_counts() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let outcome = run(
            dir.path(),
            &[cmd(
                "",
                "echo 'test result: ok. 1 passed; 0 failed; 0 ignored'; true",
            )],
            &opts(Duration::from_secs(5), false, 40),
        );
        assert_eq!(outcome.state, TestState::Passed);
        assert_eq!(outcome.counts, None);
        Ok(())
    }

    #[test]
    fn a_probe_of_a_command_that_cannot_be_filtered_runs_the_whole_plan() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let cmds = [cmd("", "echo run >> runs")];
        let probe = Probe {
            folder: PathBuf::new(),
            command: cmds[0].command.clone(),
            cases: BTreeSet::from([("calc".to_owned(), "adds".to_owned())]),
            doctests: Vec::new(),
        };
        let outcome = run_plan(
            dir.path(),
            CommandPlan {
                normal: &cmds,
                probe: Some(&probe),
                ..CommandPlan::default()
            },
            &opts(Duration::from_secs(5), true, 40),
            None,
            || false,
            |_| {},
            |_| {},
            |_| {},
        );
        assert_eq!(outcome.state, TestState::Passed);
        assert_eq!(
            fs::read_to_string(dir.path().join("runs"))?.lines().count(),
            1
        );
        Ok(())
    }

    #[test]
    fn no_commands_is_unverified() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let outcome = run(dir.path(), &[], &RunOpts::default());
        assert_eq!(outcome.state, TestState::Unverified);
        assert!(
            outcome
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains("no test command"))
        );
        Ok(())
    }

    #[test]
    fn a_final_failure_skips_the_remaining_commands_and_keeps_order() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        fs::create_dir(dir.path().join("app"))?;
        let cmds = [
            cmd("", "echo first >> order"),
            cmd("app", "echo second >> ../order; exit 1"),
            cmd("", "echo third >> order"),
            cmd("", "echo fourth >> order"),
        ];
        let started = std::cell::RefCell::new(Vec::new());
        let outcome = run_with_progress(
            dir.path(),
            &cmds,
            &opts(Duration::from_secs(5), true, 40),
            None,
            || false,
            |c| started.borrow_mut().push(c.command.clone()),
            |_| {},
            |_| {},
        );
        assert_eq!(outcome.state, TestState::Failed);
        assert!(!outcome.is_passed());
        assert!(outcome.has_skipped());
        assert_eq!(started.borrow().len(), 2);
        assert_eq!(
            fs::read_to_string(dir.path().join("order"))?
                .lines()
                .collect::<Vec<_>>(),
            ["first", "second", "second"]
        );
        assert_eq!(outcome.commands.len(), 4);
        assert_eq!(
            outcome.commands.iter().map(|c| c.state).collect::<Vec<_>>(),
            [
                TestState::Passed,
                TestState::Failed,
                TestState::Skipped,
                TestState::Skipped,
            ]
        );
        assert_eq!(outcome.commands[0].folder, PathBuf::new());
        assert_eq!(outcome.commands[1].folder, PathBuf::from("app"));
        assert!(outcome.commands[1].retried);
        assert_eq!(outcome.commands[2].command, cmds[2].command);
        assert_eq!(outcome.commands[3].command, cmds[3].command);
        for skipped in &outcome.commands[2..] {
            assert_eq!(skipped.status, None);
            assert!(!skipped.retried);
            let reason = skipped.skip_reason.as_deref().expect("skip reason");
            assert!(reason.contains("in app failed"), "{reason}");
        }
        Ok(())
    }

    #[test]
    fn a_command_that_passes_on_retry_does_not_skip_the_rest() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let cmds = [
            cmd(
                "",
                "if [ -f marker ]; then echo one-pass >> order; exit 0; \
                 else touch marker; echo one-fail >> order; exit 1; fi",
            ),
            cmd("", "echo two >> order"),
            cmd("", "echo three >> order"),
        ];
        let outcome = run(dir.path(), &cmds, &opts(Duration::from_secs(5), true, 40));
        assert_eq!(outcome.state, TestState::PassedOnRetry);
        assert!(outcome.is_passed());
        assert!(!outcome.has_skipped());
        assert_eq!(
            fs::read_to_string(dir.path().join("order"))?
                .lines()
                .collect::<Vec<_>>(),
            ["one-fail", "one-pass", "two", "three"]
        );
        assert_eq!(
            outcome.commands.iter().map(|c| c.state).collect::<Vec<_>>(),
            [
                TestState::PassedOnRetry,
                TestState::Passed,
                TestState::Passed
            ]
        );
        assert!(outcome.commands.iter().all(|c| c.skip_reason.is_none()));
        Ok(())
    }

    #[test]
    fn a_timeout_skips_the_remaining_commands() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let outcome = run(
            dir.path(),
            &[cmd("", "sleep 5"), cmd("", "touch ran")],
            &opts(Duration::from_millis(150), true, 40),
        );
        assert_eq!(outcome.state, TestState::TimedOut);
        assert!(!outcome.is_passed());
        assert!(outcome.has_skipped());
        assert!(!dir.path().join("ran").exists());
        assert_eq!(outcome.commands.len(), 2);
        assert_eq!(outcome.commands[0].state, TestState::TimedOut);
        assert_eq!(outcome.commands[1].state, TestState::Skipped);
        assert!(
            outcome.commands[1]
                .skip_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("timed out"))
        );
        Ok(())
    }

    #[test]
    #[cfg_attr(not(unix), ignore = "POSIX signals; Windows has no kill -9")]
    fn a_double_signal_kill_skips_the_rest_and_stays_killed() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let outcome = run(
            dir.path(),
            &[cmd("", "kill -9 $$"), cmd("", "touch ran")],
            &opts(Duration::from_secs(5), true, 40),
        );
        assert_eq!(outcome.state, TestState::Failed);
        assert!(outcome.killed());
        assert!(!outcome.is_passed());
        assert!(outcome.has_skipped());
        assert!(!dir.path().join("ran").exists());
        assert_eq!(outcome.commands.len(), 2);
        assert_eq!(outcome.commands[1].state, TestState::Skipped);
        assert!(
            outcome.commands[1]
                .skip_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("signal"))
        );
        Ok(())
    }

    #[test]
    fn a_skipped_command_never_counts_as_passed() {
        for state in [
            TestState::Passed,
            TestState::PassedOnRetry,
            TestState::Skipped,
            TestState::Unverified,
        ] {
            let outcome = TestOutcome {
                state,
                counts: None,
                excerpt: String::new(),
                reason: None,
                commands: vec![TestCommandOutcome::skipped(
                    &cmd("", "cargo test"),
                    "earlier command failed",
                )],
                covered: Vec::new(),
            };
            assert!(outcome.has_skipped());
            assert!(!outcome.is_passed(), "state {state:?} should not pass");
        }
    }
}
