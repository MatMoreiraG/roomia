//! Who reviewed a job (#226, #255): one mark per party, the leader and the user, each made on a
//! diff that party was shown (the receipt rule), before or after the job lands.

use super::*;
use crate::workspace::Worktree;

/// The agent name of a job roomia runs itself: a revert has no agent.
const REVERT_AGENT: &str = "roomia";

/// A party that reviews jobs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reviewer {
    Leader,
    User,
}

#[derive(Clone, Deserialize, Serialize)]
struct Mark {
    at: DateTime<Utc>,
    /// The commit whose diff the party was shown.
    commit: String,
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub(super) struct Marks {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    leader: Option<Mark>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    user: Option<Mark>,
}

impl Marks {
    pub(super) fn is_empty(&self) -> bool {
        self.leader.is_none() && self.user.is_none()
    }

    pub(super) fn set(&mut self, by: Reviewer, commit: &str, at: DateTime<Utc>) {
        let mark = Some(Mark {
            at,
            commit: commit.to_owned(),
        });
        match by {
            Reviewer::Leader => self.leader = mark,
            Reviewer::User => self.user = mark,
        }
    }

    /// Drops the marks made on another commit than `commit`: that work is not the one in review.
    pub(super) fn keep(&mut self, commit: &str) {
        for mark in [&mut self.leader, &mut self.user] {
            if mark.as_ref().is_some_and(|mark| mark.commit != commit) {
                *mark = None;
            }
        }
    }
}

/// The receipt of the last diff shown for a job that is not waiting for review (a waiting job's
/// receipt is on its review request).
#[derive(Clone, Deserialize, Serialize)]
pub(super) struct ShownDiff {
    commit: String,
    receipt: String,
}

/// The review tags of a job.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ReviewTags {
    pub leader: bool,
    pub user: bool,
    /// Its work is on the room branch and neither party marked it.
    pub not_reviewed: bool,
    /// Also not reviewed: the automatic reviewer cleared the commit that landed.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub auto_cleared: bool,
}

impl ReviewTags {
    pub fn is_empty(self) -> bool {
        self == Self::default()
    }
}

/// Why a job has no diff to show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoDiff {
    StillRunning,
    NothingChanged,
    /// It did not run in its own checkout, or nothing says which commit holds its work.
    NotKept,
}

impl NoDiff {
    fn text(self) -> &'static str {
        match self {
            Self::StillRunning => {
                "the job is still running; its diff opens when it waits for review or lands"
            }
            Self::NothingChanged => "the job changed nothing on the room branch",
            Self::NotKept => {
                "roomia kept no diff for this job: it did not run in its own checkout, or its \
                 commit is unknown"
            }
        }
    }
}

/// What to do with rejected work.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NextStep {
    Redo,
    Stronger,
    Effort,
    Later,
    /// Only the user can hand the choice to the leader.
    Leader,
}

impl NextStep {
    const ALL: [Self; 5] = [
        Self::Redo,
        Self::Stronger,
        Self::Effort,
        Self::Later,
        Self::Leader,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Redo => "redo",
            Self::Stronger => "stronger",
            Self::Effort => "effort",
            Self::Later => "later",
            Self::Leader => "leader",
        }
    }

    /// How the leader carries the step out for job `id`, run by `agent`.
    fn instruction(self, id: &str, agent: &str) -> String {
        match self {
            Self::Redo => format!(
                "redo with the same agent: call_agent {agent} with from_saved = \"{id}\" and a task \
                 made of the original one, a summary of that session (job_result {id}) and the notes"
            ),
            Self::Stronger => format!(
                "call a more capable agent than {agent}: the same task, summary and notes, with \
                 from_saved = \"{id}\""
            ),
            Self::Effort => format!(
                "raise the effort: call {agent} with a higher effort (an ask mark needs user approval), the same \
                 task, summary and notes, with from_saved = \"{id}\""
            ),
            Self::Later => format!(
                "leave it and decide later: the work of {id} stays saved for from_saved = \"{id}\""
            ),
            Self::Leader => "let the leader decide".into(),
        }
    }
}

impl std::str::FromStr for NextStep {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        Self::ALL
            .into_iter()
            .find(|step| step.name() == text)
            .ok_or_else(|| "expected redo, stronger, effort, later or leader".into())
    }
}

/// The options offered after `by` rejected job `id`.
pub(super) fn next_steps(id: &str, agent: &str, by: Reviewer) -> Vec<String> {
    NextStep::ALL
        .into_iter()
        .filter(|step| by == Reviewer::User || *step != NextStep::Leader)
        .map(|step| match by {
            Reviewer::Leader => step.instruction(id, agent),
            Reviewer::User => format!(
                "roomia merge next-step {id} {}: {}",
                step.name(),
                match step {
                    NextStep::Redo => "redo with the same agent from a session summary and notes",
                    NextStep::Stronger => "call a more capable agent",
                    NextStep::Effort => "raise the effort",
                    NextStep::Later => "leave it and decide later",
                    NextStep::Leader => "let the leader decide",
                }
            ),
        })
        .collect()
}

