use super::*;

#[cfg(unix)]
pub(super) use nix::{
    sys::{
        signal::{Signal, kill, killpg},
        wait::{WaitPidFlag, WaitStatus, waitpid},
    },
    unistd::{ForkResult, Pid, fork},
};

pub(super) use crate::{adapter::Config, workspace::Holds};
pub(super) use std::time::Instant;

pub(super) const FLOOR: u64 = test_runner::GATE_MEM_FLOOR;
pub(super) const SEC: Duration = Duration::from_secs(1);

pub(super) struct Fixture {
    _temp: tempfile::TempDir,
    pub(super) dir: PathBuf,
    pub(super) project: PathBuf,
    pub(super) room: Room,
    pub(super) base: String,
}

impl Fixture {
    pub(super) fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let dir = roomia_platform::fs::canonicalize(temp.path())?;
        let project = dir.join("project");
        fs::create_dir(&project)?;
        git(&project, &["init", "-q", "-b", "main"])?;
        let base = commit(&project, "seed", "seed\n")?;
        // The room lives untracked in the project, as in the workspace tests.
        let room = Room::init(&project)?;
        trust::set(&project, true)?;
        let fixture = Self {
            _temp: temp,
            dir,
            project,
            room,
            base,
        };
        fixture.config("")?;
        Ok(fixture)
    }

    /// Writes room.toml. The tests predate the `leader` review default, so a config that
    /// leaves `[merge] review` out gets `none`; tests of the review ask for it explicitly.
    pub(super) fn config(&self, text: &str) -> Result<()> {
        let mut table: toml::Table = toml::from_str(text)?;
        let merge = table
            .entry("merge")
            .or_insert_with(|| toml::Value::Table(toml::Table::new()))
            .as_table_mut()
            .expect("[merge] is a table");
        merge
            .entry("review")
            .or_insert_with(|| toml::Value::String("none".into()));
        // Every test command here ends in seconds. The 600 s production default equals the
        // gate's per-test timeout, so a command whose output pipe never reaches end of file
        // (see `bound_forked_child`) would outlive the gate and leave no message. A test that
        // sets its own `test_timeout` keeps it.
        merge
            .entry("test_timeout")
            .or_insert_with(|| toml::Value::String("120s".into()));
        fs::write(self.room.path().join("room.toml"), toml::to_string(&table)?)?;
        Ok(())
    }

    pub(super) fn pending(&self, id: &str, file: &str, content: &str) -> Result<PendingMerge> {
        let worktree = Worktree::create(&self.room, id)?;
        commit(&worktree.path, file, content)?;
        let head = worktree.seal(id, &[])?;
        Ok(PendingMerge::new(worktree, head))
    }

    pub(super) fn process(&self, id: &str, pending: PendingMerge) -> MergeOutcome {
        process(&self.room, &Jobs::new(&self.room), id, pending)
    }

    pub(super) fn head(&self) -> Result<String> {
        git(&self.project, &["rev-parse", "HEAD"])
    }

    pub(super) fn landed(&self, head: &str) -> Result<bool> {
        on_branch(&self.room, "refs/heads/main", head)
    }

    /// Turns `[merge] batch` on, and leaves the other settings as they are.
    pub(super) fn batch_on(&self) -> Result<()> {
        let path = self.room.path().join("room.toml");
        let mut table: toml::Table = toml::from_str(&fs::read_to_string(&path)?)?;
        table["merge"]
            .as_table_mut()
            .context("[merge] is a table")?
            .insert("batch".into(), toml::Value::Boolean(true));
        Ok(fs::write(path, toml::to_string(&table)?)?)
    }

    pub(super) fn log(&self, id: &str) -> Result<String> {
        Ok(fs::read_to_string(
            self.room
                .path()
                .join("jobs")
                .join(format!("{id}.merge.log")),
        )?)
    }

    pub(super) fn queue(&self) -> Result<Queue> {
        Queue::open(&self.room)
    }

    pub(super) fn dead_entry(
        &self,
        id: &str,
        state: EntryState,
        head: &str,
        recovered: u32,
    ) -> Entry {
        Entry {
            room: EntryRoom::Legacy(self.room.path().to_owned()),
            id: id.into(),
            // No such process: the holder is dead.
            pid: u32::MAX - 1,
            birth: Some(1),
            boot: None,
            approved_at: None,
            state,
            candidate: None,
            tested_parent: None,
            unverified: None,
            head: head.into(),
            source: None,
            resolution: None,
            recovered,
            alone: false,
            part: None,
            blamed: None,
            must_test: false,
            probe: None,
        }
    }
}

