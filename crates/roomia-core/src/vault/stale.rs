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
    collections::{BTreeMap, HashMap},
    ffi::OsStr,
    fs,
    ops::Range,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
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
            let path = repo.top.join(OsStr::from_bytes(path));
            let Ok(metadata) = fs::symlink_metadata(&path) else {
                continue;
            };
            if metadata.is_file() && metadata.len() <= HASHED_BYTES {
                if let Ok(bytes) = fs::read(&path) {
                    hasher.update(Sha256::digest(&bytes));
                }
            } else {
                hasher.update(metadata.len().to_le_bytes());
                hasher.update(metadata.mtime().to_le_bytes());
                hasher.update(metadata.mtime_nsec().to_le_bytes());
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
        let Some(old) = output(
            project_git(&self.workspace)
                .args(["cat-file", "blob"])
                .arg(format!("{base}:{}{}", repo.prefix, anchor.path)),
        ) else {
            // The file did not exist at `checked`: nothing to compare with.
            return Staleness::Unknown;
        };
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
        let Some(mut changed) = self.numstat(base, &anchor.path, current) else {
            return Staleness::Unknown;
        };
        let mut lines = 0;
        for (file, tracked) in self.folder_files(current) {
            let Ok(bytes) = fs::read(self.workspace.join(&file)) else {
                continue;
            };
            let count = count_lines(&bytes);
            lines += count;
            if !tracked {
                changed += count;
            }
        }
        classify(changed, lines)
    }

    /// Lines added plus removed between `base` and the working tree, renames paired up.
    fn numstat(&self, base: &str, path: &str, current: &str) -> Option<usize> {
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
        output(&mut command).map(|out| sum_numstat(&out))
    }

    /// Files under `folder` (tracked, then new ones not ignored), with whether git tracks them.
    fn folder_files(&self, folder: &str) -> Vec<(String, bool)> {
        let mut files = Vec::new();
        for (tracked, which) in [(true, "--cached"), (false, "--others")] {
            let Some(out) = output(project_git(&self.workspace).args([
                "ls-files",
                "-z",
                which,
                "--exclude-standard",
                "--",
                folder,
            ])) else {
                continue;
            };
            files.extend(
                out.split(|byte| *byte == 0)
                    .filter(|path| !path.is_empty())
                    .take(FOLDER_FILES)
                    .map(|path| (String::from_utf8_lossy(path).into_owned(), tracked)),
            );
        }
        files
    }

    /// The full commit id of a `checked` value, when it names a commit.
    fn resolve(&self, checked: &str) -> Option<String> {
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
    fn renames(&self, base: &str) -> BTreeMap<String, String> {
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

/// Changed lines in `git diff --numstat -z` output: per file the larger of lines added and lines
/// removed, so an edited line counts once. A binary change counts as one.
fn sum_numstat(out: &[u8]) -> usize {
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
        if fields.next().unwrap_or_default().is_empty() {
            // A rename: its old and new paths are the next two records.
            index += 2;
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
        if name.as_bytes().starts_with(b".") || name == "target" || name == "node_modules" {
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