/// What happened to a review besides its verdict.
#[derive(Clone, Copy, Default, Deserialize, Serialize)]
pub(super) struct Followup {
    /// When the user sent the job to the leader's mailbox.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    asked_leader: Option<DateTime<Utc>>,
    /// Who rejected. Records from before this say nothing: the leader.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) rejected_by: Option<Reviewer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    next_step: Option<NextStep>,
    /// Nobody answered: `[merge] unanswered_review = "land"` wrote the approval, so it is no
    /// party's review.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    unanswered: bool,
}

/// What a reader of a job record shows about its review.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewState {
    pub tags: ReviewTags,
    /// What a model reader said about the commit that waits for review, or that landed.
    pub auto: Option<AutoReview>,
    pub no_diff: Option<NoDiff>,
    /// The user sent the job to the leader.
    pub asked_leader: bool,
    /// Since when the finished job has had no party's review.
    pub unreviewed_since: Option<DateTime<Utc>>,
    pub rejected_by: Option<Reviewer>,
    /// The step the user chose for the rejected work.
    pub next_step: Option<NextStep>,
    /// The job landed commits of its own that a revert job can take back.
    pub revertible: bool,
}

impl ReviewState {
    /// Unreviewed for `after` or longer at `now`, and not yet sent to the leader.
    pub fn overdue(&self, after: chrono::Duration, now: DateTime<Utc>) -> bool {
        !self.asked_leader
            && self
                .unreviewed_since
                .is_some_and(|since| now - since >= after)
    }
}

/// The job that the revert job in this record takes back whole, unless that revert came to
/// nothing: rejected, failed or dismissed without landing. A partial revert names none, because
/// the rest of that job can still be reverted. Read like [`review_state`].
pub fn standing_revert(record: &[u8], status: Status) -> Option<String> {
    let mut job: Job = serde_json::from_slice(record).ok()?;
    job.status = status;
    let nothing = !job.merge_landed()
        && (job.review_rejected()
            || job.status == Status::Failed
            || (job.dismissed.is_some() && !job.status.pending()));
    if nothing || !job.reverts_only.is_empty() {
        None
    } else {
        job.reverts
    }
}

/// The review state in the bytes of a job record (`jobs/ID.json`), for read-only readers.
/// `status` is the reader's view of the job, which knows when its process died. Reads no Git.
pub fn review_state(record: &[u8], status: Status) -> Option<ReviewState> {
    let mut job: Job = serde_json::from_slice(record).ok()?;
    job.status = status;
    let followup = job
        .reviews
        .last()
        .map(|review| review.followup)
        .unwrap_or_default();
    Some(ReviewState {
        tags: job.review_tags(),
        auto: job.current_auto_review().cloned(),
        no_diff: job.diff_source().err(),
        asked_leader: job.sent_to_leader(),
        unreviewed_since: job.unreviewed_since(),
        rejected_by: job
            .review_rejected()
            .then(|| followup.rejected_by.unwrap_or(Reviewer::Leader)),
        next_step: followup.next_step,
        revertible: job.merge_landed() && matches!(job.diff_source(), Ok(Source::Project { .. })),
    })
}

/// What the last review of a job decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Approved,
    SentBack,
    Rejected,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verdict {
    pub decision: Decision,
    pub reason: String,
}

/// What a report of a job says beyond its record's view.
#[derive(Clone, Debug, PartialEq)]
pub struct Findings {
    /// The changed files; `None` when roomia has no diff for the job.
    pub changes: Option<Result<Vec<crate::workspace::ChangedFile>, String>>,
    pub verdict: Option<Verdict>,
}

/// The changed files and the last review verdict of job `id`. Read-only: no lock is taken, no
/// receipt is recorded and nobody counts as having seen the diff.
pub fn findings(room: &Room, id: &str, now: DateTime<Utc>) -> Result<Findings> {
    let job = Jobs::new(room).projected(id, now)?;
    let changes = match job.diff_source() {
        Err(NoDiff::NothingChanged) => Some(Ok(Vec::new())),
        Err(_) => None,
        Ok(source) => Some(
            job.changed_files(room, source)
                .map_err(|error| format!("{error:#}")),
        ),
    };
    Ok(Findings {
        changes,
        verdict: job.last_verdict(),
    })
}

/// Where the diff of a job is read from.
enum Source {
    /// Waiting for review: the request's commit, in the job checkout.
    Review,
    /// Commits of the project: what `commit` adds to `from`. `base` is where a landed job
    /// started.
    Project {
        from: String,
        commit: String,
        base: Option<String>,
    },
    /// Sealed in the job checkout and not landed (merging or blocked).
    Checkout { commit: String },
}

impl Job {
    pub(super) fn review_tags(&self) -> ReviewTags {
        let mut leader = self.marks.leader.is_some();
        let user = self.marks.user.is_some();
        // Records from before the marks: an approval was the leader's review.
        if !leader && !user {
            leader = self
                .reviews
                .last()
                .filter(|review| !review.followup.unanswered)
                .and_then(|review| review.verdict.as_ref())
                .is_some_and(|verdict| verdict.action == ReviewAction::Approved);
        }
        let not_reviewed =
            !leader && !user && self.merge_landed() && self.landing_commit().is_some();
        ReviewTags {
            leader,
            user,
            not_reviewed,
            auto_cleared: not_reviewed && self.auto_cleared(),
        }
    }

