use super::*;
use crate::meeting::{
    Approval,
    edits::{EditRequest, EditRevision},
};
use roomia_i18n::t;

/// Why anyone but the user is refused the approval of a meeting guest's changes, whatever
/// `[merge] approver` says.
const GUEST_USER_ONLY: &str = "a meeting guest made these changes, so only the user can approve \
    them. Ask the user to approve them in the Jobs tab of the Roomia app, or with roomia merge \
    review and roomia merge approve in their own terminal";

fn missing_record(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|error| error.kind() == io::ErrorKind::NotFound)
}

pub(super) fn review_verdict(action: ReviewAction, reason: &str) -> Result<ReviewVerdict> {
    let reason = reason.trim();
    ensure!(!reason.is_empty(), "give a reason for the review decision");
    Ok(ReviewVerdict {
        action,
        reason: reason.into(),
        at: Utc::now(),
        log_offset: None,
    })
}

impl Job {
    pub(super) fn review_approved_at(&self) -> Option<DateTime<Utc>> {
        let verdict = self.reviews.last()?.verdict.as_ref()?;
        (verdict.action == ReviewAction::Approved).then_some(verdict.at)
    }

    /// Whether the last review is the user's own approval of exactly `commit`. That approval
    /// leaves the user's mark with the time of the verdict. An approval by the leader, one that
    /// `[merge] unanswered_review` wrote and a mark made without approving do not.
    pub(super) fn user_approved(&self, commit: &str) -> bool {
        self.reviews
            .last()
            .is_some_and(|review| review.commit == commit)
            && self.review_approved_at().is_some_and(|at| {
                let mut approval = reviewed::Marks::default();
                approval.set(Reviewer::User, commit, at);
                json!(self.marks)["user"] == json!(approval)["user"]
            })
    }
}

impl Jobs {
    pub(crate) fn review_reason_of(&self, id: &str) -> Option<String> {
        self.read(id).ok()?.review_reason
    }

    pub(crate) fn has_review(&self, id: &str) -> bool {
        self.read(id).is_ok_and(|job| !job.reviews.is_empty())
    }

    /// The queue also handles checkouts without a job record. An unreadable record, however,
    /// must go through request_merge_review, which reports the read error under the lock.
    pub(crate) fn is_meeting_guest(&self, id: &str) -> bool {
        match self.read(id) {
            Ok(job) => job.meeting_guest,
            Err(error) => !missing_record(&error),
        }
    }

    pub(crate) fn waiting_for_review(&self, id: &str) -> bool {
        self.read(id).is_ok_and(|job| job.status == Status::Review)
    }

    pub(crate) fn review_approved_at(&self, id: &str) -> Option<DateTime<Utc>> {
        self.read(id).ok()?.review_approved_at()
    }

    /// Yield the queue turn whenever the sealed commit still needs a verdict.
    pub(crate) fn request_merge_review(
        &self,
        id: &str,
        pending: &PendingMerge,
        base: Option<&str>,
    ) -> Result<bool> {
        // Before the lock: the reviewer's call takes a chair and can take minutes.
        self.auto_review_with(id, pending, base, &|room, instance, config, prompt| {
            instance.adapter().adapter(config).call(room, prompt)
        })?;
        let _lock = self.lock()?;
        let mut job = match self.read(id) {
            Ok(job) => job,
            // With nothing to review, a missing record holds nothing up.
            Err(error)
                if missing_record(&error)
                    && pending.worktree.sealed_paths(&pending.head)?.is_empty()
                    && pending.worktree.left_out_files(&[])?.is_empty() =>
            {
                return Ok(false);
            }
            Err(error) => return Err(error),
        };
        let Some(reason) = self.review_reason(&job, pending, base)? else {
            return Ok(false);
        };
        ensure!(
            matches!(job.status, Status::Merging | Status::Review)
                || (job.status == Status::Blocked
                    && job.error.as_deref() == Some(MERGE_INTERRUPTED_ERROR)),
            "{} cannot go to leader review",
            job.label()
        );
        if job.status != Status::Review {
            let room = self.0.parent().context("missing room")?;
            let user_only =
                job.meeting_guest || RoomPolicy::load(room)?.merge.approver == Approver::User;
            job.review_reason = Some(if user_only {
                format!("{reason}; only the user can approve it")
            } else {
                reason
            });
            self.open_review(&mut job, pending, base)?;
        }
        Ok(true)
    }

    fn open_review(&self, job: &mut Job, pending: &PendingMerge, base: Option<&str>) -> Result<()> {
        let now = Utc::now();
        if job.merge_started.is_some() || job.finished.is_none() {
            finish_merge_timing_at(job, now);
        }
        // A review from before a replay started from work the job no longer stands on, and one from
        // before a reset can start from a room commit the branch lost.
        let last = match job.reviews.last().map(|review| review.base.as_str()) {
            Some(base)
                if !pending.worktree.replayed_from(base)
                    && !pending.worktree.discarded(base)? =>
            {
                Some(base)
            }
            _ => None,
        };
        let base = base
            .or(pending.worktree.resolved_on(&pending.head)?)
            .or(last)
            .unwrap_or_else(|| pending.worktree.review_base())
            .to_owned();
        job.reviews.push(ReviewRequest {
            base,
            commit: pending.head.clone(),
            requested: now,
            receipt: None,
            verdict: None,
            dropped: None,
            followup: Default::default(),
        });
        job.marks.keep(&pending.head);
        job.status = Status::Review;
        job.stages.record_waiting_for_review(now);
        // A review waits for the leader, who may send it back: it holds its chair if it can.
        self.restore_chair(job);
        job.phase = Some(REVIEW_PHASE.into());
        job.merge = None;
        job.error = None;
        job.seen_at = None;
        self.save(job)
    }

