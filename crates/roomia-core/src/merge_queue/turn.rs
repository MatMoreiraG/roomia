use std::time::Instant;

use super::*;

/// The first entry, when its recovery left it in the queue.
struct Held {
    path: PathBuf,
    tries: u32,
    since: Instant,
}

impl Held {
    /// Whether it is too early to recover `head` again. The pause doubles with each try, up to
    /// about 13 s: what holds the entry can be a file that somebody has to repair.
    fn pauses(&self, head: &Path) -> bool {
        self.path == head && self.since.elapsed() < POLL * (1_u32 << self.tries.min(8))
    }
}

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
    let mut held: Option<Held> = None;
    // The entry whose room could not be located, once the merge log says so.
    let mut unplaced: Option<PathBuf> = None;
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
            recover_batch(queue, &turn, room, cancel.id, !recovered_repairs)?;
            recovered_repairs = true;
            if jobs
                .batch_repair(cancel.id)
                .is_some_and(|repair| repair.answer.is_none())
                && !cancel.requested()
            {
                return Ok(Waited::Repair);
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
                            Err(_) if entry.room.is_gone(head) => {
                                // A vanished room with no live runner must not stall the FIFO.
                                queue.remove(head)?;
                                continue;
                            }
                            // The room may be back later, and its job still needs an outcome.
                            Err(error) => {
                                if unplaced.as_ref() != Some(head) {
                                    MergeLog::new(room, cancel.id).line(format!(
                                        "waiting behind job {}, whose process died: its room \
                                         cannot be located: {error:#}",
                                        entry.id
                                    ));
                                    unplaced = Some(head.clone());
                                }
                                break;
                            }
                        };
                        if entry.holder_alive(&location)
                            || held.as_ref().is_some_and(|held| held.pauses(head))
                        {
                            break;
                        }
                        let id = entry.id.clone();
                        recover(queue, &turn, head, entry, &location)?;
                        if head.try_exists()? {
                            let tries = held
                                .take()
                                .filter(|held| held.path == *head)
                                .map_or(1, |held| held.tries.saturating_add(1));
                            // A split of its batch also leaves an entry, but only a few times.
                            if tries == 4 {
                                MergeLog::new(room, cancel.id).line(format!(
                                    "waiting behind job {id}, whose process died and cannot be \
                                     finished yet; its merge log says why"
                                ));
                            }
                            held = Some(Held {
                                path: head.clone(),
                                tries,
                                since: Instant::now(),
                            });
                            break;
                        }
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

/// Scan the waiting job's room once, and the room of any newly recovered repair every time.
/// Rooms sharing a queue have separate job records.
fn recover_batch(
    queue: &Queue,
    turn: &Turn,
    room: &Room,
    waiting: &str,
    scan_local: bool,
) -> Result<()> {
    let published = batch::recover(queue, turn, room)?;
    let restart_repairs = |target: &Room| {
        if let Err(error) =
            Jobs::new(target).recover_batch_repairs(target, |id| queue.has_entry(target, id))
        {
            MergeLog::new(room, waiting)
                .line(format!("could not recover pending repairs: {error:#}"));
        }
    };
    if scan_local
        && published
            .as_ref()
            .is_none_or(|target| target.path() != room.path())
    {
        restart_repairs(room);
    }
    if let Some(target) = published {
        restart_repairs(&target);
    }
    Ok(())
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
/// turn held. The entry goes once the outcome is recorded on that job, or when its room is gone. It
/// stays while neither is so, and after a split of its batch. An error of the recovery is an outcome
/// of the dead job, not of the one that waits behind it.
pub(super) fn recover(
    queue: &Queue,
    turn: &Turn,
    path: &Path,
    entry: Entry,
    location: &Path,
) -> Result<()> {
    let room = match Room::open(location) {
        Ok(room) => room,
        // Without its room there is nobody to report to.
        Err(_) if no_room_at(location) => return queue.remove(path),
        Err(error) => {
            MergeLog::at(location, &entry.id).line(format!(
                "the queue process {} died, and the room cannot be opened to finish this job: \
                 {error:#}; its queue entry stays",
                entry.pid
            ));
            return Ok(());
        }
    };
    // No job can have such an id, so there is no record either.
    if !valid_id(&entry.id) {
        return queue.remove(path);
    }
    let dead = entry.clone();
    let settled = recover_dead(queue, turn, path, entry, &room)
        .unwrap_or_else(|error| block_dead(&room, &dead, &error));
    if settled {
        return queue.remove(path);
    }
    // An entry that still names this process would look alive, and the queue would wait for it.
    // The boot stays this one, so that a reboot excuses only one more run.
    let pid = process::id();
    queue.rewrite(path, |entry| {
        if entry.pid != pid {
            return false;
        }
        (entry.pid, entry.birth) = (dead.pid, dead.birth);
        true
    })?;
    Ok(())
}

/// Refuses a job record that exists but cannot be read: it could not take an outcome, and it does
/// not say whether the job was approved, closed or retried.
fn ensure_readable_record(jobs: &Jobs, id: &str) -> Result<()> {
    match fs::read(jobs.path(id, "json")?) {
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes)
            .map(drop)
            .with_context(|| format!("the record of job {id} is not valid")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("reading the record of job {id}")),
    }
}

