use super::*;
use crate::merge_queue::test_support::git;
use crate::merge_queue::test_support::*;

#[test]
fn a_holder_killed_while_testing_is_requeued_once_and_nothing_landed() -> Result<()> {
    let fx = Fixture::new()?;
    let (mark, pid) = (fx.dir.join("mark"), fx.dir.join("pid"));
    fx.config(&format!(
        "[merge]\nsandbox_tests = false\n[tests]\n\
             command = 'if [ ! -e {0} ]; then touch {0}; echo $$ > {1}; sleep 30; fi'\n",
        mark.display(),
        pid.display()
    ))?;
    let a = fx.pending("a", "a", "a\n")?;
    let b = fx.pending("b", "b", "b\n")?;
    let (a_head, b_head) = (a.head.clone(), b.head.clone());
    let queue = fx.queue()?;

    let child = fork_merge(&fx, "a", a)?;
    let mut shell = None;
    wait_until("the first test command", || {
        shell = fs::read_to_string(&pid)
            .ok()
            .and_then(|text| text.trim().parse::<i32>().ok());
        shell.is_some()
    })?;
    let entry = entry_of(&queue, "a").expect("the first entry");
    assert_eq!(entry.state, EntryState::Testing);
    assert!(matches!(entry.candidate, Some(Candidate::FastForward(_))));
    kill(child, Signal::SIGKILL)?;
    assert!(matches!(waitpid(child, None)?, WaitStatus::Signaled(..)));
    let group = roomia_platform::process::checked_group(i64::from(shell.unwrap()))?;
    let _ = killpg(Pid::from_raw(group), Signal::SIGKILL);
    assert_eq!(
        fx.head()?,
        fx.base,
        "nothing may land before the tests pass"
    );

    let second = fx.process("b", b);
    assert_eq!(second.state, MergeState::Accepted, "{second:?}");
    assert!(fx.landed(&a_head)? && fx.landed(&b_head)?);
    let log = fx.log("a")?;
    assert!(
        log.contains("died with this entry in state testing"),
        "{log}"
    );
    assert!(log.contains("outcome: accepted"), "{log}");
    assert!(Worktree::load(&fx.room, "a").is_err());
    assert!(queue.entries()?.is_empty());
    Ok(())
}

#[test]
fn a_dead_holder_already_recovered_once_is_blocked_not_rerun() -> Result<()> {
    let fx = Fixture::new()?;
    let a = fx.pending("a", "a", "a\n")?;
    let b = fx.pending("b", "b", "b\n")?;
    let queue = fx.queue()?;
    queue.append(
        &fx.room,
        &fx.dead_entry("a", EntryState::Testing, &a.head, MAX_RECOVERIES),
    )?;

    let second = fx.process("b", b);
    assert_eq!(second.state, MergeState::AcceptedUnverified, "{second:?}");
    assert!(!fx.landed(&a.head)?);
    let log = fx.log("a")?;
    assert!(log.contains("recovered outcome: blocked"), "{log}");
    assert!(log.contains("died again"), "{log}");
    assert!(Worktree::load(&fx.room, "a").is_ok());
    assert!(queue.entries()?.is_empty());
    Ok(())
}

#[test]
fn recovery_quotes_the_recorded_end_and_when_the_entry_was_last_alive() -> Result<()> {
    let fx = Fixture::new()?;
    let a = fx.pending("a", "a", "a\n")?;
    let b = fx.pending("b", "b", "b\n")?;
    let entry = fx.dead_entry("a", EntryState::Testing, &a.head, MAX_RECOVERIES);
    let path = fx.queue()?.append(&fx.room, &entry)?;
    touch(
        &path,
        std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(86_400),
    );
    note_runner_end(fx.room.path(), "a", entry.pid, "ended with\nsignal: 9");
    // Another runner of the job is not quoted.
    note_runner_end(fx.room.path(), "a", entry.pid - 1, "returned an error");

    fx.process("b", b);
    let log = fx.log("a")?;
    assert!(
        log.contains(
            "last seen alive 1970-01-02T00:00:00Z; recorded: ended with signal: 9; recovering"
        ),
        "{log}"
    );
    Ok(())
}

#[test]
fn a_reboot_does_not_count_against_the_recovery_of_an_entry() -> Result<()> {
    let fx = Fixture::new()?;
    let a = fx.pending("a", "a", "a\n")?;
    let b = fx.pending("b", "b", "b\n")?;
    let queue = fx.queue()?;
    let mut entry = fx.dead_entry("a", EntryState::Testing, &a.head, MAX_RECOVERIES);
    entry.boot = jobs::current_boot().map(|boot| boot ^ 1);
    queue.append(&fx.room, &entry)?;
    let seen = fx.dir.join("seen");
    fx.config(&format!(
        "[merge]\nsandbox_tests = false\n[tests]\ncommand = 'cat {} >> {} 2>/dev/null; true'\n",
        queue.entries()?.remove(0).display(),
        seen.display()
    ))?;

    let second = fx.process("b", b);
    assert_eq!(second.state, MergeState::Accepted, "{second:?}");
    assert!(fx.landed(&a.head)?);
    let log = fx.log("a")?;
    assert!(log.contains("was stopped by a reboot"), "{log}");
    // The entry as the rerun held it.
    let rerun: Entry = serde_json::from_str(&fs::read_to_string(&seen)?)?;
    assert_eq!(rerun.recovered, MAX_RECOVERIES);
    Ok(())
}

#[test]
fn a_live_handed_off_holder_in_another_pid_namespace_is_not_dead() -> Result<()> {
    let fx = Fixture::new()?;
    let queue = fx.queue()?;
    // The entry's pid cannot be verified, as from inside another PID namespace; the
    // handed-off runner holds only its scoped `<id>.handoff-<pid>` lock, not `.run`.
    let entry = fx.dead_entry("held", EntryState::Testing, &fx.base, 0);
    let jobs_dir = fx.room.path().join("jobs");
    fs::create_dir_all(&jobs_dir)?;
    queue.append(&fx.room, &entry)?;
    assert!(!entry.holder_alive(fx.room.path()));
    let runner = jobs::hold_handoff_lock(&jobs_dir, "held", entry.pid)?;
    assert!(entry.holder_alive(fx.room.path()));
    // The runner dies: past the start grace the entry reads dead for recovery.
    drop(runner);
    let path = jobs::handoff_lock_path(&jobs_dir, "held", entry.pid);
    jobs::wait_until_unlocked(&path)?;
    fs::OpenOptions::new()
        .write(true)
        .open(&path)?
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(60))?;
    assert!(!entry.holder_alive(fx.room.path()));
    Ok(())
}