    /// Caller holds the jobs lock. Resealing catches edits made since the review was requested.
    pub(super) fn review_checkout(
        &self,
        room: &Room,
        job: &mut Job,
    ) -> Result<(PendingMerge, bool)> {
        let pending = PendingMerge::load(room, &job.id)?;
        let changed = job.reviews.last().context("missing review request")?.commit != pending.head;
        if changed {
            self.open_review(job, &pending, None)?;
        }
        Ok((pending, changed))
    }

    pub(super) fn review_job(&self, selector: &str) -> Result<Job> {
        let job = self.read(&self.resolve(selector)?)?;
        ensure!(
            job.status == Status::Review,
            "{} is not {REVIEW_PHASE}",
            job.id
        );
        Ok(job)
    }

    /// Only the diff response exposes the receipt for this request.
    pub fn review_diff(&self, room: &Room, selector: &str) -> Result<Value> {
        let _lock = self.lock()?;
        let mut job = self.review_job(selector)?;
        let (pending, diff) = self.prepare_diff(room, &mut job)?;
        let review = job.reviews.last().context("missing review request")?;
        let mut result = json!({"id": job.id, "commit": review.commit, "base": review.base,
                                "diff": null, "receipt": review.receipt});
        // A file list that cannot be read only drops the note.
        if let Ok(files) = pending.worktree.paths_between(&review.base, &review.commit) {
            auto_review::note_risk(&mut result, &files, &diff);
        }
        // Moved in afterwards: `json!` would copy it.
        result["diff"] = diff.into();
        if let Some(auto) = job.waiting_auto_review() {
            result["auto_review"] = json!(auto);
        }
        Ok(result)
    }

    fn prepare_diff(&self, room: &Room, job: &mut Job) -> Result<(PendingMerge, String)> {
        let (pending, _) = self.review_checkout(room, job)?;
        let review = job.reviews.last_mut().context("missing review request")?;
        let diff = pending.worktree.review_diff(&review.base, &review.commit)?;
        review
            .receipt
            .get_or_insert_with(crate::leaders::new_run_id);
        self.save(job)?;
        Ok((pending, diff))
    }

    // Meeting operations hold the jobs lock across the meeting update. Never resolve the
    // recorded ID as a chair or prefix. The speaking job can be a different, read-only job.
    fn meeting_job(&self, edit: &EditRequest, agent: &str) -> Result<Job> {
        let job = self.read(edit.job.as_deref().context("missing guest job")?)?;
        ensure!(
            job.meeting_guest && job.agent == agent && job.access.as_ref() == Some(&edit.access),
            "the job does not match the guest edit"
        );
        Ok(job)
    }

    pub(crate) fn meeting_diff(
        &self,
        room: &Room,
        meeting: &str,
        edit: &EditRequest,
        agent: &str,
    ) -> Result<(EditRevision, String, String)> {
        let mut job = self.meeting_job(edit, agent)?;
        ensure!(
            job.status == Status::Review,
            "{} is not {REVIEW_PHASE}",
            job.id
        );
        let (_, diff) = self.prepare_diff(room, &mut job)?;
        let review = job.reviews.pop().context("missing review request")?;
        Ok((
            EditRevision {
                base: review.base,
                commit: review.commit,
                requested: review.requested,
                approval: Approval::Pending,
                origin: edit.origin(meeting)?,
            },
            review.receipt.context("missing receipt")?,
            diff,
        ))
    }

    fn meeting_revision(&self, edit: &EditRequest, agent: &str) -> Result<Job> {
        let job = self.meeting_job(edit, agent)?;
        let shown = edit.review.as_ref().context("missing edit review")?;
        let review = job.reviews.last().context("missing review request")?;
        ensure!(
            review.requested == shown.requested
                && review.base == shown.base
                && review.commit == shown.commit,
            "the guest review changed. {REVIEW_HINT}"
        );
        Ok(job)
    }

    /// A crash can leave the job's answer ahead of the meeting. No receipt is reissued or
    /// consumed when reading it back. A mark alone, silence or a leader verdict cannot count.
    pub(crate) fn meeting_verdict(
        &self,
        edit: &EditRequest,
        agent: &str,
    ) -> Result<Option<Approval>> {
        let job = self.meeting_revision(edit, agent)?;
        let review = job.reviews.last().context("missing review request")?;
        if job.user_approved(&review.commit) {
            Ok(Some(Approval::Approved))
        } else if job.review_rejected() && review.followup.rejected_by == Some(Reviewer::User) {
            Ok(Some(Approval::Rejected))
        } else {
            ensure!(
                review.verdict.is_none() && job.status == Status::Review,
                "no matching person verdict"
            );
            Ok(None)
        }
    }

    pub(crate) fn answer_meeting_edit(
        &self,
        room: &Room,
        edit: &EditRequest,
        agent: &str,
        receipt: &str,
        approve: bool,
        program: Option<&Path>,
    ) -> Result<()> {
        let mut job = self.meeting_revision(edit, agent)?;
        ensure!(
            job.status == Status::Review,
            "{} is not {REVIEW_PHASE}",
            job.id
        );
        let review = job.reviews.last().context("missing review request")?;
        ensure!(
            review.verdict.is_none() && review.receipt.as_deref() == Some(receipt),
            "the guest review changed. {REVIEW_HINT}"
        );
        let reason = t(
            "meeting.edit_verdict",
            "Guest {seat} edits for meeting turn {turn}",
        )
        .replace("{seat}", &edit.seat.to_string())
        .replace("{turn}", &edit.turn.to_string());
        if approve {
            self.hand_off_locked(room, Reviewer::User, job, receipt, &reason, &[], program)?;
        } else {
            // Ordinary rejection saves even unseen changes. Here only the displayed SHA may
            // be rejected. Use the same sealed head for the check and the saved work.
            let (pending, changed) = self.review_checkout(room, &mut job)?;
            ensure!(!changed, "job commit changed. {REVIEW_HINT}");
            let verdict = review_verdict(ReviewAction::Rejected, &reason)?;
            self.record_rejection(room, Reviewer::User, &mut job, pending, verdict)?;
        }
        Ok(())
    }