    /// Since when this finished job has had no party's review: it waits for one, or its work
    /// landed with no mark.
    pub(super) fn unreviewed_since(&self) -> Option<DateTime<Utc>> {
        if self.status == Status::Review {
            let review = self.reviews.last()?;
            let open = review.verdict.is_none() && self.marks.is_empty();
            return open.then_some(review.requested);
        }
        self.finished.filter(|_| self.review_tags().not_reviewed)
    }

    fn sent_to_leader(&self) -> bool {
        self.leader_asked.is_some()
            || self
                .reviews
                .last()
                .is_some_and(|review| review.followup.asked_leader.is_some())
    }

    /// The commit an unreviewed job waits with or landed, its diff and the files it changes,
    /// read without sealing or recording anything. A file list that cannot be read is an error:
    /// nobody can tell whether the change is security sensitive.
    pub(super) fn unreviewed_diff(&self, room: &Room) -> Result<(String, String, Vec<PathBuf>)> {
        match self.diff_source() {
            Ok(Source::Review) => {
                let review = self.reviews.last().context("missing review request")?;
                let worktree = Worktree::load(room, &self.id)?;
                let diff = worktree.review_diff(&review.base, &review.commit)?;
                let files = worktree.paths_between(&review.base, &review.commit)?;
                Ok((review.commit.clone(), diff, files))
            }
            Ok(Source::Project { from, commit, base }) => {
                // The verdict is kept by commit, which the tag compares with the landed one.
                ensure!(
                    self.merge.as_ref().and_then(|merge| merge["head"].as_str())
                        == Some(commit.as_str()),
                    "{} landed outside the merge queue",
                    self.id
                );
                let project = crate::room_locator::checkout_project(room)?;
                let (base, diff) =
                    crate::workspace::diff_from(&project, &from, &commit, base.as_deref())?;
                let files = crate::workspace::merge_numstat(&project, &base, &commit)?
                    .into_iter()
                    .map(|file| PathBuf::from(file.path))
                    .collect();
                Ok((commit, diff, files))
            }
            Ok(Source::Checkout { .. }) => bail!("{}: it has not landed", self.id),
            Err(why) => bail!("{}: {}", self.id, why.text()),
        }
    }

    fn last_verdict(&self) -> Option<Verdict> {
        let verdict = self
            .reviews
            .iter()
            .rev()
            .find_map(|review| review.verdict.as_ref())?;
        Some(Verdict {
            decision: match verdict.action {
                ReviewAction::Approved => Decision::Approved,
                ReviewAction::SentBack => Decision::SentBack,
                ReviewAction::Rejected => Decision::Rejected,
            },
            reason: verdict.reason.clone(),
        })
    }

    fn changed_files(
        &self,
        room: &Room,
        source: Source,
    ) -> Result<Vec<crate::workspace::ChangedFile>> {
        match source {
            Source::Review => {
                let review = self.reviews.last().context("missing review request")?;
                let (git_dir, _) = crate::workspace::sealed_git(room, &self.id)?;
                crate::workspace::merge_numstat(&git_dir, &review.base, &review.commit)
            }
            Source::Project { from, commit, base } => {
                let project = crate::room_locator::checkout_project(room)?;
                crate::workspace::numstat_from(&project, &from, &commit, base.as_deref())
            }
            Source::Checkout { commit } => {
                crate::workspace::sealed_numstat(room, &self.id, &commit)
            }
        }
    }

    fn diff_source(&self) -> Result<Source, NoDiff> {
        match self.status {
            Status::Running | Status::Waiting | Status::Queued | Status::Handoff => {
                return Err(NoDiff::StillRunning);
            }
            Status::Review => {
                return if self.reviews.is_empty() {
                    Err(NoDiff::NotKept)
                } else {
                    Ok(Source::Review)
                };
            }
            _ => {}
        }
        let text = |key: &str| {
            self.merge
                .as_ref()
                .and_then(|merge| merge[key].as_str())
                .map(str::to_owned)
        };
        if self.merge_landed() {
            if let Some(landing) = self.landed_outside() {
                return if landing.commit_known {
                    Ok(Source::Project {
                        from: format!("{}^1", landing.commit),
                        commit: landing.commit,
                        base: None,
                    })
                } else {
                    Err(NoDiff::NotKept)
                };
            }
            if let (Some(from), Some(to)) = (text("from"), text("to")) {
                if from == to {
                    return Err(NoDiff::NothingChanged);
                }
                let base = self
                    .merge
                    .as_ref()
                    .and_then(|merge| merge["source"]["base"].as_str())
                    .map(str::to_owned);
                return text("head")
                    .map(|commit| Source::Project { from, commit, base })
                    .ok_or(NoDiff::NotKept);
            }
        }
        // Rejecting saved the commits in the project.
        if self.review_rejected()
            && let Some(review) = self.reviews.last()
        {
            return Ok(Source::Project {
                from: review.base.clone(),
                commit: review.commit.clone(),
                base: None,
            });
        }
        text("head")
            .or_else(|| self.reviews.last().map(|review| review.commit.clone()))
            .or_else(|| {
                self.provisional
                    .as_ref()
                    .map(|provisional| provisional.commit.clone())
            })
            .map(|commit| Source::Checkout { commit })
            .ok_or(NoDiff::NotKept)
    }
}

