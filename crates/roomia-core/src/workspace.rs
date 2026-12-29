use roomia_platform::fs::FileLock as _;
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fmt,
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Write},
    path::{Path, PathBuf},
    process::{self, Command, Stdio},
    thread,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::{
    jobs, registry,
    room::{Room, atomic_write, warn_corrupt},
    state::{self, UnlockOnDrop},
    trust::shell_quote,
    workspace_diff::{self, Paths, WorkspaceDiff},
};

pub mod build_cache;
pub mod hunks;
#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
pub(crate) mod rename;

mod call;
mod candidate;
mod create;
mod diff;
mod disk;
mod git;
mod integration;
mod land;
mod leftovers;
mod lock;
mod parents;
mod saved;
mod seal;
mod subjects;
#[cfg(test)]
mod test_support;

pub(crate) use call::*;
use create::*;
pub use diff::*;
pub use disk::*;
pub use git::*;
pub(crate) use integration::*;
pub use land::*;
pub use leftovers::*;
pub use lock::*;
pub(crate) use parents::*;
pub use saved::*;
use seal::*;
pub(crate) use subjects::*;

/// File in the job's state directory (`<job_dir>`) that lets a later process reattach to
/// the worktree with [`Worktree::load`].
const RECORD: &str = "worktree.json";
const RECORD_VERSION: u32 = 1;
/// The folder at the root of a job checkout where the agent may leave full vault notes
/// (`<Title>.md`). Excluded from Git, harvested into the vault drafts before every seal.
pub(crate) const OUTBOX: &str = ".roomia-outbox";

/// The job's own files as [`Worktree::before_format`] found them.
pub(crate) struct Unformatted(BTreeMap<PathBuf, Before>);

enum Before {
    File(Vec<u8>, fs::Permissions),
    Absent,
    /// A symbolic link or a folder: left as it is.
    Other,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Worktree {
    pub path: PathBuf,
    id: String,
    git_dir: PathBuf,
    common_git_dir: PathBuf,
    shared_git_dir: PathBuf,
    shared_objects: PathBuf,
    alternates: Vec<u8>,
    project: PathBuf,
    target: String,
    branch: String,
    /// The commit the job's own diff is computed from: the room commit it started on, merged
    /// with the pinned commits of its `parents` when it has any.
    base: String,
    base_ref: String,
    /// The room commit under `base` when `base` holds the work of `parents`; without it `base`
    /// is a room commit itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    room_base: Option<String>,
    /// The pending jobs whose commits `base` holds, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    parents: Vec<Parent>,
    /// The parents that did not land, once the job's own patch was replayed without them. Saved
    /// with the new `base`, so that no crash can lose why the job needs a leader review.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    dropped: Vec<DroppedParent>,
    /// The `base` before the job's patch was replayed on a newer room commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    replayed_from: Option<String>,
    /// A replay that is not finished, see [`Worktree::resume_replay`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    replay: Option<Replay>,
    /// The room commits whose conflicts with the job went to an agent, oldest first. Each is saved
    /// before the attempt, so it counts only once the job's commit holds it, see
    /// [`Worktree::resolved_on`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    resolutions: Vec<String>,
    /// The room's job records, where each seal reads what the call declared. Not saved:
    /// [`Worktree::create_from`] and [`Worktree::load`] set it from their room.
    #[serde(skip)]
    jobs: Option<jobs::Jobs>,
}

/// A pending job whose sealed commit another job's checkout started from (#350). That job must
/// not land before this commit's work is on the room branch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Parent {
    pub job: String,
    pub commit: String,
    /// The commit the pending job started from, so `base..commit` is its own work.
    pub base: String,
}

impl Parent {
    /// Whether `current` holds this work. Read from Git only: a job record can say accepted
    /// when nothing landed.
    fn landed(&self, project: &Path, current: &str) -> Result<bool> {
        Ok(holds_job_work(project, &self.base, &self.commit, current)?.is_some())
    }
}

/// A [`Parent`] that ended without landing, whose child was replayed without its work (#350).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DroppedParent {
    pub job: String,
    /// How it ended, in a few words.
    pub why: String,
}

/// A replay of the job's own patch (#350), saved before the checkout moves: the job branch, the
/// pin of the starting commit and the record cannot change in one step.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Replay {
    /// The sealed head before the replay.
    from: String,
    /// The room commit the patch was applied to, the job's next `base`.
    base: String,
    /// The replayed commit, or `base` when the patch adds nothing to it.
    head: String,
    dropped: Vec<DroppedParent>,
}

/// Keeps a job's sealed head from before a replay in the job's private Git directory.
pub(crate) const BEFORE_REPLAY: &str = "refs/roomia/before-replay";

#[derive(Deserialize, Serialize)]
struct Record<T> {
    version: u32,
    #[serde(flatten)]
    worktree: T,
}

