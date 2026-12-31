//! Local Git repository inspection and guarded writes for the Project view.
//!
//! All functions are blocking and meant to run off the UI thread. Git is invoked through
//! [`crate::workspace::git_command`] with optional locks disabled, literal pathspecs, no external
//! diff or textconv drivers, and bounded stdout/stderr capture. Non-UTF-8 paths are preserved as
//! raw [`PathBuf`] bytes on Unix; non-UTF-8 text and patches are decoded without failing.

use std::{
    collections::BTreeMap,
    io::{self, Read},
    path::{Component, Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    thread,
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::workspace;

mod push;
pub use push::{PushCommit, PushPreview, preview_push, push};

pub mod branches;
pub mod commit;
pub mod commit_plan;
pub mod revert;
pub mod sync;
pub mod write_guard;

/// Default maximum number of bytes read from a single diff command before truncating.
pub const DEFAULT_MAX_DIFF_BYTES: usize = 2 * 1024 * 1024;

/// Upper bound on stdout for structured Git metadata commands (status, log, file lists).
pub const MAX_METADATA_BYTES: usize = 16 * 1024 * 1024;

/// Upper bound on stderr retained for error messages.
const MAX_STDERR_BYTES: usize = 64 * 1024;

const FIELD_SEP: u8 = 0x1f;
const RECORD_SEP: u8 = 0x1e;

/// `%H`, parents, author name, author email, author unix timestamp, subject, unfolded trailers.
const LOG_FORMAT: &str =
    "--format=%H%x1f%P%x1f%an%x1f%ae%x1f%at%x1f%s%x1f%(trailers:only,unfold)%x1e";

/// Whether `HEAD` is attached to a local branch or detached.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum HeadState {
    Branch { name: String },
    Detached,
}

/// Tracking upstream state for the current branch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Upstream {
    pub name: String,
    pub ahead: u64,
    pub behind: u64,
    /// True when an upstream is configured but its remote-tracking ref is missing locally.
    pub gone: bool,
}

/// High-level state of a local Git working tree.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoState {
    pub root: PathBuf,
    pub head: HeadState,
    /// Full object ID of `HEAD`, or `None` for an empty repository with an unborn branch.
    pub head_oid: Option<String>,
    pub upstream: Option<Upstream>,
    /// True when the repository has no commits yet (`HEAD` is unborn).
    pub empty: bool,
}

impl RepoState {
    /// Current branch name when `HEAD` is attached.
    pub fn branch(&self) -> Option<&str> {
        match &self.head {
            HeadState::Branch { name } => Some(name.as_str()),
            HeadState::Detached => None,
        }
    }

    pub fn is_detached(&self) -> bool {
        matches!(self.head, HeadState::Detached)
    }

    /// Abbreviated 7-character object ID of `HEAD`, when present.
    pub fn short_oid(&self) -> Option<&str> {
        self.head_oid.as_deref().map(|oid| &oid[..oid.len().min(7)])
    }

    pub fn ahead(&self) -> u64 {
        self.upstream.as_ref().map_or(0, |u| u.ahead)
    }

    pub fn behind(&self) -> u64 {
        self.upstream.as_ref().map_or(0, |u| u.behind)
    }
}

/// One commit entry from local history.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitSummary {
    pub sha: String,
    pub parents: Vec<String>,
    pub author_name: String,
    pub author_email: String,
    /// Author timestamp in Unix seconds.
    pub author_time: i64,
    pub subject: String,
    /// Unfolded trailers in commit order: `(key, value)`.
    pub trailers: Vec<(String, String)>,
}

/// One page of commits returned by [`list_commits`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitPage {
    pub commits: Vec<CommitSummary>,
    pub skip: usize,
    pub limit: usize,
    pub has_more: bool,
}

/// Status of a changed path in a commit or working tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileStatus {
    Added,
    Modified,
    Deleted,
    Renamed,
    Copied,
    TypeChanged,
    Unmerged,
    Untracked,
    Unknown,
}

/// One file touched by a commit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitFile {
    pub path: PathBuf,
    pub old_path: Option<PathBuf>,
    pub status: FileStatus,
    /// Added lines, or `None` for binary files or when line counts are unavailable.
    pub added: Option<u64>,
    /// Removed lines, or `None` for binary files or when line counts are unavailable.
    pub removed: Option<u64>,
}

/// Bounded patch output.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffText {
    pub text: String,
    pub truncated: bool,
}

/// Full read-only inspection of one commit: metadata, changed files, and bounded patch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitDetail {
    pub commit: CommitSummary,
    pub files: Vec<CommitFile>,
    pub diff: DiffText,
}

/// Which side of the working tree to diff.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffScope {
    /// Index compared to `HEAD` (or the empty tree in an empty repository).
    Staged,
    /// Working tree compared to the index (and untracked files when a path is specified).
    Unstaged,
}

/// One staged, unstaged, or conflicted working tree entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkingChange {
    pub path: PathBuf,
    pub old_path: Option<PathBuf>,
    pub status: FileStatus,
    pub added: Option<u64>,
    pub removed: Option<u64>,
}

/// Working tree changes with staged, unstaged, and unmerged entries kept apart.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkingTreeChanges {
    pub staged: Vec<WorkingChange>,
    pub unstaged: Vec<WorkingChange>,
    pub conflicts: Vec<WorkingChange>,
}

/// Reads the current branch, detached `HEAD` state, upstream tracking ref, and ahead/behind counts.
pub fn repo_state(repo: &Path) -> Result<RepoState> {
    let root = repo_root(repo)?;
    let mut cmd = git_cmd(&root);
    cmd.args([
        "status",
        "--porcelain=v2",
        "--branch",
        "-z",
        "--untracked-files=no",
        "--ignore-submodules=dirty",
    ]);
    let out = run_git_bounded(cmd, MAX_METADATA_BYTES, false, false)?;
    Ok(parse_repo_state(root, &out.stdout))
}