pub(super) fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let output = crate::test_git(dir)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@localhost",
            "-c",
            "commit.gpgSign=false",
        ])
        .args(args)
        .output()?;
    ensure!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim_end().to_owned())
}

pub(super) fn commit(dir: &Path, name: &str, content: &str) -> Result<String> {
    fs::write(dir.join(name), content)?;
    git(dir, &["add", "--", name])?;
    git(dir, &["commit", "-qm", name])?;
    git(dir, &["rev-parse", "HEAD"])
}

pub(super) fn entry_of(queue: &Queue, id: &str) -> Option<Entry> {
    let suffix = format!("-{id}.json");
    queue
        .entries()
        .ok()?
        .into_iter()
        .find(|path| file_name(path).ends_with(&suffix))
        .and_then(|path| read_entry(&path).ok().flatten())
}

pub(super) fn wait_until(what: &str, ready: impl FnMut() -> bool) -> Result<()> {
    wait_within(Duration::from_secs(60), what, ready)
}

pub(super) fn wait_within(
    limit: Duration,
    what: &str,
    mut ready: impl FnMut() -> bool,
) -> Result<()> {
    let deadline = Instant::now() + limit;
    while !ready() {
        ensure!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

/// Waits for `ready` as long as the forked merge child lives, however loaded the machine
/// is: its alarm ends it after `CHILD_LIMIT`.
pub(super) fn wait_while_alive(
    child: Pid,
    what: &str,
    mut ready: impl FnMut() -> bool,
) -> Result<()> {
    while !ready() {
        let status = waitpid(child, Some(WaitPidFlag::WNOHANG))?;
        ensure!(
            status == WaitStatus::StillAlive,
            "the merge child ended while waiting for {what}: {status:?}"
        );
        thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

/// The longest a forked merge child may live. Its jobs end in seconds; this is far above
/// that and far below the gate's 600 s test timeout, so a hung child fails its test with a
/// message instead of holding the whole test binary until the gate kills it.
pub(super) const CHILD_LIMIT: Duration = Duration::from_secs(240);

/// The first thing a forked merge child does, using only plain system calls (other test threads' locks may be held for
/// good in the child).
/// - `alarm` ends a child hung on a lock another thread held at the fork, or in `wait_turn`, which has no limit.
/// - `PR_SET_PDEATHSIG` ends it when the forking thread ends, however the test ends, so a failed test leaves no orphan.
///   Linux tracks the forking thread.
/// - Descriptors above stderr are closed: a fork copies every descriptor, including write ends of stdout/stderr pipes
///   another thread just created for `git`, `bwrap` or a test command (`spawn_watched`, `Command::output` read until
///   EOF) and `flock` locks held by concurrent tests. The child never execs, so would hold them until exit. `Fixture`
///   and `PendingMerge` hold no open descriptors, and the child opened none yet.
#[cfg(unix)]
pub(super) fn bound_forked_child() {
    // SAFETY: `alarm`, `prctl` and `close` are plain async-signal-safe system calls.
    unsafe {
        nix::libc::alarm(CHILD_LIMIT.as_secs() as u32);
        #[cfg(target_os = "linux")]
        nix::libc::prctl(
            nix::libc::PR_SET_PDEATHSIG,
            nix::libc::SIGKILL as nix::libc::c_ulong,
            0 as nix::libc::c_ulong,
            0 as nix::libc::c_ulong,
            0 as nix::libc::c_ulong,
        );
        for fd in 3..4096 {
            nix::libc::close(fd);
        }
    }
}

/// Runs `process` for the job in a forked child, which shares this thread's state root
/// (the test state directory is per thread). Exit code 0 means accepted.
#[cfg(unix)]
pub(super) fn fork_merge(fixture: &Fixture, id: &str, pending: PendingMerge) -> Result<Pid> {
    // SAFETY: the child never returns into the test harness; it leaves with `_exit`.
    match unsafe { fork() }? {
        ForkResult::Child => {
            bound_forked_child();
            let code = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                match fixture.process(id, pending).state {
                    MergeState::Accepted => 0,
                    state => 10 + state as i32,
                }
            }))
            .unwrap_or(99);
            unsafe { nix::libc::_exit(code) }
        }
        ForkResult::Parent { child } => Ok(child),
    }
}

pub(super) fn exit_code(child: Pid) -> Result<i32> {
    // The child stops itself after `CHILD_LIMIT`; this is the backstop.
    let deadline = Instant::now() + CHILD_LIMIT + Duration::from_secs(30);
    loop {
        match waitpid(child, Some(WaitPidFlag::WNOHANG))? {
            WaitStatus::StillAlive => {}
            WaitStatus::Exited(_, code) => return Ok(code),
            WaitStatus::Signaled(_, Signal::SIGALRM, _) => bail!(
                "the merge child hung: it was still running after {} s and its alarm \
                     stopped it (inferred: a lock or a queue turn it waited on was never freed)",
                CHILD_LIMIT.as_secs()
            ),
            other => bail!("merge child ended with {other:?}"),
        }
        if Instant::now() >= deadline {
            let _ = kill(child, Signal::SIGKILL);
            let _ = waitpid(child, None);
            bail!(
                "the merge child was still running {} s after the fork and was killed",
                (CHILD_LIMIT + Duration::from_secs(30)).as_secs()
            );
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// A job that leaves `files` uncommitted, sealed the way Roomia seals a finished job.
pub(super) fn leaves(fx: &Fixture, id: &str, files: &[&str]) -> Result<PendingMerge> {
    let worktree = Worktree::create(&fx.room, id)?;
    for file in files {
        let path = worktree.path.join(file);
        fs::create_dir_all(path.parent().expect("file in a folder"))?;
        fs::write(path, "fixture\n")?;
    }
    let head = worktree.seal(id, &[".".into()])?;
    Ok(PendingMerge::new(worktree, head))
}

pub(super) fn assert_landed_and_done(fx: &Fixture, jobs: &Jobs, head: &str) -> Result<()> {
    assert!(fx.landed(head)?);
    let job = jobs.status(Some(&format!("id {INTERRUPTED}")))?;
    assert_eq!(job["status"], "done", "{job}");
    assert_eq!(job["merge"]["state"], "accepted", "{job}");
    let log = fx.log(INTERRUPTED)?;
    assert!(!log.contains("outcome: blocked"), "{log}");
    assert!(fx.queue()?.entries()?.is_empty());
    Ok(())
}

/// Every test run adds a line to the returned file.
pub(super) fn count_runs(fx: &Fixture) -> Result<PathBuf> {
    let runs = fx.dir.join("runs");
    fx.config(&format!(
        "[merge]\nsandbox_tests = false\n[tests]\ncommand = 'echo run >> {}'\n",
        runs.display()
    ))?;
    Ok(runs)
}

/// Sets `[check]` and a test command that fails, printing the file `a`, unless `a` is absent
/// or says `fixed`. Each run adds the commit it tests to the returned file; the integration
/// checkout has no `.git`, its Git directory lies beside it.
pub(super) fn fix_config(fx: &Fixture, check: &str) -> Result<PathBuf> {
    let seen = fx.dir.join("seen");
    fx.config(&format!(
        "[merge]\nsandbox_tests = false\n[check]\n{check}\n[tests]\n\
             command = 'git --git-dir=../git rev-parse HEAD >> {}; \
             text=$(cat a 2>/dev/null || echo fixed); \
             if [ \"$text\" != fixed ]; then echo \"$text\"; exit 1; fi'\n",
        seen.display(),
    ))?;
    Ok(seen)
}

pub(super) fn settle(
    fx: &Fixture,
    id: &str,
    pending: PendingMerge,
    cannot_resume: Option<&str>,
    resume: &dyn Fn(&Room, &str, &str) -> Result<adapter::Turn>,
) -> Result<Settled> {
    let why = |_: &Room, _: &str| cannot_resume.map(str::to_owned);
    let resume = |room: &Room, id: &str, prompt: &str| {
        let turn = resume(room, id, prompt)?;
        let jobs = Jobs::new(room);
        if jobs.batch_repair(id).is_some() {
            let pending = PendingMerge::load(room, id)?;
            jobs.save_fix_result(id, pending.head, turn.result("codex", &Config::default()))?;
        }
        Ok(turn)
    };
    process_and_fix_with(
        &fx.room,
        &Jobs::new(&fx.room),
        id,
        pending,
        &adapter::resolve_merge_conflict,
        &Fixer {
            cannot_resume: &why,
            resume: &resume,
        },
    )
}

/// Runs a job whose agent left `content` in `a` and merges it the way a call does, with
/// `resume` as the agent of the fix rounds.
pub(super) fn merge_with_fixes(
    fx: &Fixture,
    content: &str,
    cannot_resume: Option<&str>,
    resume: &dyn Fn(&Room, &str, &str) -> Result<adapter::Turn>,
) -> Result<(String, Settled)> {
    let jobs = Jobs::new(&fx.room);
    jobs.run_sync(
        "codex",
        &Config::default(),
        "edit",
        |id| {
            let pending = fx.pending(id, "a", content)?;
            jobs.save_reply(id, "reply")?;
            jobs.save_merge_result(id, json!({"input_tokens": 10, "output_tokens": 5}))?;
            jobs.enter_merge(id)?;
            let settled = settle(fx, id, pending, cannot_resume, resume)?;
            let outcome = &settled.outcome;
            jobs.finish_merge(id, outcome.state.landed(), outcome.reason.clone())?;
            Ok((id.to_owned(), settled))
        },
        |_| json!({"text": "reply"}),
    )
}

pub(super) fn fix_turn() -> Result<adapter::Turn> {
    let usage = adapter::Usage {
        input_tokens: 100,
        cached_tokens: 0,
        output_tokens: 1,
    };
    adapter::turn(Some("session"), Some("done"), usage)
}

/// A job parked at the merge, with a kept checkout that adds `change` (or nothing).
pub(super) fn parked_job(fx: &Fixture, jobs: &Jobs, change: bool) -> Result<String> {
    jobs.run_sync(
        "codex",
        &Config::default(),
        "edit",
        |id| {
            let pending = if change {
                fx.pending(id, "new", "job work\n")?
            } else {
                let worktree = Worktree::create(&fx.room, id)?;
                let head = worktree.seal(id, &[])?;
                PendingMerge::new(worktree, head)
            };
            jobs.save_reply(id, "Done: x\nLeft: docs")?;
            jobs.enter_merge(id)?;
            // Empty parked checkouts can still exist on older job records.
            let outcome = if change {
                park_unfinished(&fx.room, jobs, id, &pending, "stuck")
            } else {
                let outcome = MergeOutcome::new(MergeState::Parked, "legacy parked job");
                jobs.record_merge(id, outcome.to_value())?;
                outcome
            };
            assert_eq!(outcome.state, MergeState::Parked);
            jobs.finish_merge(id, false, outcome.reason)?;
            Ok(id.to_owned())
        },
        |_| json!({"text": "reply"}),
    )
}

/// A job parked on a dirty checkout whose head the leader then merges by hand: it landed
/// outside the queue with no Roomia mark.
pub(super) fn hand_merged_job(fx: &Fixture) -> Result<String> {
    fx.config("[merge]\nsandbox_tests = false\nland_when_dirty = \"never\"\n")?;
    let jobs = Jobs::new(&fx.room);
    let (id, head) = jobs.run_sync(
        "codex",
        &Config::default(),
        "edit",
        |id| {
            let pending = fx.pending(id, "feature", "one\ntwo\n")?;
            let head = pending.head.clone();
            jobs.save_reply(id, "reply")?;
            jobs.save_merge_result(id, json!({"agent": "codex"}))?;
            jobs.enter_merge(id)?;
            fs::write(fx.project.join("seed"), "dirty\n")?;
            let outcome = fx.process(id, pending);
            jobs.finish_merge(id, false, outcome.reason)?;
            Ok((id.to_owned(), head))
        },
        |_| json!({"text": "reply"}),
    )?;
    fs::write(fx.project.join("seed"), "seed\n")?;
    git(
        &fx.project,
        &["merge", "--no-ff", "-q", "-m", "merge by hand", &head],
    )?;
    Ok(id)
}

/// The job of the #337 tests.
pub(super) const INTERRUPTED: &str = "r1abc";
