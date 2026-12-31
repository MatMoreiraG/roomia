use super::*;
use crate::merge_queue::test_support::git;
use crate::merge_queue::test_support::*;

/// The jobs of the batch tests.
const BATCHED: [&str; 2] = ["r2abc", "r3abc"];
/// The same two and the jobs behind them.
const QUEUED: [&str; 5] = ["r2abc", "r3abc", "r4abc", "r5abc", "r6abc"];

/// Queued jobs whose processes died, and a merge commit that holds all of them.
struct Pair {
    ids: Vec<&'static str>,
    queue: Queue,
    entries: Vec<PathBuf>,
    heads: Vec<String>,
    candidate: String,
}

impl Pair {
    fn new(fx: &Fixture) -> Result<Self> {
        Self::of(fx, &BATCHED)
    }

    fn of(fx: &Fixture, ids: &[&'static str]) -> Result<Self> {
        let queue = fx.queue()?;
        let records = fx.room.path().join("jobs");
        fs::create_dir_all(&records)?;
        let mut candidate = fx.base.clone();
        let (mut entries, mut heads) = (Vec::new(), Vec::new());
        for &id in ids {
            let pending = fx.pending(id, id, "job work\n")?;
            let entry = fx.dead_entry(id, EntryState::Queued, &pending.head, 0);
            entries.push(queue.append(&fx.room, &entry)?);
            fs::write(
                records.join(format!("{id}.json")),
                serde_json::to_vec(&json!({
                    "id": id, "status": "merging", "agent": "codex", "task": "Add a file",
                    "started": Utc::now(), "pid": entry.pid, "birth": entry.birth,
                }))?,
            )?;
            candidate = pending
                .worktree
                .candidate(&candidate)?
                .commit()
                .context("the jobs do not merge")?
                .to_owned();
            heads.push(pending.head);
        }
        Ok(Self {
            ids: ids.to_vec(),
            queue,
            entries,
            heads,
            candidate,
        })
    }

    fn batch<'a>(&'a self, fx: &Fixture, turn: &'a Turn) -> Result<batch::Batch<'a>> {
        let members = self
            .entries
            .iter()
            .map(|path| {
                let entry = read_entry(path)?.context("the entry is gone")?;
                let pending = PendingMerge::load(&fx.room, &entry.id)?;
                batch::Member::new(path, &entry, &pending)
            })
            .collect::<Result<Vec<_>>>()?;
        batch::Batch::create(&fx.room, &self.queue, turn, &fx.base, members)
    }

    fn turn(&self) -> Result<Turn> {
        self.queue.try_turn()?.context("the turn is taken")
    }

    fn land(&self, fx: &Fixture) -> Result<()> {
        let args = ["merge", "-q", "--ff-only", self.candidate.as_str()];
        git(&fx.project, &args).map(|_| ())
    }

    /// Leaves the batch as an owner that died in `stage` does: the record stays and the turn
    /// is free. `landed` says whether the room branch had moved.
    fn stop_at(&self, fx: &Fixture, stage: batch::Stage, landed: bool) -> Result<()> {
        let turn = self.turn()?;
        let mut running = self.batch(fx, &turn)?;
        if stage != batch::Stage::Building {
            running.start_tests(&self.candidate)?;
        }
        if matches!(stage, batch::Stage::Landing | batch::Stage::Landed) {
            running.start_landing(None)?;
        }
        if landed {
            self.land(fx)?;
        }
        if stage == batch::Stage::Landed {
            running.landed()?;
        }
        Ok(())
    }

    fn recover(&self, fx: &Fixture) -> Result<()> {
        batch::recover(&self.queue, &self.turn()?, &fx.room).map(drop)
    }

    fn assert_back_in_the_queue(&self) -> Result<()> {
        assert!(!batch::path(&self.queue).exists());
        assert_eq!(self.queue.entries()?, self.entries);
        for path in &self.entries {
            let entry = read_entry(path)?.expect("the entry");
            assert_eq!(entry.state, EntryState::Queued);
            assert!(entry.candidate.is_none() && entry.tested_parent.is_none());
            assert!(entry.alone, "no batch may take it again");
        }
        Ok(())
    }

    fn assert_landed_and_done(&self, fx: &Fixture) -> Result<()> {
        let jobs = Jobs::new(&fx.room);
        for (id, head) in self.ids.iter().zip(&self.heads) {
            assert!(fx.landed(head)?, "{id}");
            let job = jobs.status(Some(&format!("id {id}")))?;
            assert_eq!(job["status"], "done", "{job}");
            assert_eq!(job["merge"]["state"], "accepted", "{job}");
            assert!(Worktree::load(&fx.room, id).is_err(), "{id}");
        }
        assert!(self.queue.entries()?.is_empty());
        assert!(!batch::path(&self.queue).exists());
        Ok(())
    }
}

#[test]
fn the_snapshot_shows_every_member_of_a_running_batch_as_testing() -> Result<()> {
    let fx = Fixture::new()?;
    let pair = Pair::of(&fx, &QUEUED[..3])?;
    // The first job's process is this one; the others' processes are gone.
    let mut owner = read_entry(&pair.entries[0])?.context("the entry")?;
    owner.pid = process::id();
    owner.birth = jobs::process_birth(owner.pid);
    owner.boot = jobs::current_boot();
    write_entry(&pair.entries[0], &owner)?;
    let shown = || -> Result<Vec<(QueuedState, bool)>> {
        let view = snapshot(&fx.room)?;
        Ok(view.entries.iter().map(|e| (e.state, e.batch)).collect())
    };
    let turn = pair.turn()?;
    let mut members = Vec::new();
    for path in &pair.entries[..2] {
        let entry = read_entry(path)?.context("the entry")?;
        let pending = PendingMerge::load(&fx.room, &entry.id)?;
        members.push(batch::Member::new(path, &entry, &pending)?);
    }
    let mut running = batch::Batch::create(&fx.room, &pair.queue, &turn, &fx.base, members)?;
    let candidate = pair.candidate.clone();
    running.start_tests(&candidate)?;
    let waiting = (QueuedState::Queued, false);
    let testing = (QueuedState::Testing, true);
    assert_eq!(shown()?, [testing, testing, waiting]);

    // Once the owner is gone, nothing is under test.
    owner = read_entry(&pair.entries[0])?.context("the entry")?;
    owner.pid = u32::MAX - 1;
    owner.birth = Some(1);
    write_entry(&pair.entries[0], &owner)?;
    assert_eq!(shown()?, [waiting, waiting, waiting]);
    Ok(())
}

#[test]
fn a_batch_that_did_not_land_goes_back_and_each_job_lands_alone() -> Result<()> {
    for stage in [
        batch::Stage::Building,
        batch::Stage::Testing,
        batch::Stage::Landing,
    ] {
        let fx = Fixture::new()?;
        let runs = count_runs(&fx)?;
        let pair = Pair::new(&fx)?;
        pair.stop_at(&fx, stage, false)?;

        pair.recover(&fx)?;

        assert_eq!(fx.head()?, fx.base, "{stage:?}");
        pair.assert_back_in_the_queue()?;
        let log = fx.log(BATCHED[1])?;
        assert!(log.contains("back in the queue"), "{log}");

        let child = fork_merge(&fx, "c", fx.pending("c", "c", "c\n")?)?;
        assert_eq!(exit_code(child)?, 0, "job c lands");
        assert_eq!(fs::read_to_string(&runs)?, "run\nrun\nrun\n", "{stage:?}");
        pair.assert_landed_and_done(&fx)?;
    }
    Ok(())
}

/// #413: the block of an earlier run stays on the record of a job that was queued again, and
/// must not turn the queue's landing into a hand landing.
#[test]
fn a_refresh_after_a_batch_landed_leaves_interrupted_members_for_recovery() -> Result<()> {
    for stage in [batch::Stage::Landing, batch::Stage::Landed] {
        let fx = Fixture::new()?;
        let pair = Pair::new(&fx)?;
        let jobs = Jobs::new(&fx.room);
        for (id, head) in BATCHED.iter().zip(&pair.heads) {
            let reason = "the merge queue process died again while handling this job; not retried";
            jobs.record_merge(
                id,
                json!({"state": "blocked", "reason": reason, "head": head}),
            )?;
            assert_eq!(jobs.status(Some(id))?["status"], "blocked");
        }
        pair.stop_at(&fx, stage, true)?;
        assert!(snapshot(&fx.room)?.landed_outside.is_empty(), "{stage:?}");
        for id in BATCHED {
            assert_eq!(jobs.status(Some(id))?["status"], "blocked", "{stage:?}");
        }
        pair.recover(&fx)?;
        pair.assert_landed_and_done(&fx)?;
        assert!(snapshot(&fx.room)?.landed_outside.is_empty(), "{stage:?}");
    }
    Ok(())
}

#[test]
fn a_landed_batch_is_recorded_once_and_never_lands_again() -> Result<()> {
    for stage in [batch::Stage::Landing, batch::Stage::Landed] {
        let fx = Fixture::new()?;
        let runs = count_runs(&fx)?;
        let pair = Pair::new(&fx)?;
        pair.stop_at(&fx, stage, true)?;

        pair.recover(&fx)?;

        pair.assert_landed_and_done(&fx)?;
        assert_eq!(fx.head()?, pair.candidate, "{stage:?}");
        assert!(!runs.exists(), "recovery runs no tests");
        let jobs = Jobs::new(&fx.room);
        for id in BATCHED {
            let merge = jobs.merge_value(id).expect("the merge outcome");
            assert_eq!(merge["recovered"], true, "{merge}");
            assert_eq!(merge["from"], fx.base.as_str(), "{merge}");
            assert_eq!(merge["to"], pair.candidate.as_str(), "{merge}");
            assert!(merge["warning"].is_null(), "{merge}");
        }
        pair.recover(&fx)?;
        assert_eq!(fx.head()?, pair.candidate, "{stage:?}");
    }
    Ok(())
}

#[test]
fn the_next_merge_recovers_a_landed_batch_before_its_own_job() -> Result<()> {
    let fx = Fixture::new()?;
    let runs = count_runs(&fx)?;
    let pair = Pair::new(&fx)?;
    pair.stop_at(&fx, batch::Stage::Landing, true)?;

    let child = fork_merge(&fx, "c", fx.pending("c", "c", "c\n")?)?;

    assert_eq!(exit_code(child)?, 0, "job c lands");
    assert_eq!(fs::read_to_string(&runs)?, "run\n", "only job c is tested");
    pair.assert_landed_and_done(&fx)
}

#[test]
fn a_partly_recorded_batch_keeps_what_was_recorded() -> Result<()> {
    // The owner died before or after the batch record knew about the first job's outcome.
    for settled in [false, true] {
        let fx = Fixture::new()?;
        let pair = Pair::new(&fx)?;
        let jobs = Jobs::new(&fx.room);
        let mut done = MergeOutcome::new(MergeState::Accepted, "tests passed; landed");
        done.to = Some(pair.candidate.clone());
        {
            let turn = pair.turn()?;
            let mut running = pair.batch(&fx, &turn)?;
            running.start_tests(&pair.candidate)?;
            running.start_landing(None)?;
            pair.land(&fx)?;
            running.landed()?;
            assert_eq!(Worktree::load(&fx.room, BATCHED[0])?.cleanup(), None);
            jobs.record_merge(BATCHED[0], done.to_value())?;
            jobs.finish_merge(BATCHED[0], true, None)?;
            if settled {
                running.settle(&pair.entries[0])?;
            }
            assert!(running.close().is_err(), "the second job is not recorded");
        }

        pair.recover(&fx)?;

        pair.assert_landed_and_done(&fx)?;
        assert_eq!(jobs.merge_value(BATCHED[0]), Some(done.to_value()));
        let second = jobs.merge_value(BATCHED[1]).expect("the merge outcome");
        assert_eq!(second["recovered"], true, "{second}");
    }
    Ok(())
}

#[test]
fn a_batch_record_that_cannot_be_read_stops_the_queue_with_the_reason() -> Result<()> {
    for text in ["{", "{\"version\": 2}"] {
        let fx = Fixture::new()?;
        let record = batch::path(&fx.queue()?);
        fs::write(&record, text)?;

        let child = fork_merge(&fx, "c", fx.pending("c", "c", "c\n")?)?;

        assert_ne!(exit_code(child)?, 0, "job c must not land");
        let log = fx.log("c")?;
        assert!(log.contains("outcome: blocked"), "{log}");
        assert!(log.contains("batch.json cannot be read"), "{log}");
        assert_eq!(fx.head()?, fx.base);
        assert_eq!(fs::read_to_string(&record)?, text);
        assert!(Worktree::load(&fx.room, "c").is_ok());
    }
    Ok(())
}

/// The record says the batch landed and Git says the branch does not hold it: neither
/// landing it again nor calling it done is safe.
#[test]
fn a_landed_batch_that_left_the_branch_stops_the_queue() -> Result<()> {
    let fx = Fixture::new()?;
    let pair = Pair::new(&fx)?;
    pair.stop_at(&fx, batch::Stage::Landed, true)?;
    git(&fx.project, &["reset", "-q", "--hard", &fx.base])?;

    let error = format!("{:#}", pair.recover(&fx).unwrap_err());

    assert!(error.contains("no longer on it"), "{error}");
    assert_eq!(fx.head()?, fx.base);
    assert_eq!(pair.queue.entries()?, pair.entries);
    assert!(batch::path(&pair.queue).exists());
    Ok(())
}

#[test]
fn recovery_does_not_bring_back_a_job_that_left_the_queue() -> Result<()> {
    let fx = Fixture::new()?;
    let pair = Pair::new(&fx)?;
    pair.stop_at(&fx, batch::Stage::Testing, false)?;
    pair.queue.remove(&pair.entries[1])?;

    pair.recover(&fx)?;

    assert_eq!(pair.queue.entries()?, pair.entries[..1]);
    assert!(!batch::path(&pair.queue).exists());
    Ok(())
}

#[test]
fn recovery_keeps_a_checkout_with_a_commit_that_did_not_land() -> Result<()> {
    let fx = Fixture::new()?;
    let pair = Pair::new(&fx)?;
    pair.stop_at(&fx, batch::Stage::Landing, true)?;
    let checkout = Worktree::load(&fx.room, BATCHED[1])?.path;
    let later = commit(&checkout, "later", "later\n")?;

    pair.recover(&fx)?;

    assert_eq!(git(&checkout, &["rev-parse", "HEAD"])?, later);
    let merge = Jobs::new(&fx.room)
        .merge_value(BATCHED[1])
        .expect("the merge outcome");
    assert_eq!(merge["state"], "accepted", "{merge}");
    let warning = merge["warning"].as_str().unwrap_or_default();
    assert!(warning.contains("kept the checkout"), "{merge}");
    Ok(())
}

#[test]
fn a_batch_does_not_land_a_job_closed_or_without_its_approval() -> Result<()> {
    for approval in [false, true] {
        let fx = Fixture::new()?;
        let pair = Pair::new(&fx)?;
        if approval {
            // Queued with an approval that the job record no longer has.
            let mut entry = read_entry(&pair.entries[1])?.expect("the entry");
            entry.approved_at = Some(Utc::now());
            write_entry(&pair.entries[1], &entry)?;
        }
        let turn = pair.turn()?;
        let mut running = pair.batch(&fx, &turn)?;
        running.start_tests(&pair.candidate)?;
        if !approval {
            let jobs = Jobs::new(&fx.room);
            // Reading the job notices its dead process.
            jobs.status(Some(&format!("id {}", BATCHED[1])))?;
            jobs.close_merge(&fx.room, BATCHED[1], "not wanted", false)?;
        }

        let error = format!("{:#}", running.start_landing(None).unwrap_err());

        let expected = if approval { "approval" } else { "closed" };
        assert!(error.contains(expected), "{error}");
        running.close()?;
        assert_eq!(fx.head()?, fx.base);
        pair.assert_back_in_the_queue()?;
    }
    Ok(())
}

#[test]
fn closing_a_job_a_live_batch_is_landing_is_refused() -> Result<()> {
    let fx = Fixture::new()?;
    let pair = Pair::new(&fx)?;
    let turn = pair.turn()?;
    let mut running = pair.batch(&fx, &turn)?;
    running.start_tests(&pair.candidate)?;
    running.start_landing(None)?;
    let jobs = Jobs::new(&fx.room);
    for id in BATCHED {
        // The job's own process is dead; the one that lands the batch is this one.
        let job = jobs.status(Some(&format!("id {id}")))?;
        assert_eq!(job["status"], "blocked", "{job}");
        assert!(
            jobs.close_merge(&fx.room, id, "not wanted", false).is_err(),
            "{id}"
        );
    }
    Ok(())
}

#[test]
fn a_batch_is_refused_beside_another_or_with_one_job_or_a_foreign_candidate() -> Result<()> {
    let fx = Fixture::new()?;
    let pair = Pair::new(&fx)?;
    let turn = pair.turn()?;
    let entry = read_entry(&pair.entries[0])?.expect("the entry");
    let pending = PendingMerge::load(&fx.room, BATCHED[0])?;
    let one = vec![batch::Member::new(&pair.entries[0], &entry, &pending)?];
    assert!(batch::Batch::create(&fx.room, &pair.queue, &turn, &fx.base, one).is_err());
    assert!(!batch::path(&pair.queue).exists());

    let mut running = pair.batch(&fx, &turn)?;
    assert!(pair.batch(&fx, &turn).is_err());
    // It leaves the second job out.
    assert!(running.start_tests(&pair.heads[0]).is_err());
    running.close()?;
    pair.assert_back_in_the_queue()
}

/// As [`fork_merge`], for a job with a record that names the child as its process. The child
/// also ends the job, as a call does. Exit code 0 means accepted, else see [`code_of`].
#[cfg(unix)]
fn fork_job(fx: &Fixture, id: &str, pending: PendingMerge) -> Result<Pid> {
    fork_job_with(fx, id, pending, &|pending| Ok(fx.process(id, pending)))
}

#[cfg(unix)]
fn fork_job_with(
    fx: &Fixture,
    id: &str,
    pending: PendingMerge,
    merge: &dyn Fn(PendingMerge) -> Result<MergeOutcome>,
) -> Result<Pid> {
    // SAFETY: the child never returns into the test harness; it leaves with `_exit`.
    match unsafe { fork() }? {
        ForkResult::Child => {
            bound_forked_child();
            let run = || -> Result<i32> {
                let pid = process::id();
                let records = fx.room.path().join("jobs");
                fs::create_dir_all(&records)?;
                fs::write(
                    records.join(format!("{id}.json")),
                    serde_json::to_vec(&json!({
                        "id": id, "status": "merging", "agent": "codex", "task": "Add a file",
                        "started": Utc::now(), "pid": pid, "birth": jobs::process_birth(pid),
                    }))?,
                )?;
                let outcome = merge(pending)?;
                let state = outcome.state;
                Jobs::new(&fx.room).finish_merge(id, state.landed(), outcome.reason)?;
                Ok(code_of(state))
            };
            let code = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run))
                .map_or(99, |code| code.unwrap_or(98));
            unsafe { nix::libc::_exit(code) }
        }
        ForkResult::Parent { child } => Ok(child),
    }
}

