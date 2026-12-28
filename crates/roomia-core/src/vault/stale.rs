//! Staleness: whether what a note says about the code may no longer hold. It is computed on read
//! from the note's anchors and `checked`, never stored as a status.
//!
//! - `file#needle`: the window from the first line holding the needle to the next line at the
//!   same or lower indentation (in prose, to the end of the paragraph or section), at most
//!   [`WINDOW_LINES`] lines. A changed window is `maybe outdated`; a needle or file that is gone
//!   is `anchor lost`.
//! - `file` or `folder/`: lines changed since `checked` (per file the larger of added and
//!   removed), uncommitted changes and new files included. At least max([`MIN_CHANGED_LINES`],
//!   10% of the lines) is `maybe outdated`, less is `drift`.
//! - Renames since `checked` are followed. Without git, the hashes taken when the note was filed
//!   are the baseline; with none the state is `unknown`.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ffi::OsStr,
    fs,
    ops::Range,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{
    hex,
    index::{Anchor, Baseline, Entry},
    output, project_git, text,
};

/// The longest needle window, in lines.
pub const WINDOW_LINES: usize = 60;
/// Changed lines below which a file or folder anchor only drifts.
pub const MIN_CHANGED_LINES: usize = 20;
/// Files read under one folder anchor.
const FOLDER_FILES: usize = 5_000;
/// Files larger than this enter the cache key by size and time, not content.
const HASHED_BYTES: u64 = 4 << 20;

/// From least to most worrying; a note takes the worst of its anchors.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Staleness {
    Fresh,
    /// Changed a little; shown only in the app.
    Drift,
    /// No baseline to compare with.
    Unknown,
    MaybeOutdated,
    AnchorLost,
}

impl Staleness {
    pub fn label(self) -> &'static str {
        match self {
            Self::Fresh => "fresh",
            Self::Drift => "drift",
            Self::Unknown => "unknown",
            Self::MaybeOutdated => "maybe outdated",
            Self::AnchorLost => "anchor lost",
        }
    }

    /// Worth a flag next to the note.
    pub fn is_stale(self) -> bool {
        !matches!(self, Self::Fresh | Self::Drift)
    }
}

/// Changed lines that make a file or folder of `lines` lines `maybe outdated`.
pub fn threshold(lines: usize) -> usize {
    MIN_CHANGED_LINES.max(lines.div_ceil(10))
}

fn classify(changed: usize, lines: usize) -> Staleness {
    if changed == 0 {
        Staleness::Fresh
    } else if changed >= threshold(lines) {
        Staleness::MaybeOutdated
    } else {
        Staleness::Drift
    }
}

/// The line range a needle covers in `lines`, or `None` when no line holds it.
pub fn needle_window(lines: &[&str], needle: &str, prose: bool) -> Option<Range<usize>> {
    let start = lines.iter().position(|line| line.contains(needle))?;
    let first = lines[start];
    let heading = if prose { heading_level(first) } else { None };
    let indent = indentation(first);
    let mut end = start + 1;
    while end < lines.len() && end - start < WINDOW_LINES {
        let line = lines[end];
        let stop = match heading {
            Some(level) => heading_level(line).is_some_and(|other| other <= level),
            None if prose => line.trim().is_empty(),
            None => !line.trim().is_empty() && indentation(line) <= indent,
        };
        if stop {
            break;
        }
        end += 1;
    }
    while end > start + 1 && lines[end - 1].trim().is_empty() {
        end -= 1;
    }
    Some(start..end)
}

/// The text of the needle's window in `text`.
pub fn window_text(text: &str, needle: &str, prose: bool) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let range = needle_window(&lines, needle, prose)?;
    Some(lines[range].join("\n"))
}

/// Markdown and plain text windows end at the paragraph or section, not at indentation.
pub fn is_prose(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(OsStr::to_str)
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "md" | "markdown" | "txt" | "rst" | "adoc" | "org"
            )
        })
}

fn indentation(line: &str) -> usize {
    line.chars()
        .take_while(|c| c.is_whitespace())
        .map(|c| if c == '\t' { 4 } else { 1 })
        .sum()
}

fn heading_level(line: &str) -> Option<usize> {
    let hashes = line.chars().take_while(|c| *c == '#').count();
    (hashes > 0 && hashes <= 6 && line[hashes..].starts_with(' ')).then_some(hashes)
}

pub(super) fn count_lines(bytes: &[u8]) -> usize {
    bytes.iter().filter(|byte| **byte == b'\n').count()
        + usize::from(!bytes.is_empty() && !bytes.ends_with(b"\n"))
}

/// Renames since a base commit, from old path to new, by base.
pub(super) type Renames = HashMap<String, BTreeMap<String, String>>;

/// The project the notes talk about, read through git when it is a git checkout.
pub(super) struct Project {
    workspace: PathBuf,
    repo: Option<Repo>,
}