    /// The changes of the diff in review that can be dropped from it or take a line note (#170).
    /// `commit` is the one the diff showed; another one in review by now is an error.
    pub fn review_units(
        &self,
        room: &Room,
        selector: &str,
        commit: &str,
    ) -> Result<Vec<crate::workspace::hunks::Unit>> {
        let _lock = self.lock()?;
        let job = self.review_job(selector)?;
        let review = job.reviews.last().context("missing review request")?;
        ensure!(review.commit == commit, "job commit changed. {REVIEW_HINT}");
        crate::workspace::Worktree::load(room, &job.id)?.units(&review.base, commit)
    }

    /// What the last approval of the job left out, when it left anything out.
    pub(crate) fn dropped_note(&self, id: &str) -> Option<String> {
        self.read(id).ok()?.reviews.pop()?.dropped
    }

    /// Records the leader's approval for a merge this process runs.
    #[cfg(test)]
    pub(crate) fn approve_review(
        &self,
        room: &Room,
        selector: &str,
        receipt: &str,
        reason: &str,
    ) -> Result<(String, PendingMerge, String)> {
        self.approve_review_by(room, Reviewer::Leader, selector, receipt, reason, &[])
    }

    /// Records the approval of `by` for a merge this process runs. `drop` names the changes of
    /// the diff to leave out, by their [`Jobs::review_units`] ids.
    pub(crate) fn approve_review_by(
        &self,
        room: &Room,
        by: Reviewer,
        selector: &str,
        receipt: &str,
        reason: &str,
        drop: &[usize],
    ) -> Result<(String, PendingMerge, String)> {
        let _lock = self.lock()?;
        let job = self.review_job(selector)?;
        let (job, pending, diff) =
            self.record_approval(room, by, job, receipt, reason, drop, |job, pending| {
                job.pid = process::id();
                job.leader_call = Some(this_process());
                let review = job.reviews.last().context("missing review request")?;
                pending.worktree.review_diff(&review.base, &review.commit)
            })?;
        Ok((job.id, pending, diff))
    }

    /// Records the leader's approval and leaves the merge to a detached runner (#326). Returns
    /// the job's state without waiting for the queue or the tests.
    pub fn hand_off_approval(
        &self,
        room: &Room,
        selector: &str,
        receipt: &str,
        reason: &str,
    ) -> Result<Value> {
        self.hand_off_approval_by(room, Reviewer::Leader, selector, receipt, reason, &[], None)
    }

    /// As [`Jobs::hand_off_approval`], for the party `by`, leaving out the changes `drop` (ids
    /// of [`Jobs::review_units`]). A caller that is not roomia itself (the app) names the
    /// `roomia` program to run as `program`.
    #[allow(clippy::too_many_arguments)]
    pub fn hand_off_approval_by(
        &self,
        room: &Room,
        by: Reviewer,
        selector: &str,
        receipt: &str,
        reason: &str,
        drop: &[usize],
        program: Option<&Path>,
    ) -> Result<Value> {
        let _lock = self.lock()?;
        let job = self.review_job(selector)?;
        self.hand_off_locked(room, by, job, receipt, reason, drop, program)
    }

    #[allow(clippy::too_many_arguments)]
    fn hand_off_locked(
        &self,
        room: &Room,
        by: Reviewer,
        job: Job,
        receipt: &str,
        reason: &str,
        drop: &[usize],
        program: Option<&Path>,
    ) -> Result<Value> {
        // Dropped before the jobs lock on any error, so an unrecorded runner never starts work.
        let mut runner = None;
        let (job, pending, ()) =
            self.record_approval(room, by, job, receipt, reason, drop, |job, _| {
                let spawned = self.spawn_review_runner(room, &job.id, program)?;
                job.pid = runner.insert(spawned).id();
                // Nobody waits for this merge, so its end must reach the leader as a notice.
                job.background = Some(true);
                job.leader_call = None;
                Ok(())
            })?;
        if let Some(runner) = runner {
            runner.release();
        }
        let mut result = json!({
            "id": job.id,
            "status": job.status,
            "phase": job.phase(),
            "approved_commit": pending.head,
            "next": "The merge runs in the background. A notice follows when it lands or stops; job_status shows its progress.",
        });
        if let Some(note) = job
            .reviews
            .last()
            .and_then(|review| review.dropped.as_deref())
        {
            result["dropped"] = note.into();
        }
        Ok(result)
    }

