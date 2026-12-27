//! Who reviewed a job (#226, #255): one mark per party, the leader and the user, each made on a
//! diff that party was shown (the receipt rule), before or after the job lands.

use super::*;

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
                "raise the effort: call {agent} with a higher effort (and effort_reason), the same \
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
}

/// What a reader of a job record shows about its review.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReviewState {
    pub tags: ReviewTags,
    pub no_diff: Option<NoDiff>,
    /// The user sent the diff in review to the leader.
    pub asked_leader: bool,
    pub rejected_by: Option<Reviewer>,
    /// The step the user chose for the rejected work.
    pub next_step: Option<NextStep>,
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
        no_diff: job.diff_source().err(),
        asked_leader: followup.asked_leader.is_some(),
        rejected_by: job
            .review_rejected()
            .then(|| followup.rejected_by.unwrap_or(Reviewer::Leader)),
        next_step: followup.next_step,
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
                .and_then(|review| review.verdict.as_ref())
                .is_some_and(|verdict| verdict.action == ReviewAction::Approved);
        }
        let not_reviewed =
            !leader && !user && self.merge_landed() && self.landing_commit().is_some();
        ReviewTags {
            leader,
            user,
            not_reviewed,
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

fn mail_leader(room: &Room, summary: String, line: String) -> Result<()> {
    let mut envelope = crate::mailbox::Envelope::new(summary);
    envelope.jobs = vec![line];
    crate::leader_mail::open(room.path())?.deliver(envelope)?;
    Ok(())
}

impl Jobs {
    fn selected_job(&self, selector: &str) -> Result<Job> {
        let id = self
            .resolve(selector)
            .or_else(|_| self.resolve_id(selector))?;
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
            format!(
                "{} ({}): {}. {REVIEW_HINT}{why}",
                job.id,
                job.agent,
                events::first_line(&job.task, 80)
            ),
        )?;
        self.save(&job)?;
        Ok(json!({"id": job.id, "sent_to": "leader"}))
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
                format!("{}. Notes: {notes}", step.instruction(&job.id, &job.agent)),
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
        let (base, commit, diff) = match source {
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
                (base, commit, diff)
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
                drop(lock);
                (base, commit, diff)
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
                not_reviewed: false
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
