//! Keeping the disk index (plan H12, `vault_index.rs`) in step with the vault: the writer lock,
//! which files belong in it, the stat walk, the `git diff` since the index's HEAD, reading changed
//! notes from disk, and the pure decision of what a refresh must read again.
//!
//! `memory_read::refresh` runs all of this on a background thread at every poll and builds the
//! snapshot from the index; `memory_read::read_from_index` only opens the file (the early paint).
//!
//! Bodies on demand (H13): a snapshot holds stubs (frontmatter from the index's schema-2 record,
//! the title line, no body) plus `GraphNote` facts; backlinks, filters and the graph read the
//! facts. A refresh reads only the notes the stat walk or `git diff` names; an unchanged vault
//! reads no `.md` at all. The note view and the search read bodies through `note_body` (one
//! file per open note, held in an LRU sized by `Knobs::memory_body_cache`; search scans chunks
//! on a background thread). The one lazy full read left is the staleness pass
//! (`memory_read::staleness`, core's `all_notes`): staleness depends on the project's code,
//! which no note file shows, so it runs on a room's first refresh and then once a minute
//! (`STALENESS_EVERY`), and its bodies are dropped once the states are in the index. A note made
//! between passes shows `Unknown` until the next one. When the index cannot be used, the
//! refresh falls back to the full read and keeps only stubs from it.

use std::{
    collections::{BTreeSet, HashMap},
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use roomia_core::vault::{pages::WIKI_FOLDER, schema::TEMPLATES_FOLDER, stale::Staleness};

use super::hardware::HardwareLevel;
use super::lands::is_wiki;
use super::vault_index::{
    BuildMeta, NoteSource, SourceNote, StatRow, VaultIndex, paths_from_name_status,
    paths_from_stat_walk,
};

/// One writer per index: an OS advisory lock on `index.lock` next to the index file. It is
/// released when dropped and when the process dies, so a crash never leaves the index locked.
/// Readers take no lock: `write_atomic` renames whole files into place.
#[derive(Debug)]
pub struct IndexLock {
    _file: File,
}

impl IndexLock {
    /// The lock file for `index` (`.../index.bin` → `.../index.lock`).
    pub fn path_for(index: &Path) -> PathBuf {
        index.with_extension("lock")
    }

    /// Takes the lock without waiting: `Ok(None)` when another writer (this process or another
    /// app instance) holds it.
    pub fn try_acquire(index: &Path) -> std::io::Result<Option<Self>> {
        let path = Self::path_for(index);
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)?;
        match roomia_platform::fs::FileLock::try_lock_file(&file) {
            Ok(()) => Ok(Some(Self { _file: file })),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(error)) => Err(error),
        }
    }
}

/// Whether the vault-relative `path` is in the index: the notes `Vault::all_notes(true)` lists, the
/// root maps (`Start.md`, `Guide.md`) and, with `wiki` (the room's `[vault] wiki`), the wiki's
/// pages, which only the app shows: core and the agents never read them as notes. Markdown, no dot
/// folder or file anywhere, not the top `index.md`, nothing under the top templates folder.
pub fn is_indexed_path(path: &str, wiki: bool) -> bool {
    path.ends_with(".md")
        && path != "index.md"
        && !path.starts_with(&format!("{TEMPLATES_FOLDER}/"))
        && (wiki || !is_wiki(path))
        && path
            .split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.'))
}

/// Size and mtime of every indexed file under `root`, sorted by path: the notes and, with `wiki`,
/// the wiki's pages (see [`is_indexed_path`]). Reads no file content.
pub fn stat_walk(root: &Path, wiki: bool) -> Vec<StatRow> {
    let mut rows = Vec::new();
    walk(root, root, wiki, &mut rows);
    rows.sort_by(|a, b| a.path.cmp(&b.path));
    rows
}

/// Whether the periodic sync stats the vault's files: on Light it does not, because the
/// low-power mode has no need (an empty walk would read as "all notes deleted").
pub fn stat_walk_periodic(level: HardwareLevel) -> bool {
    level != HardwareLevel::Light
}

fn walk(root: &Path, dir: &Path, wiki: bool, rows: &mut Vec<StatRow>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let path = entry.path();
        let Some(rel) = path
            .strip_prefix(root)
            .ok()
            .and_then(Path::to_str)
            .map(|rel| rel.replace('\\', "/"))
        else {
            continue;
        };
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            if rel != TEMPLATES_FOLDER && (wiki || rel != WIKI_FOLDER) {
                walk(root, &path, wiki, rows);
            }
        } else if kind.is_file()
            && is_indexed_path(&rel, wiki)
            && let Ok(meta) = entry.metadata()
        {
            rows.push(StatRow {
                path: rel,
                size: meta.len(),
                mtime_ns: mtime_ns(&meta),
            });
        }
    }
}

