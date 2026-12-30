use super::*;

/// How the wait for the turn ended.
pub(super) enum Waited {
    /// The job's entry is the first one, and this process works on it.
    Turn(Turn),
    /// Its batch saved a repair for it.
    Repair,
    /// The job was cancelled and its entry removed.
    Cancelled,
    /// Another process landed the job, in a batch or as a recovery, and recorded this outcome.
    Landed(Box<MergeOutcome>),
}

/// Waits until `mine`, the entry of this process's job with the sealed commit `commit`, is the
/// head entry. While holding the turn it recovers dead holders in front of it. The first entry's
/// process can meanwhile test and land this job in a batch with its own.
pub(super) fn wait_turn(
    queue: &Queue,
    room: &Room,
    mine: &Path,
    commit: &str,
    jobs: &Jobs,
    cancel: &Cancel<'_>,
) -> Result<Waited> {
    let recorded = || {
        jobs.recorded_landing(cancel.id)
            .filter(|outcome| outcome.head.as_deref() == Some(commit))
            .map(|outcome| Waited::Landed(Box::new(outcome)))
    };
    let mut behind = None;
    let mut recovered_repairs = false;
    loop {
        let state = match read_entry(mine) {
            // A landing is recorded before the entry goes.
            Ok(None) => {
                if let Some(landed) = recorded() {
                    return Ok(landed);
                }
                if cancel.requested() {
                    return Ok(Waited::Cancelled);
                }
                if jobs
                    .batch_repair(cancel.id)
                    .is_some_and(|repair| repair.answer.is_none())
                {
                    return Ok(Waited::Repair);
                }
                bail!("the job's merge queue entry {} disappeared", mine.display());
            }
            Ok(Some(entry)) => entry.state,
            Err(_) => EntryState::Queued,
        };
        // While a batch lands the job, the cancel waits for how that ends.
        if cancel.requested() && queue.withdraw(mine)? {
            return Ok(recorded().unwrap_or(Waited::Cancelled));
        }
        if let Some(turn) = queue.try_turn()? {
            queue.verify_room(room)?;
            // A dead owner's batch says what its entries mean, so it goes before any of them.
            batch::recover(queue, &turn, room)?;
            if jobs
                .batch_repair(cancel.id)
                .is_some_and(|repair| repair.answer.is_none())
                && !cancel.requested()
            {
                return Ok(Waited::Repair);
            }
            if !recovered_repairs {
                restart_repairs(queue, room, cancel.id);
                recovered_repairs = true;
            }
            loop {
                if !mine.try_exists()? {
                    break;
                }
                let Some((head, _)) = queue.first()? else {
                    break;
                };
                let head = &head;
                if head == mine {
                    return Ok(Waited::Turn(turn));
                }
                match read_entry(head) {
                    // Removed between the listing and the read.
                    Ok(None) => continue,
                    // Try again later: the entry may be valid and its owner alive.
                    Err(error) if keep_unreadable(head, &error) => break,
                    Err(_) => {
                        // A corrupt entry would block the queue forever.
                        queue.remove(head)?;
                        continue;
                    }
                    Ok(Some(entry)) => {
                        let location = match entry.room.path(head) {
                            Ok(location) => location,
                            Err(_)
                                if jobs::same_process(
                                    entry.pid,
                                    jobs::birth_here(entry.birth, entry.boot),
                                ) =>
                            {
                                break;
                            }
                            Err(_) => {
                                // A vanished room with no live runner must not stall the FIFO.
                                queue.remove(head)?;
                                continue;
                            }
                        };
                        if entry.holder_alive(&location) {
                            break;
                        }
                        recover(queue, &turn, head, entry, &location)?;
                    }
                }
                if cancel.requested() {
                    break;
                }
            }
            drop(turn);
        }
        if state != EntryState::Queued {
            // In a batch: the process that tests it writes the phase.
            behind = None;
            thread::sleep(POLL);
            continue;
        }
        let blocker = queue
            .first()
            .ok()
            .flatten()
            .filter(|(head, _)| head != mine)
            .and_then(|(_, entry)| entry)
            .map(|entry| entry.id);
        if behind != blocker {
            let phase = blocker
                .as_ref()
                .map_or_else(|| "queued".into(), |id| format!("queued behind {id}"));
            if jobs.set_phase(cancel.id, &phase).is_ok() {
                behind = blocker;
            }
        }
        thread::sleep(POLL);
    }
}