#[cfg(unix)]
#[test]
fn only_a_corrupt_or_abandoned_unreadable_entry_is_removed() -> Result<()> {
    let fx = Fixture::new()?;
    let queue = fx.queue()?;
    let mut entry = fx.dead_entry("a", EntryState::Queued, &fx.base, 0);
    let path = queue.append(&fx.room, &entry)?;
    let keeps = || -> Result<bool> {
        let error = read_entry(&path).err().context("the entry was read")?;
        Ok(keep_unreadable(&path, &error))
    };

    fs::write(&path, "{")?;
    assert!(!keeps()?, "corrupt JSON");

    let newer = |entry: &Entry| -> Result<()> {
        let mut record = serde_json::to_value(entry)?;
        record["state"] = json!("a_newer_state");
        Ok(fs::write(&path, serde_json::to_vec(&record)?)?)
    };
    newer(&entry)?;
    assert!(!keeps()?, "a newer state with a dead holder");

    entry.pid = process::id();
    entry.birth = jobs::process_birth(entry.pid);
    newer(&entry)?;
    assert!(keeps()?, "a newer state with a live holder");

    // A link to itself fails to read with an I/O error.
    fs::remove_file(&path)?;
    std::os::unix::fs::symlink(&path, &path)?;
    assert!(keeps()?, "an I/O error");
    Ok(())
}

/// A job whose merging process died while testing: its record still says `merging`, its
/// checkout is kept and its entry waits in the queue.
fn interrupted_merge(fx: &Fixture) -> Result<()> {
    let pending = fx.pending(INTERRUPTED, "feature", "job work\n")?;
    let entry = fx.dead_entry(INTERRUPTED, EntryState::Testing, &pending.head, 0);
    fx.queue()?.append(&fx.room, &entry)?;
    let jobs = fx.room.path().join("jobs");
    fs::create_dir_all(&jobs)?;
    fs::write(
        jobs.join(format!("{INTERRUPTED}.json")),
        serde_json::to_vec(&json!({
            "id": INTERRUPTED, "status": "merging", "agent": "codex", "task": "Add feature",
            "started": Utc::now(), "pid": entry.pid, "birth": entry.birth,
        }))?,
    )?;
    Ok(())
}

/// What `roomia merge retry` does once it has claimed the job.
fn finish_retry(fx: &Fixture, jobs: &Jobs, pending: PendingMerge) -> Result<MergeOutcome> {
    let outcome = fx.process(INTERRUPTED, pending);
    jobs.finish_merge(INTERRUPTED, outcome.state.landed(), outcome.reason.clone())?;
    Ok(outcome)
}

/// Starts the retry while another process, merging job `b`, already tests the dead entry.
/// Every test run waits until the retry is queued too, adds a line to the returned file and
/// then runs `check`.
fn retry_during_recovery(fx: &Fixture, check: &str) -> Result<(MergeOutcome, String, PathBuf)> {
    let (go, runs) = (fx.dir.join("go"), fx.dir.join("runs"));
    // The loop also ends once a failed test has removed its directory.
    fx.config(&format!(
        "[merge]\nsandbox_tests = false\nretry_failed_test = false\n[tests]\n\
             command = 'while [ -d {dir} ] && [ ! -e {go} ]; do sleep 0.05; done; \
             echo run >> {runs}; {check}'\n",
        dir = fx.dir.display(),
        go = go.display(),
        runs = runs.display(),
    ))?;
    interrupted_merge(fx)?;
    let b = fx.pending("b", "b", "b\n")?;
    let queue = fx.queue()?;
    let child = fork_merge(fx, "b", b)?;
    wait_while_alive(child, "the recovery to test the dead entry", || {
        entry_of(&queue, INTERRUPTED)
            .is_some_and(|entry| entry.recovered == 1 && entry.state == EntryState::Testing)
    })?;

    let jobs = Jobs::new(&fx.room);
    let (_, pending) = jobs.begin_merge_retry(&fx.room, INTERRUPTED)?;
    let head = pending.head.clone();
    // Another thread has another state root, so give it the paths it needs.
    let dir = queue.dir.clone();
    let release = thread::spawn(move || -> Result<()> {
        let suffix = format!("-{INTERRUPTED}.json");
        let queued = wait_within(CHILD_LIMIT, "the entry of the retry", || {
            fs::read_dir(&dir).is_ok_and(|items| {
                items
                    .flatten()
                    .filter(|item| item.file_name().to_string_lossy().ends_with(&suffix))
                    .count()
                    == 2
            })
        });
        // Release the test runs even after a timeout, so no run waits for a file that
        // never comes. The error still fails the test.
        fs::write(&go, "")?;
        queued
    });
    let outcome = finish_retry(fx, &jobs, pending)?;
    release.join().expect("release thread")?;
    assert_eq!(exit_code(child)?, 0, "job b lands");
    Ok((outcome, head, runs))
}

#[test]
fn a_retry_before_the_recovery_replaces_the_dead_entry() -> Result<()> {
    let fx = Fixture::new()?;
    let runs = fx.dir.join("runs");
    fx.config(&format!(
        "[merge]\nsandbox_tests = false\n[tests]\ncommand = 'echo run >> {}'\n",
        runs.display()
    ))?;
    interrupted_merge(&fx)?;

    let jobs = Jobs::new(&fx.room);
    let (_, pending) = jobs.begin_merge_retry(&fx.room, INTERRUPTED)?;
    let head = pending.head.clone();
    let outcome = finish_retry(&fx, &jobs, pending)?;

    assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
    assert_eq!(fs::read_to_string(&runs)?, "run\n", "tested once");
    let log = fx.log(INTERRUPTED)?;
    assert!(log.contains("dropped the dead entry"), "{log}");
    assert_landed_and_done(&fx, &jobs, &head)
}