/// Lists commits reachable from `HEAD` with offset paging.
///
/// Returns an empty page when the repository has no commits yet or `limit == 0`.
pub fn list_commits(repo: &Path, skip: usize, limit: usize) -> Result<CommitPage> {
    let root = repo_root(repo)?;
    if limit == 0 || head_oid(&root)?.is_none() {
        return Ok(CommitPage {
            commits: Vec::new(),
            skip,
            limit,
            has_more: false,
        });
    }
    let fetch = limit.saturating_add(1);
    let mut cmd = git_cmd(&root);
    cmd.args([
        "log",
        "--no-show-signature",
        &format!("--skip={skip}"),
        &format!("--max-count={fetch}"),
        LOG_FORMAT,
        "HEAD",
    ]);
    let out = run_git_bounded(cmd, MAX_METADATA_BYTES, false, false)?;
    let mut commits = parse_commits(&out.stdout);
    let has_more = commits.len() > limit;
    if has_more {
        commits.truncate(limit);
    }
    Ok(CommitPage {
        commits,
        skip,
        limit,
        has_more,
    })
}

/// Lists the files changed by commit `rev` (against its first parent, or the empty tree for a root commit).
pub fn commit_files(repo: &Path, rev: &str) -> Result<Vec<CommitFile>> {
    let root = repo_root(repo)?;
    let sha = resolve_commit(&root, rev)?;
    commit_files_in(&root, &sha)
}

/// Reads the bounded patch of commit `rev`, optionally narrowed to one literal repository-relative `path`.
pub fn commit_diff(
    repo: &Path,
    rev: &str,
    path: Option<&Path>,
    max_bytes: usize,
) -> Result<DiffText> {
    let root = repo_root(repo)?;
    let sha = resolve_commit(&root, rev)?;
    if let Some(p) = path {
        validate_relative_path(p)?;
    }
    commit_diff_in(&root, &sha, path, max_bytes)
}

/// Reads one commit's summary, changed files, and bounded patch.
pub fn commit_detail(repo: &Path, rev: &str, max_diff_bytes: usize) -> Result<CommitDetail> {
    let root = repo_root(repo)?;
    let sha = resolve_commit(&root, rev)?;
    let commit = commit_summary_in(&root, &sha)?;
    let files = commit_files_in(&root, &sha)?;
    let diff = commit_diff_in(&root, &sha, None, max_diff_bytes)?;
    Ok(CommitDetail {
        commit,
        files,
        diff,
    })
}

/// Lists staged, unstaged (including untracked), and conflicted working tree changes separately.
pub fn working_changes(repo: &Path) -> Result<WorkingTreeChanges> {
    let root = repo_root(repo)?;
    let mut status_cmd = git_cmd(&root);
    status_cmd.args([
        "status",
        "--porcelain=v1",
        "-z",
        "--untracked-files=all",
        "--ignore-submodules=dirty",
    ]);
    let status_out = run_git_bounded(status_cmd, MAX_METADATA_BYTES, false, false)?;

    let mut staged_stat_cmd = git_cmd(&root);
    staged_stat_cmd.args([
        "diff",
        "--cached",
        "--numstat",
        "-z",
        "-M",
        "--no-ext-diff",
        "--no-textconv",
        "--",
    ]);
    let staged_stats = parse_numstat_z(
        &run_git_bounded(staged_stat_cmd, MAX_METADATA_BYTES, false, false)?.stdout,
    );

    let mut unstaged_stat_cmd = git_cmd(&root);
    unstaged_stat_cmd.args([
        "diff",
        "--numstat",
        "-z",
        "-M",
        "--no-ext-diff",
        "--no-textconv",
        "--",
    ]);
    let unstaged_stats = parse_numstat_z(
        &run_git_bounded(unstaged_stat_cmd, MAX_METADATA_BYTES, false, false)?.stdout,
    );

    Ok(parse_working_changes(
        &status_out.stdout,
        &staged_stats,
        &unstaged_stats,
    ))
}

/// Reads the bounded working tree diff for `scope`, optionally narrowed to one literal
/// repository-relative `path`.
///
/// For [`DiffScope::Unstaged`] with `path: Some(p)`, an untracked file is diffed against the
/// platform null device (`git diff --no-index`). When `path` is `None`, only tracked unstaged
/// changes are included.
pub fn working_diff(
    repo: &Path,
    scope: DiffScope,
    path: Option<&Path>,
    max_bytes: usize,
) -> Result<DiffText> {
    working_diff_paths(repo, scope, path, None, true, max_bytes)
}

/// Diff a single listed change. Git needs both names to detect a rename after path filtering.
pub fn working_change_diff(
    repo: &Path,
    scope: DiffScope,
    change: &WorkingChange,
    max_bytes: usize,
) -> Result<DiffText> {
    let source = if change.status == FileStatus::Renamed {
        Some(
            change
                .old_path
                .as_deref()
                .context("rename has no source path")?,
        )
    } else {
        None
    };
    working_diff_paths(
        repo,
        scope,
        Some(&change.path),
        source,
        change.status == FileStatus::Untracked,
        max_bytes,
    )
}