struct Repo {
    head: Option<String>,
    top: PathBuf,
    /// The workspace relative to `top`, with a trailing `/` (empty at the top).
    prefix: String,
}

impl Project {
    pub(super) fn open(workspace: &Path) -> Self {
        let read = |args: &[&str]| output(project_git(workspace).args(args)).map(|out| text(&out));
        let repo = if read(&["rev-parse", "--is-inside-work-tree"]).as_deref() == Some("true") {
            match (
                read(&["rev-parse", "--show-toplevel"]),
                read(&["rev-parse", "--show-prefix"]),
            ) {
                (Some(top), Some(prefix)) => Some(Repo {
                    head: read(&["rev-parse", "--verify", "--quiet", "HEAD"]),
                    top: PathBuf::from(top),
                    prefix,
                }),
                _ => None,
            }
        } else {
            None
        };
        Self {
            workspace: workspace.to_owned(),
            repo,
        }
    }

    pub(super) fn is_git(&self) -> bool {
        self.repo.is_some()
    }

    /// The commit checked out in the project, if any.
    pub(super) fn head(&self) -> Option<&str> {
        self.repo.as_ref()?.head.as_deref()
    }

    /// The content `path` (relative to the workspace) had in the commit `base`.
    pub(super) fn blob(&self, base: &str, path: &str) -> Option<Vec<u8>> {
        let repo = self.repo.as_ref()?;
        output(
            project_git(&self.workspace)
                .args(["cat-file", "blob"])
                .arg(format!("{base}:{}{path}", repo.prefix)),
        )
    }

    /// HEAD plus a fingerprint of the uncommitted changes, or `None` without git (no cache).
    pub(super) fn cache_key(&self) -> Option<String> {
        let repo = self.repo.as_ref()?;
        let status = output(project_git(&self.workspace).args([
            "-c",
            "core.fsmonitor=false",
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--no-renames",
            "--",
            ".",
        ]))?;
        let mut hasher = Sha256::new();
        hasher.update(&status);
        for record in status.split(|byte| *byte == 0) {
            let Some(path) = record.get(3..).filter(|path| !path.is_empty()) else {
                continue;
            };
            let path = repo.top.join(roomia_platform::fs::path_from_bytes(path));
            let Ok(metadata) = fs::symlink_metadata(&path) else {
                continue;
            };
            if metadata.is_file() && metadata.len() <= HASHED_BYTES {
                if let Ok(bytes) = fs::read(&path) {
                    hasher.update(Sha256::digest(&bytes));
                }
            } else {
                hasher.update(metadata.len().to_le_bytes());
                let (mtime, mtime_nsec) = roomia_platform::fs::modified_time(&metadata);
                hasher.update(mtime.to_le_bytes());
                hasher.update(mtime_nsec.to_le_bytes());
            }
        }
        Some(format!(
            "{}:{}",
            repo.head.as_deref().unwrap_or("none"),
            hex(&hasher.finalize())
        ))
    }

    /// Updates where each anchor of `entry` points after the renames since its `checked`.
    pub(super) fn follow(&self, entry: &mut Entry, memo: &mut Renames) {
        if self.repo.is_none() {
            return;
        }
        let Some(base) = entry.checked.as_deref().and_then(|c| self.resolve(c)) else {
            return;
        };
        let renames = memo
            .entry(base.clone())
            .or_insert_with(|| self.renames(&base));
        for anchor in &mut entry.anchors {
            anchor.current = self.moved(anchor, renames);
        }
    }

    /// The worst state among the note's anchors; a note without anchors is fresh. Call
    /// [`Self::follow`] first so renamed anchors are read where they are now.
    pub(super) fn note_state(&self, entry: &Entry) -> Staleness {
        if entry.anchors.is_empty() {
            return Staleness::Fresh;
        }
        let Some(repo) = &self.repo else {
            return entry
                .anchors
                .iter()
                .map(|anchor| match entry.baseline.get(&anchor.raw) {
                    Some(baseline) => self.plain_anchor(anchor, baseline),
                    None => Staleness::Unknown,
                })
                .max()
                .unwrap_or(Staleness::Fresh);
        };
        let Some(base) = entry.checked.as_deref().and_then(|c| self.resolve(c)) else {
            return Staleness::Unknown;
        };
        entry
            .anchors
            .iter()
            .map(|anchor| self.git_anchor(repo, anchor, &base))
            .max()
            .unwrap_or(Staleness::Fresh)
    }

    /// Why the note is `state`, in words, from its worst anchor: `34 lines of src/a.rs
    /// changed`, `src/a.rs#fn run changed`, `src/a.rs is gone`. For the refresh queue.
    pub(super) fn describe(&self, entry: &Entry, state: Staleness) -> String {
        let Some((shown, lines)) = self.evidence(entry, state) else {
            return state.label().to_owned();
        };
        if state == Staleness::AnchorLost {
            return format!("{shown} is gone");
        }
        match lines {
            // Only a folder anchor is shown with a trailing `/`.
            Some(changed) if shown.ends_with('/') => {
                format!("{changed} lines under {shown} changed")
            }
            Some(changed) => format!("{changed} lines of {shown} changed"),
            None => format!("{shown} changed"),
        }
    }