    /// Checks the receipt and records the approval. Once every check has passed, `assign` sets
    /// the `pid` of the process that will merge and returns what its caller needs; an error there
    /// records nothing. The caller holds the jobs lock.
    #[allow(clippy::too_many_arguments)]
    fn record_approval<T>(
        &self,
        room: &Room,
        by: Reviewer,
        mut job: Job,
        receipt: &str,
        reason: &str,
        drop: &[usize],
        assign: impl FnOnce(&mut Job, &PendingMerge) -> Result<T>,
    ) -> Result<(Job, PendingMerge, T)> {
        ensure!(
            by == Reviewer::User || RoomPolicy::load(room.path())?.merge.approver != Approver::User,
            USER_ONLY
        );
        let verdict = review_verdict(ReviewAction::Approved, reason)?;
        ensure!(by == Reviewer::User || !job.meeting_guest, GUEST_USER_ONLY);
        let (mut pending, changed) = self.review_checkout(room, &mut job)?;
        ensure!(!changed, "job commit changed. {REVIEW_HINT}");
        let review = job.reviews.last_mut().context("missing review request")?;
        ensure!(
            review.receipt.as_deref() == Some(receipt),
            "supply the receipt from the current diff. {REVIEW_HINT}"
        );
        // With changes left out, another commit is approved: built now, and the checkout moves
        // to it only once nothing else can refuse the approval.
        let mut partial = None;
        if !drop.is_empty() {
            let ids: std::collections::BTreeSet<usize> = drop.iter().copied().collect();
            let (kept, names) =
                pending
                    .worktree
                    .commit_without(&review.base, &pending.head, &ids)?;
            review.commit.clone_from(&kept);
            partial = Some((std::mem::replace(&mut pending.head, kept), names));
        }
        let approved_at = verdict.at;
        review.receipt = None;
        review.verdict = Some(verdict);
        // An approval is a review of the diff whose receipt it gave.
        job.marks.set(by, &review.commit, approved_at);
        start_approved_merge(&mut job, approved_at);
        let assigned = assign(&mut job, &pending)?;
        if let Some((whole, names)) = partial {
            let worktree = &pending.worktree;
            let (branch, patch) = worktree.save_dropped(room, &whole, &pending.head)?;
            worktree.take_commit(&whole, &pending.head)?;
            let count = names.len();
            let note = format!(
                "the approval dropped {count} change(s): {}. The whole work is on branch \
                 {branch}; the dropped part alone is in {}",
                first_few(names.into_iter(), count),
                patch.display()
            );
            job.warnings.push(note.clone());
            let review = job.reviews.last_mut().context("missing review request")?;
            review.dropped = Some(note);
        }
        job.stamp_process();
        job.seen_at = None;
        job.yield_chair();
        self.save(&job)?;
        Ok((job, pending, assigned))
    }

    /// Starts `job-run` for a recorded review decision. The caller holds the jobs lock, which
    /// the runner needs before it can read the record, and saves the runner's PID there.
    pub(super) fn spawn_review_runner(
        &self,
        room: &Room,
        id: &str,
        program: Option<&Path>,
    ) -> Result<SpawnedRunner> {
        let current = program
            .map(Path::to_owned)
            .or_else(|| env::current_exe().ok());
        let runner = runner_path(current.as_deref(), env::var_os("PATH"))
            .context("cannot find an executable roomia job runner")?;
        let log = roomia_platform::fs::open_private_append(&self.path(id, "log")?, true)?;
        let child = runner_command(&runner, room, id, log)?
            .spawn()
            .context("could not start job runner")?;
        let spawned = SpawnedRunner(Some(child), room.path().to_owned(), id.to_owned());
        // The record names this pid next; its scoped lock must exist first so a status reader
        // in another PID namespace sees the startup grace rather than a dead runner.
        create_handoff_lock(&self.0, id, spawned.id())?;
        Ok(spawned)
    }

    /// The review decision this process was started for, or `None` for an ordinary job run. Only
    /// the process the record names may act on it.
    pub fn review_work(&self, id: &str) -> Result<Option<ReviewWork>> {
        // A new job's runner must take its runner lock at once, not wait here for the jobs lock.
        if !self.read(id).is_ok_and(|job| {
            !job.reviews.is_empty() || job.reverts.is_some() || job.repair.is_some()
        }) {
            return Ok(None);
        }
        let _lock = self.lock()?;
        let job = self.read(id)?;
        if job.pid != process::id() || job.birth != process_birth(job.pid) {
            return Ok(None);
        }
        if job.repair.is_some() && job.status == Status::Merging {
            return Ok(Some(ReviewWork::Merge));
        }
        // A revert has no agent to run: its runner only merges it.
        if job.reverts.is_some() && job.reviews.is_empty() {
            return Ok((job.status == Status::Merging).then_some(ReviewWork::Merge));
        }
        let in_revision = job.in_revision();
        let verdict = job
            .reviews
            .last()
            .and_then(|review| review.verdict.as_ref());
        Ok(match verdict {
            Some(verdict) if in_revision => Some(ReviewWork::Revision(verdict.reason.clone())),
            Some(verdict)
                if verdict.action == ReviewAction::Approved && job.status == Status::Merging =>
            {
                Some(ReviewWork::Merge)
            }
            _ => None,
        })
    }

    /// The leader's rejection; see [`Jobs::reject_review_by`].
    pub fn reject_review(&self, room: &Room, selector: &str, reason: &str) -> Result<Value> {
        self.reject_review_by(room, Reviewer::Leader, selector, reason)
    }

    /// Rejects the work and saves it. The reply's `next_steps` lists what `by` can do next.
    pub fn reject_review_by(
        &self,
        room: &Room,
        by: Reviewer,
        selector: &str,
        reason: &str,
    ) -> Result<Value> {
        let verdict = review_verdict(ReviewAction::Rejected, reason)?;
        let lock = self.lock()?;
        let mut job = self.review_job(selector)?;
        let pending = PendingMerge::load(room, &job.id)?;
        self.record_rejection(room, by, &mut job, pending, verdict)?;
        drop(lock);
        // The work is saved as commits; the job will not return to build in its checkout.
        crate::workspace::build_cache::release_at(self.0.parent().unwrap_or(&self.0), &job.id);
        Ok(
            json!({"id": job.id, "verdict": "rejected", "work": job.work,
                  "next_steps": reviewed::next_steps(&job.id, &job.agent, by)}),
        )
    }

    fn record_rejection(
        &self,
        room: &Room,
        by: Reviewer,
        job: &mut Job,
        pending: PendingMerge,
        verdict: ReviewVerdict,
    ) -> Result<()> {
        let review = job.reviews.last_mut().context("missing review request")?;
        let work = pending
            .worktree
            .save_review(room, &review.base, &pending.head)?;
        review.commit = pending.head;
        review.receipt = None;
        let rejected_at = verdict.at;
        let who = match by {
            Reviewer::Leader => "Leader",
            Reviewer::User => "User",
        };
        job.error = Some(format!("{who} rejected the changes: {}", verdict.reason));
        review.verdict = Some(verdict);
        review.followup.rejected_by = Some(by);
        job.status = Status::Blocked;
        job.stages.record_ended(rejected_at);
        job.phase = None;
        job.plan = None;
        job.seen_at = Some(Utc::now());
        job.vacate_chair();
        job.yielded_chair = None;
        job.work = Some(work);
        self.save(job)?;
        self.note_vault_completion(job);
        Ok(())
    }