fn working_diff_paths(
    repo: &Path,
    scope: DiffScope,
    path: Option<&Path>,
    source: Option<&Path>,
    include_untracked: bool,
    max_bytes: usize,
) -> Result<DiffText> {
    let root = repo_root(repo)?;
    let mut cmd = git_cmd(&root);
    cmd.arg("diff");
    if scope == DiffScope::Staged {
        cmd.arg("--cached");
    }
    if source.is_some() {
        cmd.arg("-M");
    }
    cmd.args(["--no-ext-diff", "--no-textconv", "--no-color", "--"]);
    for path in source.into_iter().chain(path) {
        validate_relative_path(path)?;
        cmd.arg(path.as_os_str());
    }
    let out = run_git_bounded(cmd, max_bytes, true, false)?;
    if include_untracked
        && scope == DiffScope::Unstaged
        && out.stdout.is_empty()
        && !out.truncated
        && let Some(p) = path
        && is_untracked(&root, p)?
    {
        let mut untracked_cmd = git_cmd(&root);
        untracked_cmd
            .args([
                "diff",
                "--no-index",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--",
            ])
            .arg(roomia_platform::dirs::null_device())
            .arg(p.as_os_str());
        let untracked_out = run_git_bounded(untracked_cmd, max_bytes, true, true)?;
        return Ok(DiffText {
            text: patch_text(untracked_out.stdout),
            truncated: untracked_out.truncated,
        });
    }
    Ok(DiffText {
        text: patch_text(out.stdout),
        truncated: out.truncated,
    })
}

fn git_cmd(repo: &Path) -> Command {
    let mut cmd = workspace::git_command(repo);
    cmd.env("GIT_OPTIONAL_LOCKS", "0").args([
        "-c",
        "core.quotePath=false",
        "-c",
        "log.showSignature=false",
        "--literal-pathspecs",
    ]);
    cmd
}

struct BoundedOutput {
    stdout: Vec<u8>,
    truncated: bool,
}

fn run_git_raw(
    mut cmd: Command,
    max_stdout: usize,
    allow_truncate: bool,
) -> Result<(ExitStatus, Vec<u8>, Vec<u8>, bool)> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().context("could not run git")?;
    let stdout = child
        .stdout
        .take()
        .context("could not capture git stdout")?;
    let stderr = child
        .stderr
        .take()
        .context("could not capture git stderr")?;

    let stderr_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        let mut limited = stderr.take(MAX_STDERR_BYTES as u64);
        let _ = limited.read_to_end(&mut buf);
        let mut sink = io::sink();
        let _ = io::copy(&mut limited.into_inner(), &mut sink);
        buf
    });

    let mut stdout_buf = Vec::new();
    let mut limited = stdout.take((max_stdout as u64).saturating_add(1));
    let read_res = limited.read_to_end(&mut stdout_buf);
    drop(limited);

    let truncated = stdout_buf.len() > max_stdout;
    if truncated {
        stdout_buf.truncate(max_stdout);
        let _ = child.kill();
    }
    let status = child.wait().context("could not wait for git")?;
    let stderr_buf = stderr_thread.join().unwrap_or_default();

    if !truncated {
        read_res.context("could not read git stdout")?;
    } else if !allow_truncate {
        bail!("git output exceeded {max_stdout} bytes");
    }

    Ok((status, stdout_buf, stderr_buf, truncated))
}

fn run_git_bounded(
    cmd: Command,
    max_stdout: usize,
    allow_truncate: bool,
    allow_exit_one: bool,
) -> Result<BoundedOutput> {
    let (status, stdout, stderr, truncated) = run_git_raw(cmd, max_stdout, allow_truncate)?;
    if truncated {
        return Ok(BoundedOutput {
            stdout,
            truncated: true,
        });
    }
    let ok = status.success() || (allow_exit_one && status.code() == Some(1));
    if !ok {
        let message = String::from_utf8_lossy(&stderr);
        bail!("git failed ({status}): {}", message.trim());
    }
    Ok(BoundedOutput {
        stdout,
        truncated: false,
    })
}

fn repo_root(repo: &Path) -> Result<PathBuf> {
    let mut cmd = git_cmd(repo);
    cmd.args(["rev-parse", "--show-toplevel"]);
    let out = run_git_bounded(cmd, MAX_METADATA_BYTES, false, false)?;
    let trimmed = trim_line_end(&out.stdout);
    ensure!(
        !trimmed.is_empty(),
        "{} is not inside a git working tree",
        repo.display()
    );
    Ok(path_from_bytes(trimmed))
}

fn head_oid(root: &Path) -> Result<Option<String>> {
    let mut cmd = git_cmd(root);
    cmd.args(["rev-parse", "--verify", "-q", "HEAD^{commit}"]);
    let (status, stdout, _, _) = run_git_raw(cmd, MAX_METADATA_BYTES, false)?;
    if !status.success() {
        return Ok(None);
    }
    let oid = String::from_utf8_lossy(trim_line_end(&stdout)).into_owned();
    Ok((!oid.is_empty()).then_some(oid))
}

fn resolve_commit(root: &Path, rev: &str) -> Result<String> {
    ensure!(
        !rev.is_empty() && !rev.starts_with('-'),
        "invalid git revision: {rev:?}"
    );
    let spec = format!("{rev}^{{commit}}");
    let mut cmd = git_cmd(root);
    cmd.args(["rev-parse", "--verify", "-q", &spec]);
    let out = run_git_bounded(cmd, MAX_METADATA_BYTES, false, false)
        .with_context(|| format!("unknown commit {rev:?}"))?;
    let sha = String::from_utf8_lossy(trim_line_end(&out.stdout)).into_owned();
    ensure!(!sha.is_empty(), "unknown commit {rev:?}");
    Ok(sha)
}

fn commit_summary_in(root: &Path, sha: &str) -> Result<CommitSummary> {
    let mut cmd = git_cmd(root);
    cmd.args(["log", "--no-show-signature", "-n", "1", LOG_FORMAT, sha]);
    let out = run_git_bounded(cmd, MAX_METADATA_BYTES, false, false)?;
    parse_commits(&out.stdout)
        .into_iter()
        .next()
        .with_context(|| format!("could not read commit metadata for {sha}"))
}