/// Modification time in ns since the Unix epoch; 0 when the platform has none.
pub fn mtime_ns(meta: &fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |since| {
            i64::try_from(since.as_nanos()).unwrap_or(i64::MAX)
        })
}

/// Reads notes from the vault on disk for `VaultIndex::update` and rebuilds. The staleness comes
/// from the last full read (`states`), else from the old record, else `Unknown`: it depends on
/// the project's code, not on the note file, and only the full read computes it. A wiki page is not
/// a note and is never stale: its own text says which claims need a look.
pub struct DiskSource<'a> {
    pub root: &'a Path,
    pub states: &'a HashMap<String, Staleness>,
    pub old: Option<&'a VaultIndex>,
    /// Whether the wiki's pages are indexed; without them a page reads as gone.
    pub wiki: bool,
    /// Files read, for the tests and the report.
    pub reads: usize,
}

impl NoteSource for DiskSource<'_> {
    fn read(&mut self, path: &str) -> Option<SourceNote> {
        if !is_indexed_path(path, self.wiki) {
            return None;
        }
        let full = self.root.join(path);
        // Stat before reading: an edit during the read leaves a newer mtime for the next walk.
        let meta = fs::metadata(&full).ok().filter(fs::Metadata::is_file)?;
        self.reads += 1;
        let text = super::note_body::read_text(&full).ok()?;
        let known = || {
            self.states.get(path).copied().or_else(|| {
                let old = self.old?;
                Some(old.get(old.find(path)?)?.state())
            })
        };
        let state = if is_wiki(path) {
            Staleness::Fresh
        } else {
            known().unwrap_or(Staleness::Unknown)
        };
        Some(SourceNote {
            path: path.to_owned(),
            text,
            state,
            size: meta.len(),
            mtime_ns: mtime_ns(&meta),
        })
    }
}

/// `git rev-parse --verify HEAD` in `dir`; `None` outside git or before the first commit.
pub fn git_head(dir: &Path) -> Option<String> {
    let out = roomia_platform::programs::git()
        .args(["rev-parse", "--verify", "--quiet", "HEAD"])
        .current_dir(dir)
        .output()
        .ok()?;
    let head = String::from_utf8(out.stdout).ok()?.trim().to_owned();
    (out.status.success() && !head.is_empty()).then_some(head)
}

/// The indexed `.md` paths changed between two commits, relative to `dir` (the vault root, which
/// may sit inside a larger repository). `None` when git cannot tell (a commit is gone): the stat
/// walk still catches every changed file, it only costs more.
pub fn git_changed(dir: &Path, old: &str, new: &str, wiki: bool) -> Option<Vec<String>> {
    let out = roomia_platform::programs::git()
        .args([
            "-c",
            "core.quotePath=false",
            "diff",
            "--name-status",
            "--relative",
            "--no-ext-diff",
            old,
            new,
            "--",
        ])
        .current_dir(dir)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?;
    Some(
        paths_from_name_status(&text, "")
            .into_iter()
            .filter(|path| is_indexed_path(path, wiki))
            .collect(),
    )
}

/// What a refresh does with an index that opened fine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refresh {
    /// Nothing changed: no read, no write.
    Keep,
    /// Read these paths again (possibly none, when only the header moved) and save.
    Update(Vec<String>),
}

/// The pure decision of a refresh. Paths to read again: the files `git diff` says changed since
/// the index's HEAD (`diff`, when HEAD moved), the files the stat walk finds new, gone, or with
/// a new size or mtime, and the notes whose staleness in the last full read (`states`) differs
/// from their record. The header alone changing (HEAD, critical paths, map seed, wiki on or off)
/// still saves.
pub fn refresh_plan(
    index: &VaultIndex,
    meta: &BuildMeta,
    diff: Option<&[String]>,
    rows: &[StatRow],
    states: &HashMap<String, Staleness>,
) -> Refresh {
    let mut changed: BTreeSet<String> = paths_from_stat_walk(index, rows).into_iter().collect();
    changed.extend(diff.unwrap_or_default().iter().cloned());
    for (path, state) in states {
        let differs = index
            .find(path)
            .and_then(|at| index.get(at))
            .is_some_and(|note| note.state() != *state);
        if differs {
            changed.insert(path.clone());
        }
    }
    let old = &index.header().meta;
    let header_moved = old.head != meta.head
        || old.critical_hash != meta.critical_hash
        || old.map_seed != meta.map_seed
        || old.wiki != meta.wiki;
    if changed.is_empty() && !header_moved {
        Refresh::Keep
    } else {
        Refresh::Update(changed.into_iter().collect())
    }
}

/// Whether to ask git what changed: only when both HEADs are known and differ.
pub fn needs_git_diff<'a>(indexed: Option<&'a str>, now: Option<&str>) -> Option<&'a str> {
    match (indexed, now) {
        (Some(old), Some(new)) if old != new => Some(old),
        _ => None,
    }
}

#[cfg(test)]
#[path = "vault_index_sync_tests.rs"]
mod tests;
