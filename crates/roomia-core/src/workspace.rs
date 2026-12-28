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

/// File in the job's state directory (`<job_dir>`) that lets a later process reattach to
/// the worktree with [`Worktree::load`].
const RECORD: &str = "worktree.json";
const RECORD_VERSION: u32 = 1;
/// The folder at the root of a job checkout where the agent may leave full vault notes
/// (`<Title>.md`). Excluded from Git, harvested into the vault drafts before every seal.
pub(crate) const OUTBOX: &str = ".roomia-outbox";

/// Creates the outbox folder in the checkout at `path` and lists it in the file Git names for
/// `info/exclude` there (in a worktree `.git` is a file, so the path comes from `--git-path`).
fn prepare_outbox(path: &Path) -> Result<()> {
    let exclude = path.join(git_text(
        path,
        &["rev-parse", "--git-path", "info/exclude"],
    )?);
    if let Some(parent) = exclude.parent() {
        fs::create_dir_all(parent)?;
    }
    let existing = match fs::read_to_string(&exclude) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error).context("could not read the Git exclude file"),
    };
    let line = format!("/{OUTBOX}/");
    if !existing.lines().any(|known| known.trim() == line) {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&exclude)
            .with_context(|| format!("could not open {}", exclude.display()))?;
        let sep = if existing.is_empty() || existing.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        writeln!(file, "{sep}{line}")?;
    }
    fs::create_dir_all(path.join(OUTBOX))?;
    Ok(())
}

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

/// Where a seal may take new files from: anything inside `folders` and exactly the `files`.
struct Declared {
    folders: Vec<crate::plan::Area>,
    files: Vec<PathBuf>,
}

impl Declared {
    fn new(project: &Path, paths: &[String], access: Option<&crate::access::JobAccess>) -> Self {
        let mut declared = Self {
            folders: declared_areas(project, paths),
            files: Vec::new(),
        };
        // `shared` holds the declared edits of hot files (`mod.rs`, `crates/NOTES.md`...).
        let written = access.into_iter().flat_map(|access| {
            access
                .edit
                .iter()
                .chain(&access.moved)
                .chain(&access.shared)
        });
        for raw in written {
            let Ok(area) = crate::plan::Area::parse(project, raw) else {
                continue;
            };
            if raw.ends_with('/') || area.parts().is_empty() {
                declared.folders.push(area);
            } else {
                declared.files.push(area.parts().iter().collect());
            }
        }
        declared
    }

    fn covers(&self, path: &Path) -> bool {
        inside_areas(path, &self.folders) || self.files.iter().any(|file| file == path)
    }
}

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

/// One file a sealed job changes, from `git diff --numstat`. Binary files have no line counts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedFile {
    pub path: String,
    pub added: Option<u64>,
    pub removed: Option<u64>,
}

/// The files the sealed job head `head` changes against the starting commit of the job's
/// checkout (`git diff --numstat base..head`). Read-only: no state folder is created and no
/// lock is taken. The job's commits live in its private Git directory until it lands, so a
/// job whose checkout was removed has nothing to read.
pub(crate) fn sealed_numstat(room: &Room, id: &str, head: &str) -> Result<Vec<ChangedFile>> {
    ensure!(is_commit_id(head), "invalid job head {head:?}");
    let (git_dir, source) = sealed_git(room, id)?;
    merge_numstat(&git_dir, &source.base, head)
}

pub(crate) fn merge_numstat(dir: &Path, base: &str, head: &str) -> Result<Vec<ChangedFile>> {
    let range = format!("{base}..{head}");
    let output = worktree_git(
        dir,
        [
            "diff",
            "--numstat",
            "-z",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            &range,
            "--",
        ],
    )?;
    Ok(parse_numstat(&output.stdout))
}

/// The private Git directory of job `id`'s checkout and the commit the job started from,
/// read from the worktree record without creating anything.
pub(crate) fn sealed_git(room: &Room, id: &str) -> Result<(PathBuf, MergeSource)> {
    ensure!(
        !id.is_empty()
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')),
        "invalid job id {id:?}"
    );
    let directory = roomia_platform::fs::canonicalize(state::base_path()?.join("worktrees"))
        .context("no job checkouts")?;
    let project = crate::room_locator::checkout_project(room)?;
    let layout = Layout::in_directory(room, id, project, &directory)?;
    let record_path = layout.job_dir().join(RECORD);
    ensure!(
        fs::symlink_metadata(&record_path)
            .with_context(|| format!("no checkout for job {id}"))?
            .is_file(),
        "worktree record {} must be a regular file",
        record_path.display()
    );
    let record: Record<MergeSource> = serde_json::from_slice(&fs::read(&record_path)?)
        .with_context(|| format!("invalid worktree record {}", record_path.display()))?;
    ensure!(
        record.version == RECORD_VERSION,
        "unsupported worktree record"
    );
    Ok((layout.common_git_dir, record.worktree))
}

/// Where a sealed job started and which branch it was queued for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct MergeSource {
    pub base: String,
    pub target: String,
}

/// How the room branch already holds a sealed job's work (issue 123).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Holds {
    /// The job changed nothing (its head is its starting commit, or the same tree).
    Nothing,
    /// The job head itself is on the branch (a fast-forward or a merge of it).
    Commits,
    /// Every file the job changed is on the branch exactly as the job left it (a cherry-pick,
    /// a copy, a chair commit of the same changes), so merging the job would add nothing.
    Changes,
}

/// Whether `current` already holds the work between `base` and `head`, read in the Git
/// directory `dir` (which must reach all three commits). The test the merge queue's candidate
/// uses for "the room branch already holds the job's work", shared with the landed-outside
/// check so both agree.
pub(crate) fn holds_job_work(
    dir: &Path,
    base: &str,
    head: &str,
    current: &str,
) -> Result<Option<Holds>> {
    if head == base {
        return Ok(Some(Holds::Nothing));
    }
    let names = changed_names(dir, base, head)?;
    if names.is_empty() {
        return Ok(Some(Holds::Nothing));
    }
    if head == current || is_ancestor(dir, head, current)? {
        return Ok(Some(Holds::Commits));
    }
    if same_paths(dir, head, current, &names)? {
        return Ok(Some(Holds::Changes));
    }
    Ok(None)
}

pub(crate) fn changed_names(dir: &Path, base: &str, head: &str) -> Result<Vec<u8>> {
    Ok(worktree_git(
        dir,
        [
            "diff-tree",
            "-r",
            "-z",
            "--no-renames",
            "--name-only",
            base,
            head,
        ],
    )?
    .stdout)
}

