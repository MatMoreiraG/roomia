//! Detects sealed jobs whose work reached their target branch outside the merge queue.

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    attribution::{self, Ancestry, Origin},
    merge_queue::{MergeOutcome, MergeState},
    room::Room,
    workspace::{self, ChangedFile, Holds, MergeSource},
};

/// First-parent commits of the branch read, newest first, to find the one that carried the
/// work when the job's own commits are not on the branch.
const SEARCH: usize = 200;

/// Why the work reached the branch outside the queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutsideKind {
    /// The job was blocked, parked or failed before the commit, and the commit carries no
    /// Roomia mark: someone landed it by hand.
    HandLanding,
    /// A commit for a job that was not blocked: the gate was bypassed.
    Bypass,
}

impl OutsideKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::HandLanding => "hand landing",
            Self::Bypass => "bypass",
        }
    }
}

/// Opens the `was` text of a hand landing, so it no longer reads as if nothing landed.
const HAND_PREFIX: &str = "landed by hand after: ";

/// The end of a merge reason that says the queue landed nothing (`conflict ...; nothing landed`).
const NOTHING_LANDED: &str = "nothing landed";

/// `landed` over `records` as a percentage rounded to one decimal; `None` without job records.
pub fn share_percent(landed: usize, records: usize) -> Option<f64> {
    (records > 0).then(|| (landed as f64 * 1000.0 / records as f64).round() / 10.0)
}

/// Where and how a job's work reached the room branch outside the merge queue.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OutsideLanding {
    /// The branch commit that carried the work, or the head that proves it is present
    /// when the landing is older than the attribution search.
    pub commit: String,
    pub commit_known: bool,
    /// The commit's committer date (RFC 3339), when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    /// Its git author name.
    pub author: String,
    /// Who landed it, as far as the commit says: `leader session (claude2)`, `job ab12c`,
    /// `Roomia chair job ab12c (this job)`, `AI outside Roomia (Claude)` or the author name
    /// with "no Roomia mark".
    pub by: String,
    /// The other job whose commit carried the work, when the commit names one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job: Option<String>,
    /// The leader account named by the commit's `Roomia-Leader` trailer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub leader: Option<String>,
    /// `commits`: the job's own commits are on the branch; `changes`: the same file contents
    /// are (a cherry-pick or a copy).
    pub how: Option<Holds>,
    /// The merge queue's gate (its tests on the candidate) never passed on what landed.
    pub gate_skipped: bool,
    /// What the queue had said before: `parked: dirty checkout`, `queued`...
    #[serde(skip_serializing_if = "Option::is_none")]
    pub was: Option<String>,
    /// `hand_landing` or `bypass`. Records written before this field get it when read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<OutsideKind>,
    /// The job's changed files with their line counts, kept so the record outlives the checkout.
    pub files: Vec<ChangedFile>,
    /// The leader has seen this landing: the app and `roomia status` stop listing it (`status
    /// --all` still does). Set by `roomia merge ack`, or at once for a landing made by the
    /// leader's own commit path.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub acknowledged: Option<Acknowledgement>,
}

/// When and why a landing outside the queue was acknowledged.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Acknowledgement {
    /// RFC 3339 time of the acknowledgement.
    pub at: String,
    pub note: String,
}

impl OutsideLanding {
    /// A landing by the leader's own commit path (the commit carries a `Roomia-Leader` mark, so
    /// it is not a "no Roomia mark" hand commit) counts as acknowledged at once, unless a
    /// person acknowledged it already.
    pub(crate) fn settle(&mut self) {
        self.settle_kind();
        if self.acknowledged.is_none() && self.leader.is_some() {
            self.acknowledged = Some(Acknowledgement {
                at: self.at.clone().unwrap_or_default(),
                note: "landed by the leader's own commit path".into(),
            });
        }
    }

    /// Fills `kind` when missing: a hand landing when the job was blocked before the commit
    /// (whoever made the commit, the leader or a person), a bypass otherwise. Also makes a hand
    /// landing's `was` say that the work landed.
    pub(crate) fn settle_kind(&mut self) {
        let blocked = self.was.as_deref().is_some_and(blocked_before);
        let kind = *self.kind.get_or_insert(if blocked {
            OutsideKind::HandLanding
        } else {
            OutsideKind::Bypass
        });
        if kind == OutsideKind::HandLanding
            && let Some(was) = self.was.as_mut()
            && !was.starts_with(HAND_PREFIX)
        {
            *was = format!("{HAND_PREFIX}{was}");
        }
    }

