use super::*;
use roomia_i18n::t;
use std::time::Instant;

const PARENT_WAIT_CAP: Duration = Duration::from_secs(3600);

pub(super) type ResolveConflict<'a> = dyn Fn(&Room, &str, &MergePolicy, &str) -> Result<()> + 'a;

pub(super) fn process_with(
    room: &Room,
    jobs: &Jobs,
    id: &str,
    mut pending: PendingMerge,
    resolve: &ResolveConflict<'_>,
) -> MergeOutcome {
    process_pending(room, jobs, id, &mut pending, resolve)
}

pub(super) fn process_pending(
    room: &Room,
    jobs: &Jobs,
    id: &str,
    pending: &mut PendingMerge,
    resolve: &ResolveConflict<'_>,
) -> MergeOutcome {
    let log = MergeLog::new(room, id);
    let cancel = Cancel {
        room: room.path(),
        id,
        own: true,
    };
    match queue_and_run(
        room,
        jobs,
        pending,
        &log,
        &cancel,
        resolve,
        Instant::now() + PARENT_WAIT_CAP,
    ) {
        Ok(outcome) => outcome,
        // The recovery of this job's dead process can land the work and remove the checkout
        // before a retry is queued. The landing stands; the missing checkout is no failure.
        Err(error) => jobs
            .finished_landing(id)
            .unwrap_or_else(|| finish(jobs, &log, pending, &cancel, Err(error), false)),
    }
}

