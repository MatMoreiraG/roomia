use super::*;

/// The queued jobs that can share the test run of the first one, and the commit that lands all.
struct FoundBatch {
    partners: Vec<Partner>,
    policy: RoomPolicy,
    /// The room head the commit is built on.
    parent: String,
    commit: String,
}

/// Whether the job can land in a batch exactly as it was queued. One that cannot loses nothing:
/// its own turn says what is wrong with it. `Some` says why it cannot.
fn unfit_for_batch(
    room: &Room,
    jobs: &Jobs,
    entry: &Entry,
    pending: &PendingMerge,
) -> Result<Option<&'static str>> {
    let (id, worktree) = (&entry.id, &pending.worktree);
    let why = if entry.alone || jobs.merges_alone(id) {
        "it must merge alone"
    } else if jobs::cancelled_record(room.path(), id) || jobs::closed_record(room.path(), id) {
        "it was cancelled or closed"
    } else if jobs.merge_taken_over(id, entry.pid, entry.birth) {
        "another process took over its merge"
    } else if jobs.recorded_landing(id).is_some() {
        "its landing is already recorded"
    } else if jobs.review_approved_at(id) != entry.approved_at {
        "its review approval changed"
    } else if pending.head != entry.head || worktree.sealed_head()? != entry.head {
        "its commit changed since it was queued"
    } else if jobs.needs_merge_review(id, pending)? {
        "it needs a review before it merges"
    } else if worktree.ensure_no_untracked_files(&[]).is_err() {
        "its checkout has untracked files"
    } else if worktree.fixture_only_change()?.is_some() {
        "it changes only test fixtures"
    } else {
        return Ok(None);
    };
    Ok(Some(why))
}

/// Collects the entries right behind the first one that can share its test run, in queue order,
/// without changing anything about them; none while `[merge] batch` is off. It stops at the first
/// that does not fit: taking a later one would pass over a job that has waited longer. All come
/// from the same room, whose settings and test commands then hold for each of them.
fn find_batch(queue: &Queue, step: &Step<'_>, jobs: &Jobs) -> Result<Option<FoundBatch>> {
    let room = step.room;
    let line = queue.line()?;
    let mut behind = line
        .iter()
        .skip_while(|path| *path != step.path)
        .skip(1)
        .peekable();
    if step.cancel.requested() {
        return Ok(None);
    }
    let policy = RoomPolicy::load(room.path())?;
    if !policy.merge.batch {
        return Ok(None);
    }
    let none = |why: &str| {
        step.log.line(format!("no batch: {why}"));
        Ok(None)
    };
    if behind.peek().is_none() {
        return none("no other job is queued behind this one");
    }
    let parent = project_head(room)?;
    if let Some(why) = unfit_for_batch(room, jobs, &step.entry, step.pending)? {
        return none(&format!("this job cannot join one: {why}"));
    }
    let worktree = &step.pending.worktree;
    let target = worktree.merge_source().target;
    if landed_outside::branch_head(&room.workspace(), &target).as_ref() != Some(&parent) {
        return none(&format!(
            "the target branch {target} is not at the room's HEAD"
        ));
    }
    if policy.merge.land_when_dirty == LandWhenDirty::Never
        && !worktree.main_dirty_paths()?.is_empty()
    {
        return none("the room checkout has uncommitted changes and land_when_dirty is never");
    }
    let mut partners = Vec::new();
    let mut commit = None;
    for path in behind.take(batch::MAX_MEMBERS - 1) {
        match next_member(step, jobs, path, &partners, &target, &parent) {
            Ok(Ok((partner, merged))) => {
                partners.push(partner);
                commit = Some(merged);
            }
            Ok(Err(why)) => {
                step.log.line(why);
                break;
            }
            // The jobs before it can still share a run.
            Err(error) => {
                step.log.line(format!(
                    "no batch with entry {}: {error:#}",
                    file_name(path)
                ));
                break;
            }
        }
    }
    Ok(commit.map(|commit| FoundBatch {
        partners,
        policy,
        parent,
        commit,
    }))
}