#[test]
fn a_retry_behind_a_recovery_that_lands_does_not_test_again() -> Result<()> {
    let fx = Fixture::new()?;
    let (outcome, head, runs) = retry_during_recovery(&fx, "true")?;

    assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
    assert!(outcome.recovered, "{outcome:?}");
    // One run for the interrupted job and one for job b.
    assert_eq!(fs::read_to_string(&runs)?, "run\nrun\n");
    assert_landed_and_done(&fx, &Jobs::new(&fx.room), &head)
}

#[test]
fn a_retry_behind_a_recovery_that_fails_lands_and_ends_done() -> Result<()> {
    let fx = Fixture::new()?;
    let failed = fx.dir.join("failed");
    let check = format!("[ -e {0} ] || {{ touch {0}; exit 1; }}", failed.display());
    let (outcome, head, runs) = retry_during_recovery(&fx, &check)?;

    assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
    assert!(!outcome.recovered, "{outcome:?}");
    // The failed recovery, job b, and the retry's own run: nothing lands untested.
    assert_eq!(fs::read_to_string(&runs)?, "run\nrun\nrun\n");
    let log = fx.log(INTERRUPTED)?;
    assert!(log.contains("the recovery did not land"), "{log}");
    assert_landed_and_done(&fx, &Jobs::new(&fx.room), &head)
}

#[test]
fn a_job_landed_before_its_retry_is_queued_is_not_blocked() -> Result<()> {
    let fx = Fixture::new()?;
    interrupted_merge(&fx)?;
    let jobs = Jobs::new(&fx.room);
    let (_, pending) = jobs.begin_merge_retry(&fx.room, INTERRUPTED)?;
    let head = pending.head.clone();

    // What another process's recovery leaves behind once it has landed the job.
    let candidate = pending.worktree.candidate(&fx.base)?;
    pending.worktree.land(&fx.room, &candidate)?;
    assert_eq!(pending.worktree.cleanup(), None);
    let mut landed = MergeOutcome::new(MergeState::Accepted, "tests passed; landed");
    landed.recovered = true;
    jobs.record_merge(INTERRUPTED, landed.to_value())?;
    let queue = fx.queue()?;
    for path in queue.entries()? {
        queue.remove(&path)?;
    }

    // The review check reads the checkout before the retry has an entry.
    fx.config("[merge]\nreview = 'leader'\n")?;
    let outcome = finish_retry(&fx, &jobs, pending)?;
    assert_eq!(outcome, landed);
    assert!(fx.landed(&head)?);
    let job = jobs.status(Some(&format!("id {INTERRUPTED}")))?;
    assert_eq!(job["status"], "done", "{job}");
    assert_eq!(job["merge"]["state"], "accepted", "{job}");
    Ok(())
}

/// The interrupted job as its record shows it; reading it notices the dead process.
fn interrupted_job(jobs: &Jobs) -> Result<Value> {
    jobs.status(Some(&format!("id {INTERRUPTED}")))
}

/// Merges job `b` behind the dead entry of a job the leader settled (#343): only `b` is
/// tested and lands, and the settled job keeps its record and its checkout.
fn assert_recovery_drops_the_job(fx: &Fixture, jobs: &Jobs, runs: &Path) -> Result<()> {
    let queue = fx.queue()?;
    let head = entry_of(&queue, INTERRUPTED).expect("the dead entry").head;
    let before = interrupted_job(jobs)?;
    let b = fx.pending("b", "b", "b\n")?;
    let b_head = b.head.clone();

    let second = fx.process("b", b);

    assert_eq!(second.state, MergeState::Accepted, "{second:?}");
    assert!(fx.landed(&b_head)?);
    assert!(!fx.landed(&head)?, "the settled job landed");
    assert_eq!(fs::read_to_string(runs)?, "run\n", "only job b is tested");
    assert!(queue.entries()?.is_empty());
    let after = interrupted_job(jobs)?;
    assert_eq!(after["status"], before["status"], "{after}");
    assert_eq!(after["merge"], before["merge"], "{after}");
    assert!(Worktree::load(&fx.room, INTERRUPTED).is_ok());
    let log = fx.log(INTERRUPTED)?;
    assert!(log.contains("already closed or dismissed"), "{log}");
    Ok(())
}

#[test]
fn recovery_drops_the_entry_of_a_settled_job() -> Result<()> {
    enum Settled {
        /// Closed with the entry in this state.
        Closed(EntryState),
        FixedByHand,
        Dismissed,
    }
    for settled in [
        Settled::Closed(EntryState::Queued),
        Settled::Closed(EntryState::Testing),
        Settled::Closed(EntryState::Resolving),
        // The runner died before it moved the branch, so the close still counts.
        Settled::Closed(EntryState::Landing),
        Settled::FixedByHand,
        Settled::Dismissed,
    ] {
        let fx = Fixture::new()?;
        let landing = match settled {
            Settled::FixedByHand => Some(hand_merged_job(&fx)?),
            _ => None,
        };
        let runs = count_runs(&fx)?;
        interrupted_merge(&fx)?;
        let jobs = Jobs::new(&fx.room);

        match settled {
            Settled::Closed(state) => {
                let path = fx.queue()?.entries()?.remove(0);
                let mut entry = read_entry(&path)?.expect("the dead entry");
                entry.state = state;
                write_entry(&path, &entry)?;
                assert_eq!(interrupted_job(&jobs)?["status"], "blocked");
                jobs.close_merge(&fx.room, INTERRUPTED, "not wanted", false)?;
            }
            Settled::FixedByHand => {
                assert_eq!(interrupted_job(&jobs)?["status"], "blocked");
                let landing = landing.context("the hand merge")?;
                jobs.acknowledge_hand_fix(&landing, "fixed by hand", Some(INTERRUPTED))?;
            }
            Settled::Dismissed => {
                jobs.dismiss(&format!("id {INTERRUPTED}"))?;
            }
        }

        assert_recovery_drops_the_job(&fx, &jobs, &runs)?;
        let job = interrupted_job(&jobs)?;
        match settled {
            Settled::Closed(_) => {
                assert_eq!(job["status"], "done", "{job}");
                assert_eq!(job["merge"]["reason"], "not wanted", "{job}");
            }
            Settled::FixedByHand => assert_eq!(job["status"], "done"),
            Settled::Dismissed => {}
        }
    }
    Ok(())
}