const SHOW_HINT: &str = "Read the diff again with job_review_diff or roomia merge review.";

fn mail_leader(room: &Room, summary: String, lines: Vec<String>) -> Result<()> {
    let mut envelope = crate::mailbox::Envelope::new(summary);
    envelope.jobs = lines;
    crate::leader_mail::open(room.path())?.deliver(envelope)?;
    Ok(())
}

impl Jobs {
    fn selected_job(&self, selector: &str) -> Result<Job> {
        let id = self.resolve_job_id(selector)?;
        let mut job = self.read(&id)?;
        self.refresh(&mut job)?;
        Ok(job)
    }

    /// Sends a job that waits for the user's review to the leader's mailbox, with the user's
    /// `reason` when one was written. The job keeps waiting; it is sent once per commit.
    pub fn ask_leader_review(&self, room: &Room, selector: &str, reason: &str) -> Result<Value> {
        let _lock = self.lock()?;
        let mut job = self.review_job(selector)?;
        let review = job.reviews.last_mut().context("missing review request")?;
        ensure!(
            review.followup.asked_leader.is_none(),
            "{} was already sent to the leader",
            job.id
        );
        review.followup.asked_leader = Some(Utc::now());
        let reason = reason.split_whitespace().collect::<Vec<_>>().join(" ");
        let why = if reason.is_empty() {
            String::new()
        } else {
            format!(" Their reason: {reason}")
        };
        mail_leader(
            room,
            format!("The user asks you to review job {}", job.id),
            vec![format!(
                "{} ({}): {}. {REVIEW_HINT}{why}",
                job.id,
                job.agent,
                events::first_line(&job.task, 80)
            )],
        )?;
        self.save(&job)?;
        Ok(json!({"id": job.id, "sent_to": "leader"}))
    }

    /// Sends the leader, in one message, every job that finished `after` ago or longer and still
    /// has no review (#255). Each job is sent once. Returns their ids; none is an error.
    pub fn ask_leader_overdue(
        &self,
        room: &Room,
        after: chrono::Duration,
        now: DateTime<Utc>,
    ) -> Result<Vec<String>> {
        let _lock = self.lock()?;
        let due: Vec<String> = self
            .records_cached()?
            .into_iter()
            .filter(|job| {
                !job.sent_to_leader()
                    && job
                        .unreviewed_since()
                        .is_some_and(|since| now - since >= after)
            })
            .map(|job| job.id)
            .collect();
        ensure!(!due.is_empty(), "no job is overdue for review");
        let mut jobs = Vec::new();
        let mut lines = Vec::new();
        for id in &due {
            let mut job = self.read(id)?;
            let state = if job.status == Status::Review {
                "waits for review"
            } else {
                "landed"
            };
            lines.push(format!(
                "{} ({}, {state}): {}",
                job.id,
                job.agent,
                events::first_line(&job.task, 80)
            ));
            match job.reviews.last_mut() {
                Some(review) if job.status == Status::Review => {
                    review.followup.asked_leader = Some(now);
                }
                _ => job.leader_asked = Some(now),
            }
            jobs.push(job);
        }
        mail_leader(
            room,
            format!(
                "The user asks you to review {} overdue job(s): read each with job_review_diff, \
                 then job_mark_reviewed; one that waits for review can also be approved, sent back \
                 or rejected",
                due.len()
            ),
            lines,
        )?;
        for job in &jobs {
            self.save(job)?;
        }
        Ok(due)
    }