fn code_of(state: MergeState) -> i32 {
    match state {
        MergeState::Accepted => 0,
        state => 10 + state as i32,
    }
}

/// Queues a job for each of [`BATCHED`], see [`queue_jobs`].
fn queue_two(fx: &Fixture, files: [(&str, &str); 2]) -> Result<(Vec<String>, Vec<Pid>)> {
    queue_jobs(fx, &files)
}

/// As [`queue_in_line`], with `[merge] batch` turned on.
fn queue_jobs(fx: &Fixture, files: &[(&str, &str)]) -> Result<(Vec<String>, Vec<Pid>)> {
    fx.batch_on()?;
    queue_in_line(fx, files)
}

/// Queues a job for each file, changing it, with the ids of [`QUEUED`] in that order, while
/// nobody can have the turn, so that the first one finds the others behind it. Returns their
/// commits and their processes, which go on once this returns.
fn queue_in_line(fx: &Fixture, files: &[(&str, &str)]) -> Result<(Vec<String>, Vec<Pid>)> {
    let queue = fx.queue()?;
    let turn = queue.try_turn()?.context("the turn is taken")?;
    let (mut heads, mut children) = (Vec::new(), Vec::new());
    for (id, &(file, content)) in QUEUED.into_iter().zip(files) {
        let pending = fx.pending(id, file, content)?;
        heads.push(pending.head.clone());
        children.push(fork_job(fx, id, pending)?);
        wait_until("the queue entry", || entry_of(&queue, id).is_some())?;
    }
    drop(turn);
    Ok((heads, children))
}