/// Freeing the chair tile leaves the result for the leader, so the job is still recovered.
#[test]
fn a_blocked_job_with_only_its_chair_freed_is_still_recovered() -> Result<()> {
    let fx = Fixture::new()?;
    let runs = count_runs(&fx)?;
    interrupted_merge(&fx)?;
    let head = entry_of(&fx.queue()?, INTERRUPTED)
        .expect("the dead entry")
        .head;
    let jobs = Jobs::new(&fx.room);
    jobs.dismiss_as(&format!("id {INTERRUPTED}"), jobs::Dismissal::Chair)?;
    assert_eq!(interrupted_job(&jobs)?["status"], "blocked");

    let b = fx.pending("b", "b", "b\n")?;
    let second = fx.process("b", b);

    assert_eq!(second.state, MergeState::Accepted, "{second:?}");
    assert_eq!(fs::read_to_string(&runs)?, "run\nrun\n");
    assert_landed_and_done(&fx, &jobs, &head)
}

/// The leader closes the job while another process, merging job `b`, already tests it.
#[test]
fn closing_a_job_during_its_recovery_stops_the_landing() -> Result<()> {
    let fx = Fixture::new()?;
    let go = fx.dir.join("go");
    // The loop also ends once a failed test has removed its directory.
    fx.config(&format!(
        "[merge]\nsandbox_tests = false\nretry_failed_test = false\n[tests]\n\
             command = 'while [ -d {} ] && [ ! -e {} ]; do sleep 0.05; done'\n",
        fx.dir.display(),
        go.display(),
    ))?;
    interrupted_merge(&fx)?;
    let b = fx.pending("b", "b", "b\n")?;
    let b_head = b.head.clone();
    let queue = fx.queue()?;
    let child = fork_merge(&fx, "b", b)?;
    wait_while_alive(child, "the recovery to test the dead entry", || {
        entry_of(&queue, INTERRUPTED)
            .is_some_and(|entry| entry.recovered == 1 && entry.state == EntryState::Testing)
    })?;
    let head = entry_of(&queue, INTERRUPTED)
        .expect("the adopted entry")
        .head;

    let jobs = Jobs::new(&fx.room);
    assert_eq!(interrupted_job(&jobs)?["status"], "blocked");
    jobs.close_merge(&fx.room, INTERRUPTED, "not wanted", false)?;
    wait_while_alive(child, "the recovery to drop the entry", || {
        entry_of(&queue, INTERRUPTED).is_none()
    })?;
    fs::write(&go, "")?;

    assert_eq!(exit_code(child)?, 0, "job b lands");
    assert!(fx.landed(&b_head)?);
    assert!(!fx.landed(&head)?, "the closed job landed");
    let job = interrupted_job(&jobs)?;
    assert_eq!(job["status"], "done", "{job}");
    assert_eq!(job["merge"]["reason"], "not wanted", "{job}");
    Ok(())
}

#[test]
fn a_refresh_after_a_recovery_landed_waits_for_the_queue_record() -> Result<()> {
    let fx = Fixture::new()?;
    interrupted_merge(&fx)?;
    let jobs = Jobs::new(&fx.room);
    let pending = PendingMerge::load(&fx.room, INTERRUPTED)?;
    jobs.record_merge(
        INTERRUPTED,
        json!({"state": "blocked", "head": pending.head}),
    )?;
    assert_eq!(interrupted_job(&jobs)?["status"], "blocked");

    let path = fx.queue()?.entries()?.remove(0);
    let mut entry = read_entry(&path)?.expect("the dead entry");
    let candidate = pending.worktree.candidate(&fx.base)?;
    entry.recovered = 1;
    entry.source = Some(pending.worktree.merge_source());
    entry.mark(&path, EntryState::Landing, Some(&candidate), Some(&fx.base))?;
    pending.worktree.land(&fx.room, &candidate)?;

    assert!(snapshot(&fx.room)?.landed_outside.is_empty());
    assert_eq!(interrupted_job(&jobs)?["status"], "blocked");
    recover_first(&fx)?;
    let job = interrupted_job(&jobs)?;
    assert_eq!(job["status"], "done", "{job}");
    assert_eq!(job["merge"]["state"], "accepted", "{job}");
    assert_eq!(job["merge"]["recovered"], true);
    assert_eq!(job["merge"]["to"], fx.head()?);
    Ok(())
}

/// A close must not succeed while a runner lands the job, nor once a dead one has moved
/// the branch: the recovery's record would replace the close reason.
#[test]
fn closing_a_job_the_queue_is_landing_is_refused() -> Result<()> {
    let fx = Fixture::new()?;
    count_runs(&fx)?;
    interrupted_merge(&fx)?;
    let queue = fx.queue()?;
    let path = queue.entries()?.remove(0);
    let mut entry = read_entry(&path)?.expect("the dead entry");
    let dead = (entry.pid, entry.birth);
    let pending = PendingMerge::load(&fx.room, INTERRUPTED)?;
    let candidate = pending.worktree.candidate(&fx.base)?;
    entry.state = EntryState::Landing;
    entry.candidate = Some(candidate.clone());
    // A live runner that has not moved the branch yet.
    (entry.pid, entry.birth) = (process::id(), jobs::process_birth(process::id()));
    write_entry(&path, &entry)?;
    let jobs = Jobs::new(&fx.room);
    let before = interrupted_job(&jobs)?;
    assert_eq!(before["status"], "blocked", "{before}");
    let close = || jobs.close_merge(&fx.room, INTERRUPTED, "not wanted", false);

    assert!(close().is_err());

    // It dies after moving the branch and before recording that.
    pending.worktree.land(&fx.room, &candidate)?;
    (entry.pid, entry.birth) = dead;
    write_entry(&path, &entry)?;

    assert!(close().is_err());
    assert_eq!(interrupted_job(&jobs)?["merge"], before["merge"]);

    let second = fx.process("b", fx.pending("b", "b", "b\n")?);

    assert_eq!(second.state, MergeState::Accepted, "{second:?}");
    assert_landed_and_done(&fx, &jobs, &pending.head)
}

