use super::*;

/// Whether a gate about to start waits in the queue (issue 245): free memory is known and under
/// `floor` and another gate holds a slot, however long that lasts (#431). The only running gate
/// is never held, and an unknown amount of memory never holds.
pub(super) fn hold_gate(free: Option<u64>, floor: u64, held_slots: usize) -> bool {
    free.is_some_and(|free| free < floor) && held_slots > 0
}

/// The blocked reason of a gate that was killed by SIGKILL or timed out while free memory was
/// under the floor, in plain words; `None` for any other failure (issue 245).
pub(super) fn out_of_memory_reason(run: &TestOutcome, id: &str) -> Option<String> {
    if let Some(reason) = run.commands.iter().find_map(|cmd| cmd.ceiling_hit.as_ref()) {
        return Some(format!(
            "{reason}. Nothing landed. Retry with roomia merge retry {id}"
        ));
    }
    run.out_of_memory().then(|| {
        format!(
            "out of memory while the gate ran; retry with roomia merge retry {id}; nothing landed"
        )
    })
}

pub(super) fn run_entry(step: Step<'_>) -> Result<MergeOutcome> {
    run_entry_with(step, land_candidate)
}

fn land_candidate(
    step: &Step<'_>,
    candidate: &Candidate,
    parent: &str,
    deliverables: &[PathBuf],
) -> Result<workspace::Landed, LandError> {
    step.pending.worktree.land_with_deliverables(
        step.room,
        candidate,
        Some(parent),
        deliverables,
        Some(&step.turn.lock.0),
    )
}