/// Nothing of a batch is left behind, and the queue is empty.
fn assert_queue_is_clean(fx: &Fixture) -> Result<()> {
    let queue = fx.queue()?;
    assert!(queue.entries()?.is_empty());
    assert!(!batch::path(&queue).exists());
    Ok(())
}

#[test]
fn two_queued_jobs_are_tested_once_and_land_as_one_merge_commit() -> Result<()> {
    let fx = Fixture::new()?;
    let runs = count_runs(&fx)?;

    let (heads, children) = queue_two(&fx, [("one", "1\n"), ("two", "2\n")])?;
    for child in children {
        assert_eq!(exit_code(child)?, 0);
    }

    assert_eq!(fs::read_to_string(&runs)?, "run\n", "one run for both");
    // The branch moved by one merge commit, and each job keeps its own commit inside it.
    assert_eq!(git(&fx.project, &["rev-parse", "HEAD^1"])?, fx.base);
    let subjects = git(&fx.project, &["log", "--format=%s"])?;
    assert!(
        subjects.starts_with("Merge roomia chair jobs r2abc and r3abc\n"),
        "{subjects}"
    );
    assert!(
        subjects.contains("Merge roomia chair job r3abc\n"),
        "{subjects}"
    );
    let jobs = Jobs::new(&fx.room);
    let landed = fx.head()?;
    for (index, id) in BATCHED.into_iter().enumerate() {
        assert!(fx.landed(&heads[index])?, "{id}");
        assert_eq!(jobs.status(Some(&format!("id {id}")))?["status"], "done");
        let merge = jobs.merge_value(id).expect("the merge outcome");
        assert_eq!(merge["state"], "accepted", "{merge}");
        assert_eq!(merge["head"], heads[index].as_str(), "{merge}");
        assert_eq!(merge["from"], fx.base.as_str(), "{merge}");
        assert_eq!(merge["to"], landed.as_str(), "{merge}");
        assert_eq!(merge["batch"], json!([BATCHED[1 - index]]), "{merge}");
        assert_eq!(merge["recovered"], false, "{merge}");
        assert!(merge["warning"].is_null(), "{merge}");
        assert!(Worktree::load(&fx.room, id).is_err(), "{id}");
    }
    assert_queue_is_clean(&fx)
}