    /// The anchor that put the note in `state`, as [`Self::describe`] shows it, and the lines
    /// changed under it when git can count them. `None` for a note without anchors.
    pub(super) fn evidence(
        &self,
        entry: &Entry,
        state: Staleness,
    ) -> Option<(String, Option<usize>)> {
        let anchor = entry
            .anchors
            .iter()
            .find(|anchor| self.anchor_state(entry, anchor) == state)
            .or_else(|| entry.anchors.first())?;
        let current = anchor.current_path();
        let shown = match &anchor.needle {
            Some(needle) => format!("{current}#{needle}"),
            None if anchor.folder => format!("{current}/"),
            None => current.to_owned(),
        };
        let base = entry.checked.as_deref().and_then(|c| self.resolve(c));
        let lines = match (&anchor.needle, base) {
            (None, Some(base)) if self.repo.is_some() && state != Staleness::AnchorLost => {
                self.numstat(&base, &anchor.path, current)
            }
            _ => None,
        };
        Some((shown, lines))
    }

    /// The state of one anchor of `entry`, as [`Self::note_state`] reads it.
    fn anchor_state(&self, entry: &Entry, anchor: &Anchor) -> Staleness {
        match &self.repo {
            Some(repo) => match entry.checked.as_deref().and_then(|c| self.resolve(c)) {
                Some(base) => self.git_anchor(repo, anchor, &base),
                None => Staleness::Unknown,
            },
            None => match entry.baseline.get(&anchor.raw) {
                Some(baseline) => self.plain_anchor(anchor, baseline),
                None => Staleness::Unknown,
            },
        }
    }

    /// The anchor's content now, as a baseline for projects without git. `None` when it is gone.
    pub(super) fn measure(&self, anchor: &Anchor) -> Option<Baseline> {
        let path = self.workspace.join(&anchor.path);
        if anchor.folder {
            if !path.is_dir() {
                return None;
            }
            let mut files = Vec::new();
            walk_files(&path, &path, &mut files);
            files.sort();
            let mut hasher = Sha256::new();
            let mut lines = 0;
            for file in files {
                let Ok(bytes) = fs::read(path.join(&file)) else {
                    continue;
                };
                hasher.update(file.as_bytes());
                hasher.update([0]);
                hasher.update(Sha256::digest(&bytes));
                lines += count_lines(&bytes);
            }
            return Some(Baseline {
                hash: hex(&hasher.finalize()),
                lines,
            });
        }
        let bytes = fs::read(&path).ok()?;
        match &anchor.needle {
            Some(needle) => {
                let window = window_text(
                    &String::from_utf8_lossy(&bytes),
                    needle,
                    is_prose(&anchor.path),
                )?;
                Some(Baseline {
                    hash: hex(&Sha256::digest(window.as_bytes())),
                    lines: window.lines().count(),
                })
            }
            None => Some(Baseline {
                hash: hex(&Sha256::digest(&bytes)),
                lines: count_lines(&bytes),
            }),
        }
    }

    /// Without git only the line count can tell a small edit from a large one, so a file or
    /// folder whose count moved less than the threshold is `drift`.
    fn plain_anchor(&self, anchor: &Anchor, baseline: &Baseline) -> Staleness {
        let Some(now) = self.measure(anchor) else {
            return Staleness::AnchorLost;
        };
        if now.hash == baseline.hash {
            Staleness::Fresh
        } else if anchor.needle.is_some()
            || now.lines.abs_diff(baseline.lines) >= threshold(now.lines)
        {
            Staleness::MaybeOutdated
        } else {
            Staleness::Drift
        }
    }

    fn git_anchor(&self, repo: &Repo, anchor: &Anchor, base: &str) -> Staleness {
        let current = anchor.current_path();
        if anchor.folder {
            return self.git_folder(repo, anchor, base);
        }
        let Ok(new) = fs::read(self.workspace.join(current)) else {
            return Staleness::AnchorLost;
        };
        let Some(old) = self.blob(base, &anchor.path) else {
            // The file did not exist at `checked`: nothing to compare with.
            return Staleness::Unknown;
        };
        // A file restored after a committed delete is untracked, which `git diff` counts as gone.
        if old == new {
            return Staleness::Fresh;
        }
        if let Some(needle) = &anchor.needle {
            let prose = is_prose(current);
            let before = window_text(&String::from_utf8_lossy(&old), needle, prose);
            let after = window_text(&String::from_utf8_lossy(&new), needle, prose);
            return match (before, after) {
                (_, None) => Staleness::AnchorLost,
                (None, Some(_)) => Staleness::Unknown,
                (Some(before), Some(after)) if before == after => Staleness::Fresh,
                _ => Staleness::MaybeOutdated,
            };
        }
        match self.numstat(base, &anchor.path, current) {
            Some(changed) => classify(changed, count_lines(&new)),
            None => Staleness::Unknown,
        }
    }

