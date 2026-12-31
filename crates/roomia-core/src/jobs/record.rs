use super::*;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Queued,
    Running,
    Waiting,
    Handoff,
    Review,
    /// The agent finished and the work is in the merge queue.
    Merging,
    Done,
    Failed,
    Timeout,
    LimitHit,
    /// The merge could not land (conflict, failed tests, moved branch). Terminal.
    Blocked,
    /// Roomia stopped the running job at a limit (a cap guard, a provider window or the hard
    /// token cap), saved its work and asked the leader what to do with the rest (C13). Unlike
    /// `LimitHit`, which means refused before any work was done.
    StoppedAtLimit,
}

impl Status {
    pub fn pending(self) -> bool {
        matches!(
            self,
            Self::Queued | Self::Handoff | Self::Review | Self::Merging
        ) || self.seated()
    }

    pub(crate) fn seated(self) -> bool {
        matches!(self, Self::Running | Self::Waiting)
    }

    pub(super) fn result_ready(self) -> bool {
        self == Self::Review || !self.pending()
    }

    pub fn label(self, chair: Option<usize>) -> String {
        match (self, chair) {
            (Self::Queued, _) => "queued".into(),
            (Self::Running, Some(chair)) => format!("chair {chair}"),
            (Self::Waiting, Some(chair)) => format!("chair {chair} (waiting)"),
            (Self::Waiting, None) => "waiting".into(),
            (Self::Merging, _) => "merging".into(),
            (Self::Review, _) => REVIEW_PHASE.into(),
            (Self::Blocked, Some(chair)) => format!("chair {chair} (blocked)"),
            (Self::Blocked, None) => "blocked".into(),
            (Self::Done, Some(chair)) => format!("chair {chair} (done)"),
            (Self::StoppedAtLimit, Some(chair)) => format!("chair {chair} (stopped at limit)"),
            (_, Some(chair)) => format!("chair {chair} (failed)"),
            (Self::Running, None) => "running".into(),
            (Self::Handoff, None) => "handoff".into(),
            (Self::Done, None) => "done".into(),
            (Self::StoppedAtLimit, None) => "stopped at limit".into(),
            _ => "failed".into(),
        }
    }

    pub(super) fn display_order(self) -> u8 {
        match self {
            Self::Running | Self::Waiting | Self::Handoff | Self::Review | Self::Merging => 0,
            Self::Queued => 1,
            _ => 2,
        }
    }

    pub(super) fn marker(self, chair: usize) -> String {
        match self {
            Self::Running | Self::Waiting => chair.to_string(),
            Self::Review | Self::Merging => format!("{chair}M"),
            Self::Done => format!("{chair}F"),
            _ => format!("{chair}X"),
        }
    }
}

pub const REVIEW_PHASE: &str = "waiting for leader review";
pub(crate) const REVIEW_HINT: &str = "Read the diff with job_review_diff or roomia merge review.";
/// Why anyone but the user is refused an approval with `[merge] approver = "user"`.
pub(super) const USER_ONLY: &str = "this room lets only the user approve a job before it lands \
    ([merge] approver = \"user\"). Ask the user to approve it in the Jobs tab of the Roomia app, \
    or with roomia merge review and roomia merge approve in their own terminal";

/// What an approval or a written reason for a role above the agent's highest one was given for.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(super) struct RoleApproval {
    role: Option<String>,
    model: Option<String>,
    account: String,
}