    pub(crate) fn run_review_revision(
        &self,
        selector: &str,
        note: &str,
        run: impl FnOnce(&str) -> Result<Value>,
    ) -> Result<Value> {
        let mut verdict = review_verdict(ReviewAction::SentBack, note)?;
        let id = {
            let _lock = self.lock()?;
            self.revisable_job(selector)?.id
        };
        // Scoped liveness for the revision runner: `.run` stays free, as the merge queue reads
        // it as every entry of the job being alive.
        let _handoff = hold_handoff_lock(&self.0, &id, process::id())?;
        // The agent resumes only in a chair, which a review may have to wait for (#318).
        let log = self.take_chair(&id, Status::Review, |job| {
            let log = roomia_platform::fs::open_private_append(&self.path(&job.id, "log")?, false)?;
            verdict.log_offset = log.metadata().ok().map(|meta| meta.len());
            let review = job.reviews.last_mut().context("missing review request")?;
            review.receipt = None;
            review.verdict = Some(verdict);
            // The agent works again: what was reviewed is not what comes back.
            job.marks = Default::default();
            job.shown = None;
            job.status = Status::Running;
            // As when a queued revision is seated: the wait for this chair is not runtime.
            job.started = Utc::now();
            job.finished = None;
            job.plan = None;
            job.phase = None;
            job.provisional = None;
            job.fix_rounds = None;
            job.repair = None;
            job.pid = process::id();
            job.stamp_process();
            job.leader_call = Some(this_process());
            Ok(log)
        })?;
        let result = with_output(Some(self), &id, log, false, || run(&id));
        self.finish_run(&id, result.as_ref().map(Value::clone), true)?;
        result
    }

    fn revisable_job(&self, selector: &str) -> Result<Job> {
        let job = self.review_job(selector)?;
        ensure!(
            job.session.is_some(),
            "job {} has no session to resume",
            job.id
        );
        Ok(job)
    }

    /// Records the send-back and leaves the revision to a detached runner (#326). Without a free
    /// chair the job joins the queue; the runner then waits for its turn, not the caller.
    pub(crate) fn hand_off_revision(
        &self,
        room: &Room,
        selector: &str,
        note: &str,
        program: Option<&Path>,
    ) -> Result<Value> {
        let mut verdict = review_verdict(ReviewAction::SentBack, note)?;
        let _lock = self.lock()?;
        let mut job = self.revisable_job(selector)?;
        job.wants_chair_since = None;
        job.uncapped = true;
        // Without memory for it the job joins the queue too.
        let gate = self.memory_gate()?;
        let others_run = self.others_run(&job.id)?;
        let chair = self
            .free_chair_for(&job)?
            .filter(|_| self.memory_fits(gate.as_ref(), &job, process::id(), others_run));
        verdict.log_offset = fs::metadata(self.path(&job.id, "log")?)
            .ok()
            .map(|meta| meta.len());
        let review = job.reviews.last_mut().context("missing review request")?;
        review.receipt = None;
        review.verdict = Some(verdict);
        job.marks = Default::default();
        job.shown = None;
        job.status = if chair.is_some() {
            Status::Running
        } else {
            Status::Queued
        };
        job.chair = chair;
        job.yielded_chair = None;
        job.finished = None;
        job.plan = None;
        job.phase = None;
        job.provisional = None;
        job.fix_rounds = None;
        job.repair = None;
        job.seen_at = None;
        // Nobody waits for this run, so its end must reach the leader as a notice.
        job.background = Some(true);
        job.leader_call = None;
        let id = job.id.clone();
        let release = |_: &anyhow::Error| self.release_memory(&id);
        let runner = self
            .spawn_review_runner(room, &job.id, program)
            .inspect_err(release)?;
        job.pid = runner.id();
        job.stamp_process();
        self.save(&job).inspect_err(release)?;
        runner.release();
        Ok(json!({
            "id": job.id,
            "status": job.status,
            "chair": job.chair,
            "label": job.label(),
            "session": job.session,
            "next": "The agent works on your note in the background. A notice follows when the job is back in review or stops; job_status shows its progress.",
        }))
    }

    /// Runs the revision [`Jobs::hand_off_revision`] recorded, in the runner it started.
    pub(crate) fn run_handed_off_revision(
        &self,
        id: &str,
        run: impl FnOnce(&str) -> Result<Value>,
    ) -> Result<()> {
        install_cancel_handler()?;
        // The record already names this pid; hold its scoped liveness lock, not `.run`, which
        // the merge queue reads as every entry of the job being alive.
        let _handoff = hold_handoff_lock(&self.0, id, process::id())?;
        let log = roomia_platform::fs::open_private_append(&self.path(id, "log")?, false)?;
        let result = with_output(Some(self), id, log, true, || {
            if let Err(error) = self.await_chair(id) {
                self.reopen_review(id, &error)?;
                return Err(error);
            }
            run(id)
        });
        if result.is_err() && check_cancelled().is_err() {
            let _lock = self.lock()?;
            let mut job = self.read(id)?;
            if job.in_revision() && job.pid == process::id() {
                job.interrupt_revision(Utc::now());
                self.save(&job)?;
                self.note_vault_completion(&mut job);
            }
            return result.map(|_| ());
        }
        self.finish_run(id, result.as_ref().map(Value::clone), true)?;
        result.map(|_| ())
    }