fn queue_and_run(
    room: &Room,
    jobs: &Jobs,
    pending: &mut PendingMerge,
    log: &MergeLog,
    cancel: &Cancel<'_>,
    resolve: &ResolveConflict<'_>,
    parent_deadline: Instant,
) -> Result<MergeOutcome> {
    let id = cancel.id;
    ensure!(valid_id(id), "invalid job id {id:?}");
    let queue = loop {
        if asks_for_review(room, jobs, id, &pending.worktree)?
            && jobs.request_merge_review(id, pending, None)?
        {
            return Ok(review_outcome(jobs, id, pending));
        }
        let queue = Queue::locate(room)?;
        // A job that changed nothing has nothing to wait for or test (#350). One that left a
        // queue entry behind goes through the queue, so that its recovery cannot overwrite this
        // outcome.
        if pending
            .worktree
            .sealed_paths(&pending.head)
            .is_ok_and(|changed| changed.is_empty())
            && !queue.has_entry(room, id)?
        {
            let outcome = finish_unchanged(room, jobs, id, pending, log, cancel);
            return Ok(finish(jobs, log, pending, cancel, outcome, false));
        }
        match wait_parents(room, jobs, &pending.worktree, log, cancel, parent_deadline)? {
            Parents::Landed => break queue,
            Parents::TimedOut(reason) => {
                let outcome = MergeOutcome::new(MergeState::Parked, reason);
                return Ok(finish(jobs, log, pending, cancel, Ok(outcome), false));
            }
            Parents::Stopped => {
                if let Some(outcome) = jobs.finished_landing(id) {
                    return Ok(outcome);
                }
                let outcome = MergeOutcome::new(
                    MergeState::Cancelled,
                    "cancelled while waiting for the job it started from; nothing landed",
                );
                return Ok(finish(jobs, log, pending, cancel, Ok(outcome), false));
            }
            // The replayed commit starts over: the review rule reads it like any sealed head.
            Parents::Ended { onto, dropped } => {
                if let Some(outcome) = replay_patch(jobs, id, pending, log, &onto, dropped)? {
                    return Ok(finish(jobs, log, pending, cancel, Ok(outcome), false));
                }
            }
        }
    };
    let policy = RoomPolicy::load(room.path())?;
    // A retained entry goes through recovery first. Also leave an outside landing to the queue,
    // which knows how to record it and keep the job's deliverables.
    if !policy.tests.quick.is_empty() && !queue.has_entry(room, id)? {
        let source = pending.worktree.merge_source();
        if landed_outside::detect(room, id, &pending.head, Some(&source), None).is_none()
            && let Some(outcome) = quick_before_queue(room, pending, log, cancel, &policy)?
        {
            return Ok(finish(jobs, log, pending, cancel, Ok(outcome), false));
        }
    }
    let pid = process::id();
    let mut entry = Entry {
        room: EntryRoom::for_room(room)?,
        id: id.into(),
        pid,
        birth: jobs::process_birth(pid),
        boot: jobs::current_boot(),
        approved_at: jobs.review_approved_at(id),
        state: EntryState::Queued,
        candidate: None,
        tested_parent: None,
        unverified: None,
        head: pending.head.clone(),
        source: Some(pending.worktree.merge_source()),
        resolution: None,
        recovered: 0,
        alone: jobs.merges_alone(id),
        part: None,
        blamed: None,
        must_test: jobs.batch_repair(id).is_some(),
        probe: None,
    };
    let path = queue.append(room, &entry)?;
    let mut guard = EntryGuard {
        queue: &queue,
        path: path.clone(),
        keep: false,
    };
    let _beat = heartbeat(path.clone());
    log.line(format!("queued as {}", file_name(&path)));
    // A job that needed no review enters the queue here; this records that stage. A job
    // without a record has none.
    let _ = jobs.set_phase(id, "queued");
    // Each pass after the first follows a batch that did not land. Such a batch leaves every job
    // in it to merge alone or in a smaller part, so the passes end.
    loop {
        let turn = match wait_turn(&queue, room, &path, &entry.head, jobs, cancel)? {
            Waited::Turn(turn) => turn,
            Waited::Repair => {
                return Ok(MergeOutcome::new(
                    MergeState::TestsFailed,
                    "the batch failed and the job is waiting for its agent to repair it",
                ));
            }
            Waited::Landed(outcome) => {
                log.line("another queue process landed and recorded this job");
                return Ok(*outcome);
            }
            Waited::Cancelled => {
                let previous = previous_outcome(jobs, id, entry.state.as_str());
                let outcome = landed_outside::detect(
                    room,
                    id,
                    &entry.head,
                    entry.source.as_ref(),
                    Some(&previous),
                )
                .map(|landing| landing.outcome(&entry.head))
                .unwrap_or_else(|| {
                    MergeOutcome::new(
                        MergeState::Cancelled,
                        "cancelled while waiting in the merge queue; nothing landed",
                    )
                });
                return Ok(finish(jobs, log, pending, cancel, Ok(outcome), false));
            }
        };
        // Released with the turn, on every way out of this pass.
        let _awake = crate::power::keep_awake(room.path(), |line| log.line(line));
        log.line("first in the queue");
        // Recovering the entry of this job's dead process can show that its work had landed.
        if let Some(outcome) = jobs.finished_landing(id) {
            return Ok(outcome);
        }
        // A batch it was in may have failed meanwhile, which its entry says.
        match read_entry(&path) {
            Ok(Some(current)) => {
                entry.alone |= current.alone;
                entry.part = current.part;
                entry.blamed = current.blamed;
                entry.must_test |= current.must_test;
                entry.probe = current.probe;
            }
            // A batch could not mark this entry, so it would be formed again and again.
            _ => entry.alone = true,
        }
        let mut step = Step {
            room,
            pending: &mut *pending,
            log,
            cancel,
            turn: &turn,
            path: &path,
            entry: entry.clone(),
            partners: Vec::new(),
            resolve,
        };
        match run_batch(&queue, &turn, &mut step, jobs) {
            Ok(Batched::Landed(outcome)) => return Ok(*outcome),
            // Another job may be next now, so the turn goes free.
            Ok(Batched::Again) => continue,
            Ok(Batched::No) => {}
            Err(error) => {
                // Recovery needs the entry, but this call is over even if its process (e.g.
                // the MCP server) lives on. Keep any split marks already written to disk.
                guard.keep = true;
                let released = queue.rewrite(&path, |entry| {
                    entry.pid = 0;
                    entry.birth = None;
                    entry.must_test = true;
                    true
                });
                let error = match released {
                    Ok(_) => error,
                    Err(release) => error.context(
                        t(
                            "merge.release_entry_failed",
                            "Could not release the queue entry. {error}",
                        )
                        .replace("{error}", &format!("{release:#}")),
                    ),
                };
                // While we still hold the turn, finish blocking the job. Otherwise recovery
                // could mistake the live process on a still-merging job for a retry.
                let outcome = finish(jobs, log, pending, cancel, Err(error), false);
                if let Err(error) = jobs.finish_merge(id, false, outcome.reason.clone()) {
                    log.line(
                        t("merge.finish_failed", "Could not finish the merge. {error}")
                            .replace("{error}", &format!("{error:#}")),
                    );
                }
                return Ok(outcome);
            }
        }
        let outcome = run_entry(step);
        let outcome = finish(jobs, log, pending, cancel, outcome, false);
        // Keep the entry until its outcome has been recorded.
        drop(guard);
        return Ok(outcome);
    }
}