    /// Whether a commit reached the branch for this record. A `was` that says nothing landed
    /// needs the commit that carried the work; without that commit nothing is listed as landed.
    pub(crate) fn reached_branch(&self) -> bool {
        self.commit_known
            || !self
                .was
                .as_deref()
                .is_some_and(|was| was.contains(NOTHING_LANDED))
    }

    /// `landed outside the queue in 1a2b3c4d by leader session (claude2) at 2026-12-10 11:44;
    /// gate skipped`.
    pub fn line(&self) -> String {
        let short: String = self.commit.chars().take(8).collect();
        let mut line = if self.commit_known {
            format!("landed outside the queue in {short} by {}", self.by)
        } else {
            format!("landed outside the queue · work present at {short}")
        };
        if let Some(at) = &self.at {
            line.push_str(&format!(" at {}", short_time(at)));
        }
        line.push_str(if self.gate_skipped {
            " · gate skipped"
        } else {
            " · gate passed"
        });
        if let Some(kind) = self.kind {
            line.push_str(&format!(" · {}", kind.label()));
        }
        line
    }

    /// The outcome the job records: landed, with this landing.
    pub(crate) fn outcome(&self, head: &str) -> MergeOutcome {
        MergeOutcome {
            state: MergeState::LandedOutside,
            reason: Some(self.line()),
            head: Some(head.to_owned()),
            to: self.commit_known.then(|| self.commit.clone()),
            outside: Some(self.clone()),
            ..MergeOutcome::default()
        }
    }
}

/// `2026-12-10T11:44:15-03:00` as `2026-12-10 11:44`; anything else as written.
fn short_time(at: &str) -> String {
    match at.get(..16) {
        Some(head) if at.as_bytes().get(10) == Some(&b'T') => head.replacen('T', " ", 1),
        _ => at.to_owned(),
    }
}

/// The minutes entry for a landing just recorded on job `id`.
pub fn minutes_text(id: &str, landing: &OutsideLanding) -> String {
    let mut text = if landing.commit_known {
        format!(
            "Job {id} landed outside the merge queue: commit {} by {}",
            landing.commit, landing.by
        )
    } else {
        format!(
            "Job {id} landed outside the merge queue: work present at {}",
            landing.commit
        )
    };
    if let Some(at) = &landing.at {
        text.push_str(&format!(" at {at}"));
    }
    text.push_str(match landing.how {
        Some(Holds::Changes) => " (equivalent file changes)",
        _ => "",
    });
    text.push_str(if landing.gate_skipped {
        ". The gate was skipped: the merge queue's tests never passed on what landed."
    } else {
        ". The merge queue's tests had passed on this commit."
    });
    if let Some(was) = &landing.was {
        text.push_str(&format!(" Before: {was}."));
    }
    if !landing.files.is_empty() {
        let added: u64 = landing.files.iter().filter_map(|file| file.added).sum();
        let removed: u64 = landing.files.iter().filter_map(|file| file.removed).sum();
        text.push_str(&format!(
            " {} file{} · +{added} -{removed}.",
            landing.files.len(),
            if landing.files.len() == 1 { "" } else { "s" }
        ));
    }
    text
}

/// Appends [`minutes_text`] to the room's minutes; a failure is only a warning on stderr.
pub(crate) fn note_minutes(room: &Path, id: &str, landing: &OutsideLanding) {
    let result =
        Room::open(room).and_then(|room| room.append_minutes("roomia", &minutes_text(id, landing)));
    if let Err(error) = result {
        eprintln!(
            "warning: could not add job {id}'s landing outside the queue to the minutes: {error:#}"
        );
    }
}

/// The landing recorded in a job's merge outcome, if it landed outside the queue.
pub fn recorded(merge: &Value) -> Option<OutsideLanding> {
    (merge["state"] == MergeState::LandedOutside.as_str())
        .then(|| serde_json::from_value(merge["outside"].clone()).ok())
        .flatten()
        .filter(OutsideLanding::reached_branch)
}

/// How many lines of a hand-made diff the job's note keeps (the stat counts in them).
pub const HAND_DIFF_LINES: usize = 200;

/// Opens the merge reason of a job the leader fixed by hand and closed as accepted; also tells
/// a second `merge ack` that the job is already closed.
pub const HAND_FIX_MARK: &str = "fixed by hand by the leader";

/// The heading [`hand_fix_note`] opens with; a reply that has it is not given the note twice.
pub(crate) const HAND_FIX_HEADING: &str = "## Fixed by hand";

