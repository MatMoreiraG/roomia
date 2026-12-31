//! Note bodies on demand (plan H13). The Memory tab's [`Snapshot`](super::memory::Snapshot)
//! holds body-less stubs (frontmatter, title, staleness) and graph facts from the disk index; a
//! body is read only when the note view opens it ([`load`], kept in a small [`BodyCache`]) or
//! search scans it ([`scan_bodies`], streamed in chunks off the UI thread, never cached).
//!
//! Each cached body is checked against the index's content hash for its path whenever a new
//! snapshot is applied (`MemoryTab::apply_graph`): an edit the index has seen drops it, and the
//! next view reads the file again.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};

use roomia_core::vault::note::Note;

use super::memory::{MemoryNote, note_title};
use super::note_blocks::{self, Block};
use super::vault_index::hash64;

/// Bodies kept when the app has not set hardware knobs yet: the Medium level's
/// `memory.body_cache` (`hardware.default.toml`).
pub const DEFAULT_CAPACITY: usize = 300;

/// Body text the cache holds at most, at every hardware level. The parsed blocks roughly double
/// it in memory.
pub const MAX_BYTES: usize = 32 * 1024 * 1024;

/// Notes a body-search step reads before it hands its hits to the UI thread.
pub const SEARCH_CHUNK: usize = 128;

/// A note read from disk for the note view.
#[derive(Debug, PartialEq)]
pub struct LoadedBody {
    pub note: Note,
    pub blocks: Vec<Block>,
    /// [`hash64`] of the file's bytes, as the index records it (`NoteRef::content_hash`).
    pub hash: u64,
}

/// A load, or why it failed (shown in the note view until the next snapshot drops it).
pub type BodyResult = Result<Arc<LoadedBody>, String>;