#[test]
fn without_the_batch_setting_every_queued_job_is_tested_and_lands_alone() -> Result<()> {
    let fx = Fixture::new()?;
    let runs = count_runs(&fx)?;

    let (heads, children) = queue_in_line(&fx, &[("one", "1\n"), ("two", "2\n")])?;
    for child in children {
        assert_eq!(exit_code(child)?, 0);
    }

    assert_eq!(fs::read_to_string(&runs)?, "run\nrun\n", "one run for each");
    for (id, head) in BATCHED.into_iter().zip(&heads) {
        assert!(fx.landed(head)?, "{id}");
        let merge = merge_of(&fx, id);
        assert_eq!(merge["state"], "accepted", "{merge}");
        assert!(merge["batch"].is_null(), "{merge}");
        let log = fx.log(id)?;
        assert!(!log.contains("batch"), "{log}");
    }
    assert_queue_is_clean(&fx)
}

/// Somebody looks at the tested commit in the room checkout. The room branch did not move, so
/// nothing landed, although `HEAD` holds the candidate.
#[test]
fn a_candidate_checked_out_detached_during_the_test_did_not_land() -> Result<()> {
    let fx = Fixture::new()?;
    let go = fx.dir.join("go");
    // The loop also ends once a failed test has removed its directory.
    fx.config(&format!(
        "[merge]\nsandbox_tests = false\n[tests]\n\
             command = 'while [ -d {} ] && [ ! -e {} ]; do sleep 0.05; done'\n",
        fx.dir.display(),
        go.display(),
    ))?;
    let (_, children) = queue_two(&fx, [("one", "1\n"), ("two", "2\n")])?;
    let queue = fx.queue()?;
    let mut candidate = None;
    wait_until("the batch test", || {
        candidate = entry_of(&queue, BATCHED[1])
            .filter(|entry| entry.state == EntryState::Testing)
            .and_then(|entry| entry.candidate?.commit().map(str::to_owned));
        candidate.is_some()
    })?;
    let candidate = candidate.context("no candidate")?;
    git(&fx.project, &["checkout", "-q", "--detach", &candidate])?;
    fs::write(&go, "")?;

    for (id, child) in BATCHED.into_iter().zip(children) {
        assert_ne!(exit_code(child)?, 0, "{id} did not land");
        assert!(Worktree::load(&fx.room, id).is_ok(), "{id}");
    }
    assert_eq!(git(&fx.project, &["rev-parse", "main"])?, fx.base);
    assert_queue_is_clean(&fx)
}

#[test]
fn a_batch_that_fails_its_tests_is_tried_again_one_job_at_a_time() -> Result<()> {
    let fx = Fixture::new()?;
    let runs = fx.dir.join("runs");
    fx.config(&format!(
        "[merge]\nsandbox_tests = false\nretry_failed_test = false\n[tests]\n\
             command = 'echo run >> {}; test ! -e bad'\n",
        runs.display()
    ))?;

    let (heads, children) = queue_two(&fx, [("good", "1\n"), ("bad", "2\n")])?;

    assert_eq!(exit_code(children[0])?, 0, "the good job lands");
    assert_eq!(exit_code(children[1])?, code_of(MergeState::TestsFailed));
    // Together, then each one alone. The second attempt of the pair would add a run.
    assert_eq!(fs::read_to_string(&runs)?, "run\nrun\nrun\n");
    assert_eq!(fx.head()?, heads[0]);
    assert!(!fx.landed(&heads[1])?);
    let jobs = Jobs::new(&fx.room);
    for id in BATCHED {
        assert!(jobs.merges_alone(id), "{id} may join a batch again");
        let log = fx.log(id)?;
        assert!(log.contains("did not land"), "{log}");
    }
    let failed = jobs.status(Some(&format!("id {}", BATCHED[1])))?;
    assert_eq!(failed["status"], "blocked", "{failed}");
    assert_eq!(failed["merge"]["state"], "tests_failed", "{failed}");
    assert!(Worktree::load(&fx.room, BATCHED[1]).is_ok());
    assert_queue_is_clean(&fx)
}

/// Sets a `cargo test` that adds the files of the commit it tests, as one line, to the
/// returned file, then runs the shell lines `check`. There `broken FILE` ends the run with a
/// compile error in that file. It has no cargo-nextest: the question for its version fails and is
/// not a run.
fn fake_cargo(fx: &Fixture, check: &str) -> Result<PathBuf> {
    let runs = fx.dir.join("runs");
    let bin = fx.dir.join("bin");
    fs::create_dir(&bin)?;
    let cargo = bin.join("cargo");
    fs::write(
        &cargo,
        format!(
            "#!/bin/sh\n[ \"$*\" = 'nextest --version' ] && exit 101\n\
                 echo * >> '{}'\nbroken() {{\nprintf '%s\\n' \
                 'error[E0425]: cannot find value `x` in this scope' \" --> $1:1:1\" \
                 'error: could not compile `calc` (lib) due to 1 previous error'\nexit 101\n}}\n\
                 {check}\nexit 0\n",
            runs.display()
        ),
    )?;
    crate::make_test_program(&cargo)?;
    fx.config(&format!(
        "[merge]\nsandbox_tests = false\nretry_failed_test = false\n[tests]\n\
             command = 'cargo test'\n[tests.env]\nPATH = {bin:?}\n"
    ))?;
    Ok(runs)
}

/// The files of each tested commit, one line per run, from a command that is not cargo and
/// fails when `bad` is one of them.
fn plain_command(fx: &Fixture) -> Result<PathBuf> {
    let runs = fx.dir.join("runs");
    fx.config(&format!(
        "[merge]\nsandbox_tests = false\nretry_failed_test = false\n[tests]\n\
             command = 'echo * >> {}; test ! -e bad'\n",
        runs.display()
    ))?;
    Ok(runs)
}

fn merge_of(fx: &Fixture, id: &str) -> Value {
    Jobs::new(&fx.room)
        .merge_value(id)
        .expect("the merge outcome")
}

