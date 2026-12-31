use super::*;

/// Why a job waits whose conflict resolution holds room commits that a reset took off the branch.
pub(super) const RESTORES_DISCARDED: &str = "its conflict resolution holds room changes that the room branch \
                                  discarded since, and landing it would bring them back";

/// Why a job whose patch was replayed without a parent waits for the leader, naming the parents
/// that did not land. `None` when it dropped none.
pub(super) fn without_parents(worktree: &crate::workspace::Worktree) -> Option<String> {
    let dropped = worktree.dropped_parents();
    let names = dropped
        .iter()
        .map(|parent| format!("job {} ({})", parent.job, parent.why));
    (!dropped.is_empty()).then(|| {
        format!(
            "it was written on work that did not land, and its patch was replayed without it: {}",
            first_few(names, dropped.len())
        )
    })
}

/// Moves an approved job from review into the merge queue. The wait for the review is not
/// runtime.
pub(super) fn start_approved_merge(job: &mut Job, approved_at: DateTime<Utc>) {
    let now = Utc::now();
    if let Some(finished) = job.finished.take() {
        job.started += (now - finished).max(chrono::Duration::zero());
    }
    job.merge_started = Some(now);
    job.status = Status::Merging;
    job.phase = Some("queued".into());
    if let Some(answer) = job
        .repair
        .as_mut()
        .and_then(|repair| repair.answer.as_mut())
    {
        // The leader has approved the new head. Any declined edits were already put aside.
        answer.declined = false;
    }
    job.stages.record_review_approved(approved_at);
    job.stages.record_entered_merge_queue(now);
}

/// Counts one merge queue test run of `job` and, when that ends the rounds, puts the `check`
/// result on its saved result. The caller keeps the returned rounds and saves the job.
fn count_queue_test(
    job: &mut Job,
    policy: &CheckPolicy,
    cannot_resume: Option<&str>,
    run: CheckRun,
) -> (Next, Rounds) {
    let mut rounds = job.fix_rounds.clone().unwrap_or_default();
    if rounds.resumes == 0 {
        let tokens = |name: &str| {
            job.result
                .as_ref()
                .and_then(|result| result[name].as_u64())
                .unwrap_or_default()
        };
        rounds.tokens = tokens("input_tokens").saturating_add(tokens("output_tokens"));
    }
    let limits = Limits {
        max_resumes: policy.max_resumes,
        stop_without_progress: policy.stop_without_progress,
        // The rounds get their own allowance; what the first run used never refuses one.
        budget: policy.token_budget.then(|| fix_allowance(rounds.tokens)),
    };
    let next = rounds.after(&limits, cannot_resume, run);
    if let Next::Ended(outcome) = &next
        && outcome.state != GateState::Skipped
        && let Some(result) = job.result.as_mut().and_then(Value::as_object_mut)
    {
        result.insert("check".into(), outcome.to_value());
    }
    (next, rounds)
}

/// Puts a merge outcome into the job's warning and saved result (`merge`,
/// `worktree_merge_blocked`, the merge part of `warning`), keeping the rest of the warning.
pub(super) fn apply_merge_result(
    job: &mut Job,
    outcome: &MergeOutcome,
    merge: &Value,
) -> Result<()> {
    let landed = outcome.state.landed();
    let warning = crate::adapter::merge_warning(outcome);
    let previous_warning = std::mem::replace(&mut job.workspace_warning, warning.clone());
    if let Some(result) = &mut job.result {
        let result = result.as_object_mut().context("missing job result")?;
        let old_warning = result.get("warning").and_then(Value::as_str);
        let remaining = match (old_warning, previous_warning.as_deref()) {
            (Some(old), Some(previous)) if old == previous => None,
            (Some(old), Some(previous)) => Some(
                old.strip_prefix(previous)
                    .and_then(|suffix| suffix.strip_prefix('\n'))
                    .unwrap_or(old),
            ),
            (old, _) => old,
        };
        let warning = match (warning, remaining) {
            (Some(warning), Some(remaining)) => Some(format!("{warning}\n{remaining}")),
            (Some(warning), None) => Some(warning),
            (None, remaining) => remaining.map(str::to_owned),
        };
        result.insert("merge".into(), merge.clone());
        if landed {
            result.remove("worktree_merge_blocked");
        } else {
            result.insert("worktree_merge_blocked".into(), true.into());
        }
        if let Some(warning) = warning {
            result.insert("warning".into(), warning.into());
        } else {
            result.remove("warning");
        }
    }
    Ok(())
}

/// Issue 123: a blocked job whose merge did not land, but whose work the room branch now holds
/// (`landed_outside::detect`, cached by the branch head), reads as done with a
/// `landed_outside` merge outcome. Only jobs with a recorded job head are checked.
pub(super) fn project_landed_outside(job: &mut Job, jobs_dir: &Path, now: DateTime<Utc>) -> bool {
    if job.status != Status::Blocked || job.merge_landed() {
        return false;
    }
    let Some(previous) = job.merge.clone() else {
        return false;
    };
    let Some(head) = previous["head"].as_str() else {
        return false;
    };
    let Some(room) = jobs_dir.parent().and_then(|dir| Room::open(dir).ok()) else {
        return false;
    };
    let source = serde_json::from_value(previous["source"].clone()).ok();
    let Some(landing) =
        crate::landed_outside::detect(&room, &job.id, head, source.as_ref(), Some(&previous))
    else {
        return false;
    };
    // Recovery owns a landing while its candidate is on the branch. Recording
    // it as external here would prevent record_queue_run from saving the result.
    if crate::merge_queue::landed_candidate(&room, &job.id).unwrap_or(true) {
        return false;
    }
    let mut outcome = landing.outcome(head);
    outcome.log = serde_json::from_value(previous["log"].clone()).ok();
    outcome.source = source;
    let merge = outcome.to_value();
    if apply_merge_result(job, &outcome, &merge).is_err() {
        return false;
    }
    job.merge = Some(merge);
    job.status = Status::Done;
    job.stages.record_ended(now);
    job.error = None;
    job.stale = true;
    true
}

/// The error of a merge whose process died; `roomia merge retry` can reopen it, and a queue
/// recovery that finishes it later still records the outcome.
pub(crate) const MERGE_INTERRUPTED_ERROR: &str =
    "merge interrupted: the process merging this job exited; run `roomia merge retry` to land it";

/// The error of a send-back whose process died. Its commit has no approval, so
/// `roomia merge retry` asks for a new leader review instead of landing it.
pub(super) const REVISION_INTERRUPTED_ERROR: &str = "revision interrupted: the process running the \
    send-back exited; run `roomia merge retry` to bring the checkout back to leader review";

pub(super) fn finish_merge_timing_at(job: &mut Job, now: DateTime<Utc>) {
    job.mark_finished(now);
    if let (Some(merging), Some(finished)) = (job.merge_started.take(), job.finished) {
        // Time in the merge queue is neither runtime nor an estimate sample.
        let waited = (finished - merging).max(chrono::Duration::zero());
        job.started += waited;
        *job.merge_seconds.get_or_insert(0.0) += waited.num_milliseconds() as f64 / 1000.0;
    }
}

/// How `Worktree::recovery` starts; older records only say a checkout was kept this way.
pub(super) const RETAINED_PREFIX: &str = "Job worktree retained at ";