/// The stat and changed hunks of the commit that carried a hand landing, against its first
/// parent, capped at [`HAND_DIFF_LINES`] lines. `None` when the commit is unknown, has no parent
/// or Git cannot read it.
pub(crate) fn hand_diff(workspace: &Path, landing: &OutsideLanding) -> Option<String> {
    if !landing.commit_known || !is_sha(&landing.commit) {
        return None;
    }
    let parent = format!("{}^1", landing.commit);
    let diff = git(
        workspace,
        &[
            "diff",
            "--stat",
            "--patch",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            &parent,
            &landing.commit,
            "--",
        ],
    )
    .ok()?;
    (!diff.is_empty()).then(|| cap_lines(&diff, HAND_DIFF_LINES))
}

/// The first `max` lines of `text`, then a marker naming how many were left out.
pub(crate) fn cap_lines(text: &str, max: usize) -> String {
    let total = text.lines().count();
    if total <= max {
        return text.to_owned();
    }
    let mut kept: Vec<&str> = text.lines().take(max).collect();
    let marker = format!("[diff truncated: {} more lines not shown]", total - max);
    kept.push(&marker);
    kept.join("\n")
}

/// What the job's reply (its note in the project log) gets when the leader fixed it by hand:
/// who and why, then the hand-made diff, or a clear mark when it is unavailable.
pub(crate) fn hand_fix_note(note: &str, landing: &OutsideLanding, diff: Option<&str>) -> String {
    let short: String = landing.commit.chars().take(8).collect();
    let mut text = format!(
        "{HAND_FIX_HEADING}\n\nThe leader {HAND_FIX_MARK}: {}.",
        note.trim()
    );
    if landing.commit_known {
        text.push_str(&format!(" Landed in {short} by {}.", landing.by));
    }
    match diff {
        Some(diff) => text.push_str(&format!("\n\nHand-made diff:\n\n```diff\n{diff}\n```")),
        None => {
            text.push_str("\n\nThe hand-made diff is unavailable");
            if landing.files.is_empty() {
                text.push('.');
            } else {
                text.push_str("; the files it changed were:");
                for file in &landing.files {
                    text.push_str(&format!(
                        "\n- {} (+{} -{})",
                        file.path,
                        file.added.unwrap_or(0),
                        file.removed.unwrap_or(0)
                    ));
                }
            }
        }
    }
    text
}

type Key = (PathBuf, String);

struct Cached {
    job_head: String,
    branch_head: String,
    landing: Option<OutsideLanding>,
}

static CACHE: LazyLock<Mutex<HashMap<Key, Cached>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// Checks the job's original target branch, even if the project has switched branches.
/// The cached answer contains only Git evidence. Gate status comes from the current record.
pub(crate) fn detect(
    room: &Room,
    id: &str,
    head: &str,
    source: Option<&MergeSource>,
    previous: Option<&Value>,
) -> Option<OutsideLanding> {
    let (dir, source) = workspace::sealed_git(room, id)
        .or_else(|error| {
            source
                .cloned()
                .map(|source| (room.workspace(), source))
                .ok_or(error)
        })
        .ok()?;
    let current = branch_head(&room.workspace(), &source.target)?;
    detect_at(&dir, room, id, head, &source.base, &current, previous)
        .ok()
        .flatten()
}

pub(crate) fn detect_at(
    dir: &Path,
    room: &Room,
    id: &str,
    head: &str,
    base: &str,
    current: &str,
    previous: Option<&Value>,
) -> Result<Option<OutsideLanding>> {
    ensure!(
        is_sha(head) && is_sha(base) && is_sha(current),
        "invalid commit id"
    );
    let key = (room.path().to_owned(), id.to_owned());
    let cached = CACHE.lock().ok().and_then(|cache| {
        let entry = cache.get(&key)?;
        (entry.job_head == head && entry.branch_head == current).then(|| entry.landing.clone())
    });
    let evidence = match cached {
        Some(evidence) => evidence,
        None => {
            let evidence = git_evidence(dir, id, head, base, current)?;
            if let Ok(mut cache) = CACHE.lock() {
                cache.insert(
                    key,
                    Cached {
                        job_head: head.to_owned(),
                        branch_head: current.to_owned(),
                        landing: evidence.clone(),
                    },
                );
            }
            evidence
        }
    };
    Ok(evidence.and_then(|mut landing| {
        landing.gate_skipped = !landing.commit_known || !gate_passed_on(previous, &landing.commit);
        landing.was = previous.and_then(was);
        landing.kind = None;
        landing.settle_kind();
        landing.reached_branch().then_some(landing)
    }))
}

