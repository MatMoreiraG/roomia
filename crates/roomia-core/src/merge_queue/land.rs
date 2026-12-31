use super::*;
use roomia_i18n::t;

/// Queues the sealed job, waits for its turn, tests and lands it, and records the outcome on
/// the job (`Jobs::record_merge`). Never fails: every problem is an outcome, and an outcome
/// that did not land keeps the worktree and carries its recovery text.
///
/// `room` must be the job's own room (not the isolated room of the worktree).
pub fn process(room: &Room, jobs: &Jobs, id: &str, pending: PendingMerge) -> MergeOutcome {
    process_with(room, jobs, id, pending, &adapter::resolve_merge_conflict)
}

/// How a job's merge ended once no fix round is left to run.
pub(crate) struct Settled {
    pub outcome: MergeOutcome,
    /// The fix rounds as one turn: the last reply with the usage of every round.
    pub turn: Option<adapter::Turn>,
    /// How `[check]` ended, stored on the job result.
    pub check: Option<GateOutcome>,
}

impl Settled {
    pub(crate) fn new(outcome: MergeOutcome) -> Self {
        Self {
            outcome,
            turn: None,
            check: None,
        }
    }
}

/// The agent side of a fix round.
pub(super) struct Fixer<'a> {
    /// Why no account can run a fix round of the job, or `None` when one can.
    pub(super) cannot_resume: &'a dyn Fn(&Room, &str) -> Option<String>,
    /// Resumes the session, or hands the work to another account when the job's own has no quota
    /// (#339), seals what it leaves, and records the result on the job. The error is an
    /// [`adapter::NoAccount`] when no account can take it.
    pub(super) resume: &'a dyn Fn(&Room, &str, &str) -> Result<adapter::Turn>,
}

/// [`process`], and with `[check] enabled` the fix rounds after a failed test run (#350): the
/// job, already out of the queue, takes a chair, its agent's session resumes with the failure
/// digest, and the job joins the back of the queue with the new commit. An error is one of the
/// fix round itself (a timeout, a limit, a violation) and ends the job as in any call.
pub(crate) fn process_and_fix(
    room: &Room,
    jobs: &Jobs,
    id: &str,
    pending: PendingMerge,
) -> Result<Settled> {
    let fixer = Fixer {
        cannot_resume: &adapter::cannot_fix,
        resume: &adapter::fix_failed_merge,
    };
    process_and_fix_with(
        room,
        jobs,
        id,
        pending,
        &adapter::resolve_merge_conflict,
        &fixer,
    )
}