/// What landing the job would do to the room branch, computed without a lock and without
/// touching either checkout.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Candidate {
    /// The room branch already contains the job's work (or the job changed nothing).
    UpToDate,
    /// The job head descends from the room branch; landing moves the branch to it.
    FastForward(String),
    /// A merge commit of the room branch (first parent) and the job head.
    Merge(String),
    /// Paths Git could not merge.
    Conflict(Vec<String>),
}

impl Candidate {
    /// The commit the room branch would point at after landing, if it moves.
    #[allow(dead_code)] // For the merge queue (issue 72), not wired yet.
    pub(crate) fn commit(&self) -> Option<&str> {
        match self {
            Self::FastForward(sha) | Self::Merge(sha) => Some(sha),
            Self::UpToDate | Self::Conflict(_) => None,
        }
    }
}

/// The room branch moved from `from` to `to` (equal when nothing had to move).
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) struct Landed {
    pub from: String,
    pub to: String,
}

#[derive(Debug)]
#[allow(dead_code)] // The merge queue (issue 72) reads the fields; not wired yet.
pub(crate) enum LandError {
    /// The room branch is not where the candidate was built; it holds this commit now.
    HeadMoved(String),
    /// Uncommitted or staged tracked paths in the room checkout that the landing would change.
    MainDirty(Vec<String>),
    /// Untracked or ignored files in the room checkout that the landing would overwrite.
    Untracked(Vec<String>),
    /// The room checkout is on another branch or detached.
    BranchSwitched,
    /// A Git operation or lock in the room checkout prevents landing now.
    Busy(String),
    /// The candidate has conflicts and cannot be landed.
    Conflict(Vec<String>),
    /// The job was cancelled before the fast-forward.
    Cancelled,
    Failed(anyhow::Error),
}

impl fmt::Display for LandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HeadMoved(_) => write!(f, "the room branch advanced while preparing the merge"),
            Self::MainDirty(paths) => write!(
                f,
                "the room checkout has uncommitted changes to paths the merge would change: {}",
                paths.join(", ")
            ),
            Self::Untracked(paths) => write!(
                f,
                "untracked files in the room checkout would be overwritten by the merge: {}",
                paths.join(", ")
            ),
            Self::BranchSwitched => write!(f, "the room checkout switched branches"),
            Self::Busy(reason) => f.write_str(reason),
            Self::Conflict(paths) => write!(
                f,
                "could not merge the job branch cleanly: CONFLICT in {}",
                paths.join(", ")
            ),
            Self::Cancelled => write!(f, "job cancelled"),
            Self::Failed(error) => write!(f, "{error:#}"),
        }
    }
}

impl std::error::Error for LandError {}

impl From<anyhow::Error> for LandError {
    fn from(error: anyhow::Error) -> Self {
        Self::Failed(error)
    }
}

/// Paths derived from the room and the job id. `create` and `load` share them, so a saved
/// record cannot point a later process somewhere else.
struct Layout {
    project: PathBuf,
    path: PathBuf,
    common_git_dir: PathBuf,
    branch: String,
    base_ref: String,
}

impl Layout {
    fn new(room: &Room, id: &str) -> Result<Self> {
        let project = crate::room_locator::checkout_project(room)?;
        let directory = state::directory("worktrees")?;
        Self::in_directory(room, id, project, &directory)
    }

    fn in_directory(room: &Room, id: &str, project: PathBuf, directory: &Path) -> Result<Self> {
        state::external(directory, room)?;
        let room_key = crate::registry::storage_key(&crate::registry::directory()?, room)?;
        Ok(Self::for_key(&room_key, id, project, directory))
    }

    fn for_key(room_key: &str, id: &str, project: PathBuf, directory: &Path) -> Self {
        let key = format!("{room_key}-{id}");
        let job_dir = directory.join(&key);
        Self {
            project,
            path: job_dir.join("checkout"),
            common_git_dir: job_dir.join("git"),
            branch: format!("roomia/{key}/work"),
            base_ref: format!("refs/roomia/worktrees/{key}"),
        }
    }

    fn job_dir(&self) -> &Path {
        self.path.parent().expect("job checkout has a parent")
    }
}

/// Look up the checkout for display without creating state directories or running Git.
pub(crate) fn job_checkout(room: &Room, id: &str) -> Option<PathBuf> {
    let directory =
        roomia_platform::fs::canonicalize(state::base_path().ok()?.join("worktrees")).ok()?;
    let project = crate::room_locator::checkout_project(room).ok()?;
    let layout = Layout::in_directory(room, id, project, &directory).ok()?;
    let record = fs::symlink_metadata(layout.job_dir().join(RECORD)).ok()?;
    (record.is_file() && layout.path.is_dir()).then_some(layout.path)
}

#[derive(Clone, Debug)]
pub(crate) struct WorktreeMounts {
    pub project: PathBuf,
    pub common_git: PathBuf,
    pub shared_git: PathBuf,
    pub shared_objects: PathBuf,
    pub objects_info: PathBuf,
    pub writable_git: Vec<PathBuf>,
}