    /// Puts a sent-back job that never got a chair back into leader review. A job cancelled in
    /// the queue stays cancelled.
    fn reopen_review(&self, id: &str, error: &anyhow::Error) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if job.status != Status::Queued || !job.in_revision() {
            return Ok(());
        }
        let now = Utc::now();
        let review = job.reviews.last_mut().context("missing review request")?;
        review.verdict = None;
        // A new request time gives the leader a new notice.
        review.requested = now;
        job.stop_queue_clock(now);
        job.mark_finished(now);
        job.status = Status::Review;
        job.stages.record_waiting_for_review(now);
        job.phase = Some(REVIEW_PHASE.into());
        job.file_wait = None;
        job.warnings
            .push(format!("The send-back did not start: {error:#}"));
        self.save(&job)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meeting::{Actor, Guest, Meeting, NewTurn, Seat, Setup, Speaker, TurnKind, edits};

    fn guest_review(room: &Room, jobs: &Jobs) -> Result<(String, PendingMerge)> {
        let now = Utc::now();
        let id = Meeting::create(room.path(), "Atlas", "Seed", now)?
            .id()
            .to_owned();
        let (meeting, ()) = Meeting::update(room.path(), &id, now, |meeting| {
            let seat = Seat {
                account: "codex".into(),
                model: None,
                effort: None,
            };
            meeting.set_leader(seat.clone())?;
            meeting.set_setup(Setup {
                guests: vec![Guest {
                    seat: 1,
                    runs_on: seat,
                    role: "Editor".into(),
                    instructions: String::new(),
                    can_edit: true,
                }],
                ..Setup::default()
            })?;
            meeting.start(Actor::Person, now)?;
            for _ in 0..2 {
                meeting.add_turn(
                    NewTurn {
                        speaker: Speaker::Guest(1),
                        kind: TurnKind::Message,
                        text: "Fix seed".into(),
                        job: Some("speak".into()),
                        edited: false,
                    },
                    now,
                )?;
            }
            meeting.request_edit(
                room,
                "fix",
                edits::NewEdit {
                    seat: 1,
                    turn: 1,
                    files: vec!["seed.txt".into()],
                    task: "Fix seed".into(),
                },
                now,
            )?;
            meeting.claim_edit(room, "fix", "guest")?;
            meeting.propose_plan("Ship it", vec![])?;
            meeting.conclude(false, now)
        })?;
        fs::create_dir_all(&jobs.0)?;
        seated(jobs, "guest", 1)?;
        let mut job = jobs.read("guest")?;
        job.meeting_guest = true;
        job.access = Some(meeting.edit_requests()[0].access.clone());
        jobs.save(&job)?;
        jobs.enter_merge("guest")?;
        let pending = pending_edit(room, "guest", "edited\n")?;
        assert!(jobs.request_merge_review("guest", &pending, None)?);
        Ok((id, pending))
    }

    #[cfg(unix)]
    #[test]
    fn interrupted_meeting_answers_recover_only_the_reviewed_job() -> Result<()> {
        for approve in [false, true] {
            let temp = tempfile::tempdir()?;
            let (room, _state) = review_room(&temp)?;
            let jobs = Jobs::new(&room);
            let (id, pending) = guest_review(&room, &jobs)?;
            let shown = edits::review(&room, &id, "fix")?;
            assert!(shown.diff().contains("+edited"));
            let path = Meeting::path(room.path(), &id)?;
            let before = fs::read(&path)?;
            // The test runner must not actually merge the job.
            let answer = |id: &str, actor, choice| {
                edits::answer(
                    &room,
                    id,
                    actor,
                    &shown,
                    choice,
                    // macOS has no `/bin/true`.
                    Some(Path::new("/usr/bin/true")),
                )
            };
            assert!(answer(&id, Actor::Leader, approve).is_err());
            let other = Meeting::create(room.path(), "Other", "Seed", Utc::now())?;
            fs::write(Meeting::path(room.path(), other.id())?, &before)?;
            assert!(answer(other.id(), Actor::Person, approve).is_err());
            let mut moved: Value = serde_json::from_slice(&before)?;
            moved["edits"][0]["turn"] = json!(2);
            fs::write(&path, serde_json::to_vec(&moved)?)?;
            assert!(answer(&id, Actor::Person, approve).is_err());
            assert_eq!(jobs.read("guest")?.status, Status::Review);
            fs::write(&path, &before)?;
            answer(&id, Actor::Person, approve)?;
            let job = jobs.read("guest")?;
            assert_eq!(job.user_approved(&pending.head), approve);
            if approve {
                assert_eq!(job.status, Status::Merging);
            } else {
                assert!(job.review_rejected());
                assert_eq!(
                    job.work.context("saved rejection")?.commit.as_ref(),
                    Some(&pending.head)
                );
            }
            let saved = fs::read(jobs.path("guest", "json")?)?;
            assert!(edits::recover(&room, other.id(), "fix").is_err());
            fs::write(&path, serde_json::to_vec(&moved)?)?;
            assert!(edits::recover(&room, &id, "fix").is_err());
            // Simulate losing only the last atomic write. A restart has no receipt.
            fs::write(&path, &before)?;
            assert!(answer(&id, Actor::Person, !approve).is_err());
            let recovered = edits::recover(&room, &id, "fix")?;
            let decision = if approve {
                Approval::Approved
            } else {
                Approval::Rejected
            };
            assert_eq!(recovered.turns()[0].changes, Some(decision));
            assert_eq!(recovered.turns()[0].job.as_deref(), Some("speak"));
            assert_eq!(recovered.turns()[1].changes, None);
            assert_eq!(
                recovered.plan().context("plan")?.approval,
                Approval::Pending
            );
            let revision = recovered.edit_requests()[0]
                .review
                .as_ref()
                .context("review")?;
            assert_eq!(revision.commit, pending.head);
            assert_eq!(revision.approval, decision);
            fs::write(&path, &before)?;
            answer(&id, Actor::Person, approve)?;
            answer(&id, Actor::Person, approve)?;
            assert!(answer(&id, Actor::Person, !approve).is_err());
            assert_eq!(fs::read(jobs.path("guest", "json")?)?, saved);
        }
        Ok(())
    }