impl RoleApproval {
    /// The approval that `config` on `adapter` needs.
    pub(super) fn of(adapter: &str, config: &Config) -> Self {
        Self {
            role: config.role.clone().map(crate::roles::canonical_owned),
            model: config.effective_model(adapter),
            account: config.account_name(adapter).to_owned(),
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct ReviewRequest {
    pub(super) base: String,
    pub(super) commit: String,
    pub(super) requested: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) receipt: Option<String>,
    pub(super) verdict: Option<ReviewVerdict>,
    /// The approval left changes out (#170): which, and where the whole work is saved. `commit`
    /// is then the commit built with the kept ones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) dropped: Option<String>,
    #[serde(flatten)]
    pub(super) followup: reviewed::Followup,
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct ReviewVerdict {
    pub(super) action: ReviewAction,
    pub(super) reason: String,
    pub(super) at: DateTime<Utc>,
    /// The job log's byte length when a send-back resumed the session into the same log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) log_offset: Option<u64>,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ReviewAction {
    Approved,
    SentBack,
    Rejected,
}

/// Where a job that another one started from stands, while the room branch does not hold the
/// commit the other one pinned (#350). The texts are a few words for the leader.
pub(crate) enum ParentState {
    /// It may still land that work, so its child waits.
    Open(&'static str),
    /// It will not land that commit any more.
    Ended {
        why: &'static str,
        /// The room commit its record says it landed as, with other contents.
        landed: Option<String>,
    },
}

/// A failed batch sent this job to its author. Kept until its own gate records an outcome.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Repair {
    pub(crate) head: String,
    pub(crate) run: CheckRun,
    pub(crate) note: String,
    /// The rounds to commit when the agent answers. An interrupted call can try again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) rounds: Option<Rounds>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) started_boot: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) answer: Option<RepairAnswer>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct RepairAnswer {
    pub(crate) head: String,
    pub(crate) unfinished: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) declined: bool,
}

impl RepairAnswer {
    pub(crate) fn from_reply(head: String, reply: &str) -> Self {
        let declined = reply.lines().any(|line| {
            let line = line.trim().trim_end_matches('.');
            line.eq_ignore_ascii_case("no fix needed")
                || line.eq_ignore_ascii_case("nothing is wrong")
        });
        Self {
            head,
            unfinished: crate::vault::declared_unfinished(reply),
            declined,
        }
    }
}

impl Repair {
    pub(crate) fn new(head: &str, run: CheckRun, note: String) -> Self {
        Self {
            head: head.to_owned(),
            run,
            note,
            rounds: None,
            started_boot: None,
            answer: None,
        }
    }
}

/// The review decision a detached `job-run` process was started to carry out (#326).
#[derive(Debug, PartialEq, Eq)]
pub enum ReviewWork {
    /// Run the approved commit through the merge queue, or go on with an interrupted fix round.
    Merge,
    /// Resume the author with this note.
    Revision(String),
}

/// What dismissing a finished job clears, see [`Jobs::dismiss_as`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dismissal {
    /// The leader handled the result: it leaves the unread list (MCP `job_dismiss`).
    Result,
    /// Only the chair tile: the chair shows free and the result stays unread.
    Chair,
}

/// Recorded on a `continue` job when the previous session's last context passed `max_context`
/// and roomia started a fresh session instead of resuming it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FreshSession {
    pub last_context: u64,
    pub max_context: u64,
}

/// Multi-turn conversation state on a job holding its chair between turns (#249).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Conversation {
    pub round_trips: u32,
    pub limit: u32,
    pub on_limit: ConversationOnLimit,
}

/// A follow-up turn the round-trip limit holds back (#249): the job's agent and account, and its
/// conversation as recorded. The approval card for `on_limit = ask` describes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LimitedConversation {
    pub agent: String,
    pub account: String,
    pub conversation: Conversation,
}

/// Fixed, write-once timestamps for each stage of a job (#350 slice 1a). Each stage is recorded
/// once when first reached and never moved; stages a job does not go through stay `None`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct StageTimes {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub called: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_started: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_finished: Option<DateTime<Utc>>,
    /// Only in records written when a finished job was also tested in its own checkout; kept so
    /// that they read and show as before. Nothing sets it now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_gate_finished: Option<DateTime<Utc>>,
    /// The first commit of what the agent left in its own checkout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_sealed: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_for_review: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_approved: Option<DateTime<Utc>>,
    /// The first entry in the merge queue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entered_merge_queue: Option<DateTime<Utc>>,
    /// When admission first let a merge gate command of the job start. `None` without admission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_memory_granted: Option<DateTime<Utc>>,
    /// Every merge gate test command, in the order they started; a later gate run adds to it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub test_commands: Vec<TestCommandTime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<DateTime<Utc>>,
}

/// When one run of a merge gate test command started and ended, retries included.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct TestCommandTime {
    pub folder: PathBuf,
    pub command: String,
    pub started: DateTime<Utc>,
    /// `None` while it runs, and for good when its process died.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished: Option<DateTime<Utc>>,
}

impl StageTimes {
    pub(super) fn called(at: DateTime<Utc>) -> Self {
        Self {
            called: Some(at),
            ..Self::default()
        }
    }

    pub fn is_empty(&self) -> bool {
        self.called.is_none()
            && self.agent_started.is_none()
            && self.agent_finished.is_none()
            && self.check_gate_finished.is_none()
            && self.commit_sealed.is_none()
            && self.waiting_for_review.is_none()
            && self.review_approved.is_none()
            && self.entered_merge_queue.is_none()
            && self.gate_memory_granted.is_none()
            && self.test_commands.is_empty()
            && self.ended.is_none()
    }