#[cfg(test)]
thread_local! {
    /// `.md` files read through [`read_text`] on this thread, for the read-count tests.
    static READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// `.md` files read on this thread so far (tests only).
#[cfg(test)]
pub fn reads() -> usize {
    READS.with(std::cell::Cell::get)
}

/// The one place the app reads a note's text: the index sync, the note view and body search.
pub fn read_text(path: &Path) -> std::io::Result<String> {
    #[cfg(test)]
    READS.with(|reads| reads.set(reads.get() + 1));
    std::fs::read_to_string(path)
}

/// Reads one note from the vault at `root`.
pub fn load(root: &Path, path: &str) -> Result<LoadedBody, String> {
    let full = root.join(path);
    let text =
        read_text(&full).map_err(|error| format!("Could not read {}: {error}", full.display()))?;
    Ok(LoadedBody::parse(&text))
}

impl LoadedBody {
    fn parse(text: &str) -> Self {
        let note = Note::parse(text);
        Self {
            blocks: note_blocks::parse(&note.body),
            note,
            hash: hash64(text.as_bytes()),
        }
    }
}

/// Least recently used bodies by vault path, at most `capacity` of them (the hardware level's
/// `memory.body_cache`) and about [`MAX_BYTES`] of body text. Also remembers which loads are
/// running, so a render asks only once.
#[derive(Debug, Default)]
pub struct BodyCache {
    entries: HashMap<String, Cached>,
    tick: u64,
    loading: HashSet<String>,
}

#[derive(Debug)]
struct Cached {
    used: u64,
    body: BodyResult,
}

impl Cached {
    /// The body's text length; a failed load holds none.
    fn bytes(&self) -> usize {
        self.body.as_ref().map_or(0, |body| body.note.body.len())
    }
}

impl BodyCache {
    /// The cached body of `path`, marking it as just used.
    pub fn get(&mut self, path: &str) -> Option<BodyResult> {
        self.tick += 1;
        let entry = self.entries.get_mut(path)?;
        entry.used = self.tick;
        Some(entry.body.clone())
    }

    /// Whether a load of `path` should start now: not cached and not already running. Marks it
    /// running when so.
    pub fn begin_load(&mut self, path: &str) -> bool {
        if self.entries.contains_key(path) || self.loading.contains(path) {
            return false;
        }
        self.loading.insert(path.to_owned());
        true
    }

    /// Keeps a finished load and evicts the least recently used bodies beyond `capacity`
    /// (at least one: the body just loaded always stays) or beyond [`MAX_BYTES`].
    pub fn insert(&mut self, path: &str, body: BodyResult, capacity: usize) {
        self.insert_within(path, body, capacity, MAX_BYTES);
    }

    /// [`Self::insert`] with the byte ceiling given, so tests need no huge notes.
    ///
    /// The ceiling never evicts the two most recently used bodies: the note view and the
    /// sidebar card can show two notes at once, and if one of them evicted the other they
    /// would read each other's file again on every render.
    fn insert_within(&mut self, path: &str, body: BodyResult, capacity: usize, max_bytes: usize) {
        self.loading.remove(path);
        self.tick += 1;
        self.entries.insert(
            path.to_owned(),
            Cached {
                used: self.tick,
                body,
            },
        );
        let mut bytes = self.resident_bytes();
        while self.entries.len() > capacity.max(1)
            || (self.entries.len() > 2 && bytes > max_bytes)
        {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.used)
                .map(|(path, _)| path.clone())
            else {
                break;
            };
            if let Some(evicted) = self.entries.remove(&oldest) {
                bytes -= evicted.bytes();
            }
        }
    }

    /// Drops every body `keep` refuses (a path gone or edited since it was read).
    pub fn retain(&mut self, mut keep: impl FnMut(&str, &BodyResult) -> bool) {
        self.entries.retain(|path, entry| keep(path, &entry.body));
    }

    /// Forgets everything, running loads included (their results are dropped by the caller).
    pub fn clear(&mut self) {
        self.entries.clear();
        self.loading.clear();
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[cfg(test)]
    pub fn contains(&self, path: &str) -> bool {
        self.entries.contains_key(path)
    }

    /// Bodies held, for the memory log.
    pub fn held(&self) -> usize {
        self.entries.len()
    }

    /// Body bytes held, for the RAM evidence in the tests, reports and memory log.
    pub fn resident_bytes(&self) -> usize {
        self.entries.values().map(Cached::bytes).sum()
    }
}

/// The search text as matched: trimmed and lowercased.
pub fn query_key(search: &str) -> String {
    search.trim().to_lowercase()
}

/// The part of a search answered from a stub, with no file read: the path, the summary and the
/// title (which is the body's first line when there is no summary). `query` is a [`query_key`].
pub fn meta_matches(note: &MemoryNote, query: &str) -> bool {
    query.is_empty()
        || note.path.to_lowercase().contains(query)
        || note
            .note
            .summary()
            .is_some_and(|summary| summary.to_lowercase().contains(query))
        || note_title(note).to_lowercase().contains(query)
}

/// Reads each `(note index, path)` of `chunk` under `root` and returns the indices whose body
/// contains `query` (a [`query_key`]), in chunk order. A file that cannot be read is no match.
pub fn scan_bodies(root: &Path, chunk: &[(usize, String)], query: &str) -> Vec<usize> {
    chunk
        .iter()
        .filter(|(_, path)| {
            read_text(&root.join(path))
                .is_ok_and(|text| Note::parse(&text).body.to_lowercase().contains(query))
        })
        .map(|(index, _)| *index)
        .collect()
}

/// Which search the body hits belong to: the snapshot generation and the [`query_key`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchKey {
    pub generation: u64,
    pub query: String,
}

/// One body search: the notes the stub match left out, read [`SEARCH_CHUNK`] at a time.
#[derive(Debug)]
pub struct SearchJob {
    pub key: SearchKey,
    pub root: PathBuf,
    candidates: Vec<(usize, String)>,
    next: usize,
}