fn git_evidence(
    dir: &Path,
    id: &str,
    head: &str,
    base: &str,
    current: &str,
) -> Result<Option<OutsideLanding>> {
    if !workspace::is_ancestor(dir, base, current)? {
        return Ok(None);
    }
    let Some(how @ (Holds::Commits | Holds::Changes)) =
        workspace::holds_job_work(dir, base, head, current)?
    else {
        return Ok(None);
    };
    let commit = carrying_commit(dir, base, head, current, how);
    let mut landing = commit
        .ok()
        .flatten()
        .and_then(|commit| describe(dir, id, &commit).ok())
        .unwrap_or_else(|| OutsideLanding {
            commit: current.to_owned(),
            ..OutsideLanding::default()
        });
    landing.how = Some(how);
    landing.files = workspace::merge_numstat(dir, base, head)?;
    Ok(Some(landing))
}

/// Search the target branch's first-parent line. An ancestry match is monotonic along
/// this line, so binary search finds the merge that brought the sealed head in.
fn carrying_commit(
    dir: &Path,
    base: &str,
    head: &str,
    current: &str,
    how: Holds,
) -> Result<Option<String>> {
    if head == current {
        return Ok(Some(head.to_owned()));
    }
    let range = format!("{base}..{current}");
    let limit = (SEARCH + 1).to_string();
    let list = git(dir, &["rev-list", "--first-parent", "-n", &limit, &range])?;
    let commits: Vec<_> = list.lines().collect();
    let (window, before) = if commits.len() > SEARCH {
        (&commits[..SEARCH], commits[SEARCH])
    } else {
        (&commits[..], base)
    };
    match how {
        Holds::Commits => {
            if workspace::is_ancestor(dir, head, before)? {
                return Ok(None);
            }
            let (mut first, mut end) = (0, window.len());
            while first < end {
                let middle = first + (end - first) / 2;
                if workspace::is_ancestor(dir, head, window[middle])? {
                    first = middle + 1;
                } else {
                    end = middle;
                }
            }
            Ok(first.checked_sub(1).map(|index| window[index].to_owned()))
        }
        Holds::Changes => {
            // The latest first-parent commit to change any job path is the one where
            // the current set of job file contents became complete.
            let names = workspace::changed_names(dir, base, head)?;
            let window_range = format!("{before}..{current}");
            let mut latest = None;
            for chunk in workspace::path_chunks(&names) {
                let output = workspace::git_command(dir)
                    .args([
                        "--literal-pathspecs",
                        "log",
                        "--first-parent",
                        "--full-history",
                        "--no-show-signature",
                        "-1",
                        "--format=%H",
                        &window_range,
                        "--",
                    ])
                    .args(chunk)
                    .output()?;
                ensure!(output.status.success(), "could not search landing commits");
                let sha = std::str::from_utf8(&output.stdout)?.trim();
                if let Some(index) = window.iter().position(|commit| *commit == sha) {
                    latest = Some(latest.map_or(index, |known: usize| known.min(index)));
                }
            }
            Ok(latest.map(|index| window[index].to_owned()))
        }
        Holds::Nothing => Ok(None),
    }
}

/// The commit's author, date and who it names, through the attribution chain (rules 1-3, 5-7;
/// the ancestry map is not built, it would walk the whole history).
fn describe(dir: &Path, id: &str, commit: &str) -> Result<OutsideLanding> {
    let facts = attribution::commit_facts(dir, &[commit])?
        .pop()
        .context("git reported no commit")?;
    let at = git(
        dir,
        &["show", "-s", "--no-show-signature", "--format=%cI", commit],
    )
    .ok()
    .filter(|at| !at.is_empty());
    let mut landing = OutsideLanding {
        commit: facts.sha.clone(),
        commit_known: true,
        at,
        author: facts.author.trim().to_owned(),
        ..OutsideLanding::default()
    };
    landing.by = match attribution::resolve(&facts, &Ancestry::default()) {
        Origin::Job { id: other, .. } if other == id => {
            format!("Roomia chair job {id} (this job)")
        }
        Origin::Job { id: other, .. } => {
            let by = format!("job {other}");
            landing.job = Some(other);
            by
        }
        Origin::Leader { account } => {
            let by = format!("leader session ({account})");
            landing.leader = Some(account);
            by
        }
        Origin::OutsideAi { tool } => format!("AI outside Roomia ({tool})"),
        Origin::Unmarked { author } if !author.trim().is_empty() => {
            format!("{} (no Roomia mark)", author.trim())
        }
        _ => "an unknown author (no Roomia mark)".into(),
    };
    landing.settle();
    Ok(landing)
}