    fn set_once(slot: &mut Option<DateTime<Utc>>, at: DateTime<Utc>) -> bool {
        if slot.is_some() {
            return false;
        }
        *slot = Some(at);
        true
    }

    pub(super) fn record_agent_started(&mut self, at: DateTime<Utc>) -> bool {
        Self::set_once(&mut self.agent_started, at)
    }

    pub(super) fn record_agent_finished(&mut self, at: DateTime<Utc>) -> bool {
        Self::set_once(&mut self.agent_finished, at)
    }

    pub(super) fn record_commit_sealed(&mut self, at: DateTime<Utc>) -> bool {
        Self::set_once(&mut self.commit_sealed, at)
    }

    pub(super) fn record_gate_memory_granted(&mut self, at: DateTime<Utc>) -> bool {
        Self::set_once(&mut self.gate_memory_granted, at)
    }

    pub(super) fn record_waiting_for_review(&mut self, at: DateTime<Utc>) -> bool {
        Self::set_once(&mut self.waiting_for_review, at)
    }

    pub(super) fn record_review_approved(&mut self, at: DateTime<Utc>) -> bool {
        Self::set_once(&mut self.review_approved, at)
    }

    pub(super) fn record_entered_merge_queue(&mut self, at: DateTime<Utc>) -> bool {
        Self::set_once(&mut self.entered_merge_queue, at)
    }

    pub(super) fn record_ended(&mut self, at: DateTime<Utc>) -> bool {
        Self::set_once(&mut self.ended, at)
    }
}

/// What a writing job's agent left when it stopped, readable before the merge queue tests it
/// (#350 slice 1b). The reply and diff are kept beside the record, as
/// `ID.provisional.md` and `ID.provisional.diff`. It says nothing about the job's end: the
/// status, the unread rule and the review receipt do not look at it.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct Provisional {
    pub(super) at: DateTime<Utc>,
    pub(super) base: String,
    pub(super) commit: String,
}

pub(super) const PROVISIONAL_NOTE: &str = "PROVISIONAL: the agent stopped, but this is not tested and not on \
    the room branch, and it does not count as reviewed or done. It can still change. A separate \
    notice follows when the job lands or stops.";

// C13, stop at a limit and hand back. Core API the CLI half builds on; keep it stable:
// - `Status::StoppedAtLimit` (`stopped_at_limit`): job record has `stop` (`Stop`) and, in a job checkout, `work`
//   (`workspace::SavedWork`). Views/results add `stop`, `work`, leader's ask in `message`, `from_saved`, `chain`,
//   `depth`; a stopped job's result is an error whose text is that ask.
// - `events::Kind::StoppedAtLimit`: `line` is `{id}: stopped at limit (saved: {branch})` or `(nothing saved)`;
//   `Event::text` holds the ask.
// - `adapter::Config::from_saved`: the checkout starts from that job's saved commit; `Jobs::saved_start` refuses,
//   before any spend, with "job {id} has no saved work". `Jobs::resolve_job_id` and `workspace::recovery_for` do the
//   Git steps for `--recover`.

/// Which limit stopped a running job (C13).
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StopKind {
    /// Roomia's own quota cap (`budgets.toml`, the room's caps) through the share watch.
    CapGuard,
    /// The provider refused for a full usage window after the job had done work.
    ProviderWindow,
    /// The role's hard token cap.
    HardTokenCap,
}

impl StopKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::CapGuard => "cap_guard",
            Self::ProviderWindow => "provider_window",
            Self::HardTokenCap => "hard_token_cap",
        }
    }
}

/// Whether the job stopped before crossing the limit or once it was crossed.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BeforeOrAfter {
    Before,
    After,
}

/// The `stop` record of a job stopped at a limit: facts only, no option list, no ranking.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Stop {
    pub kind: StopKind,
    pub account: String,
    pub limit: String,
    /// The guard's own sentence.
    pub reading: String,
    pub at: DateTime<Utc>,
    pub before_or_after: BeforeOrAfter,
    /// A display list of deliverables left on disk when the hard token cap was reached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept_deliverables: Option<String>,
}