    fn git_folder(&self, repo: &Repo, anchor: &Anchor, base: &str) -> Staleness {
        let current = anchor.current_path();
        if !self.workspace.join(current).is_dir() {
            return Staleness::AnchorLost;
        }
        let existed = output(
            project_git(&self.workspace)
                .args(["cat-file", "-t"])
                .arg(format!("{base}:{}{}", repo.prefix, anchor.path)),
        )
        .is_some_and(|out| out.trim_ascii() == b"tree");
        if !existed {
            return Staleness::Unknown;
        }
        let Some(diff) = self.numstat_output(base, &anchor.path, current) else {
            return Staleness::Unknown;
        };
        let mut lines = 0;
        let mut added = 0;
        // Untracked files that are as they were at `base`, by their path then.
        let mut restored = HashSet::new();
        for (file, tracked) in self.folder_files(current) {
            let Ok(bytes) = fs::read(self.workspace.join(&file)) else {
                continue;
            };
            let count = count_lines(&bytes);
            lines += count;
            if tracked {
                continue;
            }
            let old = file
                .strip_prefix(current)
                .map(|suffix| format!("{}{suffix}", anchor.path));
            // Only a path the diff reports is worth reading from `base`.
            match old.filter(|old| {
                let field = format!("\t{old}");
                diff.split(|byte| *byte == 0)
                    .any(|record| record.ends_with(field.as_bytes()))
            }) {
                Some(old) if self.blob(base, &old).as_ref() == Some(&bytes) => {
                    restored.insert(old);
                }
                _ => added += count,
            }
        }
        classify(sum_numstat(&diff, &restored) + added, lines)
    }

    /// Lines added plus removed between `base` and the working tree, renames paired up.
    fn numstat(&self, base: &str, path: &str, current: &str) -> Option<usize> {
        self.numstat_output(base, path, current)
            .map(|out| sum_numstat(&out, &HashSet::new()))
    }

    /// The `git diff --numstat -z` output [`Self::numstat`] adds up.
    fn numstat_output(&self, base: &str, path: &str, current: &str) -> Option<Vec<u8>> {
        let mut command = project_git(&self.workspace);
        command
            .args([
                "diff",
                "--numstat",
                "-z",
                "-M",
                "--no-ext-diff",
                "--no-textconv",
                "--relative",
            ])
            .arg(base)
            .args(["--", path]);
        if current != path {
            command.arg(current);
        }
        output(&mut command)
    }

    /// Files under `folder` (tracked, then new ones not ignored), with whether git tracks them.
    fn folder_files(&self, folder: &str) -> Vec<(String, bool)> {
        let mut files = Vec::new();
        for (tracked, which) in [(true, "--cached"), (false, "--others")] {
            files.extend(
                self.listed(which, folder)
                    .into_iter()
                    .map(|path| (path, tracked)),
            );
        }
        files
    }

    /// Files `git ls-files` lists under `folder` with `which` (`--cached` or `--others`).
    fn listed(&self, which: &str, folder: &str) -> Vec<String> {
        output(project_git(&self.workspace).args([
            "ls-files",
            "-z",
            which,
            "--exclude-standard",
            "--",
            folder,
        ]))
        .map(|out| nul_paths(&out))
        .unwrap_or_default()
    }

    /// New files git does not track yet, ignored ones left out.
    pub(super) fn untracked(&self) -> Vec<String> {
        if self.repo.is_none() {
            return Vec::new();
        }
        self.listed("--others", ".")
    }

    /// Tracked files that differ between `base` and the working tree and still exist.
    pub(super) fn changed_since(&self, base: &str) -> Vec<String> {
        output(
            project_git(&self.workspace)
                .args([
                    "diff",
                    "--name-only",
                    "-z",
                    "--no-renames",
                    "--diff-filter=d",
                    "--no-ext-diff",
                    "--relative",
                ])
                .arg(base)
                .args(["--", "."]),
        )
        .map(|out| nul_paths(&out))
        .unwrap_or_default()
    }

    /// The full commit id of a `checked` value, when it names a commit.
    pub(super) fn resolve(&self, checked: &str) -> Option<String> {
        if checked.len() < 4 || !checked.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        output(
            project_git(&self.workspace)
                .args(["rev-parse", "--verify", "--quiet"])
                .arg(format!("{checked}^{{commit}}")),
        )
        .map(|out| text(&out))
    }