/// Whether the job waits for a review, or got another approval than the one it was queued with.
/// Its entry then says nothing any more.
fn reviewed_since(jobs: &Jobs, entry: &Entry) -> bool {
    jobs.waiting_for_review(&entry.id)
        || entry
            .approved_at
            .is_some_and(|at| jobs.review_approved_at(&entry.id) != Some(at))
}

/// Records what a recovery found on the job. Returns whether the job holds it now, or has no
/// record left to hold it.
fn save_recovered(
    room: &Room,
    jobs: &Jobs,
    log: &MergeLog,
    id: &str,
    outcome: &MergeOutcome,
) -> bool {
    log.line(format!(
        "recovered outcome: {}{}",
        outcome.state.as_str(),
        outcome
            .reason
            .as_deref()
            .map(|reason| format!(": {reason}"))
            .unwrap_or_default()
    ));
    let saved = jobs.record_merge(id, outcome.to_value());
    if let Err(error) = &saved {
        log.line(format!(
            "could not record the outcome on the job: {error:#}"
        ));
    }
    crate::workspace::build_cache::release(room, id);
    saved.is_ok() || record_is_gone(jobs, id)
}

/// Blocks the dead job whose recovery ended with `error`, unless its record already says how it
/// goes on. Returns whether its entry can go.
fn block_dead(room: &Room, dead: &Entry, error: &anyhow::Error) -> bool {
    let id = &dead.id;
    let jobs = Jobs::new(room);
    let log = MergeLog::new(room, id);
    log.line(format!("the recovery failed: {error:#}"));
    if ensure_readable_record(&jobs, id).is_err() {
        return false;
    }
    if reviewed_since(&jobs, dead)
        || jobs.merge_taken_over(id, dead.pid, dead.birth)
        || jobs::closed_record(room.path(), id)
        || jobs
            .recorded_landing(id)
            .is_some_and(|done| done.head.as_deref() == Some(dead.head.as_str()))
    {
        return true;
    }
    let mut reason = format!("the merge queue process died and its recovery failed: {error:#}");
    if dead.state == EntryState::Landing {
        reason.push_str(&format!(
            ". The process was landing the job: look for commit {} on the room branch before a \
             retry",
            dead.head
        ));
    }
    let mut outcome = MergeOutcome::new(MergeState::Blocked, reason);
    outcome.recovered = true;
    outcome.head = Some(dead.head.clone());
    outcome.source = dead.source.clone();
    outcome.recovery = Worktree::load(room, id)
        .ok()
        .map(|worktree| worktree.recovery());
    outcome.log = Some(log.path.clone());
    save_recovered(room, &jobs, &log, id, &outcome)
}