pub(super) fn has_retained_worktree(job: &Job) -> bool {
    job.work.is_some()
        || job
            .workspace_warning
            .as_deref()
            .is_some_and(|warning| warning.starts_with(RETAINED_PREFIX))
}

impl Job {
    fn can_recover_merge(&self) -> bool {
        !self.closed()
            && !self.stopping
            && (matches!(self.status, Status::Merging | Status::Running)
                || (self.status == Status::Blocked
                    && self.error.as_deref() == Some(MERGE_INTERRUPTED_ERROR)))
    }
}

fn save_batch_answer(job: &mut Job, answer: RepairAnswer, usage: Option<Usage>) -> bool {
    let Some(repair) = job.repair.as_mut().filter(|repair| repair.answer.is_none()) else {
        return false;
    };
    if let Some((mut rounds, usage)) = repair.rounds.take().zip(usage) {
        rounds.fix_tokens = rounds
            .fix_tokens
            .saturating_add(usage.input_tokens)
            .saturating_add(usage.output_tokens);
        job.fix_rounds = Some(rounds);
        job.fix_head = Some(answer.head.clone());
    }
    repair.answer = Some(answer);
    true
}

impl Jobs {
    /// The parked merges and the landings outside the queue of the room's jobs, read-only.
    pub(crate) fn merge_records(
        &self,
        now: DateTime<Utc>,
    ) -> Result<crate::merge_queue::MergeRecords> {
        let mut jobs = self.records_cached()?;
        for job in &mut jobs {
            project(job, &self.0, now);
        }
        Ok(Self::merges_from(&jobs))
    }

    /// Persist blocked jobs projected by the room's read-only snapshot. The queue itself
    /// records active entries when they reach the head of the queue.
    pub(crate) fn reconcile_outside(
        &self,
        landings: &[crate::merge_queue::OutsideMerge],
    ) -> Result<()> {
        let mut pending = landings.iter().filter(|entry| !entry.recorded).peekable();
        if pending.peek().is_none() {
            return Ok(());
        }
        let _lock = self.lock()?;
        for entry in pending {
            if let Ok(mut job) = self.read(&entry.id)
                && job.status == Status::Blocked
            {
                self.refresh(&mut job)?;
            }
        }
        Ok(())
    }

    /// `roomia merge ack` / MCP `merge_ack`: the leader has seen that job `id` landed outside
    /// the queue, so the app and `roomia status` stop listing it. Acknowledging twice keeps the
    /// first time and note.
    pub fn acknowledge_outside(&self, id: &str, note: &str) -> Result<Value> {
        self.acknowledge_fixed(id, note, None, |_| None)
    }

    /// [`Self::acknowledge_fixed`] with the hand-made diff read from the room workspace.
    pub fn acknowledge_hand_fix(&self, id: &str, note: &str, fixed: Option<&str>) -> Result<Value> {
        let workspace = self
            .0
            .parent()
            .and_then(|room| Room::open(room).ok())
            .map(|room| room.workspace());
        self.acknowledge_fixed(id, note, fixed, |landing| {
            crate::landed_outside::hand_diff(workspace.as_deref()?, landing)
        })
    }

    /// [`Self::acknowledge_outside`], and with `fixed` (`--job`) also closes that job as fixed by
    /// hand: the landing `id` must be a hand landing. The job's reply, which is its note in the
    /// project log, gets the leader's note and the hand-made diff from `diff_of` (a clear mark
    /// when it returns `None`); its merge state becomes `accepted`, its chair is freed and it is
    /// unread again, so it shows once in the finished list. An unknown, dismissed or already
    /// accepted job is an error and nothing changes. Closing a job twice changes nothing.
    pub fn acknowledge_fixed(
        &self,
        id: &str,
        note: &str,
        fixed: Option<&str>,
        diff_of: impl FnOnce(&crate::landed_outside::OutsideLanding) -> Option<String>,
    ) -> Result<Value> {
        use crate::landed_outside::{OutsideKind, hand_fix_note};
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if job.status == Status::Blocked {
            self.refresh(&mut job)?;
        }
        let mut target = match fixed {
            Some(fixed) if fixed != id => {
                let mut other = self
                    .read(fixed)
                    .with_context(|| format!("job {fixed} is unknown"))?;
                if other.status == Status::Blocked {
                    self.refresh(&mut other)?;
                }
                Some(other)
            }
            _ => None,
        };
        let closing = fixed.map(|_| target.as_ref().unwrap_or(&job));
        if closing.is_some_and(Job::hand_fixed) {
            let ack = job.outside_ack.clone();
            return Ok(
                json!({"id": job.id, "acknowledged": ack, "closed": fixed, "already": true}),
            );
        }
        let landing = job.landed_outside();
        ensure!(
            landing.is_some(),
            "job {id} did not land outside the merge queue; there is nothing to acknowledge"
        );
        if let (Some(fixed), Some(closing)) = (fixed, closing) {
            ensure!(
                landing.as_ref().and_then(|landing| landing.kind) == Some(OutsideKind::HandLanding),
                "job {id} did not land by hand (it is a bypass), so job {fixed} cannot be closed as fixed by hand"
            );
            ensure!(
                closing.dismissed.is_none(),
                "job {fixed} was dismissed; it cannot be closed as fixed by hand"
            );
            ensure!(
                !closing.status.pending(),
                "job {fixed} is still {}; wait for it to finish or cancel it first",
                format!("{:?}", closing.status).to_lowercase()
            );
            ensure!(
                !(closing.merge_landed() && closing.landed_outside().is_none()),
                "job {fixed} is already accepted"
            );
        }
        let ack = job
            .outside_ack
            .get_or_insert_with(|| crate::landed_outside::Acknowledgement {
                at: Utc::now().to_rfc3339(),
                note: note.trim().to_owned(),
            })
            .clone();
        let Some((fixed, landing)) = fixed.zip(landing) else {
            self.save(&job)?;
            return Ok(json!({"id": job.id, "acknowledged": ack}));
        };
        let text = hand_fix_note(note, &landing, diff_of(&landing).as_deref());
        if target.is_some() {
            self.save(&job)?;
        }
        let closed = target.as_mut().unwrap_or(&mut job);
        self.close_by_hand(closed, &landing, &text)?;
        self.save(closed)?;
        self.note_completion_facts(closed, None);
        self.note_vault_completion(closed);
        Ok(json!({"id": id, "acknowledged": ack, "closed": fixed}))
    }

    /// Closes `job` as accepted after the leader fixed it by hand: `text` joins its reply, its
    /// merge outcome is `accepted`, it frees its chair and shows once more as an unread result.
    fn close_by_hand(
        &self,
        job: &mut Job,
        landing: &crate::landed_outside::OutsideLanding,
        text: &str,
    ) -> Result<()> {
        let reply_path = self.path(&job.id, "md")?;
        let reply = fs::read_to_string(&reply_path).unwrap_or_default();
        if !reply.contains(crate::landed_outside::HAND_FIX_HEADING) {
            let text = format!("{}\n\n{text}\n", reply.trim_end());
            atomic_write_private(&reply_path, text.trim_start().as_bytes())?;
        }
        let head = job
            .merge
            .as_ref()
            .and_then(|merge| merge["head"].as_str())
            .map(str::to_owned);
        job.merge = Some(
            MergeOutcome {
                state: MergeState::Accepted,
                reason: Some(format!(
                    "{}: {}",
                    crate::landed_outside::HAND_FIX_MARK,
                    landing.line()
                )),
                head,
                to: landing.commit_known.then(|| landing.commit.clone()),
                ..MergeOutcome::default()
            }
            .to_value(),
        );
        job.status = Status::Done;
        job.error = None;
        job.plan = None;
        job.phase = None;
        job.stale = false;
        let ended = *job.finished.get_or_insert_with(Utc::now);
        job.stages.record_ended(ended);
        job.seen_at = None;
        job.vacate_chair();
        Ok(())
    }