pub(super) fn process_and_fix_with(
    room: &Room,
    jobs: &Jobs,
    id: &str,
    mut pending: PendingMerge,
    resolve: &ResolveConflict<'_>,
    fixer: &Fixer<'_>,
) -> Result<Settled> {
    let log = MergeLog::new(room, id);
    let mut turn: Option<adapter::Turn> = None;
    loop {
        if let Some(repair) = jobs.batch_repair(id) {
            let fixed = repair_batch_failure(room, jobs, id, fixer, &log, &repair)?;
            // Check the original commit again even when recovery found the skip already saved.
            let check_original = fixed.is_none()
                && repair
                    .answer
                    .as_ref()
                    .is_none_or(|answer| !answer.declined && answer.head == repair.head);
            if let Some(fixed) = fixed {
                pending = PendingMerge::load(room, id)?;
                turn = Some(match turn {
                    Some(first) => first.followed_by(fixed),
                    None => fixed,
                });
            }
            jobs.enter_merge(id)?;
            if check_original {
                // Do not seal a failed turn's partial edits into a new candidate.
                let unchanged = pending.head == repair.head
                    && pending
                        .worktree
                        .sealed_head()
                        .is_ok_and(|head| head == repair.head)
                    && pending.worktree.ensure_no_untracked_files(&[]).is_ok();
                if !unchanged {
                    let cancel = Cancel {
                        room: room.path(),
                        id,
                        own: true,
                    };
                    let outcome = MergeOutcome::new(
                        MergeState::Parked,
                        t(
                            "merge.batch_repair_changed",
                            "Roomia could not verify the original commit in the checkout after the batch repair. Nothing landed. Review the checkout before running `roomia merge retry`.",
                        ),
                    );
                    return Ok(Settled {
                        outcome: finish(jobs, &log, &pending, &cancel, Ok(outcome), false),
                        turn,
                        check: None,
                    });
                }
                log.line(t("merge.solo_gate", "Running the gate on this job alone."));
            }
            if let Some(answer) = jobs.batch_repair(id).and_then(|repair| repair.answer) {
                if answer.declined && pending.head != repair.head {
                    ensure!(
                        pending.head == answer.head,
                        "the checkout changed after the agent declined the repair"
                    );
                    let (branch, patch) =
                        pending
                            .worktree
                            .save_dropped(room, &answer.head, &repair.head)?;
                    log.line(format!(
                        "The agent said no fix was needed. Its edits are saved on {branch} and in {}. Testing the original commit.",
                        patch.display()
                    ));
                    pending.worktree.take_commit(&answer.head, &repair.head)?;
                    pending.head = repair.head;
                } else if !answer.declined
                    && answer.head != repair.head
                    && let Some(left) = answer.unfinished
                {
                    let outcome = park_unfinished(room, jobs, id, &pending, &left);
                    return Ok(Settled {
                        outcome,
                        turn,
                        check: None,
                    });
                }
            }
        }
        let mut outcome = process_pending(room, jobs, id, &mut pending, resolve);
        if outcome.state == MergeState::TestsFailed
            && jobs
                .batch_repair(id)
                .is_some_and(|repair| repair.answer.is_none())
        {
            pending = PendingMerge::load(room, id)?;
            continue;
        }
        let failed = matches!(
            outcome.state,
            MergeState::TestsFailed | MergeState::Conflict
        );
        let settled = |outcome, turn, check| {
            Ok(Settled {
                outcome,
                turn,
                check,
            })
        };
        let run = outcome.check.take();
        // A landed run was counted in the save that recorded the landing (`finish`).
        if outcome.state.landed() {
            return settled(outcome, turn, jobs.passed_check(id));
        }
        // A job that only wrote under `deliverables/` gets one more turn before it stays blocked
        // (#390), with or without `[check]`.
        let send_back = outcome
            .send_back
            .take()
            .filter(|_| (fixer.cannot_resume)(room, id).is_none())
            .and_then(|reason| match jobs.send_back_rounds(id) {
                Ok(rounds) => rounds.map(|rounds| (send_back_prompt(&reason), rounds)),
                Err(error) => {
                    log.line(format!("could not send the job back: {error:#}"));
                    None
                }
            });
        // What stands if the agent still changes nothing.
        let blocked = send_back.is_some().then(|| outcome.clone());
        let (prompt, rounds) = match send_back {
            Some(send_back) => send_back,
            None => {
                let Some(run) = run.filter(|_| failed) else {
                    return settled(outcome, turn, None);
                };
                let why = (fixer.cannot_resume)(room, id);
                let next = RoomPolicy::load(room.path()).and_then(|policy| {
                    jobs.after_queue_test(id, &policy.check, why.as_deref(), run)
                });
                match next {
                    // The note stays out of the digest: the next failure is compared with that
                    // one.
                    Ok((Next::Resume(mut prompt), rounds)) => {
                        if let Some(note) = outcome.batch_note.take() {
                            prompt = format!("{prompt}\n\n{note}");
                        }
                        if let Some(dropped) = jobs.dropped_note(id) {
                            prompt.push_str(&format!(
                                "\n\nThe reviewer left part of your change out on purpose. Do not \
                                 bring it back; make what was kept work without it. In short: \
                                 {dropped}."
                            ));
                        }
                        (prompt, rounds)
                    }
                    Ok((Next::Ended(check), _)) => {
                        if check.state == GateState::Blocked {
                            outcome.reason =
                                Some(blocked_reason(id, outcome.reason.as_deref(), &check));
                            record_again(jobs, id, &outcome, &log);
                        }
                        let check = Some(check).filter(|check| check.state != GateState::Skipped);
                        return settled(outcome, turn, check);
                    }
                    // What the queue decided stands: the work landed, or the job stays blocked.
                    Err(error) => {
                        log.line(format!("could not count the test run: {error:#}"));
                        return settled(outcome, turn, None);
                    }
                }
            }
        };
        log.line(match blocked {
            Some(_) => "discarded the merge; sending the job back to the agent".to_owned(),
            None => format!(
                "discarded the merge; resuming the agent for fix round {}",
                rounds.resumes
            ),
        });
        let earlier = jobs.rounds(id)?;
        if let Err(error) = jobs.begin_fix(id, rounds) {
            if jobs::cancelled_record(room.path(), id) {
                outcome.state = MergeState::Cancelled;
                outcome.reason =
                    Some("cancelled before the agent could fix the tests; nothing landed".into());
            } else {
                outcome.reason = Some(format!(
                    "{}\nThe agent was not resumed: {error:#}",
                    outcome.reason.as_deref().unwrap_or("the tests failed")
                ));
            }
            record_again(jobs, id, &outcome, &log);
            return settled(outcome, turn, None);
        }
        let next = match (fixer.resume)(room, id, &prompt) {
            Ok(next) => next,
            // The quota ran out after `cannot_resume` looked: the job stays blocked, with its
            // work in the checkout, and a retry may start this round again.
            Err(error) if error.is::<adapter::NoAccount>() => {
                jobs.restore_rounds(id, earlier)?;
                jobs.enter_merge(id)?;
                outcome.reason = Some(format!(
                    "{}\nNo account could fix it: {error:#}\nThe job checkout is kept: fix it \
                     there, or wait for the quota, and run `roomia merge retry {id}` to land it.",
                    outcome.reason.as_deref().unwrap_or("the tests failed")
                ));
                record_again(jobs, id, &outcome, &log);
                return settled(outcome, turn, None);
            }
            Err(error) => return Err(error),
        };
        jobs.add_fix_tokens(id, next.usage)?;
        let unfinished = crate::vault::declared_unfinished(&next.text);
        turn = Some(match turn {
            Some(first) => first.followed_by(next),
            None => next,
        });
        jobs.enter_merge(id)?;
        let failed_gate = pending.failed_gate.take();
        pending = PendingMerge::load(room, id)?;
        pending.failed_gate = failed_gate;
        if let Some(left) = unfinished {
            let outcome = park_unfinished(room, jobs, id, &pending, &left);
            return settled(outcome, turn, None);
        }
        jobs.note_fix_head(id, &pending.head)?;
        // Checked here and not by the queue: an agent that only removed its file under
        // `deliverables/` would pass there as a report-only job.
        if let Some(mut outcome) = blocked
            && pending.worktree.sealed_paths(&pending.head)?.is_empty()
        {
            let paths = jobs.declared_paths(id);
            let files = pending.worktree.deliverable_paths(&paths)?;
            if let Some(note) = keep_deliverables(room, &pending.worktree, id, &log, &files)? {
                outcome.reason = outcome.reason.map(|reason| format!("{reason}; {note}"));
            }
            record_again(jobs, id, &outcome, &log);
            return settled(outcome, turn, None);
        }
    }
}