/// The work of [`recover`] in the opened room. Returns whether the entry can go: the job's record
/// says how it ended or goes on. After false the entry stays for the next look at the queue.
fn recover_dead(
    queue: &Queue,
    turn: &Turn,
    path: &Path,
    mut entry: Entry,
    room: &Room,
) -> Result<bool> {
    let id = entry.id.clone();
    let log = MergeLog::new(room, &id);
    let jobs = Jobs::new(room);
    ensure_readable_record(&jobs, &id)?;
    queue.verify_room(room)?;
    // A previous queue entry may survive a crash between requesting another review and
    // removing the entry. Its recovery must not take over a later approval.
    if reviewed_since(&jobs, &entry) {
        return Ok(true);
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
        save_recovered(room, &jobs, &log, &id, &outcome)
    };
    // `roomia merge retry` has an entry of its own behind this one. Running both would test the
    // job twice, and the second would find its checkout gone.
    let taken_over = jobs.merge_taken_over(&id, entry.pid, entry.birth);
    // The leader can close, acknowledge or dismiss the job after its process died (#343), also
    // while this recovery runs. Its record stays as the leader left it and nothing lands.
    let closed = jobs::closed_record(room.path(), &id);
    let drop_closed = || {
        log.line("dropped the dead entry; the leader already closed or dismissed this job");
        crate::workspace::build_cache::release(room, &id);
    };

    if entry.state == EntryState::Resolving {
        let mut reason =
            "the merge runner stopped during conflict resolution; nothing landed".to_owned();
        let worktree = Worktree::load(room, &id).ok();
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
            return Ok(true);
        }
        if closed {
            log.line(reason);
            drop_closed();
            return Ok(true);
        }
        let mut outcome = MergeOutcome::new(MergeState::Conflict, reason);
        outcome.recovery = worktree.as_ref().map(Worktree::recovery);
        outcome.head = Some(entry.head.clone());
        outcome.conflicts = entry.resolution.clone().unwrap_or_default();
        outcome.log = Some(log.path.clone());
        outcome.recovered = true;
        return Ok(record(outcome));
    }

    // Check the queue candidate itself. An ancestor job head alone could be a manual merge.
    if entry.state == EntryState::Landing
        && let Some(candidate) = entry.candidate.as_ref().and_then(Candidate::commit)
        && on_branch(room, entry.target(), candidate).unwrap_or(false)
    {
        // It died between recording the landing and removing the entry.
        if jobs
            .finished_landing(&id)
            .is_some_and(|done| done.to.as_deref() == Some(candidate))
        {
            return Ok(true);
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
        match Worktree::load(room, &id) {
            Ok(worktree) => {
                clean_up_landed(room, &worktree, &id, &log, &entry.head, &mut outcome);
            }
            Err(error) => {
                outcome.warning = Some(format!("could not remove the job worktree: {error:#}"));
            }
        }
        return Ok(record(outcome));
    }

    if taken_over {
        log.line("dropped the dead entry; a retry merges this job");
        return Ok(true);
    }
    if closed {
        drop_closed();
        return Ok(true);
    }
    let previous = previous_outcome(&jobs, &id, entry.state.as_str());
    if let Some(landing) = landed_outside::detect(
        room,
        &id,
        &entry.head,
        entry.source.as_ref(),
        Some(&previous),
    ) {
        let mut outcome = landing.outcome(&entry.head);
        outcome.recovered = true;
        outcome.log = Some(log.path.clone());
        return Ok(record(outcome));
    }

    let mut pending = match PendingMerge::load(room, &id) {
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
            return Ok(record(outcome));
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
            return Ok(record(outcome));
        }
    };

    // Run it again, now owned by this process.
    let original = (entry.pid, entry.birth, entry.boot, entry.recovered);
    let pid = process::id();
    let birth = jobs::process_birth(pid);
    entry.room = EntryRoom::for_room(room)?;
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
    also_watch(room, &id);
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
        room,
        pending: &mut pending,
        log: &log,
        cancel: &cancel,
        turn,
        path,
        entry,
        partners: Vec::new(),
        resolve: &adapter::resolve_merge_conflict,
    };
    // A part of a failed batch stays together, also when the processes of its jobs died.
    if step.entry.must_test && step.entry.part.is_some() {
        match run_batch(queue, turn, &mut step, &jobs) {
            // It removed the entry, or left the batch record that says how to finish it.
            Ok(Batched::Landed(_)) => return Ok(false),
            Ok(Batched::Again) | Err(_) => {
                // A further split leaves the entry to be picked up in its new position. A batch
                // record left by an error also needs to keep its entries for replay.
                let restored = queue.rewrite(path, |entry| {
                    (entry.pid, entry.birth, entry.boot, entry.recovered) = original;
                    true
                });
                // The record says whether the job landed, so nothing else is recorded without
                // it. The next look at the queue meets the same error and stops there.
                if let Err(error) = recover_batch(queue, turn, room, &id, true) {
                    log.line(format!("could not finish the batch: {error:#}"));
                    return Ok(false);
                }
                restored?;
                return Ok(false);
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
        return Ok(true);
    }
    if !landed && jobs::closed_record(room.path(), &id) {
        drop_closed();
        return Ok(true);
    }
    let (_, saved) = finish_saved(&jobs, &log, &pending, &cancel, outcome, true);
    Ok(saved)
}

#[cfg(test)]
#[cfg(unix)]
mod tests;