/// A recovery ahead of `merge retry` can resolve a conflict in the checkout after the retry
/// sealed it, which moves the head before the retry has the turn.
#[test]
fn a_retry_records_the_head_it_merges_when_the_checkout_moved() -> Result<()> {
    let fx = Fixture::new()?;
    count_runs(&fx)?;
    interrupted_merge(&fx)?;
    let jobs = Jobs::new(&fx.room);
    let (_, pending) = jobs.begin_merge_retry(&fx.room, INTERRUPTED)?;
    let moved = commit(&pending.worktree.path, "feature", "resolved work\n")?;

    let outcome = finish_retry(&fx, &jobs, pending)?;

    assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
    assert_eq!(outcome.head.as_deref(), Some(moved.as_str()), "{outcome:?}");
    assert_landed_and_done(&fx, &jobs, &moved)
}

#[test]
fn a_holder_killed_after_landing_unverified_keeps_that_status() -> Result<()> {
    let fx = Fixture::new()?;
    let a = fx.pending("a", "a", "a\n")?;
    let b = fx.pending("b", "b", "b\n")?;
    let b_head = b.head.clone();
    // The dead process got as far as the fast-forward.
    let candidate = a.worktree.candidate(&fx.base)?;
    a.worktree.land(&fx.room, &candidate)?;
    let mut entry = fx.dead_entry("a", EntryState::Landing, &a.head, 0);
    entry.candidate = Some(candidate);
    entry.tested_parent = Some(fx.base.clone());
    entry.unverified = Some("no test command is configured".into());
    let queue = fx.queue()?;
    queue.append(&fx.room, &entry)?;

    let second = fx.process("b", b);
    assert_eq!(second.state, MergeState::AcceptedUnverified, "{second:?}");
    assert!(fx.landed(&a.head)? && fx.landed(&b_head)?);
    let log = fx.log("a")?;
    assert!(
        log.contains("recovered outcome: accepted_unverified"),
        "{log}"
    );
    assert!(
        log.contains("Landed before the queue process died. no test command is configured"),
        "{log}"
    );
    assert!(Worktree::load(&fx.room, "a").is_err(), "recovery cleans up");
    assert!(queue.entries()?.is_empty());
    Ok(())
}

/// Recovers the first entry, whose process is dead, as the next turn holder does.
fn recover_first(fx: &Fixture) -> Result<()> {
    let queue = fx.queue()?;
    let path = queue.entries()?.remove(0);
    let entry = read_entry(&path)?.context("the entry is gone")?;
    let turn = queue.try_turn()?.context("the turn is taken")?;
    recover(&queue, &turn, &path, entry, fx.room.path())
}

/// Somebody saved a room.toml with a syntax error, or the job record is damaged. The job keeps its
/// place until its outcome can be recorded.
#[test]
fn a_dead_entry_stays_while_its_outcome_cannot_be_recorded() -> Result<()> {
    for broken in ["room.toml", "record"] {
        let fx = Fixture::new()?;
        let runs = count_runs(&fx)?;
        interrupted_merge(&fx)?;
        let jobs = Jobs::new(&fx.room);
        let file = match broken {
            "record" => jobs.path(INTERRUPTED, "json")?,
            name => fx.room.path().join(name),
        };
        let good = fs::read(&file)?;
        let before = entry_of(&fx.queue()?, INTERRUPTED).context("the dead entry")?;
        fs::write(&file, "[merge")?;

        recover_first(&fx)?;

        let kept = entry_of(&fx.queue()?, INTERRUPTED).context("the entry is gone")?;
        assert_eq!((kept.pid, kept.birth), (before.pid, before.birth));
        assert_eq!(kept.recovered, before.recovered, "{broken}");
        assert!(!runs.exists(), "{broken}: nothing was tested");
        assert_eq!(fx.head()?, fx.base, "{broken}");
        let log = fx.log(INTERRUPTED)?;
        let why = if broken == "record" {
            "the recovery failed"
        } else {
            "could not parse room.toml"
        };
        assert!(log.contains(why), "{log}");

        fs::write(&file, good)?;
        recover_first(&fx)?;
        assert_landed_and_done(&fx, &jobs, &kept.head)?;
    }
    Ok(())
}

#[test]
fn a_dead_entry_goes_when_its_room_is_gone() -> Result<()> {
    let fx = Fixture::new()?;
    interrupted_merge(&fx)?;
    let queue = fx.queue()?;
    let path = queue.entries()?.remove(0);
    let entry = read_entry(&path)?.context("the entry is gone")?;
    let turn = queue.try_turn()?.context("the turn is taken")?;

    recover(&queue, &turn, &path, entry, &fx.dir.join("gone"))?;

    assert!(queue.entries()?.is_empty());
    assert!(!fx.dir.join("gone").exists());
    Ok(())
}

/// The room moved to another workspace, whose queue is another one.
#[test]
fn an_error_of_a_recovery_blocks_the_dead_job_and_not_the_waiting_one() -> Result<()> {
    let fx = Fixture::new()?;
    interrupted_merge(&fx)?;
    let other = fx.dir.join("other");
    fs::create_dir(&other)?;
    git(&other, &["init", "-q", "-b", "main"])?;
    fx.config(&format!("[workspace]\npath = {other:?}\n"))?;

    recover_first(&fx)?;

    let jobs = Jobs::new(&fx.room);
    let merge = jobs.merge_value(INTERRUPTED).context("no outcome")?;
    assert_eq!(merge["state"], "blocked", "{merge}");
    assert_eq!(merge["recovered"], true, "{merge}");
    let reason = merge["reason"].as_str().unwrap_or_default();
    assert!(reason.contains("its recovery failed"), "{reason}");
    assert!(fx.queue()?.entries()?.is_empty());
    assert_eq!(fx.head()?, fx.base);
    Ok(())
}

/// Lands `pending` and leaves its entry as a process does that died before it recorded that.
fn die_after_landing(fx: &Fixture, id: &str, pending: &PendingMerge) -> Result<()> {
    let candidate = pending.worktree.candidate(&fx.head()?)?;
    pending.worktree.land(&fx.room, &candidate)?;
    let mut entry = fx.dead_entry(id, EntryState::Landing, &pending.head, 0);
    entry.candidate = Some(candidate);
    entry.source = Some(pending.worktree.merge_source());
    fx.queue()?.append(&fx.room, &entry)?;
    Ok(())
}