pub(crate) fn same_paths(dir: &Path, head: &str, current: &str, names: &[u8]) -> Result<bool> {
    // Compare content and mode with literal pathspecs kept under the argument limits.
    for chunk in path_chunks(names) {
        let output = git_command(dir)
            .args([
                "--literal-pathspecs",
                "diff",
                "--quiet",
                "--no-renames",
                "--no-ext-diff",
                "--no-textconv",
                head,
                current,
                "--",
            ])
            .args(chunk)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .context("could not run git")?;
        match output.status.code() {
            Some(0) => {}
            Some(1) => return Ok(false),
            _ => anyhow::bail!(
                "git diff failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        }
    }
    Ok(true)
}

/// NUL-separated Git paths in groups of at most 64 KiB, to pass after `--`.
pub(crate) fn path_chunks(nul_paths: &[u8]) -> Vec<Vec<Cow<'_, OsStr>>> {
    const CHUNK: usize = 64 * 1024;
    let mut chunks: Vec<Vec<Cow<'_, OsStr>>> = Vec::new();
    let mut size = CHUNK;
    for path in nul_paths.split(|byte| *byte == 0).filter(|p| !p.is_empty()) {
        if size + path.len() > CHUNK {
            chunks.push(Vec::new());
            size = 0;
        }
        size += path.len() + 1;
        if let Some(chunk) = chunks.last_mut() {
            chunk.push(roomia_platform::fs::os_str_from_bytes(path));
        }
    }
    chunks
}

/// `git diff --numstat -z --no-renames` output: `ADDED\tREMOVED\tPATH\0` per file, `-` for the
/// counts of a binary file.
fn parse_numstat(bytes: &[u8]) -> Vec<ChangedFile> {
    bytes
        .split(|byte| *byte == 0)
        .filter(|record| !record.is_empty())
        .filter_map(|record| {
            let text = String::from_utf8_lossy(record);
            let mut fields = text.splitn(3, '\t');
            let added = fields.next()?.parse().ok();
            let removed = fields.next()?.parse().ok();
            Some(ChangedFile {
                path: fields.next()?.trim_start_matches('\n').to_owned(),
                added,
                removed,
            })
        })
        .collect()
}

fn shared_git(project: &Path) -> Result<(PathBuf, PathBuf)> {
    let shared_git_dir = roomia_platform::fs::canonicalize(PathBuf::from(git_text(
        project,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?))?;
    let shared_objects = roomia_platform::fs::canonicalize(shared_git_dir.join("objects"))?;
    Ok((shared_git_dir, shared_objects))
}

/// Roomia never runs `git init`: a room needs its workspace to be a git repository, because every
/// chair works in its own git worktree. Fails with the message for the user when `folder` (or the
/// nearest existing folder above it) is not inside a repository, before any room file is made.
pub fn require_git_repository(folder: &Path) -> Result<()> {
    let start = folder
        .ancestors()
        .find(|dir| dir.is_dir())
        .unwrap_or(folder);
    let start = if start.as_os_str().is_empty() {
        Path::new(".")
    } else {
        start
    };
    let output = git_command(start)
        .args(["rev-parse", "--git-dir"])
        .output()
        .context("git is not installed or not on PATH; roomia needs git to give each chair its own worktree")?;
    ensure!(
        output.status.success(),
        "{} is not a git repository. roomia gives each chair its own git worktree, so the \
         project folder must be a git repository. roomia does not run `git init` for you. \
         Run this in the folder, then try again:\n\n  git init && git add -A && git commit --allow-empty -m \"first commit\"",
        folder.display()
    );
    Ok(())
}

fn ensure_checkout_root(project: &Path) -> Result<()> {
    ensure!(
        roomia_platform::fs::canonicalize(Path::new(&git_text(
            project,
            &["rev-parse", "--show-toplevel"]
        )?))?
            == project,
        "worktree mode requires the workspace to be the Git checkout root"
    );
    Ok(())
}

/// Subject of a chair job commit, before the job id: `Roomia chair job <id>`. The Project
/// tab reads the job id back from it ([`parse_job_subject`], `attribution`), so the formatter
/// and the parser share these strings.
pub(crate) const CHAIR_SUBJECT: &str = "Roomia chair job ";
/// Suffix of the chair commit that saves the index on its own:
/// `Roomia chair job <id> (staged changes)`.
pub(crate) const STAGED_SUFFIX: &str = " (staged changes)";
/// Subject of the merge commit the merge queue builds, before the job id:
/// `Merge roomia chair job <id>`.
pub(crate) const MERGE_SUBJECT: &str = "Merge roomia chair job ";

/// The subject of a chair job commit; `staged` for the commit that saves the index alone.
pub(crate) fn chair_subject(id: &str, staged: bool) -> String {
    let suffix = if staged { STAGED_SUFFIX } else { "" };
    format!("{CHAIR_SUBJECT}{id}{suffix}")
}

/// The subject of the merge commit of job `id`.
pub(crate) fn merge_subject(id: &str) -> String {
    format!("{MERGE_SUBJECT}{id}")
}

/// The subject of the merge commit that lands the jobs `ids` together (#350).
/// [`parse_job_subject`] reads no job from it: each job has its own commits inside.
fn batch_subject(ids: &[&str]) -> String {
    format!("Merge roomia chair jobs {}", ids.join(" and "))
}

/// What a commit subject written by [`chair_subject`] or [`merge_subject`] says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JobSubject<'a> {
    Chair { id: &'a str, staged: bool },
    Merge { id: &'a str },
}

/// Reads a subject written by [`chair_subject`] or [`merge_subject`]. The whole subject must
/// match, and the id must be a job id ([`jobs::is_job_id`]); anything else is `None`.
pub(crate) fn parse_job_subject(subject: &str) -> Option<JobSubject<'_>> {
    let subject = subject.trim_end_matches(['\r', '\n']);
    if let Some(id) = subject.strip_prefix(MERGE_SUBJECT) {
        return jobs::is_job_id(id).then_some(JobSubject::Merge { id });
    }
    let rest = subject.strip_prefix(CHAIR_SUBJECT)?;
    let (id, staged) = match rest.strip_suffix(STAGED_SUFFIX) {
        Some(id) => (id, true),
        None => (rest, false),
    };
    jobs::is_job_id(id).then_some(JobSubject::Chair { id, staged })
}

/// Checks, and with `create` makes, every folder from `root` down to `dir` one at a time,
/// refusing a symlink or anything that is not a folder, so a copy cannot leave `root`.
fn plain_dirs(root: &Path, dir: &Path, create: bool) -> Result<()> {
    let relative = dir
        .strip_prefix(root)
        .context("the deliverable folder is outside the deliverables folder")?;
    let mut current = root.to_owned();
    let parts = std::iter::once(None).chain(relative.components().map(Some));
    for part in parts {
        match part {
            Some(std::path::Component::Normal(part)) => current.push(part),
            Some(_) => anyhow::bail!("the deliverable folder is not a plain path"),
            None => {}
        }
        match fs::symlink_metadata(&current) {
            Ok(metadata) => ensure!(
                metadata.is_dir(),
                "{} is a link or not a folder",
                current.display()
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if !create {
                    return Ok(());
                }
                if part.is_none() {
                    fs::create_dir_all(&current)?;
                } else {
                    fs::create_dir(&current)?;
                }
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

impl Worktree {
    #[cfg(test)]
    pub(crate) fn create(room: &Room, id: &str) -> Result<Self> {
        Self::create_from(room, id, None)
    }

    /// Like [`Worktree::create`], but with `saved` the checkout starts from the saved work of an
    /// earlier job (`from_saved`, C13): the branch starts at `saved.commit` and the job keeps
    /// that job's `saved.base` as its starting commit, so the merge queue lands both jobs' work.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn create_from(room: &Room, id: &str, saved: Option<&SavedStart>) -> Result<Self> {
        Self::create_with(room, id, saved, &[])
    }

    /// Like [`Worktree::create_from`], but without `saved` the checkout starts from the room
    /// branch merged with the pinned commits of `parents` (see [`pin_parents`]), oldest first.
    /// When they do not merge cleanly it starts from the room branch alone, with no parents.
    /// With `saved` the job inherits that job's parents, whose work its commit holds.
    pub(crate) fn create_with(
        room: &Room,
        id: &str,
        saved: Option<&SavedStart>,
        parents: &[Parent],
    ) -> Result<Self> {
        let project = roomia_platform::fs::canonicalize(room.workspace())?;
        ensure_checkout_root(&project)?;
        let target = git_text(&project, &["symbolic-ref", "HEAD"])
            .context("worktree mode needs a checked-out branch")?;
        let head = git_text(&project, &["rev-parse", "--verify", "HEAD^{commit}"])?;
        let (base, start, room_base, parents) = match saved {
            Some(saved) => {
                ensure!(
                    is_commit_id(&saved.base) && is_commit_id(&saved.commit),
                    "job {} has no saved work",
                    saved.job
                );
                let commit = git_text(
                    &project,
                    &[
                        "rev-parse",
                        "--verify",
                        "--quiet",
                        &format!("{}^{{commit}}", saved.commit),
                    ],
                )
                .ok()
                .filter(|commit| *commit == saved.commit)
                .with_context(|| format!("job {} has no saved work", saved.job))?;
                // A start that holds pending work is not on the room branch before that lands.
                let room_base = if saved.parents.is_empty() {
                    None
                } else {
                    Some(git_text(&project, &["merge-base", &saved.base, &head])?)
                };
                ensure!(
                    is_ancestor(&project, room_base.as_ref().unwrap_or(&saved.base), &head)?
                        && is_ancestor(&project, &saved.base, &commit)?,
                    "the saved work of job {} no longer starts from the room branch",
                    saved.job
                );
                (saved.base.clone(), commit, room_base, saved.parents.clone())
            }
            None => match stack(room, &project, id, &head, parents) {
                Ok(Some((start, parents))) => (start.clone(), start, Some(head), parents),
                Ok(None) => (head.clone(), head, None, Vec::new()),
                Err(error) => {
                    eprintln!("roomia: job {id} starts without the pending work: {error:#}");
                    (head.clone(), head, None, Vec::new())
                }
            },
        };
        ensure_untracked_room(room, &project, &base)?;
        let (shared_git_dir, shared_objects) = shared_git(&project)?;
        let directory = state::directory("worktrees")?;
        let Layout {
            project,
            path,
            common_git_dir,
            branch,
            base_ref,
        } = Layout::in_directory(room, id, project, &directory)?;
        let job_dir = path
            .parent()
            .context("missing job state directory")?
            .to_owned();
        ensure!(
            project.to_str().is_some() && path.to_str().is_some(),
            "worktree paths must be UTF-8"
        );
        fs::create_dir(&job_dir)?;
        let mut pinned = false;
        let setup: Result<_> = (|| {
            // Keep the alternate's starting objects reachable if the room branch is rewritten.
            worktree_git(&project, ["update-ref", &base_ref, &base, ""])?;
            pinned = true;
            // Keep the job's ref and its objects together in a private common Git directory.
            // A local shared clone reads the project's objects through an alternate.
            worktree_git(
                &project,
                [
                    OsStr::new("clone"),
                    OsStr::new("--shared"),
                    OsStr::new("--mirror"),
                    OsStr::new("--origin=roomia-source"),
                    OsStr::new("--"),
                    project.as_os_str(),
                    common_git_dir.as_os_str(),
                ],
            )?;
            worktree_git(
                &common_git_dir,
                [
                    "config",
                    "--local",
                    "--remove-section",
                    "remote.roomia-source",
                ],
            )?;
            worktree_git(
                &common_git_dir,
                [
                    OsStr::new("config"),
                    OsStr::new("--local"),
                    OsStr::new("--add"),
                    OsStr::new("include.path"),
                    shared_git_dir.join("config").as_os_str(),
                ],
            )?;
            // The included config usually belongs to a non-bare repository.
            worktree_git(
                &common_git_dir,
                ["config", "--local", "--add", "core.bare", "true"],
            )?;
            let alternates = fs::read(common_git_dir.join("objects/info/alternates"))?;
            worktree_git(
                &common_git_dir,
                [
                    OsStr::new("worktree"),
                    OsStr::new("add"),
                    OsStr::new("-b"),
                    OsStr::new(&branch),
                    path.as_os_str(),
                    OsStr::new(&start),
                ],
            )?;
            let git_dir = PathBuf::from(git_text(&path, &["rev-parse", "--absolute-git-dir"])?);
            prepare_outbox(&path)?;
            let worktree = Self {
                path: path.clone(),
                id: id.into(),
                git_dir,
                common_git_dir: common_git_dir.clone(),
                shared_git_dir,
                shared_objects,
                alternates,
                project: project.clone(),
                target,
                branch: branch.clone(),
                base: base.clone(),
                base_ref: base_ref.clone(),
                room_base,
                parents,
                dropped: Vec::new(),
                replayed_from: None,
                replay: None,
                resolutions: Vec::new(),
                jobs: Some(jobs::Jobs::new(room)),
            };
            worktree.save(&worktree.record_path())?;
            Ok(worktree)
        })();
        if setup.is_err() {
            let _ = fs::remove_dir_all(&job_dir);
            if pinned {
                let _ = worktree_git(&project, ["update-ref", "-d", &base_ref, &base]);
            }
        }
        setup.with_context(|| format!("creating worktree {} on {branch}", path.display()))
    }

    /// Where `create` saves the record that [`Worktree::load`] reads.
    pub(crate) fn record_path(&self) -> PathBuf {
        self.path.with_file_name(RECORD)
    }

    #[allow(dead_code)] // For the merge queue (issue 72), not wired yet.
    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    /// The commit the job started from, with the work of its [`Worktree::parents`].
    #[allow(dead_code)] // For the merge queue (issue 72), not wired yet.
    pub(crate) fn base(&self) -> &str {
        &self.base
    }

    /// The pending jobs whose work the checkout started from, oldest first.
    pub(crate) fn parents(&self) -> &[Parent] {
        &self.parents
    }

    /// The room commit the job started from.
    fn room_start(&self) -> &str {
        self.room_base.as_ref().unwrap_or(&self.base)
    }

    /// Those of [`Worktree::parents`] whose work the room commit `current` does not hold yet.
    /// While there is one, landing this job would land that work with it.
    pub(crate) fn unlanded_parents(&self, current: &str) -> Result<Vec<&Parent>> {
        let mut unlanded = Vec::new();
        for parent in &self.parents {
            if !parent.landed(&self.project, current)? {
                unlanded.push(parent);
            }
        }
        Ok(unlanded)
    }

    /// The parents the job's patch was replayed without, because they did not land.
    pub(crate) fn dropped_parents(&self) -> &[DroppedParent] {
        &self.dropped
    }

    /// Whether `base` is the job's starting commit from before its patch was replayed.
    pub(crate) fn replayed_from(&self, base: &str) -> bool {
        self.replayed_from.as_deref() == Some(base)
    }

    /// Saves that the job's conflict with the room commit `parent` is about to be resolved. Call it
    /// before the checkout changes, so that no crash can lose what the result is compared with.
    pub(crate) fn note_resolution(&mut self, parent: &str) -> Result<()> {
        self.resolutions.push(parent.to_owned());
        self.save(&self.record_path())
    }

    /// The room commit the last conflict resolution in `head` was made on. The review rule compares
    /// `head` with it: a resolution that puts a file back as it was at `base` undoes room work, and
    /// `base..head` does not show that. `None` when `head` holds no resolution; a failed attempt
    /// leaves a commit that `head` does not hold. A room commit that the target branch lost since
    /// does not count: compared with it, the room changes `head` brings back would not show.
    pub(crate) fn resolved_on(&self, head: &str) -> Result<Option<&str>> {
        for parent in self.resolutions.iter().rev() {
            if is_ancestor(&self.path, parent, head)? && !self.discarded(parent)? {
                return Ok(Some(parent.as_str()));
            }
        }
        Ok(None)
    }

    /// Whether `commit` is a room commit a conflict was resolved on that the target branch does
    /// not hold any more, because it was reset (#356).
    pub(crate) fn discarded(&self, commit: &str) -> Result<bool> {
        if !self.resolutions.iter().any(|parent| parent == commit) {
            return Ok(false);
        }
        let tip = format!("{}^{{commit}}", self.target);
        let tip = git_text(&self.project, &["rev-parse", "--verify", &tip])?;
        Ok(!is_ancestor(&self.path, commit, &tip)?)
    }

    /// Whether landing `head` would bring back room commits that the target branch discarded: a
    /// conflict resolution in it was made on one of them.
    pub(crate) fn restores_discarded(&self, head: &str) -> Result<bool> {
        for parent in &self.resolutions {
            if is_ancestor(&self.path, parent, head)? && self.discarded(parent)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Applies the job's own change (`base..head`) to the room commit `onto` and moves the
    /// checkout there (#350): `onto` becomes the job's `base`, the job keeps no parents, and no
    /// commit of theirs is left under it. `dropped` names those whose work did not land. The old
    /// head stays at [`BEFORE_REPLAY`]. The inner error names the paths where the change does not
    /// apply; the checkout, the job branch and the record are then as they were.
    pub(crate) fn replay(
        &mut self,
        head: &str,
        onto: &str,
        dropped: Vec<DroppedParent>,
    ) -> Result<Result<String, Vec<String>>> {
        ensure!(
            self.sealed_head()? == head,
            "the sealed job commit changed before its patch was replayed"
        );
        ensure!(
            is_ancestor(&self.project, self.room_start(), onto)?,
            "the room branch moved away from the job's starting commit"
        );
        // The private Git directory reads the project's commits too, and no attributes file of
        // the job's checkout.
        let git = &self.common_git_dir;
        let tree = match replayed_tree(git, &self.base, head, onto)? {
            Ok(tree) => tree,
            Err(paths) => return Ok(Err(paths)),
        };
        let replayed = if tree == git_text(git, &["rev-parse", &format!("{onto}^{{tree}}")])? {
            onto.to_owned()
        } else {
            let subject = chair_subject(&self.id, false);
            git_text(git, &["commit-tree", &tree, "-p", onto, "-m", &subject])?
        };
        worktree_git(git, ["update-ref", BEFORE_REPLAY, head])?;
        self.replay = Some(Replay {
            from: head.to_owned(),
            base: onto.to_owned(),
            head: replayed.clone(),
            dropped,
        });
        self.save(&self.record_path())?;
        // Refuses, before it changes anything, when an untracked or ignored file is in the way.
        let moved = worktree_git(
            &self.path,
            [
                "checkout",
                "-q",
                "--no-overwrite-ignore",
                "-B",
                &self.branch,
                &replayed,
            ],
        );
        if let Err(error) = moved {
            self.resume_replay()
                .with_context(|| format!("{error:#}; could not take the replay back"))?;
            return Err(error.context("could not move the job checkout to the replayed commit"));
        }
        self.resume_replay()?;
        ensure!(
            self.sealed_head()? == replayed,
            "the job checkout did not reach the replayed commit"
        );
        Ok(Ok(replayed))
    }

    /// Ends the replay the record names, also one whose process died: once the job branch moved,
    /// the pin and the record follow it; before that the job stays as it was, with its parents.
    pub(crate) fn resume_replay(&mut self) -> Result<()> {
        let Some(replay) = self.replay.clone() else {
            return Ok(());
        };
        self.verify_git()?;
        let head = self.branch_head()?;
        if is_ancestor(&self.common_git_dir, &replay.from, &head)? {
            ensure!(
                only_untracked(&self.path)?,
                "replaying the job's patch stopped halfway, or the checkout changed since; \
                 review {}, bring it back to commit {} and try again",
                self.path.display(),
                replay.from
            );
        } else {
            ensure!(
                is_ancestor(&self.common_git_dir, &replay.head, &head)?,
                "the job branch left its replayed commit {}",
                replay.head
            );
            worktree_git(&self.project, ["update-ref", &self.base_ref, &replay.base])?;
            self.replayed_from = Some(std::mem::replace(&mut self.base, replay.base));
            self.room_base = None;
            self.parents.clear();
            // The new base is a later room commit than any of them.
            self.resolutions.clear();
            self.dropped = replay.dropped;
        }
        self.replay = None;
        self.save(&self.record_path())
    }

    pub(crate) fn merge_source(&self) -> MergeSource {
        MergeSource {
            base: self.base.clone(),
            target: self.target.clone(),
        }
    }

    /// Writes the fields needed to reattach to this worktree. `create` already saves to
    /// [`Worktree::record_path`], which is outside every sandbox mount.
    pub(crate) fn save(&self, path: &Path) -> Result<()> {
        let record = Record {
            version: RECORD_VERSION,
            worktree: self,
        };
        atomic_write(path, &serde_json::to_vec_pretty(&record)?)
            .with_context(|| format!("could not save worktree record {}", path.display()))
    }

    /// Reattaches to the worktree that `create(room, id)` made, for example after a crash.
    /// Every path must still be the one derived from the room and the job id, the object
    /// alternates must still point at the project's objects only, and the project must still
    /// pin the starting commit.
    #[allow(dead_code)] // For the merge queue (issue 72), not wired yet.
    pub(crate) fn load(room: &Room, id: &str) -> Result<Self> {
        let layout = Layout::new(room, id)?;
        let mut worktree = Self::load_at(&layout, id)?;
        worktree.jobs = Some(jobs::Jobs::new(room));
        Ok(worktree)
    }

    fn load_at(layout: &Layout, id: &str) -> Result<Self> {
        let record_path = layout.job_dir().join(RECORD);
        ensure!(
            fs::symlink_metadata(&record_path)
                .with_context(|| format!("no worktree record for job {id}"))?
                .is_file(),
            "worktree record {} must be a regular file",
            record_path.display()
        );
        let record: Record<Self> = serde_json::from_slice(&fs::read(&record_path)?)
            .with_context(|| format!("invalid worktree record {}", record_path.display()))?;
        ensure!(
            record.version == RECORD_VERSION,
            "unsupported worktree record version {}",
            record.version
        );
        let worktree = record.worktree;
        worktree.verify_layout(layout, id)?;
        ensure_checkout_root(&layout.project)?;
        let (shared_git_dir, shared_objects) = shared_git(&layout.project)?;
        ensure!(
            worktree.shared_git_dir == shared_git_dir && worktree.shared_objects == shared_objects,
            "the project's Git directory moved since the job started"
        );
        let alternates = fs::read(layout.common_git_dir.join("objects/info/alternates"))
            .context("the job worktree lost its object alternates")?;
        ensure!(
            alternates == worktree.alternates
                && alternates
                    .split(|byte| *byte == b'\n')
                    .filter(|line| !line.is_empty())
                    .all(|line| {
                        roomia_platform::fs::canonicalize(roomia_platform::fs::path_from_bytes(
                            line,
                        ))
                        .is_ok_and(|path| path == shared_objects)
                    }),
            "the job changed its Git object alternates"
        );
        let pinned = git_text(
            &layout.project,
            &["rev-parse", "--verify", "--quiet", &worktree.base_ref],
        )
        .ok();
        // A replay that stopped halfway can have moved the pin already.
        let replayed = worktree.replay.as_ref().map(|replay| &replay.base);
        ensure!(
            is_commit_id(&worktree.base)
                && pinned.is_some()
                && (pinned.as_ref() == Some(&worktree.base) || pinned.as_ref() == replayed),
            "the project no longer pins the job's starting commit at {}",
            worktree.base_ref
        );
        Ok(worktree)
    }

    fn verify_layout(&self, layout: &Layout, id: &str) -> Result<()> {
        ensure!(
            self.id == id
                && self.path == layout.path
                && self.common_git_dir == layout.common_git_dir
                && self.branch == layout.branch
                && self.base_ref == layout.base_ref
                && self.project == layout.project,
            "the worktree record does not belong to job {id} in this room"
        );
        ensure!(
            self.git_dir.parent() == Some(&layout.common_git_dir.join("worktrees"))
                && self.git_dir.components().collect::<PathBuf>() == self.git_dir,
            "the worktree record points at an unexpected Git admin directory"
        );
        ensure!(
            self.target.starts_with("refs/heads/"),
            "the worktree record names an invalid target branch"
        );
        Ok(())
    }

    pub(crate) fn snapshot(&self) -> Result<WorkspaceDiff> {
        WorkspaceDiff::capture(&self.path, None).context("could not snapshot the job worktree")
    }

    /// The checkout as the job got it, for [`Worktree::report`] on everything it changed.
    pub(crate) fn started(&self) -> WorkspaceDiff {
        WorkspaceDiff::clean(self.base.clone())
    }

    pub(crate) fn mounts(&self) -> WorktreeMounts {
        let parent = Path::new(&self.branch)
            .parent()
            .expect("namespaced worktree branch");
        let objects = self.common_git_dir.join("objects");
        let mut writable_git = vec![self.git_dir.clone(), objects.clone()];
        for prefix in ["refs/heads", "logs/refs/heads"] {
            let path = self.common_git_dir.join(prefix).join(parent);
            if path.is_dir() {
                writable_git.push(path);
            }
        }
        WorktreeMounts {
            project: self.project.clone(),
            common_git: self.common_git_dir.clone(),
            shared_git: self.shared_git_dir.clone(),
            shared_objects: self.shared_objects.clone(),
            objects_info: objects.join("info"),
            writable_git,
        }
    }

    pub(crate) fn report(&self, before: &WorkspaceDiff) -> Result<Report> {
        self.verify_admin()?;
        self.verify_objects()?;
        let changes = before
            .changes(&self.snapshot()?, &self.path)
            .context("could not compare changes in the job worktree")?;
        Ok(Report::exclusive(Some(changes), true))
    }

    /// What a failed call says about the checkout it keeps: the Git steps when it holds work to
    /// save, else one line. Both start alike, so readers of job records see a kept checkout.
    pub(crate) fn after_failure(&self) -> String {
        // Anything that cannot be checked counts as work to save.
        let nothing = self.parents.is_empty()
            && matches!(self.verified_head(), Ok(head) if head == self.base)
            && matches!(self.stop_paths(), Ok((paths, nested))
                if paths.is_empty() && nested.is_empty());
        if nothing {
            format!(
                "Job worktree retained at {} (nothing to save). Git steps: `roomia job {} \
                 --recover`.",
                shell_quote(&self.path.to_string_lossy()),
                self.id()
            )
        } else {
            self.recovery()
        }
    }

    pub(crate) fn recovery(&self) -> String {
        let worktree = shell_quote(&self.path.to_string_lossy());
        let private_git = shell_quote(&self.common_git_dir.to_string_lossy());
        let project = shell_quote(&self.project.to_string_lossy());
        let branch = shell_quote(&self.branch);
        let base_ref = shell_quote(&self.base_ref);
        let target = shell_quote(
            self.target
                .strip_prefix("refs/heads/")
                .unwrap_or(&self.target),
        );
        let pending: String = self
            .parents
            .iter()
            .map(|parent| {
                format!(
                    "\nThe branch also holds the work of job {} at {}: merge it only once that \
                     job has landed.",
                    parent.job, parent.commit
                )
            })
            .collect();
        format!(
            "Job worktree retained at {worktree} on {branch}.\n\
             Inspect it with `git -C {worktree} status`.\n\
             If there are job changes to save, review them, then run `git -C {worktree} add -A` \
             and `git -C {worktree} commit -m 'Save chair work'`.\n\
             Once the room checkout is clean, run `git -C {project} switch -- {target}` \
             and `git -C {project} -c fetch.fsckObjects=true fetch --no-tags -- {private_git} {branch}:{branch}` \
             and `git -C {project} merge --no-autostash --no-overwrite-ignore -- {branch}`. \
             Resolve any conflicts before removing the worktree. Once recovered, release the starting \
             commit with `git -C {project} update-ref -d {base_ref} {}`.{pending}",
            self.base,
        )
    }

    /// Saves the work of a job roomia stopped at a limit (C13), without pushing, merging or
    /// testing it, and keeps the checkout:
    /// 1. lists the changed paths, leaving out `target/`, paths under a nested folder with its
    ///    own `.git` (each such folder goes into `nested_git` and is never added) and ignored
    ///    paths;
    /// 2. stages them and scans the staged diff against the starting commit for secrets and
    ///    personal data; on a match nothing is committed and `blocked_by_scan` names each hit;
    /// 3. commits on the job branch (`--no-verify`, author roomia), imports the commit into the
    ///    project as branch `roomia/job/<id>`;
    /// 4. writes `git format-patch base..commit` to `<room>/saved/<id>.patch`, a folder Git
    ///    ignores.
    ///
    /// A job that changed nothing gets no commit and no patch.
    pub(crate) fn save_stop(&self, room: &Room, id: &str) -> Result<SavedWork> {
        self.save_stop_with(room, id, BUILD_WAIT)
    }

    fn save_stop_with(&self, room: &Room, id: &str, build_wait: Duration) -> Result<SavedWork> {
        // A build the agent started can outlive it; let it release `target/` first.
        let build = wait_for_build(&self.path, build_wait);
        let head = self.verified_head()?;
        let mut work = SavedWork {
            base: self.base.clone(),
            worktree: self.path.clone(),
            build,
            ..SavedWork::default()
        };
        let (paths, nested) = self.stop_paths()?;
        work.nested_git = nested;
        if !paths.is_empty() {
            let mut args: Vec<&OsStr> = vec![
                OsStr::new("--literal-pathspecs"),
                OsStr::new("add"),
                OsStr::new("--"),
            ];
            args.extend(paths.iter().map(|path| path.as_os_str()));
            worktree_git(&self.path, args)?;
            work.nested_git.extend(
                self.unstage_gitlinks()?
                    .iter()
                    .map(|path| format!("{}/.git", path.display())),
            );
        }
        let numstat = parse_numstat(
            &worktree_git(
                &self.path,
                [
                    "diff",
                    "--cached",
                    "--numstat",
                    "-z",
                    "--no-renames",
                    "--no-ext-diff",
                    "--no-textconv",
                    &self.base,
                    "--",
                ],
            )?
            .stdout,
        );
        work.files = numstat.iter().map(|file| file.path.clone()).collect();
        work.diff_stat = diff_stat(&numstat);
        if work.files.is_empty() {
            return Ok(work);
        }
        let diff = worktree_git(
            &self.path,
            [
                "diff",
                "--cached",
                "-U0",
                "--no-renames",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                &self.base,
                "--",
            ],
        )?;
        let allowed = [
            room.path().to_path_buf(),
            room.workspace(),
            self.project.clone(),
            self.path.clone(),
        ];
        work.blocked_by_scan = scan_saved_diff(&String::from_utf8_lossy(&diff.stdout), &allowed);
        if !work.blocked_by_scan.is_empty() {
            return Ok(work);
        }
        let staged = !worktree_git(&self.path, ["diff", "--cached", "--name-only", "-z"])?
            .stdout
            .is_empty();
        let commit = if staged {
            worktree_git(
                &self.path,
                [
                    "commit",
                    "-q",
                    "--no-verify",
                    "--author=roomia <roomia@localhost>",
                    "-m",
                    &format!("Saved at limit (job {id})"),
                ],
            )?;
            git_text(&self.path, &["rev-parse", "HEAD"])?
        } else {
            head
        };
        self.import_head(&commit)?;
        let branch = saved_branch(id);
        worktree_git(
            &self.project,
            ["update-ref", &format!("refs/heads/{branch}"), &commit],
        )?;
        let patch = worktree_git(
            &self.project,
            [
                "format-patch",
                "--stdout",
                "--no-signature",
                "--no-color",
                &format!("{}..{commit}", self.base),
            ],
        )?;
        let path = saved_patch_path(room, id)?;
        atomic_write(&path, &patch.stdout)?;
        work.branch = Some(branch);
        work.commit = Some(commit);
        work.patch = Some(path);
        Ok(work)
    }

    /// The changed paths [`Worktree::save_stop`] may stage, and the nested folders holding their
    /// own `.git` it found and left out. Ignored paths never show in `git status`.
    fn stop_paths(&self) -> Result<(Vec<PathBuf>, Vec<String>)> {
        let output = worktree_git(
            &self.path,
            [
                "status",
                "--porcelain=v1",
                "-z",
                "--untracked-files=all",
                "--no-renames",
                "--ignore-submodules=dirty",
            ],
        )?;
        let mut paths = Vec::new();
        let mut nested = BTreeSet::new();
        for field in output.stdout.split(|byte| *byte == 0) {
            if field.len() < 4 || field[2] != b' ' {
                continue;
            }
            let raw = &field[3..];
            let path = roomia_platform::fs::path_from_bytes(raw.strip_suffix(b"/").unwrap_or(raw))
                .into_owned();
            // A tracked file the job replaced with a folder is listed without `/`.
            let is_dir = raw.ends_with(b"/")
                || fs::symlink_metadata(self.path.join(&path)).is_ok_and(|meta| meta.is_dir());
            if let Some(folder) = self.nested_git_folder(&path, is_dir) {
                nested.insert(folder);
                continue;
            }
            if build_output(&self.path, &path) {
                continue;
            }
            paths.push(path);
        }
        Ok((paths, nested.into_iter().collect()))
    }

    /// The nearest folder at or above `path` (inside the checkout) that holds its own `.git`.
    fn nested_git_folder(&self, path: &Path, is_dir: bool) -> Option<String> {
        let mut folders: Vec<&Path> = path.ancestors().skip(1).collect();
        folders.reverse();
        if is_dir {
            folders.push(path);
        }
        folders
            .into_iter()
            .filter(|folder| !folder.as_os_str().is_empty())
            .find(|folder| fs::symlink_metadata(self.path.join(folder).join(".git")).is_ok())
            .map(|folder| format!("{}/.git", folder.display()))
    }

    /// Seals, prepares and lands the job in one step, then removes the worktree. Returns a
    /// cleanup warning; a blocked merge is an error that ends with the recovery text.
    pub(crate) fn finish(&self, room: &Room, id: &str) -> Result<Option<String>> {
        let (head, deliverables) = self.integrate(room, id).map_err(|error| {
            anyhow::anyhow!("Automatic merge blocked: {error:#}\n{}", self.recovery())
        })?;
        Ok(self.cleanup_with_deliverables(&head, &deliverables))
    }

    /// Returns the sealed head that landed and the deliverables already copied to the room.
    fn integrate(&self, room: &Room, id: &str) -> Result<(String, Vec<PathBuf>)> {
        let paths = jobs::Jobs::new(room).declared_paths(id);
        let head = self.seal(id, &paths)?;
        // The direct path keeps today's rule (`land_when_dirty = "never"`): any uncommitted
        // tracked change in the room checkout blocks. `land` alone blocks only on the paths
        // the landing changes.
        ensure!(
            self.main_dirty_paths()?.is_empty(),
            "the room checkout has uncommitted changes"
        );
        // Without a queue in front, rebuild when the room branch advances before landing.
        let mut attempts = 0;
        loop {
            let current = git_text(&self.project, &["rev-parse", "--verify", "HEAD^{commit}"])?;
            let candidate = self.candidate(&current)?;
            match self.land_on(room, &candidate, Some(&current)) {
                Ok(landed) if landed.from == landed.to => {
                    let deliverables = self.deliverable_paths(&paths)?;
                    self.keep_deliverables(room, &deliverables)?;
                    return Ok((head, deliverables));
                }
                Ok(_) => return Ok((head, Vec::new())),
                Err(LandError::HeadMoved(_)) if attempts < 2 => attempts += 1,
                Err(error) => return Err(error.into()),
            }
        }
    }

    /// [`Worktree::cleanup_with_deliverables`] for the commit the job branch holds now.
    pub(crate) fn cleanup(&self) -> Option<String> {
        match self.branch_head() {
            Ok(head) => self.cleanup_with_deliverables(&head, &[]),
            Err(error) => Some(format!("{error:#}")),
        }
    }

    /// Removes the worktree, its private Git directory and the starting-commit pin after the
    /// job was accepted with the commit `head`, and the untracked files already preserved by
    /// [`Worktree::keep_deliverables`]. Returns a warning, with the manual steps, when something
    /// stays behind. No lock stops a commit in the checkout, so a newer one is looked for again
    /// right before the checkout goes and, once nobody can commit there, before its commits go.
    pub(crate) fn cleanup_with_deliverables(
        &self,
        head: &str,
        deliverables: &[PathBuf],
    ) -> Option<String> {
        if let Err(error) = self.remove(head, deliverables) {
            return Some(format!(
                "Merged into {}, but kept worktree {} and branch {}: {error:#}\n{}\
                 After saving remaining files, run `git -C {} worktree remove -- {}`. \
                 Then remove the private Git directory and run `git -C {} update-ref -d {} {}`.",
                self.target,
                self.path.display(),
                self.branch,
                self.review_note(),
                shell_quote(&self.common_git_dir.to_string_lossy()),
                shell_quote(&self.path.to_string_lossy()),
                shell_quote(&self.project.to_string_lossy()),
                shell_quote(&self.base_ref),
                self.base,
            ));
        }
        self.remove_state(head).err().map(|error| {
            format!(
                "Merged and removed the checkout. Cleanup of Git state at {} failed: {error:#}",
                self.common_git_dir.display()
            )
        })
    }

    /// The tamper checks to pass before any host Git runs in the checkout after an agent.
    pub(crate) fn verify_git(&self) -> Result<()> {
        self.verify_admin()?;
        self.verify_objects()
    }

    /// The job can write its own admin directory. Roomia runs Git there outside the
    /// sandbox, so refuse when the job redirected it or planted per-worktree config
    /// (filters, hooks, fsmonitor) that Git would execute.
    pub(crate) fn verify_admin(&self) -> Result<()> {
        let common = fs::read_to_string(self.git_dir.join("commondir"))
            .context("the job worktree lost its commondir file")?;
        ensure!(
            roomia_platform::fs::canonicalize(self.git_dir.join(common.trim()))
                .is_ok_and(|dir| dir == self.common_git_dir),
            "the job changed the common Git directory of its worktree"
        );
        let back = fs::read_to_string(self.git_dir.join("gitdir"))
            .context("the job worktree lost its gitdir file")?;
        ensure!(
            Path::new(back.trim()) == self.path.join(".git"),
            "the job changed where its worktree admin directory points"
        );
        let link = fs::read_to_string(self.path.join(".git"))
            .context("the job worktree lost its .git file")?;
        ensure!(
            link.trim().strip_prefix("gitdir:").map(str::trim) == self.git_dir.to_str(),
            "the job changed the .git file of its worktree"
        );
        ensure!(
            !self.git_dir.join("config.worktree").try_exists()?,
            "the job added per-worktree Git configuration"
        );
        // Worktrees are made only for checkouts without submodules, so a Git link came from the
        // job. A plain `git status` in the checkout, as the recovery text suggests, would run
        // Git inside that repository with its configuration.
        // The starting commit has neither, so a diff against it finds every committed link
        // without listing the whole tree. On the command line, `--ignore-submodules=none` wins
        // over a `.gitmodules` that would hide one.
        let committed = worktree_git(
            &self.path,
            [
                "diff-tree",
                "-r",
                "-z",
                "--raw",
                "--no-renames",
                "--ignore-submodules=none",
                &self.base,
                "HEAD",
            ],
        )?;
        ensure!(
            !self.path.join(".gitmodules").exists()
                && !committed
                    .stdout
                    .split(|byte| *byte == 0)
                    .any(|field| field.starts_with(b":") && field.get(8..15) == Some(b"160000 "))
                && self.staged_gitlinks()?.is_empty(),
            "the job put a Git repository (a submodule) in its checkout"
        );
        Ok(())
    }

    /// Paths with a Git link in the index, conflict stages included.
    fn staged_gitlinks(&self) -> Result<Vec<PathBuf>> {
        let output = worktree_git(&self.path, ["ls-files", "--stage", "-z"])?;
        Ok(output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|entry| entry.starts_with(b"160000 "))
            .filter_map(|entry| {
                let tab = entry.iter().position(|byte| *byte == b'\t')?;
                Some(roomia_platform::fs::path_from_bytes(&entry[tab + 1..]).into_owned())
            })
            .collect())
    }

    /// Puts back the HEAD version of each path roomia's own `git add` just recorded as a Git
    /// link (a tracked path the job replaced with a repository) and returns them, to be kept
    /// out of the commit as leftovers.
    fn unstage_gitlinks(&self) -> Result<Vec<PathBuf>> {
        let links = self.staged_gitlinks()?;
        if !links.is_empty() {
            let mut args: Vec<&OsStr> = ["--literal-pathspecs", "reset", "-q", "HEAD", "--"]
                .map(OsStr::new)
                .to_vec();
            args.extend(links.iter().map(|path| path.as_os_str()));
            worktree_git(&self.path, args)?;
        }
        Ok(links)
    }

    /// Checks that the job did not tamper with the Git state Roomia is about to use outside
    /// the sandbox, then commits the job's uncommitted changes to tracked files. An untracked
    /// file is committed only when the call declared it: inside the workspace `paths`, inside
    /// an `access.edit` or `access.move` folder, or equal to a path named there. Every other
    /// one stays in the checkout, and the job does not land until the leader reviews it.
    /// Returns the job head.
    pub(crate) fn seal(&self, id: &str, paths: &[String]) -> Result<String> {
        self.verified_head()?;
        if !status(&self.path, false)?.is_empty() {
            self.commit_uncommitted(id, paths)?;
        }
        self.sealed_head()
    }

    /// Remembers the job's own files before a formatter runs in the checkout: those that differ
    /// from the commit it started from or from HEAD, and the untracked ones. `None` when the job
    /// changed nothing. Call [`Worktree::verify_git`] first.
    pub(crate) fn before_format(&self) -> Result<Option<Unformatted>> {
        // After a conflict resolution, `base..HEAD` also holds the room's work.
        let head = git_text(&self.path, &["rev-parse", "HEAD"])?;
        let start = self.resolved_on(&head)?.unwrap_or(&self.base);
        let mut paths = changed_in_checkout(&self.path, Some(start))?;
        if paths.is_empty() {
            return Ok(None);
        }
        paths.extend(changed_in_checkout(&self.path, None)?);
        let mut files = BTreeMap::new();
        for path in paths {
            let file = self.path.join(&path);
            let before = match fs::symlink_metadata(&file) {
                Ok(meta) if meta.is_file() => Before::File(fs::read(&file)?, meta.permissions()),
                Ok(_) => Before::Other,
                Err(_) => Before::Absent,
            };
            files.insert(path, before);
        }
        Ok(Some(Unformatted(files)))
    }

    /// Puts back every file the formatter touched that is not the job's: tracked ones as HEAD
    /// holds them, and new ones are removed. Ignored files stay. With `discard`, the job's own
    /// files also get back the content they had before.
    pub(crate) fn after_format(&self, before: &Unformatted, discard: bool) -> Result<()> {
        self.verify_git()?;
        let root = roomia_platform::fs::canonicalize(&self.path)?;
        // A folder the formatter turned into a link must not lead a write out of the checkout.
        let inside = |file: &Path| {
            file.parent()
                .and_then(|parent| roomia_platform::fs::canonicalize(parent).ok())
                .is_some_and(|parent| parent.starts_with(&root))
        };
        for (path, state) in &before.0 {
            let file = self.path.join(path);
            match state {
                Before::File(content, permissions) if discard => {
                    let meta = fs::symlink_metadata(&file);
                    if meta.as_ref().is_ok_and(|meta| meta.is_file())
                        && fs::read(&file)? == *content
                    {
                        continue;
                    }
                    if let Some(parent) = file.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    ensure!(inside(&file), "{} left the checkout", path.display());
                    if meta.is_ok() {
                        fs::remove_file(&file)?;
                    }
                    fs::write(&file, content)?;
                    fs::set_permissions(&file, permissions.clone())?;
                }
                // The job deleted it: the formatter does not bring it back.
                Before::Absent if inside(&file) && fs::symlink_metadata(&file).is_ok() => {
                    fs::remove_file(&file)?;
                }
                _ => {}
            }
        }
        let tracked = worktree_git(
            &self.path,
            [
                "diff",
                "--name-only",
                "-z",
                "--no-renames",
                "--ignore-submodules=dirty",
                "HEAD",
                "--",
            ],
        )?;
        let mut touched = nul_paths(&tracked.stdout);
        touched.retain(|path| !before.0.contains_key(path));
        if !touched.is_empty() {
            let mut args: Vec<&OsStr> = [
                "--literal-pathspecs",
                "restore",
                "--source=HEAD",
                "--worktree",
                "--",
            ]
            .map(OsStr::new)
            .to_vec();
            args.extend(touched.iter().map(|path| path.as_os_str()));
            worktree_git(&self.path, args)?;
        }
        // Listed only now: a `.gitignore` the formatter changed is back as it was.
        for path in self.untracked_files()? {
            let file = self.path.join(&path);
            if !before.0.contains_key(&path)
                && !path.as_os_str().as_encoded_bytes().ends_with(b"/")
                && inside(&file)
            {
                fs::remove_file(&file)?;
            }
        }
        Ok(())
    }

    /// What the call declared it writes: `paths`, and the job's `access.edit` and
    /// `access.move`, where only an entry with a trailing `/` (or `.`) is a folder.
    fn declared(&self, paths: &[String]) -> Declared {
        let access = self
            .jobs
            .as_ref()
            .and_then(|jobs| jobs.declared_access(&self.id));
        Declared::new(&self.project, paths, access.as_ref())
    }

    /// The committing half of [`Worktree::seal`]: commits tracked changes and the untracked
    /// files the call declared, and keeps every other untracked file in the checkout.
    fn commit_uncommitted(&self, id: &str, paths: &[String]) -> Result<()> {
        let declared = self.declared(paths);
        // An undeclared index addition is not declared work either: unstage it so it stays
        // an untracked leftover like any other undeclared file.
        let rejected: Vec<PathBuf> = self
            .staged_additions()?
            .into_iter()
            .filter(|path| !declared.covers(path))
            .collect();
        if !rejected.is_empty() {
            let mut args: Vec<&OsStr> = vec![
                OsStr::new("--literal-pathspecs"),
                OsStr::new("reset"),
                OsStr::new("-q"),
                OsStr::new("HEAD"),
                OsStr::new("--"),
            ];
            args.extend(rejected.iter().map(|path| path.as_os_str()));
            worktree_git(&self.path, args)?;
        }
        // Save the index separately so a partially staged file keeps both versions.
        self.commit_index(&chair_subject(id, true))?;
        // No pathspec: Git refuses `.` when it matches no file, as in a tree without files,
        // and this runs from the checkout's root, so it covers the same files.
        worktree_git(&self.path, ["add", "-u"])?;
        let take: Vec<PathBuf> = self
            .untracked_files()?
            .into_iter()
            // `git add` would record a repository inside the checkout (listed as `dir/`) as a
            // submodule; it stays a leftover for review instead.
            .filter(|path| {
                declared.covers(path) && !path.as_os_str().as_encoded_bytes().ends_with(b"/")
            })
            .collect();
        if !take.is_empty() {
            let mut args: Vec<&OsStr> = vec![
                OsStr::new("--literal-pathspecs"),
                OsStr::new("add"),
                OsStr::new("--"),
            ];
            args.extend(take.iter().map(|path| path.as_os_str()));
            worktree_git(&self.path, args)?;
        }
        // `add -u` records a tracked path the job replaced with a repository as a Git link.
        let links = self.unstage_gitlinks()?;
        ensure!(
            links.is_empty(),
            "the job replaced {} with a Git repository; it stays in the checkout for review",
            links
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
        self.commit_index(&chair_subject(id, false))
    }

    /// Paths added to the index but not in HEAD, relative to the checkout root.
    fn staged_additions(&self) -> Result<Vec<PathBuf>> {
        let output = worktree_git(
            &self.path,
            [
                "diff",
                "--cached",
                "--name-only",
                "-z",
                "--no-renames",
                "--diff-filter=A",
            ],
        )?;
        Ok(nul_paths(&output.stdout))
    }

    /// Untracked, non-ignored files in the checkout, relative to its root.
    fn untracked_files(&self) -> Result<Vec<PathBuf>> {
        let output = worktree_git(
            &self.path,
            ["ls-files", "--others", "--exclude-standard", "-z"],
        )?;
        Ok(nul_paths(&output.stdout))
    }

    /// One line naming the untracked files still in the checkout, or nothing when there are
    /// none or they cannot be listed.
    fn review_note(&self) -> String {
        self.untracked_review_note(&[]).unwrap_or_default()
    }

    fn untracked_review_note(&self, deliverables: &[PathBuf]) -> Result<String> {
        let mut files = self.untracked_files()?;
        files.retain(|path| !deliverables.contains(path));
        if files.is_empty() {
            return Ok(String::new());
        }
        let shown: Vec<String> = files
            .iter()
            .take(20)
            .map(|path| path.display().to_string())
            .collect();
        let more = if files.len() > shown.len() {
            format!(" and {} more", files.len() - shown.len())
        } else {
            String::new()
        };
        Ok(format!(
            "Untracked files kept in the worktree for review: {}{more}.\n",
            shown.join(", ")
        ))
    }

    pub(crate) fn ensure_no_untracked_files(&self, deliverables: &[PathBuf]) -> Result<()> {
        let note = self.untracked_review_note(deliverables)?;
        ensure!(
            note.is_empty(),
            "Commit the remaining job files before landing. {}\nReview them in {}: commit the \
             ones to keep or delete them, then run `roomia merge retry {}`.",
            note.trim_end(),
            self.path.display(),
            self.id
        );
        Ok(())
    }

    /// Every tamper check on the job worktree. Returns its HEAD.
    fn verified_head(&self) -> Result<String> {
        self.verify_admin()?;
        self.verify_objects()?;
        let branch = format!("refs/heads/{}", self.branch);
        ensure!(
            git_text(&self.path, &["symbolic-ref", "HEAD"])? == branch,
            "the job changed branches"
        );
        ensure_idle(&self.git_dir)?;
        ensure_visible_index(&self.path)?;
        let head = git_text(&self.path, &["rev-parse", "HEAD"])?;
        ensure!(
            is_ancestor(&self.path, &self.base, &head)?,
            "the job branch no longer descends from its starting commit"
        );
        Ok(head)
    }

    /// The head of a sealed worktree, after the tamper checks again. Untracked files the
    /// seal deliberately kept may remain; any tracked change still fails.
    pub(crate) fn sealed_head(&self) -> Result<String> {
        let head = self.verified_head()?;
        ensure!(
            only_untracked(&self.path)?,
            "the job worktree still has uncommitted changes"
        );
        Ok(head)
    }

    /// Prepares landing the sealed job on `project_head` without taking the workspace lock
    /// and without touching either checkout. Imports the job head into the project and, when
    /// both sides changed, writes an unreferenced merge commit with `project_head` as first
    /// parent.
    pub(crate) fn candidate(&self, project_head: &str) -> Result<Candidate> {
        self.candidate_for(project_head, None)
    }

    pub(crate) fn candidate_for(
        &self,
        project_head: &str,
        expected: Option<&str>,
    ) -> Result<Candidate> {
        let head = self.sealed_head()?;
        ensure!(
            expected.is_none_or(|expected| expected == head),
            "the job commit changed during the merge"
        );
        let project = &self.project;
        let current = git_text(
            project,
            &[
                "rev-parse",
                "--verify",
                &format!("{project_head}^{{commit}}"),
            ],
        )?;
        ensure!(
            is_ancestor(project, self.room_start(), &current)?,
            "the room branch moved away from the job's starting commit"
        );
        if head == self.base || head == current {
            return Ok(Candidate::UpToDate);
        }
        self.import_head(&head)?;
        // The merge queue waits for this; the check here keeps every other way in safe. It
        // comes before the comparison below, which would take a job that undoes its parent's
        // change for landed work.
        if let Some(parent) = self.unlanded_parents(&current)?.first() {
            anyhow::bail!(
                "the job started from commit {} of job {}, which is not on the room branch; \
                 nothing landed",
                parent.commit,
                parent.job
            );
        }
        if holds_job_work(project, &self.base, &head, &current)?.is_some() {
            return Ok(Candidate::UpToDate);
        }
        if is_ancestor(project, &current, &head)? {
            return Ok(Candidate::FastForward(head));
        }
        let merged = merge_commit(project, &current, &head, &merge_subject(&self.id))?;
        Ok(match merged {
            Ok(commit) => Candidate::Merge(commit),
            Err(paths) => Candidate::Conflict(paths),
        })
    }

    /// Paths the job changed since it started (`base..head`). `head` must be in the project,
    /// which `candidate` ensures for any head it did not report as up to date.
    #[allow(dead_code)] // For the merge queue (issue 72), not wired yet.
    pub(crate) fn changed_paths(&self, head: &str) -> Result<Vec<PathBuf>> {
        let output = worktree_git(
            &self.project,
            [
                "diff-tree",
                "-r",
                "-z",
                "--no-renames",
                "--name-only",
                &self.base,
                head,
            ],
        )?;
        Ok(output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|path| !path.is_empty())
            .map(|path| roomia_platform::fs::path_from_bytes(path).into_owned())
            .collect())
    }

    /// The job's change to Rust files (`base..head`) as a unified diff. `head` must be in the
    /// project, as for [`Worktree::changed_paths`].
    pub(crate) fn rust_diff(&self, head: &str) -> Result<String> {
        let output = worktree_git(
            &self.project,
            [
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--no-renames",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                "--unified=3",
                &self.base,
                head,
                "--",
                "*.rs",
            ],
        )?;
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// Paths the job changed since it started, read in the job's own checkout, where a sealed
    /// head exists before the merge queue imports it into the project.
    pub(crate) fn sealed_paths(&self, head: &str) -> Result<Vec<PathBuf>> {
        self.paths_between(&self.base, head)
    }

    /// Paths changed from `from` to `head`, read in the job's own checkout.
    pub(crate) fn paths_between(&self, from: &str, head: &str) -> Result<Vec<PathBuf>> {
        let output = worktree_git(
            &self.path,
            [
                "diff-tree",
                "-r",
                "-z",
                "--no-renames",
                "--name-only",
                from,
                head,
            ],
        )?;
        Ok(nul_paths(&output.stdout))
    }

    /// Commits in this fresh checkout the change from the landed commit `head` of the project
    /// back to `target` (a commit or tree, see [`Worktree::revert_target`]), as a new commit on
    /// the checkout's start, and returns the files it changes: none when that work is no longer
    /// there. The inner error names the paths where the change does not apply, and then nothing
    /// was committed.
    pub(crate) fn commit_revert(
        &self,
        head: &str,
        target: &str,
        subject: &str,
    ) -> Result<Result<Vec<PathBuf>, Vec<String>>> {
        let current = git_text(&self.path, &["rev-parse", "--verify", "HEAD^{commit}"])?;
        let tree = match replayed_tree(&self.path, head, target, &current)? {
            Ok(tree) => tree,
            Err(paths) => return Ok(Err(paths)),
        };
        if tree == git_text(&self.path, &["rev-parse", "--verify", "HEAD^{tree}"])? {
            return Ok(Ok(Vec::new()));
        }
        let commit = git_text(
            &self.path,
            &["commit-tree", &tree, "-p", &current, "-m", subject],
        )?;
        // The checkout was just made, so it holds nothing to lose.
        worktree_git(&self.path, ["reset", "-q", "--hard", &commit])?;
        Ok(Ok(self.paths_between(&current, &commit)?))
    }

    /// Those of `files` that neither `paths` nor the job's declared `access` covers.
    pub(crate) fn undeclared(&self, paths: &[String], mut files: Vec<PathBuf>) -> Vec<PathBuf> {
        let declared = self.declared(paths);
        files.retain(|file| !declared.covers(file));
        files
    }

    /// Untracked files the seal left out of the commit, kept deliverables aside.
    pub(crate) fn left_out_files(&self, paths: &[String]) -> Result<Vec<PathBuf>> {
        let deliverables = self.deliverable_paths(paths)?;
        let mut files = self.untracked_files()?;
        files.retain(|file| !deliverables.contains(file));
        Ok(files)
    }

    /// [`documentation_only`] for the merge candidate `commit`, which must be in the project.
    pub(crate) fn candidate_documentation_only(
        &self,
        changed: &[PathBuf],
        commit: &str,
    ) -> Result<bool> {
        documentation_only(&self.project, changed, commit)
    }

    pub(crate) fn review_base(&self) -> &str {
        &self.base
    }

    /// The patch the leader reviews, followed by the untracked files it leaves out.
    pub(crate) fn review_diff(&self, base: &str, head: &str) -> Result<String> {
        let mut diff = patch_text(self.review_patch(base, head)?);
        diff.push_str(&self.left_out_note()?);
        Ok(diff)
    }

    /// Every untracked, non-ignored file still in the checkout, one per line with the reason
    /// the seal left it out. Names are quoted, so none can pose as a line of the patch.
    fn left_out_note(&self) -> Result<String> {
        let files = self.untracked_files()?;
        if files.is_empty() {
            return Ok(String::new());
        }
        let paths = self
            .jobs
            .as_ref()
            .map(|jobs| jobs.declared_paths(&self.id))
            .unwrap_or_default();
        let declared = self.declared(&paths);
        let mut note = String::from(
            "\n# Untracked files left out of this commit; they stay in the job checkout and \
             hold the merge:\n",
        );
        for file in files {
            let reason = if file.as_os_str().as_encoded_bytes().ends_with(b"/") {
                "a Git repository inside the checkout"
            } else if declared.covers(&file) {
                "declared, but not in this commit"
            } else {
                "outside the declared paths and access.edit/access.move"
            };
            note.push_str(&format!("# {file:?}: {reason}\n"));
        }
        Ok(note)
    }

    fn review_patch(&self, base: &str, head: &str) -> Result<Vec<u8>> {
        patch_between(&self.path, base, head)
    }

    /// Keep the sealed changes on the usual saved-work branch and leave the checkout intact.
    pub(crate) fn save_review(&self, room: &Room, base: &str, head: &str) -> Result<SavedWork> {
        let output = worktree_git(
            &self.path,
            [
                "diff",
                "--numstat",
                "-z",
                "--no-renames",
                "--no-ext-diff",
                "--no-textconv",
                base,
                head,
                "--",
            ],
        )?;
        let stats = parse_numstat(&output.stdout);
        let patch = self.review_patch(base, head)?;
        let path = saved_patch_path(room, &self.id)?;
        atomic_write(&path, &patch)?;
        self.import_head(head)?;
        let branch = saved_branch(&self.id);
        worktree_git(
            &self.project,
            ["update-ref", &format!("refs/heads/{branch}"), head],
        )?;
        Ok(SavedWork {
            branch: Some(branch),
            commit: Some(head.into()),
            base: base.into(),
            patch: Some(path),
            worktree: self.path.clone(),
            files: stats.iter().map(|file| file.path.clone()).collect(),
            diff_stat: diff_stat(&stats),
            ..SavedWork::default()
        })
    }

    /// Untracked regular files, including ignored ones, in `deliverables/` or the call's
    /// declared files and directories, and the files its `access` says it writes.
    pub(crate) fn deliverable_paths(&self, paths: &[String]) -> Result<Vec<PathBuf>> {
        let mut named = self.named_paths(paths);
        named.extend(self.access_files());
        self.untracked_in(&named)
    }

    /// As [`Worktree::deliverable_paths`], for a job that landed a commit. A declared directory
    /// then holds source next to build output, and only the ignored files are left untracked in
    /// it, so of the declared paths only those of files count.
    pub(crate) fn landed_deliverables(&self, paths: &[String]) -> Result<Vec<PathBuf>> {
        let mut named = self.named_paths(paths);
        named.retain(|path| !self.path.join(path).is_dir());
        named.extend(self.access_files());
        self.untracked_in(&named)
    }

    /// The files named in the job's `access.edit` and `access.move`. An entry with a trailing `/`,
    /// or one that is a folder in the checkout, is left out: what Git ignores there is mostly
    /// build output.
    fn access_files(&self) -> Vec<PathBuf> {
        let mut files = self.declared(&[]).files;
        files.retain(|file| !self.path.join(file).is_dir());
        files
    }

    /// The call's declared files and directories, without one that is the whole workspace.
    fn named_paths(&self, paths: &[String]) -> Vec<PathBuf> {
        declared_areas(&self.project, paths)
            .iter()
            .filter(|area| !area.parts().is_empty())
            .map(|area| area.parts().iter().collect())
            .collect()
    }

    /// Untracked regular files in `deliverables/` and at or below the paths of `named`.
    fn untracked_in(&self, named: &[PathBuf]) -> Result<Vec<PathBuf>> {
        let mut args: Vec<&OsStr> = ["--literal-pathspecs", "ls-files", "--others", "-z", "--"]
            .iter()
            .map(OsStr::new)
            .collect();
        args.push(OsStr::new("deliverables/"));
        args.extend(named.iter().map(|path| path.as_os_str()));
        let mut files = Vec::new();
        for file in nul_paths(&worktree_git(&self.path, args)?.stdout) {
            let source = self.path.join(&file);
            // A link, also in a parent folder, could point anywhere outside the checkout.
            if fs::symlink_metadata(&source).is_ok_and(|metadata| metadata.is_file())
                && roomia_platform::fs::canonicalize(&source)? == source
            {
                files.push(file);
            }
        }
        Ok(files)
    }

    /// Copies the files found by [`Worktree::deliverable_paths`] before cleanup. A file the
    /// room already holds with the same content is left out, and a different one is never
    /// overwritten. Returns each copied file, relative to the checkout, with its copy.
    pub(crate) fn keep_deliverables(
        &self,
        room: &Room,
        files: &[PathBuf],
    ) -> Result<Vec<(PathBuf, PathBuf)>> {
        let mut kept = Vec::new();
        for file in files {
            let source = self.path.join(file);
            ensure!(
                roomia_platform::fs::canonicalize(&source)? == source,
                "the deliverable path was redirected"
            );
            let content = fs::read(&source)?;
            let same = |path: &Path| fs::read(path).is_ok_and(|other| other == content);
            if same(&self.project.join(file)) {
                continue;
            }
            let name = file
                .strip_prefix("deliverables")
                .ok()
                .filter(|path| !path.as_os_str().is_empty())
                .unwrap_or(file);
            ensure!(
                name.components()
                    .all(|part| matches!(part, std::path::Component::Normal(_))),
                "the deliverable path leaves the deliverables folder: {}",
                file.display()
            );
            let root = room.deliverables();
            let wanted = root.join(name);
            let parent = wanted
                .parent()
                .context("deliverable has no parent folder")?
                .to_owned();
            plain_dirs(&root, &parent, false)?;
            let mut copy = wanted.clone();
            let mut attempt = 1;
            while fs::symlink_metadata(&copy).is_ok() && !same(&copy) {
                let mut other = wanted.file_stem().unwrap_or_default().to_owned();
                other.push(format!("-{}", self.id));
                if attempt > 1 {
                    other.push(format!("-{attempt}"));
                }
                if let Some(extension) = wanted.extension() {
                    other.push(".");
                    other.push(extension);
                }
                copy = wanted.with_file_name(other);
                attempt += 1;
            }
            if fs::symlink_metadata(&copy).is_ok() {
                continue;
            }
            plain_dirs(&root, &parent, true)?;
            roomia_platform::fs::open_nofollow(
                &copy,
                OpenOptions::new().write(true).create_new(true),
            )
            .and_then(|mut target| target.write_all(&content))
            .with_context(|| format!("could not keep {} as {}", file.display(), copy.display()))?;
            kept.push((file.clone(), copy));
        }
        Ok(kept)
    }

    /// Fast-forwards the room branch to the candidate under the exclusive workspace lock.
    /// Refuses when the branch is no longer where the candidate was built, so an untested tree
    /// never lands. Uncommitted edits in the room checkout block only when they touch a path
    /// the landing changes; Git keeps the others as they are.
    #[cfg(test)]
    pub(crate) fn land(&self, room: &Room, candidate: &Candidate) -> Result<Landed, LandError> {
        self.land_on(room, candidate, None)
    }

    /// As `land`, with the room head `candidate` was built on, so a branch reset below it
    /// counts as moved.
    pub(crate) fn land_on(
        &self,
        room: &Room,
        candidate: &Candidate,
        parent: Option<&str>,
    ) -> Result<Landed, LandError> {
        let deliverables = if *candidate == Candidate::UpToDate {
            let paths = jobs::Jobs::new(room).declared_paths(&self.id);
            self.deliverable_paths(&paths)?
        } else {
            Vec::new()
        };
        self.land_with_deliverables(room, candidate, parent, &deliverables, None)
    }

    /// `parent` is the room head `candidate` was tested on. `turn` is the lock file of the merge
    /// queue's turn. The Git command that moves the branch keeps it locked until it exits, also
    /// when this process is killed meanwhile.
    pub(crate) fn land_with_deliverables(
        &self,
        room: &Room,
        candidate: &Candidate,
        parent: Option<&str>,
        deliverables: &[PathBuf],
        turn: Option<&File>,
    ) -> Result<Landed, LandError> {
        self.land_members(room, candidate, parent, deliverables, &[], turn)
    }

    /// Lands `commit`, the [`batch_candidate`] of the sealed `members` (#350), as
    /// [`Worktree::land_with_deliverables`] does. Under the workspace lock it also refuses when
    /// any member was cancelled or closed, or its checkout no longer holds exactly the commit it
    /// was sealed at.
    pub(crate) fn land_batch(
        room: &Room,
        members: &[(&Self, &str)],
        commit: &str,
        turn: &File,
    ) -> Result<Landed, LandError> {
        let (first, _) = members.first().context("a batch without jobs")?;
        let candidate = Candidate::Merge(commit.into());
        first.land_members(room, &candidate, None, &[], members, Some(turn))
    }

    /// `members` are the jobs of a batch, this one included, with their sealed commits.
    fn land_members(
        &self,
        room: &Room,
        candidate: &Candidate,
        parent: Option<&str>,
        deliverables: &[PathBuf],
        members: &[(&Self, &str)],
        turn: Option<&File>,
    ) -> Result<Landed, LandError> {
        if let Candidate::Conflict(paths) = candidate {
            return Err(LandError::Conflict(paths.clone()));
        }
        // Shared-checkout writers and backlog verification use the same lock.
        let _lock = Workspace::lock(room, Access::Exclusive)?;
        // Closed counts too: while this landing waited for the workspace lock (#343).
        let gone = |id: &str| {
            jobs::cancelled_record(room.path(), id) || jobs::closed_record(room.path(), id)
        };
        let cancelled = || {
            gone(&self.id)
                || members.iter().any(|(worktree, _)| gone(&worktree.id))
                || (jobs::cancellable() && jobs::check_cancelled().is_err())
        };
        let ensure_sealed = || -> Result<()> {
            for (worktree, head) in members {
                ensure!(
                    worktree.sealed_head()? == *head,
                    "the commit of job {} changed during the merge",
                    worktree.id
                );
                worktree.ensure_no_untracked_files(&[])?;
            }
            Ok(())
        };
        if cancelled() {
            return Err(LandError::Cancelled);
        }
        ensure_sealed()?;
        let allowed = if *candidate == Candidate::UpToDate {
            deliverables
        } else {
            &[]
        };
        self.ensure_no_untracked_files(allowed)?;
        let project = &self.project;
        let current = self.target_head()?;
        let unchanged = Landed {
            from: current.clone(),
            to: current.clone(),
        };
        if candidate.commit() == Some(current.as_str()) {
            return Ok(unchanged);
        }
        let merged: &str = match candidate {
            Candidate::Conflict(_) => unreachable!("conflicts returned above"),
            Candidate::UpToDate => {
                // Nothing moves, but the job's work must still be on the branch.
                let head = self.branch_head()?;
                if head == self.base
                    || head == current
                    || (self.unlanded_parents(&current)?.is_empty()
                        && holds_job_work(project, &self.base, &head, &current)?.is_some())
                {
                    return Ok(unchanged);
                }
                return Err(LandError::HeadMoved(current));
            }
            // The landed tree is the candidate's tree, so a branch that only moved along the
            // candidate's history still lands exactly what was tested. A branch reset below
            // the job's starting commit, or below the parent commit that was tested, would
            // bring dropped room commits back, so that counts as moved, and so does one that
            // no longer holds a parent's work.
            Candidate::FastForward(sha) => {
                let before_parent = match parent {
                    Some(parent) if parent != current => !is_ancestor(project, parent, &current)?,
                    _ => false,
                };
                if before_parent
                    || !is_ancestor(project, self.room_start(), &current)?
                    || !is_ancestor(project, &current, sha)?
                    || !self.unlanded_parents(&current)?.is_empty()
                {
                    return Err(LandError::HeadMoved(current));
                }
                sha
            }
            Candidate::Merge(sha) => {
                if git_text(project, &["rev-parse", "--verify", &format!("{sha}^1")])? != current {
                    return Err(LandError::HeadMoved(current));
                }
                sha
            }
        };
        if merged == current {
            return Ok(unchanged);
        }
        self.ensure_landable(&current, merged)?;
        ensure_sealed()?;
        // Under the jobs lock, which every cancel and close takes: one that came first is seen
        // here, and a later one finds the branch already moved.
        jobs::Jobs::new(room).locked(|| {
            if cancelled() {
                return Ok(Err(LandError::Cancelled));
            }
            // `current` was read before the landability checks and the wait for this lock; a
            // branch reset or switch since then still counts as moved. Git has no conditional
            // fast-forward, so the ref update itself cannot be atomic with this read.
            let head = match self.target_head() {
                Ok(head) => head,
                Err(error) => return Ok(Err(error)),
            };
            if head != current {
                return Ok(Err(LandError::HeadMoved(head)));
            }
            let args = [
                "merge",
                "--ff-only",
                "--no-autostash",
                "--no-overwrite-ignore",
                "--no-squash",
                // Nobody may be left to read what Git prints.
                "--quiet",
                "--",
                merged,
            ];
            worktree_git_holding(project, args, turn)?;
            Ok(Ok(()))
        })??;
        if git_text(project, &["symbolic-ref", "HEAD"])? != self.target
            || git_text(project, &["rev-parse", "HEAD"])? != merged
        {
            return Err(anyhow::anyhow!("the room branch did not reach the prepared merge").into());
        }
        Ok(Landed {
            from: current,
            to: merged.into(),
        })
    }

    /// The files the sealed job adds when they are all it changes and every one looks like
    /// junk an interrupted test run left behind: it lies in a `.tmp*` folder (what `tempfile`
    /// creates) or the room checkout's ignore rules exclude it. `None` when the job changes
    /// anything else, such as a tracked file (commit 954f75c landed only such folders).
    pub(crate) fn fixture_only_change(&self) -> Result<Option<Vec<String>>> {
        let head = self.sealed_head()?;
        let project = &self.project;
        let changed = |filter: Option<&str>| -> Result<Vec<String>> {
            let range = format!("{}..{head}", self.base);
            let mut args = vec!["diff", "--name-only", "-z", "--no-renames", "--no-ext-diff"];
            args.extend(filter);
            args.extend([range.as_str(), "--"]);
            // The job's commits are only in the private Git directory until it lands.
            Ok(worktree_git(&self.common_git_dir, args)?
                .stdout
                .split(|byte| *byte == 0)
                .filter(|path| !path.is_empty())
                .map(|path| String::from_utf8_lossy(path).into_owned())
                .collect())
        };
        let added = changed(Some("--diff-filter=A"))?;
        if added.is_empty() || added.len() != changed(None)?.len() {
            return Ok(None);
        }
        let in_tmp_folder = |path: &str| {
            let mut parts = path.split('/');
            parts.next_back();
            parts.any(|part| part.starts_with(".tmp"))
        };
        let rest: Vec<_> = added.iter().filter(|path| !in_tmp_folder(path)).collect();
        if !rest.is_empty() {
            let mut input = Vec::new();
            for path in &rest {
                input.extend_from_slice(path.as_bytes());
                input.push(0);
            }
            let mut check = git_command(project);
            check
                .args(["check-ignore", "-z", "--stdin"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let mut child = check.spawn().context("could not run git check-ignore")?;
            let mut stdin = child
                .stdin
                .take()
                .context("git check-ignore has no stdin")?;
            // Write from another thread so a long answer cannot fill the pipe and stall both.
            let writer = std::thread::spawn(move || stdin.write_all(&input));
            let output = child.wait_with_output()?;
            writer
                .join()
                .map_err(|_| anyhow::anyhow!("writing to git check-ignore panicked"))??;
            // Exit 1 means no path is ignored.
            ensure!(
                matches!(output.status.code(), Some(0 | 1)),
                "git check-ignore failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let ignored = output
                .stdout
                .split(|byte| *byte == 0)
                .filter(|path| !path.is_empty())
                .count();
            if ignored != rest.len() {
                return Ok(None);
            }
        }
        Ok(Some(added))
    }

    /// Tracked paths with uncommitted or staged changes in the room checkout, for
    /// `land_when_dirty = "never"`.
    pub(crate) fn main_dirty_paths(&self) -> Result<Vec<String>> {
        Ok(dirty_tracked(&self.project)?
            .iter()
            .map(|path| String::from_utf8_lossy(path).into_owned())
            .collect())
    }

    /// The job branch tip as recorded in the private Git directory. Reads only a ref, so it
    /// runs no Git configuration the job could have written.
    fn branch_head(&self) -> Result<String> {
        git_text(
            &self.common_git_dir,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{}^{{commit}}", self.branch),
            ],
        )
        .context("the job branch is missing")
    }

    /// The room branch head, after checking the room checkout is on the target branch and no
    /// Git operation is running there.
    fn target_head(&self) -> Result<String, LandError> {
        let project = &self.project;
        let output = git_command(project)
            .args(["symbolic-ref", "-q", "HEAD"])
            .output()
            .context("could not run git")?;
        match output.status.code() {
            Some(0) if output.stdout.trim_ascii_end() == self.target.as_bytes() => {}
            Some(0 | 1) => return Err(LandError::BranchSwitched),
            _ => {
                return Err(anyhow::anyhow!(
                    "git symbolic-ref failed: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                )
                .into());
            }
        }
        let git_dir = PathBuf::from(git_text(project, &["rev-parse", "--absolute-git-dir"])?);
        ensure_idle(&git_dir).map_err(|error| LandError::Busy(format!("{error:#}")))?;
        let index_lock = git_dir.join("index.lock");
        if index_lock
            .try_exists()
            .context("could not check the Git index lock")?
        {
            return Err(LandError::Busy(format!(
                "{} exists; remove it after checking that no Git command is running",
                index_lock.display()
            )));
        }
        ensure_visible_index(project).map_err(|error| LandError::Busy(format!("{error:#}")))?;
        Ok(git_text(
            project,
            &["rev-parse", "--verify", "HEAD^{commit}"],
        )?)
    }

    /// Refuses when a dirty or staged tracked path in the room checkout is among the paths
    /// `current..merged` changes, or an untracked or ignored file stands where the landing
    /// adds a path. Untracked files are otherwise the room's own business (notes,
    /// deliverables). Git still refuses on its own whatever this misses.
    fn ensure_landable(&self, current: &str, merged: &str) -> Result<(), LandError> {
        let project = &self.project;
        let diff = worktree_git(
            project,
            [
                "diff-tree",
                "-r",
                "-z",
                "--no-renames",
                "--name-status",
                current,
                merged,
            ],
        )?
        .stdout;
        let mut landed = BTreeSet::new();
        let mut added = Vec::new();
        let mut fields = diff
            .split(|byte| *byte == 0)
            .filter(|field| !field.is_empty());
        while let (Some(state), Some(path)) = (fields.next(), fields.next()) {
            landed.insert(path.to_vec());
            if state == b"A" {
                added.push(path.to_vec());
            }
        }
        let dirty = overlapping(&dirty_tracked(project)?, &landed);
        if !dirty.is_empty() {
            return Err(LandError::MainDirty(dirty));
        }
        let mut blocked = BTreeSet::new();
        for path in &added {
            for (end, _) in path.iter().enumerate().filter(|(_, byte)| **byte == b'/') {
                let parent = &path[..end];
                if !landed.contains(parent)
                    && entry(project, parent)?.is_some_and(|kind| !kind.is_dir())
                {
                    blocked.insert(parent.to_vec());
                }
            }
            let in_the_way = match entry(project, path)? {
                None => false,
                Some(kind) if kind.is_dir() => !worktree_git(
                    project,
                    [
                        OsStr::new("--literal-pathspecs"),
                        OsStr::new("ls-files"),
                        OsStr::new("-z"),
                        OsStr::new("--others"),
                        OsStr::new("--"),
                        &roomia_platform::fs::os_str_from_bytes(path),
                    ],
                )?
                .stdout
                .is_empty(),
                Some(_) => true,
            };
            if in_the_way {
                blocked.insert(path.clone());
            }
        }
        if !blocked.is_empty() {
            return Err(LandError::Untracked(
                blocked
                    .iter()
                    .map(|path| String::from_utf8_lossy(path).into_owned())
                    .collect(),
            ));
        }
        Ok(())
    }

    fn verify_objects(&self) -> Result<()> {
        let objects = self.common_git_dir.join("objects");
        ensure!(
            fs::symlink_metadata(&objects)?.is_dir(),
            "invalid job object directory"
        );
        let mut dirs = vec![objects.clone()];
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                let kind = entry.file_type()?;
                if kind.is_dir() {
                    dirs.push(entry.path());
                } else {
                    ensure!(
                        kind.is_file(),
                        "invalid job object entry: {}",
                        entry.path().display()
                    );
                }
            }
        }
        ensure!(
            fs::read(objects.join("info/alternates"))? == self.alternates,
            "the job changed its Git object alternates"
        );
        Ok(())
    }

    fn import_head(&self, head: &str) -> Result<()> {
        let output = git_command(&self.path)
            .args([
                "rev-list",
                "--objects",
                "--no-object-names",
                "--missing=error",
                head,
            ])
            .stdout(Stdio::null())
            .output()?;
        ensure!(
            output.status.success(),
            "job commit has incomplete Git objects: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        // Fetch only the checked tip without updating a project ref or FETCH_HEAD.
        worktree_git(
            &self.project,
            [
                OsStr::new("-c"),
                OsStr::new("fetch.fsckObjects=true"),
                OsStr::new("fetch"),
                OsStr::new("--no-tags"),
                OsStr::new("--no-recurse-submodules"),
                OsStr::new("--no-auto-maintenance"),
                OsStr::new("--no-write-fetch-head"),
                OsStr::new("--"),
                self.common_git_dir.as_os_str(),
                OsStr::new(head),
            ],
        )
        .context("could not import the job commit")?;
        Ok(())
    }

    fn commit_index(&self, message: &str) -> Result<()> {
        if !worktree_git(&self.path, ["diff", "--cached", "--name-only", "-z"])?
            .stdout
            .is_empty()
        {
            worktree_git(&self.path, ["commit", "-m", message])?;
        }
        Ok(())
    }

    /// Refuses when the checkout or the job branch no longer holds exactly `head`: what came later
    /// did not land, and the cleanup would delete it.
    fn ensure_still_at(&self, head: &str) -> Result<()> {
        for now in [
            git_text(&self.path, &["rev-parse", "HEAD"])?,
            self.branch_head()?,
        ] {
            ensure!(
                now == head,
                "its commit {now} is newer than the one that landed"
            );
        }
        Ok(())
    }

    fn remove(&self, head: &str, deliverables: &[PathBuf]) -> Result<()> {
        ensure!(
            roomia_platform::fs::canonicalize(&self.path)? == self.path,
            "the job checkout path was redirected"
        );
        self.verify_admin()?;
        ensure_checkout_root(&self.path)?;
        self.ensure_still_at(head)?;
        for file in deliverables {
            let source = self.path.join(file);
            ensure!(
                roomia_platform::fs::canonicalize(&source)? == source,
                "the deliverable path was redirected"
            );
            fs::remove_file(source)?;
        }
        self.drop_empty_outbox();
        // The second force flag allows Git to remove ignored fixtures with their own .git.
        // Keep unharvested vault notes. With -X, a negated exclude protects the path.
        let keep_outbox = format!("!/{OUTBOX}");
        let clean = worktree_git(
            &self.path,
            ["clean", "-ffdX", "-e", &keep_outbox, "--", "."],
        );
        ensure_no_nested_git(&self.path)?;
        clean.context("could not clean ignored files in the job worktree")?;
        ensure!(
            status(&self.path, true)?.is_empty(),
            "files remain in the job worktree"
        );
        // Deleting the ignored files can take a while.
        self.ensure_still_at(head)?;
        worktree_git(
            &self.common_git_dir,
            [
                OsStr::new("worktree"),
                OsStr::new("remove"),
                OsStr::new("--"),
                self.path.as_os_str(),
            ],
        )?;
        Ok(())
    }

    /// Removes the checkout's outbox when it is empty (the harvest left it so), so the
    /// ignored folder does not count as a file left in the worktree. A folder still holding
    /// notes stays, and keeps the worktree.
    fn drop_empty_outbox(&self) {
        let _ = fs::remove_dir(self.path.join(OUTBOX));
    }

    /// Removes the private Git directory, the record and the pin once the checkout is gone, unless
    /// the job branch got a commit after `head` just before that.
    fn remove_state(&self, head: &str) -> Result<()> {
        let now = self.branch_head()?;
        ensure!(
            now == head,
            "the job branch {} holds commit {now}, which is newer than the one that landed",
            self.branch
        );
        worktree_git(
            &self.project,
            ["update-ref", "-d", &self.base_ref, &self.base],
        )?;
        fs::remove_dir_all(&self.common_git_dir)?;
        match fs::remove_file(self.record_path()) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
        fs::remove_dir(
            self.common_git_dir
                .parent()
                .context("missing job state directory")?,
        )?;
        Ok(())
    }

    /// Classifies a worktree left in the state directory.
    fn leftover_state(&self) -> Result<LeftoverState> {
        let head = self.branch_head()?;
        let tip = git_text(
            &self.project,
            &["rev-parse", "--verify", "--quiet", &self.target],
        )
        .ok();
        let imported = git_command(&self.project)
            .args(["cat-file", "-e", &format!("{head}^{{commit}}")])
            .output()?
            .status
            .success();
        let on_target = match tip {
            Some(tip) if imported => is_ancestor(&self.project, &head, &tip)?,
            _ => false,
        };
        if !on_target {
            return Ok(LeftoverState::Unmerged);
        }
        // Roomia runs Git in the checkout here, so repeat the tamper checks first.
        self.verified_head()?;
        self.drop_empty_outbox();
        Ok(if status(&self.path, true)?.is_empty() {
            LeftoverState::Merged
        } else {
            LeftoverState::Unsaved
        })
    }
}

/// A job worktree, or only its starting-commit pin, still present for a room.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Leftover {
    pub id: String,
    /// The job's state directory (`<job_dir>`), which may no longer exist for a pin.
    pub path: PathBuf,
    /// The room still has a record for this job.
    pub job_record: bool,
    pub state: LeftoverState,
}

impl Leftover {
    /// Removes a clean, merged worktree if its job was accepted or has no job record.
    pub fn clean(&self, room: &Room) -> Result<bool> {
        if self.state != LeftoverState::Merged {
            return Ok(false);
        }
        let worktree = Worktree::load(room, &self.id)?;
        // Read first: a commit made after the check below is then newer than this one.
        let head = worktree.branch_head()?;
        if !jobs::Jobs::new(room).can_clean_worktree(&self.id)?
            || worktree.leftover_state()? != LeftoverState::Merged
        {
            return Ok(false);
        }
        if let Some(warning) = worktree.cleanup_with_deliverables(&head, &[]) {
            anyhow::bail!("{warning}");
        }
        Ok(true)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LeftoverState {
    /// The job branch is on the room branch and the checkout holds no other files, so
    /// `cleanup` can remove it.
    Merged,
    /// The job branch is on the room branch, but the checkout still has files that were
    /// never committed (or are ignored); `cleanup` refuses until they are saved or removed.
    Unsaved,
    /// The job branch has commits the room branch lacks.
    Unmerged,
    /// The worktree could not be reattached; the reason says why.
    Unreadable(String),
    /// Only `refs/roomia/worktrees/<key>` is left in the project.
    PinOnly,
}

/// Everything `roomia worktrees remove` deletes for one job: its state directory (checkout and
/// private repository) and the starting ref in the project. The paths come from the room and
/// the job id, never from files the job could write.
pub struct Removal {
    pub id: String,
    job_dir: Option<PathBuf>,
    pub checkout: Option<PathBuf>,
    pub private_git: Option<PathBuf>,
    pub base_ref: Option<String>,
    project: PathBuf,
    base: Option<String>,
    /// Allocated bytes of the state directory; a lower bound when `partial`.
    pub bytes: u64,
    pub partial: bool,
    /// Commits (`<short id> <subject>`) the room branch does not hold, or why that is unknown.
    pub unlanded: Result<Vec<String>, String>,
    /// Changed and untracked files in the checkout, when it could still be inspected.
    pub uncommitted: Option<usize>,
}

impl Removal {
    /// Looks up what is left of job `id`. Fails when the job is running, queued or merging, or
    /// when nothing is left.
    pub fn plan(room: &Room, id: &str) -> Result<Self> {
        ensure!(
            !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
            "invalid job id {id:?}"
        );
        ensure_not_queued(room, id)?;
        jobs::Jobs::new(room).while_idle(id, || Self::inspect(room, id))
    }

    fn inspect(room: &Room, id: &str) -> Result<Self> {
        let layout = Layout::new(room, id)?;
        let job_dir = match fs::symlink_metadata(layout.job_dir()) {
            Ok(meta) => {
                ensure!(
                    meta.is_dir(),
                    "{} is not a directory; remove it by hand",
                    layout.job_dir().display()
                );
                Some(layout.job_dir().to_owned())
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        let base = git_text(
            &layout.project,
            &["rev-parse", "--verify", "--quiet", &layout.base_ref],
        )
        .ok();
        ensure!(
            job_dir.is_some() || base.is_some(),
            "no retained checkout for job {id}"
        );
        let present = |path: &Path| fs::symlink_metadata(path).is_ok().then(|| path.to_owned());
        let checkout = present(&layout.path);
        let private_git = present(&layout.common_git_dir);
        let (bytes, complete) = job_dir
            .as_deref()
            .map_or((0, true), |dir| disk_use(dir, BUILD_SCAN_LIMIT));
        let unlanded = match &private_git {
            Some(_) => {
                unlanded_commits(&layout, id, base.as_deref()).map_err(|error| format!("{error:#}"))
            }
            None => Ok(Vec::new()),
        };
        // Git runs in the checkout only when it passes the same tamper checks as a merge.
        let uncommitted = checkout.as_ref().and_then(|path| {
            Worktree::load(room, id).ok()?.verify_admin().ok()?;
            let output = status(path, false).ok()?;
            let entries = output.split(|byte| *byte == 0);
            Some(entries.filter(|field| field.get(2) == Some(&b' ')).count())
        });
        Ok(Self {
            id: id.into(),
            job_dir,
            checkout,
            private_git,
            base_ref: base.is_some().then_some(layout.base_ref),
            project: layout.project,
            base,
            bytes,
            partial: !complete,
            unlanded,
            uncommitted,
        })
    }

    /// Deletes what [`Removal::plan`] listed, after checking again that the job is idle. The
    /// ref goes last, so a failure leaves something `roomia worktrees` still lists.
    pub fn remove(&self, room: &Room) -> Result<()> {
        ensure_not_queued(room, &self.id)?;
        jobs::Jobs::new(room).while_idle(&self.id, || {
            if let Some(dir) = &self.job_dir {
                fs::remove_dir_all(dir)
                    .with_context(|| format!("could not delete {}", dir.display()))?;
            }
            if let (Some(base_ref), Some(base)) = (&self.base_ref, &self.base) {
                worktree_git(&self.project, ["update-ref", "-d", base_ref, base])?;
            }
            Ok(())
        })
    }
}

fn ensure_not_queued(room: &Room, id: &str) -> Result<()> {
    let queue = crate::merge_queue::snapshot(room)?;
    ensure!(
        !queue
            .entries
            .iter()
            .any(|entry| entry.id == id && entry.room == room.path()),
        "job {id} is queued in the merge queue; wait for the merge or cancel the job first"
    );
    Ok(())
}

/// The commits in the job's private repository that the room branch does not hold.
fn unlanded_commits(layout: &Layout, id: &str, base: Option<&str>) -> Result<Vec<String>> {
    let target = sealed_target(layout).unwrap_or_else(|| "HEAD".into());
    let target = git_text(&layout.project, &["rev-parse", "--verify", &target])
        .or_else(|_| git_text(&layout.project, &["rev-parse", "--verify", "HEAD"]))?;
    let refs = |dir: &Path| -> Result<BTreeMap<String, String>> {
        let format = "--format=%(refname) %(objectname)";
        let text = git_text(dir, &["for-each-ref", format, "refs/heads", "refs/stash"])?;
        Ok(text
            .lines()
            .filter_map(|line| line.split_once(' '))
            .map(|(name, oid)| (name.to_owned(), oid.to_owned()))
            .collect())
    };
    let dir = &layout.common_git_dir;
    let project = refs(&layout.project)?;
    let own = format!("refs/heads/{}", layout.branch);
    let mut tips = BTreeSet::new();
    for (name, oid) in refs(dir)? {
        // The private repository mirrors the project's branches; those are not job work.
        let mirrored = name != own
            && name != format!("refs/heads/{}", saved_branch(id))
            && match project.get(&name) {
                Some(there) => *there == oid || is_ancestor(dir, &oid, there)?,
                None => false,
            };
        if !mirrored {
            tips.insert(oid);
        }
    }
    // A detached HEAD in the checkout is on no branch.
    if let Ok(head) = git_text(dir, &["rev-parse", "--verify", "worktrees/checkout/HEAD"]) {
        tips.insert(head);
    }
    if let Some(base) = base {
        let mut missing = BTreeSet::new();
        for tip in tips {
            // A cherry-picked or squashed result counts as landed.
            if holds_job_work(dir, base, &tip, &target)?.is_none() {
                missing.insert(tip);
            }
        }
        tips = missing;
    }
    if tips.is_empty() {
        return Ok(Vec::new());
    }
    let mut args = vec!["log", "--no-show-signature", "--format=%h %s"];
    args.extend(tips.iter().map(String::as_str));
    args.push("--not");
    args.push(&target);
    args.extend(base);
    args.push("--");
    Ok(git_text(dir, &args)?.lines().map(str::to_owned).collect())
}

/// The room branch the job was queued for, from its worktree record, when readable.
fn sealed_target(layout: &Layout) -> Option<String> {
    let path = layout.job_dir().join(RECORD);
    if !fs::symlink_metadata(&path).ok()?.is_file() {
        return None;
    }
    let record: Record<MergeSource> = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    Some(record.worktree.target)
}

/// A retained checkout for the CLI tests, made the way a job's is.
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub fn retain_test_checkout(room: &Room, id: &str) -> Result<PathBuf> {
    Ok(Worktree::create_from(room, id, None)?.path)
}

/// Job worktrees and pins this room left behind (after a crash, a blocked merge, or a
/// failed cleanup). The integration checkout is not listed.
pub fn list_leftovers(room: &Room) -> Result<Vec<Leftover>> {
    let project = crate::room_locator::checkout_project(room)?;
    let directory = state::directory("worktrees")?;
    state::external(&directory, room)?;
    let prefix = format!(
        "{}-",
        crate::registry::storage_key(&crate::registry::directory()?, room)?
    );
    let job_record = |id: &str| {
        room.path()
            .join("jobs")
            .join(format!("{id}.json"))
            .is_file()
    };
    let mut found = BTreeMap::new();
    for entry in fs::read_dir(&directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(id) = name.to_str().and_then(|name| name.strip_prefix(&prefix)) else {
            continue;
        };
        let state = match Worktree::load(room, id) {
            Ok(worktree) => worktree
                .leftover_state()
                .unwrap_or_else(|error| LeftoverState::Unreadable(format!("{error:#}"))),
            Err(error) => LeftoverState::Unreadable(format!("{error:#}")),
        };
        found.insert(
            id.to_owned(),
            Leftover {
                id: id.into(),
                path: entry.path(),
                job_record: job_record(id),
                state,
            },
        );
    }
    let namespace = "refs/roomia/worktrees/";
    if let Ok(output) = worktree_git(&project, ["for-each-ref", "--format=%(refname)", namespace]) {
        for name in String::from_utf8_lossy(&output.stdout).lines() {
            let Some(id) = name
                .strip_prefix(namespace)
                .and_then(|key| key.strip_prefix(&prefix))
            else {
                continue;
            };
            if !found.contains_key(id) {
                found.insert(
                    id.to_owned(),
                    Leftover {
                        id: id.into(),
                        path: directory.join(format!("{prefix}{id}")),
                        job_record: job_record(id),
                        state: LeftoverState::PinOnly,
                    },
                );
            }
        }
    }
    Ok(found.into_values().collect())
}

/// The folders of this room's kept job checkouts in roomia's state folder, for the app's Delete
/// room. Only real folders named for this room are listed; nothing is reattached, and nothing
/// under the room or the project (such as its pins) is listed.
pub fn job_checkout_dirs(room: &Room) -> Result<Vec<PathBuf>> {
    let directory = state::directory("worktrees")?;
    state::external(&directory, room)?;
    let prefix = format!(
        "{}-",
        crate::registry::storage_key(&crate::registry::directory()?, room)?
    );
    let mut found = Vec::new();
    for entry in fs::read_dir(&directory)? {
        let entry = entry?;
        let ours = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(&prefix));
        if ours && entry.file_type()?.is_dir() {
            found.push(entry.path());
        }
    }
    found.sort();
    Ok(found)
}

/// The working folders of this room's jobs and merge gate, for identifying their processes.
pub fn process_worktree_dirs(room: &Room) -> Result<Vec<PathBuf>> {
    let mut found = job_checkout_dirs(room)?
        .into_iter()
        .map(|directory| directory.join("checkout"))
        .collect::<Vec<_>>();
    let directory = state::directory("worktrees")?;
    let key = storage_key(room, &roomia_platform::fs::canonicalize(room.workspace())?)?;
    let integration = integration_root(&directory, &key).join("checkout");
    if integration.is_dir() {
        found.push(integration);
    }
    found.sort();
    Ok(found)
}

/// Build output directories at the workspace root that a job checkout does not get. A job
/// that builds in its checkout fills its own copy from cold.
const BUILD_DIRS: [&str; 6] = ["target", "node_modules", ".venv", "venv", "build", "dist"];
/// Entries walked per build directory before its size counts as a lower bound.
const BUILD_SCAN_LIMIT: usize = 500_000;
/// Room file that records the first-checkout notice, so it is shown once per room.
const CHECKOUT_NOTICE: &str = ".worktree-notice";

/// Disk use of one job checkout, estimated from the workspace as it is now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CheckoutEstimate {
    /// Tracked files at HEAD, which every job checkout writes out again.
    pub files: u64,
    /// Their size in bytes. Git objects are shared with the project, so they add nothing.
    pub bytes: u64,
    /// Ignored build directories in the workspace and their disk use in bytes.
    pub build: Vec<(String, u64)>,
    /// A build directory exceeded the scan limit, so its size is a lower bound.
    pub partial: bool,
}

impl CheckoutEstimate {
    pub fn build_bytes(&self) -> u64 {
        self.build.iter().map(|(_, bytes)| bytes).sum()
    }

    /// One line for `roomia worktrees`.
    pub fn summary(&self) -> String {
        let mut line = format!(
            "Each job checkout: about {} in {} tracked files",
            human_bytes(self.bytes),
            self.files
        );
        if !self.build.is_empty() {
            line.push_str(&format!(
                ", plus up to {}{} of build output ({}) if the job builds",
                if self.partial { "at least " } else { "" },
                human_bytes(self.build_bytes()),
                self.build_names()
            ));
        }
        line + "."
    }

    /// Shown before a room's first job checkout.
    pub fn notice(&self) -> String {
        let mut text = format!(
            "Writing jobs get their own Git checkout under ~/.local/state/roomia/worktrees \
             ([workspace] worktrees = true). Each checkout writes out {} tracked files, about {}; \
             Git objects are shared with the project.",
            self.files,
            human_bytes(self.bytes)
        );
        if self.build.is_empty() {
            text.push_str(" Build output is not shared, so a job that builds starts cold.");
        } else {
            text.push_str(&format!(
                " Build output is not shared: {} in the project uses {}{} now, and a job that \
                 builds can add about that much until its checkout is removed. The merge \
                 queue's integration checkout keeps one more build.",
                self.build_names(),
                if self.partial { "at least " } else { "" },
                human_bytes(self.build_bytes())
            ));
        }
        text.push_str(
            " Set worktrees = false under [workspace] in room.toml to share the project \
             checkout under workspace locks instead.",
        );
        text
    }

    fn build_names(&self) -> String {
        let names: Vec<_> = self
            .build
            .iter()
            .map(|(name, _)| format!("{name}/"))
            .collect();
        names.join(", ")
    }
}

pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Estimates one job checkout of the room's workspace: the tracked files at HEAD and the
/// ignored build directories at its root.
pub fn checkout_estimate(room: &Room) -> Result<CheckoutEstimate> {
    let project = roomia_platform::fs::canonicalize(room.workspace())?;
    ensure_checkout_root(&project)?;
    let tree = worktree_git(
        &project,
        ["ls-tree", "-r", "-l", "-z", "--full-tree", "HEAD"],
    )?;
    let mut estimate = CheckoutEstimate::default();
    for entry in tree.stdout.split(|byte| *byte == 0) {
        let Some(tab) = entry.iter().position(|byte| *byte == b'\t') else {
            continue;
        };
        // "<mode> <type> <object> <size>"; submodules have "-" as their size.
        let fields = String::from_utf8_lossy(&entry[..tab]);
        if let Some(size) = fields
            .split_whitespace()
            .nth(3)
            .and_then(|size| size.parse::<u64>().ok())
        {
            estimate.files += 1;
            estimate.bytes += size;
        }
    }
    for name in BUILD_DIRS {
        let path = project.join(name);
        if !fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir()) {
            continue;
        }
        // `check-ignore` exits 1 when the path is not ignored, so it is part of the checkout.
        let ignored = git_command(&project)
            .args(["check-ignore", "--quiet", "--", name])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if !ignored {
            continue;
        }
        let (bytes, complete) = disk_use(&path, BUILD_SCAN_LIMIT);
        estimate.partial |= !complete;
        estimate.build.push((name.to_owned(), bytes));
    }
    Ok(estimate)
}

/// Allocated bytes under `root`, counting hard links once and never following symlinks.
/// Stops after `limit` entries and then reports `false`.
fn disk_use(root: &Path, limit: usize) -> (u64, bool) {
    use roomia_platform::fs::{allocated_bytes, file_key, link_count};

    let mut total = 0;
    let mut seen = std::collections::HashSet::new();
    let mut pending = vec![root.to_owned()];
    let mut visited = 0;
    while let Some(path) = pending.pop() {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        visited += 1;
        if visited > limit {
            return (total, false);
        }
        if link_count(&meta) > 1 && !meta.is_dir() && !seen.insert(file_key(&meta)) {
            continue;
        }
        total += allocated_bytes(&meta);
        if meta.is_dir()
            && let Ok(entries) = fs::read_dir(&path)
        {
            pending.extend(entries.filter_map(|entry| Some(entry.ok()?.path())));
        }
    }
    (total, true)
}

/// The disk estimate to show before the room's first job checkout, once per room. Returns
/// `None` after it was shown, or when the workspace is not a Git checkout with a commit (the
/// call then falls back to the shared checkout and says so).
pub fn first_checkout_notice(room: &Room) -> Result<Option<String>> {
    let marker = room.path().join(CHECKOUT_NOTICE);
    if marker.try_exists()? {
        return Ok(None);
    }
    let Ok(estimate) = checkout_estimate(room) else {
        return Ok(None);
    };
    let notice = estimate.notice();
    atomic_write(&marker, notice.as_bytes())?;
    Ok(Some(notice))
}

/// Free space on the worktrees volume below which a call warns before a job starts (#232).
pub const LOW_DISK_BYTES: u64 = 10 * 1024 * 1024 * 1024;

/// `free` when it is low enough to warn about: known and below [`LOW_DISK_BYTES`].
pub fn low_disk(free: Option<u64>) -> Option<u64> {
    free.filter(|free| *free < LOW_DISK_BYTES)
}

/// Whether `ROOMIA_MIN_FREE_DISK=0` turned the low-space warnings off (the CLI test fixtures
/// run on a small tmpfs).
pub fn disk_warning_off() -> bool {
    std::env::var("ROOMIA_MIN_FREE_DISK").is_ok_and(|value| value.trim() == "0")
}

/// The warning for `free` bytes available on the worktrees volume: `None` when unknown or at
/// least [`LOW_DISK_BYTES`].
fn low_disk_warning(free: Option<u64>) -> Option<String> {
    let free = low_disk(free)?;
    Some(format!(
        "free space on the worktrees disk is {}; stopped jobs keep build folders (roomia worktrees --clean frees them)",
        human_bytes(free)
    ))
}

/// A warning when the worktrees volume is low on space; `None` when it is fine or unknown.
/// [`disk_warning_off`] turns it off.
pub fn disk_warning() -> Option<String> {
    if disk_warning_off() {
        return None;
    }
    // Creates nothing: a call that ends up on the shared checkout leaves no worktrees folder.
    // The volume is the one of the nearest folder that exists.
    let worktrees = state::base_path().ok()?.join("worktrees");
    let existing = worktrees.ancestors().find(|path| path.is_dir())?;
    low_disk_warning(roomia_platform::fs::available_space(existing))
}

/// A detached checkout per workspace, reused across merges, where candidates are tested
/// outside the user's folder. Its Git directory sits next to the checkout rather than in it,
/// so code run in the checkout cannot plant Git configuration that Roomia would later run.
/// Holds a lock for its lifetime, so one process uses it at a time.
pub(crate) struct IntegrationCheckout {
    path: PathBuf,
    git_dir: PathBuf,
    alternates: Vec<u8>,
    _lock: UnlockOnDrop,
}

/// Opens (creating on first use) the integration checkout of the room's workspace. It
/// lives at `<state>/worktrees/<workspace key>.integration`; the dot keeps it apart from
/// job keys, whose ids cannot contain one.
pub(crate) fn integration_checkout(room: &Room) -> Result<IntegrationCheckout> {
    let project = roomia_platform::fs::canonicalize(room.workspace())?;
    let key = storage_key(room, &project)?;
    ensure_checkout_root(&project)?;
    let (_, shared_objects) = shared_git(&project)?;
    let directory = state::directory("worktrees")?;
    state::external(&directory, room)?;
    let root = integration_root(&directory, &key);
    fs::create_dir_all(&root)?;
    let lock = open_lock(&root.join("lock"))?;
    acquire(&lock, Access::Exclusive)?;
    let lock = UnlockOnDrop(lock);
    let git_dir = root.join("git");
    let path = root.join("checkout");
    ensure!(
        shared_objects.to_str().is_some() && path.to_str().is_some(),
        "integration checkout paths must be UTF-8"
    );
    if !fs::symlink_metadata(git_dir.join("HEAD")).is_ok_and(|meta| meta.is_file()) {
        // First use, or an earlier creation was interrupted.
        match fs::remove_dir_all(&git_dir) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
        worktree_git(
            &root,
            [
                OsStr::new("init"),
                OsStr::new("--quiet"),
                OsStr::new("--bare"),
                OsStr::new("--"),
                git_dir.as_os_str(),
            ],
        )?;
        let config = git_dir.join("config");
        worktree_git(
            &git_dir,
            [
                OsStr::new("config"),
                OsStr::new("--file"),
                config.as_os_str(),
                OsStr::new("core.bare"),
                OsStr::new("false"),
            ],
        )?;
    }
    // Read every commit from the project's objects; the private repository keeps no refs.
    let alternates = integration_alternates(&shared_objects)?;
    atomic_write(&git_dir.join("objects/info/alternates"), &alternates)?;
    fs::create_dir_all(&path)?;
    Ok(IntegrationCheckout {
        path,
        git_dir,
        alternates,
        _lock: lock,
    })
}

fn integration_root(directory: &Path, key: &str) -> PathBuf {
    directory.join(format!("{key}.integration"))
}

fn integration_alternates(objects: &Path) -> Result<Vec<u8>> {
    let text = objects.to_str().context("Git object path must be UTF-8")?;
    ensure!(!text.contains('\n'), "Git object path contains a newline");
    Ok(format!("{text}\n").into_bytes())
}

#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
pub(crate) fn prepare_integration_rename(
    base: &Path,
    location: &crate::room_locator::RoomLocation,
) -> Result<Option<crate::room_locator::journal::FileEdit>> {
    use crate::room_locator::journal::FileEdit;

    let Some(path) = integration_dependency(base, &location.workspace_key)? else {
        return Ok(None);
    };
    let (_, objects) = shared_git(&location.recorded_workspace)?;
    let before = FileEdit::read(&path)?;
    ensure!(
        before == integration_alternates(&objects)?,
        "the integration checkout's object alternates changed at {}",
        path.display()
    );
    let after = integration_alternates(&location.remap_path(&objects))?;
    if after == before {
        return Ok(None);
    }
    Ok(Some(FileEdit::new(location, &path, &before, after)?))
}

#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
pub(crate) fn verify_integration_rename(
    base: &Path,
    location: &crate::room_locator::RoomLocation,
) -> Result<()> {
    use crate::room_locator::journal::FileEdit;

    let Some(path) = integration_dependency(base, &location.workspace_key)? else {
        return Ok(());
    };
    let (_, objects) = shared_git(&location.workspace)?;
    ensure!(
        FileEdit::read(&path)? == integration_alternates(&objects)?,
        "the integration checkout's object alternates need repair at {}",
        path.display()
    );
    Ok(())
}

#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
fn integration_dependency(base: &Path, key: &str) -> Result<Option<PathBuf>> {
    let directory = base.join("worktrees");
    let path = integration_root(&directory, key).join("git/objects/info/alternates");
    match fs::symlink_metadata(&path) {
        Ok(_) => Ok(Some(
            roomia_platform::fs::canonicalize(&directory)?.join(path.strip_prefix(&directory)?),
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

impl IntegrationCheckout {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Moves the checkout to `sha` (detached): tracked files are reset, untracked files that
    /// are not ignored are removed, and ignored files such as build directories stay.
    pub(crate) fn checkout(&self, sha: &str) -> Result<()> {
        ensure!(is_commit_id(sha), "invalid commit id {sha}");
        ensure!(
            fs::read(self.git_dir.join("objects/info/alternates"))? == self.alternates,
            "the integration checkout's object alternates changed"
        );
        self.git(&["checkout", "--quiet", "--detach", "--force", sha])?;
        // Twice -f also removes nested Git repositories; ignored files stay without -x.
        self.git(&["clean", "-f", "-f", "-d", "--quiet"])?;
        ensure!(
            self.git(&["rev-parse", "HEAD"])?.stdout.trim_ascii() == sha.as_bytes(),
            "the integration checkout did not reach {sha}"
        );
        Ok(())
    }

    /// Frees build output over `cap` bytes ([`build_cache::prune_integration`]) and returns
    /// the lines for the merge log. This value holds the checkout's lock, so no gate builds here.
    pub(crate) fn prune_build(&self, cap: u64) -> Vec<String> {
        let trash = self.path.with_file_name("build-trash");
        build_cache::prune_integration(&self.path, &trash, cap, |folder| {
            let folder = folder.to_str().context("build folder path is not UTF-8")?;
            let files = self.git(&["--literal-pathspecs", "ls-files", "-z", "--", folder])?;
            Ok(!files.stdout.is_empty())
        })
    }

    fn git(&self, args: &[&str]) -> Result<process::Output> {
        let mut cmd = git_command(&self.path);
        cmd.arg(format!("--git-dir={}", self.git_dir.display()))
            .arg(format!("--work-tree={}", self.path.display()))
            .args(args);
        let output = cmd.output().context("could not run git")?;
        ensure!(
            output.status.success(),
            "git {} failed in the integration checkout: {}",
            args.first().unwrap_or(&""),
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(output)
    }
}

/// Tracked paths with uncommitted or staged changes, from Git's own status.
/// Tracked files with uncommitted changes in the room checkout, the same reading a job's merge
/// makes before it lands (`Worktree::main_dirty_paths`). Used by the call preflight (comms C12).
pub fn room_checkout_dirty(room: &Room) -> Result<Vec<String>> {
    Ok(dirty_tracked(&room.workspace())?
        .iter()
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect())
}

fn dirty_tracked(project: &Path) -> Result<BTreeSet<Vec<u8>>> {
    let output = worktree_git(
        project,
        [
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=no",
            "--ignore-submodules=dirty",
            "--no-renames",
        ],
    )?;
    Ok(output
        .stdout
        .split(|byte| *byte == 0)
        .filter_map(|entry| entry.get(3..))
        .filter(|path| !path.is_empty())
        .map(<[u8]>::to_vec)
        .collect())
}

/// Paths in `paths` equal to, inside, or containing a path in `landed`.
fn overlapping(paths: &BTreeSet<Vec<u8>>, landed: &BTreeSet<Vec<u8>>) -> Vec<String> {
    paths
        .iter()
        .filter(|path| {
            let mut inside = path.to_vec();
            inside.push(b'/');
            landed.contains(*path)
                || path
                    .iter()
                    .enumerate()
                    .any(|(end, byte)| *byte == b'/' && landed.contains(&path[..end]))
                || landed
                    .range(inside.clone()..)
                    .next()
                    .is_some_and(|next| next.starts_with(&inside))
        })
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect()
}

fn entry(root: &Path, path: &[u8]) -> Result<Option<fs::FileType>> {
    match fs::symlink_metadata(root.join(roomia_platform::fs::path_from_bytes(path))) {
        Ok(meta) => Ok(Some(meta.file_type())),
        // A path below a regular file cannot exist; its parent is reported instead.
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

/// How long [`Worktree::save_stop`] waits for a build still holding its lock in `target/`.
const BUILD_WAIT: Duration = Duration::from_secs(10);
/// The room folder for saved patches; it holds a `.gitignore` of `*`, so Git never sees it.
pub(crate) const SAVED_DIR: &str = "saved";

/// What the build in the checkout was doing when the job stopped, as far as roomia knows.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Build {
    #[default]
    Unknown,
    Passed,
    Failed,
    /// A build still held its lock after the wait: its output may be half written.
    Interrupted,
}

impl Build {
    pub fn name(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
        }
    }
}

/// The `work` record of a job stopped at a limit (C13): where its work was saved and the facts
/// the leader needs. Git fields come from [`Worktree::save_stop`]; the adapter adds the rest.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct SavedWork {
    /// `roomia/job/<id>` in the project; none when nothing was committed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// The room commit the job started from.
    pub base: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch: Option<PathBuf>,
    /// The job checkout, kept.
    pub worktree: PathBuf,
    #[serde(default)]
    pub files: Vec<String>,
    /// `+added -removed` over `files`.
    #[serde(default)]
    pub diff_stat: String,
    /// Nested folders with their own `.git`, never added.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nested_git: Vec<String>,
    #[serde(default)]
    pub build: Build,
    /// `path:line kind` for every secret or personal-data hit that kept the save from
    /// committing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_by_scan: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_progress: Option<String>,
    #[serde(default)]
    pub tokens: u64,
    #[serde(default)]
    pub seconds: f64,
    /// The jobs this one continues through `from_saved`, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chain: Vec<String>,
    #[serde(default)]
    pub depth: usize,
}

/// Where a `from_saved` job starts: the saved commit of job `job` and that job's base.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct SavedStart {
    pub job: String,
    pub commit: String,
    pub base: String,
    /// The pending jobs whose work `base` holds, which the new job must wait for too.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parents: Vec<Parent>,
}

/// The branch a stopped job's work is saved on.
pub(crate) fn saved_branch(id: &str) -> String {
    format!("roomia/job/{id}")
}

/// `<room>/saved/<id>.patch`, creating the folder and its ignore file.
fn saved_patch_path(room: &Room, id: &str) -> Result<PathBuf> {
    let dir = room.path().join(SAVED_DIR);
    fs::create_dir_all(&dir)?;
    let ignore = dir.join(".gitignore");
    if !ignore.exists() {
        atomic_write(&ignore, b"*\n")?;
    }
    Ok(dir.join(format!("{id}.patch")))
}

/// Whether the project branch `roomia/job/<id>` exists and points at `commit`.
pub(crate) fn saved_branch_at(room: &Room, id: &str, commit: &str) -> bool {
    let Ok(project) = crate::room_locator::checkout_project(room) else {
        return false;
    };
    git_text(
        &project,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{}", saved_branch(id)),
        ],
    )
    .is_ok_and(|head| head == commit)
}

/// The manual Git steps to recover a kept job checkout (`roomia job ID --recover`).
pub fn recovery_for(room: &Room, id: &str) -> Result<String> {
    Ok(Worktree::load(room, id)?.recovery())
}

/// Waits up to `wait` while a build holds a Cargo lock in the checkout's `target/`.
fn wait_for_build(checkout: &Path, wait: Duration) -> Build {
    let locks: Vec<PathBuf> = fs::read_dir(checkout.join("target"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path().join(".cargo-lock"))
        .filter(|path| path.is_file())
        .collect();
    let held = |path: &PathBuf| {
        File::open(path)
            .is_ok_and(|file| matches!(file.try_lock_file(), Err(TryLockError::WouldBlock)))
    };
    let deadline = std::time::Instant::now() + wait;
    loop {
        if !locks.iter().any(held) {
            return Build::Unknown;
        }
        if std::time::Instant::now() >= deadline {
            return Build::Interrupted;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// Build output a save never commits: the top-level `target/` and the `target/` of any crate.
fn build_output(checkout: &Path, path: &Path) -> bool {
    let mut prefix = PathBuf::new();
    for component in path.components() {
        if component.as_os_str() == "target"
            && (prefix.as_os_str().is_empty()
                || checkout.join(&prefix).join("Cargo.toml").is_file())
        {
            return true;
        }
        prefix.push(component);
    }
    false
}

fn diff_stat(files: &[ChangedFile]) -> String {
    let added: u64 = files.iter().filter_map(|file| file.added).sum();
    let removed: u64 = files.iter().filter_map(|file| file.removed).sum();
    format!("+{added} -{removed}")
}

/// Secret and personal-data hits in the added lines of a unified diff, as `path:line kind`.
/// Personal data is an email address or a home folder path outside `allowed`.
fn scan_saved_diff(diff: &str, allowed: &[PathBuf]) -> Vec<String> {
    let mut hits = Vec::new();
    let mut file = String::new();
    let mut line = 0usize;
    for text in diff.lines() {
        if let Some(path) = text.strip_prefix("+++ ") {
            file = path.strip_prefix("b/").unwrap_or(path).to_owned();
            continue;
        }
        if let Some(range) = text.strip_prefix("@@ ") {
            line = range
                .split_whitespace()
                .find_map(|part| part.strip_prefix('+'))
                .and_then(|start| start.split(',').next()?.parse().ok())
                .unwrap_or(1);
            continue;
        }
        let Some(added) = text.strip_prefix('+') else {
            continue;
        };
        let mut kinds: Vec<&str> = crate::vault::coverage::scan_secrets(added)
            .into_iter()
            .map(|finding| finding.kind.name())
            .collect();
        if has_email(added) {
            kinds.push("email");
        }
        if has_foreign_home_path(added, allowed) {
            kinds.push("home-path");
        }
        for kind in kinds {
            hits.push(format!("{file}:{line} {kind}"));
        }
        line += 1;
    }
    hits
}

/// An address such as `name@host.tld`. Placeholder domains (`example.com`, `localhost`) and
/// no-reply addresses are not personal data.
fn has_email(line: &str) -> bool {
    let word = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '%' | '+' | '-');
    line.match_indices('@').any(|(at, _)| {
        let local: String = line[..at]
            .chars()
            .rev()
            .take_while(|c| word(*c))
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        let domain: String = line[at + 1..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
            .collect();
        let domain = domain.trim_end_matches('.').to_ascii_lowercase();
        let tld = domain.rsplit('.').next().unwrap_or_default();
        !local.is_empty()
            && domain.contains('.')
            && tld.len() >= 2
            && tld.chars().all(|c| c.is_ascii_alphabetic())
            && !local.to_ascii_lowercase().starts_with("noreply")
            && !["example.com", "example.org", "example.net"]
                .iter()
                .any(|placeholder| {
                    domain == *placeholder || domain.ends_with(&format!(".{placeholder}"))
                })
    })
}

/// A `/home/<user>/` or `/Users/<user>/` path that is not inside one of `allowed`.
fn has_foreign_home_path(line: &str, allowed: &[PathBuf]) -> bool {
    ["/home/", "/Users/"].iter().any(|root| {
        line.match_indices(root).any(|(at, _)| {
            let path: String = line[at..]
                .chars()
                .take_while(|c| !c.is_whitespace() && !matches!(c, '"' | '\'' | '`' | ')' | ','))
                .collect();
            let user = path[root.len()..].split('/').next().unwrap_or_default();
            !user.is_empty()
                && !allowed
                    .iter()
                    .any(|inside| Path::new(&path).starts_with(inside))
        })
    })
}

pub(crate) fn is_commit_id(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|byte| byte.is_ascii_hexdigit())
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

fn ensure_untracked_room(room: &Room, project: &Path, base: &str) -> Result<()> {
    if let Ok(relative) = room.path().strip_prefix(project)
        && !relative.as_os_str().is_empty()
    {
        ensure!(
            worktree_git(
                project,
                [
                    OsStr::new("--literal-pathspecs"),
                    OsStr::new("ls-tree"),
                    OsStr::new(base),
                    OsStr::new("--"),
                    relative.as_os_str(),
                ],
            )?
            .stdout
            .is_empty(),
            "worktree mode requires the room directory {} to be outside the tracked project files",
            room.path().display()
        );
    }
    Ok(())
}

fn ensure_no_nested_git(root: &Path) -> Result<()> {
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            if entry.file_name().eq_ignore_ascii_case(".git") {
                ensure!(
                    dir == root,
                    "nested Git metadata remains at {}",
                    entry.path().display()
                );
            } else if entry.file_type()?.is_dir() {
                dirs.push(entry.path());
            }
        }
    }
    Ok(())
}

fn ensure_idle(git_dir: &Path) -> Result<()> {
    for name in [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "rebase-apply",
        "rebase-merge",
        "sequencer",
    ] {
        ensure!(
            !git_dir.join(name).try_exists()?,
            "a Git operation is in progress in {}",
            git_dir.display()
        );
    }
    Ok(())
}

fn status(path: &Path, ignored: bool) -> Result<Vec<u8>> {
    // `.gitmodules` can name a submodule's own `ignore`; only the command line wins over it.
    let mut args = vec![
        "status",
        "--porcelain=v1",
        "-z",
        "--untracked-files=all",
        "--ignore-submodules=dirty",
    ];
    if ignored {
        args.push("--ignored=matching");
    }
    Ok(worktree_git(path, args)?.stdout)
}

fn ensure_visible_index(path: &Path) -> Result<()> {
    let output = worktree_git(path, ["ls-files", "-v", "-z"])?;
    ensure!(
        !output.stdout.split(|byte| *byte == 0).any(|entry| {
            entry
                .first()
                .is_some_and(|tag| *tag == b'S' || tag.is_ascii_lowercase())
        }),
        "Git index hides paths marked skip-worktree or assume-unchanged in {}",
        path.display()
    );
    Ok(())
}

/// Writes an unreferenced merge commit of `ours` (first parent) and `theirs` in the project,
/// without modifying any checkout or introducing conflict files. The inner error names the
/// paths Git could not merge.
fn merge_commit(
    project: &Path,
    ours: &str,
    theirs: &str,
    message: &str,
) -> Result<Result<String, Vec<String>>> {
    let tree = match merged_tree(project, &[], ours, theirs)? {
        Ok(tree) => tree,
        Err(paths) => return Ok(Err(paths)),
    };
    let merged = git_text(
        project,
        &[
            "commit-tree",
            &tree,
            "-p",
            ours,
            "-p",
            theirs,
            "-m",
            message,
        ],
    )?;
    Ok(Ok(merged))
}

/// Builds the one merge commit that lands the sealed `members` on the room commit `parent` (#350),
/// without touching any checkout. Its first parent is `parent`; its second is a line on which the
/// jobs were merged one after the other, each with the merge commit it gets when it lands alone,
/// so the history still says which job made which change. `None` when one of them does not merge
/// cleanly, or adds nothing.
pub(crate) fn batch_candidate(
    parent: &str,
    members: &[(&Worktree, &str)],
) -> Result<Option<String>> {
    let mut line: Option<String> = None;
    for (worktree, head) in members {
        // On the room commit itself first: a job that waits for others or conflicts there would
        // not land alone either.
        let alone = match worktree.candidate_for(parent, Some(head))? {
            Candidate::FastForward(commit) | Candidate::Merge(commit) => commit,
            Candidate::UpToDate | Candidate::Conflict(_) => return Ok(None),
        };
        let Some(tip) = line else {
            line = Some(alone);
            continue;
        };
        let project = &worktree.project;
        if holds_job_work(project, &worktree.base, head, &tip)?.is_some() {
            return Ok(None);
        }
        match merge_commit(project, &tip, head, &merge_subject(&worktree.id))? {
            Ok(commit) => line = Some(commit),
            Err(_) => return Ok(None),
        }
    }
    let (Some(tip), Some((first, _))) = (line, members.first()) else {
        return Ok(None);
    };
    let ids: Vec<&str> = members.iter().map(|(worktree, _)| worktree.id()).collect();
    git_text(
        &first.project,
        &[
            "commit-tree",
            &format!("{tip}^{{tree}}"),
            "-p",
            parent,
            "-p",
            &tip,
            "-m",
            &batch_subject(&ids),
        ],
    )
    .map(Some)
}

/// The tree of the room commit `onto` with the change between `base` and `head` applied to it,
/// written in the Git directory `dir`. Each path is matched by its name alone, so a change never
/// moves to another file. The inner error names the paths where it does not apply.
fn replayed_tree(
    dir: &Path,
    base: &str,
    head: &str,
    onto: &str,
) -> Result<Result<String, Vec<String>>> {
    // Commits of these three trees with `base` as the only merge base: `merge-tree --merge-base`
    // needs a newer Git than the rest of roomia.
    let tree = |commit: &str| format!("{commit}^{{tree}}");
    let message = "Replay a job's patch";
    let start = git_text(dir, &["commit-tree", &tree(base), "-m", message])?;
    let side = |commit: &str| {
        git_text(
            dir,
            &["commit-tree", &tree(commit), "-p", &start, "-m", message],
        )
    };
    merged_tree(
        dir,
        &["-c", "merge.renames=false"],
        &side(onto)?,
        &side(head)?,
    )
}

/// The tree of merging `theirs` into `ours`, written in the Git directory `dir`, or the paths Git
/// could not merge. `config` goes before the Git command.
fn merged_tree(
    dir: &Path,
    config: &[&str],
    ours: &str,
    theirs: &str,
) -> Result<Result<String, Vec<String>>> {
    let output = git_command(dir)
        .args(config)
        .args([
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--no-messages",
            "-z",
            ours,
            theirs,
        ])
        .output()
        .context("could not run git")?;
    let mut fields = output.stdout.split(|byte| *byte == 0);
    let tree = String::from_utf8_lossy(fields.next().unwrap_or_default())
        .trim()
        .to_owned();
    match output.status.code() {
        Some(0) => {}
        Some(1) => {
            let mut paths = Vec::new();
            for path in fields.filter(|path| !path.is_empty()) {
                let path = String::from_utf8_lossy(path).into_owned();
                if !paths.contains(&path) {
                    paths.push(path);
                }
            }
            return Ok(Err(paths));
        }
        _ => anyhow::bail!(
            "git merge-tree failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ),
    }
    ensure!(is_commit_id(&tree), "git merge-tree returned no tree");
    Ok(Ok(tree))
}

/// The commits a new job on files `paths` and `access` starts from besides the room branch
/// (#350): for each job of `pending` (oldest first) that sealed a change to a file the new job
/// declared it writes, that job's own unlanded parents and its sealed head, imported into the
/// project. Hot files ([`crate::access::SHARED_FILES`]) and declared reads count for nothing,
/// as in the file wait. A job that cannot be read, is not sealed, was queued for another branch
/// or stands on work that is no longer pending is left out.
pub(crate) fn pin_parents(
    room: &Room,
    pending: &[String],
    paths: &[String],
    access: Option<&crate::access::JobAccess>,
) -> Result<Vec<Parent>> {
    let project = roomia_platform::fs::canonicalize(room.workspace())?;
    let declared = Declared::new(&project, paths, access);
    if declared.folders.is_empty() && declared.files.is_empty() {
        return Ok(Vec::new());
    }
    let target = git_text(&project, &["symbolic-ref", "HEAD"])?;
    let head = git_text(&project, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    // Every pending sealed head so far, whether the new job needs it or not.
    let mut sealed: Vec<Parent> = Vec::new();
    let mut parents: Vec<Parent> = Vec::new();
    for id in pending {
        let Ok(worktree) = Worktree::load(room, id) else {
            continue;
        };
        if worktree.target != target {
            continue;
        }
        let found = (|| -> Result<Vec<Parent>> {
            // Its commit would bring back room commits that were dropped since, and cannot land.
            ensure!(
                is_ancestor(&project, worktree.room_start(), &head)?,
                "the room branch moved away from its starting commit"
            );
            let this = Parent {
                job: id.clone(),
                commit: worktree.sealed_head()?,
                base: worktree.base.clone(),
            };
            let mut found: Vec<Parent> = worktree
                .unlanded_parents(&head)?
                .into_iter()
                .cloned()
                .collect();
            if found.iter().any(|parent| !sealed.contains(parent)) {
                return Ok(Vec::new());
            }
            sealed.push(this.clone());
            let overlaps = worktree.sealed_paths(&this.commit)?.iter().any(|path| {
                declared.covers(path)
                    && !path
                        .to_str()
                        .is_some_and(|path| crate::access::is_shared(&path.replace('\\', "/")))
            });
            if !overlaps {
                return Ok(Vec::new());
            }
            worktree.import_head(&this.commit)?;
            found.push(this);
            Ok(found)
        })();
        match found {
            Ok(found) => {
                for parent in found {
                    if !parents.contains(&parent) {
                        parents.push(parent);
                    }
                }
            }
            Err(error) => eprintln!("roomia: not starting from pending job {id}: {error:#}"),
        }
    }
    Ok(parents)
}

/// The commit job `id` starts from: the room commit `head` with those of `parents` it does not
/// hold yet merged in, in order, and these parents. `None` when there are none or one does not
/// merge cleanly.
fn stack(
    room: &Room,
    project: &Path,
    id: &str,
    head: &str,
    parents: &[Parent],
) -> Result<Option<(String, Vec<Parent>)>> {
    let mut start = head.to_owned();
    let mut used = Vec::new();
    for parent in parents {
        if parent.landed(project, head)? {
            continue;
        }
        used.push(parent.clone());
        if is_ancestor(project, &parent.commit, &start)? {
            continue;
        }
        start = if is_ancestor(project, &start, &parent.commit)? {
            parent.commit.clone()
        } else {
            let message = format!("Start job {id} from pending job {}", parent.job);
            match merge_commit(project, &start, &parent.commit, &message)? {
                Ok(merged) => merged,
                Err(_) => return Ok(None),
            }
        };
    }
    if used.is_empty() {
        return Ok(None);
    }
    ensure_untracked_room(room, project, &start)?;
    Ok(Some((start, used)))
}

pub(crate) fn is_ancestor(path: &Path, older: &str, newer: &str) -> Result<bool> {
    let output = git_command(path)
        .args(["merge-base", "--is-ancestor", older, newer])
        .output()?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => anyhow::bail!(
            "git merge-base failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ),
    }
}

fn nul_paths(bytes: &[u8]) -> Vec<PathBuf> {
    bytes
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(|path| roomia_platform::fs::path_from_bytes(path).into_owned())
        .collect()
}

/// Whether a change to `path` alone cannot change what the tests see: a Markdown file, or a
/// page or picture under the root `docs/`. Anything in a test or fixture folder is test input.
fn is_documentation(path: &Path) -> bool {
    let mut parts = path
        .components()
        .map(|part| part.as_os_str().to_string_lossy().to_lowercase())
        .collect::<Vec<_>>();
    let Some(name) = parts.pop() else {
        return false;
    };
    if parts
        .iter()
        .any(|part| matches!(part.as_str(), "test" | "tests" | "fixtures" | "testdata"))
    {
        return false;
    }
    match name.rsplit_once('.').map(|(_, extension)| extension) {
        Some("md" | "markdown") => true,
        Some("adoc" | "rst" | "png" | "jpg" | "jpeg" | "gif" | "svg" | "webp" | "pdf") => {
            parts.first().is_some_and(|part| part == "docs")
        }
        _ => false,
    }
}

/// The lowercased file names of the string literals inside the `include_str!`,
/// `include_bytes!` and `include!` calls of a Rust source, `concat!` arguments too.
fn included_names(source: &str) -> Vec<String> {
    let mut names = Vec::new();
    for call in ["include_str!", "include_bytes!", "include!"] {
        for (at, _) in source.match_indices(call) {
            let mut chars = source[at + call.len()..].trim_start().chars();
            if !matches!(chars.next(), Some('(' | '[' | '{')) {
                continue;
            }
            let mut depth = 1_usize;
            let mut literal: Option<String> = None;
            while let Some(next) = chars.next() {
                if let Some(text) = literal.as_mut() {
                    match next {
                        '\\' => text.extend(chars.next()),
                        '"' => {
                            let name = text.rsplit(['/', '\\']).next().unwrap_or_default();
                            names.push(name.to_lowercase());
                            literal = None;
                        }
                        other => text.push(other),
                    }
                    continue;
                }
                match next {
                    '"' => literal = Some(String::new()),
                    '(' | '[' | '{' => depth += 1,
                    ')' | ']' | '}' => depth -= 1,
                    _ => {}
                }
                if depth == 0 {
                    break;
                }
            }
        }
    }
    names
}

/// Whether `changed` is not empty and holds only documentation that no Rust source of `commit`
/// includes at compile time. Includes are matched by file name alone, so a doubt runs the tests.
fn documentation_only(dir: &Path, changed: &[PathBuf], commit: &str) -> Result<bool> {
    if changed.is_empty() || !changed.iter().all(|path| is_documentation(path)) {
        return Ok(false);
    }
    let names: BTreeSet<String> = changed
        .iter()
        .filter_map(|path| path.file_name())
        .map(|name| name.to_string_lossy().to_lowercase())
        .collect();
    let found = git_command(dir)
        .args([
            "grep",
            "-z",
            "-l",
            "-I",
            "-E",
            "-e",
            "include(_str|_bytes)?!",
            commit,
            "--",
            "*.rs",
        ])
        .output()
        .context("could not run git")?;
    // Exit 1 means no file matches.
    ensure!(
        matches!(found.status.code(), Some(0 | 1)),
        "git grep failed: {}",
        String::from_utf8_lossy(&found.stderr).trim()
    );
    for source in nul_paths(&found.stdout) {
        // `git grep` names each file as `<commit>:<path>`, which is also the blob's name.
        let args: [&OsStr; 3] = ["cat-file".as_ref(), "blob".as_ref(), source.as_os_str()];
        let blob = worktree_git(dir, args)?;
        if included_names(&String::from_utf8_lossy(&blob.stdout))
            .iter()
            .any(|name| names.contains(name))
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The declared workspace paths as areas. Entries that do not parse are ignored, which can
/// only narrow what the auto-commit takes.
fn declared_areas(project: &Path, paths: &[String]) -> Vec<crate::plan::Area> {
    paths
        .iter()
        .filter_map(|raw| crate::plan::Area::parse(project, raw).ok())
        .collect()
}

/// Whether `path` (relative to the checkout root) is inside one of the declared `areas`.
/// An empty area is the whole workspace.
fn inside_areas(path: &Path, areas: &[crate::plan::Area]) -> bool {
    let parts: Vec<&OsStr> = path
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(part) => Some(part),
            _ => None,
        })
        .collect();
    areas.iter().any(|area| {
        let declared = area.parts();
        declared.len() <= parts.len()
            && declared
                .iter()
                .zip(parts.iter())
                .all(|(want, got)| *got == OsStr::new(want.as_str()))
    })
}

/// True when every status entry is an untracked (`??`) file: the leftovers a seal
/// deliberately keeps. Any tracked change returns false.
fn only_untracked(path: &Path) -> Result<bool> {
    let output = status(path, false)?;
    Ok(output
        .split(|byte| *byte == 0)
        .filter(|field| !field.is_empty())
        .all(|field| field.starts_with(b"?? ")))
}

/// Paths changed in the checkout at `dir`: tracked changes against `base` (default `HEAD`) and
/// untracked files that are not ignored. Used by `roomia check` to pick the commands.
pub fn changed_in_checkout(dir: &Path, base: Option<&str>) -> Result<Vec<PathBuf>> {
    let base = base.unwrap_or("HEAD");
    let tracked = worktree_git(
        dir,
        [
            "diff",
            "--name-only",
            "-z",
            "--no-renames",
            "--ignore-submodules=dirty",
            base,
            "--",
        ],
    )?;
    let untracked = worktree_git(dir, ["ls-files", "--others", "--exclude-standard", "-z"])?;
    let mut paths = nul_paths(&tracked.stdout);
    for path in nul_paths(&untracked.stdout) {
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    Ok(paths)
}

/// The Git repositories a call's role hooks guard (comms C12): the common Git dir of the folder
/// the call runs in and, for a job in its own checkout, of the room's workspace. Commits in any
/// other repository (a test's temporary `git init`, a dependency's checkout) are not the job's
/// and pass. Folders that are not in a Git repository add nothing.
pub(crate) fn git_scope(room: &Room) -> Vec<PathBuf> {
    let mut folders = vec![room.workspace()];
    if let Ok(original) = Room::open(room.path()) {
        folders.push(original.workspace());
    }
    let mut scope = Vec::new();
    for folder in folders {
        let Ok(dir) = git_text(
            &folder,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        ) else {
            continue;
        };
        let dir = Path::new(&dir);
        let dir = roomia_platform::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        if !scope.contains(&dir) {
            scope.push(dir);
        }
    }
    scope
}

fn git_text(path: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8(worktree_git(path, args)?.stdout)?
        .trim_end_matches('\n')
        .into())
}

/// The patch a review shows, from `base` to `head`.
fn patch_between(path: &Path, base: &str, head: &str) -> Result<Vec<u8>> {
    Ok(worktree_git(
        path,
        [
            "diff",
            "--binary",
            "--full-index",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            base,
            head,
            "--",
        ],
    )?
    .stdout)
}

/// A patch as text, with the bytes that are not UTF-8 escaped.
fn patch_text(patch: Vec<u8>) -> String {
    // A UTF-8 patch, the usual case, keeps git's buffer instead of being copied.
    match String::from_utf8(patch) {
        Ok(patch) => patch,
        Err(error) => {
            let mut text = String::new();
            for chunk in error.into_bytes().utf8_chunks() {
                text.push_str(chunk.valid());
                for byte in chunk.invalid() {
                    text.extend(std::ascii::escape_default(*byte).map(char::from));
                }
            }
            text
        }
    }
}

/// The commit the own changes of `head` start at. For a landed job `from` is the room branch
/// before the landing and `base` the commit the job started from.
///
/// The fork of `head` from `from` alone is not enough: a job started from pending jobs has their
/// commits, or a merge of them that the room branch never gets, in `base`, and the fork lies
/// before some of that work. So the diff starts at `base`, unless the job took in newer room
/// commits since (a conflict resolution or a rebase), which the fork then shows.
fn own_start(project: &Path, from: &str, head: &str, base: Option<&str>) -> Result<String> {
    let base =
        base.filter(|base| is_commit_id(base) && is_ancestor(project, base, head).unwrap_or(false));
    let Some(base) = base else {
        return git_text(project, &["merge-base", from, head]);
    };
    for fork in git_text(project, &["merge-base", "--all", from, head])?.lines() {
        if !is_ancestor(project, fork, base)? {
            return Ok(fork.to_owned());
        }
    }
    Ok(base.to_owned())
}

/// What the commit `head` of the project adds itself (see [`own_start`]), and the commit the
/// diff starts at, so work of others that was already in `from` or in `base` is left out.
pub(crate) fn diff_from(
    project: &Path,
    from: &str,
    head: &str,
    base: Option<&str>,
) -> Result<(String, String)> {
    let start = own_start(project, from, head, base)?;
    let diff = patch_text(patch_between(project, &start, head)?);
    Ok((start, diff))
}

/// The files `head` changes itself, as [`diff_from`] shows them.
pub(crate) fn numstat_from(
    project: &Path,
    from: &str,
    head: &str,
    base: Option<&str>,
) -> Result<Vec<ChangedFile>> {
    let start = own_start(project, from, head, base)?;
    merge_numstat(project, &start, head)
}

fn worktree_git(
    path: &Path,
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
) -> Result<process::Output> {
    worktree_git_holding(path, args, None)
}

/// As [`worktree_git`]. With `lock`, a file this process has locked, Git gets it as its standard
/// input, which it does not read. On Unix the lock belongs to the open file both share, so it
/// stays held until Git exits, even when this process is killed first.
pub(crate) fn worktree_git_holding(
    path: &Path,
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    lock: Option<&File>,
) -> Result<process::Output> {
    let mut args = args.into_iter();
    let operation = args.next().context("missing Git operation")?;
    let mut cmd = git_command(path);
    cmd.arg(operation.as_ref()).args(args);
    if let Some(lock) = lock {
        let lock = lock.try_clone().context("could not share the lock file")?;
        cmd.stdin(Stdio::from(lock));
    }
    if matches!(operation.as_ref().to_str(), Some("commit" | "commit-tree")) {
        cmd.env("GIT_AUTHOR_NAME", "Roomia")
            .env("GIT_AUTHOR_EMAIL", "roomia@localhost")
            .env("GIT_COMMITTER_NAME", "Roomia")
            .env("GIT_COMMITTER_EMAIL", "roomia@localhost");
    }
    let output = cmd.output().context("could not run git")?;
    ensure!(
        output.status.success(),
        "{}",
        git_failure_message(
            &operation.as_ref().to_string_lossy(),
            &output.status,
            &String::from_utf8_lossy(&output.stderr),
            &String::from_utf8_lossy(&output.stdout),
        )
    );
    Ok(output)
}

fn git_failure_message(
    operation: &str,
    status: &process::ExitStatus,
    stderr: &str,
    stdout: &str,
) -> String {
    match roomia_platform::process::exit_signal(status) {
        Some(signal) => format!(
            "git {operation} failed ({status}): {}\n{stderr}{stdout}",
            git_signal_explanation(signal)
        ),
        None => format!("git {operation} failed ({status}): {stderr}{stdout}"),
    }
}

/// Explains a signal that ended a git subprocess.
fn git_signal_explanation(signal: i32) -> String {
    match signal {
        9 => "git was killed by a signal (signal 9, SIGKILL). This is usually the operating \
              system, the sandbox or a memory limit ending it (out of memory), or something \
              stopping the process from outside. roomia did not send it. Check the kernel log \
              (for example `journalctl -k | grep -i -E \"killed process|oom\"`) and retry with \
              `roomia merge retry`."
            .into(),
        15 => "git was killed by a signal (signal 15, SIGTERM), sent from outside git.".into(),
        2 => "git was killed by a signal (signal 2, SIGINT, an interrupt).".into(),
        other => format!("git was killed by a signal (signal {other}), sent from outside git."),
    }
}

pub(crate) fn git_command(path: &Path) -> Command {
    #[cfg(test)]
    let mut cmd = crate::test_git(path);
    #[cfg(not(test))]
    let mut cmd = roomia_platform::programs::git();
    cmd.current_dir(path)
        .stdin(Stdio::null())
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        // Hooks and the file-system monitor are off already (see `programs::git`).
        .args(["-c", "commit.gpgSign=false", "-c", "maintenance.auto=false"]);
    // Job branches and checkouts nest deep; without this Git for Windows stops at 260
    // characters.
    #[cfg(windows)]
    cmd.args(["-c", "core.longPaths=true"]);
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_NAMESPACE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
    ] {
        cmd.env_remove(key);
    }
    // Roomia names its own Git folders under `<state>/worktrees/<key>/` instead of letting
    // Git look for them. `git` is a job's common Git directory or the integration repository,
    // both bare, which `programs::git` finds only when named. In a job `checkout` the `.git`
    // file is the job's to write (the check's test commands too), so its admin folder is
    // named directly; verify_admin checks what that folder points to.
    let worktrees = state::base_path()
        .and_then(|base| Ok(roomia_platform::fs::canonicalize(base.join("worktrees"))?));
    if let Ok(worktrees) = worktrees
        && let Some(dir) = path
            .ancestors()
            .find(|dir| dir.parent().and_then(Path::parent) == Some(worktrees.as_path()))
        && let Some(key) = dir.parent()
    {
        if dir == path && dir.file_name() == Some(OsStr::new("git")) {
            cmd.env("GIT_DIR", path);
        } else if dir.file_name() == Some(OsStr::new("checkout")) {
            // The integration checkout uses its bare repository directly. A job checkout
            // without its admin folder fails instead of reading the `.git` file.
            let git = if key.extension() == Some(OsStr::new("integration")) {
                key.join("git")
            } else {
                key.join("git/worktrees/checkout")
            };
            cmd.env("GIT_DIR", git).env("GIT_WORK_TREE", dir);
        }
    }
    cmd
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Access {
    Shared,
    Exclusive,
}

pub(crate) fn acquire(file: &File, access: Access) -> Result<()> {
    if !jobs::cancellable() {
        match access {
            Access::Exclusive => file.lock_file()?,
            Access::Shared => file.lock_file_shared()?,
        }
        return Ok(());
    }
    loop {
        jobs::check_cancelled()?;
        match try_acquire(file, access) {
            Ok(()) => return jobs::check_cancelled(),
            Err(TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(20)),
            Err(error) => return Err(error.into()),
        }
    }
}

fn try_acquire(file: &File, access: Access) -> Result<(), TryLockError> {
    match access {
        Access::Exclusive => file.try_lock_file(),
        Access::Shared => file.try_lock_file_shared(),
    }
}

fn open_lock(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

// The gate serializes lock acquisition and holder publication. Each record is
// locked while its owner is alive, so a killed runner leaves no live holder.
struct Holder {
    gate: File,
    path: PathBuf,
    lease: UnlockOnDrop,
}

impl Holder {
    fn active_in(directory: &Path, reap: bool) -> Result<String> {
        let mut labels = BTreeSet::new();
        let entries = match fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound && !reap => {
                return Ok("the workspace lock".into());
            }
            Err(error) => return Err(error.into()),
        };
        for entry in entries {
            let path = entry?.path();
            let file = match File::open(&path) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound && !reap => continue,
                Err(error) => return Err(error.into()),
            };
            match file.try_lock_file_shared() {
                Ok(()) if reap => {
                    file.unlock_file()?;
                    fs::remove_file(&path)?;
                }
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => match fs::read_to_string(&path) {
                    Ok(label) => {
                        labels.insert(label);
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound && !reap => {}
                    Err(error) => return Err(error.into()),
                },
                Err(error) => return Err(error.into()),
            }
        }
        Ok(if labels.is_empty() {
            "the workspace lock".into()
        } else {
            labels.into_iter().collect::<Vec<_>>().join(", ")
        })
    }
}

#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
pub(crate) fn describe_workspace_holders(directory: &Path) -> Result<String> {
    Holder::active_in(directory, false)
}

struct WorkspaceLock {
    lock: Option<UnlockOnDrop>,
    holder: Option<Holder>,
}

impl Drop for WorkspaceLock {
    fn drop(&mut self) {
        if let Some(holder) = self.holder.take()
            && holder.gate.lock_file().is_ok()
        {
            let _gate = UnlockOnDrop(holder.gate);
            drop(self.lock.take());
            drop(holder.lease);
            let _ = fs::remove_file(holder.path);
        }
    }
}

pub(crate) struct Workspace {
    root: PathBuf,
    state: PathBuf,
    access: Access,
    _lock: WorkspaceLock,
}

impl Workspace {
    pub(crate) fn lock(room: &Room, access: Access) -> Result<Self> {
        Self::lock_with(room, access, None)
    }

    pub(crate) fn lock_for_job(
        room: &Room,
        access: Access,
        jobs: &jobs::Jobs,
        id: &str,
    ) -> Result<Self> {
        Self::lock_with(room, access, Some((jobs, id)))
    }

    fn lock_with(room: &Room, access: Access, job: Option<(&jobs::Jobs, &str)>) -> Result<Self> {
        let location = WorkspaceState::resolve(room)?;
        let file = open_lock(&location.path.with_extension("lock"))?;
        let verify = || location.verify_room(room);
        let lock = if let Some((jobs, id)) = job {
            Self::acquire_for_job(file, &location.path, room, access, jobs, id, verify)?
        } else {
            acquire(&file, access)?;
            let lock = UnlockOnDrop(file);
            verify()?;
            WorkspaceLock {
                lock: Some(lock),
                holder: None,
            }
        };
        state::edit_json(
            &location.path.with_extension("writer-generation"),
            |generation: &mut u64| {
                *generation = generation
                    .checked_add(1)
                    .context("workspace writer counter overflow")?;
                Ok(())
            },
        )?;
        Ok(Self {
            root: location.root,
            state: location.path,
            access,
            _lock: lock,
        })
    }

    fn acquire_for_job(
        file: File,
        state: &Path,
        room: &Room,
        access: Access,
        jobs: &jobs::Jobs,
        id: &str,
        verify: impl Fn() -> Result<()>,
    ) -> Result<WorkspaceLock> {
        let label = jobs
            .workspace_label(id, room)
            .context("workspace job has no chair")?;
        let directory = state.with_extension("holders");
        fs::create_dir_all(&directory)?;
        let mut previous = None;
        loop {
            if jobs::cancellable() {
                jobs::check_cancelled()?;
            }
            let gate = open_lock(&state.with_extension("holders.lock"))?;
            acquire(&gate, Access::Exclusive)?;
            let gate = UnlockOnDrop(gate);
            match try_acquire(&file, access) {
                Ok(()) => {
                    let lock = UnlockOnDrop(file);
                    verify()?;
                    let key = registry::storage_key(&registry::directory()?, room)?;
                    let path = directory.join(format!("{key}-{id}"));
                    Holder::active_in(&directory, true)?;
                    let lease = open_lock(&path)?;
                    lease.lock_file()?;
                    let mut lease = UnlockOnDrop(lease);
                    lease.0.set_len(0)?;
                    lease.0.write_all(label.as_bytes())?;
                    let holder_gate = gate.0.try_clone()?;
                    if let Err(error) = jobs.start_workspace_run(id) {
                        drop(lease);
                        let _ = fs::remove_file(&path);
                        return Err(error);
                    }
                    let holder = Holder {
                        gate: holder_gate,
                        path,
                        lease,
                    };
                    return Ok(WorkspaceLock {
                        lock: Some(lock),
                        holder: Some(holder),
                    });
                }
                Err(TryLockError::WouldBlock) => {
                    verify()?;
                    let holder = Holder::active_in(&directory, true)?;
                    if previous.as_ref() != Some(&holder) {
                        jobs.wait_for_workspace(id, &holder)?;
                        previous = Some(holder);
                    }
                }
                Err(error) => return Err(error.into()),
            }
            drop(gate);
            thread::sleep(Duration::from_millis(20));
        }
    }

    pub(crate) fn start(&self, room: &Room, id: &str) -> Result<Call<'_>> {
        let (key, before) = if self.access == Access::Shared {
            let room_key = registry::storage_key(&registry::directory()?, room)?;
            self.update(true, |ledger, snapshot| {
                let snapshot =
                    snapshot.context("could not capture workspace before shared call")?;
                ledger.observe(&snapshot, &self.root);
                let serial = ledger.next;
                ledger.next = serial
                    .checked_add(1)
                    .context("workspace call counter overflow")?;
                let key = format!("{room_key}:{id}:{serial}");
                if let Some(label) = jobs::Jobs::new(room).workspace_label(id, room) {
                    ledger.labels.insert(key.clone(), label);
                }
                let overlapped = !ledger.calls.is_empty();
                for call in &mut ledger.calls {
                    call.overlapped = true;
                }
                ledger.calls.push(Participant {
                    key: key.clone(),
                    id: id.into(),
                    pid: process::id(),
                    birth: jobs::process_birth(process::id()),
                    boot: jobs::current_boot(),
                    finished: false,
                    overlapped,
                    own: Paths::new(),
                    own_commits: Paths::new(),
                    ambiguous: BTreeMap::new(),
                });
                Ok((key, Some(snapshot)))
            })?
        } else {
            (String::new(), self.capture().ok())
        };
        Ok(Call {
            workspace: self,
            key,
            before,
        })
    }

    fn capture(&self) -> io::Result<WorkspaceDiff> {
        let directory = self.state.parent().expect("workspace state directory");
        WorkspaceDiff::capture(&self.root, directory.strip_prefix(&self.root).ok())
    }

    fn update<T>(
        &self,
        cancellable: bool,
        apply: impl FnOnce(&mut Ledger, io::Result<WorkspaceDiff>) -> Result<T>,
    ) -> Result<T> {
        let file = open_lock(&self.state.with_extension("tracking.lock"))?;
        if cancellable {
            acquire(&file, Access::Exclusive)?;
        } else {
            file.lock_file()?;
        }
        let _guard = UnlockOnDrop(file);
        let path = self.state.with_extension("json");
        let mut ledger: Ledger = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|_| {
                warn_corrupt(&path, None, "invalid workspace tracking record");
                Ledger::default()
            }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ledger::default(),
            Err(error) => return Err(error.into()),
        };
        ledger.reap();
        let result = apply(&mut ledger, self.capture())?;
        if ledger.calls.is_empty() {
            ledger.snapshot = None;
            ledger.pending.clear();
            ledger.labels.clear();
        }
        atomic_write(&path, &serde_json::to_vec(&ledger)?)?;
        Ok(result)
    }
}

/// The workspace namespace shared by the lease, merge queue, and integration checkout.
pub(crate) fn storage_key(room: &Room, canonical: &Path) -> Result<String> {
    #[cfg(any(
        windows,
        target_os = "macos",
        all(target_os = "linux", target_env = "gnu")
    ))]
    {
        workspace_binding(room, canonical).map(|(key, _)| key)
    }
    #[cfg(not(any(
        windows,
        target_os = "macos",
        all(target_os = "linux", target_env = "gnu")
    )))]
    {
        let _ = room;
        Ok(state::path_digest(canonical))
    }
}

#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
fn workspace_binding(
    room: &Room,
    canonical: &Path,
) -> Result<(String, crate::room_identity::DirectoryId)> {
    room.verify_directory()?;
    let directory_id = room.verify_workspace(canonical)?;
    let key = crate::room_locator::workspace_key(&state::base_path()?, canonical, &directory_id)?;
    Ok((key, directory_id))
}

struct WorkspaceState {
    root: PathBuf,
    path: PathBuf,
    #[cfg(any(
        windows,
        target_os = "macos",
        all(target_os = "linux", target_env = "gnu")
    ))]
    directory_id: crate::room_identity::DirectoryId,
}

impl WorkspaceState {
    fn resolve(room: &Room) -> Result<Self> {
        let root = roomia_platform::fs::canonicalize(room.workspace())
            .context("could not resolve workspace")?;
        let directory = state::directory("workspaces")?;
        ensure!(
            !directory.starts_with(room.path()),
            "workspace locks must be outside the room"
        );
        #[cfg(any(
            windows,
            target_os = "macos",
            all(target_os = "linux", target_env = "gnu")
        ))]
        {
            let (key, directory_id) = workspace_binding(room, &root)?;
            Ok(Self {
                root,
                path: directory.join(key),
                directory_id,
            })
        }
        #[cfg(not(any(
            windows,
            target_os = "macos",
            all(target_os = "linux", target_env = "gnu")
        )))]
        Ok(Self {
            path: directory.join(state::path_digest(&root)),
            root,
        })
    }

    fn verify_room(&self, _room: &Room) -> Result<()> {
        #[cfg(any(
            windows,
            target_os = "macos",
            all(target_os = "linux", target_env = "gnu")
        ))]
        {
            _room.verify_directory()?;
            ensure!(
                self.is_current()?,
                "workspace changed at {}",
                self.root.display()
            );
        }
        Ok(())
    }

    fn is_current(&self) -> Result<bool> {
        #[cfg(any(
            windows,
            target_os = "macos",
            all(target_os = "linux", target_env = "gnu")
        ))]
        {
            let Some((root, id)) = crate::room_locator::directory_at(&self.root, false)? else {
                return Ok(false);
            };
            if id != self.directory_id {
                return Ok(false);
            }
            let key = crate::room_locator::workspace_key(&state::base_path()?, &root, &id)?;
            Ok(self
                .path
                .file_name()
                .is_some_and(|name| name == key.as_str()))
        }
        #[cfg(not(any(
            windows,
            target_os = "macos",
            all(target_os = "linux", target_env = "gnu")
        )))]
        Ok(true)
    }
}