fn restart_repairs(queue: &Queue, room: &Room, waiting: &str) {
    if let Err(error) = Jobs::new(room).recover_batch_repairs(room, |id| queue.has_entry(room, id))
    {
        MergeLog::new(room, waiting).line(format!("could not recover pending repairs: {error:#}"));
    }
}

/// Whether the entry at `path`, which [`read_entry`] failed on with `error`, stays queued: after
/// an I/O error, and when it does not parse, for instance with a state of a newer version, but
/// names a holder that is alive.
fn keep_unreadable(path: &Path, error: &anyhow::Error) -> bool {
    /// What it takes to check the holder of an entry.
    #[derive(Deserialize)]
    struct Holder {
        room: EntryRoom,
        id: String,
        pid: u32,
        birth: Option<u64>,
        #[serde(default)]
        boot: Option<u64>,
    }

    if error.is::<io::Error>() {
        return true;
    }
    let Ok(bytes) = fs::read(path) else {
        return true;
    };
    let Ok(holder) = serde_json::from_slice::<Holder>(&bytes) else {
        return false;
    };
    let birth = jobs::birth_here(holder.birth, holder.boot);
    match holder.room.path(path) {
        Ok(room) => {
            valid_id(&holder.id)
                && jobs::runner_alive(&room.join("jobs"), &holder.id, holder.pid, birth)
        }
        Err(_) => jobs::same_process(holder.pid, birth),
    }
}

/// The outcome of work that reached the room branch before its queue process died. `unverified`
/// is why no tests ran on it.
pub(super) fn landed_before_death(unverified: Option<&str>) -> MergeOutcome {
    let mut outcome = match unverified {
        Some(reason) => MergeOutcome::new(
            MergeState::AcceptedUnverified,
            format!("Landed before the queue process died. {reason}"),
        ),
        None => MergeOutcome::new(
            MergeState::Accepted,
            "landed before the queue process died; recorded by recovery",
        ),
    };
    if unverified.is_some() {
        outcome.tests_run = Some(0);
        outcome.say_no_tests_ran();
    }
    outcome.recovered = true;
    outcome
}