/// The cancel has the jobs lock first and saves the record while the landing, which already
/// looked for a cancel once, waits for that lock.
#[test]
fn a_cancel_saved_just_before_the_branch_moves_stops_the_landing() -> Result<()> {
    let fx = Fixture::new()?;
    let pending = fx.pending("a", "a", "a\n")?;
    let candidate = pending.worktree.candidate(&fx.base)?;
    let record = Jobs::new(&fx.room).path("a", "json")?;
    let (locked, ready) = std::sync::mpsc::channel();

    let landed = thread::scope(|scope| -> Result<_> {
        let cancel = scope.spawn(|| {
            Jobs::new(&fx.room).locked(|| {
                locked.send(())?;
                thread::sleep(Duration::from_millis(500));
                let job = json!({"id": "a", "status": "failed", "error": "cancelled"});
                Ok(fs::write(&record, serde_json::to_vec(&job)?)?)
            })
        });
        ready.recv_timeout(Duration::from_secs(60))?;
        let landed = pending.worktree.land(&fx.room, &candidate);
        cancel.join().expect("cancel thread")?;
        Ok(landed)
    })?;

    assert!(matches!(landed, Err(LandError::Cancelled)), "{landed:?}");
    assert_eq!(fx.head()?, fx.base);
    Ok(())
}

/// Kills a process that has the turn while its Git command, which stands for a slow
/// `git merge`, runs on. That command ends once the returned file exists.
#[cfg(unix)]
fn kill_owner_during_git(fx: &Fixture, queue: &Queue) -> Result<PathBuf> {
    let (started, go) = (fx.dir.join("started"), fx.dir.join("go"));
    // The loop also ends once a failed test has removed its directory.
    let alias = format!(
        "alias.slow=!touch {}; while [ -d {} ] && [ ! -e {} ]; do sleep 0.05; done",
        started.display(),
        fx.dir.display(),
        go.display()
    );
    // SAFETY: the child never returns into the test harness; it leaves with `_exit`.
    let owner = match unsafe { fork() }? {
        ForkResult::Child => {
            bound_forked_child();
            let hold = || -> Result<()> {
                let turn = queue.try_turn()?.context("the turn is taken")?;
                let args = ["-c", alias.as_str(), "slow"];
                workspace::worktree_git_holding(&fx.project, args, Some(&turn.lock.0))?;
                Ok(())
            };
            let code = std::panic::catch_unwind(std::panic::AssertUnwindSafe(hold))
                .map_or(99, |held| i32::from(held.is_err()));
            unsafe { nix::libc::_exit(code) }
        }
        ForkResult::Parent { child } => child,
    };
    wait_until("the owner's Git", || started.exists())?;
    kill(owner, Signal::SIGKILL)?;
    assert!(matches!(waitpid(owner, None)?, WaitStatus::Signaled(..)));
    Ok(go)
}

/// Without this the next turn holder could put the job back in the queue, and the Git command
/// of the dead one would land it after that.
#[test]
fn the_turn_stays_locked_until_the_git_of_a_killed_owner_exits() -> Result<()> {
    let fx = Fixture::new()?;
    let queue = fx.queue()?;
    let go = kill_owner_during_git(&fx, &queue)?;

    assert!(queue.try_turn()?.is_none(), "Git still runs");

    fs::write(&go, "")?;
    wait_until("the turn", || {
        queue.try_turn().is_ok_and(|turn| turn.is_some())
    })
}

/// The jobs lock went free with the owner, so only the turn says that the branch may still
/// move.
#[test]
fn a_job_the_git_of_a_killed_owner_lands_cannot_be_cancelled_or_closed() -> Result<()> {
    let fx = Fixture::new()?;
    interrupted_merge(&fx)?;
    let queue = fx.queue()?;
    let path = queue.entries()?.remove(0);
    let mut entry = read_entry(&path)?.expect("the dead entry");
    let pending = PendingMerge::load(&fx.room, INTERRUPTED)?;
    entry.state = EntryState::Landing;
    entry.candidate = Some(pending.worktree.candidate(&fx.base)?);
    write_entry(&path, &entry)?;
    let jobs = Jobs::new(&fx.room);
    let record = jobs.path(INTERRUPTED, "json")?;
    let dead = fs::read(&record)?;
    let id = format!("id {INTERRUPTED}");
    let go = kill_owner_during_git(&fx, &queue)?;

    // A batch partner: its own process lives, only the owner of the batch died.
    let mut partner: Value = serde_json::from_slice(&dead)?;
    partner["pid"] = json!(process::id());
    partner["birth"] = json!(jobs::process_birth(process::id()));
    fs::write(&record, serde_json::to_vec(&partner)?)?;
    let error = jobs.cancel(&id).unwrap_err().to_string();
    assert!(error.contains("is landing job"), "{error}");
    assert_eq!(interrupted_job(&jobs)?["status"], "merging");

    // The job whose own process had the turn.
    fs::write(&record, &dead)?;
    assert_eq!(interrupted_job(&jobs)?["status"], "blocked");
    let close = || jobs.close_merge(&fx.room, INTERRUPTED, "not wanted", false);
    assert!(close().is_err());
    assert!(jobs.dismiss(&id).is_err());

    // Git ends without moving the branch, so nothing lands the job any more.
    fs::write(&go, "")?;
    wait_until("the turn", || {
        queue.try_turn().is_ok_and(|turn| turn.is_some())
    })?;
    assert!(close()?.is_some());
    Ok(())
}