    /// Files renamed between `base` and the working tree, old path to new.
    pub(super) fn renames(&self, base: &str) -> BTreeMap<String, String> {
        let mut renames = BTreeMap::new();
        let Some(out) = output(
            project_git(&self.workspace)
                .args([
                    "diff",
                    "--name-status",
                    "-z",
                    "-M",
                    "--no-ext-diff",
                    "--relative",
                ])
                .arg(base)
                .args(["--", "."]),
        ) else {
            return renames;
        };
        let tokens: Vec<String> = out
            .split(|byte| *byte == 0)
            .filter(|token| !token.is_empty())
            .map(|token| String::from_utf8_lossy(token).into_owned())
            .collect();
        let mut index = 0;
        while index < tokens.len() {
            let kind = tokens[index].as_bytes().first().copied();
            if matches!(kind, Some(b'R' | b'C')) {
                if kind == Some(b'R')
                    && let (Some(from), Some(to)) = (tokens.get(index + 1), tokens.get(index + 2))
                {
                    renames.insert(from.clone(), to.clone());
                }
                index += 3;
            } else {
                index += 2;
            }
        }
        renames
    }

    /// Where a rename took the anchor, if it moved. A folder that is gone follows the first file
    /// renamed out of it to the folder that file now sits in.
    fn moved(&self, anchor: &Anchor, renames: &BTreeMap<String, String>) -> Option<String> {
        if !anchor.folder {
            return renames.get(&anchor.path).cloned();
        }
        if self.workspace.join(&anchor.path).is_dir() {
            return None;
        }
        renames.iter().find_map(|(from, to)| {
            let suffix = from.strip_prefix(anchor.path.as_str())?.strip_prefix('/')?;
            let folder = to.strip_suffix(suffix)?.strip_suffix('/')?;
            Some(folder.to_owned())
        })
    }
}

/// The paths in a `-z` listing, at most [`FOLDER_FILES`].
fn nul_paths(out: &[u8]) -> Vec<String> {
    out.split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .take(FOLDER_FILES)
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect()
}

/// Changed lines in `git diff --numstat -z` output: per file the larger of lines added and lines
/// removed, so an edited line counts once. A binary change counts as one. Paths in `skip` are left
/// out, unless they are part of a rename.
fn sum_numstat(out: &[u8], skip: &HashSet<String>) -> usize {
    let records: Vec<&[u8]> = out.split(|byte| *byte == 0).collect();
    let mut total = 0;
    let mut index = 0;
    while index < records.len() {
        let record = String::from_utf8_lossy(records[index]);
        index += 1;
        if record.is_empty() {
            continue;
        }
        let mut fields = record.splitn(3, '\t');
        let added = fields.next().unwrap_or_default();
        let removed = fields.next().unwrap_or_default();
        let path = fields.next().unwrap_or_default();
        if path.is_empty() {
            // A rename: its old and new paths are the next two records.
            index += 2;
        } else if skip.contains(path) {
            continue;
        }
        total += added
            .parse::<usize>()
            .unwrap_or(1)
            .max(removed.parse::<usize>().unwrap_or(1));
    }
    total
}

/// Files under `dir` relative to `root`, skipping dot folders and build output.
fn walk_files(root: &Path, dir: &Path, out: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if out.len() >= FOLDER_FILES {
            return;
        }
        let name = entry.file_name();
        if roomia_platform::fs::os_str_to_bytes(&name).starts_with(b".")
            || name == "target"
            || name == "node_modules"
        {
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if kind.is_dir() {
            walk_files(root, &path, out);
        } else if kind.is_file()
            && let Ok(relative) = path.strip_prefix(root)
        {
            out.push(relative.to_string_lossy().into_owned());
        }
    }
}

#[cfg(test)]
mod landing_tests {
    use std::fmt::Write as _;

    use chrono::Local;
    use tempfile::TempDir;

    use super::super::{
        CODE_WRITER, INVENTORY_FILE, Landed, Landing, NoteActor, NoteChange, Vault, garden,
        generated,
        inventory::{self, Options},
        note::replace_field,
        route::QueueEntry,
        text,
    };
    use super::*;

    struct Fixture {
        _dir: TempDir,
        workspace: PathBuf,
        room: PathBuf,
        vault: Vault,
    }

    impl Fixture {
        fn new(files: &[(&str, String)]) -> Self {
            let dir = tempfile::Builder::new()
                .prefix("roomia-landing-")
                .tempdir()
                .expect("temporary folder");
            let workspace =
                roomia_platform::fs::canonicalize(dir.path()).expect("canonical folder");
            let room = workspace.join(".roomia");
            let fixture = Self {
                vault: Vault::at(&room, &workspace),
                room,
                workspace,
                _dir: dir,
            };
            fixture.write(".gitignore", ".roomia/\n");
            for (rel, body) in files {
                fixture.write(rel, body);
            }
            fixture.git(&["init", "--quiet", "--initial-branch=main"]);
            fixture.commit("Start");
            fs::create_dir_all(&fixture.room).expect("room");
            Vault::init(&fixture.room, &fixture.workspace).expect("vault init");
            fixture
        }