/// Interns can run alongside a writer. Take snapshots only when no writer holds the lock
/// and compare them only if no writer acquired the lock between the two.
pub(crate) struct ReadOnlyCall {
    location: WorkspaceState,
    before: Option<(u64, WorkspaceDiff)>,
}

impl ReadOnlyCall {
    pub(crate) fn start(room: &Room) -> Result<Self> {
        let mut call = Self {
            location: WorkspaceState::resolve(room)?,
            before: None,
        };
        call.before = call.capture()?;
        Ok(call)
    }

    fn capture(&self) -> Result<Option<(u64, WorkspaceDiff)>> {
        let file = open_lock(&self.location.path.with_extension("lock"))?;
        match try_acquire(&file, Access::Exclusive) {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(error) => return Err(error.into()),
        }
        let _lock = UnlockOnDrop(file);
        if !self.location.is_current()? {
            return Ok(None);
        }
        let generation = state::read_json(&self.location.path.with_extension("writer-generation"))?;
        let directory = self
            .location
            .path
            .parent()
            .expect("workspace state directory");
        let root = &self.location.root;
        Ok(
            WorkspaceDiff::capture(root, directory.strip_prefix(root).ok())
                .ok()
                .map(|snapshot| (generation, snapshot)),
        )
    }

    pub(crate) fn finish(self) -> Result<Report> {
        if let Some((generation, before)) = &self.before
            && let Some((after_generation, after)) = self.capture()?
            && *generation == after_generation
        {
            return Ok(Report::exclusive(
                before.changes(&after, &self.location.root),
                false,
            ));
        }
        Ok(Report::read_only())
    }
}