/// The commit was made after the job was queued, and the checkout cannot be read when the job
/// gets the turn, but can when the candidate is built.
#[test]
fn a_checkout_that_cannot_be_read_does_not_count_as_unchanged() -> Result<()> {
    let fx = Fixture::new()?;
    fx.config("[merge]\nreview = 'leader'\n")?;
    interrupted_merge(&fx)?;
    let checkout = Worktree::load(&fx.room, INTERRUPTED)?.path;
    commit(&checkout, "undeclared", "more\n")?;
    let mut pending = PendingMerge::load(&fx.room, INTERRUPTED)?;
    let jobs = Jobs::new(&fx.room);
    let queue = fx.queue()?;
    let path = queue.entries()?.remove(0);
    let entry = read_entry(&path)?.context("the entry is gone")?;
    let queued = entry.head.clone();
    let turn = queue.try_turn()?.context("the turn is taken")?;
    let log = MergeLog::new(&fx.room, INTERRUPTED);
    let cancel = Cancel {
        room: fx.room.path(),
        id: INTERRUPTED,
        own: false,
    };
    let mut step = Step {
        room: &fx.room,
        pending: &mut pending,
        log: &log,
        cancel: &cancel,
        turn: &turn,
        path: &path,
        entry,
        partners: Vec::new(),
        resolve: &adapter::resolve_merge_conflict,
    };

    fs::write(checkout.join("seed"), "half written\n")?;
    assert!(step.adopt_head(&jobs, &[], false).is_err());
    assert_eq!(step.entry.head, queued);

    fs::write(checkout.join("seed"), "seed\n")?;
    let review = step.adopt_head(&jobs, &[], false)?.context("no review")?;
    assert_eq!(review.state, MergeState::WaitingForReview);
    Ok(())
}

/// The process died after the resolution and before the review rule read it. The resolution
/// puts an undeclared file back as it was when the job started, which undoes the room's change.
#[test]
fn a_resolution_found_after_a_crash_is_compared_with_the_room_it_was_made_on() -> Result<()> {
    for retried in [false, true] {
        let fx = Fixture::new()?;
        fx.config("[merge]\nreview = 'leader'\nsandbox_tests = false\n")?;
        interrupted_merge(&fx)?;
        let jobs = Jobs::new(&fx.room);
        let record = jobs.path(INTERRUPTED, "json")?;
        let mut job: Value = serde_json::from_slice(&fs::read(&record)?)?;
        job["paths"] = json!(["feature"]);
        job["role"] = json!("junior");
        fs::write(&record, serde_json::to_vec(&job)?)?;
        commit(&fx.project, "feature", "room work\n")?;
        let parent = commit(&fx.project, "seed", "leader change\n")?;

        let mut worktree = Worktree::load(&fx.room, INTERRUPTED)?;
        worktree.note_resolution(&parent)?;
        let head = worktree.sealed_head()?;
        let dir = &worktree.path;
        fs::write(dir.join("feature"), "both\n")?;
        git(dir, &["add", "feature"])?;
        let tree = git(dir, &["write-tree"])?;
        let args = [
            "commit-tree",
            &tree,
            "-p",
            &parent,
            "-p",
            &head,
            "-m",
            "resolved",
        ];
        let resolved = git(dir, &args)?;
        git(dir, &["update-ref", "HEAD", &resolved, &head])?;
        let path = fx.queue()?.entries()?.remove(0);
        let mut entry = read_entry(&path)?.context("the entry is gone")?;
        entry.state = EntryState::Queued;
        entry.head = resolved;
        entry.resolution = Some(vec!["feature".into()]);
        write_entry(&path, &entry)?;

        if retried {
            let (_, pending) = jobs.begin_merge_retry(&fx.room, INTERRUPTED)?;
            let outcome = fx.process(INTERRUPTED, pending);
            assert_eq!(outcome.state, MergeState::WaitingForReview, "{outcome:?}");
        } else {
            recover_first(&fx)?;
        }

        assert!(jobs.waiting_for_review(INTERRUPTED), "retried: {retried}");
        assert_eq!(fx.head()?, parent);
        // The leader sees the room's change go.
        let review = jobs.review_diff(&fx.room, &format!("id {INTERRUPTED}"))?;
        assert_eq!(review["base"], parent.as_str());
        let diff = review["diff"].as_str().unwrap_or_default();
        assert!(diff.contains("-leader change"), "{diff}");
    }
    Ok(())
}

/// The room branch goes back to the job's starting commit after a conflict was resolved on a
/// later one (#356): after failed tests, after an approval and failed tests, or while the tests
/// run. The resolution still holds the discarded room changes, in files the job declared.
#[test]
fn a_reset_branch_gets_discarded_room_changes_back_only_after_a_review() -> Result<()> {
    for (approved, during_tests) in [(false, false), (true, false), (false, true)] {
        let case = format!("approved: {approved}, during the tests: {during_tests}");
        let fx = Fixture::new()?;
        let config = |command: &str| {
            fx.config(&format!(
                "[merge]\nreview = 'leader'\non_conflict = 'same_agent'\n\
                     sandbox_tests = false\nretry_failed_test = false\n\
                     [tests]\ncommand = '{command}'\n"
            ))
        };
        let reset = format!(
            "git -C {} reset -q --hard {}",
            fx.project.display(),
            fx.base
        );
        config(if during_tests {
            reset.as_str()
        } else {
            "false"
        })?;
        let jobs = Jobs::new(&fx.room);
        let pending = fx.pending(INTERRUPTED, "feature", "job work\n")?;
        let checkout = pending.worktree.path.clone();
        // The resolution changes `seed` too, which needs a review when it is not declared.
        let paths = if approved {
            json!(["feature"])
        } else {
            json!(["feature", "seed"])
        };
        let record = jobs.path(INTERRUPTED, "json")?;
        fs::create_dir_all(record.parent().context("no jobs folder")?)?;
        fs::write(
            &record,
            serde_json::to_vec(&json!({
                "id": INTERRUPTED, "status": "merging", "agent": "codex",
                "task": "Add feature", "started": Utc::now(), "pid": process::id(),
                "birth": jobs::process_birth(process::id()), "role": "junior",
                "paths": paths,
            }))?,
        )?;
        commit(&fx.project, "feature", "room work\n")?;
        let parent = commit(&fx.project, "seed", "leader change\n")?;
        let id = format!("id {INTERRUPTED}");

        let mut outcome = process_with(&fx.room, &jobs, INTERRUPTED, pending, &|_, _, _, _| {
            fs::write(checkout.join("feature"), "both\n")?;
            fs::write(checkout.join("seed"), "leader change\nresolved\n")?;
            Ok(())
        });
        if approved {
            assert_eq!(outcome.state, MergeState::WaitingForReview, "{outcome:?}");
            let review = jobs.review_diff(&fx.room, &id)?;
            assert_eq!(review["base"], parent.as_str());
            let receipt = review["receipt"].as_str().context("no receipt")?;
            let (_, pending, _) = jobs.approve_review(&fx.room, &id, receipt, "Checked")?;
            outcome = fx.process(INTERRUPTED, pending);
        }
        if !during_tests {
            assert_eq!(outcome.tests[0].state, "failed", "{case}: {outcome:?}");
            assert_eq!(fx.head()?, parent, "{case}");
            jobs.finish_merge(INTERRUPTED, false, outcome.reason.clone())?;
            git(&fx.project, &["reset", "-q", "--hard", &fx.base])?;
            config("true")?;
            let (_, pending) = jobs.begin_merge_retry(&fx.room, INTERRUPTED)?;
            outcome = fx.process(INTERRUPTED, pending);
        }

        assert_eq!(
            outcome.state,
            MergeState::WaitingForReview,
            "{case}: {outcome:?}"
        );
        assert_eq!(fx.head()?, fx.base, "{case}");
        let why = jobs.review_reason_of(INTERRUPTED).unwrap_or_default();
        assert!(why.contains("discarded"), "{case}: {why}");
        // The leader sees the discarded change come back, and an approval of that lands.
        let review = jobs.review_diff(&fx.room, &id)?;
        assert_eq!(review["base"], fx.base.as_str(), "{case}");
        let diff = review["diff"].as_str().unwrap_or_default();
        assert!(diff.contains("+leader change"), "{case}: {diff}");
        config("true")?;
        let receipt = review["receipt"].as_str().context("no receipt")?;
        let landed = approve_review(&fx.room, &id, receipt, "Bring it back")?;
        assert_eq!(landed["merge"]["state"], "accepted", "{case}: {landed}");
        assert_eq!(
            fs::read_to_string(fx.project.join("seed"))?,
            "leader change\nresolved\n"
        );
    }
    Ok(())
}