fn run_entry_with(
    mut step: Step<'_>,
    land: impl Fn(&Step<'_>, &Candidate, &str, &[PathBuf]) -> Result<workspace::Landed, LandError>,
) -> Result<MergeOutcome> {
    step.phase("merging");
    let jobs = Jobs::new(step.room);
    let previous = previous_outcome(&jobs, &step.entry.id, step.entry.state.as_str());
    let paths = jobs.declared_paths(&step.entry.id);
    let reviewed = jobs.has_review(&step.entry.id);
    // `merge retry` seals the checkout before it has the turn, and a recovery ahead of it can
    // resolve a conflict there: merge and record the head the checkout holds now. A process that
    // died after a conflict resolution may not have asked the review rule about the result.
    let unasked = step.entry.recovered > 0 && step.entry.resolution.is_some();
    if let Some(review) = step.adopt_head(&jobs, &paths, unasked)? {
        return Ok(review);
    }
    let worktree = &step.pending.worktree;
    if let Some(landing) = step.outside(&previous) {
        let deliverables = worktree.deliverable_paths(&paths)?;
        worktree.ensure_no_untracked_files(&deliverables)?;
        let mut outcome = landing.outcome(&step.pending.head);
        if let Some(note) = step.keep_deliverables(&deliverables)? {
            outcome.reason = outcome.reason.map(|reason| format!("{reason}; {note}"));
        }
        return Ok(outcome);
    }
    let policy = RoomPolicy::load(step.room.path())?;
    if let Some(paths) = worktree.fixture_only_change()? {
        // A job that changed no source but left test fixtures behind would land them as its
        // only commit, as in 954f75c. Refuse; the leader can delete them and retry.
        const SHOWN: usize = 5;
        let more = paths.len().saturating_sub(SHOWN);
        return Ok(MergeOutcome::new(
            MergeState::Blocked,
            format!(
                "the job only adds files in leftover test fixture folders or ignored paths \
                 ({}{}) and no source change; nothing landed. Land them by hand from the \
                 kept worktree if they are wanted",
                paths
                    .iter()
                    .take(SHOWN)
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(", "),
                if more == 0 {
                    String::new()
                } else {
                    format!(" and {more} more")
                }
            ),
        ));
    }
    let mut retests = 0;
    loop {
        if step.cancel.requested() {
            return Ok(MergeOutcome::new(
                MergeState::Cancelled,
                "cancelled before the merge was tested; nothing landed",
            ));
        }
        // The checkout can hold another commit than the one of the last pass.
        if retests > 0
            && let Some(review) = step.adopt_head(&jobs, &paths, false)?
        {
            return Ok(review);
        }
        let worktree = &step.pending.worktree;
        let parent = project_head(step.room)?;
        let candidate = match worktree.candidate_for(&parent, Some(&step.pending.head)) {
            Ok(candidate) => candidate,
            Err(error) => {
                if reviewed && let Some(review) = step.refresh_review(&jobs, &paths)? {
                    return Ok(review);
                }
                return Err(error);
            }
        };
        let mut deliverables = if candidate == Candidate::UpToDate {
            worktree.deliverable_paths(&paths)?
        } else {
            Vec::new()
        };
        worktree.ensure_no_untracked_files(&deliverables)?;
        if candidate == Candidate::UpToDate
            && let Some(landing) = step.outside(&previous)
        {
            let mut outcome = landing.outcome(&step.pending.head);
            if let Some(note) = step.keep_deliverables(&deliverables)? {
                outcome.reason = outcome.reason.map(|reason| format!("{reason}; {note}"));
            }
            return Ok(outcome);
        }
        step.log
            .line(format!("candidate on {parent}: {}", describe(&candidate)));
        if let Candidate::Conflict(conflicts) = &candidate {
            let reason = match policy.merge.on_conflict {
                OnConflict::AskLeader => format!(
                    "the job does not merge cleanly with the room branch (CONFLICT in {}); \
                     nothing landed and no conflict markers were written",
                    conflicts.join(", ")
                ),
                _ if step.entry.resolution.is_some() => format!(
                    "a conflict remains after one resolution round (CONFLICT in {}); nothing landed",
                    conflicts.join(", ")
                ),
                _ if jobs.is_revert(&step.entry.id) => format!(
                    "the revert no longer applies to the room branch (CONFLICT in {}); nothing \
                     landed, and no agent resolves a revert",
                    conflicts.join(", ")
                ),
                OnConflict::SameAgent | OnConflict::Resolver => {
                    match step.resolve_conflict(&policy, &parent, conflicts, &paths) {
                        Ok(()) => {
                            // Also without an earlier review: the resolution can change
                            // files outside the declaration.
                            if (reviewed
                                || policy.merge.review != ReviewMode::None
                                || policy.merge.auto_review)
                                && jobs.request_merge_review(
                                    &step.entry.id,
                                    step.pending,
                                    Some(&parent),
                                )?
                            {
                                return Ok(review_outcome(&jobs, &step.entry.id, step.pending));
                            }
                            continue;
                        }
                        Err(error) => format!(
                            "could not resolve the merge conflict in {}: {error:#}; nothing landed",
                            conflicts.join(", ")
                        ),
                    }
                }
            };
            let mut outcome =
                if policy.merge.on_conflict != OnConflict::AskLeader && step.cancel.requested() {
                    MergeOutcome::new(
                        MergeState::Cancelled,
                        "cancelled during conflict resolution; nothing landed",
                    )
                } else {
                    MergeOutcome::new(MergeState::Conflict, reason)
                };
            outcome.conflicts = conflicts.clone();
            outcome.retests = retests;
            return Ok(outcome);
        }

        step.entry.mark(
            step.path,
            EntryState::Testing,
            Some(&candidate),
            Some(&parent),
        )?;
        let tested = match candidate.commit() {
            None => {
                // A report can be the entire result of an up-to-date job.
                let reply = jobs
                    .path(&step.entry.id, "md")
                    .ok()
                    .and_then(|p| fs::read_to_string(p).ok())
                    .unwrap_or_default();
                if reply.trim().is_empty()
                    && deliverables.is_empty()
                    && worktree.sealed_paths(&step.pending.head)?.is_empty()
                {
                    return Ok(MergeOutcome::new(
                        MergeState::Blocked,
                        "the agent returned an empty reply and changed nothing".to_owned(),
                    ));
                }
                if deliverables.is_empty()
                    && worktree.sealed_paths(&step.pending.head)?.is_empty()
                    && let Some(outcome) = unfinished_without_changes(&reply)
                {
                    return Ok(outcome);
                }
                if let Some(outcome) = only_wrote_deliverables(
                    step.room,
                    &jobs,
                    worktree,
                    &step.entry.id,
                    step.log,
                    &step.pending.head,
                    &deliverables,
                )? {
                    return Ok(outcome);
                }
                Tested::Nothing
            }
            Some(sha) => match step.test(&policy, sha) {
                Ok(tested) => tested,
                Err(error) => {
                    let Some(paths) = &step.entry.resolution else {
                        return Err(error);
                    };
                    let mut outcome = MergeOutcome::new(
                        MergeState::Conflict,
                        format!("the merge gate failed after conflict resolution: {error:#}"),
                    );
                    outcome.conflicts = paths.clone();
                    outcome.retests = retests;
                    return Ok(outcome);
                }
            },
        };
        let commit = match &tested {
            Tested::Ran {
                reused_from: Some(original),
                ..
            } => Some(original.clone()),
            _ => candidate.commit().map(str::to_owned),
        };
        if landed_outside::branch_head(&step.room.workspace(), &worktree.merge_source().target)
            .is_some_and(|current| current != parent)
        {
            let mut test_outcome = step.tested(
                MergeState::Parked,
                "branch moved during tests".into(),
                &tested,
                &policy,
            );
            test_outcome.tested = commit.clone();
            if let Some(mut landing) = step.outside(&test_outcome.to_value()) {
                landing.was = previous["state"].as_str().map(str::to_owned);
                return Ok(landing.outcome(&step.pending.head));
            }
        }
        if step.cancel.requested() {
            let mut outcome = step.tested(
                MergeState::Cancelled,
                "cancelled during the tests; nothing landed".into(),
                &tested,
                &policy,
            );
            outcome.tested = commit;
            outcome.retests = retests;
            return Ok(outcome);
        }
        if reviewed && let Some(review) = step.refresh_review(&jobs, &paths)? {
            return Ok(review);
        }
        let worktree = &step.pending.worktree;
        // The branch can be reset during the tests, and a fast-forward would still land then.
        if worktree.restores_discarded(&step.pending.head)?
            && jobs.request_merge_review(&step.entry.id, step.pending, None)?
        {
            return Ok(review_outcome(&jobs, &step.entry.id, step.pending));
        }
        if let Tested::Unavailable(reason) = &tested {
            let mut outcome = step.tested(MergeState::Parked, reason.clone(), &tested, &policy);
            outcome.tested = commit;
            outcome.retests = retests;
            return Ok(outcome);
        }
        if let Tested::Ran { run, timeout, .. } = &tested
            && !run.is_passed()
        {
            let reason = if let Some(reason) = out_of_memory_reason(run, &step.entry.id) {
                reason
            } else if run.state == TestState::TimedOut {
                format!(
                    "a test command timed out after {} s on the candidate; nothing landed",
                    timeout.as_secs_f64()
                )
            } else if run.killed() {
                "oom: a test command was killed by SIGKILL on the candidate, most likely because \
                 the machine ran out of memory, not because a test failed; nothing landed. Run \
                 `roomia merge retry` once memory is free; `[room] min_free_mem` keeps chairs \
                 from filling it"
                    .into()
            } else {
                "a test command failed on the candidate; nothing landed".into()
            };
            let note = step.entry.blamed.as_ref().map(Blamed::note);
            let reason = match &note {
                Some(note) => format!("{reason}. {note}"),
                None => reason,
            };
            let mut outcome = if let Some(paths) = &step.entry.resolution {
                let mut outcome = step.tested(
                    MergeState::Conflict,
                    format!("the merge gate failed after conflict resolution: {reason}"),
                    &tested,
                    &policy,
                );
                outcome.conflicts = paths.clone();
                outcome
            } else {
                step.tested(MergeState::TestsFailed, reason, &tested, &policy)
            };
            if matches!(outcome.check, Some(CheckRun::Failed { .. }))
                && step.entry.probe.is_none()
                && let Some(sha) = &commit
            {
                step.pending.failed_gate =
                    Some(Box::new(FailedGate::new(sha.clone(), &policy, run.clone())));
            }
            outcome.batch_note = note;
            outcome.tested = commit;
            outcome.retests = retests;
            return Ok(outcome);
        }
        if policy.merge.land_when_dirty == LandWhenDirty::Never {
            let dirty = worktree.main_dirty_paths()?;
            if !dirty.is_empty() {
                let mut outcome = step.tested(
                    MergeState::Parked,
                    format!(
                        "land_when_dirty = \"never\" and the room checkout has uncommitted \
                         changes: {}",
                        dirty.join(", ")
                    ),
                    &tested,
                    &policy,
                );
                outcome.tested = commit;
                outcome.retests = retests;
                return Ok(outcome);
            }
        }

        step.entry.unverified = match &tested {
            Tested::Unverified(reason) => Some(reason.clone()),
            _ => None,
        };
        // Under the jobs lock: a cancel or `merge close` either sees this mark and is refused, or
        // has ended the job before the landing reads its record.
        jobs.locked(|| {
            step.entry.mark(
                step.path,
                EntryState::Landing,
                Some(&candidate),
                Some(&parent),
            )
        })?;
        let parked = |reason: String| {
            let mut outcome = step.tested(MergeState::Parked, reason, &tested, &policy);
            outcome.tested = commit.clone();
            outcome.retests = retests;
            outcome
        };
        let mut result = land(&step, &candidate, &parent, &deliverables);
        // Git can fail after moving the branch. As for a batch, check the exact candidate
        // on the target ref before losing the queue entry and its test results (#413).
        if let Err(LandError::Failed(error)) = &result
            && let Some(sha) = candidate.commit()
            && on_branch(step.room, step.entry.target(), sha)?
        {
            step.log
                .line(format!("the job landed, but Git reported: {error:#}"));
            result = Ok(workspace::Landed {
                from: parent,
                to: sha.to_owned(),
            });
        }
        match result {
            Ok(landed) => {
                let (state, reason) = landing_after(&tested);
                step.log
                    .line(format!("landed {} -> {}", landed.from, landed.to));
                let mut outcome = step.tested(state, reason, &tested, &policy);
                outcome.tested = commit;
                let head = &step.pending.head;
                if landed.from != landed.to {
                    outcome.retests = retests;
                    outcome.from = Some(landed.from);
                    outcome.to = Some(landed.to);
                    let id = &step.entry.id;
                    clean_up_landed(step.room, worktree, id, step.log, head, &mut outcome);
                    return Ok(outcome);
                }
                if let Some(landing) = step.outside(&outcome.to_value()) {
                    outcome = landing.outcome(head);
                }
                if candidate.commit().is_some() {
                    deliverables = worktree.deliverable_paths(&paths)?;
                }
                // Cleanup can delete the only copy of a report. Keep the checkout if
                // preservation fails.
                if let Some(note) = step.keep_deliverables(&deliverables)? {
                    outcome.reason = outcome.reason.map(|reason| format!("{reason}; {note}"));
                }
                outcome.retests = retests;
                outcome.from = Some(landed.from);
                if outcome.outside.is_none() {
                    outcome.to = Some(landed.to);
                    outcome.warning = kept_for_newer_work(worktree, head)
                        .or_else(|| worktree.cleanup_with_deliverables(head, &deliverables));
                }
                return Ok(outcome);
            }
            Err(LandError::HeadMoved(now)) if retests < policy.merge.max_retests => {
                retests += 1;
                step.log.line(format!(
                    "the room branch moved to {now} during the tests; rebuilding and retesting \
                     ({retests} of {})",
                    policy.merge.max_retests
                ));
                // The next pass writes `testing` before it tests; a crash in between finds the
                // job head off the branch and runs the entry again.
            }
            Err(LandError::HeadMoved(now)) => {
                return Ok(parked(format!(
                    "the room branch moved (now {now}) during the tests {} time{}, more than \
                     max_retests = {}; nothing landed. Commit less often during merges or raise \
                     [merge] max_retests",
                    retests + 1,
                    if retests == 0 { "" } else { "s" },
                    policy.merge.max_retests
                )));
            }
            Err(
                error @ (LandError::MainDirty(_)
                | LandError::Untracked(_)
                | LandError::BranchSwitched
                | LandError::Busy(_)),
            ) => return Ok(parked(format!("{error}; nothing landed"))),
            Err(LandError::Conflict(paths)) => {
                let mut outcome = parked(format!("CONFLICT in {}", paths.join(", ")));
                outcome.state = MergeState::Conflict;
                outcome.conflicts = paths;
                return Ok(outcome);
            }
            Err(LandError::Cancelled) => {
                let mut outcome = parked("cancelled before landing; nothing landed".into());
                outcome.state = MergeState::Cancelled;
                return Ok(outcome);
            }
            Err(LandError::Failed(error)) => return Err(error),
        }
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests;