/// How the wait for the jobs a job started from ended.
enum Parents {
    /// The room branch holds the pinned commit of each one, or the job has none.
    Landed,
    /// The job itself was cancelled or closed.
    Stopped,
    TimedOut(String),
    /// None of those missing on the room branch will land as the job knew it.
    Ended {
        /// The room commit that showed it.
        onto: String,
        /// Those that landed nothing; the others landed with other contents.
        dropped: Vec<DroppedParent>,
    },
}

/// Waits until the room branch holds the work of every pending job this one started from (#350),
/// or until each one still missing has ended, with the reason in the job's phase. The job has no
/// queue entry meanwhile. At the deadline it parks with its original sealed commit.
fn wait_parents(
    room: &Room,
    jobs: &Jobs,
    worktree: &Worktree,
    log: &MergeLog,
    cancel: &Cancel<'_>,
    deadline: Instant,
) -> Result<Parents> {
    let parents = worktree.parents();
    if parents.is_empty() {
        return Ok(Parents::Landed);
    }
    let target = worktree.merge_source().target;
    let mut seen: Option<String> = None;
    let mut missing: Vec<Parent> = Vec::new();
    let mut shown: Option<String> = None;
    loop {
        if cancel.requested() || jobs::closed_record(cancel.room, cancel.id) {
            return Ok(Parents::Stopped);
        }
        // Read before the branch: a landing moves the branch first and is recorded after, so the
        // head read next holds the work of every parent recorded as landed here.
        let states: Vec<(&Parent, ParentState)> = parents
            .iter()
            .map(|parent| (parent, jobs.parent_state(parent)))
            .collect();
        let head = project_head(room)?;
        if seen.as_ref() != Some(&head) {
            missing = worktree
                .unlanded_parents(&head)?
                .into_iter()
                .cloned()
                .collect();
            seen = Some(head.clone());
        }
        if missing.is_empty() {
            // A job without a record has no phase.
            let _ = jobs.set_parent_wait(cancel.id, None);
            return Ok(Parents::Landed);
        }
        let mut open = None;
        let mut dropped = Vec::new();
        for (parent, state) in states {
            if !missing.contains(parent) {
                continue;
            }
            match state {
                ParentState::Open(why) => open = open.or(Some((parent, why))),
                // Git has the last word on a landing: a record can say accepted for a job that
                // was closed without one.
                ParentState::Ended { why, landed } => {
                    let reached = landed
                        .is_some_and(|commit| on_branch(room, &target, &commit).unwrap_or(false));
                    if !reached {
                        dropped.push(DroppedParent {
                            job: parent.job.clone(),
                            why: why.into(),
                        });
                    }
                }
            }
        }
        let reason = if let Some((parent, why)) = open {
            format!("waiting for job {}: {why}", parent.job)
        } else if landed_outside::branch_head(&room.workspace(), &target).as_ref() == Some(&head) {
            let _ = jobs.set_parent_wait(cancel.id, None);
            return Ok(Parents::Ended {
                onto: head,
                dropped,
            });
        } else {
            format!("waiting for the room checkout to be on {target} again")
        };
        if Instant::now() >= deadline {
            let _ = jobs.set_parent_wait(cancel.id, None);
            return Ok(Parents::TimedOut(t(
                "merge.parent_wait_timeout",
                "Timed out {reason}. The job is parked with its commit saved. Retry the merge when ready.",
            ).replace("{reason}", &reason)));
        }
        if shown.as_ref() != Some(&reason) {
            let _ = jobs.set_parent_wait(cancel.id, Some(&reason));
            log.line(&reason);
            shown = Some(reason);
        }
        thread::sleep(PARENT_POLL.min(deadline.saturating_duration_since(Instant::now())));
    }
}