#[derive(Default, Deserialize, Serialize)]
struct Ledger {
    snapshot: Option<WorkspaceDiff>,
    calls: Vec<Participant>,
    #[serde(default)]
    next: u64,
    // Calls that ended before a new snapshot could delimit their changes.
    #[serde(default)]
    pending: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    labels: BTreeMap<String, String>,
}

#[derive(Deserialize, Serialize)]
struct Participant {
    key: String,
    id: String,
    pid: u32,
    birth: Option<u64>,
    /// The boot `birth` counts from; ledgers of older versions do not say it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    boot: Option<u64>,
    finished: bool,
    #[serde(default)]
    overlapped: bool,
    own: Paths,
    #[serde(default, skip_serializing_if = "Paths::is_empty")]
    own_commits: Paths,
    #[serde(default)]
    ambiguous: BTreeMap<String, Paths>,
}

impl Ledger {
    fn reap(&mut self) {
        self.calls.retain(|call| {
            // Older ledgers stored labels by job ID. Preserve those entries for
            // warnings already recorded and copy them for new observations.
            if let Some(label) = self.labels.get(&call.id).cloned() {
                self.labels.entry(call.key.clone()).or_insert(label);
            }
            if call.finished {
                return false;
            }
            if jobs::same_process(call.pid, jobs::birth_here(call.birth, call.boot)) {
                return true;
            }
            self.pending.insert(call.key.clone());
            false
        });
    }