    /// The job's last merge outcome, as recorded.
    pub(crate) fn merge_value(&self, id: &str) -> Option<Value> {
        self.read(id).ok()?.merge
    }

    /// Whether a live process other than the given one merges the job now: a retry took the
    /// merge over from a process that died.
    pub(crate) fn merge_taken_over(&self, id: &str, pid: u32, birth: Option<u64>) -> bool {
        self.read(id).is_ok_and(|job| {
            job.status == Status::Merging
                && (job.pid, job.birth) != (pid, birth)
                && same_process(job.pid, job.birth_here())
        })
    }

    /// The recorded outcome of a job that is done because its work landed.
    pub(crate) fn finished_landing(&self, id: &str) -> Option<MergeOutcome> {
        let job = self.read(id).ok()?;
        if job.status != Status::Done || !job.merge_landed() {
            return None;
        }
        serde_json::from_value(job.merge?).ok()
    }

    /// The recorded outcome of a job whose work landed, also before its own process has marked
    /// the job done.
    pub(crate) fn recorded_landing(&self, id: &str) -> Option<MergeOutcome> {
        let job = self.read(id).ok()?;
        if !job.merge_landed() {
            return None;
        }
        serde_json::from_value(job.merge?).ok()
    }

    /// Whether the job may only merge alone, see [`Job::merge_alone`]. So may one without a
    /// record, which cannot say whether it needs a review.
    pub(crate) fn merges_alone(&self, id: &str) -> bool {
        self.read(id).map_or(true, |job| job.merge_alone)
    }