/// Finishes the head entry of a process that died (section (e) of the design). Called with the
/// turn held. The entry is gone afterwards; the outcome is recorded on that job.
pub(super) fn recover(
    queue: &Queue,
    turn: &Turn,
    path: &Path,
    mut entry: Entry,
    location: &Path,
) -> Result<()> {
    let mut guard = EntryGuard {
        queue,
        path: path.to_owned(),
        keep: false,
    };
    // Without its room there is nobody to report to.
    let Ok(room) = Room::open(location) else {
        return Ok(());
    };
    queue.verify_room(&room)?;
    if !valid_id(&entry.id) {
        return Ok(());
    }
    let id = entry.id.clone();
    let log = MergeLog::new(&room, &id);
    let jobs = Jobs::new(&room);
    // A previous queue entry may survive a crash between requesting another review and
    // removing the entry. Its recovery must not take over a later approval.
    if jobs.waiting_for_review(&id)
        || entry
            .approved_at
            .is_some_and(|at| jobs.review_approved_at(&id) != Some(at))
    {
        return Ok(());
    }
    // A reboot stops every queue process. That says nothing about this job, so it costs it no
    // recovery.
    let rebooted = jobs::from_earlier_boot(entry.boot);
    let seen = last_seen(path).map_or_else(String::new, |time| format!(", last seen alive {time}"));
    let why = recorded_end(room.path(), &id, entry.pid)
        .map_or_else(String::new, |why| format!("; recorded: {why}"));
    log.line(format!(
        "the queue process {} {} with this entry in state {}{seen}{why}; recovering",
        entry.pid,
        if rebooted {
            "was stopped by a reboot"
        } else {
            "died"
        },
        entry.state.as_str()
    ));
    let record = |mut outcome: MergeOutcome| {
        outcome.source = entry.source.clone();
        log.line(format!(
            "recovered outcome: {}{}",
            outcome.state.as_str(),
            outcome
                .reason
                .as_deref()
                .map(|reason| format!(": {reason}"))
                .unwrap_or_default()
        ));
        if let Err(error) = jobs.record_merge(&id, outcome.to_value()) {
            log.line(format!(
                "could not record the outcome on the job: {error:#}"
            ));
        }
        crate::workspace::build_cache::release(&room, &id);
    };
    // `roomia merge retry` has an entry of its own behind this one. Running both would test the
    // job twice, and the second would find its checkout gone.
    let taken_over = jobs.merge_taken_over(&id, entry.pid, entry.birth);
    // The leader can close, acknowledge or dismiss the job after its process died (#343), also
    // while this recovery runs. Its record stays as the leader left it and nothing lands.
    let closed = jobs::closed_record(room.path(), &id);
    let drop_closed = || {
        log.line("dropped the dead entry; the leader already closed or dismissed this job");
        crate::workspace::build_cache::release(&room, &id);
    };

    if entry.state == EntryState::Resolving {
        let mut reason =
            "the merge runner stopped during conflict resolution; nothing landed".to_owned();
        let worktree = Worktree::load(&room, &id).ok();
        if let Some(worktree) = &worktree
            && let Some(parent) = &entry.tested_parent
            && let Err(error) = worktree
                .verify_git()
                .and_then(|()| abort_conflict(&worktree.path, &entry.head, parent))
        {
            reason.push_str(&format!("; could not abort the conflict merge: {error:#}"));
        }
        if taken_over {
            log.line(reason);
            return Ok(());
        }
        if closed {
            log.line(reason);
            drop_closed();
            return Ok(());
        }
        let mut outcome = MergeOutcome::new(MergeState::Conflict, reason);
        outcome.recovery = worktree.as_ref().map(Worktree::recovery);
        outcome.head = Some(entry.head.clone());
        outcome.conflicts = entry.resolution.clone().unwrap_or_default();
        outcome.log = Some(log.path.clone());
        outcome.recovered = true;
        record(outcome);
        return Ok(());
    }

    // Check the queue candidate itself. An ancestor job head alone could be a manual merge.
    if entry.state == EntryState::Landing
        && let Some(candidate) = entry.candidate.as_ref().and_then(Candidate::commit)
        && on_branch(&room, entry.target(), candidate).unwrap_or(false)
    {
        // It died between recording the landing and removing the entry.
        if jobs
            .finished_landing(&id)
            .is_some_and(|done| done.to.as_deref() == Some(candidate))
        {
            return Ok(());
        }
        let mut outcome = landed_before_death(entry.unverified.as_deref());
        outcome.head = Some(entry.head.clone());
        outcome.from = entry.tested_parent.clone();
        outcome.to = entry
            .candidate
            .as_ref()
            .and_then(Candidate::commit)
            .map(str::to_owned);
        outcome.log = Some(log.path.clone());
        match Worktree::load(&room, &id) {
            Ok(worktree) => {
                clean_up_landed(&room, &worktree, &id, &log, &entry.head, &mut outcome);
            }
            Err(error) => {
                outcome.warning = Some(format!("could not remove the job worktree: {error:#}"));
            }
        }
        record(outcome);
        return Ok(());
    }

    if taken_over {
        log.line("dropped the dead entry; a retry merges this job");
        return Ok(());
    }
    if closed {
        drop_closed();
        return Ok(());
    }
    let previous = previous_outcome(&jobs, &id, entry.state.as_str());
    if let Some(landing) = landed_outside::detect(
        &room,
        &id,
        &entry.head,
        entry.source.as_ref(),
        Some(&previous),
    ) {
        let mut outcome = landing.outcome(&entry.head);
        outcome.recovered = true;
        outcome.log = Some(log.path.clone());
        record(outcome);
        return Ok(());
    }

    let mut pending = match PendingMerge::load(&room, &id) {
        Ok(pending) if rebooted || entry.recovered < MAX_RECOVERIES => pending,
        Ok(pending) => {
            let mut outcome = MergeOutcome::new(
                MergeState::Blocked,
                "the merge queue process died again while handling this job; not retried",
            );
            outcome.recovered = true;
            outcome.head = Some(pending.head.clone());
            outcome.recovery = Some(pending.worktree.recovery());
            outcome.log = Some(log.path.clone());
            record(outcome);
            return Ok(());
        }
        Err(error) => {
            let mut outcome = MergeOutcome::new(
                MergeState::Blocked,
                format!(
                    "the merge queue process died and the job worktree cannot be reattached: \
                     {error:#}"
                ),
            );
            outcome.recovered = true;
            outcome.head = Some(entry.head.clone());
            outcome.log = Some(log.path.clone());
            record(outcome);
            return Ok(());
        }
    };

    // Run it again, now owned by this process.
    let original = (entry.pid, entry.birth, entry.boot, entry.recovered);
    let pid = process::id();
    let birth = jobs::process_birth(pid);
    entry.room = EntryRoom::for_room(&room)?;
    entry.pid = pid;
    entry.birth = birth;
    entry.boot = jobs::current_boot();
    entry.recovered += u32::from(!rebooted);
    entry.state = EntryState::Queued;
    entry.candidate = None;
    entry.tested_parent = None;
    entry.unverified = None;
    // The entry keeps the commit it was queued with: `run_entry` compares the checkout with it.
    entry.source = Some(pending.worktree.merge_source());
    write_entry(path, &entry)?;
    // Running the job again tests and lands it under this turn.
    let _awake = crate::power::keep_awake(room.path(), |line| log.line(line));
    // This process owns the entry now, also for what is recorded about its end.
    also_watch(&room, &id);
    let _beat = heartbeat(path.to_owned());
    // A cancellation signal for this process belongs to its own job, not to the adopted one.
    let cancel = Cancel {
        room: room.path(),
        id: &id,
        own: false,
    };
    // `run_entry` asks the review rule about an earlier conflict resolution only after a counted
    // recovery, so after a reboot it is asked here.
    let recheck = rebooted && entry.resolution.is_some();
    let mut step = Step {
        room: &room,
        pending: &mut pending,
        log: &log,
        cancel: &cancel,
        turn,
        path,
        entry,
        partners: Vec::new(),
        resolve: &adapter::resolve_merge_conflict,
    };
    if step.entry.must_test && step.entry.part.is_some() {
        match run_batch(queue, turn, &mut step, &jobs) {
            Ok(Batched::Landed(_)) => return Ok(()),
            Ok(Batched::Again) | Err(_) => {
                // A further split leaves the entry to be picked up in its new position. A batch
                // record left by an error also needs to keep its entries for replay.
                guard.keep = true;
                queue.rewrite(path, |entry| {
                    (entry.pid, entry.birth, entry.boot, entry.recovered) = original;
                    true
                })?;
                batch::recover(queue, turn, &room)?;
                restart_repairs(queue, &room, &id);
                return Ok(());
            }
            Ok(Batched::No) => {}
        }
    }
    let review = if recheck {
        step.adopt_head(&jobs, &jobs.declared_paths(&id), true)
    } else {
        Ok(None)
    };
    let outcome = match review {
        Ok(None) => run_entry(step),
        Ok(Some(review)) => Ok(review),
        Err(error) => Err(error),
    };
    // A retry can start while this run is under way and waits behind it. Recording a failure
    // here would close the job as blocked, and it would stay so after the retry lands it.
    let landed = outcome.as_ref().is_ok_and(|done| done.state.landed());
    if !landed && jobs.merge_taken_over(&id, pid, birth) {
        let why = match &outcome {
            Ok(outcome) => format!(
                "{}: {}",
                outcome.state.as_str(),
                outcome.reason.as_deref().unwrap_or("no reason given")
            ),
            Err(error) => format!("{error:#}"),
        };
        log.line(format!(
            "the recovery did not land ({why}); a retry merges this job"
        ));
        return Ok(());
    }
    if !landed && jobs::closed_record(room.path(), &id) {
        drop_closed();
        return Ok(());
    }
    finish(&jobs, &log, &pending, &cancel, outcome, true);
    drop(guard);
    Ok(())
}

#[cfg(test)]
#[cfg(unix)]
mod tests;