fn commit_files_in(root: &Path, sha: &str) -> Result<Vec<CommitFile>> {
    let mut status_cmd = git_cmd(root);
    status_cmd.args([
        "diff-tree",
        "--root",
        "-m",
        "--first-parent",
        "--no-commit-id",
        "-r",
        "--name-status",
        "-z",
        "-M",
        "--no-ext-diff",
        "--no-textconv",
        sha,
    ]);
    let status_out = run_git_bounded(status_cmd, MAX_METADATA_BYTES, false, false)?;

    let mut numstat_cmd = git_cmd(root);
    numstat_cmd.args([
        "diff-tree",
        "--root",
        "-m",
        "--first-parent",
        "--no-commit-id",
        "-r",
        "--numstat",
        "-z",
        "-M",
        "--no-ext-diff",
        "--no-textconv",
        sha,
    ]);
    let numstat_out = run_git_bounded(numstat_cmd, MAX_METADATA_BYTES, false, false)?;

    let stats = parse_numstat_z(&numstat_out.stdout);
    let files = parse_name_status_z(&status_out.stdout)
        .into_iter()
        .map(|(status, path, old_path)| {
            let (added, removed) = stats.get(&path).copied().unwrap_or((None, None));
            CommitFile {
                path,
                old_path,
                status,
                added,
                removed,
            }
        })
        .collect();
    Ok(files)
}

fn commit_diff_in(
    root: &Path,
    sha: &str,
    path: Option<&Path>,
    max_bytes: usize,
) -> Result<DiffText> {
    let mut cmd = git_cmd(root);
    cmd.args([
        "show",
        "-m",
        "--first-parent",
        "--no-show-signature",
        "--format=",
        "--patch",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        sha,
    ]);
    if let Some(p) = path {
        cmd.arg("--").arg(p.as_os_str());
    }
    let out = run_git_bounded(cmd, max_bytes, true, false)?;
    Ok(DiffText {
        text: patch_text(out.stdout),
        truncated: out.truncated,
    })
}

fn is_untracked(root: &Path, path: &Path) -> Result<bool> {
    let mut cmd = git_cmd(root);
    cmd.args(["ls-files", "--others", "--exclude-standard", "-z", "--"])
        .arg(path.as_os_str());
    let out = run_git_bounded(cmd, MAX_METADATA_BYTES, false, false)?;
    Ok(out.stdout.split(|&b| b == 0).any(|entry| !entry.is_empty()))
}

fn validate_relative_path(path: &Path) -> Result<()> {
    ensure!(!path.as_os_str().is_empty(), "path must not be empty");
    for component in path.components() {
        match component {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!(
                    "path must be relative to the repository root: {}",
                    path.display()
                );
            }
        }
    }
    Ok(())
}

fn parse_repo_state(root: PathBuf, bytes: &[u8]) -> RepoState {
    let mut head_oid = None;
    let mut head = HeadState::Detached;
    let mut upstream_name = None;
    let mut ahead_behind = None;

    for record in bytes.split(|&b| b == 0) {
        if !record.starts_with(b"# ") {
            continue;
        }
        if let Some(oid) = record.strip_prefix(b"# branch.oid ") {
            if oid != b"(initial)" && !oid.is_empty() {
                head_oid = Some(String::from_utf8_lossy(oid).into_owned());
            }
        } else if let Some(branch) = record.strip_prefix(b"# branch.head ") {
            if branch == b"(detached)" {
                head = HeadState::Detached;
            } else {
                head = HeadState::Branch {
                    name: String::from_utf8_lossy(branch).into_owned(),
                };
            }
        } else if let Some(up) = record.strip_prefix(b"# branch.upstream ") {
            if !up.is_empty() {
                upstream_name = Some(String::from_utf8_lossy(up).into_owned());
            }
        } else if let Some(ab) = record.strip_prefix(b"# branch.ab ") {
            let text = String::from_utf8_lossy(ab);
            let mut parts = text.split_whitespace();
            if let (Some(a), Some(b)) = (parts.next(), parts.next())
                && let (Ok(ahead), Ok(behind)) = (
                    a.trim_start_matches('+').parse::<u64>(),
                    b.trim_start_matches('-').parse::<u64>(),
                )
            {
                ahead_behind = Some((ahead, behind));
            }
        }
    }

    let upstream = upstream_name.map(|name| match ahead_behind {
        Some((ahead, behind)) => Upstream {
            name,
            ahead,
            behind,
            gone: false,
        },
        None => Upstream {
            name,
            ahead: 0,
            behind: 0,
            gone: true,
        },
    });
    let empty = head_oid.is_none();

    RepoState {
        root,
        head,
        head_oid,
        upstream,
        empty,
    }
}

fn parse_commits(bytes: &[u8]) -> Vec<CommitSummary> {
    let mut commits = Vec::new();
    for raw in bytes.split(|&b| b == RECORD_SEP) {
        let record = raw.strip_prefix(b"\n").unwrap_or(raw);
        if record.is_empty() {
            continue;
        }
        let mut fields = record.splitn(7, |&b| b == FIELD_SEP);
        let (
            Some(sha),
            Some(parents),
            Some(author_name),
            Some(author_email),
            Some(author_time),
            Some(subject),
            Some(trailers),
        ) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        )
        else {
            continue;
        };
        let parents = String::from_utf8_lossy(parents)
            .split_whitespace()
            .map(ToOwned::to_owned)
            .collect();
        let author_time = String::from_utf8_lossy(author_time)
            .trim()
            .parse::<i64>()
            .unwrap_or(0);
        commits.push(CommitSummary {
            sha: String::from_utf8_lossy(sha).into_owned(),
            parents,
            author_name: String::from_utf8_lossy(author_name).into_owned(),
            author_email: String::from_utf8_lossy(author_email).into_owned(),
            author_time,
            subject: String::from_utf8_lossy(subject).into_owned(),
            trailers: parse_trailers(&String::from_utf8_lossy(trailers)),
        });
    }
    commits
}

fn parse_trailers(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| {
            let (key, value) = line.split_once(':')?;
            let key = key.trim();
            (!key.is_empty() && !key.contains(char::is_whitespace))
                .then(|| (key.to_owned(), value.trim().to_owned()))
        })
        .collect()
}