/// Replays the job's own change on the room commit `onto`, without the commits of the parents it
/// started from (#350), and makes the result its sealed head. Returns the blocked outcome when
/// the change does not apply; the checkout and its commit are then untouched.
fn replay_patch(
    jobs: &Jobs,
    id: &str,
    pending: &mut PendingMerge,
    log: &MergeLog,
    onto: &str,
    dropped: Vec<DroppedParent>,
) -> Result<Option<MergeOutcome>> {
    let head = pending.head.clone();
    let base = pending.worktree.base().to_owned();
    let parents = pending
        .worktree
        .parents()
        .iter()
        .map(|parent| parent.job.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    log.line(format!("replaying {base}..{head} on {onto}"));
    match pending.worktree.replay(&head, onto, dropped)? {
        Ok(replayed) => {
            log.line(format!(
                "replayed as {replayed}; {head} stays at {} in the job's Git folder",
                workspace::BEFORE_REPLAY
            ));
            pending.head = replayed;
            // A job without a record shows no parents.
            let _ = jobs.record_parents(id, &[]);
            Ok(None)
        }
        Err(paths) => {
            let mut outcome = MergeOutcome::new(
                MergeState::Blocked,
                format!(
                    "the job started from the work of job {parents}, which is not on the room \
                     branch as it was then, and the job's own patch does not apply without it \
                     (CONFLICT in {}); nothing landed. The checkout and commit {head} are \
                     unchanged; `git diff {base} {head}` there shows the patch",
                    paths.join(", ")
                ),
            );
            outcome.conflicts = paths;
            Ok(Some(outcome))
        }
    }
}

/// Ends a job that changed no tracked file, outside the queue: keeps its deliverables and
/// removes its checkout. The room branch does not move.
fn finish_unchanged(
    room: &Room,
    jobs: &Jobs,
    id: &str,
    pending: &PendingMerge,
    log: &MergeLog,
    cancel: &Cancel<'_>,
) -> Result<MergeOutcome> {
    log.line("the job changed nothing; not entering the merge queue");
    let worktree = &pending.worktree;
    let paths = jobs.declared_paths(id);
    let deliverables = worktree.deliverable_paths(&paths)?;
    worktree.ensure_no_untracked_files(&deliverables)?;
    let previous = previous_outcome(jobs, id, EntryState::Queued.as_str());
    let source = worktree.merge_source();
    let with_note = |mut outcome: MergeOutcome| -> Result<MergeOutcome> {
        if let Some(note) = keep_deliverables(room, worktree, id, log, &deliverables)? {
            outcome.reason = outcome.reason.map(|reason| format!("{reason}; {note}"));
        }
        Ok(outcome)
    };
    if let Some(landing) =
        landed_outside::detect(room, id, &pending.head, Some(&source), Some(&previous))
    {
        return with_note(landing.outcome(&pending.head));
    }
    // A report can be the entire result of a job that changed nothing.
    let reply = jobs
        .path(id, "md")
        .ok()
        .and_then(|path| fs::read_to_string(path).ok())
        .unwrap_or_default();
    if reply.trim().is_empty() && deliverables.is_empty() {
        return Ok(MergeOutcome::new(
            MergeState::Blocked,
            "the agent returned an empty reply and changed nothing",
        ));
    }
    if cancel.requested() {
        return Ok(MergeOutcome::new(
            MergeState::Cancelled,
            "cancelled before the job finished; nothing landed",
        ));
    }
    // A retry or a salvage comes here without `park_unfinished` (#412).
    if deliverables.is_empty()
        && let Some(outcome) = unfinished_without_changes(&reply)
    {
        return Ok(outcome);
    }
    if let Some(outcome) =
        only_wrote_deliverables(room, jobs, worktree, id, log, &pending.head, &deliverables)?
    {
        return Ok(outcome);
    }
    // The branch does not move, so there is no turn to hold.
    let landed =
        worktree.land_with_deliverables(room, &Candidate::UpToDate, None, &deliverables, None);
    let landed = match landed {
        Ok(landed) => landed,
        Err(LandError::Failed(error)) => return Err(error),
        Err(LandError::Cancelled) => {
            return Ok(MergeOutcome::new(
                MergeState::Cancelled,
                "cancelled before the job finished; nothing landed",
            ));
        }
        Err(error) => {
            return Ok(MergeOutcome::new(
                MergeState::Parked,
                format!("{error}; nothing landed"),
            ));
        }
    };
    let mut outcome = with_note(MergeOutcome::new(
        MergeState::Accepted,
        "the room branch already holds the job's work",
    ))?;
    outcome.from = Some(landed.from);
    outcome.to = Some(landed.to);
    outcome.warning = kept_for_newer_work(worktree, &pending.head)
        .or_else(|| worktree.cleanup_with_deliverables(&pending.head, &deliverables));
    Ok(outcome)
}

/// The outcome of a job that changed nothing and whose `reply` says the work is unfinished
/// (#412): there is nothing to land, and it must not count as done.
pub(super) fn unfinished_without_changes(reply: &str) -> Option<MergeOutcome> {
    crate::vault::declared_unfinished(reply)
        .map(|left| MergeOutcome::new(MergeState::Blocked, format!("unfinished: {left}")))
}

/// The outcome of a job told to edit or move files outside `deliverables/` that changed
/// nothing and wrote only in there (#390): its work is missing, so it must not count as landed.
/// The written files are kept in the room and the checkout stays.
pub(super) fn only_wrote_deliverables(
    room: &Room,
    jobs: &Jobs,
    worktree: &Worktree,
    id: &str,
    log: &MergeLog,
    head: &str,
    written: &[PathBuf],
) -> Result<Option<MergeOutcome>> {
    if written.is_empty()
        || !written.iter().all(|file| file.starts_with("deliverables"))
        || !worktree.sealed_paths(head)?.is_empty()
    {
        return Ok(None);
    }
    let mut declared = jobs.declared_paths(id);
    if let Some(access) = jobs.declared_access(id) {
        declared.extend(access.edit);
        declared.extend(access.moved);
        declared.extend(access.shared);
    }
    let project = room.workspace();
    // The whole workspace names no file.
    declared.retain(|raw| {
        crate::plan::Area::parse(&project, raw).is_ok_and(|area| {
            area.parts()
                .first()
                .is_some_and(|first| first != "deliverables")
        })
    });
    declared.sort();
    declared.dedup();
    if declared.is_empty() {
        return Ok(None);
    }
    let files: Vec<String> = written
        .iter()
        .map(|file| file.display().to_string())
        .collect();
    let mut reason = format!(
        "the job did not change the declared {}; it only wrote {}, kept in {}; nothing landed",
        declared.join(", "),
        files.join(", "),
        room.deliverables().display()
    );
    if let Some(note) = keep_deliverables(room, worktree, id, log, written)? {
        reason = format!("{reason}; {note}");
    }
    let mut outcome = MergeOutcome::new(MergeState::Blocked, reason);
    outcome.send_back = outcome.reason.clone();
    Ok(Some(outcome))
}

/// The warning for a checkout that must stay after its job landed as the commit `head`, because it
/// no longer holds exactly that commit: what came later did not land, and a cleanup deletes it.
pub(super) fn kept_for_newer_work(worktree: &Worktree, head: &str) -> Option<String> {
    let why = match worktree.sealed_head() {
        Ok(now) if now == head => return None,
        Ok(now) => format!("its commit {now} is newer than the one that landed"),
        Err(error) => format!("{error:#}"),
    };
    Some(format!(
        "kept the checkout {}: {why}",
        worktree.path.display()
    ))
}

/// Removes the checkout of a job whose commit `head` just moved the room branch, once the
/// deliverables that Git ignores are in the room. The work landed, so whatever goes wrong here is
/// a warning on `outcome` and the checkout stays.
pub(super) fn clean_up_landed(
    room: &Room,
    worktree: &Worktree,
    id: &str,
    log: &MergeLog,
    head: &str,
    outcome: &mut MergeOutcome,
) {
    if let Some(warning) = kept_for_newer_work(worktree, head) {
        outcome.warning = Some(warning);
        return;
    }
    let paths = Jobs::new(room).declared_paths(id);
    let saved = worktree.landed_deliverables(&paths).and_then(|files| {
        let note = keep_deliverables(room, worktree, id, log, &files)?;
        Ok((files, note))
    });
    match saved {
        Ok((files, note)) => {
            if let Some(note) = note {
                let reason = outcome.reason.take();
                outcome.reason = reason.map(|reason| format!("{reason}; {note}"));
            }
            // It looks at the head again: copying the files left time for a newer commit.
            outcome.warning = worktree.cleanup_with_deliverables(head, &files);
        }
        Err(error) => {
            outcome.warning = Some(format!(
                "kept the checkout {}: could not save its deliverables: {error:#}",
                worktree.path.display()
            ));
        }
    }
}

/// Whether the job has no record left that could hold an outcome.
pub(super) fn record_is_gone(jobs: &Jobs, id: &str) -> bool {
    jobs.path(id, "json")
        .is_ok_and(|path| path.try_exists().is_ok_and(|exists| !exists))
}

/// Turns an error into an outcome, adds the common fields, logs and records it.
pub(super) fn finish(
    jobs: &Jobs,
    log: &MergeLog,
    pending: &PendingMerge,
    cancel: &Cancel<'_>,
    outcome: Result<MergeOutcome>,
    recovered: bool,
) -> MergeOutcome {
    finish_saved(jobs, log, pending, cancel, outcome, recovered).0
}

/// [`finish`], which also says whether the outcome is on the job. It counts as such when the job
/// has no record left to hold it.
pub(super) fn finish_saved(
    jobs: &Jobs,
    log: &MergeLog,
    pending: &PendingMerge,
    cancel: &Cancel<'_>,
    outcome: Result<MergeOutcome>,
    recovered: bool,
) -> (MergeOutcome, bool) {
    let mut outcome = outcome.unwrap_or_else(|error| {
        if cancel.requested() {
            MergeOutcome::new(
                MergeState::Cancelled,
                format!("cancelled during the merge ({error:#}); nothing landed"),
            )
        } else {
            MergeOutcome::new(MergeState::Blocked, format!("{error:#}"))
        }
    });
    if outcome.state == MergeState::WaitingForReview {
        // The review request is on the record already.
        return (outcome, true);
    }
    outcome.head = Some(pending.head.clone());
    outcome.source = Some(pending.worktree.merge_source());
    outcome.log = Some(log.path.clone());
    outcome.recovered |= recovered;
    if !outcome.state.landed() && outcome.recovery.is_none() {
        outcome.recovery = Some(pending.worktree.recovery());
    }
    log.line(format!(
        "outcome: {}{}",
        outcome.state.as_str(),
        outcome
            .reason
            .as_deref()
            .map(|reason| format!(": {reason}"))
            .unwrap_or_default()
    ));
    if let Some(warning) = &outcome.warning {
        log.line(format!("warning: {warning}"));
    }
    // The run `[check]` reads goes into the same save as the outcome. One that passed but did
    // not land (a parked merge, say) is not counted.
    let run = outcome
        .check
        .clone()
        .filter(|_| {
            outcome.state.landed()
                || matches!(
                    outcome.state,
                    MergeState::TestsFailed | MergeState::Conflict
                )
        })
        .and_then(|run| match RoomPolicy::load(cancel.room) {
            Ok(policy) => Some((policy.check, run)),
            Err(error) => {
                log.line(format!("could not count the test run: {error:#}"));
                None
            }
        });
    let saved = jobs.record_queue_run(cancel.id, outcome.to_value(), run);
    if let Err(error) = &saved {
        log.line(format!(
            "could not record the outcome on the job: {error:#}"
        ));
    }
    // #232: a job that can no longer return to its checkout drops its build output.
    crate::workspace::build_cache::release_at(cancel.room, cancel.id);
    (outcome, saved.is_ok() || record_is_gone(jobs, cancel.id))
}

#[cfg(test)]
#[cfg(unix)]
mod tests;

#[cfg(all(test, unix))]
#[test]
fn parent_deadline_parks_the_child_with_its_sealed_commit() -> Result<()> {
    use super::test_support::{Config, Fixture};
    let fx = Fixture::new()?;
    let jobs = Jobs::new(&fx.room);
    jobs.run_sync(
        "codex",
        &Config::default(),
        "parent",
        |id| {
            let parent = fx.pending(id, "seed", "changed")?;
            // Pinning imports the sealed commit from the parent's isolated checkout.
            let parents = workspace::pin_parents(&fx.room, &[id.into()], &["seed".into()], None)?;
            assert_eq!(parents.len(), 1);
            assert_eq!(parents[0].commit, parent.head);
            let child = Worktree::create_with(&fx.room, "child", None, &parents)?;
            assert_eq!(child.parents(), parents.as_slice());
            fs::write(child.path.join("own.txt"), "child")?;
            let head = child.seal("child", &["own.txt".into()])?;
            let mut pending = PendingMerge::new(child, head.clone());
            let log = MergeLog::new(&fx.room, "child");
            let cancel = Cancel {
                room: fx.room.path(),
                id: "child",
                own: true,
            };
            let outcome = queue_and_run(
                &fx.room,
                &jobs,
                &mut pending,
                &log,
                &cancel,
                &|_, _, _, _| unreachable!(),
                Instant::now(),
            )?;
            assert_eq!(outcome.state, MergeState::Parked);
            assert!(outcome.reason.unwrap().contains(id));
            assert_eq!(outcome.head.as_ref(), Some(&head));
            assert_eq!(pending.worktree.sealed_head()?, head);
            assert_eq!(fx.head()?, fx.base);
            Ok(())
        },
        |_| json!({"text":"done"}),
    )
}