impl Stop {
    /// The stop a limit error stands for, or `None` for any other error. A provider refusal is
    /// only a stop once the job did work; before that it stays `limit_hit`.
    pub(crate) fn from_error(error: &anyhow::Error, account: &str, did_work: bool) -> Option<Self> {
        let (kind, limit, reading, before_or_after) =
            if let Some(cap) = error.downcast_ref::<crate::roles::HardCapReached>() {
                (
                    StopKind::HardTokenCap,
                    format!(
                        "{} hard token cap ({} role)",
                        tokens_short(cap.cap),
                        cap.role
                    ),
                    cap.to_string(),
                    BeforeOrAfter::After,
                )
            } else if let Some(share) = error.downcast_ref::<crate::share_watch::ShareReached>() {
                let limit = share
                    .0
                    .rsplit_once(": ")
                    .map_or("quota cap", |(_, limit)| limit);
                (
                    StopKind::CapGuard,
                    format!("{account} {limit}"),
                    share.0.clone(),
                    if share.1 {
                        BeforeOrAfter::Before
                    } else {
                        BeforeOrAfter::After
                    },
                )
            } else if did_work && let Some(refusal) = provider_refusal(error) {
                let reading = refusal.to_string();
                (
                    StopKind::ProviderWindow,
                    "provider usage window".to_owned(),
                    events::first_line(&reading, 300),
                    BeforeOrAfter::After,
                )
            } else {
                return None;
            };
        Some(Self {
            kind,
            account: account.to_owned(),
            limit,
            reading,
            at: Utc::now(),
            before_or_after,
            kept_deliverables: None,
        })
    }
}

/// `3.0M`, `360k`, `950`.
pub(crate) fn tokens_short(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{}k", tokens / 1_000)
    } else {
        tokens.to_string()
    }
}

/// The ask to the leader for a job stopped at a limit (C13): the facts of the stop, where the
/// work is, and the question. It names no other agent and recommends nothing.
pub(super) fn stopped_message(job: &Job) -> Option<String> {
    let stop = job.stop.as_ref()?;
    let stopped = match stop.before_or_after {
        BeforeOrAfter::Before => "stopped before",
        BeforeOrAfter::After => "was stopped at",
    };
    let at = stop.at.with_timezone(&Local).format("%Y-%m-%d %H:%M");
    let mut text = format!(
        "Job {} ({}, {}) {stopped} a limit.\nLimit: {} on {}. Reading: \"{}\". Stopped {at}.\n",
        job.id,
        job.agent,
        events::first_line(&job.task, 60),
        stop.limit,
        stop.account,
        stop.reading.trim(),
    );
    if let Some(files) = &stop.kept_deliverables {
        text.push_str(&format!("Deliverables kept on disk: {files}.\n"));
    }
    let Some(work) = &job.work else {
        if stop.kept_deliverables.is_none() {
            text.push_str(
                "Work saved: nothing; the job ran in the shared checkout, so its files stay there.\n",
            );
        }
        text.push_str("What should happen to the rest of this task? You decide within the limits already configured.");
        return Some(text);
    };
    let patch = work
        .patch
        .as_ref()
        .map(|patch| display_patch(patch))
        .unwrap_or_else(|| "none".into());
    match (&work.branch, &work.commit) {
        (Some(branch), Some(commit)) => text.push_str(&format!(
            "Work saved: branch {branch} at {} (base {}); patch {patch}; worktree {}.\n",
            short_sha(commit),
            short_sha(&work.base),
            work.worktree.display()
        )),
        _ if !work.blocked_by_scan.is_empty() => text.push_str(&format!(
            "Work not committed: the scan found {}; worktree {} (base {}).\n",
            work.blocked_by_scan.join(", "),
            work.worktree.display(),
            short_sha(&work.base)
        )),
        _ => text.push_str(&format!(
            "Work saved: nothing to commit; worktree {} (base {}).\n",
            work.worktree.display(),
            short_sha(&work.base)
        )),
    }
    let diff_stat = if work.diff_stat.is_empty() {
        "+0 -0"
    } else {
        &work.diff_stat
    };
    let nested = if work.nested_git.is_empty() {
        "none".to_owned()
    } else {
        work.nested_git.join(", ")
    };
    text.push_str(&format!(
        "Changed: {} files, {diff_stat}. Build: {}. Not committed: {nested}.\n",
        work.files.len(),
        work.build.name()
    ));
    let minutes = (work.seconds / 60.0).round() as u64;
    let chain = if work.chain.is_empty() {
        String::new()
    } else {
        let mut ids = work.chain.clone();
        ids.push(job.id.clone());
        format!(
            "\nThis is step {} of chain {}.",
            work.depth,
            ids.join(" > ")
        )
    };
    text.push_str(&format!(
        "Last progress: \"{}\". Used {} tokens in {minutes} min.{chain}\n",
        work.last_progress.as_deref().unwrap_or("none"),
        tokens_short(work.tokens),
    ));
    text.push_str(
        "What should happen to the rest of this task? You decide within the limits already configured.",
    );
    Some(text)
}