    /// Applies `[merge] unanswered_review` to every review that nobody answered within
    /// `unanswered_after` by `now`, and lists what it did. No daemon does this: the leader's MCP
    /// server, the app and `roomia jobs` call it. A landing runs in a detached `job-run` process
    /// of `program` (this program without one). One job's error does not stop the others.
    pub fn answer_unanswered(
        &self,
        room: &Room,
        now: DateTime<Utc>,
        program: Option<&Path>,
    ) -> Result<Vec<Value>> {
        let policy = RoomPolicy::load(room.path())?.merge;
        let choice = policy.unanswered_review;
        if choice == UnansweredReview::Wait || !self.0.is_dir() {
            return Ok(Vec::new());
        }
        let after = chrono::Duration::from_std(policy.unanswered_after)
            .context("[merge] unanswered_after is too long")?;
        let due = |job: &Job| {
            job.status == Status::Review
                && !(job.meeting_guest && choice == UnansweredReview::Land)
                && job.reviews.last().is_some_and(|review| {
                    review.verdict.is_none() && now - review.requested >= after
                })
        };
        let waiting: Vec<String> = self
            .records_cached()?
            .into_iter()
            .filter(|job| due(job))
            .map(|job| job.id)
            .collect();
        let mut done = Vec::new();
        for id in waiting {
            let answered = (|| -> Result<Option<&'static str>> {
                let _lock = self.lock()?;
                let mut job = self.read(&id)?;
                // A party may have answered since the scan.
                if !due(&job) {
                    return Ok(None);
                }
                let waited = if policy.unanswered_after.is_zero() {
                    String::new()
                } else {
                    format!(
                        " within {}",
                        crate::call_policy::format_duration(policy.unanswered_after)
                    )
                };
                let why = format!("nobody answered the review{waited}; [merge] unanswered_review");
                match choice {
                    UnansweredReview::Wait => Ok(None),
                    UnansweredReview::Park => {
                        self.park_unanswered(&mut job, &why)?;
                        Ok(Some("parked"))
                    }
                    UnansweredReview::Land => Ok(self
                        .land_unanswered(room, &mut job, &why, program)?
                        .then_some("landing")),
                }
            })();
            match answered {
                Ok(Some(action)) => done.push(json!({"id": id, "action": action})),
                Ok(None) => {}
                Err(error) => done.push(json!({"id": id, "error": format!("{error:#}")})),
            }
        }
        Ok(done)
    }

    /// Sends an unanswered review to the merge queue with no party's mark, so the job reads "not
    /// reviewed". `false` leaves it waiting. The caller holds the jobs lock.
    fn land_unanswered(
        &self,
        room: &Room,
        job: &mut Job,
        why: &str,
        program: Option<&Path>,
    ) -> Result<bool> {
        let (pending, changed) = self.review_checkout(room, job)?;
        // A changed commit opened a new review, whose wait starts over.
        if changed {
            return Ok(false);
        }
        // What the automatic reviewer escalated waits for someone to look at it.
        if job.waiting_auto_review().is_some_and(|auto| !auto.cleared) {
            return Ok(false);
        }
        let review = job.reviews.last_mut().context("missing review request")?;
        // These wait in every review mode: silence never brings discarded room changes back, or
        // lands work written on a job that never landed.
        if !pending.worktree.dropped_parents().is_empty()
            || pending.worktree.discarded(&review.base)?
            || pending.worktree.restores_discarded(&pending.head)?
        {
            return Ok(false);
        }
        let verdict = review_verdict(ReviewAction::Approved, &format!("{why} = \"land\""))?;
        let approved_at = verdict.at;
        review.receipt = None;
        review.verdict = Some(verdict);
        review.followup.unanswered = true;
        start_approved_merge(job, approved_at);
        // Dropped before the jobs lock on an error, so an unrecorded runner never starts work.
        let runner = self.spawn_review_runner(room, &job.id, program)?;
        job.pid = runner.id();
        job.background = Some(true);
        job.leader_call = None;
        job.stamp_process();
        job.seen_at = None;
        job.yield_chair();
        self.save(job)?;
        runner.release();
        Ok(true)
    }

    /// Takes an unanswered review out of review as a parked merge, which frees its chair.
    /// `roomia merge retry` sends it to review again. The caller holds the jobs lock.
    fn park_unanswered(&self, job: &mut Job, why: &str) -> Result<()> {
        let commit = job
            .reviews
            .last()
            .context("missing review request")?
            .commit
            .clone();
        let reason = format!(
            "{why} = \"park\"; nothing landed. `roomia merge retry {}` sends it to review again",
            job.id
        );
        let outcome = MergeOutcome {
            state: MergeState::Parked,
            reason: Some(reason.clone()),
            head: Some(commit),
            ..MergeOutcome::default()
        };
        let merge = outcome.to_value();
        apply_merge_result(job, &outcome, &merge)?;
        job.merge = Some(merge);
        job.status = Status::Blocked;
        job.error = Some(reason);
        job.phase = None;
        job.plan = None;
        job.seen_at = None;
        job.stages.record_ended(Utc::now());
        job.vacate_chair();
        job.yielded_chair = None;
        self.save(job)?;
        self.note_vault_completion(job);
        Ok(())
    }

    /// Makes the job that takes back what the landed job `selector` changed (#170): a checkout
    /// of its own with one new commit on the room branch that reverses that job's own changes
    /// (see [`crate::workspace::Worktree::commit_revert`]), or those named in `only` by their
    /// [`Jobs::landed_units`] ids. The caller sends the returned commit through the merge queue
    /// like any other. A conflict, an unknown id or nothing left to revert refuses, with no job
    /// made. History is not rewritten, and the project's checkout is not touched. Only the user
    /// names changes in `only`.
    pub(crate) fn prepare_revert(
        &self,
        room: &Room,
        selector: &str,
        by: Reviewer,
        only: Option<&[usize]>,
    ) -> Result<(String, PendingMerge, String)> {
        ensure!(
            only.is_none() || by == Reviewer::User,
            "only the user can choose which changes of a job to revert"
        );
        let only: Option<std::collections::BTreeSet<usize>> =
            only.map(|ids| ids.iter().copied().collect());
        let _lock = self.lock()?;
        let mut job = self.selected_job(selector)?;
        ensure!(
            job.merge_landed(),
            "{}: only a landed job can be reverted",
            job.id
        );
        // A revert that is still on its way would take the same changes back twice.
        if let Some(other) = job.reverted_by.as_deref().and_then(|id| self.read(id).ok())
            && !(other.merge_landed()
                || other.review_rejected()
                || other.status == Status::Failed
                || (other.dismissed.is_some() && !other.status.pending()))
        {
            bail!(
                "job {} is already being reverted by job {}; approve, retry or dismiss that one",
                job.id,
                other.id
            );
        }
        let (from, head, base) = match job.diff_source() {
            Ok(Source::Project { from, commit, base }) => (from, commit, base),
            Ok(_) => bail!("{}: {}", job.id, NoDiff::NotKept.text()),
            Err(why) => bail!("{}: {}", job.id, why.text()),
        };
        let project = crate::room_locator::checkout_project(room)?;
        let landing = job
            .landing_commit()
            .with_context(|| format!("{}: {}", job.id, NoDiff::NothingChanged.text()))?;
        ensure!(
            crate::workspace::is_ancestor(&project, &landing, "HEAD")?,
            "the current branch does not hold the work of job {}; switch to the branch it landed on",
            job.id
        );

        let seed = RandomState::new().hash_one(Utc::now()) as u32 % ID_SPACE;
        let (id, log) = self.reserve_id(seed)?;
        drop(log);
        // `names` holds the chosen changes, and nothing when the whole job goes back.
        let prepared = (|| -> Result<(Worktree, String, Vec<PathBuf>, Vec<String>)> {
            let worktree = Worktree::create_with(room, &id, None, &[])?;
            let committed = (|| -> Result<(String, Vec<PathBuf>, Vec<String>)> {
                let (target, names) =
                    worktree.revert_target(&from, &head, base.as_deref(), only.as_ref())?;
                let subject = format!(
                    "Revert {}\"{}\"",
                    if names.is_empty() { "" } else { "part of " },
                    crate::workspace::chair_subject(&job.id, false)
                );
                let files = match worktree.commit_revert(&head, &target, &subject)? {
                    Ok(files) => files,
                    Err(conflicts) => bail!(
                        "cannot revert job {}: later changes overlap it (CONFLICT in {}). Nothing \
                         changed; revert it by hand or ask an agent to",
                        job.id,
                        conflicts.join(", ")
                    ),
                };
                ensure!(
                    !files.is_empty(),
                    "nothing to revert: the room branch no longer holds the changes of job {}",
                    job.id
                );
                Ok((worktree.seal(&id, &[])?, files, names))
            })();
            match committed {
                Ok((sealed, files, names)) => Ok((worktree, sealed, files, names)),
                Err(error) => {
                    let _ = worktree.cleanup();
                    Err(error)
                }
            }
        })();
        let (worktree, sealed, files, names) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                let _ = fs::remove_file(self.path(&id, "log")?);
                return Err(error);
            }
        };

        let who = match by {
            Reviewer::Leader => "leader",
            Reviewer::User => "user",
        };
        let title = events::first_line(&job.task, 80);
        let chosen: Vec<usize> = if names.is_empty() {
            Vec::new()
        } else {
            only.into_iter().flatten().collect()
        };
        let (what, task) = if chosen.is_empty() {
            (
                format!("the changes of job {}", job.id),
                format!("Revert job {} (asked by the {who}): {title}", job.id),
            )
        } else {
            let ids: Vec<String> = chosen.iter().map(usize::to_string).collect();
            let what = format!("only change(s) {} of job {}", ids.join(", "), job.id);
            let count = names.len();
            let task = format!(
                "Revert {what} (asked by the {who}): {}. That job: {title}",
                first_few(names.into_iter(), count)
            );
            (what, task)
        };
        let mut revert = Job::running(
            id.clone(),
            REVERT_AGENT,
            &Config::default(),
            &task,
            process::id(),
        );
        revert.account = None;
        revert.config_dir = None;
        // Roomia wrote the commit: no shell ran, and it changes exactly these files.
        revert.role = Some("junior".into());
        revert.paths = files
            .iter()
            .map(|file| file.to_string_lossy().into_owned())
            .collect();
        revert.reverts = Some(job.id.clone());
        revert.reverts_only = chosen;
        revert.result = Some(json!({"id": id, "agent": REVERT_AGENT}));
        let now = Utc::now();
        revert.status = Status::Merging;
        revert.phase = Some("queued".into());
        revert.merge_started = Some(now);
        revert.stages.record_entered_merge_queue(now);
        atomic_write(
            &self.path(&id, "md")?,
            format!(
                "Done: reverted {what} in a new commit: {}\n",
                revert.paths.join(", ")
            )
            .as_bytes(),
        )?;
        self.save(&revert)?;
        job.reverted_by = Some(id.clone());
        self.save(&job)?;
        Ok((id, PendingMerge::new(worktree, sealed), job.id))
    }

    /// Leaves the merge of the revert job `id` to a detached `job-run` process of `program`, for
    /// a caller that must not wait for the queue and the tests.
    fn hand_off_merge(&self, room: &Room, id: &str, program: Option<&Path>) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        // Dropped before the jobs lock on an error, so an unrecorded runner never starts work.
        let runner = self.spawn_review_runner(room, id, program)?;
        job.pid = runner.id();
        job.background = Some(true);
        job.stamp_process();
        self.save(&job)?;
        runner.release();
        Ok(())
    }

    /// Reverts the landed job `selector` for `by` and returns once the merge is handed to a
    /// `job-run` process of `program`. See [`Jobs::prepare_revert`] for what refuses at once.
    pub fn hand_off_revert(
        &self,
        room: &Room,
        selector: &str,
        by: Reviewer,
        program: Option<&Path>,
    ) -> Result<Value> {
        self.hand_off_revert_of(room, selector, by, None, program)
    }

    /// As [`Jobs::hand_off_revert`]; with `only`, takes back just those changes of the job, by
    /// their [`Jobs::landed_units`] ids.
    pub fn hand_off_revert_of(
        &self,
        room: &Room,
        selector: &str,
        by: Reviewer,
        only: Option<&[usize]>,
        program: Option<&Path>,
    ) -> Result<Value> {
        let (id, _, reverted) = self.prepare_revert(room, selector, by, only)?;
        if let Err(error) = self.hand_off_merge(room, &id, program) {
            self.finish_merge(&id, false, Some(format!("{error:#}")))?;
            return Err(error.context(format!(
                "job {id} holds the revert; run `roomia merge retry {id}`"
            )));
        }
        Ok(json!({"id": id, "reverts": reverted, "status": "merging"}))
    }

    /// The changes of a landed job that can be reverted one by one (#170), placed in the lines of
    /// [`Jobs::show_diff`]. They are numbered on the job's own changes, so later work on the
    /// branch never renumbers them. Empty for a job with no landed commits of its own.
    pub fn landed_units(
        &self,
        room: &Room,
        selector: &str,
    ) -> Result<Vec<crate::workspace::hunks::Unit>> {
        let job = {
            let _lock = self.lock()?;
            self.selected_job(selector)?
        };
        if !job.merge_landed() {
            return Ok(Vec::new());
        }
        let Ok(Source::Project { from, commit, base }) = job.diff_source() else {
            return Ok(Vec::new());
        };
        let project = crate::room_locator::checkout_project(room)?;
        crate::workspace::hunks::landed_units(&project, &from, &commit, base.as_deref())
    }

    /// Whether job `id` is a revert: roomia wrote its commit, and no agent can resolve or fix it.
    pub(crate) fn is_revert(&self, id: &str) -> bool {
        self.read(id).is_ok_and(|job| job.reverts.is_some())
    }

    /// Records the step the user chose for a rejected job. All but `later` go to the leader's
    /// mailbox, and only `later` can be followed by another choice.
    pub fn choose_next_step(&self, room: &Room, selector: &str, step: NextStep) -> Result<Value> {
        let _lock = self.lock()?;
        let mut job = self.selected_job(selector)?;
        ensure!(
            job.status == Status::Blocked && job.review_rejected(),
            "{} is not a rejected job",
            job.id
        );
        let review = job.reviews.last_mut().context("missing review request")?;
        ensure!(
            matches!(review.followup.next_step, None | Some(NextStep::Later)),
            "a next step for {} was already sent to the leader",
            job.id
        );
        review.followup.next_step = Some(step);
        if step != NextStep::Later {
            let notes = review
                .verdict
                .as_ref()
                .map(|verdict| {
                    verdict
                        .reason
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap_or_default();
            mail_leader(
                room,
                format!("The user chose what to do with rejected job {}", job.id),
                vec![format!(
                    "{}. Notes: {notes}",
                    step.instruction(&job.id, &job.agent)
                )],
            )?;
        }
        self.save(&job)?;
        Ok(json!({"id": job.id, "next_step": step}))
    }

    /// The diff of a job, waiting for review or already landed, with the receipt that
    /// [`Jobs::mark_reviewed`] and an approval ask for. `waiting` says the job waits for review.
    pub fn show_diff(&self, room: &Room, selector: &str) -> Result<Value> {
        let lock = self.lock()?;
        let job = self.selected_job(selector)?;
        let source = job
            .diff_source()
            .map_err(|why| anyhow::anyhow!("{}: {}", job.id, why.text()))?;
        // A file list that cannot be read only drops the risk note.
        let (base, commit, diff, files) = match source {
            Source::Review => {
                drop(lock);
                let mut result = self.review_diff(room, &format!("id {}", job.id))?;
                result["waiting"] = true.into();
                return Ok(result);
            }
            Source::Project { from, commit, base } => {
                drop(lock);
                let project = crate::room_locator::checkout_project(room)?;
                let (base, diff) =
                    crate::workspace::diff_from(&project, &from, &commit, base.as_deref())?;
                let files = crate::workspace::merge_numstat(&project, &base, &commit)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|file| PathBuf::from(file.path))
                    .collect();
                (base, commit, diff, files)
            }
            Source::Checkout { commit } => {
                // Read without sealing: looking at a blocked job changes nothing in it.
                let worktree = crate::workspace::Worktree::load(room, &job.id)?;
                let base = job
                    .reviews
                    .last()
                    .filter(|review| review.commit == commit)
                    .map_or_else(|| worktree.review_base(), |review| &review.base)
                    .to_owned();
                let diff = worktree.review_diff(&base, &commit)?;
                let files = worktree.paths_between(&base, &commit).unwrap_or_default();
                drop(lock);
                (base, commit, diff, files)
            }
        };
        let _lock = self.lock()?;
        let mut job = self.read(&job.id)?;
        let receipt = match &job.shown {
            Some(shown) if shown.commit == commit => shown.receipt.clone(),
            _ => crate::leaders::new_run_id(),
        };
        job.shown = Some(ShownDiff {
            commit: commit.clone(),
            receipt: receipt.clone(),
        });
        self.save(&job)?;
        let mut result = json!({"id": job.id, "commit": commit, "base": base, "waiting": false,
                                "diff": null, "receipt": receipt});
        auto_review::note_risk(&mut result, &files, &diff);
        // Moved in afterwards: `json!` would copy it.
        result["diff"] = diff.into();
        Ok(result)
    }

    /// Records that `by` reviewed the job, on the diff whose `receipt` it got. It approves and
    /// lands nothing.
    pub fn mark_reviewed(
        &self,
        room: &Room,
        selector: &str,
        by: Reviewer,
        receipt: &str,
    ) -> Result<Value> {
        let _lock = self.lock()?;
        let mut job = self.selected_job(selector)?;
        let source = job
            .diff_source()
            .map_err(|why| anyhow::anyhow!("{}: {}", job.id, why.text()))?;
        let commit = match source {
            Source::Review => {
                let (_, changed) = self.review_checkout(room, &mut job)?;
                ensure!(!changed, "job commit changed. {SHOW_HINT}");
                let review = job.reviews.last().context("missing review request")?;
                (review.receipt.as_deref() == Some(receipt)).then(|| review.commit.clone())
            }
            Source::Project { commit, .. } | Source::Checkout { commit } => job
                .shown
                .as_ref()
                .filter(|shown| shown.receipt == receipt && shown.commit == commit)
                .map(|shown| shown.commit.clone()),
        };
        let commit = commit
            .with_context(|| format!("supply the receipt from the job's diff. {SHOW_HINT}"))?;
        job.marks.set(by, &commit, Utc::now());
        self.save(&job)?;
        Ok(json!({"id": job.id, "commit": commit, "marked_by": by, "reviewed": job.review_tags()}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(status: &str, extra: &str) -> Vec<u8> {
        format!(
            r#"{{"id":"a1","status":"{status}","agent":"codex","model":null,"effort":null,
               "task":"t","started":"2026-12-01T10:00:00Z","finished":"2026-12-01T10:00:00Z",
               "pid":0,"session":null,"error":null{extra}}}"#
        )
        .into_bytes()
    }

    fn state(status: Status, name: &str, extra: &str) -> ReviewState {
        review_state(&record(name, extra), status).expect("a job record")
    }

    #[test]
    fn a_landed_job_is_not_reviewed_until_a_party_marks_it() {
        let landed = r#","merge":{"state":"accepted","from":"a","to":"b","head":"b"}"#;
        let unmarked = state(Status::Done, "done", landed);
        assert!(unmarked.tags.not_reviewed);
        assert_eq!(unmarked.no_diff, None);

        let at = r#"{"at":"2026-12-01T10:00:00Z","commit":"b"}"#;
        let both = format!(r#"{landed},"marks":{{"leader":{at},"user":{at}}}"#);
        assert_eq!(
            state(Status::Done, "done", &both).tags,
            ReviewTags {
                leader: true,
                user: true,
                ..ReviewTags::default()
            }
        );
        let user = format!(r#"{landed},"marks":{{"user":{at}}}"#);
        let tags = state(Status::Done, "done", &user).tags;
        assert!(tags.user && !tags.leader && !tags.not_reviewed);
    }

    #[test]
    fn the_last_verdict_is_read_from_the_record() {
        let job: Job = serde_json::from_slice(&record("done", "")).unwrap();
        assert_eq!(job.last_verdict(), None);
        let reviews = r#","reviews":[{"base":"a","commit":"b",
            "requested":"2026-12-01T10:00:00Z",
            "verdict":{"action":"sent_back","reason":"add a test",
            "at":"2026-12-01T11:00:00Z"}}]"#;
        let job: Job = serde_json::from_slice(&record("done", reviews)).unwrap();
        assert_eq!(
            job.last_verdict(),
            Some(Verdict {
                decision: Decision::SentBack,
                reason: "add a test".into()
            })
        );
    }

    #[test]
    fn a_job_without_a_diff_says_why() {
        assert_eq!(
            state(Status::Running, "running", "").no_diff,
            Some(NoDiff::StillRunning)
        );
        let unchanged = r#","merge":{"state":"accepted","from":"a","to":"a","head":"a"}"#;
        let unchanged = state(Status::Done, "done", unchanged);
        assert_eq!(unchanged.no_diff, Some(NoDiff::NothingChanged));
        assert!(unchanged.tags.is_empty());
        assert_eq!(
            state(Status::Done, "done", "").no_diff,
            Some(NoDiff::NotKept)
        );
    }

    #[test]
    fn a_new_commit_in_review_drops_the_marks_on_the_old_one() {
        let mut marks = Marks::default();
        marks.set(Reviewer::Leader, "old", Utc::now());
        marks.set(Reviewer::User, "new", Utc::now());
        marks.keep("new");
        assert!(marks.leader.is_none() && marks.user.is_some());
    }
}
