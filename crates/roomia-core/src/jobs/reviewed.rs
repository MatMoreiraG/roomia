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

/// What a reader of a job record shows about its review.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReviewState {
    pub tags: ReviewTags,
    pub no_diff: Option<NoDiff>,
}

/// The review state in the bytes of a job record (`jobs/ID.json`), for read-only readers.
/// `status` is the reader's view of the job, which knows when its process died. Reads no Git.
pub fn review_state(record: &[u8], status: Status) -> Option<ReviewState> {
    let mut job: Job = serde_json::from_slice(record).ok()?;
    job.status = status;
    Some(ReviewState {
        tags: job.review_tags(),
        no_diff: job.diff_source().err(),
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
    /// Two commits of the project: what `commit` adds to `from`.
    Project { from: String, commit: String },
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
            Source::Project { from, commit } => {
                let project = crate::room_locator::checkout_project(room)?;
                crate::workspace::numstat_from(&project, &from, &commit)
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
                    })
                } else {
                    Err(NoDiff::NotKept)
                };
            }
            if let (Some(from), Some(to)) = (text("from"), text("to")) {
                if from == to {
                    return Err(NoDiff::NothingChanged);
                }
                return text("head")
                    .map(|commit| Source::Project { from, commit })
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

impl Jobs {
    fn selected_job(&self, selector: &str) -> Result<Job> {
        let id = self
            .resolve(selector)
            .or_else(|_| self.resolve_id(selector))?;
        let mut job = self.read(&id)?;
        self.refresh(&mut job)?;
        Ok(job)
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
            Source::Project { from, commit } => {
                drop(lock);
                let project = crate::room_locator::checkout_project(room)?;
                let (base, diff) = crate::workspace::diff_from(&project, &from, &commit)?;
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