#[test]
fn up_to_four_queued_jobs_are_tested_once_and_a_fifth_waits() -> Result<()> {
    let fx = Fixture::new()?;
    let runs = plain_command(&fx)?;

    let files = ["a", "b", "c", "d", "e"].map(|file| (file, "1\n"));
    let (heads, children) = queue_jobs(&fx, &files)?;
    for child in children {
        assert_eq!(exit_code(child)?, 0);
    }

    assert_eq!(
        fs::read_to_string(&runs)?,
        "a b c d seed\na b c d e seed\n",
        "one run for the first four"
    );
    let jobs = Jobs::new(&fx.room);
    for (id, head) in QUEUED.into_iter().zip(&heads) {
        assert!(fx.landed(head)?, "{id}");
        assert_eq!(jobs.status(Some(&format!("id {id}")))?["status"], "done");
    }
    let landed = merge_of(&fx, QUEUED[0]);
    assert_eq!(landed["from"], fx.base.as_str(), "{landed}");
    for (index, id) in QUEUED[..4].iter().enumerate() {
        let mut others = QUEUED[..4].to_vec();
        others.remove(index);
        let merge = merge_of(&fx, id);
        assert_eq!(merge["batch"], json!(others), "{merge}");
        assert_eq!(merge["to"], landed["to"], "{merge}");
    }
    assert!(merge_of(&fx, QUEUED[4])["batch"].is_null());
    assert_queue_is_clean(&fx)
}

#[test]
fn the_job_a_failed_batch_points_to_is_tested_alone_after_the_rest_landed() -> Result<()> {
    for culprit in 0..3 {
        let fx = Fixture::new()?;
        let runs = fake_cargo(&fx, "[ -e bad ] && broken bad")?;
        let mut files = vec![("one", "1\n"), ("two", "2\n")];
        files.insert(culprit, ("bad", "3\n"));

        let (heads, children) = queue_jobs(&fx, &files)?;

        for (index, child) in children.into_iter().enumerate() {
            let expected = if index == culprit {
                code_of(MergeState::TestsFailed)
            } else {
                0
            };
            assert_eq!(exit_code(child)?, expected, "job {index}");
            assert_eq!(fx.landed(&heads[index])?, index != culprit);
        }
        // All, the rest in one run, then the named job on the new head.
        assert_eq!(
            fs::read_to_string(&runs)?,
            "bad one seed two\none seed two\nbad one seed two\n",
            "culprit {culprit}"
        );
        let mut rest = QUEUED[..3].to_vec();
        let id = rest.remove(culprit);
        assert_eq!(merge_of(&fx, rest[0])["batch"], json!([rest[1]]));
        let failed = Jobs::new(&fx.room).status(Some(&format!("id {id}")))?;
        assert_eq!(failed["status"], "blocked", "{failed}");
        assert_eq!(failed["merge"]["state"], "tests_failed", "{failed}");
        let reason = failed["merge"]["reason"].as_str().unwrap_or_default();
        let batch = format!("in a merge batch with jobs {} and {}", rest[0], rest[1]);
        assert!(reason.contains(&batch), "{reason}");
        assert!(reason.contains("at bad:1:1"), "{reason}");
        assert!(Worktree::load(&fx.room, id).is_ok());
        assert_queue_is_clean(&fx)?;
    }
    Ok(())
}

#[test]
fn a_job_named_by_mistake_still_lands() -> Result<()> {
    let fx = Fixture::new()?;
    // `breaker` is at fault, but the error shows up in `named` while that file is there.
    let runs = fake_cargo(
        &fx,
        "[ -e breaker ] || exit 0\n[ -e named ] && broken named\nbroken breaker",
    )?;

    let files = ["named", "breaker", "good"].map(|file| (file, "1\n"));
    let (heads, children) = queue_jobs(&fx, &files)?;

    assert_eq!(exit_code(children[0])?, 0, "the named job lands");
    assert_eq!(exit_code(children[1])?, code_of(MergeState::TestsFailed));
    assert_eq!(exit_code(children[2])?, 0, "the good job lands");
    assert_eq!(
        fs::read_to_string(&runs)?,
        "breaker good named seed\nbreaker good seed\ngood seed\nbreaker good seed\n\
             good named seed\n"
    );
    assert!(fx.landed(&heads[0])? && fx.landed(&heads[2])?);
    assert!(!fx.landed(&heads[1])?);
    let log = fx.log(QUEUED[0])?;
    assert!(
        log.contains("the failure points to job r2abc"),
        "it was named: {log}"
    );
    assert!(!log.contains("outcome: tests_failed"), "{log}");
    assert_eq!(merge_of(&fx, QUEUED[0])["state"], "accepted");
    assert_queue_is_clean(&fx)
}

#[test]
fn a_failed_batch_that_points_to_no_job_is_cut_in_half() -> Result<()> {
    let fx = Fixture::new()?;
    let runs = plain_command(&fx)?;

    let files = ["one", "two", "three", "bad"].map(|file| (file, "1\n"));
    let (heads, children) = queue_jobs(&fx, &files)?;

    for (index, child) in children.into_iter().enumerate() {
        let expected = if index == 3 {
            code_of(MergeState::TestsFailed)
        } else {
            0
        };
        assert_eq!(exit_code(child)?, expected, "job {index}");
        assert_eq!(fx.landed(&heads[index])?, index != 3);
    }
    // All, the first half, the second half on top of it, then each job of that half.
    assert_eq!(
        fs::read_to_string(&runs)?,
        "bad one seed three two\none seed two\nbad one seed three two\n\
             one seed three two\nbad one seed three two\n"
    );
    assert_eq!(merge_of(&fx, QUEUED[0])["batch"], json!([QUEUED[1]]));
    assert!(merge_of(&fx, QUEUED[2])["batch"].is_null());
    // The jobs that were not left alone are not kept out of a later batch.
    let jobs = Jobs::new(&fx.room);
    assert_eq!(
        QUEUED[..4]
            .iter()
            .map(|id| jobs.merges_alone(id))
            .collect::<Vec<_>>(),
        [false, false, true, true]
    );
    assert_queue_is_clean(&fx)
}

#[test]
fn a_job_that_does_not_fit_ends_the_batch_and_is_not_passed_over() -> Result<()> {
    let fx = Fixture::new()?;
    let runs = plain_command(&fx)?;

    let files = [("a", "1\n"), ("b", "1\n"), ("a", "2\n"), ("c", "1\n")];
    let (_, children) = queue_jobs(&fx, &files)?;

    let expected = [0, 0, code_of(MergeState::Conflict), 0];
    for (child, expected) in children.into_iter().zip(expected) {
        assert_eq!(exit_code(child)?, expected);
    }
    // The last job would fit, but the conflicting one is before it.
    assert_eq!(fs::read_to_string(&runs)?, "a b seed\na b c seed\n");
    let log = fx.log(QUEUED[0])?;
    assert!(log.contains("no batch with job r4abc"), "{log}");
    assert_eq!(merge_of(&fx, QUEUED[0])["batch"], json!([QUEUED[1]]));
    assert_queue_is_clean(&fx)
}