fn parse_name_status_z(bytes: &[u8]) -> Vec<(FileStatus, PathBuf, Option<PathBuf>)> {
    let mut out = Vec::new();
    let mut parts = bytes.split(|&b| b == 0);
    while let Some(code) = parts.next() {
        if code.is_empty() {
            continue;
        }
        let status = parse_status_code(code[0]);
        match status {
            FileStatus::Renamed | FileStatus::Copied => {
                let (Some(old), Some(new)) = (parts.next(), parts.next()) else {
                    break;
                };
                out.push((status, path_from_bytes(new), Some(path_from_bytes(old))));
            }
            _ => {
                let Some(path) = parts.next() else {
                    break;
                };
                out.push((status, path_from_bytes(path), None));
            }
        }
    }
    out
}

fn parse_numstat_z(bytes: &[u8]) -> BTreeMap<PathBuf, (Option<u64>, Option<u64>)> {
    let mut map = BTreeMap::new();
    let mut parts = bytes.split(|&b| b == 0);
    while let Some(part) = parts.next() {
        if part.is_empty() {
            continue;
        }
        let Some(tab1) = part.iter().position(|&b| b == b'\t') else {
            continue;
        };
        let rest = &part[tab1 + 1..];
        let Some(tab2) = rest.iter().position(|&b| b == b'\t') else {
            continue;
        };
        let added = parse_stat_count(&part[..tab1]);
        let removed = parse_stat_count(&rest[..tab2]);
        let path_bytes = &rest[tab2 + 1..];
        let path = if path_bytes.is_empty() {
            let _old = parts.next();
            let Some(new_path) = parts.next() else {
                break;
            };
            path_from_bytes(new_path)
        } else {
            path_from_bytes(path_bytes)
        };
        map.insert(path, (added, removed));
    }
    map
}

fn parse_working_changes(
    status_bytes: &[u8],
    staged_stats: &BTreeMap<PathBuf, (Option<u64>, Option<u64>)>,
    unstaged_stats: &BTreeMap<PathBuf, (Option<u64>, Option<u64>)>,
) -> WorkingTreeChanges {
    let mut result = WorkingTreeChanges::default();
    let mut parts = status_bytes.split(|&b| b == 0);
    while let Some(entry) = parts.next() {
        if entry.len() < 4 || entry[2] != b' ' {
            continue;
        }
        let x = entry[0];
        let y = entry[1];
        let path = path_from_bytes(&entry[3..]);
        let old_path = if matches!(x, b'R' | b'C') || matches!(y, b'R' | b'C') {
            parts.next().map(path_from_bytes)
        } else {
            None
        };

        if is_conflict_pair(x, y) {
            result.conflicts.push(WorkingChange {
                path,
                old_path,
                status: FileStatus::Unmerged,
                added: None,
                removed: None,
            });
            continue;
        }

        if x == b'?' && y == b'?' {
            result.unstaged.push(WorkingChange {
                path,
                old_path: None,
                status: FileStatus::Untracked,
                added: None,
                removed: None,
            });
            continue;
        }

        if x == b'!' && y == b'!' {
            continue;
        }

        if x != b' ' {
            let (added, removed) = staged_stats.get(&path).copied().unwrap_or((None, None));
            result.staged.push(WorkingChange {
                path: path.clone(),
                old_path: matches!(x, b'R' | b'C').then(|| old_path.clone()).flatten(),
                status: parse_status_code(x),
                added,
                removed,
            });
        }

        if y != b' ' {
            let (added, removed) = unstaged_stats.get(&path).copied().unwrap_or((None, None));
            result.unstaged.push(WorkingChange {
                path,
                old_path: matches!(y, b'R' | b'C').then_some(old_path).flatten(),
                status: parse_status_code(y),
                added,
                removed,
            });
        }
    }
    result
}

fn is_conflict_pair(x: u8, y: u8) -> bool {
    matches!(
        (x, y),
        (b'D', b'D')
            | (b'A', b'U')
            | (b'U', b'D')
            | (b'U', b'A')
            | (b'D', b'U')
            | (b'A', b'A')
            | (b'U', b'U')
    )
}

fn parse_status_code(code: u8) -> FileStatus {
    match code {
        b'A' => FileStatus::Added,
        b'M' => FileStatus::Modified,
        b'D' => FileStatus::Deleted,
        b'R' => FileStatus::Renamed,
        b'C' => FileStatus::Copied,
        b'T' => FileStatus::TypeChanged,
        b'U' => FileStatus::Unmerged,
        b'?' => FileStatus::Untracked,
        _ => FileStatus::Unknown,
    }
}

fn parse_stat_count(bytes: &[u8]) -> Option<u64> {
    std::str::from_utf8(bytes).ok()?.parse::<u64>().ok()
}

fn trim_line_end(bytes: &[u8]) -> &[u8] {
    let bytes = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    bytes.strip_suffix(b"\r").unwrap_or(bytes)
}

fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    roomia_platform::fs::path_from_bytes(bytes).into_owned()
}