    /// Keeps the job out of every later merge batch.
    pub(crate) fn merge_alone(&self, id: &str) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if !job.merge_alone {
            job.merge_alone = true;
            self.save(&job)?;
        }
        Ok(())
    }

    /// Whether the sealed job still has to wait for the leader before it may land. Changes
    /// nothing, unlike [`Jobs::request_merge_review`].
    pub(crate) fn needs_merge_review(&self, id: &str, pending: &PendingMerge) -> Result<bool> {
        let _lock = self.lock()?;
        let job = self.read(id)?;
        Ok(job.status == Status::Review || self.review_reason(&job, pending, None)?.is_some())
    }

    pub(super) fn merges_from(jobs: &[Job]) -> crate::merge_queue::MergeRecords {
        let mut outside: Vec<_> = jobs
            .iter()
            .filter_map(|job| {
                let mut landing = job.landed_outside()?;
                if job.outside_ack.is_some() {
                    landing.acknowledged.clone_from(&job.outside_ack);
                }
                landing.settle();
                Some((job, landing))
            })
            .collect();
        outside.sort_unstable_by_key(|(job, _)| (std::cmp::Reverse(job.finished), &job.id));
        crate::merge_queue::MergeRecords {
            parked: Self::parked_from(jobs),
            jobs: jobs.len(),
            outside: outside
                .into_iter()
                .map(|(job, landing)| crate::merge_queue::OutsideMerge {
                    id: job.id.clone(),
                    head: job
                        .merge
                        .as_ref()
                        .and_then(|merge| merge["head"].as_str())
                        .map(str::to_owned),
                    outside: landing,
                    recorded: !job.stale,
                })
                .collect(),
        }
    }

    fn parked_from(jobs: &[Job]) -> Vec<crate::merge_queue::ParkedMerge> {
        let mut parked: Vec<_> = jobs
            .iter()
            .filter_map(|job| {
                let merge = job.merge.as_ref()?;
                (job.status == Status::Blocked && merge["state"] == "parked")
                    .then_some((job, merge))
            })
            .collect();
        parked.sort_unstable_by_key(|(job, _)| (std::cmp::Reverse(job.finished), &job.id));
        parked
            .into_iter()
            .map(|(job, merge)| crate::merge_queue::ParkedMerge {
                id: job.id.clone(),
                reason: merge["reason"].clone(),
                head: merge["head"].as_str().map(str::to_owned),
            })
            .collect()
    }

    /// Runs `act` under the jobs lock when job `id` is not running, queued or merging, so no
    /// merge retry can claim its checkout meanwhile. A job with no record counts as idle.
    pub(crate) fn while_idle<T>(&self, id: &str, act: impl FnOnce() -> Result<T>) -> Result<T> {
        let _lock = self.lock()?;
        match self.read(id) {
            Ok(mut job) => {
                self.refresh(&mut job)?;
                ensure!(
                    !job.status.pending(),
                    "job {id} is still {}; wait for it to finish or cancel it first",
                    format!("{:?}", job.status).to_lowercase()
                );
            }
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) => {}
            Err(error) => return Err(error),
        }
        act()
    }

    /// Runs `act` under the jobs lock when job `id` can no longer return to its session
    /// ([`Job::session_ended`]; a job with no record has none), or ended more than
    /// `retention_days` days before `now` without being queued or running (0: never). Otherwise
    /// returns why not.
    pub(crate) fn when_session_ended_or_old<T>(
        &self,
        id: &str,
        retention_days: u32,
        now: DateTime<Utc>,
        act: impl FnOnce() -> Result<T>,
    ) -> Result<Result<T, String>> {
        let _lock = self.lock()?;
        match self.read(id) {
            Ok(job) if !job.session_ended() && !job.ended_before_retention(retention_days, now) => {
                return Ok(Err(format!(
                    "job {id} is {} and may still return to its checkout",
                    format!("{:?}", job.status).to_lowercase()
                )));
            }
            Ok(_) => {}
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) => {}
            Err(error) => return Err(error),
        }
        act().map(Ok)
    }

    pub(crate) fn can_clean_worktree(&self, id: &str) -> Result<bool> {
        match self.read(id) {
            Ok(job) => Ok(job.status == Status::Done && job.merge_landed()),
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) =>
            {
                Ok(true)
            }
            Err(error) => Err(error),
        }
    }

    /// Updates the phase on the same job record that holds the merge outcome.
    pub(crate) fn set_phase(&self, id: &str, phase: &str) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        let mut changed = false;
        if matches!(job.status, Status::Running | Status::Merging)
            && job.phase.as_deref() != Some(phase)
        {
            job.phase = Some(phase.into());
            changed = true;
        }
        if job.status == Status::Merging && job.stages.record_entered_merge_queue(Utc::now()) {
            changed = true;
        }
        if changed {
            self.save(&job)?;
        }
        Ok(())
    }

    /// Records that a merge gate test command of the job starts now; `admitted` says that
    /// admission let it, so its memory was granted.
    pub(crate) fn record_test_command_started(
        &self,
        id: &str,
        folder: &Path,
        command: &str,
        admitted: bool,
    ) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if job.status != Status::Merging {
            return Ok(());
        }
        let now = Utc::now();
        if admitted {
            job.stages.record_gate_memory_granted(now);
        }
        job.stages.test_commands.push(TestCommandTime {
            folder: folder.to_owned(),
            command: command.into(),
            started: now,
            finished: None,
        });
        self.save(&job)
    }

    /// Records that the merge gate test command started last as `command` in `folder` ended.
    pub(crate) fn record_test_command_finished(
        &self,
        id: &str,
        folder: &Path,
        command: &str,
    ) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        let Some(run) =
            job.stages.test_commands.iter_mut().rev().find(|run| {
                run.finished.is_none() && run.folder == folder && run.command == command
            })
        else {
            return Ok(());
        };
        run.finished = Some(Utc::now());
        self.save(&job)
    }

    /// Keeps the sealed commit of a fix round: after an approval, only what a fix round changed
    /// outside the declaration brings the job back to review.
    pub(crate) fn note_fix_head(&self, id: &str, head: &str) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        job.fix_head = Some(head.into());
        self.save(&job)
    }

    /// Moves the job into the merge queue and frees its chair for queued jobs (#318).
    pub fn enter_merge(&self, id: &str) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if job.status == Status::Merging
            && job
                .repair
                .as_ref()
                .is_some_and(|repair| repair.answer.is_some())
        {
            return Ok(());
        }
        ensure!(
            job.status.seated() && !job.stopping,
            "{} is not running, so it cannot enter the merge queue",
            job.label()
        );
        let now = Utc::now();
        job.waiting_on = None;
        job.status = Status::Merging;
        job.phase = Some("queued".into());
        job.merge_started = Some(now);
        if !self.may_wait_for_review(&job, None) {
            job.stages.record_entered_merge_queue(now);
        }
        job.yield_chair();
        self.save(&job)
    }

    /// Saves the repair before the batch removes the original queue entry. Replaying the
    /// split after a crash keeps a repair that was already saved.
    pub(crate) fn save_batch_repair(
        &self,
        id: &str,
        approved_at: Option<DateTime<Utc>>,
        repair: Repair,
    ) -> Result<bool> {
        let _lock = self.lock()?;
        let mut job = match self.read(id) {
            Ok(job) => job,
            Err(_) if !self.path(id, "json")?.try_exists()? => return Ok(false),
            Err(error) => return Err(error),
        };
        if !job.can_recover_merge() || job.review_approved_at() != approved_at {
            return Ok(false);
        }
        if job.repair.is_none() {
            job.repair = Some(repair);
            job.merge_alone = true;
            job.phase = Some("waiting for repair after the batch failed".into());
            self.save(&job)?;
        }
        roomia_platform::fs::sync_dir(&self.0)?;
        Ok(true)
    }

    pub(crate) fn batch_repair(&self, id: &str) -> Option<Repair> {
        self.read(id).ok()?.repair
    }

    /// The adapter gives its subprocess this locked, empty file as stdin, so a crash of the
    /// Roomia runner does not let a second repair start while the subprocess is still alive.
    #[cfg(unix)]
    pub(crate) fn try_batch_repair_lock(&self, id: &str) -> Result<Option<File>> {
        use std::os::unix::fs::OpenOptionsExt as _;
        let file = roomia_platform::fs::create_private(
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .custom_flags(nix::libc::O_NOFOLLOW),
        )
        .open(self.path(id, "repair-lock")?)?;
        match file.try_lock_file() {
            Ok(()) => Ok(Some(file)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(error.into()),
        }
    }

    fn batch_repair_runner_exited(&self, job: &Job, repair: &Repair) -> Result<bool> {
        if repair.rounds.is_none() || from_earlier_boot(repair.started_boot) {
            return Ok(true);
        }
        // The probe unlocks what it took: closing alone leaves the lock held while a process
        // forked meanwhile has a copy of the descriptor, and the next probe reads a live repair.
        #[cfg(unix)]
        return Ok(self
            .try_batch_repair_lock(&job.id)?
            .map(UnlockOnDrop)
            .is_some());
        // Windows locks belong to the runner even if a child inherits the handle.
        #[cfg(not(unix))]
        {
            let _ = job;
            Ok(false)
        }
    }

    /// Starts a replacement for a dead repair owner. The caller holds the merge turn, so a
    /// surviving entry for the solo gate can be left to ordinary queue recovery.
    pub(crate) fn recover_batch_repairs(
        &self,
        room: &Room,
        queued: impl Fn(&str) -> Result<bool>,
    ) -> Result<()> {
        for job in self.records_cached()? {
            if job.repair.is_none()
                || !job.can_recover_merge()
                || runner_alive(&self.0, &job.id, job.pid, job.birth_here())
            {
                continue;
            }
            let _lock = self.lock()?;
            let mut job = self.read(&job.id)?;
            let Some(repair) = &job.repair else { continue };
            if !job.can_recover_merge()
                || runner_alive(&self.0, &job.id, job.pid, job.birth_here())
                || (repair.answer.is_some() && queued(&job.id)?)
                || !self.batch_repair_runner_exited(&job, repair)?
            {
                continue;
            }
            let spawned = match self.spawn_review_runner(room, &job.id, None) {
                Ok(spawned) => spawned,
                Err(error) => {
                    crate::merge_queue::note_repair_recovery(
                        room,
                        &job.id,
                        &format!("could not restart the repair: {error:#}"),
                    );
                    continue;
                }
            };
            let now = Utc::now();
            if let Some(finished) = job.finished.take() {
                job.started += (now - finished).max(chrono::Duration::zero());
            }
            job.pid = spawned.id();
            job.stamp_process();
            job.status = Status::Merging;
            job.merge_started.get_or_insert(now);
            job.error = None;
            job.phase = Some("recovering repair after the batch failed".into());
            job.stale = false;
            job.yield_chair();
            self.save(&job)?;
            roomia_platform::fs::sync_dir(&self.0)?;
            crate::merge_queue::note_repair_recovery(
                room,
                &job.id,
                "restarting the interrupted merge after a batch failure",
            );
            spawned.release();
        }
        Ok(())
    }

    /// A failed repair may still go to its own gate, unless it was stopped or broke a rule.
    pub(crate) fn skip_batch_repair(&self, id: &str, head: &str) -> Result<bool> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if job.stopping
            || job.violation.is_some()
            || !matches!(job.status, Status::Running | Status::Merging)
            || !save_batch_answer(&mut job, RepairAnswer::from_reply(head.into(), ""), None)
        {
            return Ok(false);
        }
        self.save(&job)?;
        roomia_platform::fs::sync_dir(&self.0)?;
        Ok(true)
    }

    /// Counts a failed merge queue test run of the job and decides what follows (#350). Rounds
    /// that end are saved here with the job's `check` result; a round that starts is saved by
    /// [`Jobs::begin_fix`], so one that never got a chair does not count. A run that landed is
    /// counted by [`Jobs::record_queue_run`].
    pub(crate) fn after_queue_test(
        &self,
        id: &str,
        policy: &CheckPolicy,
        cannot_resume: Option<&str>,
        run: CheckRun,
    ) -> Result<(Next, Rounds)> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        let (next, rounds) = count_queue_test(&mut job, policy, cannot_resume, run);
        if matches!(next, Next::Ended(_)) {
            job.fix_rounds = Some(rounds.clone());
            self.save(&job)?;
        }
        Ok((next, rounds))
    }

    /// The `check` result saved on a job whose test run passed.
    pub(crate) fn passed_check(&self, id: &str) -> Option<GateOutcome> {
        let check = self.read(id).ok()?.result?.get("check")?.clone();
        serde_json::from_value::<GateOutcome>(check)
            .ok()
            .filter(|check| check.state == GateState::Passed)
    }

    /// The rounds of a job to send back because it only wrote under `deliverables/` (#390), or
    /// `None` when it was sent back before. [`Jobs::begin_fix`] saves them, so a send-back that
    /// never got a chair does not count.
    pub(crate) fn send_back_rounds(&self, id: &str) -> Result<Option<Rounds>> {
        let _lock = self.lock()?;
        let mut rounds = self.read(id)?.fix_rounds.unwrap_or_default();
        Ok((!std::mem::replace(&mut rounds.sent_back, true)).then_some(rounds))
    }

    /// The test runs and fix rounds counted on the job so far.
    pub(crate) fn rounds(&self, id: &str) -> Result<Option<Rounds>> {
        let _lock = self.lock()?;
        Ok(self.read(id)?.fix_rounds)
    }

    /// Puts back the rounds from before a fix round that no account could run (#339): like one
    /// that never got a chair, it does not count.
    pub(crate) fn restore_rounds(&self, id: &str, rounds: Option<Rounds>) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        job.fix_rounds = rounds;
        self.save(&job)
    }

    /// Seats a job whose tests failed in the merge queue and sets it running again for a fix
    /// round (#350). It has already left the queue, so waiting for the chair holds up no other
    /// job, and neither the merge nor that wait counts as runtime.
    pub(crate) fn begin_fix(&self, id: &str, rounds: Rounds) -> Result<()> {
        let batch = self.take_chair(id, Status::Merging, |job| {
            // The attempt is discarded: its outcome leaves the record and the saved result.
            let discarded = MergeOutcome {
                state: MergeState::Accepted,
                ..MergeOutcome::default()
            };
            apply_merge_result(job, &discarded, &Value::Null)?;
            if let Some(result) = job.result.as_mut().and_then(Value::as_object_mut) {
                result.remove("merge");
                result.remove("check");
            }
            job.merge = None;
            job.shell_seen = false;
            finish_merge_timing_at(job, Utc::now());
            job.finished = None;
            job.status = Status::Running;
            job.phase = Some(if rounds.resumes == 0 {
                "sent back to change the declared files".to_owned()
            } else {
                format!(
                    "fixing round {} ({} tokens spent)",
                    rounds.resumes,
                    rounds.tokens.saturating_add(rounds.fix_tokens)
                )
            });
            job.provisional = None;
            job.error = None;
            job.seen_at = None;
            if let Some(repair) = job.repair.as_mut().filter(|repair| repair.answer.is_none()) {
                repair.rounds = Some(rounds);
                repair.started_boot = current_boot();
            } else {
                job.fix_rounds = Some(rounds);
            }
            if current_id().as_deref() != Some(id) {
                // As for a review revision: a cancel would signal this process, which does more
                // than run the job.
                job.plan = None;
            }
            job.pid = process::id();
            job.stamp_process();
            Ok(job
                .repair
                .as_ref()
                .is_some_and(|repair| repair.answer.is_none()))
        })?;
        if batch {
            roomia_platform::fs::sync_dir(&self.0)?;
        }
        Ok(())
    }

    pub(crate) fn add_fix_tokens(&self, id: &str, usage: Usage) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        let rounds = job.fix_rounds.get_or_insert_default();
        rounds.fix_tokens = rounds
            .fix_tokens
            .saturating_add(usage.input_tokens)
            .saturating_add(usage.output_tokens);
        self.save(&job)
    }

    /// What the job has used so far, as its saved result says.
    pub(crate) fn saved_usage(&self, id: &str) -> Result<Usage> {
        let result = self.read(id)?.result.unwrap_or_default();
        let tokens = |name: &str| result[name].as_u64().unwrap_or_default();
        Ok(Usage {
            input_tokens: tokens("input_tokens"),
            cached_tokens: tokens("cached_tokens"),
            output_tokens: tokens("output_tokens"),
        })
    }

    /// Saves the result of a fix round over the one before it, with the tokens and the time of
    /// both.
    pub(crate) fn save_fix_result(&self, id: &str, head: String, mut round: Value) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        ensure!(job.status.seated() && !job.stopping, "job cancelled");
        let answer = RepairAnswer::from_reply(head, round["text"].as_str().unwrap_or_default());
        let usage = Usage {
            input_tokens: round["input_tokens"].as_u64().unwrap_or_default(),
            output_tokens: round["output_tokens"].as_u64().unwrap_or_default(),
            ..Usage::default()
        };
        let batch = save_batch_answer(&mut job, answer, Some(usage));
        let mut result = job.result.take().unwrap_or_else(|| json!({}));
        for name in ["input_tokens", "cached_tokens", "output_tokens"] {
            let tokens = |value: &Value| value[name].as_u64().unwrap_or_default();
            round[name] = tokens(&result).saturating_add(tokens(&round)).into();
        }
        let seconds = |value: &Value| value["seconds"].as_f64().unwrap_or_default();
        round["seconds"] = (seconds(&result) + seconds(&round)).into();
        let object = result.as_object_mut().context("missing job result")?;
        if let Value::Object(round) = round {
            object.extend(round);
        }
        object.remove("text");
        object.insert("id".into(), id.into());
        job.result = Some(result);
        self.save(&job)?;
        if batch {
            roomia_platform::fs::sync_dir(&self.0)?;
        }
        Ok(())
    }

    /// Ends a job whose fix round failed in a process that is not its own runner.
    pub(crate) fn finish_failed_fix(&self, id: &str, error: &anyhow::Error) -> Result<()> {
        self.finish_run(id, Err(error), true)
    }

    /// Gives a call that goes on with the job's own work the estimate and the time limits the
    /// job started with.
    pub(crate) fn keep_limits(&self, id: &str, config: &mut Config) -> Result<()> {
        let job = self.read(id)?;
        let limit =
            |seconds: Option<f64>| seconds.and_then(|s| Duration::try_from_secs_f64(s).ok());
        config.estimate = job.estimate;
        config.timeout = limit(job.timeout_seconds).unwrap_or(config.timeout);
        config.hard_timeout = limit(job.hard_timeout_seconds).unwrap_or(config.hard_timeout);
        Ok(())
    }

    /// Runs `run` as part of the job: as it is in the job's own runner, and with the job's log
    /// open in any other process (an approval, `roomia merge retry`).
    pub(crate) fn as_job<T>(&self, id: &str, run: impl FnOnce() -> Result<T>) -> Result<T> {
        if current_id().as_deref() == Some(id) {
            return run();
        }
        let log = roomia_platform::fs::open_private_append(&self.path(id, "log")?, true)?;
        with_output(Some(self), id, log, false, run)
    }

    /// Reopens a blocked merge after reattaching to its worktree. Only one retry can claim it.
    pub fn begin_merge_retry(&self, room: &Room, id: &str) -> Result<(String, PendingMerge)> {
        self.reopen_merge(
            room,
            id,
            |job| {
                ensure!(
                    job.status == Status::Blocked && !job.merge_landed(),
                    "job {} has no parked or blocked merge",
                    job.id
                );
                ensure!(
                    !job.review_rejected(),
                    "job {} was rejected. Use from_saved to start from its saved work",
                    job.id
                );
                Ok(())
            },
            |_| Ok(()),
        )
    }

    /// `job_salvage` (comms C12): a job that died mid-work (failed, timed out or hit a limit)
    /// and kept its checkout seals that checkout and sends it through the merge
    /// queue, as a finished job would, instead of leaving the leader Git commands to run. Its
    /// partial reply, or a line saying there was none, becomes the job's reply.
    /// `job_continue` (comms C12): the ID and the brief that resume the session of a job that
    /// died mid-work, telling the agent where it was cut off. The call itself goes through
    /// `call_agent` with `continue` set to the ID, so it meets every check a new call meets.
    pub fn continuation(&self, selector: &str) -> Result<(String, String)> {
        let job = {
            let _lock = self.lock()?;
            let id = self
                .resolve(selector)
                .or_else(|_| self.resolve_id(selector))?;
            let mut job = self.read(&id)?;
            self.refresh(&mut job)?;
            job
        };
        ensure!(
            matches!(
                job.status,
                Status::Failed | Status::Timeout | Status::LimitHit | Status::StoppedAtLimit
            ),
            "{} is {:?}: job_continue resumes a job that failed, timed out or hit a limit; \
             call_agent with continue set to its ID resumes any other finished job",
            job.label(),
            job.status
        );
        ensure!(
            !job.stopping,
            "{} was cancelled; call_agent with continue set to its ID resumes it on purpose",
            job.label()
        );
        ensure!(
            job.session.is_some(),
            "{} kept no session to resume; job_salvage lands what its kept checkout holds",
            job.label()
        );
        let cut = job
            .error
            .as_deref()
            .and_then(|error| error.lines().next())
            .map(|line| line.chars().take(300).collect::<String>())
            .unwrap_or_else(|| "no error recorded".into());
        let status = format!("{:?}", job.status).to_lowercase();
        let brief = format!(
            "You were cut off before you finished ({status}: {cut}). This resumes your session: \
             pick up where you stopped, finish the task, and reply as it asked. Check the files \
             first: edits from before the cut are only here if the job ran in this checkout or \
             was salvaged."
        );
        Ok((job.id, brief))
    }

    pub fn begin_salvage(&self, room: &Room, selector: &str) -> Result<(String, PendingMerge)> {
        // A chair (`3X`), `id ID` or a bare job ID, as `job_cancel` takes.
        let id = self
            .resolve(selector)
            .or_else(|_| self.resolve_id(selector))?;
        self.reopen_merge(
            room,
            &id,
            |job| {
                ensure!(
                    matches!(
                        job.status,
                        Status::Failed
                            | Status::Timeout
                            | Status::LimitHit
                            | Status::StoppedAtLimit
                    ),
                    "{} is {:?}: only a job that failed, timed out or hit a limit can be \
                     salvaged",
                    job.label(),
                    job.status
                );
                ensure!(
                    !job.stopping,
                    "{} was cancelled; its checkout is kept, but it is not salvaged",
                    job.label()
                );
                Ok(())
            },
            |job| {
                let reply = self.path(&job.id, "md")?;
                if !reply.is_file() {
                    let line = format!(
                        "Salvaged: the agent stopped before its reply ({:?}: {}). Its kept \
                         checkout went through the merge queue.\n",
                        job.status,
                        job.error.as_deref().unwrap_or("failed")
                    );
                    atomic_write_private(&reply, line.as_bytes())?;
                }
                job.result = Some(json!({
                    "agent": job.agent,
                    "salvaged": {"status": job.status, "error": job.error},
                }));
                Ok(())
            },
        )
    }

    /// For a job that died mid-work and kept its checkout: the two ways to keep the work
    /// instead of losing it (comms C12), shown with its failure result.
    pub(super) fn salvage_offer(&self, job: &Job) -> Option<Value> {
        if !matches!(
            job.status,
            Status::Failed | Status::Timeout | Status::LimitHit | Status::StoppedAtLimit
        ) || job.stopping
        {
            return None;
        }
        let room = Room::open(self.0.parent()?).ok()?;
        let checkout = crate::workspace::job_checkout(&room, &job.id)?;
        Some(json!({
            "checkout": checkout,
            "job_salvage": job.id,
            "continue": job.session.is_some().then_some(&job.id),
            "hint": "job_salvage lands the kept checkout through the merge queue and its tests. \
                     call_agent with continue set to this job ID resumes the agent's session \
                     instead; its new checkout starts from the room branch, so salvage first if \
                     the agent should see its earlier edits.",
        }))
    }

    /// The chair a retried merge runs on, under the jobs lock: the job's own chair while no
    /// other job holds or was seated on it, else any free chair, else none.
    pub(super) fn retry_chair(&self, job: &Job) -> Result<Option<usize>> {
        let room = self.0.parent().context("missing room")?;
        let capacity = RoomPolicy::load(room)?.chairs;
        let mut others = self.records()?;
        others.retain(|other| other.id != job.id);
        let mut occupied = HashSet::new();
        for other in &mut others {
            self.refresh(other)?;
            if other.occupies_chair() {
                occupied.extend(other.chair);
            }
        }
        let current = job.chair.filter(|chair| {
            *chair <= capacity
                && !occupied.contains(chair)
                && others.iter().all(|other| {
                    // A job seated there since the chair was released has taken it over.
                    other.chair != Some(*chair) || other.started < job.started
                })
        });
        Ok(current.or_else(|| (1..=capacity).find(|chair| !occupied.contains(chair))))
    }

    /// Reattaches to the kept worktree of a finished job and moves the job to `Merging`, under
    /// the jobs lock, so only one caller can claim it. `check` runs before the worktree is
    /// sealed (committed), `prepare` after.
    fn reopen_merge(
        &self,
        room: &Room,
        id: &str,
        check: impl FnOnce(&Job) -> Result<()>,
        prepare: impl FnOnce(&mut Job) -> Result<()>,
    ) -> Result<(String, PendingMerge)> {
        let _lock = self.lock()?;
        let id = self.resolve_id(id)?;
        let mut job = self.read(&id)?;
        if job.status == Status::Merging || job.in_revision() || job.repair.is_some() {
            // Nothing may have noticed yet that the process merging or revising the job died.
            self.refresh(&mut job)?;
        }
        check(&job)?;
        if let Some(repair) = &job.repair {
            ensure!(
                self.batch_repair_runner_exited(&job, repair)?,
                "the repair for job {} may still be running; the checkout is kept",
                job.id
            );
        }
        let pending = PendingMerge::load(room, &id)
            .with_context(|| format!("{} has no kept checkout to merge", job.label()))?;
        prepare(&mut job)?;
        let now = Utc::now();
        // A retry only waits to merge, so it gives its chair to the queue (#318) and returns to
        // it afterwards. Where another job was seated there since, it remembers a free one.
        // Record the old assignment before shifting the start below so a job seated there keeps
        // it.
        let own = self.retry_chair(&job)?;
        job.end_conversation();
        if let Some(chair) = job.chair.take()
            && own != Some(chair)
        {
            job.vacated_chairs.insert(chair, job.started);
        }
        job.chair = own;
        if let Some(finished) = job.finished.take() {
            job.started += (now - finished).max(chrono::Duration::zero());
        }
        job.merge_started = Some(now);
        job.merge_retried = true;
        next_vault_attempt(&mut job);
        job.status = Status::Merging;
        job.phase = Some("queued".into());
        // The checkout may have been fixed by hand since the agent stopped.
        job.provisional = None;
        if !self.may_wait_for_review(&job, Some(&pending.head)) {
            job.stages.record_entered_merge_queue(now);
        }
        job.pid = process::id();
        job.stamp_process();
        job.leader_call = Some(this_process());
        job.error = None;
        job.seen_at = None;
        job.dismissed = None;
        job.chair_freed = None;
        job.yield_chair();
        self.save(&job)?;
        Ok((id, pending))
    }

    /// Keeps the agent result available if a different runner recovers the merge.
    pub(crate) fn save_merge_result(&self, id: &str, mut result: Value) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        ensure!(job.status.seated() && !job.stopping, "job cancelled");
        // The reply was already saved by the adapter.
        let object = result.as_object_mut().context("missing job result")?;
        object.remove("text");
        object.insert("id".into(), id.into());
        job.result = Some(result);
        self.save(&job)
    }

    /// Stores the merge queue's outcome on the job. A merging job whose work landed is done with
    /// the same save: its process can die before it calls `finish_merge`, and nothing would
    /// finish the job later. So is a recovered entry, which has no original runner left.
    pub fn record_merge(&self, id: &str, merge: Value) -> Result<()> {
        self.record_queue_run(id, merge, None)
    }

    /// [`Jobs::record_merge`] with the test run `[check]` reads, for a run that landed or failed:
    /// `check` goes into the same save as the outcome, so no reader and no crash finds the job
    /// finished without it. A landed run is counted here. For a failed one
    /// [`Jobs::after_queue_test`] still decides what follows; until it has, `check` says the agent
    /// was not resumed, which stays true if this process dies first.
    pub(crate) fn record_queue_run(
        &self,
        id: &str,
        merge: Value,
        run: Option<(CheckPolicy, CheckRun)>,
    ) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if job.landed_outside().is_some() {
            return Ok(());
        }
        let mut finished_here = false;
        if let Ok(outcome) = serde_json::from_value::<MergeOutcome>(merge.clone()) {
            let landed = outcome.state.landed();
            if landed
                || outcome.state == MergeState::Cancelled
                || job
                    .repair
                    .as_ref()
                    .is_some_and(|repair| repair.answer.is_some())
            {
                job.repair = None;
            }
            apply_merge_result(&mut job, &outcome, &merge)?;
            if let Some((policy, run)) = run {
                let unresumed = (!landed).then_some("roomia did not resume it");
                let (_, rounds) = count_queue_test(&mut job, &policy, unresumed, run);
                // A failed run is counted by `after_queue_test`.
                if landed {
                    job.fix_rounds = Some(rounds);
                }
            }
            // A stop can arrive after the fast-forward but before the outcome is written.
            let cancelled_after_landing = landed
                && job.status == Status::Failed
                && job.error.as_deref() == Some(CANCELLED_ERROR)
                && job.merge_started.is_some();
            // A status refresh may already have blocked the job when its merging process died;
            // the process that lands it in a batch, or recovers its entry, still decides the
            // outcome.
            let interrupted = job.status == Status::Blocked
                && job.error.as_deref() == Some(MERGE_INTERRUPTED_ERROR);
            // A failed batch split can leave a blocked job with a recoverable entry.
            // Acceptance alone can also mean nothing moved. Only a recorded landing
            // supersedes a block for a reason other than an interrupted merge.
            let recovered_landing = job.status == Status::Blocked
                && outcome.recovered
                && landed
                && landing_commit(&merge).is_some();
            let merging = job.status == Status::Merging;
            if ((merging || interrupted) && (landed || outcome.recovered))
                || recovered_landing
                || (outcome.outside.is_some() && (merging || job.status == Status::Blocked))
                || cancelled_after_landing
            {
                self.complete_merge(&mut job, landed, outcome.reason);
                finished_here = true;
            }
        }
        job.merge = Some(merge);
        self.save(&job)?;
        if let Some(landing) = job.landed_outside()
            && let Some(room) = self.0.parent()
        {
            crate::landed_outside::note_minutes(room, &job.id, &landing);
        }
        if finished_here {
            self.note_completion_facts(&job, None);
            self.note_vault_completion(&mut job);
        }
        Ok(())
    }

    /// Finishes a merging job. Calls after a recorded cancellation or completion are harmless.
    pub fn finish_merge(&self, id: &str, ok: bool, error: Option<String>) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if job.status == Status::Merging {
            self.complete_merge(&mut job, ok, error);
            self.save(&job)?;
            self.note_completion_facts(&job, None);
            self.note_vault_completion(&mut job);
        }
        Ok(())
    }

    fn complete_merge(&self, job: &mut Job, ok: bool, error: Option<String>) {
        let now = Utc::now();
        finish_merge_timing_at(job, now);
        job.plan = None;
        job.status = if ok { Status::Done } else { Status::Blocked };
        job.stages.record_ended(now);
        self.restore_chair(job);
        job.error = (!ok).then(|| error.unwrap_or_else(|| "merge blocked".into()));
        self.note_overrun(job);
    }

    /// The merge outcome or the saved reply of `job` says that its work is not finished.
    fn left_unfinished(&self, job: &Job) -> bool {
        job.merge
            .as_ref()
            .and_then(|merge| merge["reason"].as_str())
            .is_some_and(|reason| reason.starts_with("unfinished: "))
            || self
                .path(&job.id, "md")
                .ok()
                .and_then(|path| fs::read_to_string(path).ok())
                .is_some_and(|reply| crate::vault::declared_unfinished(&reply).is_some())
    }

    /// `roomia merge close` and the no-changes dismissal: closes a parked or blocked job as
    /// accepted with `reason` recorded in its merge outcome. Nothing landed, so the kept checkout
    /// stays. With `only_unchanged` a job that is unfinished or whose branch adds something is
    /// left alone (`Ok(None)`); otherwise it is an error when the job is not parked or blocked.
    pub fn close_merge(
        &self,
        room: &Room,
        id: &str,
        reason: &str,
        only_unchanged: bool,
    ) -> Result<Option<Value>> {
        let reason = reason.trim();
        ensure!(!reason.is_empty(), "closing a merge needs a reason");
        let _lock = self.lock()?;
        let id = self.resolve_id(id)?;
        let mut job = self.read(&id)?;
        if job.status == Status::Blocked {
            self.refresh(&mut job)?;
        }
        let open = job.status == Status::Blocked && !job.merge_landed();
        if only_unchanged && !open {
            return Ok(None);
        }
        ensure!(open, "job {} has no parked or blocked merge", job.id);
        // Work that is missing is not "no changes": an unfinished job stays blocked (#412).
        if only_unchanged && self.left_unfinished(&job) {
            return Ok(None);
        }
        if only_unchanged && !merge_queue::adds_nothing(room, &id).unwrap_or(false) {
            return Ok(None);
        }
        // A job whose merging process died reads blocked while the queue's recovery lands it.
        self.ensure_not_landing(&id, "closed")?;
        let head = job
            .merge
            .as_ref()
            .and_then(|merge| merge["head"].as_str())
            .map(str::to_owned);
        job.merge = Some(
            MergeOutcome {
                state: MergeState::Accepted,
                reason: Some(reason.to_owned()),
                head,
                ..MergeOutcome::default()
            }
            .to_value(),
        );
        job.status = Status::Done;
        job.error = None;
        job.plan = None;
        job.phase = None;
        job.stale = false;
        let ended = *job.finished.get_or_insert_with(Utc::now);
        job.stages.record_ended(ended);
        job.seen_at = None;
        job.vacate_chair();
        self.save(&job)?;
        self.note_completion_facts(&job, None);
        self.note_vault_completion(&mut job);
        Ok(Some(
            json!({"id": job.id, "closed": true, "reason": reason}),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finish_from_merging_gives_done_or_blocked_and_keeps_the_merge_record() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        for id in ["good", "bad", "refused"] {
            seated(&jobs, id, 1)?;
            jobs.enter_merge(id)?;
            assert_eq!(jobs.read(id)?.status, Status::Merging);
        }
        jobs.record_merge("good", json!({"state": "accepted"}))?;
        jobs.finish("good", Ok(json!({"text": "done"})))?;
        let good = jobs.read("good")?;
        assert_eq!(good.status, Status::Done);
        assert_eq!(good.merge, Some(json!({"state": "accepted"})));

        let error = anyhow::anyhow!("tests failed");
        jobs.finish("bad", Err(&error))?;
        let bad = jobs.read("bad")?;
        assert_eq!(bad.status, Status::Blocked);
        assert_eq!(bad.error.as_deref(), Some("tests failed"));
        assert!(!bad.status.pending());

        jobs.record_merge(
            "refused",
            json!({"state": "blocked", "reason": "conflict in a.rs"}),
        )?;
        jobs.finish("refused", Ok(json!({"text": "done"})))?;
        let refused = jobs.read("refused")?;
        assert_eq!(refused.status, Status::Blocked);
        let view = jobs.view(&refused, 100)?;
        assert_eq!(view["blocked_reason"], "conflict in a.rs");
        assert_eq!(view["merge"]["state"], "blocked");
        Ok(())
    }

    /// The process of a merging job can die between the recorded landing and `finish_merge`, when
    /// its queue entry is already gone and no recovery comes by.
    #[test]
    fn a_recorded_landing_ends_the_job_without_its_own_process() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        for (id, state, status) in [
            ("landed", "accepted", Status::Done),
            ("untested", "accepted_unverified", Status::Done),
            ("failed", "tests_failed", Status::Merging),
        ] {
            seated(&jobs, id, 1)?;
            jobs.enter_merge(id)?;
            jobs.record_merge(id, json!({"state": state}))?;
            assert_eq!(jobs.read(id)?.status, status, "{id}");
        }

        let mut dead = jobs.read("landed")?;
        dead.pid = u32::MAX;
        jobs.save(&dead)?;
        jobs.reconcile()?;

        let landed = jobs.read("landed")?;
        assert_eq!(landed.status, Status::Done);
        assert_eq!(landed.error, None);
        assert!(landed.finished.is_some());
        Ok(())
    }

    /// The owner of a batch saw the job's process alive and then recorded the landing as not
    /// recovered. The process died in between, and a refresh noticed that first.
    #[test]
    fn a_landing_completes_a_job_a_refresh_blocked_as_interrupted() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        for (id, state, status) in [
            ("landed", "accepted", Status::Done),
            ("failed", "tests_failed", Status::Blocked),
        ] {
            seated(&jobs, id, 1)?;
            jobs.enter_merge(id)?;
            let mut job = jobs.read(id)?;
            job.pid = u32::MAX;
            jobs.save(&job)?;
            jobs.reconcile()?;
            let blocked = jobs.read(id)?;
            assert_eq!(blocked.status, Status::Blocked);
            assert_eq!(blocked.error.as_deref(), Some(MERGE_INTERRUPTED_ERROR));

            jobs.record_merge(id, json!({"state": state}))?;

            let job = jobs.read(id)?;
            assert_eq!(job.status, status, "{id}");
            assert_eq!(job.error.is_none(), status == Status::Done, "{id}");
        }
        Ok(())
    }

    #[test]
    fn recovery_finishes_a_dead_runners_job_with_its_saved_reply() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        for (id, state, status) in [
            ("landed", "accepted", "done"),
            ("conflict", "conflict", "blocked"),
        ] {
            seated(&jobs, id, 1)?;
            jobs.save_reply(id, "agent reply")?;
            jobs.save_merge_result(id, json!({"text": "agent reply", "agent": "codex"}))?;
            jobs.enter_merge(id)?;
            let mut job = jobs.read(id)?;
            job.pid = u32::MAX;
            jobs.save(&job)?;
            let merge = json!({"state": state, "reason": "merge outcome", "recovered": true});
            jobs.record_merge(id, merge.clone())?;
            let view = jobs.status(Some(id))?;
            assert_eq!(view["status"], status);
            assert!(view["merge_seconds"].is_number());
            let result = jobs.result(id)?;
            assert_eq!(result["text"], "agent reply");
            assert_eq!(result["merge"], merge);
            if status == "blocked" {
                assert_eq!(view["blocked_reason"], "merge outcome");
                assert_eq!(result["worktree_merge_blocked"], true);
            }
        }
        Ok(())
    }

    #[test]
    fn a_merge_whose_process_died_is_blocked_and_a_later_recovery_still_lands_it() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let jobs = Jobs::at(temp.path().join("jobs"));
        fs::create_dir(&jobs.0)?;
        let config = Config::default();
        let now = Utc::now();

        let mut live = Job::running("live1".into(), "claude", &config, "task", process::id());
        live.status = Status::Merging;
        live.merge_started = Some(now);
        jobs.save(&live)?;

        let mut dead = Job::running("dead1".into(), "claude", &config, "task", u32::MAX);
        dead.status = Status::Merging;
        dead.background = Some(true);
        dead.started = now - chrono::TimeDelta::minutes(5);
        dead.merge_started = Some(now - chrono::TimeDelta::minutes(2));
        jobs.save(&dead)?;

        let summaries = statusline_jobs(temp.path());
        let status = |id: &str| {
            summaries
                .iter()
                .find(|job| job.id == id)
                .map(|job| job.status)
        };
        assert_eq!(status("live1"), Some(Status::Merging));
        assert_eq!(status("dead1"), Some(Status::Blocked));

        jobs.reconcile()?;
        assert_eq!(jobs.read("live1")?.status, Status::Merging);
        let blocked = jobs.read("dead1")?;
        assert_eq!(blocked.status, Status::Blocked);
        assert_eq!(blocked.error.as_deref(), Some(MERGE_INTERRUPTED_ERROR));
        assert!(blocked.finished.is_some());
        assert!(blocked.merge_started.is_none());
        // Time in the merge queue is not runtime.
        assert!(blocked.started >= now - chrono::TimeDelta::minutes(3));

        // Another queue process recovers the dead entry and lands it.
        jobs.record_merge("dead1", json!({"state": "accepted", "recovered": true}))?;
        let landed = jobs.read("dead1")?;
        assert_eq!(landed.status, Status::Done);
        assert_eq!(landed.error, None);
        assert!(landed.merge_landed());

        // A recovered outcome does not reopen a job blocked for another reason.
        let mut other = Job::running("other1".into(), "claude", &config, "task", u32::MAX);
        other.status = Status::Blocked;
        other.error = Some("merge blocked".into());
        other.finished = Some(now);
        jobs.save(&other)?;
        jobs.record_merge("other1", json!({"state": "accepted", "recovered": true}))?;
        assert_eq!(jobs.read("other1")?.status, Status::Blocked);
        Ok(())
    }
}