/// The queue's tests passed on exactly this commit before the merge stopped (it was parked
/// after testing, then someone moved the branch to that candidate).
fn gate_passed_on(previous: Option<&Value>, commit: &str) -> bool {
    let Some(outcome) =
        previous.and_then(|value| serde_json::from_value::<MergeOutcome>(value.clone()).ok())
    else {
        return false;
    };
    outcome.tested.as_deref() == Some(commit)
        && (outcome.gate_passed
            || (!outcome.tests.is_empty()
                && outcome
                    .tests
                    .iter()
                    .all(|test| matches!(test.state.as_str(), "passed" | "passed_on_retry"))))
}

/// `parked: dirty checkout` from a merge outcome. A landing already recorded keeps its own.
fn was(previous: &Value) -> Option<String> {
    let state = previous["state"].as_str().unwrap_or("blocked");
    if state == MergeState::LandedOutside.as_str() {
        return previous["outside"]["was"].as_str().map(str::to_owned);
    }
    Some(match previous["reason"].as_str() {
        Some(reason) => format!("{state}: {reason}"),
        None => state.to_owned(),
    })
}

/// The `was` text names a stop before the commit (not `queued` or a waiting review).
fn blocked_before(was: &str) -> bool {
    was.starts_with(HAND_PREFIX)
        || [
            "conflict",
            "tests_failed",
            "parked",
            "blocked",
            "not_implemented",
        ]
        .iter()
        .any(|state| {
            was.strip_prefix(state)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(':'))
        })
}

fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let output = workspace::git_command(dir).args(args).output()?;
    ensure!(
        output.status.success(),
        "git {} failed: {}",
        args.first().copied().unwrap_or_default(),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

/// Read the job's target ref from loose or packed refs, without starting Git.
pub(crate) fn branch_head(workspace: &Path, name: &str) -> Option<String> {
    let dot_git = workspace.join(".git");
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else {
        let text = fs::read_to_string(&dot_git).ok()?;
        workspace.join(text.strip_prefix("gitdir:")?.trim())
    };
    let common = match fs::read_to_string(git_dir.join("commondir")) {
        Ok(text) => git_dir.join(text.trim()),
        Err(_) => git_dir.clone(),
    };
    ensure_ref_name(name)?;
    for dir in [&git_dir, &common] {
        if let Ok(text) = fs::read_to_string(dir.join(name)) {
            let sha = text.trim();
            if is_sha(sha) {
                return Some(sha.to_owned());
            }
        }
    }
    let packed = fs::read_to_string(common.join("packed-refs")).ok()?;
    packed.lines().find_map(|line| {
        let (sha, reference) = line.split_once(' ')?;
        (reference.trim() == name && is_sha(sha)).then(|| sha.to_owned())
    })
}

fn ensure_ref_name(name: &str) -> Option<()> {
    (name.starts_with("refs/heads/")
        && !name.split('/').any(|part| part.is_empty() || part == ".."))
    .then_some(())
}

fn is_sha(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::merge_queue::TestSummary;

    fn landing(was: Option<&str>, by: &str) -> OutsideLanding {
        OutsideLanding {
            by: by.into(),
            was: was.map(str::to_owned),
            ..OutsideLanding::default()
        }
    }

    #[test]
    fn a_blocked_job_with_an_unmarked_commit_is_a_hand_landing() {
        let mut hand = landing(Some("conflict: nothing landed"), "Test (no Roomia mark)");
        hand.settle_kind();
        assert_eq!(hand.kind, Some(OutsideKind::HandLanding));
        assert_eq!(
            hand.was.as_deref(),
            Some("landed by hand after: conflict: nothing landed")
        );
        let before = hand.clone();
        hand.settle_kind();
        assert_eq!(hand, before);
    }

    #[test]
    fn an_unblocked_job_with_a_foreign_commit_is_a_bypass() {
        for was in [Some("queued"), None] {
            let mut bypass = landing(was, "Test (no Roomia mark)");
            bypass.settle_kind();
            assert_eq!(bypass.kind, Some(OutsideKind::Bypass));
            assert_eq!(bypass.was.as_deref(), was);
        }
    }

    #[test]
    fn a_leader_commit_after_a_blocked_job_is_a_hand_landing_too() {
        let mut leader = landing(Some("tests_failed: red"), "leader session (claude2)");
        leader.leader = Some("claude2".into());
        leader.settle_kind();
        assert_eq!(leader.kind, Some(OutsideKind::HandLanding));
        let mut queued = landing(Some("queued"), "leader session (claude2)");
        queued.leader = Some("claude2".into());
        queued.settle_kind();
        assert_eq!(queued.kind, Some(OutsideKind::Bypass));
    }

    #[test]
    fn a_landing_that_says_nothing_landed_needs_its_commit() {
        let mut none = landing(Some("conflict: a conflict remains; nothing landed"), "Test");
        none.commit = "abc".into();
        assert!(!none.reached_branch());
        none.commit_known = true;
        assert!(none.reached_branch());
        let mut queued = landing(Some("queued"), "Test");
        assert!(queued.reached_branch());
        queued.commit_known = false;
        assert!(queued.reached_branch());

        let stored = serde_json::json!({"state": "landed_outside", "outside": {
            "commit": "abc", "commit_known": false, "gate_skipped": true,
            "by": "Test (no Roomia mark)", "was": "parked: nothing landed",
        }});
        assert_eq!(recorded(&stored), None);
    }

    #[test]
    fn the_share_is_a_percentage_with_one_decimal() {
        assert_eq!(share_percent(3, 1422), Some(0.2));
        assert_eq!(share_percent(1, 2), Some(50.0));
        assert_eq!(share_percent(0, 1422), Some(0.0));
        assert_eq!(share_percent(0, 0), None);
    }

    #[test]
    fn an_old_record_without_kind_gets_one_at_read_time() {
        let old = serde_json::json!({"state": "landed_outside", "outside": {
            "commit": "abc", "commit_known": true, "gate_skipped": true,
            "by": "Test (no Roomia mark)", "was": "tests_failed: red",
        }});
        let mut read = recorded(&old).expect("record");
        assert_eq!(read.kind, None);
        read.settle();
        assert_eq!(read.kind, Some(OutsideKind::HandLanding));
        assert_eq!(
            read.was.as_deref(),
            Some("landed by hand after: tests_failed: red")
        );
        assert_eq!(serde_json::json!(read)["kind"], "hand_landing");
    }

    #[test]
    fn the_line_names_commit_author_time_and_gate() {
        let landing = OutsideLanding {
            commit: "1a2b3c4d5e6f".into(),
            commit_known: true,
            at: Some("2026-12-10T11:44:15-03:00".into()),
            by: "leader session (claude2)".into(),
            gate_skipped: true,
            ..OutsideLanding::default()
        };
        assert_eq!(
            landing.line(),
            "landed outside the queue in 1a2b3c4d by leader session (claude2) at 2026-12-10 \
             11:44 · gate skipped"
        );
        let outcome = landing.outcome("feed");
        assert!(outcome.state.landed());
        assert_eq!(recorded(&outcome.to_value()), Some(landing));
        assert_eq!(recorded(&serde_json::json!({"state": "parked"})), None);
    }

    /// #413: tests that passed on a commit count for it, so its landing is not a hand landing.
    #[test]
    fn previous_passed_tests_prevents_hand_landing_classification() {
        let commit = "a".repeat(40);
        // Built from the type: a stored test entry always has every field of `TestSummary`.
        let previous = MergeOutcome {
            state: MergeState::Accepted,
            reason: Some("tests passed; landed".into()),
            tested: Some(commit.clone()),
            tests: vec![TestSummary {
                state: "passed".into(),
                ..TestSummary::default()
            }],
            ..MergeOutcome::default()
        }
        .to_value();
        assert!(gate_passed_on(Some(&previous), &commit));
        assert!(!gate_passed_on(Some(&previous), &"b".repeat(40)));
        let skipped = MergeOutcome {
            state: MergeState::TestsFailed,
            tested: Some(commit.clone()),
            tests: vec![
                TestSummary {
                    state: "passed".into(),
                    ..TestSummary::default()
                },
                TestSummary {
                    state: "skipped".into(),
                    reason: Some("earlier command failed".into()),
                    ..TestSummary::default()
                },
            ],
            ..MergeOutcome::default()
        }
        .to_value();
        assert!(!gate_passed_on(Some(&skipped), &commit));
        let mut landing = landing(None, "Test (no Roomia mark)");
        landing.was = was(&previous);
        landing.settle_kind();
        assert_eq!(landing.kind, Some(OutsideKind::Bypass));
    }
}