#[test]
fn an_ignored_file_declared_only_as_an_edit_is_kept_when_the_code_lands() -> Result<()> {
    let fx = Fixture::new()?;
    commit(&fx.project, ".gitignore", "*.out\n")?;
    let pending = fx.pending("a", "feature", "job work\n")?;
    let record = Jobs::new(&fx.room).path("a", "json")?;
    fs::create_dir_all(record.parent().context("no jobs folder")?)?;
    fs::write(
        &record,
        serde_json::to_vec(&json!({
            "id": "a", "status": "merging", "agent": "codex", "task": "Add feature",
            "started": Utc::now(), "pid": process::id(),
            "birth": jobs::process_birth(process::id()),
            "access": {"edit": ["feature", "audit.out", "build/"]},
        }))?,
    )?;
    let checkout = pending.worktree.path.clone();
    fs::write(checkout.join("audit.out"), "report\n")?;
    fs::create_dir(checkout.join("build"))?;
    fs::write(checkout.join("build/cache.out"), "build output\n")?;

    let outcome = fx.process("a", pending);

    assert!(outcome.state.landed(), "{outcome:?}");
    assert_eq!(outcome.warning, None);
    let kept = fx.room.path().join("deliverables");
    assert_eq!(fs::read_to_string(kept.join("audit.out"))?, "report\n");
    assert!(!kept.join("build").exists());
    assert!(!checkout.exists());
    Ok(())
}

/// The process died after it queued the job, and the checkout has another commit since. The
/// job needed no review for the first one.
#[test]
fn a_commit_made_after_queueing_is_not_adopted_without_the_review_rule() -> Result<()> {
    for changed in [false, true] {
        let fx = Fixture::new()?;
        fx.config("[merge]\nreview = 'leader'\nsandbox_tests = false\n")?;
        interrupted_merge(&fx)?;
        let jobs = Jobs::new(&fx.room);
        let record = jobs.path(INTERRUPTED, "json")?;
        let mut job: Value = serde_json::from_slice(&fs::read(&record)?)?;
        job["paths"] = json!(["feature"]);
        job["role"] = json!("junior");
        fs::write(&record, serde_json::to_vec(&job)?)?;
        if changed {
            let checkout = Worktree::load(&fx.room, INTERRUPTED)?.path;
            commit(&checkout, "undeclared", "more\n")?;
        }

        recover_first(&fx)?;

        assert_eq!(jobs.waiting_for_review(INTERRUPTED), changed);
        assert_eq!(fx.head()? == fx.base, changed, "only the queued commit");
        assert_eq!(Worktree::load(&fx.room, INTERRUPTED).is_ok(), changed);
        assert!(fx.queue()?.entries()?.is_empty());
    }
    Ok(())
}

#[test]
fn an_ignored_report_beside_code_is_kept_when_the_code_lands() -> Result<()> {
    for recovered in [false, true] {
        let fx = Fixture::new()?;
        commit(&fx.project, ".gitignore", "/deliverables/\n")?;
        let pending = fx.pending("a", "feature", "job work\n")?;
        let (head, checkout) = (pending.head.clone(), pending.worktree.path.clone());
        fs::create_dir(checkout.join("deliverables"))?;
        fs::write(checkout.join("deliverables/audit.md"), "report\n")?;
        let copy = fx.room.path().join("deliverables/audit.md");

        if recovered {
            die_after_landing(&fx, "a", &pending)?;
            recover_first(&fx)?;
        } else {
            let outcome = fx.process("a", pending);
            assert!(outcome.state.landed(), "{outcome:?}");
            assert_eq!(outcome.warning, None);
            let reason = outcome.reason.unwrap_or_default();
            assert!(reason.contains(&copy.display().to_string()), "{reason}");
        }

        assert!(fx.landed(&head)?);
        assert_eq!(fs::read_to_string(&copy)?, "report\n");
        assert!(!checkout.exists(), "recovered: {recovered}");
    }
    Ok(())
}

#[test]
fn recovery_of_a_single_landing_keeps_a_newer_commit() -> Result<()> {
    let fx = Fixture::new()?;
    let pending = fx.pending("a", "a", "a\n")?;
    let checkout = pending.worktree.path.clone();
    die_after_landing(&fx, "a", &pending)?;
    let later = commit(&checkout, "later", "later\n")?;

    recover_first(&fx)?;

    assert!(fx.landed(&pending.head)?);
    assert_eq!(git(&checkout, &["rev-parse", "HEAD"])?, later);
    let log = fx.log("a")?;
    assert!(log.contains("recovered outcome: accepted"), "{log}");
    assert!(fx.queue()?.entries()?.is_empty());
    Ok(())
}