/// The job of the entry at `path` when it fits behind the first one and `partners`, with the
/// commit on `parent` that lands them all, else the merge log line that says why not.
fn next_member(
    step: &Step<'_>,
    jobs: &Jobs,
    path: &Path,
    partners: &[Partner],
    target: &str,
    parent: &str,
) -> Result<std::result::Result<(Partner, String), String>> {
    let (room, own) = (step.room, &step.entry);
    let Some(entry) = read_entry(path)? else {
        return Ok(Err(format!(
            "no batch with entry {}: it left the queue",
            file_name(path)
        )));
    };
    let no = |why: &str| Ok(Err(format!("no batch with job {}: {why}", entry.id)));
    if entry.state != EntryState::Queued {
        return no("it is not waiting in the queue");
    }
    if entry.recovered > 0 {
        return no("its entry was recovered from a dead process");
    }
    if !valid_id(&entry.id)
        || entry.id == own.id
        || partners.iter().any(|other| other.entry.id == entry.id)
    {
        return no("its job id is invalid or already in the batch");
    }
    if entry.part != own.part {
        return no("it is in another part of a failed batch");
    }
    if entry.room.path(path)? != room.path() {
        return no("it comes from another room");
    }
    if !entry.holder_alive(room.path()) && !(entry.must_test && entry.part.is_some()) {
        return no("its queue process is not running");
    }
    let pending = PendingMerge::new(Worktree::load(room, &entry.id)?, entry.head.clone());
    if pending.worktree.merge_source().target != target {
        return no("it targets another branch");
    }
    if let Some(why) = unfit_for_batch(room, jobs, &entry, &pending)? {
        return no(why);
    }
    let mut members = vec![(&step.pending.worktree, own.head.as_str())];
    members.extend(partners.iter().map(Partner::sealed));
    members.push((&pending.worktree, entry.head.as_str()));
    let Some(commit) = workspace::batch_candidate(parent, &members)? else {
        return no("it does not merge cleanly with what is before it, or one of them adds nothing");
    };
    let partner = Partner {
        pending,
        path: path.to_owned(),
        log: MergeLog::new(room, &entry.id),
        entry,
    };
    Ok(Ok((partner, commit)))
}

/// What [`run_batch`] did with the first entry.
pub(super) enum Batched {
    /// There is no batch: the entry is worked on alone, still in this turn.
    No,
    /// The batch landed, and every job in it has its outcome.
    Landed(Box<MergeOutcome>),
    /// The batch did not land. Its jobs are back in the queue, marked with how each goes on, and
    /// another one may be first now.
    Again,
}

/// Tests the first entry together with those behind it that fit and lands them as one merge
/// commit (#350). When the tests fail, the entries say what follows: the job the failure points to
/// goes to its agent for a fix round (#339), or without `[check]` is tested by itself after the
/// others, which stay together; without such a job the batch is cut in half. After any other end
/// each job merges alone. An error means the queue could not be put in order again.
pub(super) fn run_batch(
    queue: &Queue,
    turn: &Turn,
    step: &mut Step<'_>,
    jobs: &Jobs,
) -> Result<Batched> {
    let started = find_batch(queue, step, jobs).and_then(|found| {
        let Some(found) = found else {
            return Ok(None);
        };
        let mut members = vec![batch::Member::new(step.path, &step.entry, step.pending)?];
        for partner in &found.partners {
            members.push(batch::Member::new(
                &partner.path,
                &partner.entry,
                &partner.pending,
            )?);
        }
        let running = batch::Batch::create(step.room, queue, turn, &found.parent, members)?;
        Ok(Some((running, found)))
    });
    let (mut running, found) = match started {
        Ok(Some(started)) => started,
        Ok(None) => return Ok(Batched::No),
        Err(error) => {
            step.log
                .line(format!("no batch with the next jobs: {error:#}"));
            return Ok(Batched::No);
        }
    };
    let FoundBatch {
        partners,
        policy,
        parent,
        commit,
    } = found;
    step.partners = partners;
    let names = job_list(&step.ids());
    step.line(format!(
        "batch of {names} on {parent}: merge commit {commit}"
    ));
    step.phase("merging");
    match test_and_land(&mut running, step, &policy, &parent, &commit) {
        Ok(BatchRun::Landed(tested, landed)) => {
            let outcome = record_batch(running, step, jobs, &policy, &tested, &landed);
            return Ok(Batched::Landed(Box::new(outcome)));
        }
        Ok(BatchRun::Failed(run)) => {
            step.line(format!(
                "the batch of {names} did not land: a test command did not pass{}",
                stop_note()
            ));
            let culprit = name_culprit(step, &run);
            let failed = policy
                .check
                .enabled
                .then(|| {
                    check::from_outcome(&run, policy.check.error_lines, policy.merge.test_timeout)
                })
                .filter(|run| matches!(run, CheckRun::Failed { .. }));
            running
                .probing(culprit::failing_cases(&run.commands))
                .split(culprit, failed)
                .inspect_err(|error| {
                    step.line(format!(
                        "the runner stops: could not put the jobs of the batch back: {error:#}{}",
                        stop_note()
                    ));
                })?;
        }
        Err(error) => {
            step.line(format!(
                "the batch of {names} did not land ({error:#}); each job is merged alone{}",
                stop_note()
            ));
            running.close().inspect_err(|error| {
                step.line(format!(
                    "the runner stops: could not put the jobs of the batch back: {error:#}{}",
                    stop_note()
                ));
            })?;
        }
    }
    Ok(Batched::Again)
}