/// Converts patch bytes to UTF-8, escaping invalid bytes deterministically without failing.
fn patch_text(bytes: Vec<u8>) -> String {
    match String::from_utf8(bytes) {
        Ok(text) => text,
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

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn git_ok(dir: &Path, args: &[&str]) -> String {
        let output = crate::test_git(dir)
            .args(args)
            .output()
            .expect("run test git");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    #[cfg(unix)]
    fn git_ok_os(dir: &Path, args: &[&std::ffi::OsStr]) {
        let output = crate::test_git(dir)
            .args(args)
            .output()
            .expect("run test git");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn init_repo(dir: &Path) {
        git_ok(dir, &["init", "-b", "main"]);
        git_ok(dir, &["config", "user.name", "Ada Lovelace"]);
        git_ok(dir, &["config", "user.email", "ada@example.test"]);
    }

    fn commit_all(dir: &Path, message: &str, timestamp: i64) -> String {
        git_ok(dir, &["add", "-A"]);
        let date = format!("{timestamp} +0000");
        let output = crate::test_git(dir)
            .env("GIT_AUTHOR_DATE", &date)
            .env("GIT_COMMITTER_DATE", &date)
            .args(["commit", "-m", message])
            .output()
            .expect("run git commit");
        assert!(
            output.status.success(),
            "git commit failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        git_ok(dir, &["rev-parse", "HEAD"]).trim().to_owned()
    }

    #[test]
    fn empty_repository_state_commits_and_working_changes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        init_repo(temp.path());

        let state = repo_state(temp.path())?;
        assert!(state.empty);
        assert_eq!(state.head_oid, None);
        assert_eq!(state.branch(), Some("main"));
        assert!(!state.is_detached());
        assert_eq!(state.upstream, None);
        assert_eq!(state.ahead(), 0);
        assert_eq!(state.behind(), 0);

        let page = list_commits(temp.path(), 0, 10)?;
        assert!(page.commits.is_empty());
        assert!(!page.has_more);

        let clean = working_changes(temp.path())?;
        assert!(clean.staged.is_empty());
        assert!(clean.unstaged.is_empty());
        assert!(clean.conflicts.is_empty());

        fs::write(temp.path().join("first.txt"), "hello\nworld\n")?;
        let with_untracked = working_changes(temp.path())?;
        assert!(with_untracked.staged.is_empty());
        assert_eq!(with_untracked.unstaged.len(), 1);
        assert_eq!(with_untracked.unstaged[0].path, PathBuf::from("first.txt"));
        assert_eq!(with_untracked.unstaged[0].status, FileStatus::Untracked);

        let untracked_diff = working_diff(
            temp.path(),
            DiffScope::Unstaged,
            Some(Path::new("first.txt")),
            DEFAULT_MAX_DIFF_BYTES,
        )?;
        assert!(!untracked_diff.truncated);
        assert!(untracked_diff.text.contains("+hello"));
        assert!(untracked_diff.text.contains("+world"));

        git_ok(temp.path(), &["add", "first.txt"]);
        let with_staged = working_changes(temp.path())?;
        assert_eq!(with_staged.staged.len(), 1);
        assert_eq!(with_staged.staged[0].path, PathBuf::from("first.txt"));
        assert_eq!(with_staged.staged[0].status, FileStatus::Added);
        assert_eq!(with_staged.staged[0].added, Some(2));
        assert_eq!(with_staged.staged[0].removed, Some(0));
        assert!(with_staged.unstaged.is_empty());

        let staged_diff = working_diff(
            temp.path(),
            DiffScope::Staged,
            Some(Path::new("first.txt")),
            DEFAULT_MAX_DIFF_BYTES,
        )?;
        assert!(staged_diff.text.contains("+hello"));
        Ok(())
    }

    #[test]
    fn repo_state_tracks_upstream_ahead_behind_and_detached_head() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let remote = temp.path().join("remote.git");
        let local = temp.path().join("local");
        let peer = temp.path().join("peer");
        fs::create_dir_all(&remote)?;
        fs::create_dir_all(&local)?;

        git_ok(&remote, &["init", "--bare", "-b", "main"]);
        init_repo(&local);
        fs::write(local.join("a.txt"), "base\n")?;
        let base_sha = commit_all(&local, "initial", 1_700_000_000);
        git_ok(
            &local,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        git_ok(&local, &["push", "-u", "origin", "main"]);

        let synced = repo_state(&local)?;
        assert!(!synced.empty);
        assert_eq!(synced.head_oid.as_deref(), Some(base_sha.as_str()));
        assert_eq!(synced.short_oid(), Some(&base_sha[..7]));
        assert_eq!(synced.branch(), Some("main"));
        assert_eq!(
            synced.upstream,
            Some(Upstream {
                name: "origin/main".into(),
                ahead: 0,
                behind: 0,
                gone: false,
            })
        );

        // Push a commit from a second clone so local falls behind by 1.
        git_ok(
            temp.path(),
            &["clone", remote.to_str().unwrap(), peer.to_str().unwrap()],
        );
        git_ok(&peer, &["config", "user.name", "Peer"]);
        git_ok(&peer, &["config", "user.email", "peer@example.test"]);
        fs::write(peer.join("peer.txt"), "remote\n")?;
        commit_all(&peer, "remote commit", 1_700_000_100);
        git_ok(&peer, &["push", "origin", "main"]);

        // Add two local commits and fetch.
        fs::write(local.join("a.txt"), "local 1\n")?;
        let first_local = commit_all(&local, "local 1", 1_700_000_200);
        fs::write(local.join("a.txt"), "local 2\n")?;
        commit_all(&local, "local 2", 1_700_000_300);
        git_ok(&local, &["fetch", "origin"]);

        let diverged = repo_state(&local)?;
        assert_eq!(diverged.ahead(), 2);
        assert_eq!(diverged.behind(), 1);
        assert_eq!(
            diverged
                .upstream
                .as_ref()
                .map(|u| (u.name.as_str(), u.gone)),
            Some(("origin/main", false))
        );

        // Detached HEAD has no branch and no upstream.
        git_ok(&local, &["checkout", "--detach", &first_local]);
        let detached = repo_state(&local)?;
        assert!(detached.is_detached());
        assert_eq!(detached.branch(), None);
        assert_eq!(detached.head_oid.as_deref(), Some(first_local.as_str()));
        assert_eq!(detached.upstream, None);
        Ok(())
    }

    #[test]
    fn commit_list_pages_history_and_parses_trailers() -> Result<()> {
        let temp = tempfile::tempdir()?;
        init_repo(temp.path());

        let mut shas = Vec::new();
        for i in 1..=5 {
            fs::write(temp.path().join("log.txt"), format!("line {i}\n"))?;
            let msg = format!(
                "Commit {i}\n\nBody text.\n\nRoomia-Job: job{i}\nRoomia-Agent: codex\nSigned-off-by: Ada Lovelace <ada@example.test>"
            );
            shas.push(commit_all(temp.path(), &msg, 1_700_000_000 + i * 60));
        }

        let p1 = list_commits(temp.path(), 0, 2)?;
        assert_eq!(p1.commits.len(), 2);
        assert!(p1.has_more);
        assert_eq!(p1.commits[0].sha, shas[4]);
        assert_eq!(p1.commits[0].subject, "Commit 5");
        assert_eq!(p1.commits[0].author_name, "Ada Lovelace");
        assert_eq!(p1.commits[0].author_email, "ada@example.test");
        assert_eq!(p1.commits[0].author_time, 1_700_000_300);
        assert_eq!(
            p1.commits[0].trailers,
            vec![
                ("Roomia-Job".into(), "job5".into()),
                ("Roomia-Agent".into(), "codex".into()),
                (
                    "Signed-off-by".into(),
                    "Ada Lovelace <ada@example.test>".into()
                ),
            ]
        );
        assert_eq!(p1.commits[1].sha, shas[3]);

        let p2 = list_commits(temp.path(), 2, 2)?;
        assert_eq!(p2.commits.len(), 2);
        assert!(p2.has_more);
        assert_eq!(p2.commits[0].sha, shas[2]);
        assert_eq!(p2.commits[1].sha, shas[1]);

        let p3 = list_commits(temp.path(), 4, 2)?;
        assert_eq!(p3.commits.len(), 1);
        assert!(!p3.has_more);
        assert_eq!(p3.commits[0].sha, shas[0]);

        let empty = list_commits(temp.path(), 10, 2)?;
        assert!(empty.commits.is_empty());
        assert!(!empty.has_more);

        let zero = list_commits(temp.path(), 0, 0)?;
        assert!(zero.commits.is_empty());
        assert!(!zero.has_more);
        Ok(())
    }

    #[test]
    fn commit_detail_handles_root_rename_binary_and_truncation() -> Result<()> {
        let temp = tempfile::tempdir()?;
        init_repo(temp.path());

        fs::write(temp.path().join("alpha.txt"), "one\ntwo\nthree\n")?;
        fs::write(temp.path().join("keep.txt"), "before\n")?;
        let root_sha = commit_all(temp.path(), "root commit", 1_700_000_000);

        let root_detail = commit_detail(temp.path(), &root_sha, DEFAULT_MAX_DIFF_BYTES)?;
        assert_eq!(root_detail.commit.sha, root_sha);
        assert_eq!(root_detail.files.len(), 2);
        assert!(
            root_detail
                .files
                .iter()
                .all(|f| f.status == FileStatus::Added)
        );
        assert!(root_detail.diff.text.contains("+one"));
        assert!(!root_detail.diff.truncated);

        fs::rename(temp.path().join("alpha.txt"), temp.path().join("beta.txt"))?;
        fs::write(temp.path().join("keep.txt"), "after\nextra\n")?;
        fs::write(temp.path().join("blob.bin"), [0u8, 1, 2, 0, 255])?;
        let second_sha = commit_all(temp.path(), "rename modify binary", 1_700_000_100);

        let files = commit_files(temp.path(), &second_sha)?;
        let beta = files
            .iter()
            .find(|f| f.path == Path::new("beta.txt"))
            .expect("renamed file");
        assert_eq!(beta.status, FileStatus::Renamed);
        assert_eq!(beta.old_path.as_deref(), Some(Path::new("alpha.txt")));

        let keep = files
            .iter()
            .find(|f| f.path == Path::new("keep.txt"))
            .expect("modified file");
        assert_eq!(keep.status, FileStatus::Modified);
        assert_eq!(keep.added, Some(2));
        assert_eq!(keep.removed, Some(1));

        let blob = files
            .iter()
            .find(|f| f.path == Path::new("blob.bin"))
            .expect("binary file");
        assert_eq!(blob.status, FileStatus::Added);
        assert_eq!(blob.added, None);
        assert_eq!(blob.removed, None);

        let single = commit_diff(
            temp.path(),
            &second_sha,
            Some(Path::new("keep.txt")),
            DEFAULT_MAX_DIFF_BYTES,
        )?;
        assert!(single.text.contains("+after"));
        assert!(!single.text.contains("beta.txt"));

        let bounded = commit_diff(temp.path(), &second_sha, None, 24)?;
        assert!(bounded.truncated);
        assert_eq!(bounded.text.len(), 24);

        assert!(commit_files(temp.path(), "--all").is_err());
        Ok(())
    }

    #[test]
    fn selected_rename_uses_both_names_and_only_the_requested_scope() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        init_repo(root);
        fs::write(root.join("old.txt"), "base\n")?;
        commit_all(root, "seed", 1_700_000_000);
        git_ok(root, &["mv", "old.txt", "new.txt"]);
        fs::write(root.join("new.txt"), "working copy\n")?;

        let changes = working_changes(root)?;
        let staged = working_change_diff(
            root,
            DiffScope::Staged,
            &changes.staged[0],
            DEFAULT_MAX_DIFF_BYTES,
        )?;
        assert!(staged.text.contains("rename from old.txt"));
        assert!(staged.text.contains("rename to new.txt"));
        assert!(!staged.text.contains("working copy"));
        let unstaged = working_change_diff(
            root,
            DiffScope::Unstaged,
            &changes.unstaged[0],
            DEFAULT_MAX_DIFF_BYTES,
        )?;
        assert!(unstaged.text.contains("+working copy"));
        assert!(!unstaged.text.contains("old.txt"));
        Ok(())
    }

    #[test]
    fn stale_tracked_selection_does_not_show_an_untracked_replacement() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        init_repo(root);
        fs::write(root.join("file"), "base\n")?;
        commit_all(root, "seed", 1_700_000_000);
        fs::write(root.join("file"), "edit\n")?;
        let changes = working_changes(root)?;
        git_ok(root, &["rm", "--cached", "file"]);
        let diff = working_change_diff(
            root,
            DiffScope::Unstaged,
            &changes.unstaged[0],
            DEFAULT_MAX_DIFF_BYTES,
        )?;
        assert!(diff.text.is_empty());
        Ok(())
    }

    #[test]
    fn working_changes_and_diffs_keep_staged_and_unstaged_apart() -> Result<()> {
        let temp = tempfile::tempdir()?;
        init_repo(temp.path());

        fs::write(temp.path().join("both.txt"), "base\n")?;
        fs::write(temp.path().join("work.txt"), "initial\n")?;
        commit_all(temp.path(), "seed", 1_700_000_000);

        // Stage one edit to both.txt, then write a different unstaged edit.
        fs::write(temp.path().join("both.txt"), "staged-line\n")?;
        git_ok(temp.path(), &["add", "both.txt"]);
        fs::write(temp.path().join("both.txt"), "staged-line\nunstaged-line\n")?;

        // Unstaged-only edit and untracked file.
        fs::write(temp.path().join("work.txt"), "changed\n")?;
        fs::write(temp.path().join("new.txt"), "untracked-body\n")?;

        let changes = working_changes(temp.path())?;
        assert!(changes.conflicts.is_empty());
        assert_eq!(changes.staged.len(), 1);
        assert_eq!(changes.staged[0].path, PathBuf::from("both.txt"));
        assert_eq!(changes.staged[0].status, FileStatus::Modified);
        assert_eq!(changes.staged[0].added, Some(1));
        assert_eq!(changes.staged[0].removed, Some(1));

        assert_eq!(changes.unstaged.len(), 3);
        let unstaged_both = changes
            .unstaged
            .iter()
            .find(|c| c.path == Path::new("both.txt"))
            .expect("unstaged both.txt");
        assert_eq!(unstaged_both.status, FileStatus::Modified);
        assert_eq!(unstaged_both.added, Some(1));
        assert_eq!(unstaged_both.removed, Some(0));

        let untracked = changes
            .unstaged
            .iter()
            .find(|c| c.path == Path::new("new.txt"))
            .expect("untracked new.txt");
        assert_eq!(untracked.status, FileStatus::Untracked);

        let staged_diff = working_diff(
            temp.path(),
            DiffScope::Staged,
            Some(Path::new("both.txt")),
            DEFAULT_MAX_DIFF_BYTES,
        )?;
        assert!(staged_diff.text.contains("+staged-line"));
        assert!(!staged_diff.text.contains("unstaged-line"));

        let unstaged_diff = working_diff(
            temp.path(),
            DiffScope::Unstaged,
            Some(Path::new("both.txt")),
            DEFAULT_MAX_DIFF_BYTES,
        )?;
        assert!(unstaged_diff.text.contains("+unstaged-line"));
        assert!(!unstaged_diff.text.contains("-base"));

        let new_diff = working_diff(
            temp.path(),
            DiffScope::Unstaged,
            Some(Path::new("new.txt")),
            DEFAULT_MAX_DIFF_BYTES,
        )?;
        assert!(new_diff.text.contains("+untracked-body"));
        Ok(())
    }

    #[test]
    fn literal_pathspecs_non_utf8_and_no_ext_diff() -> Result<()> {
        let temp = tempfile::tempdir()?;
        init_repo(temp.path());

        // Configure external diff and textconv to fail if invoked.
        git_ok(temp.path(), &["config", "diff.external", "false"]);
        git_ok(temp.path(), &["config", "diff.bad.textconv", "false"]);
        fs::write(temp.path().join(".gitattributes"), "*.txt diff=bad\n")?;

        let literal_dir = temp.path().join("dir");
        fs::create_dir_all(&literal_dir)?;
        let glob_name = Path::new("dir/a[1].txt");
        fs::write(temp.path().join(glob_name), b"alpha \xff\xfe\n")?;
        let sha = commit_all(temp.path(), "literal and non-utf8 content", 1_700_000_000);

        let diff = commit_diff(temp.path(), &sha, Some(glob_name), DEFAULT_MAX_DIFF_BYTES)?;
        assert!(diff.text.contains("dir/a[1].txt"));
        assert!(diff.text.contains("\\xff"));

        fs::write(temp.path().join(glob_name), b"beta \xfe\n")?;
        let wdiff = working_diff(
            temp.path(),
            DiffScope::Unstaged,
            Some(glob_name),
            DEFAULT_MAX_DIFF_BYTES,
        )?;
        assert!(wdiff.text.contains("+beta"));

        // macOS refuses file names that are not UTF-8.
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            use std::ffi::OsStr;
            use std::os::unix::ffi::OsStrExt;
            let raw = PathBuf::from(OsStr::from_bytes(b"caf\xe9-\xff.txt"));
            fs::write(temp.path().join(&raw), "hi\n")?;
            let changes = working_changes(temp.path())?;
            assert!(changes.unstaged.iter().any(|c| c.path == raw));
            let udiff = working_diff(
                temp.path(),
                DiffScope::Unstaged,
                Some(&raw),
                DEFAULT_MAX_DIFF_BYTES,
            )?;
            assert!(udiff.text.contains("+hi"));

            git_ok_os(temp.path(), &[OsStr::new("add"), raw.as_os_str()]);
            let staged = working_changes(temp.path())?;
            assert!(staged.staged.iter().any(|c| c.path == raw));
        }

        // Non-git directory and path traversal are rejected.
        let non_git = tempfile::tempdir()?;
        assert!(repo_state(non_git.path()).is_err());
        assert!(
            working_diff(
                temp.path(),
                DiffScope::Unstaged,
                Some(Path::new("../escape")),
                DEFAULT_MAX_DIFF_BYTES,
            )
            .is_err()
        );
        Ok(())
    }
}