    #[test]
    fn meeting_answers_require_the_guest_and_the_current_diff_receipt() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        let jobs = Jobs::new(&room);
        let (id, _) = guest_review(&room, &jobs)?;
        let shown = edits::review(&room, &id, "fix")?;
        let mut job = jobs.read("guest")?;
        job.meeting_guest = false;
        jobs.save(&job)?;
        assert!(edits::review(&room, &id, "fix").is_err());
        assert!(edits::answer(&room, &id, Actor::Person, &shown, false, None).is_err());
        job.meeting_guest = true;
        job.reviews.last_mut().context("review")?.receipt = None;
        jobs.save(&job)?;
        let fresh = edits::review(&room, &id, "fix")?;
        assert_eq!(shown.diff(), fresh.diff());
        for approve in [false, true] {
            assert!(edits::answer(&room, &id, Actor::Person, &shown, approve, None).is_err());
        }
        assert_eq!(jobs.read("guest")?.status, Status::Review);
        edits::answer(&room, &id, Actor::Person, &fresh, false, None)?;
        Ok(())
    }

    #[test]
    fn neither_meeting_answer_can_follow_a_changed_checkout() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        let jobs = Jobs::new(&room);
        let (id, pending) = guest_review(&room, &jobs)?;
        let now = Utc::now();
        Meeting::update(room.path(), &id, now, |meeting| {
            meeting.answer_plan(Actor::Person, 1, true, now)?;
            meeting.archive()
        })?;
        for approve in [false, true] {
            let shown = edits::review(&room, &id, "fix")?;
            fs::write(
                pending.worktree.path.join("seed.txt"),
                format!("new {approve}\n"),
            )?;
            let answer = || edits::answer(&room, &id, Actor::Person, &shown, approve, None);
            assert!(answer().is_err());
            assert!(edits::recover(&room, &id, "fix").is_err());
            let fresh = edits::review(&room, &id, "fix")?;
            assert_ne!(shown.diff(), fresh.diff());
            assert!(answer().is_err());
            let job = jobs.read("guest")?;
            assert_eq!(job.status, Status::Review);
            assert!(job.reviews.iter().all(|review| review.verdict.is_none()));
        }
        let meeting = Meeting::load(room.path(), &id)?;
        assert_eq!(meeting.plan().context("plan")?.approval, Approval::Approved);
        assert_eq!(meeting.pending_changes().count(), 1);
        Ok(())
    }

    #[test]
    fn an_unreadable_record_cannot_bypass_guest_review() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        crate::trust::set(&room.workspace(), true)?;
        fs::write(room.path().join("room.toml"), "[merge]\nreview = 'none'\n")?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let pending = pending_edit(&room, "guest", "guest change\n")?;
        fs::write(jobs.path("guest", "json")?, "{")?;
        let outcome = merge_queue::process(&room, &jobs, "guest", pending);
        assert_eq!(outcome.state, MergeState::Blocked, "{outcome:?}");
        assert_eq!(
            fs::read_to_string(room.workspace().join("seed.txt"))?,
            "seed\n"
        );
        Ok(())
    }

    #[test]
    fn only_the_recorded_process_carries_out_a_review_decision() -> Result<()> {
        use ReviewAction::{Approved, SentBack};

        let temp = tempfile::tempdir()?;
        let jobs = Jobs::at(temp.path().join("jobs"));
        fs::create_dir(&jobs.0)?;
        let own = process::id();
        let merge = Some(ReviewWork::Merge);
        let revision = || Some(ReviewWork::Revision("tighten it".into()));
        for (id, action, status, pid, expected) in [
            ("a1", Approved, Status::Merging, own, merge),
            ("a2", Approved, Status::Merging, u32::MAX, None),
            ("a3", Approved, Status::Done, own, None),
            ("s1", SentBack, Status::Running, own, revision()),
            ("s2", SentBack, Status::Queued, own, revision()),
            ("s3", SentBack, Status::Running, u32::MAX, None),
        ] {
            decided(&jobs, id, action, status, pid)?;
            assert_eq!(jobs.review_work(id)?, expected, "{id}");
        }
        Ok(())
    }

    #[test]
    fn a_revision_whose_process_died_is_blocked_for_a_retry() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let jobs = Jobs::at(temp.path().join("jobs"));
        fs::create_dir(&jobs.0)?;
        for (id, status) in [("seated", Status::Running), ("waiting", Status::Queued)] {
            decided(&jobs, id, ReviewAction::SentBack, status, u32::MAX)?;
            let mut job = jobs.read(id)?;
            jobs.refresh(&mut job)?;
            let blocked = jobs.read(id)?;
            assert_eq!(blocked.status, Status::Blocked, "{id}");
            assert_eq!(blocked.error.as_deref(), Some(REVISION_INTERRUPTED_ERROR));
            assert!(blocked.finished.is_some());
        }
        Ok(())
    }

    #[test]
    fn a_send_back_that_gets_no_chair_returns_to_review() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let jobs = Jobs::at(temp.path().join("jobs"));
        fs::create_dir(&jobs.0)?;
        decided(
            &jobs,
            "late",
            ReviewAction::SentBack,
            Status::Queued,
            process::id(),
        )?;
        let mut job = jobs.read("late")?;
        let requested = job.reviews[0].requested;
        job.started = Utc::now() - chrono::TimeDelta::hours(1);
        jobs.save(&job)?;
        jobs.reopen_review("late", &anyhow::anyhow!("no chair"))?;
        let late = jobs.read("late")?;
        // The hour it waited for a chair is not runtime (#349).
        assert_eq!(late.finished, Some(late.started));
        assert_eq!(late.status, Status::Review);
        assert_eq!(late.phase(), Some(REVIEW_PHASE));
        assert!(late.reviews[0].verdict.is_none());
        assert!(late.reviews[0].requested > requested);
        assert!(late.warnings[0].contains("no chair"));

        // One cancelled in the queue stays cancelled.
        decided(
            &jobs,
            "gone",
            ReviewAction::SentBack,
            Status::Failed,
            process::id(),
        )?;
        jobs.reopen_review("gone", &anyhow::anyhow!("cancelled"))?;
        assert_eq!(jobs.read("gone")?.status, Status::Failed);
        Ok(())
    }

    #[test]
    fn a_finished_revision_leaves_the_next_decision_alone() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let jobs = Jobs::at(temp.path().join("jobs"));
        fs::create_dir(&jobs.0)?;
        // Approved again, by another process, before the revision's process ended.
        decided(
            &jobs,
            "quick",
            ReviewAction::Approved,
            Status::Merging,
            u32::MAX,
        )?;
        jobs.finish_run("quick", Ok(json!({"text": "done"})), true)?;
        assert_eq!(jobs.read("quick")?.status, Status::Merging);
        Ok(())
    }

    #[test]
    fn a_send_back_that_stops_leaves_the_reviewed_commit_for_from_saved() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let idle = crate::adapter::CallTimeout::Idle(Duration::from_secs(600));
        let timeout = anyhow::Error::new(idle);
        let failure = anyhow::anyhow!("the agent errored");
        // ID, how the revision ends: an error, or none for a cancel.
        for (id, error) in [
            ("sbtime", Some(&timeout)),
            ("sbfail", Some(&failure)),
            ("sbstop", None),
        ] {
            let pending = pending_edit(&room, id, id)?;
            let mut job = Job::running(id.into(), "codex", &Config::default(), "", process::id());
            job.reviews.push(ReviewRequest {
                base: pending.worktree.review_base().into(),
                commit: pending.head.clone(),
                requested: Utc::now(),
                receipt: None,
                verdict: Some(review_verdict(ReviewAction::SentBack, "tighten it")?),
                dropped: None,
                followup: Default::default(),
            });
            jobs.save(&job)?;
            // Still revising: nothing is saved yet.
            assert!(jobs.saved_start(&room, id).is_err(), "{id}");
            match error {
                Some(error) => jobs.finish_run(id, Err(error), true)?,
                None => {
                    job.status = Status::Failed;
                    job.error = Some(CANCELLED_ERROR.into());
                    jobs.save(&job)?;
                }
            }

            let start = jobs.saved_start(&room, id)?;
            assert_eq!(start.commit, pending.head, "{id}");
            assert_eq!(start.base, pending.worktree.review_base(), "{id}");
            let work = jobs.read(id)?.work.context("saved work")?;
            assert_eq!(work.files, ["seed.txt"], "{id}");
            let child =
                crate::workspace::Worktree::create_from(&room, &format!("{id}c"), Some(&start))?;
            assert_eq!(fs::read_to_string(child.path.join("seed.txt"))?, id);
        }
        Ok(())
    }

    fn kinds(inbox: &Inbox) -> Vec<events::Kind> {
        inbox.unread.iter().map(|event| event.kind).collect()
    }

    #[test]
    fn a_provisional_result_is_readable_but_neither_unread_reviewed_nor_done() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        let jobs = Jobs::new(&room);
        let id = "pv001";
        let pending = stopped_agent(&room, &jobs, id, true)?;

        let inbox = jobs.inbox(true)?;
        assert_eq!(kinds(&inbox), [events::Kind::Provisional]);
        assert!(jobs.owed().is_none());
        assert!(crate::leader_mail::has_unread(room.path()));
        assert!(!crate::leader_mail::gates_calls(room.path()));

        let result = jobs.peek_result_with_note(id, None)?;
        assert_eq!(result["provisional"], true);
        assert_eq!(result["text"], "Done: edited seed.txt");
        assert_eq!(result["commit"], json!(pending.head));
        assert!(result["diff"].as_str().context("diff")?.contains("+edited"));
        jobs.mark_selected_seen(id)?;
        assert!(jobs.read(id)?.seen_at.is_none());
        assert!(jobs.view(&jobs.read(id)?, 100)?["provisional"].is_object());
        // Not reviewed: no receipt before the job waits for review.
        assert!(jobs.review_diff(&room, id).is_err());
        // Not done: only the wait that asks for the provisional result returns.
        assert!(jobs.wait_finish(id, Some(Duration::ZERO)).is_err());
        let early = jobs.wait_provisional(id, Some(Duration::ZERO))?;
        assert_eq!(early["provisional"], true);
        assert_eq!(early["status"], "running");
        assert!(jobs.dismiss(id).is_err());

        jobs.save_merge_result(id, json!({"agent": "codex"}))?;
        jobs.enter_merge(id)?;
        assert_eq!(jobs.peek_result_with_note(id, None)?["provisional"], true);
        assert!(jobs.request_merge_review(id, &pending, None)?);
        let in_review = jobs.peek_result_with_note(id, None)?;
        assert!(in_review["provisional"].is_null());
        assert_eq!(kinds(&jobs.inbox(true)?), [events::Kind::Review]);

        let receipt = jobs.review_diff(&room, id)?["receipt"]
            .as_str()
            .context("receipt")?
            .to_owned();
        let _ = jobs.approve_review(&room, id, &receipt, "looks good")?;
        jobs.finish_merge(id, true, None)?;
        // The landing notice is still owed to the leader.
        assert_eq!(kinds(&jobs.inbox(true)?), [events::Kind::Finished]);
        assert!(jobs.read(id)?.seen_at.is_none());
        assert!(crate::leader_mail::gates_calls(room.path()));
        Ok(())
    }
}