/// Ends a merge log line with the stop signal that reached the runner, if one did. SIGKILL and
/// SIGHUP end it before it can write anything: then only its last line says how far it got.
fn stop_note() -> &'static str {
    if roomia_platform::process::stop_requested() {
        "; a stop signal (SIGINT or SIGTERM) has reached the runner"
    } else {
        ""
    }
}

/// Says in the merge logs of a batch that a panic stopped the runner while it recorded them.
struct PanicNote<'a, 'b>(&'a Step<'b>);

impl Drop for PanicNote<'_, '_> {
    fn drop(&mut self) {
        if thread::panicking() {
            self.0
                .line("the runner stops: it panicked while recording the batch");
        }
    }
}

/// How far [`test_and_land`] got.
enum BatchRun {
    Landed(Tested, workspace::Landed),
    /// The tests ran and did not pass.
    Failed(TestOutcome),
}

/// Tests the batch's `commit`, built on `parent`, and moves the room branch to it. After an error
/// or a failed run the branch does not hold it.
fn test_and_land(
    running: &mut batch::Batch<'_>,
    step: &Step<'_>,
    policy: &RoomPolicy,
    parent: &str,
    commit: &str,
) -> Result<BatchRun> {
    running.start_tests(commit)?;
    let tested = step.test(policy, commit)?;
    ensure!(
        !step.stopped(),
        "one of the jobs was cancelled or closed, or left the queue"
    );
    let tested = match tested {
        Tested::Ran { run, .. } if !run.is_passed() => return Ok(BatchRun::Failed(run)),
        tested => tested,
    };
    let unverified = match &tested {
        Tested::Ran { .. } => None,
        Tested::Unverified(reason) => Some(reason.as_str()),
        Tested::Unavailable(reason) => bail!("{reason}"),
        Tested::Nothing => bail!("there was nothing to test"),
    };
    if policy.merge.land_when_dirty == LandWhenDirty::Never {
        let dirty = step.pending.worktree.main_dirty_paths()?;
        ensure!(
            dirty.is_empty(),
            "land_when_dirty = \"never\" and the room checkout has uncommitted changes: {}",
            dirty.join(", ")
        );
    }
    running.start_landing(unverified)?;
    let mut members = vec![(&step.pending.worktree, step.entry.head.as_str())];
    members.extend(step.partners.iter().map(Partner::sealed));
    let target = step.pending.worktree.merge_source().target;
    let landed = match Worktree::land_batch(step.room, &members, commit, &step.turn.lock.0) {
        Ok(landed) => landed,
        // Git can report a failure after it moved the branch. What landed is never taken back.
        // The room checkout can be elsewhere, also on this very commit, so only the branch counts.
        Err(error) if on_branch(step.room, &target, commit)? => {
            step.line(format!("the batch landed, but Git reported: {error}"));
            workspace::Landed {
                from: parent.to_owned(),
                to: commit.to_owned(),
            }
        }
        Err(error) => bail!("{error}"),
    };
    Ok(BatchRun::Landed(tested, landed))
}

/// The job of a failed batch the test output points to, by its position, and what points at it
/// (#350). Every merge log of the batch gets that, or why it points to none. It is no proof: a
/// match only means that the job changed the file.
fn name_culprit(step: &Step<'_>, run: &TestOutcome) -> Option<(usize, String)> {
    let mut pending = vec![&*step.pending];
    pending.extend(step.partners.iter().map(|partner| &partner.pending));
    match batch_culprit(step.room, &pending, run) {
        Ok(Culprit::Member { index, why }) => {
            let id = step.ids()[index];
            step.line(format!("the failure points to job {id}: {why}"));
            Some((index, why))
        }
        Ok(Culprit::Unknown(why)) => {
            step.line(format!("the failure points to no single job: {why}"));
            None
        }
        Err(error) => {
            step.line(format!(
                "could not tell which job broke the batch: {error:#}"
            ));
            None
        }
    }
}