        fn write(&self, rel: &str, body: &str) {
            let path = self.workspace.join(rel);
            fs::create_dir_all(path.parent().expect("parent")).expect("folders");
            fs::write(path, body).expect("write");
        }

        fn git(&self, args: &[&str]) -> String {
            let out = crate::test_git(&self.workspace)
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                    "-c",
                    "commit.gpgSign=false",
                ])
                .args(args)
                .output()
                .expect("run git");
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            text(&out.stdout)
        }

        fn commit(&self, message: &str) -> String {
            self.git(&["add", "--all"]);
            self.git(&["commit", "--quiet", "-m", message]);
            self.git(&["rev-parse", "HEAD"])
        }

        fn note(&self, rel: &str) -> String {
            fs::read_to_string(self.vault.root().join(rel)).expect("read note")
        }

        fn set_note(&self, rel: &str, body: &str) {
            let path = self.vault.root().join(rel);
            fs::create_dir_all(path.parent().expect("parent")).expect("folders");
            fs::write(path, body).expect("write note");
        }

        fn land(&self, job: &str, paths: &[&str]) -> Landed {
            let paths: Vec<String> = paths.iter().map(|path| (*path).to_owned()).collect();
            self.vault
                .after_landing(&Landing {
                    job,
                    paths: &paths,
                    at: Local::now().fixed_offset(),
                })
                .expect("after landing")
        }

        fn queue(&self) -> Vec<QueueEntry> {
            garden::read_queue(&self.room).expect("queue")
        }

        fn clear_queue(&self) {
            fs::remove_file(self.room.join("vault-queue.json")).expect("clear queue");
        }
    }

    fn functions(prefix: &str, count: usize) -> String {
        let mut body = String::new();
        for number in 0..count {
            let _ = writeln!(body, "pub fn {prefix}_{number}() {{}}");
        }
        body
    }

    #[test]
    fn a_landing_that_changes_40_lines_queues_the_note_and_updates_its_region() {
        let big = format!("//! The big file.\n\n{}", functions("old", 50));
        let small = format!("//! The small file.\n\n{}", functions("tiny", 30));
        let manifest = "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n";
        let fixture = Fixture::new(&[
            ("Cargo.toml", manifest.into()),
            (
                "src/lib.rs",
                "//! The fixture crate.\n\npub mod big;\npub mod small;\n".into(),
            ),
            ("src/big.rs", big.clone()),
            ("src/small.rs", small.clone()),
        ]);
        let found = inventory::collect(
            &fixture.workspace,
            &Options {
                room: Some(fixture.room.clone()),
                ..Options::default()
            },
        )
        .expect("inventory");
        inventory::save(&fixture.room.join(INVENTORY_FILE), &found).expect("save inventory");
        assert!(!fixture.vault.scaffolded());
        crate::scaffold::scaffold(
            &fixture.vault,
            &found,
            true,
            crate::scaffold::Origin::Landing,
        )
        .expect("scaffold");
        assert!(fixture.vault.scaffolded());
        // The gardener wrote both notes.
        for rel in ["files/big.rs.md", "files/small.rs.md"] {
            let written = replace_field(&fixture.note(rel), "status", Some("written"));
            fixture.set_note(rel, &written);
        }
        fixture.vault.commit(CODE_WRITER, "Garden").expect("commit");

        // The landed job: 40 new functions in big.rs, a two-line edit in small.rs, a new file.
        fixture.write("src/big.rs", &format!("{big}{}", functions("added", 40)));
        let edited = small
            .replace("tiny_0()", "tiny_a()")
            .replace("tiny_1()", "tiny_b()");
        fixture.write("src/small.rs", &edited);
        let fresh = format!("//! A new file.\n\n{}", functions("fresh", 60));
        fixture.write("src/fresh.rs", &fresh);
        fixture.write(
            "src/lib.rs",
            "//! The fixture crate.\n\npub mod big;\npub mod fresh;\npub mod small;\n",
        );
        fixture.commit("Job work");
        let paths = ["src/big.rs", "src/small.rs", "src/fresh.rs", "src/lib.rs"];
        let landed = fixture.land("j40ab", &paths);

        assert!(landed.warnings.is_empty(), "{:?}", landed.warnings);
        assert_eq!(landed.stale, ["files/big.rs.md"]);
        let report = landed.scaffold.expect("scaffold ran");
        assert!(report.committed && report.created >= 1, "{report:?}");

        let note = fixture.note("files/big.rs.md");
        let defines = generated::get_region(&note, "defines").expect("defines region");
        assert!(defines.contains("added_39"), "{defines}");
        assert!(note.contains("status: written"), "{note}");
        assert!(
            generated::get_region(&fixture.note("files/fresh.rs.md"), "defines")
                .is_some_and(|region| region.contains("fresh_0"))
        );

        let queue = fixture.queue();
        let big_entry = queue
            .iter()
            .find(|entry| entry.path == "files/big.rs.md")
            .expect("queued");
        assert_eq!(big_entry.priority, garden::PRIORITY_STALE);
        assert!(
            big_entry.reason.contains("40 lines of src/big.rs changed")
                && big_entry.reason.contains("job j40ab"),
            "{}",
            big_entry.reason
        );
        assert_eq!(big_entry.job.as_deref(), Some("j40ab"));
        let stub = queue
            .iter()
            .find(|entry| entry.path == "files/fresh.rs.md")
            .expect("stub queued");
        assert_eq!(stub.priority, garden::PRIORITY_STUB);
        assert!(
            !queue.iter().any(|entry| entry.path == "files/small.rs.md"),
            "{queue:?}"
        );

        // Landing the same paths again changes no note: only Start.md, which lists the queue
        // written after the first scaffold run, and then nothing at all.
        let again = fixture.land("j40ab", &paths);
        assert_eq!(again.queued, 0);
        assert_eq!(fixture.queue(), queue);
        if again.scaffold.expect("scaffold ran").committed {
            let changed =
                output(
                    fixture
                        .vault
                        .vault_git()
                        .args(["diff", "--name-only", "HEAD~1", "HEAD"]),
                )
                .map(|out| text(&out))
                .unwrap_or_default();
            assert_eq!(changed, "Start.md");
        }
        let third = fixture.land("j40ab", &paths);
        assert!(!third.scaffold.expect("scaffold ran").committed);
        assert_eq!(fixture.queue(), queue);
    }

    #[test]
    fn without_a_scaffold_only_staleness_is_queued() {
        let body = functions("old", 50);
        let fixture = Fixture::new(&[("src/a.rs", body.clone())]);
        let head = fixture.git(&["rev-parse", "HEAD"]);
        fixture.set_note(
            "knowledge/how-a-works.md",
            &format!(
                "---\ntype: how\nsummary: How a works\nwriter: claude2\ncreated: 2026-12-07\n\
                 checked: {head}\npaths:\n  - src/a.rs\n---\nHow a works\n"
            ),
        );
        fixture.set_note(
            "user/mine.md",
            "---\nsummary: Mine\npaths:\n  - src/a.rs\n---\nMine\n",
        );
        fs::write(fixture.room.join(INVENTORY_FILE), "{}").expect("inventory");
        fixture.write("src/a.rs", &format!("{body}{}", functions("new", 25)));
        fixture.commit("Job work");

        let landed = fixture.land("jstal", &["src/a.rs"]);
        assert!(landed.scaffold.is_none());
        assert_eq!(landed.stale, ["knowledge/how-a-works.md"]);
        let queue = fixture.queue();
        assert_eq!(queue.len(), 1, "{queue:?}");
        assert!(
            queue[0]
                .reason
                .starts_with("maybe outdated since job jstal: 25 lines of src/a.rs changed"),
            "{}",
            queue[0].reason
        );
        assert!(
            fs::read_dir(fixture.vault.root().join("files"))
                .expect("files")
                .next()
                .is_none()
        );

        // A landing that does not touch the anchor queues nothing.
        fixture.clear_queue();
        let landed = fixture.land("jelse", &["README.md"]);
        assert!(landed.stale.is_empty() && fixture.queue().is_empty());
    }

    fn anchored(checked: &str, paths: &str) -> String {
        format!(
            "---\ntype: how\nsummary: How it works\nwriter: claude2\ncreated: 2026-12-07\n\
             checked: {checked}\npaths: [{paths}]\n---\nHow it works\n"
        )
    }

    #[test]
    fn a_deleted_source_is_fresh_again_once_restored() {
        let body = functions("old", 50);
        let fixture = Fixture::new(&[("src/a.rs", body.clone())]);
        let head = fixture.git(&["rev-parse", "HEAD"]);
        for (rel, paths) in [
            ("knowledge/file.md", "src/a.rs"),
            ("knowledge/needle.md", "src/a.rs#fn old_0"),
            ("knowledge/folder.md", "src/"),
        ] {
            fixture.set_note(rel, &anchored(&head, paths));
        }
        // A folder that is still there has not lost its anchor: its lines changed.
        let check = |expected: Staleness| {
            let found = fixture.vault.notes("src/a.rs").expect("notes");
            assert_eq!(found.len(), 3);
            for note in found {
                let expected = match expected {
                    Staleness::AnchorLost if note.path == "knowledge/folder.md" => {
                        Staleness::MaybeOutdated
                    }
                    other => other,
                };
                assert_eq!(note.state, expected, "{}", note.path);
            }
        };
        let source = fixture.workspace.join("src/a.rs");

        // Deleted and restored without a commit. The folder stays, with another file in it.
        fixture.write("src/keep.txt", "");
        fs::remove_file(&source).expect("remove");
        check(Staleness::AnchorLost);
        fixture.write("src/a.rs", &body);
        check(Staleness::Fresh);

        // The delete committed, the restored file still untracked.
        fs::remove_file(&source).expect("remove");
        fixture.commit("Delete");
        check(Staleness::AnchorLost);
        fixture.write("src/a.rs", &body);
        check(Staleness::Fresh);

        // Then committed too.
        fixture.commit("Restore");
        check(Staleness::Fresh);
    }

    #[test]
    fn one_changed_source_of_several_makes_the_note_stale() {
        let body = functions("b", 50);
        let fixture = Fixture::new(&[("src/a.rs", functions("a", 50)), ("src/b.rs", body.clone())]);
        let head = fixture.git(&["rev-parse", "HEAD"]);
        fixture.set_note("knowledge/both.md", &anchored(&head, "src/a.rs, src/b.rs"));
        fixture.write("src/b.rs", &format!("{body}{}", functions("new", 25)));
        fixture.commit("Change b");

        // Asked through the unchanged source, the note is still stale, and names the other one.
        let found = fixture.vault.notes("src/a.rs").expect("notes");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].state, Staleness::MaybeOutdated);
        fixture.land("jmult", &["src/b.rs"]);
        let queue = fixture.queue();
        assert_eq!(queue.len(), 1, "{queue:?}");
        assert!(
            queue[0].reason.contains("25 lines of src/b.rs changed"),
            "{}",
            queue[0].reason
        );
    }

    #[test]
    fn a_change_below_the_threshold_is_not_queued() {
        let body = functions("old", 50);
        let fixture = Fixture::new(&[("src/a.rs", body.clone())]);
        let head = fixture.git(&["rev-parse", "HEAD"]);
        fixture.set_note(
            "knowledge/how-a-works.md",
            &format!(
                "---\ntype: how\nsummary: How a works\nwriter: claude2\ncreated: 2026-12-07\n\
                 checked: {head}\npaths:\n  - src/a.rs\n---\nHow a works\n"
            ),
        );
        fixture.write("src/a.rs", &format!("{body}{}", functions("new", 5)));
        fixture.commit("Small change");
        let landed = fixture.land("jsmal", &["src/a.rs"]);
        assert!(landed.stale.is_empty() && fixture.queue().is_empty());
    }

    #[test]
    fn a_mark_by_the_person_is_queued_first_and_once() {
        let fixture = Fixture::new(&[("src/a.rs", functions("a", 5))]);
        fixture.set_note(
            "knowledge/merge-lock.md",
            "---\ntype: how\nsummary: How the merge lock works\nwriter: claude2\n\
             created: 2026-12-07\n---\nHow the merge lock works\n",
        );
        fixture.set_note(
            "knowledge/queue-order.md",
            "---\ntype: how\nsummary: Queue order\nwriter: codex\ncreated: 2026-12-07\n\
             status: outdated\n---\nQueue order\n\n\
             - 2026-12-07T09:00:00+00:00 claude2 (job j1): marked outdated: wrong order\n",
        );
        for (writer, rel) in [
            ("claude2", "knowledge/merge-lock.md"),
            ("codex", "knowledge/queue-order.md"),
        ] {
            fixture
                .vault
                .commit_paths(writer, "Note", &[rel])
                .expect("commit");
        }
        fixture
            .vault
            .change_note(
                NoteActor::User,
                "merge-lock",
                NoteChange::Mark {
                    status: "wrong".into(),
                    reason: Some("the lock is per room".into()),
                },
            )
            .expect("mark");

        fixture.land("jmark", &[]);
        let queue = fixture.queue();
        assert_eq!(queue.len(), 1, "{queue:?}");
        assert_eq!(queue[0].path, "knowledge/merge-lock.md");
        assert_eq!(queue[0].priority, garden::PRIORITY_MARKED);
        assert_eq!(queue[0].reason, "marked wrong: the lock is per room");

        // A batch took it off; the same mark is not queued again.
        fixture.clear_queue();
        fixture.land("jnext", &["src/a.rs"]);
        assert!(fixture.queue().is_empty());
    }

    #[test]
    fn person_marks_are_told_from_job_corrections() {
        let text = [
            "x",
            "- 2026-12-07T09:00:00+00:00 claude2 (job j1): marked outdated: no",
            "- 2026-12-07T10:00:00.5+01:00 user: marked wrong: yes",
            "- 2026-12-07T11:00:00+00:00 user: a comment",
        ]
        .join("\n");
        let (at, said) = garden::person_mark(&text).expect("mark");
        assert_eq!(said, "marked wrong: yes");
        assert_eq!(at.to_rfc3339(), "2026-12-07T10:00:00.500+01:00");
        assert!(
            garden::person_mark("- 2026-12-07T09:00:00+00:00 c (job j): marked wrong: x").is_none()
        );
    }
}