    fn observe(&mut self, after: &WorkspaceDiff, root: &Path) {
        let before = self.snapshot.replace(after.clone());
        let pending = std::mem::take(&mut self.pending);
        if !pending.is_empty() {
            for call in &mut self.calls {
                call.overlapped = true;
            }
        }
        let Some(changes) = before.and_then(|before| before.changes(after, root)) else {
            return;
        };
        let paths = changes.paths;
        if paths.is_empty() {
            return;
        }
        let participants: Vec<_> = self.calls.iter().map(|call| call.key.clone()).collect();
        if let [only] = self.calls.as_mut_slice()
            && pending.is_empty()
        {
            only.own.extend(changes.working);
            only.own_commits.extend(changes.committed);
            return;
        }
        for (index, call) in self.calls.iter_mut().enumerate() {
            call.own.retain(|path| !paths.contains(path));
            call.own_commits
                .retain(|path| !changes.committed.contains(path));
            let peers = participants
                .iter()
                .enumerate()
                .filter_map(|(peer, key)| (peer != index).then_some(key))
                .chain(&pending);
            for peer in peers {
                call.ambiguous
                    .entry(peer.clone())
                    .or_default()
                    .extend(paths.iter().cloned());
            }
        }
    }
}

pub(crate) struct Call<'a> {
    workspace: &'a Workspace,
    key: String,
    before: Option<WorkspaceDiff>,
}