/// The [`culprit`] reading of a batch's test run; `jobs` are the batch's members in order.
fn batch_culprit(room: &Room, jobs: &[&PendingMerge], run: &TestOutcome) -> Result<Culprit> {
    let mut members = Vec::new();
    for pending in jobs {
        let worktree = &pending.worktree;
        members.push(culprit::Member {
            files: worktree.changed_paths(&pending.head)?,
            tests: culprit::added_tests(&worktree.rust_diff(&pending.head)?),
        });
    }
    // The test step let go of the checkout; it still holds the batch's commit.
    let checkout = workspace::integration_checkout(room)?;
    let root = |folder: &Path| test_runner::cargo_root(checkout.path(), folder);
    Ok(culprit::find_culprit(
        &run.commands,
        checkout.path(),
        root,
        &members,
    ))
}

/// Gives every job of a landed batch its outcome and removes their checkouts and entries. The
/// work is on the room branch, so no error here may turn into a failed merge: whatever could not
/// be saved stays in the batch record, and the next process with the turn records it.
fn record_batch(
    mut running: batch::Batch<'_>,
    step: &Step<'_>,
    jobs: &Jobs,
    policy: &RoomPolicy,
    tested: &Tested,
    landed: &workspace::Landed,
) -> MergeOutcome {
    let _panic = PanicNote(step);
    step.line(format!(
        "landed {} -> {}{}",
        landed.from,
        landed.to,
        stop_note()
    ));
    let note = |result: Result<()>| {
        if let Err(error) = result {
            step.line(format!(
                "could not finish the batch record: {error:#}; the next merge does"
            ));
        }
    };
    note(running.landed());
    let mut settle = |id: &str, path: &Path| -> Result<()> {
        ensure!(
            jobs.recorded_landing(id).is_some(),
            "the outcome of job {id} is not on its record"
        );
        running.settle(path)
    };
    let outcome = |pending: &PendingMerge, id: &str, log: &MergeLog| {
        let mut others = step.ids();
        others.retain(|other| *other != id);
        let (state, reason) = landing_after(tested);
        let reason = format!("{reason} (in one merge commit with {})", job_list(&others));
        let mut outcome = step.tested(state, reason, tested, policy);
        outcome.tested = Some(landed.to.clone());
        outcome.from = Some(landed.from.clone());
        outcome.to = Some(landed.to.clone());
        outcome.batch = others.into_iter().map(str::to_owned).collect();
        let (worktree, head) = (&pending.worktree, &pending.head);
        clean_up_landed(step.room, worktree, id, log, head, &mut outcome);
        outcome
    };
    let recording = |id: &str| {
        step.line(format!(
            "recording job {id}: cleaning up and saving its outcome{}",
            stop_note()
        ));
    };
    let settled = |id: &str, result: Result<()>| match result {
        Ok(()) => step.line(format!(
            "recorded job {id} and removed its queue entry{}",
            stop_note()
        )),
        Err(error) => note(Err(error)),
    };
    for partner in &step.partners {
        let id = &partner.entry.id;
        recording(id);
        let done = outcome(&partner.pending, id, &partner.log);
        // Recording the outcome marks the job done, whether or not its own process still lives.
        let orphaned = !partner.entry.holder_alive(step.room.path());
        let cancel = partner.cancel(step.room);
        finish(
            jobs,
            &partner.log,
            &partner.pending,
            &cancel,
            Ok(done),
            orphaned,
        );
        settled(id, settle(id, &partner.path));
    }
    recording(&step.entry.id);
    let done = outcome(step.pending, &step.entry.id, step.log);
    let done = finish(
        jobs,
        step.log,
        step.pending,
        step.cancel,
        Ok(done),
        !step.cancel.own,
    );
    settled(&step.entry.id, settle(&step.entry.id, step.path));
    note(running.close());
    step.line(format!("finished recording the batch{}", stop_note()));
    done
}

#[cfg(test)]
#[cfg(unix)]
mod tests;