fn short_sha(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

/// The patch path as the leader reads it: from the project root when it is inside it.
fn display_patch(path: &Path) -> String {
    let shown = path
        .ancestors()
        .find(|dir| dir.file_name() == Some(OsStr::new(".roomia")))
        .and_then(|room| room.parent())
        .and_then(|project| path.strip_prefix(project).ok())
        .unwrap_or(path);
    shown.display().to_string()
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct JobVault {
    pub(super) base: Option<String>,
    pub(super) checkout: bool,
    pub(super) changes: Vec<ChangedPath>,
    pub(super) checked: Option<String>,
    pub(super) logged_at: Option<DateTime<FixedOffset>>,
    #[serde(default)]
    pub(super) shown: Vec<String>,
    #[serde(default)]
    pub(super) pointer_lines: usize,
    #[serde(default)]
    pub(super) pointer_tokens: usize,
    #[serde(default)]
    pub(super) pointer_stale: usize,
    #[serde(default)]
    pub(super) had_draft: bool,
    #[serde(default)]
    pub(super) metrics_logged: bool,
    /// The prompt did not ask for a report (`report: false`, `[vault] report = false`): the
    /// session note is filed with `report: off`, not parsed for one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) report_off: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) facts: Vec<crate::vault::explain_reply::JobFact>,
    /// Merge retries so far; the session note's attempt number is this plus one.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(super) retries: u32,
    /// `Vault::after_landing` ran for this job's landed changes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) landed: bool,
}

pub(super) fn deserialize_role_payload<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<Value>, D::Error> {
    let mut payload = Option::<Value>::deserialize(deserializer)?;
    if let Some(role) = payload.as_mut().and_then(|value| value.get_mut("role"))
        && let Some(name) = role.as_str()
        && let Ok(canonical) = name.parse::<crate::roles::Role>()
        && canonical.name() != name
    {
        *role = canonical.name().into();
    }
    Ok(payload)
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

/// A merge retry is a new attempt: its session note gets a second row, the first one stays.
pub(super) fn next_vault_attempt(job: &mut Job) {
    if let Some(run) = job.vault.as_mut() {
        run.retries += 1;
    }
}

pub(crate) struct PreparedVault {
    pub pointers: crate::vault::retrieve::Pointers,
    pub draft: Option<PathBuf>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_statuses_have_labels_markers_and_order() {
        assert_eq!(Status::Merging.label(None), "merging");
        assert_eq!(Status::Blocked.label(None), "blocked");
        assert_eq!(Status::Blocked.label(Some(2)), "chair 2 (blocked)");
        assert_eq!(Status::Merging.marker(2), "2M");
        assert_eq!(Status::Blocked.marker(2), "2X");
        assert_eq!(Status::Merging.display_order(), 0);
        assert_eq!(Status::Blocked.display_order(), 2);
        assert!(!Status::Blocked.pending());
    }

    #[test]
    fn old_job_json_without_newer_fields_still_loads() -> Result<()> {
        type Strip = fn(&mut Value);
        type Check = fn(&Jobs, &Job) -> Result<()>;
        let cases: [(&str, Strip, Check); 2] = [
            (
                "old",
                |value| {
                    assert!(value.get("merge").is_none());
                    value.as_object_mut().unwrap().remove("merge_started");
                },
                |_, loaded| {
                    assert!(loaded.merge.is_none());
                    Ok(())
                },
            ),
            (
                "oldst",
                |value| {
                    assert!(value.get("stages").is_some());
                    value.as_object_mut().unwrap().remove("stages");
                },
                |jobs, loaded| {
                    assert!(loaded.stages.is_empty());
                    assert_eq!(jobs.view(loaded, 100)?["stages"], json!({}));
                    Ok(())
                },
            ),
        ];
        for (id, strip, check) in cases {
            let temp = tempfile::tempdir()?;
            let room = Room::init(temp.path())?;
            let jobs = Jobs::new(&room);
            fs::create_dir_all(&jobs.0)?;
            let job = Job::running(id.into(), "codex", &Config::default(), "", process::id());
            let mut value = serde_json::to_value(&job)?;
            strip(&mut value);
            fs::write(jobs.path(id, "json")?, serde_json::to_vec(&value)?)?;
            let loaded = jobs.read(id)?;
            assert_eq!(statusline_jobs(room.path()).len(), 1, "{id}");
            check(&jobs, &loaded)?;
        }
        Ok(())
    }

    #[test]
    fn stopped_message_has_facts_only() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let project = roomia_platform::fs::canonicalize(temp.path())?;
        let room = Room::init(&project)?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let at = DateTime::parse_from_rfc3339("2026-12-09T13:19:00Z")?.with_timezone(&Utc);
        let mut job = Job::running("660de".into(), "claude3", &Config::default(), "T51", 1);
        job.background = Some(true);
        job.stop = Some(sample_stop(at));
        job.work = Some(sample_work(&project, "660de", 6));
        job.status = Status::StoppedAtLimit;
        job.finished = Some(at);
        job.error = Some("claude3 is rising".into());

        let message = stopped_message(&job).context("message")?;
        let local = at.with_timezone(&Local).format("%Y-%m-%d %H:%M");
        assert_eq!(
            message,
            format!(
                "Job 660de (claude3, T51) was stopped at a limit.\n\
                 Limit: claude3 5h window cap (budgets.toml) on claude3. Reading: \"claude3 is \
                 rising about 9.3 points a minute and would cross its cap before the next \
                 reading\". Stopped {local}.\n\
                 Work saved: branch roomia/job/660de at a1b2c3d (base 522fac7); patch \
                 .roomia/saved/660de.patch; worktree /var/roomia/worktrees/660de.\n\
                 Changed: 6 files, +214 -38. Build: unknown. Not committed: none.\n\
                 Last progress: \"wiring the parser into view.rs\". Used 6.9M tokens in 15 min.\n\
                 What should happen to the rest of this task? You decide within the limits \
                 already configured."
            )
        );
        // Facts only: no other agent, no advice.
        let lower = message.to_lowercase();
        for word in [
            "recommend",
            "try",
            "should use",
            "codex",
            "gemini",
            "devin",
            "opencode",
            "owner",
        ] {
            assert!(!lower.contains(word), "{word}: {message}");
        }

        // The record keeps its names on disk, and the event carries the short line and the ask.
        jobs.save(&job)?;
        let saved: Value = serde_json::from_slice(&fs::read(jobs.path("660de", "json")?)?)?;
        assert_eq!(saved["status"], "stopped_at_limit");
        assert_eq!(saved["stop"]["kind"], "cap_guard");
        assert_eq!(saved["stop"]["before_or_after"], "after");
        assert_eq!(saved["work"]["build"], "unknown");
        let event = job.event().context("event")?;
        assert_eq!(event.kind, events::Kind::StoppedAtLimit);
        assert_eq!(
            event.line,
            "660de: stopped at limit (saved: roomia/job/660de)"
        );
        assert_eq!(event.text.as_deref(), Some(message.as_str()));
        assert_eq!(Status::StoppedAtLimit.label(None), "stopped at limit");
        assert_eq!(
            Status::StoppedAtLimit.label(Some(3)),
            "chair 3 (stopped at limit)"
        );

        // Stopped before the limit, nothing to save.
        job.stop.as_mut().unwrap().before_or_after = BeforeOrAfter::Before;
        job.work = Some(SavedWork {
            files: Vec::new(),
            diff_stat: "+0 -0".into(),
            branch: None,
            commit: None,
            patch: None,
            ..sample_work(&project, "660de", 0)
        });
        let message = stopped_message(&job).context("message")?;
        assert!(message.starts_with("Job 660de (claude3, T51) stopped before a limit."));
        assert!(
            message.contains("Work saved: nothing to commit; worktree"),
            "{message}"
        );
        assert!(message.contains("Changed: 0 files, +0 -0."), "{message}");
        assert_eq!(
            job.event().context("event")?.line,
            "660de: stopped at limit (nothing saved)"
        );
        Ok(())
    }

    #[test]
    fn stage_times_of_an_older_record_still_load() -> Result<()> {
        let stages: StageTimes = serde_json::from_value(json!({
            "called": "2026-12-01T10:00:00Z",
            "check_gate_finished": "2026-12-01T10:05:00Z",
        }))?;
        assert!(stages.called.is_some());
        assert!(stages.check_gate_finished.is_some());
        assert!(stages.commit_sealed.is_none());
        assert!(stages.gate_memory_granted.is_none());
        assert!(stages.test_commands.is_empty());
        Ok(())
    }
}