impl SearchJob {
    pub fn new(key: SearchKey, root: PathBuf, candidates: Vec<(usize, String)>) -> Self {
        Self {
            key,
            root,
            candidates,
            next: 0,
        }
    }

    /// The next notes to read, `None` once every candidate was handed out.
    pub fn next_chunk(&mut self, size: usize) -> Option<Vec<(usize, String)>> {
        if self.next >= self.candidates.len() {
            return None;
        }
        let end = (self.next + size.max(1)).min(self.candidates.len());
        let chunk = self.candidates[self.next..end].to_vec();
        self.next = end;
        Some(chunk)
    }

    /// How many notes the job reads in all.
    #[cfg(test)]
    pub fn candidate_count(&self) -> usize {
        self.candidates.len()
    }
}

/// The body hits of the current search, as chunks report them. A new key (the user typed, or a
/// new snapshot arrived) drops the old hits; chunks of an old key are refused, which also tells
/// the running job to stop.
#[derive(Debug, Default)]
pub struct BodySearch {
    key: Option<SearchKey>,
    started: bool,
    done: bool,
    hits: BTreeSet<usize>,
    /// Bumped on every change of `hits` or `key`: keys the visible-list cache.
    rev: u64,
}

impl BodySearch {
    /// Points at `key`, dropping the hits of any other.
    pub fn follow(&mut self, key: &SearchKey) {
        if self.key.as_ref() != Some(key) {
            self.key = Some(key.clone());
            self.started = false;
            self.done = false;
            self.hits.clear();
            self.rev += 1;
        }
    }

    /// Whether the job for the followed key should start now (once per key).
    pub fn start(&mut self) -> bool {
        if self.key.is_none() || self.started {
            return false;
        }
        self.started = true;
        true
    }

    /// Takes a chunk's hits. Returns `(alive, changed)`: `alive` is false for a key that is no
    /// longer followed (the job should stop), `changed` when a new hit was added.
    pub fn add(&mut self, key: &SearchKey, hits: Vec<usize>) -> (bool, bool) {
        if self.key.as_ref() != Some(key) {
            return (false, false);
        }
        let before = self.hits.len();
        self.hits.extend(hits);
        let changed = self.hits.len() != before;
        if changed {
            self.rev += 1;
        }
        (true, changed)
    }

    /// The job for `key` read every candidate. Returns whether that is news.
    pub fn finish(&mut self, key: &SearchKey) -> bool {
        if self.key.as_ref() == Some(key) && !self.done {
            self.done = true;
            self.rev += 1;
            return true;
        }
        false
    }

    /// The hits so far when `key` is the one followed.
    pub fn hits_for(&self, key: &SearchKey) -> Option<&BTreeSet<usize>> {
        (self.key.as_ref() == Some(key)).then_some(&self.hits)
    }

    /// Whether a job for `key` started and has not finished.
    pub fn running(&self, key: &SearchKey) -> bool {
        self.key.as_ref() == Some(key) && self.started && !self.done
    }

    pub fn rev(&self) -> u64 {
        self.rev
    }

    pub fn clear(&mut self) {
        *self = Self {
            rev: self.rev + 1,
            ..Self::default()
        };
    }
}

/// `meta` (ascending) and `hits` merged into one ascending list without repeats: the visible
/// notes in vault order, so streamed hits slot in place instead of piling up at the end.
pub fn merge_hits(meta: &[usize], hits: &BTreeSet<usize>) -> Vec<usize> {
    let mut out = Vec::with_capacity(meta.len() + hits.len());
    let mut hits = hits.iter().copied().peekable();
    for &index in meta {
        while let Some(hit) = hits.next_if(|hit| *hit < index) {
            out.push(hit);
        }
        hits.next_if_eq(&index);
        out.push(index);
    }
    out.extend(hits);
    out
}

#[cfg(test)]
#[path = "note_body_tests.rs"]
mod tests;