pub(crate) struct Report {
    pub unchanged: bool,
    pub changes: Option<String>,
    pub warning: Option<String>,
    /// Net working-tree and index changes observed while this call was the sole active writer.
    /// `None` when the workspace could not be compared.
    pub blame: Option<Paths>,
    /// Between-HEAD changes observed during the call.
    pub committed: Paths,
    /// Between-HEAD paths observed changing while this was the only active job.
    pub commit_blame: Paths,
    /// Another job ran, or may have run, while this one did, so a change that cannot be placed in
    /// the workspace (for example in a room outside it) has no sure author.
    pub overlapped: bool,
}

impl Report {
    fn exclusive(change: Option<workspace_diff::Changes>, isolated: bool) -> Self {
        let unchanged = change
            .as_ref()
            .is_some_and(|change| change.paths.is_empty());
        let blame = change.as_ref().map(|change| change.working.clone());
        let changes = if isolated {
            change.as_ref().map(|change| &change.paths)
        } else {
            blame.as_ref()
        }
        .filter(|paths| !paths.is_empty())
        .map(workspace_diff::display);
        let committed = change.map(|change| change.committed).unwrap_or_default();
        Self {
            unchanged,
            changes,
            warning: None,
            blame,
            commit_blame: committed.clone(),
            committed,
            overlapped: false,
        }
    }

    pub(crate) fn read_only() -> Self {
        // Concurrent writers may change the workspace during this call.
        Self {
            unchanged: true,
            changes: None,
            warning: None,
            blame: None,
            committed: Paths::new(),
            commit_blame: Paths::new(),
            overlapped: true,
        }
    }
}

impl Call<'_> {
    pub(crate) fn finish(self) -> Result<Report> {
        let changes = |after: Option<&WorkspaceDiff>| {
            self.before
                .as_ref()
                .zip(after)
                .and_then(|(before, after)| before.changes(after, &self.workspace.root))
        };
        if self.workspace.access == Access::Exclusive {
            return Ok(Report::exclusive(
                changes(self.workspace.capture().ok().as_ref()),
                false,
            ));
        }
        self.workspace.update(false, |ledger, snapshot| {
            let index = ledger
                .calls
                .iter()
                .position(|call| call.key == self.key)
                .context("workspace call tracking record is missing")?;
            let mut warnings = Vec::new();
            let change = match snapshot {
                Ok(snapshot) => {
                    ledger.observe(&snapshot, &self.workspace.root);
                    changes(Some(&snapshot))
                }
                Err(error) => {
                    ledger.pending.insert(ledger.calls[index].key.clone());
                    warnings.push(format!("Could not capture workspace at call end: {error}"));
                    None
                }
            };
            let current = ledger.calls.remove(index);
            let paths = change.as_ref().map(|change| &change.paths);
            let own = change.as_ref().map(|change| intersection(&current.own, &change.working));
            let commit_blame = change.as_ref().map(|change| {
                intersection(&current.own_commits, &change.committed)
            }).unwrap_or_default();
            let overlapped = current.overlapped
                || !ledger.calls.is_empty()
                || !ledger.pending.is_empty()
                || !current.ambiguous.is_empty();
            for (peer, observed) in &current.ambiguous {
                let remaining =
                    paths.map_or_else(|| observed.clone(), |paths| intersection(observed, paths));
                if !remaining.is_empty() {
                    let paths = workspace_diff::summary(&remaining, &self.workspace.root);
                    let peer = ledger.labels.get(peer).map_or("another job", String::as_str);
                    warnings.push(format!(
                        "Workspace changes between snapshots shared with {peer} (attribution uncertain): {paths}"
                    ));
                }
            }
            Ok(Report {
                unchanged: paths.is_some_and(Paths::is_empty),
                changes: own.as_ref().filter(|paths| !paths.is_empty()).map(workspace_diff::display),
                warning: (!warnings.is_empty()).then(|| warnings.join("\n")),
                blame: own,
                committed: change.map(|change| change.committed).unwrap_or_default(),
                commit_blame,
                overlapped,
            })
        })
    }
}