fn repair_batch_failure(
    room: &Room,
    jobs: &Jobs,
    id: &str,
    fixer: &Fixer<'_>,
    log: &MergeLog,
    repair: &jobs::Repair,
) -> Result<Option<adapter::Turn>> {
    if let Some(answer) = &repair.answer {
        log.line(if answer.declined || answer.head == repair.head {
            "The repair is over. Running the gate on the original commit alone."
        } else {
            "The repair changed the commit. Running the gate on this job alone."
        });
        return Ok(None);
    }
    let policy = RoomPolicy::load(room.path())?;
    let why = if policy.check.enabled {
        (fixer.cannot_resume)(room, id)
    } else {
        Some("the room disabled fix rounds".into())
    };
    let (next, rounds) =
        jobs.after_queue_test(id, &policy.check, why.as_deref(), repair.run.clone())?;
    let mut prompt = match next {
        Next::Resume(prompt) => prompt,
        Next::Ended(check) => {
            ensure!(
                jobs.skip_batch_repair(id, &repair.head)?,
                "{}",
                check.reason
            );
            log.line(check.reason);
            return Ok(None);
        }
    };
    prompt.push_str(&format!(
        "\n\n{}\n\nIf this failure does not come from your change, leave the checkout unchanged and say so. \
         Reply with \"No fix needed.\" on its own line. The queue will test this job by itself.",
        repair.note
    ));
    if let Some(dropped) = jobs.dropped_note(id) {
        prompt.push_str(&format!(
            "\n\nThe reviewer left part of your change out on purpose. Do not bring it back. In short: {dropped}."
        ));
    }
    log.line("waiting for a chair to repair the batch failure");
    let number = rounds.resumes;
    let attempt = jobs.begin_fix(id, rounds).and_then(|()| {
        log.line(format!(
            "asking the agent to fix the batch failure in fix round {number}"
        ));
        (fixer.resume)(room, id, &prompt)
    });
    let turn = match attempt {
        Ok(turn) => turn,
        // The batch only suggested this job. A failed attempt is no verdict on its commit.
        Err(error) => {
            if jobs::check_cancelled().is_err() || !jobs.skip_batch_repair(id, &repair.head)? {
                return Err(error);
            }
            log.line(format!("{error:#}"));
            return Ok(None);
        }
    };
    let answer = jobs
        .batch_repair(id)
        .and_then(|repair| repair.answer)
        .context("the agent's batch repair result was not saved")?;
    log.line(if answer.head == repair.head {
        "The agent made no changes. Putting the job back for one gate by itself."
    } else if answer.declined {
        "The agent declined the repair. Putting the original commit back for its own gate."
    } else {
        "The agent changed the job. Putting the updated commit back for its own gate."
    });
    Ok(Some(turn))
}