#[test]
fn a_named_culprit_goes_to_repair_before_its_solo_gate() -> Result<()> {
    for reply in ["fixed", "unchanged", "declined"] {
        let wrong = reply != "fixed";
        let fx = Fixture::new()?;
        let count = fx.dir.join("count");
        let checks = if wrong {
            format!(
                r#"n=0; if [ -e '{count}' ]; then read n < '{count}'; fi;
                echo "$((n + 1))" > '{count}'; [ "$n" -ge 2 ] || broken bad"#,
                count = count.display()
            )
        } else {
            r#"[ ! -e bad ] || { read text < bad; [ "$text" = fixed ] || broken bad; }"#.into()
        };
        let runs = fake_cargo(&fx, &checks)?;
        let config = fx.room.path().join("room.toml");
        let text = fs::read_to_string(&config)?;
        fs::write(&config, format!("{text}\n[check]\nenabled = true\n"))?;
        fx.batch_on()?;
        let queue = fx.queue()?;
        let turn = queue.try_turn()?.context("the turn is taken")?;
        let culprit = usize::from(wrong);
        let mut files = vec!["one", "two"];
        files.insert(culprit, "bad");
        let mut children = Vec::new();
        let mut original = String::new();
        let called = fx.dir.join("repair-prompt");
        for (index, (id, file)) in QUEUED.into_iter().zip(files).enumerate() {
            let pending = fx.pending(id, file, "original\n")?;
            if index == culprit {
                original.clone_from(&pending.head);
            }
            children.push(fork_job_with(&fx, id, pending, &|pending| {
                let settled = settle(&fx, id, pending, None, &|room, id, prompt| {
                    assert_eq!(id, QUEUED[culprit]);
                    assert!(!called.exists());
                    assert!(prompt.contains("cannot find value"), "{prompt}");
                    assert!(prompt.contains("bad:1:1"), "{prompt}");
                    assert!(prompt.contains("merge batch with jobs"), "{prompt}");
                    assert!(entry_of(&queue, id).is_none());
                    assert_eq!(
                        fs::read_to_string(&runs)?
                            .lines()
                            .filter(|line| line.contains("bad"))
                            .count(),
                        2,
                        "no solo gate yet"
                    );
                    fs::write(&called, prompt)?;
                    let text = match reply {
                        "fixed" => {
                            commit(&Worktree::load(room, id)?.path, "bad", "fixed\n")?;
                            "Fixed."
                        }
                        "declined" => {
                            commit(&Worktree::load(room, id)?.path, "bad", "unneeded edit\n")?;
                            "No fix needed."
                        }
                        _ => "The batch failure comes from another change.",
                    };
                    adapter::turn(Some("session"), Some(text), adapter::Usage::default())
                })?;
                Ok(settled.outcome)
            })?);
            wait_until("the queue entry", || entry_of(&queue, id).is_some())?;
        }
        drop(turn);
        for child in children {
            assert_eq!(exit_code(child)?, 0);
        }
        assert!(called.exists());
        assert_eq!(
            fs::read_to_string(&runs)?,
            "bad one seed two\nbad one seed two\none seed two\nbad one seed two\n"
        );
        let mut rest = QUEUED[..3].to_vec();
        let id = rest.remove(culprit);
        assert_eq!(merge_of(&fx, rest[0])["batch"], json!([rest[1]]));
        let result = merge_of(&fx, id);
        assert_eq!(result["tested"], fx.head()?);
        assert_eq!(result["head"] == original.as_str(), wrong);
        assert_eq!(
            fs::read_to_string(fx.project.join("bad"))?,
            if wrong { "original\n" } else { "fixed\n" }
        );
        let log = fx.log(id)?;
        assert!(log.contains("Leaving the queue for repair"), "{log}");
        if reply == "unchanged" {
            assert!(log.contains("The agent made no changes"), "{log}");
        } else if reply == "declined" {
            assert!(
                log.contains("The agent said no fix was needed. Its edits are saved"),
                "{log}"
            );
            let saved = git(
                &fx.project,
                &[
                    "for-each-ref",
                    "--format=%(refname)",
                    "refs/heads/roomia/dropped/",
                ],
            )?;
            assert_eq!(
                git(&fx.project, &["show", &format!("{saved}:bad")])?,
                "unneeded edit"
            );
        }
        assert_queue_is_clean(&fx)?;
    }
    Ok(())
}

#[test]
fn a_failed_split_releases_its_live_owner_and_recovery_finishes_the_blocked_job() -> Result<()> {
    let fx = Fixture::new()?;
    let config = fx.room.path().join("room.toml");
    let runs = fake_cargo(
        &fx,
        &format!(
            "if [ -e {bad} ]; then echo '[' > '{path}'; broken {bad}; fi",
            bad = BATCHED[1],
            path = config.display()
        ),
    )?;
    fx.batch_on()?;
    let settings = format!(
        "{}\n[check]\nenabled = true\n",
        fs::read_to_string(&config)?
    );
    fs::write(&config, &settings)?;
    let queue = fx.queue()?;
    let turn = queue.try_turn()?.context("the turn is taken")?;
    let id = BATCHED[0];
    let pending = fx.pending(id, "good", "original\n")?;
    let head = pending.head.clone();
    let child = fork_job_with(&fx, id, pending, &|pending| {
        let outcome = fx.process(id, pending);
        let kept = entry_of(&queue, id).context("missing retained entry")?;
        assert!(
            !kept.holder_alive(fx.room.path()),
            "the owner is still running"
        );
        Ok(outcome)
    })?;
    wait_until("the owner's entry", || entry_of(&queue, id).is_some())?;
    let follower = Pair::of(&fx, &BATCHED[1..])?;
    queue.rewrite(&follower.entries[0], |entry| {
        entry.pid = process::id();
        entry.birth = jobs::process_birth(entry.pid);
        true
    })?;
    drop(turn);
    assert_eq!(exit_code(child)?, code_of(MergeState::Blocked));
    fs::write(&config, settings)?;
    let jobs = Jobs::new(&fx.room);
    assert_eq!(jobs.status(Some(&format!("id {id}")))?["status"], "blocked");
    assert_eq!(fx.head()?, fx.base);

    follower.recover(&fx)?;
    assert!(jobs.batch_repair(BATCHED[1]).is_some());
    let path = queue.first()?.context("missing survivor")?.0;
    let entry = read_entry(&path)?.context("missing entry")?;
    assert!(entry.must_test);
    recover(&queue, &follower.turn()?, &path, entry, fx.room.path())?;
    let done = jobs.finished_landing(id).context("job stayed blocked")?;
    assert!(done.recovered);
    assert_eq!(done.tested, Some(head));
    assert_eq!(fs::read_to_string(runs)?.lines().last(), Some("good seed"));
    assert_queue_is_clean(&fx)
}

#[test]
fn a_waiter_restarts_the_dead_culprits_repair_in_the_other_room() -> Result<()> {
    let fx = Fixture::new()?;
    let runs = count_runs(&fx)?;
    let pair = Pair::new(&fx)?;
    let culprit = BATCHED[1];
    {
        let turn = pair.turn()?;
        let mut running = pair.batch(&fx, &turn)?;
        running.start_tests(&pair.candidate)?;
        running.save_split(
            1,
            "at r3abc:1:1".into(),
            CheckRun::Failed {
                digest: "compile error".into(),
            },
        )?;
    }
    // Stop the launch at the log open so the test never starts a real job runner.
    let jobs = Jobs::new(&fx.room);
    fs::create_dir(jobs.path(culprit, "log")?)?;
    let other = Room::init_with_workspace(fx.dir.join("other-room"), Some(&fx.project))?;
    let mut entry = fx.dead_entry("waiting", EntryState::Queued, &fx.base, 0);
    entry.room = EntryRoom::for_room(&other)?;
    let mine = pair.queue.append(&other, &entry)?;
    let cancel = Cancel {
        room: other.path(),
        id: &entry.id,
        own: true,
    };
    let waited = wait_turn(
        &pair.queue,
        &other,
        &mine,
        &entry.head,
        &Jobs::new(&other),
        &cancel,
    )?;
    assert!(matches!(waited, Waited::Turn(_)));
    assert!(jobs.batch_repair(culprit).is_some());
    assert!(fx.log(culprit)?.contains("could not restart the repair"));
    assert!(!fx.landed(&pair.heads[1])?);
    assert_eq!(fs::read_to_string(runs)?, "run\n");
    Ok(())
}