fn intersection(a: &Paths, b: &Paths) -> Paths {
    a.intersection(b).cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_markdown_and_docs_pages_are_documentation() {
        for path in [
            "README.md",
            "crates/NOTES.md",
            "docs/a.md",
            "docs/img/a.png",
        ] {
            assert!(is_documentation(Path::new(path)), "{path}");
        }
        for path in [
            "src/lib.rs",
            "docs/build.py",
            "docs/requirements.txt",
            "assets/a.png",
            "crates/x/tests/fixtures/a.md",
            "Makefile",
        ] {
            assert!(!is_documentation(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn included_names_reads_every_include_call() {
        // Assembled so that this source does not itself include the names.
        let source = format!(
            "const A: &str = {s}!(\n    \"../a/One.md\"\n);\n\
             #![doc = {s}!(concat!(\"../\", \"two.md\"))]\n\
             const B: &[u8] = {b}![\"three.png\"];\n\
             // {s} is named here, and \"four.md\" is not included.\n",
            s = "include_str",
            b = "include_bytes",
        );
        assert_eq!(
            included_names(&source),
            ["one.md", "", "two.md", "three.png"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn plain_dirs_refuses_a_linked_folder() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("deliverables");
        let outside = temp.path().join("outside");
        fs::create_dir_all(&outside)?;
        plain_dirs(&root, &root.join("a/b"), true)?;
        assert!(root.join("a/b").is_dir());
        std::os::unix::fs::symlink(&outside, root.join("link"))?;
        assert!(plain_dirs(&root, &root.join("link/x"), true).is_err());
        assert!(plain_dirs(&root, &root.join("link/x"), false).is_err());
        assert!(!outside.join("x").exists());
        assert!(plain_dirs(&root, &temp.path().join("elsewhere"), true).is_err());
        Ok(())
    }

    #[test]
    fn git_signal_explanations() {
        assert!(git_signal_explanation(9).contains("memory"));
        assert!(git_signal_explanation(15).contains("SIGTERM"));
        assert!(git_signal_explanation(2).contains("SIGINT"));
        assert!(git_signal_explanation(6).contains("signal 6"));
    }

    #[test]
    #[cfg_attr(not(unix), ignore = "POSIX signals; Windows has no kill -9")]
    fn sigkill_import_message_explains_the_signal() -> Result<()> {
        let status = Command::new("sh").args(["-c", "kill -9 $$"]).status()?;
        let error = Err::<(), _>(anyhow::anyhow!(git_failure_message("-c", &status, "", "")))
            .context("could not import the job commit")
            .unwrap_err();
        let text = format!("{error:#}");
        assert!(text.starts_with("could not import the job commit: git -c failed"));
        assert!(text.contains("signal 9"));
        assert!(text.contains("memory"));
        assert!(text.contains("merge retry"));
        let ok = Command::new("sh").args(["-c", "exit 3"]).status()?;
        assert!(!git_failure_message("-c", &ok, "bad", "").contains("signal"));
        Ok(())
    }

    fn worktree_project() -> Result<(tempfile::TempDir, PathBuf)> {
        let dir = tempfile::tempdir()?;
        let project = roomia_platform::fs::canonicalize(dir.path())?.join("project");
        fs::create_dir(&project)?;
        worktree_git(&project, ["init", "-q", "-b", "main"])?;
        fs::write(project.join("seed"), "shared object")?;
        worktree_git(&project, ["add", "seed"])?;
        worktree_git(&project, ["commit", "-q", "-m", "base"])?;
        Ok((dir, project))
    }

    fn commit_file(path: &Path, name: &str, content: &str) -> Result<String> {
        fs::write(path.join(name), content)?;
        worktree_git(path, ["add", "--", name])?;
        worktree_git(path, ["commit", "-qm", name])?;
        git_text(path, &["rev-parse", "HEAD"])
    }

    fn assert_worktree_retained(job: &Worktree, head: &str) -> Result<()> {
        assert!(job.path.join(".git").is_file());
        assert!(job.git_dir.is_dir());
        let branch = format!("refs/heads/{}", job.branch);
        assert_eq!(
            git_text(&job.common_git_dir, &["rev-parse", &branch])?,
            head
        );
        let (prefix, suffix) = head.split_at(2);
        assert!(
            job.common_git_dir
                .join("objects")
                .join(prefix)
                .join(suffix)
                .is_file()
        );
        assert_eq!(
            fs::read(job.common_git_dir.join("objects/info/alternates"))?,
            job.alternates
        );
        assert_eq!(
            git_text(&job.project, &["rev-parse", &job.base_ref])?,
            job.base
        );
        Ok(())
    }

    fn assert_worktree_removed(job: &Worktree) {
        assert!(!job.common_git_dir.parent().unwrap().exists());
        assert!(worktree_git(&job.project, ["show-ref", "--verify", &job.base_ref]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn checkout_estimate_counts_tracked_files_and_ignored_build_output() -> Result<()> {
        use std::os::unix::fs::MetadataExt;

        let (_dir, project) = worktree_project()?;
        fs::create_dir(project.join("src"))?;
        fs::write(project.join("src/lib.rs"), vec![b'x'; 5000])?;
        fs::write(project.join(".gitignore"), "/target/\n")?;
        worktree_git(&project, ["add", "."])?;
        worktree_git(&project, ["commit", "-qm", "files"])?;
        fs::create_dir_all(project.join("target/debug"))?;
        fs::write(project.join("target/debug/big"), vec![1u8; 300 * 1024])?;
        // Cargo hard-links outputs; a second name for the same file adds nothing.
        fs::hard_link(
            project.join("target/debug/big"),
            project.join("target/debug/link"),
        )?;
        // A tracked `build/` directory is part of the checkout, not build output.
        fs::create_dir(project.join("build"))?;
        fs::write(project.join("build/keep"), "tracked")?;
        worktree_git(&project, ["add", "build"])?;
        worktree_git(&project, ["commit", "-qm", "build dir"])?;
        // Untracked edits are not in a job checkout.
        fs::write(project.join("untracked"), vec![0u8; 10_000])?;
        let room = Room::init(&project)?;

        let estimate = checkout_estimate(&room)?;
        // seed (13 bytes), src/lib.rs, .gitignore and build/keep.
        assert_eq!(estimate.files, 4);
        assert_eq!(estimate.bytes, 13 + 5000 + 9 + 7);
        assert_eq!(estimate.build.len(), 1);
        let (name, bytes) = &estimate.build[0];
        assert_eq!(name, "target");
        let file = fs::metadata(project.join("target/debug/big"))?.blocks() * 512;
        assert!(*bytes >= file && *bytes < 2 * file, "{bytes} vs {file}");
        assert!(!estimate.partial);
        assert!(estimate.summary().contains("(target/) if the job builds"));
        let notice = estimate.notice();
        assert!(
            notice.contains("4 tracked files, about 4.9 KiB"),
            "{notice}"
        );
        assert!(notice.contains("worktrees = false"), "{notice}");

        // A walk over the limit reports a lower bound.
        let (_, complete) = disk_use(&project.join("target"), 2);
        assert!(!complete);
        Ok(())
    }

    #[test]
    fn low_disk_warning_shows_below_the_threshold_only() {
        let gib = 1024 * 1024 * 1024;
        let warning = low_disk_warning(Some(6 * gib + gib / 5)).unwrap();
        assert!(warning.starts_with("free space on the worktrees disk is 6.2 GiB;"));
        assert!(warning.contains("roomia worktrees --clean"));
        assert!(low_disk_warning(Some(LOW_DISK_BYTES - 1)).is_some());
        assert_eq!(low_disk_warning(Some(LOW_DISK_BYTES)), None);
        assert_eq!(low_disk_warning(Some(50 * gib)), None);
        assert_eq!(low_disk_warning(None), None);
    }

    #[test]
    fn first_checkout_notice_is_shown_once_and_only_for_git_checkouts() -> Result<()> {
        let (dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let notice = first_checkout_notice(&room)?.context("missing notice")?;
        assert!(notice.contains("1 tracked files"), "{notice}");
        assert!(notice.contains("a job that builds starts cold"), "{notice}");
        assert_eq!(
            fs::read_to_string(room.path().join(CHECKOUT_NOTICE))?,
            notice
        );
        assert_eq!(first_checkout_notice(&room)?, None);

        let plain = dir.path().join("plain");
        fs::create_dir(&plain)?;
        let room = Room::init(&plain)?;
        assert_eq!(first_checkout_notice(&room)?, None);
        assert!(!room.path().join(CHECKOUT_NOTICE).exists());
        Ok(())
    }

    /// Measures job checkouts of this repository with the real `Worktree::create` (issue 72
    /// J9). Job checkouts go to the test state directory; builds go to `target/j9-measure`:
    /// `cargo test -p roomia-core measure_job_checkouts -- --ignored --nocapture`
    #[test]
    #[ignore = "measurement: clones this repository and builds it twice"]
    fn measure_job_checkouts_of_this_repository() -> Result<()> {
        use std::time::Instant;

        let source =
            roomia_platform::fs::canonicalize(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))?;
        let scratch = source.join("target/j9-measure");
        let _ = fs::remove_dir_all(&scratch);
        fs::create_dir_all(&scratch)?;
        let dir = tempfile::tempdir()?;
        let project = dir.path().join("project");
        worktree_git(
            dir.path(),
            [
                OsStr::new("clone"),
                OsStr::new("-q"),
                OsStr::new("--no-local"),
                source.as_os_str(),
                project.as_os_str(),
            ],
        )?;
        let room = Room::init_with_workspace(dir.path().join("room"), Some(&project))?;
        let size = |path: &Path| human_bytes(disk_use(path, usize::MAX).0);
        println!("project .git: {}", size(&project.join(".git")));
        let estimate = checkout_estimate(&room)?;
        println!("estimate: {}", estimate.summary());
        let mut jobs = Vec::new();
        for id in ["measure-a", "measure-b"] {
            let started = Instant::now();
            let job = Worktree::create(&room, id)?;
            println!(
                "{id}: created in {:.3}s; checkout {}, private Git dir {}",
                started.elapsed().as_secs_f64(),
                size(&job.path),
                size(&job.common_git_dir)
            );
            jobs.push(job);
        }
        let cargo = |job: &Worktree, target: &Path, args: &[&str]| -> Result<f64> {
            let started = Instant::now();
            let status = Command::new(env!("CARGO"))
                .args(args)
                .current_dir(&job.path)
                .env("CARGO_TARGET_DIR", target)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()?;
            ensure!(status.success(), "cargo {args:?} failed in {}", job.id);
            Ok(started.elapsed().as_secs_f64())
        };
        let build = ["build", "-q", "--workspace", "--all-targets"];
        let own = scratch.join("a");
        let cold = cargo(&jobs[0], &own, &build)?;
        println!("measure-a cold build: {cold:.1}s, target {}", size(&own));
        let tests = cargo(&jobs[0], &own, &["test", "-q", "--workspace", "--no-run"])?;
        println!("measure-a test build after it: {tests:.1}s");
        let again = cargo(&jobs[0], &own, &build)?;
        println!("measure-a no-op rebuild: {again:.1}s");
        // measure-b's files predate the build, so Cargo's mtime check finds them fresh.
        let shared = cargo(&jobs[1], &own, &build)?;
        println!(
            "measure-b (created before the build) in measure-a's target: {shared:.1}s, target now {}",
            size(&own)
        );
        // A job that starts after the build has newer files, as every later job does.
        jobs.push(Worktree::create(&room, "measure-c")?);
        let later = cargo(&jobs[2], &own, &build)?;
        println!(
            "measure-c (created after the build) in measure-a's target: {later:.1}s, target now {}",
            size(&own)
        );
        let back = cargo(&jobs[0], &own, &build)?;
        println!("measure-a again in the same target: {back:.1}s");
        let separate = scratch.join("c");
        let cold = cargo(&jobs[2], &separate, &build)?;
        println!(
            "measure-c cold build in its own target: {cold:.1}s, target {}",
            size(&separate)
        );
        for job in &jobs {
            assert_eq!(job.cleanup(), None);
        }
        Ok(())
    }

    #[test]
    fn human_bytes_uses_binary_units() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(1023), "1023 B");
        assert_eq!(human_bytes(1536), "1.5 KiB");
        assert_eq!(human_bytes(3_879_731), "3.7 MiB");
        assert_eq!(human_bytes(1_505_419_264), "1.4 GiB");
    }

    /// The Project tab reads job ids back from these subjects (`attribution`); a change to
    /// the formatter that the parser does not follow fails here.
    #[test]
    fn job_subjects_round_trip_through_the_parser() {
        for id in ["ab12c", "00000", "zzzzz"] {
            assert_eq!(
                parse_job_subject(&chair_subject(id, false)),
                Some(JobSubject::Chair { id, staged: false })
            );
            assert_eq!(
                parse_job_subject(&chair_subject(id, true)),
                Some(JobSubject::Chair { id, staged: true })
            );
            assert_eq!(
                parse_job_subject(&merge_subject(id)),
                Some(JobSubject::Merge { id })
            );
        }
        assert_eq!(chair_subject("ab12c", false), "Roomia chair job ab12c");
        assert_eq!(
            chair_subject("ab12c", true),
            "Roomia chair job ab12c (staged changes)"
        );
        assert_eq!(merge_subject("ab12c"), "Merge roomia chair job ab12c");
        for subject in [
            "",
            "Roomia chair job",
            "Roomia chair job ",
            "Roomia chair job ab12",
            "Roomia chair job ab12cd",
            "Roomia chair job abi2c",
            "Roomia chair job AB12C",
            "roomia chair job ab12c",
            "Roomia chair job ab12c (staged)",
            "Roomia chair job ab12c (staged changes) again",
            "Merge roomia chair job ab12c (staged changes)",
            "Merge branch 'roomia/ab12c'",
            "Revert \"Roomia chair job ab12c\"",
            " Roomia chair job ab12c",
        ] {
            assert_eq!(parse_job_subject(subject), None, "{subject:?}");
        }
    }

    /// The subjects of the commits `seal` and `candidate` really write parse back to the job.
    #[test]
    fn sealed_and_merged_commits_carry_parseable_subjects() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let id = "ab12c";
        let job = Worktree::create(&room, id)?;
        fs::write(job.path.join("seed"), "staged edit")?;
        worktree_git(&job.path, ["add", "--", "seed"])?;
        fs::write(job.path.join("result"), "unstaged work")?;
        job.seal(id, &[".".into()])?;
        let current = commit_file(&project, "room-result", "room work")?;
        let candidate = job.candidate(&current)?;
        let Candidate::Merge(merge) = candidate.clone() else {
            anyhow::bail!("expected a merge candidate, got {candidate:?}");
        };
        job.land(&room, &candidate)?;
        let subjects = git_text(
            &project,
            &[
                "log",
                "--topo-order",
                "--format=%s",
                &merge,
                &format!("^{current}"),
            ],
        )?;
        let parsed: Vec<_> = subjects.lines().map(parse_job_subject).collect();
        assert_eq!(
            parsed,
            [
                Some(JobSubject::Merge { id }),
                Some(JobSubject::Chair { id, staged: false }),
                Some(JobSubject::Chair { id, staged: true }),
            ],
            "{subjects}"
        );
        assert!(job.cleanup().is_none());
        Ok(())
    }

    #[test]
    fn merge_conflict_preserves_job_and_retry_merges() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "conflict")?;
        let head = commit_file(&job.path, "seed", "job edit\n")?;
        let current = commit_file(&project, "seed", "room edit\n")?;
        assert!(worktree_git(&project, ["cat-file", "-e", &head]).is_err());

        let error = job.finish(&room, "conflict").unwrap_err().to_string();
        assert!(
            error.contains("could not merge the job branch cleanly"),
            "{error}"
        );
        assert!(error.contains(&job.recovery()), "{error}");
        assert_worktree_retained(&job, &head)?;
        worktree_git(&project, ["cat-file", "-e", &head])?;
        assert_eq!(git_text(&project, &["rev-parse", "HEAD"])?, current);
        assert_eq!(fs::read_to_string(project.join("seed"))?, "room edit\n");
        assert_eq!(fs::read_to_string(job.path.join("seed"))?, "job edit\n");
        assert!(!job.shared_git_dir.join("MERGE_HEAD").exists());

        let current = commit_file(&project, "seed", "shared object")?;
        assert!(job.finish(&room, "conflict")?.is_none());
        assert_eq!(
            git_text(&project, &["show", "-s", "--format=%P", "HEAD"])?,
            format!("{current} {head}")
        );
        assert_eq!(fs::read_to_string(project.join("seed"))?, "job edit\n");
        assert_worktree_removed(&job);
        Ok(())
    }

    #[test]
    fn advanced_room_branch_merges_and_locked_cleanup_can_be_retried() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "locked-cleanup")?;
        let head = commit_file(&job.path, "job-result", "job work")?;
        let current = commit_file(&project, "room-result", "room work")?;
        let checkout = job.path.to_str().unwrap();
        worktree_git(&job.common_git_dir, ["worktree", "lock", checkout])?;

        let warning = job
            .finish(&room, "locked-cleanup")?
            .expect("cleanup was locked");
        assert!(warning.contains("locked working tree"), "{warning}");
        assert!(warning.contains(&job.branch), "{warning}");
        assert!(warning.contains(&job.base_ref), "{warning}");
        assert!(
            warning.contains(job.common_git_dir.to_str().unwrap()),
            "{warning}"
        );
        assert_worktree_retained(&job, &head)?;
        let merged = git_text(&project, &["rev-parse", "HEAD"])?;
        assert_eq!(
            git_text(&project, &["show", "-s", "--format=%P", &merged])?,
            format!("{current} {head}")
        );
        assert_eq!(fs::read_to_string(project.join("job-result"))?, "job work");
        assert_eq!(
            fs::read_to_string(project.join("room-result"))?,
            "room work"
        );

        worktree_git(&job.common_git_dir, ["worktree", "unlock", checkout])?;
        assert!(job.finish(&room, "locked-cleanup")?.is_none());
        assert_eq!(git_text(&project, &["rev-parse", "HEAD"])?, merged);
        assert_worktree_removed(&job);
        Ok(())
    }

    #[test]
    fn rewritten_room_branch_refuses_to_import_job_commit() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "rewritten")?;
        let head = commit_file(&job.path, "result", "job work")?;
        let tree = git_text(&project, &["write-tree"])?;
        let rewritten = git_text(&project, &["commit-tree", &tree, "-m", "new root"])?;
        worktree_git(&project, ["reset", "--hard", &rewritten])?;

        let error = job.finish(&room, "rewritten").unwrap_err().to_string();
        assert!(
            error.contains("the room branch moved away from the job's starting commit"),
            "{error}"
        );
        assert!(error.contains(&job.recovery()), "{error}");
        assert_worktree_retained(&job, &head)?;
        assert!(worktree_git(&project, ["cat-file", "-e", &head]).is_err());
        assert_eq!(git_text(&project, &["rev-parse", "HEAD"])?, rewritten);
        assert_eq!(git_text(&job.path, &["show", "HEAD:result"])?, "job work");

        worktree_git(&project, ["reset", "--hard", &job.base])?;
        assert!(job.finish(&room, "rewritten")?.is_none());
        assert_eq!(git_text(&project, &["rev-parse", "HEAD"])?, head);
        assert_worktree_removed(&job);
        Ok(())
    }

    #[test]
    fn integration_refuses_job_filter_config_before_staging() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "filter-config")?;
        let head = commit_file(&job.path, ".gitattributes", "result filter=fixture\n")?;
        fs::write(job.path.join("result"), "uncommitted job work")?;
        let config = job.git_dir.join("config.worktree");
        // A required filter that exits nonzero would make staging fail if invoked.
        fs::write(
            &config,
            "[core]\n\tbare = false\n[filter \"fixture\"]\n\tclean = false\n\trequired = true\n",
        )?;
        worktree_git(
            &job.common_git_dir,
            ["config", "extensions.worktreeConfig", "true"],
        )?;
        assert_eq!(
            git_text(&job.path, &["config", "--get", "filter.fixture.clean"])?,
            "false"
        );
        assert_eq!(
            git_text(&job.path, &["check-attr", "filter", "--", "result"])?,
            "result: filter: fixture"
        );

        let error = job.finish(&room, "filter-config").unwrap_err().to_string();
        assert!(
            error.contains("the job added per-worktree Git configuration"),
            "{error}"
        );
        assert_worktree_retained(&job, &head)?;
        assert_eq!(git_text(&project, &["rev-parse", "HEAD"])?, job.base);
        assert_eq!(
            fs::read_to_string(job.path.join("result"))?,
            "uncommitted job work"
        );

        fs::remove_file(config)?;
        worktree_git(
            &job.common_git_dir,
            ["config", "--unset", "extensions.worktreeConfig"],
        )?;
        job.seal("filter-config", &[".".into()])?;
        assert!(job.finish(&room, "filter-config")?.is_none());
        assert_eq!(
            fs::read_to_string(project.join("result"))?,
            "uncommitted job work"
        );
        assert_worktree_removed(&job);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn integration_imports_executable_without_running_it_as_a_hook() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let (_dir, project) = worktree_project()?;
        worktree_git(&project, ["config", "core.hooksPath", ".githooks"])?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "executable")?;
        let hook = ".githooks/pre-commit";
        fs::create_dir(job.path.join(".githooks"))?;
        fs::write(job.path.join(hook), "#!/bin/sh\nexit 1\n")?;
        fs::set_permissions(job.path.join(hook), fs::Permissions::from_mode(0o755))?;

        // The automatic commit must succeed even though the new hook would abort it.
        job.seal("executable", &[".".into()])?;
        assert!(job.finish(&room, "executable")?.is_none());
        assert_eq!(
            git_text(&project, &["show", "HEAD:.githooks/pre-commit"])?,
            "#!/bin/sh\nexit 1"
        );
        assert!(fs::metadata(project.join(hook))?.permissions().mode() & 0o111 != 0);
        assert_worktree_removed(&job);
        Ok(())
    }

    #[test]
    fn sealed_numstat_counts_each_files_lines_against_the_base() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "counted")?;
        fs::write(job.path.join("new.txt"), "a\nb\n")?;
        fs::write(job.path.join("blob.bin"), [0u8, 1, 2, 0])?;
        let head = job.seal("counted", &[".".into()])?;
        let mut files = sealed_numstat(&room, "counted", &head)?;
        files.sort_by(|a, b| a.path.cmp(&b.path));
        let file = |path: &str, added, removed| ChangedFile {
            path: path.into(),
            added,
            removed,
        };
        assert_eq!(
            files,
            [
                file("blob.bin", None, None),
                file("new.txt", Some(2), Some(0))
            ]
        );
        assert!(sealed_numstat(&room, "missing", &head).is_err());
        assert!(sealed_numstat(&room, "counted", "HEAD").is_err());
        assert!(sealed_numstat(&room, "../counted", &head).is_err());
        assert_eq!(
            parse_numstat(b"1\t2\ta b.rs\0-\t-\timg.png\0"),
            [
                file("a b.rs", Some(1), Some(2)),
                file("img.png", None, None)
            ]
        );
        Ok(())
    }

    #[test]
    fn refuses_a_worktree_whose_admin_directory_was_tampered_with() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(project)?;
        let tree = Worktree::create(&room, "admin")?;
        let git_dir = &tree.git_dir;
        tree.verify_admin()?;

        fs::write(
            git_dir.join("config.worktree"),
            "[filter \"x\"]\n\tclean = true\n",
        )?;
        assert!(
            tree.verify_admin()
                .unwrap_err()
                .to_string()
                .contains("per-worktree")
        );
        fs::remove_file(git_dir.join("config.worktree"))?;

        // A repository the job made inside its checkout and staged as a submodule: a plain
        // `git status` would run Git in it, with its own configuration.
        let inner = tree.path.join("inner");
        fs::create_dir(&inner)?;
        // The job's own Git, which finds the repository it made (roomia's names the checkout).
        let job_git = |args: &[&str]| -> Result<()> {
            let output = crate::test_git(&inner)
                .current_dir(&inner)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@localhost")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@localhost")
                .args(args)
                .output()?;
            ensure!(output.status.success(), "git {args:?} failed");
            Ok(())
        };
        job_git(&["init", "-q"])?;
        fs::write(inner.join("f"), "f\n")?;
        job_git(&["add", "f"])?;
        job_git(&["commit", "-qm", "inner"])?;
        job_git(&["config", "filter.x.clean", "false"])?;
        worktree_git(&tree.path, ["add", "inner"])?;
        let refused = |tree: &Worktree| {
            tree.verify_admin()
                .is_err_and(|error| error.to_string().contains("submodule"))
        };
        assert!(refused(&tree));
        worktree_git(&tree.path, ["rm", "-q", "--cached", "-f", "inner"])?;
        tree.verify_admin()?;
        // Not staged, it stays a leftover even inside the declared paths.
        let head = tree.seal("admin", &["inner".into()])?;
        let tree_of = |head: &str| git_text(&tree.path, &["ls-tree", "-r", head]);
        assert!(!tree_of(&head)?.contains("inner"));
        // In place of a tracked file, roomia's own `git add -u` records a link: taken out again.
        fs::remove_file(tree.path.join("seed"))?;
        fs::rename(&inner, tree.path.join("seed"))?;
        let error = tree.seal("admin", &[]).unwrap_err().to_string();
        assert!(
            error.contains("replaced seed with a Git repository"),
            "{error}"
        );
        assert!(!tree_of("HEAD")?.contains("160000"));
        tree.verify_admin()?;
        // A `.gitmodules` that would hide a link, and a `.git` file redirected by the job:
        // roomia's own Git still names the checkout's admin folder.
        fs::write(
            tree.path.join(".gitmodules"),
            "[submodule \"x\"]\n\tpath = x\n",
        )?;
        assert!(refused(&tree));
        fs::remove_file(tree.path.join(".gitmodules"))?;
        let link = fs::read_to_string(tree.path.join(".git"))?;
        fs::write(tree.path.join(".git"), "gitdir: /elsewhere\n")?;
        assert_eq!(
            Path::new(&git_text(&tree.path, &["rev-parse", "--absolute-git-dir"])?),
            git_dir
        );
        assert!(tree.verify_admin().is_err());
        fs::write(tree.path.join(".git"), link)?;
        // A link the job committed itself.
        worktree_git(&tree.path, ["add", "seed"])?;
        worktree_git(&tree.path, ["commit", "-qm", "link"])?;
        worktree_git(&tree.path, ["rm", "-q", "--cached", "-f", "seed"])?;
        assert!(refused(&tree));

        fs::write(git_dir.join("commondir"), "/elsewhere\n")?;
        assert!(tree.verify_admin().is_err());
        Ok(())
    }

    #[test]
    fn job_objects_stay_private_until_integration() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "private")?;
        let other = Worktree::create(&room, "other")?;
        let base = git_text(&project, &["rev-parse", "HEAD"])?;
        assert_eq!(git_text(&project, &["rev-parse", &job.base_ref])?, base);
        assert_eq!(
            git_text(&job.path, &["show", "HEAD:seed"])?,
            "shared object"
        );
        let before = job.snapshot()?;
        fs::write(job.path.join("result"), "job object")?;
        worktree_git(&job.path, ["add", "result"])?;
        worktree_git(&job.path, ["commit", "-m", "private commit"])?;
        let head = git_text(&job.path, &["rev-parse", "HEAD"])?;
        assert!(worktree_git(&project, ["cat-file", "-e", &head]).is_err());
        assert!(worktree_git(&other.path, ["cat-file", "-e", &head]).is_err());
        assert_eq!(job.report(&before)?.changes.as_deref(), Some("result"));
        assert!(job.finish(&room, "private")?.is_none());
        assert!(!job.path.exists());
        assert!(!job.common_git_dir.exists());
        assert!(worktree_git(&project, ["show-ref", "--verify", &job.base_ref]).is_err());
        assert_eq!(git_text(&project, &["rev-parse", "HEAD"])?, head);
        assert_eq!(git_text(&project, &["show", "HEAD:result"])?, "job object");
        assert_eq!(git_text(&other.path, &["rev-parse", "HEAD"])?, base);
        other.remove(&base, &[])?;
        Ok(())
    }

    #[test]
    fn missing_job_object_blocks_merge_and_keeps_checkout() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "missing-object")?;
        fs::write(job.path.join("result"), "job object")?;
        worktree_git(&job.path, ["add", "result"])?;
        worktree_git(&job.path, ["commit", "-m", "private commit"])?;
        let blob = git_text(&job.path, &["rev-parse", "HEAD:result"])?;
        let (prefix, suffix) = blob.split_at(2);
        fs::remove_file(job.common_git_dir.join("objects").join(prefix).join(suffix))?;
        let error = job.finish(&room, "missing-object").unwrap_err().to_string();
        assert!(error.contains("incomplete Git objects"), "{error}");
        assert_eq!(git_text(&project, &["rev-parse", "HEAD"])?, job.base);
        assert_eq!(fs::read_to_string(job.path.join("result"))?, "job object");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn refuses_modified_job_alternates_and_object_symlinks() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "alternates")?;
        let objects = job.common_git_dir.join("objects");
        let alternates = objects.join("info/alternates");
        fs::write(&alternates, b"/elsewhere\n")?;
        assert!(
            job.verify_objects()
                .unwrap_err()
                .to_string()
                .contains("alternates")
        );
        fs::write(&alternates, &job.alternates)?;
        std::os::unix::fs::symlink(&job.shared_objects, objects.join("00"))?;
        assert!(
            job.verify_objects()
                .unwrap_err()
                .to_string()
                .contains("invalid job object")
        );
        Ok(())
    }

    #[test]
    fn cleanup_preserves_nested_git_files_and_directories_even_when_status_is_clean() -> Result<()>
    {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(project)?;
        let job = Worktree::create(&room, "nested-git")?;
        let nested = job.path.join("subdir/.git");
        fs::create_dir(nested.parent().unwrap())?;
        fs::write(&nested, "user data")?;
        // The empty outbox is the only ignored entry; cleanup drops it before its own check.
        job.drop_empty_outbox();
        assert!(status(&job.path, true)?.is_empty());
        let warning = job.finish(&room, "nested-git")?.unwrap();
        assert!(warning.contains("nested Git metadata"), "{warning}");
        assert_eq!(fs::read_to_string(&nested)?, "user data");
        fs::remove_file(&nested)?;
        fs::create_dir(&nested)?;
        fs::write(nested.join("keep"), "user data")?;
        assert!(status(&job.path, true)?.is_empty());
        let warning = job.finish(&room, "nested-git")?.unwrap();
        assert!(warning.contains("nested Git metadata"), "{warning}");
        assert_eq!(fs::read_to_string(nested.join("keep"))?, "user data");
        Ok(())
    }

    /// The commit arrives after the caller looked at the head, while it copies deliverables.
    #[test]
    fn cleanup_keeps_a_commit_made_after_the_one_that_landed() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(project)?;
        let job = Worktree::create(&room, "newer")?;
        let landed = commit_file(&job.path, "result", "landed")?;
        let later = commit_file(&job.path, "result", "later")?;

        let warning = job
            .cleanup_with_deliverables(&landed, &[])
            .expect("the checkout stays");
        assert!(
            warning.contains("newer than the one that landed"),
            "{warning}"
        );
        assert_worktree_retained(&job, &later)?;

        // One that came right before the checkout went is still in the private Git directory.
        job.remove(&later, &[])?;
        assert!(!job.path.exists());
        assert!(job.remove_state(&landed).is_err());
        assert_eq!(job.branch_head()?, later);

        job.remove_state(&later)?;
        assert_worktree_removed(&job);
        Ok(())
    }

    #[test]
    fn cleanup_keeps_unharvested_notes_and_untracked_files() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        commit_file(&project, ".gitignore", "scratch/\n")?;
        let room = Room::init(project)?;
        let job = Worktree::create(&room, "kept-files")?;
        let outbox = job.path.join(OUTBOX).join("note.md");
        let untracked = job.path.join("keep");
        let scratch = job.path.join("scratch");
        fs::write(&outbox, "note")?;
        fs::write(&untracked, "work")?;
        fs::create_dir(&scratch)?;
        fs::write(scratch.join("generated"), "fixture")?;

        let warning = job.cleanup().expect("the checkout still has files");
        assert!(
            warning.contains("files remain in the job worktree"),
            "{warning}"
        );
        assert!(!scratch.exists());
        assert_eq!(fs::read_to_string(outbox)?, "note");
        assert_eq!(fs::read_to_string(untracked)?, "work");
        Ok(())
    }

    #[test]
    fn checks_the_actual_nested_room_path_for_tracked_files() -> Result<()> {
        let (dir, project) = worktree_project()?;
        let nested = Room::init_with_workspace(project.join("ops/desk[1]"), Some(&project))?;
        worktree_git(
            &project,
            ["--literal-pathspecs", "add", "ops/desk[1]/board.md"],
        )?;
        worktree_git(&project, ["commit", "-m", "tracked room"])?;
        let Err(error) = Worktree::create(&nested, "tracked-room") else {
            panic!("created a worktree with a tracked room directory");
        };
        assert!(
            error.to_string().replace('\\', "/").contains("ops/desk[1]"),
            "{error}"
        );

        fs::create_dir(project.join(".roomia"))?;
        fs::write(project.join(".roomia/other"), "unrelated tracked file")?;
        worktree_git(&project, ["add", "-f", ".roomia/other"])?;
        worktree_git(&project, ["commit", "-m", "unrelated tracked directory"])?;
        for path in [project.join("ops/desk2"), dir.path().join("external-room")] {
            let room = Room::init_with_workspace(path, Some(&project))?;
            let job = Worktree::create(&room, "untracked-room")?;
            assert!(job.path.join(".roomia/other").is_file());
            job.remove(&job.base, &[])?;
        }
        Ok(())
    }

    fn room_head(project: &Path) -> Result<String> {
        git_text(project, &["rev-parse", "HEAD"])
    }

    #[cfg(unix)]
    #[test]
    fn seal_refuses_each_tamper_case() -> Result<()> {
        type Tamper = fn(&Worktree) -> Result<()>;
        let cases: [(&str, Tamper, &str); 9] = [
            (
                "config",
                |job| Ok(fs::write(job.git_dir.join("config.worktree"), "[core]\n")?),
                "per-worktree Git configuration",
            ),
            (
                "commondir",
                |job| {
                    let other = job.shared_git_dir.to_str().unwrap();
                    Ok(fs::write(job.git_dir.join("commondir"), other)?)
                },
                "changed the common Git directory",
            ),
            (
                "gitfile",
                |job| Ok(fs::write(job.path.join(".git"), "gitdir: /elsewhere\n")?),
                "changed the .git file",
            ),
            (
                "alternates",
                |job| {
                    let alternates = job.common_git_dir.join("objects/info/alternates");
                    Ok(fs::write(alternates, "/elsewhere\n")?)
                },
                "alternates",
            ),
            (
                "symlink",
                |job| {
                    let link = job.common_git_dir.join("objects/00");
                    Ok(std::os::unix::fs::symlink(&job.shared_objects, link)?)
                },
                "invalid job object",
            ),
            (
                "branch",
                |job| {
                    worktree_git(&job.path, ["switch", "-q", "-c", "elsewhere"])?;
                    Ok(())
                },
                "the job changed branches",
            ),
            (
                "operation",
                |job| Ok(fs::write(job.git_dir.join("MERGE_HEAD"), &job.base)?),
                "a Git operation is in progress",
            ),
            (
                "hidden",
                |job| {
                    worktree_git(&job.path, ["update-index", "--skip-worktree", "seed"])?;
                    Ok(())
                },
                "skip-worktree",
            ),
            (
                "history",
                |job| {
                    let tree = git_text(&job.path, &["write-tree"])?;
                    let root = git_text(&job.path, &["commit-tree", &tree, "-m", "new root"])?;
                    worktree_git(&job.path, ["reset", "-q", "--soft", &root])?;
                    Ok(())
                },
                "no longer descends from its starting commit",
            ),
        ];
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        for (id, tamper, expected) in cases {
            let job = Worktree::create(&room, id)?;
            fs::write(job.path.join("result"), "uncommitted job work")?;
            tamper(&job)?;
            let error = format!("{:#}", job.seal(id, &[]).unwrap_err());
            assert!(error.contains(expected), "{id}: {error}");
            assert_eq!(
                fs::read_to_string(job.path.join("result"))?,
                "uncommitted job work"
            );
            assert_eq!(room_head(&project)?, job.base);
        }
        Ok(())
    }

    #[test]
    fn candidate_lists_conflicting_paths_without_touching_either_checkout() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "conflict-paths")?;
        fs::write(job.path.join("seed"), "job edit\n")?;
        fs::write(job.path.join("other"), "job other\n")?;
        fs::write(job.path.join("clean"), "job only\n")?;
        let head = job.seal("conflict-paths", &[".".into()])?;
        assert_eq!(job.seal("conflict-paths", &[".".into()])?, head);
        commit_file(&project, "seed", "room edit\n")?;
        let current = commit_file(&project, "other", "room other\n")?;

        let candidate = job.candidate(&current)?;
        assert_eq!(
            candidate,
            Candidate::Conflict(vec!["other".into(), "seed".into()])
        );
        assert!(!job.shared_git_dir.join("MERGE_HEAD").exists());
        assert!(!job.git_dir.join("MERGE_HEAD").exists());
        assert_eq!(room_head(&project)?, current);
        assert_eq!(fs::read_to_string(project.join("seed"))?, "room edit\n");
        assert!(dirty_tracked(&project)?.is_empty());
        assert!(!project.join("clean").exists());
        assert!(matches!(
            job.land(&room, &candidate),
            Err(LandError::Conflict(paths)) if paths.len() == 2
        ));
        assert_eq!(room_head(&project)?, current);
        assert_worktree_retained(&job, &head)?;
        Ok(())
    }

    #[test]
    fn land_refuses_when_the_room_branch_moved_after_the_candidate() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "moved")?;
        fs::write(job.path.join("result"), "job work")?;
        let head = job.seal("moved", &[".".into()])?;
        let current = room_head(&project)?;
        let candidate = job.candidate(&current)?;
        assert_eq!(candidate, Candidate::FastForward(head.clone()));
        assert_eq!(job.changed_paths(&head)?, [PathBuf::from("result")]);

        let moved = commit_file(&project, "room-result", "room work")?;
        match job.land(&room, &candidate) {
            Err(LandError::HeadMoved(at)) => assert_eq!(at, moved),
            other => panic!("{other:?}"),
        }
        assert_eq!(room_head(&project)?, moved);

        let merge = job.candidate(&moved)?;
        assert!(matches!(merge, Candidate::Merge(_)), "{merge:?}");
        let again = commit_file(&project, "room-more", "more room work")?;
        match job.land(&room, &merge) {
            Err(LandError::HeadMoved(at)) => assert_eq!(at, again),
            other => panic!("{other:?}"),
        }
        assert_eq!(room_head(&project)?, again);
        assert!(!project.join("result").exists());

        let merge = job.candidate(&again)?;
        let landed = job.land(&room, &merge)?;
        assert_eq!(landed.from, again);
        assert_eq!(Some(landed.to.as_str()), merge.commit());
        assert_eq!(room_head(&project)?, landed.to);
        assert_eq!(
            git_text(&project, &["show", "-s", "--format=%P", "HEAD"])?,
            format!("{again} {head}")
        );
        assert_eq!(fs::read_to_string(project.join("result"))?, "job work");
        // Landing again changes nothing.
        assert_eq!(job.land(&room, &Candidate::UpToDate)?.to, landed.to);
        assert!(job.cleanup().is_none());
        assert_worktree_removed(&job);
        Ok(())
    }

    #[test]
    fn fast_forward_refuses_a_room_branch_reset_below_the_job_start() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let older = room_head(&project)?;
        let base = commit_file(&project, "room-result", "room work")?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "reset")?;
        fs::write(job.path.join("result"), "job work")?;
        let head = job.seal("reset", &[".".into()])?;
        let candidate = job.candidate(&base)?;
        assert_eq!(candidate, Candidate::FastForward(head));
        worktree_git(&project, ["reset", "-q", "--hard", &older])?;
        match job.land(&room, &candidate) {
            Err(LandError::HeadMoved(at)) => assert_eq!(at, older),
            other => panic!("{other:?}"),
        }
        assert_eq!(room_head(&project)?, older);
        assert!(!project.join("room-result").exists());
        Ok(())
    }

    #[test]
    fn fast_forward_refuses_a_room_branch_reset_below_the_tested_parent() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "reset-parent")?;
        let older = commit_file(&project, "first", "kept")?;
        let tested = commit_file(&project, "second", "discarded")?;
        let repo = project.to_str().context("utf-8 test path")?;
        worktree_git(
            &job.path,
            ["fetch", "-q", "--no-write-fetch-head", "--", repo, &tested],
        )?;
        worktree_git(&job.path, ["merge", "-q", "--ff-only", &tested])?;
        fs::write(job.path.join("result"), "job work")?;
        let head = job.seal("reset-parent", &[".".into()])?;
        let candidate = job.candidate(&tested)?;
        assert_eq!(candidate, Candidate::FastForward(head.clone()));

        worktree_git(&project, ["reset", "-q", "--hard", &older])?;
        match job.land_on(&room, &candidate, Some(&tested)) {
            Err(LandError::HeadMoved(at)) => assert_eq!(at, older),
            other => panic!("{other:?}"),
        }
        assert_eq!(room_head(&project)?, older);
        assert!(!project.join("second").exists());
        assert!(!project.join("result").exists());

        worktree_git(&project, ["reset", "-q", "--hard", &tested])?;
        let landed = job.land_with_deliverables(&room, &candidate, Some(&tested), &[], None)?;
        assert_eq!(landed.from, tested);
        assert_eq!(landed.to, head);
        assert_eq!(room_head(&project)?, head);
        Ok(())
    }

    #[test]
    fn landing_keeps_unrelated_dirty_and_staged_edits() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        commit_file(&project, "notes", "committed notes\n")?;
        commit_file(&project, "staged", "old\n")?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "disjoint")?;
        fs::write(job.path.join("seed"), "job seed")?;
        fs::write(job.path.join("result"), "job work")?;
        let head = job.seal("disjoint", &[".".into()])?;
        let current = commit_file(&project, "room-result", "room work")?;

        let dirty: &[u8] = b"local edit\r\nwithout a final newline \xff";
        fs::write(project.join("notes"), dirty)?;
        fs::write(project.join("staged"), "staged edit\n")?;
        worktree_git(&project, ["add", "--", "staged"])?;
        fs::write(project.join("scratch"), "untracked room file")?;
        // The direct path keeps the strict rule.
        let error = job.finish(&room, "disjoint").unwrap_err().to_string();
        assert!(
            error.contains("the room checkout has uncommitted changes"),
            "{error}"
        );
        assert_eq!(room_head(&project)?, current);

        let candidate = job.candidate(&current)?;
        assert!(matches!(candidate, Candidate::Merge(_)), "{candidate:?}");
        let landed = job.land(&room, &candidate)?;
        assert_eq!(room_head(&project)?, landed.to);
        assert_eq!(
            git_text(&project, &["show", "-s", "--format=%P", "HEAD"])?,
            format!("{current} {head}")
        );
        assert_eq!(fs::read(project.join("notes"))?, dirty);
        assert_eq!(
            git_text(&project, &["diff", "--cached", "--name-only"])?,
            "staged"
        );
        assert_eq!(fs::read_to_string(project.join("staged"))?, "staged edit\n");
        assert_eq!(git_text(&project, &["show", "HEAD:staged"])?, "old");
        assert_eq!(fs::read_to_string(project.join("seed"))?, "job seed");
        assert_eq!(fs::read_to_string(project.join("result"))?, "job work");
        assert_eq!(
            fs::read_to_string(project.join("scratch"))?,
            "untracked room file"
        );
        assert!(job.cleanup().is_none());
        Ok(())
    }

    #[test]
    fn dirty_or_staged_landed_paths_block_with_main_dirty() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "dirty")?;
        fs::write(job.path.join("seed"), "job seed")?;
        fs::write(job.path.join("result"), "job work")?;
        let head = job.seal("dirty", &[".".into()])?;
        let current = room_head(&project)?;
        let candidate = job.candidate(&current)?;

        fs::write(project.join("seed"), "room edit")?;
        match job.land(&room, &candidate) {
            Err(LandError::MainDirty(paths)) => assert_eq!(paths, ["seed"]),
            other => panic!("{other:?}"),
        }
        assert_eq!(fs::read_to_string(project.join("seed"))?, "room edit");
        assert_eq!(room_head(&project)?, current);
        assert_eq!(job.main_dirty_paths()?, ["seed"]);

        worktree_git(&project, ["add", "--", "seed"])?;
        let error = job.land(&room, &candidate).unwrap_err();
        assert!(matches!(&error, LandError::MainDirty(paths) if paths == &["seed"]));
        assert!(error.to_string().contains("seed"), "{error}");
        assert_eq!(room_head(&project)?, current);

        worktree_git(&project, ["reset", "-q", "--hard"])?;
        job.land(&room, &candidate)?;
        assert_eq!(room_head(&project)?, head);
        assert!(job.cleanup().is_none());
        Ok(())
    }

    #[test]
    fn the_outbox_is_excluded_through_git_path_and_harvested_before_the_seal() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let vault = crate::vault::Vault::init(room.path(), &project)?;
        let job = Worktree::create(&room, "outbox")?;
        assert!(
            job.path.join(".git").is_file(),
            "a worktree has a .git file"
        );
        assert!(job.path.join(OUTBOX).is_dir());
        let exclude = job.path.join(git_text(
            &job.path,
            &["rev-parse", "--git-path", "info/exclude"],
        )?);
        let listed = fs::read_to_string(&exclude)?;
        assert_eq!(listed.matches("/.roomia-outbox/").count(), 1, "{listed}");
        // Preparing again does not repeat the line.
        prepare_outbox(&job.path)?;
        assert_eq!(fs::read_to_string(&exclude)?, listed);

        // Even unharvested, the excluded outbox never reaches the job commit.
        fs::write(job.path.join(OUTBOX).join("seed.md"), "note")?;
        fs::write(job.path.join("work"), "job work")?;
        let head = job.seal("outbox", &[".".into()])?;
        let tree = git_text(&job.path, &["ls-tree", "-r", "--name-only", &head])?;
        assert!(tree.lines().any(|path| path == "work"), "{tree}");
        assert!(!tree.contains(OUTBOX), "{tree}");

        // Harvested before the next seal: moved into the drafts, the checkout outbox empty.
        fs::write(job.path.join(OUTBOX).join("other.md"), "note")?;
        let taken = vault.harvest_outbox("outbox", &job.path)?;
        assert_eq!(taken, ["other.md", "seed.md"]);
        assert_eq!(fs::read_dir(job.path.join(OUTBOX))?.count(), 0);
        assert!(vault.root().join(".drafts/outbox/outbox/seed.md").is_file());
        let head = job.seal("outbox", &[".".into()])?;
        let tree = git_text(&job.path, &["ls-tree", "-r", "--name-only", &head])?;
        assert!(!tree.contains(OUTBOX), "{tree}");
        Ok(())
    }

    #[test]
    fn sealing_a_tree_without_files_and_only_a_report_is_no_change() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let project = roomia_platform::fs::canonicalize(dir.path())?.join("project");
        fs::create_dir(&project)?;
        worktree_git(&project, ["init", "-q", "-b", "main"])?;
        worktree_git(&project, ["commit", "-q", "--allow-empty", "-m", "base"])?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "empty-tree")?;
        fs::create_dir_all(job.path.join("deliverables"))?;
        fs::write(job.path.join("deliverables/report.md"), "report")?;

        assert_eq!(job.seal("empty-tree", &[])?, job.base);
        assert_eq!(
            fs::read_to_string(job.path.join("deliverables/report.md"))?,
            "report"
        );
        Ok(())
    }

    #[test]
    fn untracked_files_where_the_landing_adds_paths_are_refused() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "untracked")?;
        fs::write(job.path.join("new"), "job file")?;
        fs::create_dir(job.path.join("dir"))?;
        fs::write(job.path.join("dir/inner"), "job inner")?;
        fs::write(job.path.join("build.log"), "job log")?;
        let head = job.seal("untracked", &[".".into()])?;
        let candidate = job.candidate(&room_head(&project)?)?;
        let blocked = |expected: &[&str]| -> Result<()> {
            match job.land(&room, &candidate) {
                Err(LandError::Untracked(paths)) => assert_eq!(paths, expected),
                other => panic!("{other:?}"),
            }
            assert_eq!(room_head(&project)?, job.base);
            Ok(())
        };

        fs::write(project.join("new"), "room scratch")?;
        blocked(&["new"])?;
        assert_eq!(fs::read_to_string(project.join("new"))?, "room scratch");
        fs::remove_file(project.join("new"))?;

        fs::write(project.join("dir"), "room file where a directory lands")?;
        blocked(&["dir"])?;
        fs::remove_file(project.join("dir"))?;

        fs::create_dir(project.join("dir"))?;
        fs::write(project.join("dir/inner"), "room inner")?;
        fs::write(project.join("dir/unrelated"), "room file next to it")?;
        blocked(&["dir/inner"])?;
        fs::remove_file(project.join("dir/inner"))?;

        fs::write(project.join(".git/info/exclude"), "*.log\n")?;
        fs::write(project.join("build.log"), "ignored room log")?;
        blocked(&["build.log"])?;
        fs::remove_file(project.join("build.log"))?;

        job.land(&room, &candidate)?;
        assert_eq!(room_head(&project)?, head);
        assert_eq!(
            fs::read_to_string(project.join("dir/unrelated"))?,
            "room file next to it"
        );
        assert!(job.cleanup().is_none());
        Ok(())
    }

    #[test]
    fn declared_paths_scope_the_auto_commit_and_keep_the_rest() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "scoped")?;
        // A tracked edit is always committed.
        fs::write(job.path.join("seed"), "job edit\n")?;
        // A new file inside the declared path is committed.
        fs::create_dir(job.path.join("src"))?;
        fs::write(job.path.join("src/new.rs"), "pub fn f() {}\n")?;
        // Undeclared leftovers stay untracked.
        fs::write(job.path.join("stray.rs"), "pub fn stray() {}\n")?;
        fs::create_dir(job.path.join("other"))?;
        fs::write(job.path.join("other/skip"), "skip\n")?;
        // A staged addition outside the declared paths is unstaged and kept too.
        fs::write(job.path.join("staged-out"), "staged\n")?;
        worktree_git(&job.path, ["add", "--", "staged-out"])?;

        let paths = vec!["src".to_owned()];
        let head = job.seal("scoped", &paths)?;
        // Sealing again is idempotent and still accepts the kept leftovers.
        assert_eq!(job.seal("scoped", &paths)?, head);

        let mut changed = job.sealed_paths(&head)?;
        changed.sort();
        assert_eq!(
            changed,
            [PathBuf::from("seed"), PathBuf::from("src/new.rs")]
        );
        let mut kept = job.untracked_files()?;
        kept.sort();
        assert_eq!(
            kept,
            [
                PathBuf::from("other/skip"),
                PathBuf::from("staged-out"),
                PathBuf::from("stray.rs"),
            ]
        );
        assert!(only_untracked(&job.path)?);

        let candidate = job.candidate(&room_head(&project)?)?;
        let error = job.land(&room, &candidate).unwrap_err().to_string();
        assert!(error.contains("Commit the remaining job files"), "{error}");
        assert!(error.contains("stray.rs"), "{error}");
        assert!(!project.join("src/new.rs").exists());

        worktree_git(
            &job.path,
            ["add", "--", "stray.rs", "other/skip", "staged-out"],
        )?;
        job.commit_index(&chair_subject("scoped", true))?;
        let candidate = job.candidate(&room_head(&project)?)?;
        job.land(&room, &candidate)?;
        assert_eq!(fs::read_to_string(project.join("seed"))?, "job edit\n");
        assert_eq!(
            fs::read_to_string(project.join("src/new.rs"))?,
            "pub fn f() {}\n"
        );
        assert_eq!(
            fs::read_to_string(project.join("stray.rs"))?,
            "pub fn stray() {}\n"
        );
        assert_eq!(fs::read_to_string(project.join("staged-out"))?, "staged\n");
        assert_eq!(fs::read_to_string(project.join("other/skip"))?, "skip\n");
        assert!(job.cleanup().is_none());
        Ok(())
    }

    #[test]
    fn declared_paths_accept_files_and_skip_unusable_entries() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "files")?;
        fs::write(job.path.join("exact.txt"), "exact\n")?;
        fs::write(job.path.join("exact.txt.bak"), "near miss\n")?;
        fs::write(job.path.join("outside.txt"), "outside\n")?;

        let paths = vec![
            "exact.txt".to_owned(),
            "../escape".to_owned(),
            String::new(),
        ];
        let head = job.seal("files", &paths)?;
        let mut changed = job.sealed_paths(&head)?;
        changed.sort();
        assert_eq!(changed, [PathBuf::from("exact.txt")]);
        let mut kept = job.untracked_files()?;
        kept.sort();
        assert_eq!(
            kept,
            [PathBuf::from("exact.txt.bak"), PathBuf::from("outside.txt"),]
        );
        Ok(())
    }

    fn write_job_record(room: &Room, id: &str, access: serde_json::Value) -> Result<()> {
        let jobs = room.path().join("jobs");
        fs::create_dir_all(&jobs)?;
        fs::write(
            jobs.join(format!("{id}.json")),
            serde_json::to_vec(&serde_json::json!({
                "id": id,
                "chair": 1,
                "agent": "codex",
                "task": "fixture",
                "started": "2026-12-01T00:00:00Z",
                "status": "running",
                "pid": process::id(),
                "access": access
            }))?,
        )?;
        Ok(())
    }

    fn write_file(root: &Path, name: &str) -> Result<()> {
        let path = root.join(name);
        fs::create_dir_all(path.parent().context("no parent folder")?)?;
        fs::write(path, format!("{name}\n"))?;
        Ok(())
    }

    fn sorted_changes(job: &Worktree, head: &str) -> Result<Vec<String>> {
        let mut changed: Vec<String> = job
            .sealed_paths(head)?
            .iter()
            .map(|path| path.display().to_string())
            .collect();
        changed.sort();
        Ok(changed)
    }

    #[test]
    fn declared_access_commits_new_files_on_every_seal() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        commit_file(&project, ".gitignore", "*.log\n")?;
        let room = Room::init(&project)?;
        write_job_record(
            &room,
            "access",
            serde_json::json!({
                "edit": ["src/", "one.rs", "plain"],
                "move": ["moved/"],
                "shared": ["lib/mod.rs"],
                "read": ["docs/"]
            }),
        )?;
        let job = Worktree::create(&room, "access")?;
        for name in [
            "src/deep/new.rs",
            "src/build.log",
            "one.rs",
            "one.rs.bak",
            "plain/inner.rs",
            "lib/mod.rs",
            "docs/read.md",
            "named/in-paths.rs",
            "stray.rs",
        ] {
            write_file(&job.path, name)?;
        }
        // A rename into a declared folder stays staged.
        fs::create_dir(job.path.join("moved"))?;
        worktree_git(&job.path, ["mv", "seed", "moved/seed"])?;

        let paths = vec!["named".to_owned()];
        let head = job.seal("access", &paths)?;
        assert_eq!(
            sorted_changes(&job, &head)?,
            [
                "lib/mod.rs",
                "moved/seed",
                "named/in-paths.rs",
                "one.rs",
                "seed",
                "src/deep/new.rs",
            ]
        );

        // Sent back: a later process loads the checkout and seals the new round.
        let job = Worktree::load(&room, "access")?;
        write_file(&job.path, "src/later.rs")?;
        write_file(&job.path, "later-stray.rs")?;
        let head = job.seal("access", &paths)?;
        assert!(sorted_changes(&job, &head)?.contains(&"src/later.rs".to_owned()));
        let mut kept = job.untracked_files()?;
        kept.sort();
        assert_eq!(
            kept,
            [
                "docs/read.md",
                "later-stray.rs",
                "one.rs.bak",
                "plain/inner.rs",
                "stray.rs",
            ]
            .map(PathBuf::from)
        );
        assert!(job.path.join("src/build.log").exists());

        let review = job.review_diff(job.review_base(), &head)?;
        for name in &kept {
            let line = format!("# {name:?}: outside the declared paths");
            assert!(review.contains(&line), "{review}");
        }
        assert!(!review.contains("build.log"), "{review}");
        Ok(())
    }

    #[test]
    fn saved_worktree_loads_and_refuses_changed_alternates() -> Result<()> {
        let (dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "saved")?;
        let record = job.record_path();
        assert!(record.is_file());
        assert_eq!(
            job_checkout(&room, "saved").as_deref(),
            Some(job.path.as_path())
        );
        assert_eq!(job_checkout(&room, "missing"), None);
        let head = commit_file(&job.path, "result", "job work")?;
        let loaded = Worktree::load(&room, "saved")?;
        assert_eq!(serde_json::to_value(&loaded)?, serde_json::to_value(&job)?);
        let copy = dir.path().join("copy.json");
        job.save(&copy)?;
        assert_eq!(fs::read(&copy)?, fs::read(&record)?);
        let refused = |expected: &str| {
            let Err(error) = Worktree::load(&room, "saved") else {
                panic!("loaded a changed worktree, expected {expected}");
            };
            let error = format!("{error:#}");
            assert!(error.contains(expected), "{error}");
        };

        let alternates = job.common_git_dir.join("objects/info/alternates");
        fs::write(&alternates, b"/elsewhere\n")?;
        refused("alternates");
        // A record rewritten to match the changed file is refused too.
        let elsewhere = dir.path().join("elsewhere/objects");
        fs::create_dir_all(&elsewhere)?;
        let changed = format!("{}\n", elsewhere.display()).into_bytes();
        fs::write(&alternates, &changed)?;
        let mut value: serde_json::Value = serde_json::from_slice(&fs::read(&record)?)?;
        value["alternates"] = serde_json::to_value(&changed)?;
        fs::write(&record, serde_json::to_vec(&value)?)?;
        refused("alternates");
        fs::write(&alternates, &job.alternates)?;
        fs::copy(&copy, &record)?;

        let mut value: serde_json::Value = serde_json::from_slice(&fs::read(&record)?)?;
        value["target"] = "refs/heads/other".into();
        value["id"] = "other".into();
        fs::write(&record, serde_json::to_vec(&value)?)?;
        refused("does not belong to job saved");
        fs::copy(&copy, &record)?;

        worktree_git(&project, ["update-ref", "-d", &job.base_ref])?;
        refused("no longer pins");
        worktree_git(&project, ["update-ref", &job.base_ref, &job.base])?;

        let loaded = Worktree::load(&room, "saved")?;
        assert!(loaded.finish(&room, "saved")?.is_none());
        assert_eq!(room_head(&project)?, head);
        assert_worktree_removed(&job);
        assert!(!record.exists());
        refused("no worktree record");
        Ok(())
    }

    #[test]
    fn integration_checkout_keeps_ignored_build_output_and_drops_other_files() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        commit_file(&project, ".gitignore", "target/\n")?;
        let first = commit_file(&project, "src", "one")?;
        let room = Room::init(&project)?;
        let checkout = integration_checkout(&room)?;
        let path = checkout.path().to_owned();
        assert!(!path.starts_with(&project));
        checkout.checkout(&first)?;
        assert_eq!(fs::read_to_string(path.join("src"))?, "one");
        assert!(!path.join(".git").exists());

        fs::create_dir(path.join("target"))?;
        fs::write(path.join("target/cache"), "build output")?;
        fs::write(path.join("stray"), "test output")?;
        fs::write(path.join("src"), "edited by a test")?;
        worktree_git(&path, ["init", "-q", "nested"])?;
        let second = commit_file(&project, "added", "two")?;
        drop(checkout);

        let checkout = integration_checkout(&room)?;
        assert_eq!(checkout.path(), path);
        checkout.checkout(&second)?;
        assert_eq!(
            fs::read_to_string(path.join("target/cache"))?,
            "build output"
        );
        assert!(!path.join("stray").exists());
        assert!(!path.join("nested").exists());
        assert_eq!(fs::read_to_string(path.join("src"))?, "one");
        assert_eq!(fs::read_to_string(path.join("added"))?, "two");
        assert!(checkout.git(&["symbolic-ref", "-q", "HEAD"]).is_err());
        assert!(checkout.checkout("not-a-commit").is_err());

        // Back to an older commit: files it lacks go away, build output stays.
        checkout.checkout(&first)?;
        assert!(!path.join("added").exists());
        assert!(path.join("target/cache").is_file());
        assert_eq!(room_head(&project)?, second);
        Ok(())
    }

    #[test]
    fn lists_leftover_worktrees_by_class() -> Result<()> {
        let (dir, project) = worktree_project()?;
        let room = Room::init(&project)?;

        let merged = Worktree::create(&room, "merged")?;
        commit_file(&merged.path, "merged-result", "merged work")?;
        let checkout = merged.path.to_str().unwrap();
        worktree_git(&merged.common_git_dir, ["worktree", "lock", checkout])?;
        assert!(merged.finish(&room, "merged")?.is_some());
        worktree_git(&merged.common_git_dir, ["worktree", "unlock", checkout])?;
        fs::create_dir_all(room.path().join("jobs"))?;
        fs::write(room.path().join("jobs/merged.json"), "{}")?;

        let unmerged = Worktree::create(&room, "unmerged")?;
        commit_file(&unmerged.path, "unmerged-result", "unmerged work")?;
        let unsaved = Worktree::create(&room, "unsaved")?;
        fs::write(unsaved.path.join("draft"), "never committed")?;
        let broken = Worktree::create(&room, "broken")?;
        fs::remove_file(broken.record_path())?;
        let pin = format!(
            "refs/roomia/worktrees/{}-ghost",
            state::path_digest(room.path())
        );
        worktree_git(&project, ["update-ref", &pin, &merged.base])?;
        let other = Room::init_with_workspace(dir.path().join("other-room"), Some(&project))?;
        Worktree::create(&other, "foreign")?;
        drop(integration_checkout(&room)?);

        let leftovers = list_leftovers(&room)?;
        let ids: Vec<_> = leftovers.iter().map(|left| left.id.as_str()).collect();
        assert_eq!(ids, ["broken", "ghost", "merged", "unmerged", "unsaved"]);
        assert!(
            matches!(&leftovers[0].state, LeftoverState::Unreadable(reason) if reason.contains("no worktree record")),
            "{:?}",
            leftovers[0]
        );
        assert_eq!(leftovers[1].state, LeftoverState::PinOnly);
        assert_eq!(leftovers[2].state, LeftoverState::Merged);
        assert!(leftovers[2].job_record);
        assert!(!leftovers[3].job_record);
        assert_eq!(leftovers[2].path, merged.record_path().parent().unwrap());
        assert_eq!(leftovers[3].state, LeftoverState::Unmerged);
        assert_eq!(leftovers[4].state, LeftoverState::Unsaved);

        assert!(Worktree::load(&room, "merged")?.cleanup().is_none());
        assert_worktree_removed(&merged);
        let ids: Vec<_> = list_leftovers(&room)?
            .into_iter()
            .map(|left| left.id)
            .collect();
        assert_eq!(ids, ["broken", "ghost", "unmerged", "unsaved"]);
        Ok(())
    }

    #[test]
    fn cleans_only_merged_accepted_or_orphaned_worktrees() -> Result<()> {
        use crate::adapter::Config;
        use serde_json::json;

        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let jobs = jobs::Jobs::new(&room);
        let recorded = |accepted| {
            jobs.run_sync(
                "codex",
                &Config::default(),
                "edit",
                |id| {
                    let worktree = Worktree::create(&room, id)?;
                    if accepted {
                        commit_file(&worktree.path, "accepted", "accepted work")?;
                        worktree.integrate(&room, id)?;
                    }
                    jobs.enter_merge(id)?;
                    let state = if accepted { "accepted" } else { "blocked" };
                    jobs.record_merge(id, json!({"state": state}))?;
                    jobs.finish_merge(id, accepted, None)?;
                    Ok(worktree)
                },
                |_| json!({"text": "reply"}),
            )
        };
        let accepted = recorded(true)?;
        let blocked = recorded(false)?;
        let orphan = Worktree::create(&room, "orphan")?;
        commit_file(&orphan.path, "orphan-result", "orphan work")?;
        orphan.integrate(&room, "orphan")?;
        let unmerged = Worktree::create(&room, "unmerged")?;
        commit_file(&unmerged.path, "unmerged-result", "unmerged work")?;
        let unsaved = Worktree::create(&room, "unsaved")?;
        fs::write(unsaved.path.join("draft"), "unsaved work")?;

        let leftovers = list_leftovers(&room)?;
        assert_eq!(leftovers.len(), 5);
        for leftover in leftovers {
            assert_eq!(
                leftover.clean(&room)?,
                leftover.id == accepted.id || leftover.id == orphan.id
            );
        }
        assert_worktree_removed(&accepted);
        assert_worktree_removed(&orphan);
        assert!(blocked.path.is_dir());
        assert_eq!(
            fs::read_to_string(unmerged.path.join("unmerged-result"))?,
            "unmerged work"
        );
        assert_eq!(
            fs::read_to_string(unsaved.path.join("draft"))?,
            "unsaved work"
        );
        assert_eq!(
            fs::read_to_string(project.join("orphan-result"))?,
            "orphan work"
        );
        Ok(())
    }

    #[test]
    fn reaps_dead_writers_with_or_without_a_birth_time() -> Result<()> {
        for has_birth in [true, false] {
            let dir = tempfile::tempdir()?;
            let room = Room::init(dir.path())?;
            let workspace = Workspace::lock(&room, Access::Shared)?;
            let dead = workspace.start(&room, "dead")?;
            // A process that runs for about 30 seconds; Windows has no sleep program.
            let mut child = if cfg!(windows) {
                process::Command::new("ping")
                    .args(["-n", "31", "127.0.0.1"])
                    .stdout(process::Stdio::null())
                    .spawn()?
            } else {
                process::Command::new("/bin/sleep").arg("30").spawn()?
            };
            let birth = has_birth.then(|| jobs::process_birth(child.id())).flatten();
            workspace.update(false, |ledger, _| {
                ledger.calls[0].pid = child.id();
                ledger.calls[0].birth = birth;
                Ok(())
            })?;
            child.kill()?;
            child.wait()?;
            fs::write(room.path().join("abandoned"), "")?;
            let live = workspace.start(&room, "live")?;
            fs::write(room.path().join("live"), "")?;
            let report = live.finish()?;
            assert_eq!(report.changes.as_deref(), Some("live"));
            assert!(report.warning.is_none());
            assert_eq!(
                dead.finish().err().unwrap().to_string(),
                "workspace call tracking record is missing"
            );
        }
        Ok(())
    }

    #[test]
    fn reports_ambiguous_intervals_and_keeps_sole_writer_changes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let workspace = Workspace::lock(&room, Access::Shared)?;
        let first = workspace.start(&room, "first")?;
        fs::write(room.path().join("before-peer"), "")?;
        let idle = workspace.start(&room, "idle")?;
        assert!(idle.finish()?.unchanged);

        let second = workspace.start(&room, "second")?;
        fs::write(room.path().join("during-overlap"), "")?;
        let report = second.finish()?;
        assert!(report.changes.is_none());
        assert!(!report.unchanged);
        assert!(report.warning.unwrap().contains("during-overlap"));

        fs::write(room.path().join("after-peer"), "")?;
        let report = first.finish()?;
        assert_eq!(report.changes.as_deref(), Some("after-peer\nbefore-peer"));
        let warning = report.warning.unwrap();
        assert!(warning.contains("another job") && warning.contains("during-overlap"));
        assert!(!warning.contains("idle"));
        assert!(!warning.contains("before-peer"));
        Ok(())
    }

    #[test]
    fn a_huge_ambiguous_interval_gives_a_bounded_warning() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let workspace = Workspace::lock(&room, Access::Shared)?;
        let first = workspace.start(&room, "first")?;
        let second = workspace.start(&room, "second")?;
        let name = "x".repeat(200);
        for n in 0..2_000 {
            fs::write(room.path().join(format!("{name}-{n:04}")), "")?;
        }
        let warning = second.finish()?.warning.unwrap();
        assert!(warning.len() < 2_000, "{} characters", warning.len());
        assert!(warning.contains("2000 paths: "), "{warning}");
        assert!(warning.contains(&format!("{name}-0000")), "{warning}");
        assert!(warning.contains("and 1995 more (see `git -C "), "{warning}");
        assert!(!warning.contains(&format!("{name}-0005")), "{warning}");
        assert!(first.finish()?.warning.unwrap().len() < 2_000);
        Ok(())
    }

    #[test]
    fn edits_to_the_same_file_outside_the_shared_interval_do_not_warn() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let workspace = Workspace::lock(&room, Access::Shared)?;
        let first = workspace.start(&room, "first")?;
        let path = room.path().join("same-path");
        fs::write(&path, "first")?;
        let second = workspace.start(&room, "second")?;
        assert!(first.finish()?.warning.is_none());
        fs::write(&path, "second")?;
        let report = second.finish()?;
        assert_eq!(report.changes.as_deref(), Some("same-path"));
        assert!(report.warning.is_none());
        Ok(())
    }

    #[test]
    fn net_diff_drops_paths_that_were_reverted() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let workspace = Workspace::lock(&room, Access::Shared)?;
        let first = workspace.start(&room, "first")?;
        let temporary = room.path().join("temporary");
        fs::write(&temporary, "")?;
        let peer = workspace.start(&room, "peer")?;
        assert!(peer.finish()?.unchanged);
        fs::remove_file(temporary)?;
        let report = first.finish()?;
        assert!(report.unchanged);
        assert!(report.changes.is_none());
        assert!(report.warning.is_none());
        Ok(())
    }

    #[test]
    fn repeated_job_id_gets_a_new_participant_key() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let workspace = Workspace::lock(&room, Access::Shared)?;
        let first = workspace.start(&room, "same")?;
        let peer = workspace.start(&room, "peer")?;
        let key = first.key.clone();
        fs::write(room.path().join("first"), "")?;
        first.finish()?;
        let second = workspace.start(&room, "same")?;
        assert_ne!(second.key, key);
        assert!(second.finish()?.unchanged);
        peer.finish()?;
        Ok(())
    }

    #[test]
    fn reused_job_id_keeps_the_original_overlap_label() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("workspace");
        fs::create_dir(&root)?;
        let first_room = Room::init_with_workspace(dir.path().join("first-room"), Some(&root))?;
        let second_room = Room::init_with_workspace(dir.path().join("second-room"), Some(&root))?;
        for room in [&first_room, &second_room] {
            let jobs = room.path().join("jobs");
            fs::create_dir(&jobs)?;
            fs::write(
                jobs.join("same.json"),
                serde_json::to_vec(&serde_json::json!({
                    "id": "same",
                    "chair": 1,
                    "agent": "codex",
                    "task": "fixture",
                    "started": "2026-12-01T00:00:00Z",
                    "status": "running",
                    "pid": process::id()
                }))?,
            )?;
        }
        let first_workspace = Workspace::lock(&first_room, Access::Shared)?;
        let second_workspace = Workspace::lock(&second_room, Access::Shared)?;
        let survivor = first_workspace.start(&first_room, "survivor")?;
        let first_peer = first_workspace.start(&first_room, "same")?;
        fs::write(root.join("overlap"), "")?;
        first_peer.finish()?;
        let second_peer = second_workspace.start(&second_room, "same")?;
        assert!(second_peer.finish()?.unchanged);

        let warning = survivor
            .finish()?
            .warning
            .context("missing overlap warning")?;
        assert!(
            warning.contains(first_room.path().to_str().unwrap()),
            "{warning}"
        );
        assert!(
            !warning.contains(second_room.path().to_str().unwrap()),
            "{warning}"
        );
        Ok(())
    }

    #[test]
    fn failed_capture_keeps_baseline_for_surviving_calls() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path().join("room"))?;
        let workspace = Workspace::lock(&room, Access::Shared)?;
        let first = workspace.start(&room, "first")?;
        fs::write(room.path().join("solo"), "")?;
        let second = workspace.start(&room, "second")?;
        fs::write(room.path().join("overlap"), "")?;
        let moved = dir.path().join("moved");
        fs::rename(room.path(), &moved)?;
        let report = second.finish()?;
        assert!(!report.unchanged);
        assert!(report.warning.unwrap().contains("Could not capture"));
        assert!(workspace.start(&room, "failed-to-start").is_err());
        fs::rename(moved, room.path())?;
        let report = first.finish()?;
        assert_eq!(report.changes.as_deref(), Some("solo"));
        assert!(report.warning.unwrap().contains("overlap"));
        Ok(())
    }

    // C13: saving the work of a job stopped at a limit.

    fn saved_files(project: &Path, commit: &str) -> Result<Vec<String>> {
        Ok(
            git_text(project, &["ls-tree", "-r", "--name-only", commit])?
                .lines()
                .map(str::to_owned)
                .collect(),
        )
    }

    fn missing_branch(project: &Path, id: &str) -> bool {
        worktree_git(
            project,
            [
                "rev-parse",
                "--verify",
                "-q",
                &format!("refs/heads/roomia/job/{id}"),
            ],
        )
        .is_err()
    }

    #[test]
    fn save_stop_commits_and_writes_patch() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let room_head = git_text(&project, &["rev-parse", "HEAD"])?;
        let job = Worktree::create(&room, "stop1")?;
        // One commit the agent made itself, one tracked edit and one new file left uncommitted.
        commit_file(&job.path, "first.rs", "fn first() {}\n")?;
        fs::write(job.path.join("seed"), "shared object\nmore\n")?;
        fs::create_dir(job.path.join("src"))?;
        fs::write(job.path.join("src/new.rs"), "pub fn new() {}\n")?;

        let work = job.save_stop_with(&room, "stop1", Duration::ZERO)?;

        assert_eq!(work.files, ["first.rs", "seed", "src/new.rs"]);
        assert_eq!(work.diff_stat, "+4 -1");
        assert_eq!(work.base, room_head);
        assert_eq!(work.worktree, job.path);
        assert_eq!(work.build, Build::Unknown);
        assert!(work.blocked_by_scan.is_empty() && work.nested_git.is_empty());
        assert_eq!(work.branch.as_deref(), Some("roomia/job/stop1"));
        let commit = work.commit.clone().unwrap();
        // The branch is in the project; nothing merged, the room branch did not move.
        assert_eq!(
            git_text(&project, &["rev-parse", "refs/heads/roomia/job/stop1"])?,
            commit
        );
        assert!(saved_branch_at(&room, "stop1", &commit));
        assert_eq!(git_text(&project, &["rev-parse", "HEAD"])?, room_head);
        assert_eq!(git_text(&project, &["remote"])?, "");
        assert_eq!(
            git_text(&project, &["log", "-1", "--format=%an|%s", &commit])?,
            "roomia|Saved at limit (job stop1)"
        );
        assert_eq!(
            saved_files(&project, &commit)?,
            ["first.rs", "seed", "src/new.rs"]
        );
        // The patch holds the whole job on top of its base, in a folder Git ignores.
        let patch = work.patch.clone().unwrap();
        assert_eq!(patch, room.path().join("saved/stop1.patch"));
        let text = fs::read_to_string(&patch)?;
        assert!(text.contains("Subject: [PATCH 1/2] first.rs"), "{text}");
        assert!(text.contains("Saved at limit (job stop1)"), "{text}");
        assert!(text.contains("+pub fn new() {}"), "{text}");
        assert_eq!(
            fs::read_to_string(room.path().join("saved/.gitignore"))?,
            "*\n"
        );
        worktree_git(
            &project,
            [
                OsStr::new("check-ignore"),
                OsStr::new("-q"),
                patch.as_os_str(),
            ],
        )?;
        // The checkout stays, clean, at the saved commit.
        assert_worktree_retained(&job, &commit)?;
        assert!(status(&job.path, false)?.is_empty());
        Ok(())
    }

    #[test]
    fn save_stop_skips_target_and_nested_git() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        fs::write(project.join(".gitignore"), "*.log\n")?;
        worktree_git(&project, ["add", ".gitignore"])?;
        worktree_git(&project, ["commit", "-qm", "ignore logs"])?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "nested")?;
        fs::write(job.path.join("kept.rs"), "kept\n")?;
        fs::write(job.path.join("debug.log"), "ignored\n")?;
        fs::create_dir_all(job.path.join("target/debug"))?;
        fs::write(job.path.join("target/debug/out"), "build output\n")?;
        // A crate's own target folder is build output too; a plain folder named target is not.
        fs::create_dir_all(job.path.join("crate/target"))?;
        fs::write(job.path.join("crate/Cargo.toml"), "[package]\n")?;
        fs::write(job.path.join("crate/target/out"), "build output\n")?;
        fs::create_dir_all(job.path.join("docs/target"))?;
        fs::write(job.path.join("docs/target/page.md"), "a page\n")?;
        // A clone the agent made inside its checkout: never added, only reported.
        // Made outside: roomia's own Git in the checkout names the checkout's repository.
        let outside = tempfile::tempdir()?;
        worktree_git(outside.path(), ["init", "-q", "-b", "main"])?;
        commit_file(outside.path(), "lib.rs", "nested\n")?;
        fs::create_dir_all(job.path.join("vendor"))?;
        fs::rename(outside.path(), job.path.join("vendor/lib"))?;

        let work = job.save_stop_with(&room, "nested", Duration::ZERO)?;

        assert_eq!(
            work.files,
            ["crate/Cargo.toml", "docs/target/page.md", "kept.rs"]
        );
        assert_eq!(work.nested_git, ["vendor/lib/.git"]);
        let commit = work.commit.unwrap();
        assert_eq!(
            saved_files(&project, &commit)?,
            [
                ".gitignore",
                "crate/Cargo.toml",
                "docs/target/page.md",
                "kept.rs",
                "seed"
            ]
        );
        // No gitlink either.
        assert!(
            !git_text(&project, &["ls-tree", "-r", &commit])?.contains("commit "),
            "a nested repository was added"
        );
        // Left in the checkout untouched.
        assert!(job.path.join("target/debug/out").is_file());
        assert!(job.path.join("vendor/lib/.git").is_dir());
        Ok(())
    }

    #[test]
    fn save_stop_blocked_by_secret() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "secret")?;
        fs::write(
            job.path.join("config.rs"),
            "fn main() {}\nconst KEY: &str = \"sk-ant-api03-abcdefghijklmnop\";\n",
        )?;
        fs::write(
            job.path.join("notes.md"),
            "plain\ncontact jane.doe@corp.io\nsee /home/someone/private/file\n",
        )?;
        // Paths inside the room and placeholder addresses are not personal data.
        fs::write(
            job.path.join("ok.md"),
            format!(
                "built in {}\nmail noreply@github.com or dev@example.com\n",
                job.path.display()
            ),
        )?;
        let head = git_text(&job.path, &["rev-parse", "HEAD"])?;

        let work = job.save_stop_with(&room, "secret", Duration::ZERO)?;

        assert_eq!(
            work.blocked_by_scan,
            [
                "config.rs:2 anthropic-key",
                "notes.md:2 email",
                "notes.md:3 home-path"
            ]
        );
        assert_eq!(work.files.len(), 3);
        assert!(work.branch.is_none() && work.commit.is_none() && work.patch.is_none());
        assert!(missing_branch(&project, "secret"));
        assert!(!room.path().join("saved/secret.patch").exists());
        // Nothing committed; the files stay in the kept checkout.
        assert_eq!(git_text(&job.path, &["rev-parse", "HEAD"])?, head);
        assert!(job.path.join("config.rs").is_file());
        Ok(())
    }

    #[test]
    fn save_stop_no_files() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "empty")?;

        let work = job.save_stop_with(&room, "empty", Duration::ZERO)?;

        assert!(work.files.is_empty());
        assert_eq!(work.diff_stat, "+0 -0");
        assert!(work.branch.is_none() && work.commit.is_none() && work.patch.is_none());
        assert!(missing_branch(&project, "empty"));
        assert!(!room.path().join("saved/empty.patch").exists());
        assert!(job.path.is_dir());
        Ok(())
    }

    #[test]
    fn save_stop_while_cargo_runs() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "building")?;
        fs::write(job.path.join("lib.rs"), "pub fn lib() {}\n")?;
        fs::create_dir_all(job.path.join("target/debug"))?;
        fs::write(job.path.join("target/debug/half"), "half written\n")?;
        let lock = File::create(job.path.join("target/debug/.cargo-lock"))?;
        lock.lock_file()?;

        let started = std::time::Instant::now();
        let work = job.save_stop_with(&room, "building", Duration::from_millis(300))?;
        assert!(started.elapsed() >= Duration::from_millis(300));
        assert_eq!(work.build, Build::Interrupted);
        assert_eq!(work.files, ["lib.rs"]);
        let files = saved_files(&project, work.commit.as_deref().unwrap())?;
        assert!(
            files.iter().all(|file| !file.starts_with("target")),
            "{files:?}"
        );
        drop(lock);

        // A build that lets go during the wait is waited for, not reported.
        let other = Worktree::create(&room, "built")?;
        fs::create_dir_all(other.path.join("target/debug"))?;
        let lock = File::create(other.path.join("target/debug/.cargo-lock"))?;
        lock.lock_file()?;
        let release = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            drop(lock);
        });
        let work = other.save_stop_with(&room, "built", Duration::from_secs(10))?;
        release.join().unwrap();
        assert_eq!(work.build, Build::Unknown);
        Ok(())
    }

    #[test]
    fn two_jobs_stop_together() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let first = Worktree::create(&room, "pair-a")?;
        let second = Worktree::create(&room, "pair-b")?;
        fs::write(first.path.join("a.rs"), "a\n")?;
        fs::write(second.path.join("b.rs"), "b\n")?;

        let (a, b) = thread::scope(|scope| {
            let a = scope.spawn(|| first.save_stop_with(&room, "pair-a", Duration::ZERO));
            let b = scope.spawn(|| second.save_stop_with(&room, "pair-b", Duration::ZERO));
            (a.join().unwrap(), b.join().unwrap())
        });
        let (a, b) = (a?, b?);

        assert_eq!(a.branch.as_deref(), Some("roomia/job/pair-a"));
        assert_eq!(b.branch.as_deref(), Some("roomia/job/pair-b"));
        assert_ne!(a.commit, b.commit);
        assert_ne!(a.patch, b.patch);
        assert_eq!(
            saved_files(&project, a.commit.as_deref().unwrap())?,
            ["a.rs", "seed"]
        );
        assert_eq!(
            saved_files(&project, b.commit.as_deref().unwrap())?,
            ["b.rs", "seed"]
        );
        assert!(fs::read_to_string(a.patch.unwrap())?.contains("a.rs"));
        assert!(fs::read_to_string(b.patch.unwrap())?.contains("b.rs"));
        Ok(())
    }

    #[test]
    fn from_saved_starts_at_saved_commit() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let parent = Worktree::create(&room, "parent")?;
        for name in ["one.rs", "two.rs"] {
            fs::write(parent.path.join(name), name)?;
        }
        let work = parent.save_stop_with(&room, "parent", Duration::ZERO)?;
        let saved = SavedStart {
            job: "parent".into(),
            commit: work.commit.clone().unwrap(),
            base: work.base.clone(),
            parents: Vec::new(),
        };
        // The room branch moves on; the saved work still starts from an ancestor of it.
        commit_file(&project, "room.rs", "room\n")?;

        let child = Worktree::create_from(&room, "child", Some(&saved))?;
        assert_eq!(fs::read_to_string(child.path.join("one.rs"))?, "one.rs");
        assert_eq!(fs::read_to_string(child.path.join("two.rs"))?, "two.rs");
        assert_eq!(child.base, saved.base);
        assert_eq!(git_text(&child.path, &["rev-parse", "HEAD"])?, saved.commit);
        // The child's work lands with the parent's.
        fs::write(child.path.join("three.rs"), "three")?;
        child.seal("child", &[".".into()])?;
        assert!(child.finish(&room, "child")?.is_none());
        for name in ["one.rs", "two.rs", "three.rs", "room.rs"] {
            assert!(project.join(name).is_file(), "{name}");
        }

        // A commit that is not there is refused, never a clean checkout.
        let missing = SavedStart {
            commit: "1".repeat(40),
            ..saved.clone()
        };
        let error = Worktree::create_from(&room, "orphan", Some(&missing))
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("job parent has no saved work"), "{error}");
        let not_an_id = SavedStart {
            commit: "HEAD".into(),
            ..saved
        };
        let error = Worktree::create_from(&room, "garbage", Some(&not_an_id))
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("job parent has no saved work"), "{error}");
        Ok(())
    }

    #[test]
    fn a_checkout_on_pending_work_lands_only_after_it() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let parent = Worktree::create(&room, "parent")?;
        fs::write(parent.path.join("seed"), "parent")?;
        let pinned = parent.seal("parent", &[])?;
        let current = commit_file(&project, "room.rs", "room\n")?;

        let pending = ["parent".to_owned()];
        let unrelated = pin_parents(&room, &pending, &["other.rs".into()], None)?;
        assert!(unrelated.is_empty());
        let parents = pin_parents(&room, &pending, &["seed".into()], None)?;
        assert_eq!(parents.len(), 1);
        assert_eq!(parents[0].commit, pinned);

        // The start holds both sides, and the job's own changes hold neither.
        let child = Worktree::create_with(&room, "child", None, &parents)?;
        assert_eq!(fs::read_to_string(child.path.join("seed"))?, "parent");
        assert!(child.path.join("room.rs").is_file());
        assert_eq!(child.room_start(), current);
        fs::write(child.path.join("child.rs"), "child")?;
        let head = child.seal("child", &[".".into()])?;
        assert_eq!(child.sealed_paths(&head)?, [PathBuf::from("child.rs")]);
        // A third job on the child's file needs the parent's commit first.
        let both = ["parent".to_owned(), "child".to_owned()];
        let chain = pin_parents(&room, &both, &["child.rs".into()], None)?;
        let chain: Vec<&str> = chain.iter().map(|parent| parent.job.as_str()).collect();
        assert_eq!(chain, ["parent", "child"]);

        // No way in lands the parent's change through the child.
        let child = Worktree::load(&room, "child")?;
        let error = child.candidate(&current).unwrap_err().to_string();
        assert!(error.contains("of job parent"), "{error}");
        let forced = child.land(&room, &Candidate::FastForward(head));
        assert!(matches!(forced, Err(LandError::HeadMoved(_))), "{forced:?}");
        assert_eq!(git_text(&project, &["rev-parse", "HEAD"])?, current);

        assert!(parent.finish(&room, "parent")?.is_none());
        assert!(child.finish(&room, "child")?.is_none());
        assert_eq!(fs::read_to_string(project.join("seed"))?, "parent");
        assert_eq!(fs::read_to_string(project.join("child.rs"))?, "child");
        Ok(())
    }

    #[test]
    fn pending_work_that_does_not_merge_cleanly_is_left_out() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let parent = Worktree::create(&room, "parent")?;
        fs::write(parent.path.join("seed"), "parent")?;
        parent.seal("parent", &[])?;
        let current = commit_file(&project, "seed", "room")?;
        let parents = pin_parents(&room, &["parent".into()], &["seed".into()], None)?;
        assert_eq!(parents.len(), 1);

        let child = Worktree::create_with(&room, "child", None, &parents)?;
        assert!(child.parents().is_empty());
        assert_eq!(child.base, current);
        assert_eq!(fs::read_to_string(child.path.join("seed"))?, "room");
        Ok(())
    }

    #[test]
    fn a_replay_that_stopped_halfway_is_finished_or_taken_back() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let parent = Worktree::create(&room, "parent")?;
        fs::write(parent.path.join("seed"), "parent")?;
        parent.seal("parent", &[])?;
        let parents = pin_parents(&room, &["parent".into()], &["seed".into()], None)?;
        let mut child = Worktree::create_with(&room, "child", None, &parents)?;
        fs::write(child.path.join("child.rs"), "child")?;
        let sealed = child.seal("child", &[".".into()])?;
        let stacked = child.base.clone();
        let onto = commit_file(&project, "room.rs", "room\n")?;
        let dropped = vec![DroppedParent {
            job: "parent".into(),
            why: "it was cancelled".into(),
        }];

        // An untracked file in the way refuses the move, and the job stays as it was.
        fs::write(child.path.join("room.rs"), "mine\n")?;
        assert!(child.replay(&sealed, &onto, dropped.clone()).is_err());
        let mut child = Worktree::load(&room, "child")?;
        assert_eq!((&child.base, &child.parents), (&stacked, &parents));
        assert!(child.replay.is_none() && child.dropped.is_empty());
        assert_eq!(child.sealed_head()?, sealed);
        assert_eq!(fs::read_to_string(child.path.join("room.rs"))?, "mine\n");
        fs::remove_file(child.path.join("room.rs"))?;

        let replayed = child
            .replay(&sealed, &onto, dropped.clone())?
            .expect("the patch applies");
        assert_eq!(child.sealed_paths(&replayed)?, [PathBuf::from("child.rs")]);
        assert_eq!(
            git_text(&child.common_git_dir, &["rev-parse", BEFORE_REPLAY])?,
            sealed
        );

        // The process died after the branch and the pin moved, before it saved the record.
        child.replay = Some(Replay {
            from: sealed,
            base: onto.clone(),
            head: replayed.clone(),
            dropped: dropped.clone(),
        });
        child.base.clone_from(&stacked);
        child.parents = parents;
        child.dropped.clear();
        child.replayed_from = None;
        child.save(&child.record_path())?;
        Worktree::load(&room, "child")?.resume_replay()?;

        let child = Worktree::load(&room, "child")?;
        assert_eq!(child.base, onto);
        assert!(child.parents.is_empty() && child.replay.is_none());
        assert_eq!(child.dropped, dropped);
        assert!(child.replayed_from(&stacked));
        assert_eq!(child.sealed_head()?, replayed);
        assert!(child.finish(&room, "child")?.is_none());
        assert_eq!(
            fs::read_to_string(project.join("seed"))?,
            "shared object",
            "the parent's change landed"
        );
        assert_eq!(fs::read_to_string(project.join("child.rs"))?, "child");
        Ok(())
    }

    #[test]
    fn saved_diff_scan_finds_personal_data() {
        let allowed = [PathBuf::from("/home/me/project")];
        assert!(has_email("write to a.person@mail.corp-example.com today"));
        assert!(!has_email("noreply@anthropic.com"));
        assert!(!has_email("user@example.com and x@sub.example.org"));
        assert!(!has_email("crate@1.2.3 and @handle"));
        assert!(has_foreign_home_path("cd /home/other/secret", &allowed));
        assert!(has_foreign_home_path("open \"/Users/bob/x\"", &allowed));
        assert!(!has_foreign_home_path(
            "cargo in /home/me/project/target",
            &allowed
        ));
        assert!(!has_foreign_home_path("a /home/ alone", &allowed));
        let diff = "diff --git a/x b/x\n+++ b/x\n@@ -0,0 +4,2 @@\n+fine\n+mail bo@corp.io\n";
        assert_eq!(scan_saved_diff(diff, &allowed), ["x:5 email"]);
    }
}