fn send_back_prompt(reason: &str) -> String {
    format!(
        "The merge queue did not accept your work: {reason}.\nMake the change in the project files \
         of this checkout. Only reports that the task asks for belong under `deliverables/`."
    )
}

/// The blocked job's reason for the leader: why no fix round follows, the digest and what the
/// queue said.
fn blocked_reason(id: &str, reason: Option<&str>, check: &GateOutcome) -> String {
    let mut text = check.blocked_text();
    if let Some(reason) = reason {
        text.push_str(&format!("\nMerge queue: {reason}."));
    }
    text.push_str(&format!(
        "\nThe job checkout is kept: fix it there and run `roomia merge retry {id}` to land it."
    ));
    if check.timed_out {
        text.push_str(
            " A retry without a change is safe too: the check hit its time limit, which is not a \
             code failure.",
        );
    }
    text
}

/// Records an outcome [`finish`] already recorded, after its state or reason changed.
fn record_again(jobs: &Jobs, id: &str, outcome: &MergeOutcome, log: &MergeLog) {
    let reason = outcome.reason.as_deref().unwrap_or_default();
    log.line(format!("outcome: {}: {reason}", outcome.state.as_str()));
    if let Err(error) = jobs.record_merge(id, outcome.to_value()) {
        log.line(format!(
            "could not record the outcome on the job: {error:#}"
        ));
    }
}

/// Merges a job whose own run has ended (an approved review, `roomia merge retry`, a salvage),
/// with its fix rounds, and finishes the job unless it waits for leader review again.
pub fn land(room: &Room, jobs: &Jobs, id: &str, pending: PendingMerge) -> Result<MergeOutcome> {
    match process_and_fix(room, jobs, id, pending) {
        Ok(Settled { outcome, .. }) => {
            if outcome.state != MergeState::WaitingForReview {
                jobs.finish_merge(id, outcome.state.landed(), outcome.reason.clone())?;
            }
            Ok(outcome)
        }
        Err(error) => {
            jobs.finish_failed_fix(id, &error)?;
            Err(error)
        }
    }
}

/// Reverts the landed job `selector` for `by` (#170) and waits for the merge: a new commit that
/// takes back that job's own changes, or those named in `only` by their [`Jobs::landed_units`]
/// ids, through the merge queue like any other job. Later changes that overlap them refuse it at
/// once. See [`Jobs::hand_off_revert_of`] for a caller that must not wait.
pub fn revert_job(
    room: &Room,
    by: jobs::Reviewer,
    selector: &str,
    only: Option<&[usize]>,
) -> Result<Value> {
    let jobs = Jobs::new(room);
    let (id, pending, reverted) = jobs.prepare_revert(room, selector, by, only)?;
    let outcome = land(room, &jobs, &id, pending)?;
    Ok(serde_json::json!({"id": id, "reverts": reverted, "merge": outcome}))
}

pub fn approve_review(room: &Room, selector: &str, receipt: &str, reason: &str) -> Result<Value> {
    approve_review_by(room, jobs::Reviewer::Leader, selector, receipt, reason, &[])
}

/// As [`approve_review`], for the party `by`: `[merge] approver` may allow only the user. `drop`
/// names changes of the diff to leave out, by their [`Jobs::review_units`] ids.
pub fn approve_review_by(
    room: &Room,
    by: jobs::Reviewer,
    selector: &str,
    receipt: &str,
    reason: &str,
    drop: &[usize],
) -> Result<Value> {
    let jobs = Jobs::new(room);
    let (id, pending, diff) = jobs.approve_review_by(room, by, selector, receipt, reason, drop)?;
    let commit = pending.head.clone();
    // Read before the merge: a fix round opens a new review.
    let dropped = jobs.dropped_note(&id);
    let outcome = land(room, &jobs, &id, pending)?;
    let mut result =
        serde_json::json!({"id": id, "approved_commit": commit, "diff": diff, "merge": outcome});
    if let Some(dropped) = dropped {
        result["dropped"] = dropped.into();
    }
    Ok(result)
}