#[test]
fn recovery_finishes_a_saved_repair_split_and_keeps_the_other_jobs_together() -> Result<()> {
    for phase in ["planned", "saved", "removed"] {
        let fx = Fixture::new()?;
        let runs = count_runs(&fx)?;
        fx.batch_on()?;
        let three = Pair::of(&fx, &QUEUED[..3])?;
        let jobs = Jobs::new(&fx.room);
        let culprit = QUEUED[1];
        let failed = CheckRun::Failed {
            digest: "compile error at r3abc:1:1".into(),
        };
        {
            let turn = three.turn()?;
            let mut running = three.batch(&fx, &turn)?;
            running.start_tests(&three.candidate)?;
            running.save_split(1, "the compile error at r3abc:1:1".into(), failed.clone())?;
        }
        if phase != "planned" {
            // Replay after the repair and the other entries were saved, but before the batch
            // journal was removed. The old culprit entry may have survived too.
            let journal = fs::read(batch::path(&three.queue))?;
            let entry = fs::read(&three.entries[1])?;
            three.recover(&fx)?;
            fs::write(batch::path(&three.queue), journal)?;
            if phase == "saved" {
                fs::write(&three.entries[1], entry)?;
            }
        }
        // The original owner could report a blocked merge before the split was replayed.
        if phase == "saved" {
            jobs.finish_merge(QUEUED[0], false, Some("could not finish the split".into()))?;
        }
        three.recover(&fx)?;
        assert!(!three.entries[1].exists());
        assert!(!batch::path(&three.queue).exists());
        assert_eq!(
            jobs.batch_repair(culprit).context("missing repair")?.run,
            failed
        );
        assert_eq!(fx.head()?, fx.base);
        {
            let turn = three.turn()?;
            recover(
                &three.queue,
                &turn,
                &three.entries[0],
                read_entry(&three.entries[0])?.context("missing survivor")?,
                fx.room.path(),
            )?;
        }
        assert_eq!(
            fs::read_to_string(&runs)?,
            "run
"
        );
        assert_eq!(merge_of(&fx, QUEUED[0])["batch"], json!([QUEUED[2]]));
        assert!(
            jobs.finished_landing(QUEUED[0])
                .is_some_and(|done| done.recovered)
        );
        assert!(fx.landed(&three.heads[0])? && fx.landed(&three.heads[2])?);
        assert!(!fx.landed(&three.heads[1])?);
    }
    Ok(())
}

#[test]
fn a_partly_reduced_batch_is_recovered_and_every_job_lands() -> Result<()> {
    // The owner died after it took a job out of the batch, or while it did.
    for interrupted in [false, true] {
        let fx = Fixture::new()?;
        let runs = plain_command(&fx)?;
        let three = Pair::of(&fx, &["r2abc", "r3abc", "r4abc"])?;
        {
            let turn = three.turn()?;
            let mut running = three.batch(&fx, &turn)?;
            running.start_tests(&three.candidate)?;
            let record = fs::read(batch::path(&three.queue))?;
            let last = fs::read(&three.entries[2])?;
            running.split(Some((0, "the failing test x".into())), None)?;
            if interrupted {
                fs::write(batch::path(&three.queue), record)?;
                fs::write(&three.entries[2], last)?;
            }
        }
        let behind = [1, 2, 0].map(|index: usize| three.entries[index].clone());
        assert_eq!(three.queue.line()?, behind, "the named job is last");

        three.recover(&fx)?;

        assert!(!batch::path(&three.queue).exists());
        if interrupted {
            three.assert_back_in_the_queue()?;
        } else {
            let rest = [1, 2].map(|index: usize| {
                let entry = read_entry(&three.entries[index]).ok().flatten();
                entry.expect("the entry")
            });
            assert!(rest.iter().all(|job| !job.alone && job.part.is_some()));
            assert_eq!(rest[0].part, rest[1].part);
        }

        let child = fork_merge(&fx, "c", fx.pending("c", "c", "c\n")?)?;
        assert_eq!(exit_code(child)?, 0, "job c lands");
        assert_eq!(
            fs::read_to_string(&runs)?,
            "r3abc seed\nr3abc r4abc seed\nr2abc r3abc r4abc seed\n\
                 c r2abc r3abc r4abc seed\n",
            "interrupted: {interrupted}"
        );
        three.assert_landed_and_done(&fx)?;
    }
    Ok(())
}

/// The room lands documentation without tests, but not a job from a batch that failed.
#[test]
fn a_documentation_job_from_a_failed_batch_is_tested_before_it_lands() -> Result<()> {
    let fx = Fixture::new()?;
    let runs = fx.dir.join("runs");
    fx.config(&format!(
        "[merge]\nsandbox_tests = false\nretry_failed_test = false\nskip_docs_tests = true\n\
             [tests]\ncommand = 'echo * >> {}; test ! -e bad'\n",
        runs.display()
    ))?;

    let (heads, children) = queue_two(&fx, [("bad", "1\n"), ("note.md", "2\n")])?;

    assert_eq!(exit_code(children[0])?, code_of(MergeState::TestsFailed));
    assert_eq!(exit_code(children[1])?, 0, "accepted, not unverified");
    assert_eq!(
        fs::read_to_string(&runs)?,
        "bad note.md seed\nbad seed\nnote.md seed\n"
    );
    assert_eq!(fx.head()?, heads[1]);
    assert_queue_is_clean(&fx)
}

#[test]
fn every_job_put_back_from_a_failed_batch_must_be_tested() -> Result<()> {
    let must_test = |three: &Pair| -> Result<Vec<bool>> {
        three
            .entries
            .iter()
            .map(|path| Ok(read_entry(path)?.context("the entry")?.must_test))
            .collect()
    };
    for culprit in [None, Some((0, "the failing test x".to_owned()))] {
        let fx = Fixture::new()?;
        let three = Pair::of(&fx, &QUEUED[..3])?;
        let turn = three.turn()?;
        let mut running = three.batch(&fx, &turn)?;
        running.start_tests(&three.candidate)?;
        running.split(culprit, None)?;
        assert_eq!(must_test(&three)?, [true; 3]);
    }

    // The owner died before it put the first job back.
    let fx = Fixture::new()?;
    let three = Pair::of(&fx, &QUEUED[..3])?;
    {
        let turn = three.turn()?;
        let mut running = three.batch(&fx, &turn)?;
        running.start_tests(&three.candidate)?;
        running.save_failure()?;
    }
    assert_eq!(must_test(&three)?, [false; 3]);
    three.recover(&fx)?;
    three.assert_back_in_the_queue()?;
    assert_eq!(must_test(&three)?, [true; 3]);

    // A batch that ended for another reason asks for nothing.
    let fx = Fixture::new()?;
    let three = Pair::of(&fx, &QUEUED[..3])?;
    three.stop_at(&fx, batch::Stage::Testing, false)?;
    three.recover(&fx)?;
    assert_eq!(must_test(&three)?, [false; 3]);
    Ok(())
}