/// Merges a job whose approval [`Jobs::hand_off_approval`] recorded, in the runner it started
/// (#326). The checkout is sealed again: a commit other than the approved one goes back to
/// leader review instead of landing.
pub fn run_handed_off_approval(room: &Room, id: &str) -> Result<()> {
    let jobs = Jobs::new(room);
    // This runner does not hold the job's `.run` lock: the queue reads that lock as the sign
    // that every entry of the job is alive, an earlier runner's dead one included. Its scoped
    // `<id>.handoff-<pid>` lock marks this runner alive instead.
    let _handoff = jobs::hold_handoff_lock(&room.path().join("jobs"), id, process::id())?;
    let pending = match PendingMerge::load(room, id) {
        Ok(pending) => pending,
        Err(error) => {
            let reason = format!("could not open the approved checkout: {error:#}");
            jobs.finish_merge(id, false, Some(reason))?;
            return Err(error);
        }
    };
    land(room, &jobs, id, pending).map(|_| ())
}

/// Whether the review rule applies to a sealed commit of the job at all.
/// [`Jobs::request_merge_review`] then decides about the commit.
pub(super) fn asks_for_review(
    room: &Room,
    jobs: &Jobs,
    id: &str,
    worktree: &Worktree,
) -> Result<bool> {
    if jobs.has_review(id) || jobs.is_meeting_guest(id) || !worktree.dropped_parents().is_empty() {
        return Ok(true);
    }
    let merge = RoomPolicy::load(room.path())?.merge;
    Ok(merge.review != ReviewMode::None || merge.auto_review)
}

pub(super) fn review_outcome(jobs: &Jobs, id: &str, pending: &PendingMerge) -> MergeOutcome {
    let why = jobs
        .review_reason_of(id)
        .map_or_else(String::new, |why| format!(": {why}"));
    let mut outcome = MergeOutcome::new(
        MergeState::WaitingForReview,
        format!("Waiting for leader review{why}. {}", jobs::REVIEW_HINT),
    );
    outcome.head = Some(pending.head.clone());
    outcome
}

/// Both the initial reply and a fix round can declare unfinished work. Only park a
/// checkout with something to review, or one we cannot safely classify as empty.
pub fn park_unfinished(
    room: &Room,
    jobs: &Jobs,
    id: &str,
    pending: &PendingMerge,
    left: &str,
) -> MergeOutcome {
    let log = MergeLog::new(room, id);
    let worktree = &pending.worktree;
    // A job with no sealed paths and no deliverables has nothing to land, so it ends as
    // unfinished (Blocked), never Parked, even with untracked files such as build output (#412).
    let no_sealed = worktree
        .sealed_paths(&pending.head)
        .is_ok_and(|paths| paths.is_empty());
    let no_deliverables = worktree
        .deliverable_paths(&jobs.declared_paths(id))
        .is_ok_and(|files| files.is_empty());
    if no_sealed && no_deliverables {
        let mut outcome = MergeOutcome::new(MergeState::Blocked, format!("unfinished: {left}"));
        outcome.log = Some(log.path.clone());
        // Untracked files keep the checkout; it is also retained when cleanup fails.
        if worktree.ensure_no_untracked_files(&[]).is_err()
            || worktree
                .cleanup_with_deliverables(&pending.head, &[])
                .is_some()
        {
            outcome.recovery = Some(worktree.recovery());
        }
        record_again(jobs, id, &outcome, &log);
        workspace::build_cache::release(room, id);
        return outcome;
    }
    let cancel = Cancel {
        room: room.path(),
        id,
        own: true,
    };
    let reason = format!(
        "unfinished: {left}; the agent said the work is not finished, so nothing landed. \
         Review it, then `roomia merge retry` to land it"
    );
    let outcome = MergeOutcome::new(MergeState::Parked, reason);
    finish(jobs, &log, pending, &cancel, Ok(outcome), false)
}

#[cfg(test)]
#[cfg(unix)]
mod tests;