#[test]
fn the_dead_jobs_of_one_part_of_a_failed_batch_are_tested_together() -> Result<()> {
    let fx = Fixture::new()?;
    let runs = count_runs(&fx)?;
    fx.batch_on()?;
    let three = Pair::of(&fx, &QUEUED[..3])?;
    let turn = three.turn()?;
    let mut running = three.batch(&fx, &turn)?;
    running.start_tests(&three.candidate)?;
    running.split(Some((0, "the failing test x".into())), None)?;

    let first = three.queue.line()?.remove(0);
    assert_eq!(first, three.entries[1]);
    let entry = read_entry(&first)?.context("the entry")?;
    recover(&three.queue, &turn, &first, entry, fx.room.path())?;

    assert_eq!(fs::read_to_string(&runs)?, "run\n", "one run for both");
    assert_eq!(merge_of(&fx, QUEUED[1])["batch"], json!([QUEUED[2]]));
    assert!(fx.landed(&three.heads[1])? && fx.landed(&three.heads[2])?);
    // The named job is by itself and still waits.
    assert!(!fx.landed(&three.heads[0])?);
    assert_eq!(three.queue.entries()?, three.entries[..1]);
    Ok(())
}

/// The room of a landed member cannot be opened, so nobody could be told that the job landed.
#[test]
fn a_landed_batch_keeps_its_record_while_a_room_cannot_be_opened() -> Result<()> {
    let fx = Fixture::new()?;
    let pair = Pair::new(&fx)?;
    pair.stop_at(&fx, batch::Stage::Landing, true)?;
    let config = fx.room.path().join("room.toml");
    let good = fs::read(&config)?;
    fs::write(&config, "[merge")?;

    let error = format!("{:#}", pair.recover(&fx).unwrap_err());

    assert!(error.contains("cannot be opened"), "{error}");
    assert_eq!(pair.queue.entries()?, pair.entries);
    assert!(batch::path(&pair.queue).exists());

    fs::write(&config, good)?;
    pair.recover(&fx)?;
    pair.assert_landed_and_done(&fx)
}

/// The fix round of a job that a failed batch pointed to: its prompt names that batch, and
/// the same failure after the round still counts as no progress.
#[test]
fn the_prompt_of_a_job_taken_out_of_a_batch_names_the_batch() -> Result<()> {
    let fx = Fixture::new()?;
    fix_config(&fx, "enabled = true")?;
    let queue = fx.queue()?;
    let turn = queue.try_turn()?.context("the turn is taken")?;
    // What a failed batch leaves on the entry, written before the job gets the turn.
    let marks = Queue {
        dir: queue.dir.clone(),
    };
    let marker = thread::spawn(move || -> Result<()> {
        wait_until("the queue entry", || {
            marks.entries().is_ok_and(|entries| !entries.is_empty())
        })?;
        let marked = marks.rewrite(&marks.entries()?[0], |entry| {
            entry.alone = true;
            entry.blamed = Some(Blamed {
                batch: vec!["r8abc".into(), "r9abc".into()],
                after: Vec::new(),
                why: "the failing test x".into(),
            });
            true
        })?;
        ensure!(marked, "the entry was not marked");
        drop(turn);
        Ok(())
    });
    let prompts = std::cell::RefCell::new(Vec::new());
    let (_, settled) = merge_with_fixes(&fx, "broken\n", None, &|_, _, prompt| {
        prompts.borrow_mut().push(prompt.to_owned());
        fix_turn()
    })?;
    marker.join().expect("marker thread")?;

    let prompts = prompts.into_inner();
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].contains("broken"), "{}", prompts[0]);
    assert!(
        prompts[0].contains("in a merge batch with jobs r8abc and r9abc"),
        "{}",
        prompts[0]
    );
    assert_eq!(settled.outcome.state, MergeState::TestsFailed);
    let reason = settled.outcome.reason.unwrap_or_default();
    assert!(reason.contains("no progress"), "{reason}");
    Ok(())
}

#[test]
fn a_failed_batch_says_in_both_logs_which_job_it_points_to() -> Result<()> {
    let fx = Fixture::new()?;
    fake_cargo(&fx, "[ -e bad ] && broken bad")?;

    let (heads, children) = queue_two(&fx, [("good", "1\n"), ("bad", "2\n")])?;

    assert_eq!(exit_code(children[0])?, 0, "the good job lands");
    assert_eq!(exit_code(children[1])?, code_of(MergeState::TestsFailed));
    assert_eq!(fx.head()?, heads[0]);
    for id in BATCHED {
        let log = fx.log(id)?;
        let points = format!("the failure points to job {}", BATCHED[1]);
        assert!(log.contains(&points), "{log}");
        assert!(log.contains("at bad:1:1"), "{log}");
    }
    assert_queue_is_clean(&fx)
}

#[test]
fn two_jobs_that_conflict_are_not_batched() -> Result<()> {
    let fx = Fixture::new()?;
    let runs = count_runs(&fx)?;

    let (heads, children) = queue_two(&fx, [("seed", "first\n"), ("seed", "second\n")])?;

    assert_eq!(exit_code(children[0])?, 0, "the first job lands");
    assert_eq!(exit_code(children[1])?, code_of(MergeState::Conflict));
    assert_eq!(fs::read_to_string(&runs)?, "run\n", "only the first job");
    assert_eq!(fx.head()?, heads[0]);
    let log = fx.log(BATCHED[0])?;
    assert!(log.contains("no batch with job r3abc"), "{log}");
    let log = fx.log(BATCHED[1])?;
    assert!(
        log.contains("no batch: no other job is queued behind this one"),
        "{log}"
    );
    // Neither was in a batch, so both may still join another one.
    let jobs = Jobs::new(&fx.room);
    assert!(BATCHED.iter().all(|id| !jobs.merges_alone(id)));
    assert!(Worktree::load(&fx.room, BATCHED[1]).is_ok());
    assert_queue_is_clean(&fx)
}

#[test]
fn a_cancel_during_the_batch_test_lands_only_the_other_job() -> Result<()> {
    for cancelled in [0, 1] {
        let fx = Fixture::new()?;
        let runs = fx.dir.join("runs");
        // Only the run with both jobs hangs, until the cancel stops it.
        fx.config(&format!(
            "[merge]\nsandbox_tests = false\nretry_failed_test = false\n[tests]\n\
                 command = 'echo run >> {}; if [ -e one ] && [ -e two ]; then sleep 60; fi'\n",
            runs.display()
        ))?;
        let (heads, children) = queue_two(&fx, [("one", "1\n"), ("two", "2\n")])?;
        wait_until("the batch test", || runs.exists())?;
        let queue = fx.queue()?;
        for id in BATCHED {
            let state = entry_of(&queue, id).map(|entry| entry.state);
            assert_eq!(state, Some(EntryState::Testing), "{id}");
        }

        // What `Jobs::cancel` leaves on a merging job; it would also signal the child, which
        // shares this process group.
        let jobs = Jobs::new(&fx.room);
        let record = jobs.path(BATCHED[cancelled], "json")?;
        jobs.locked(|| {
            let mut job: Value = serde_json::from_slice(&fs::read(&record)?)?;
            job["status"] = json!("failed");
            job["error"] = json!("cancelled");
            atomic_write(&record, &serde_json::to_vec(&job)?)
        })?;

        let other = 1 - cancelled;
        assert_eq!(exit_code(children[other])?, 0, "the other job lands");
        assert_eq!(
            exit_code(children[cancelled])?,
            code_of(MergeState::Cancelled)
        );
        assert_eq!(fs::read_to_string(&runs)?, "run\nrun\n");
        assert_eq!(fx.head()?, heads[other]);
        assert!(!fx.landed(&heads[cancelled])?);
        let job = jobs.status(Some(&format!("id {}", BATCHED[cancelled])))?;
        assert_eq!(job["error"], "cancelled", "{job}");
        assert!(Worktree::load(&fx.room, BATCHED[cancelled]).is_ok());
        assert_queue_is_clean(&fx)?;
    }
    Ok(())
}
