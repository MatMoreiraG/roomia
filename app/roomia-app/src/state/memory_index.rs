//! Per-snapshot caches for the Memory tab: the note-list tree, backlinks, recent sessions and
//! the bulletin. The UI used to recompute each of these on every render; now each is built once
//! per snapshot (and search text / filter) and shared. The answers are the same as the plain
//! functions in `memory.rs`, which the tests keep as the reference.

use std::{collections::HashMap, sync::Arc};

use super::{
    memory::{BulletinEntry, BulletinFilter, MemoryNote, RecentSessions, link_target, md_stem},
    note_tree::{Row, TreeNode},
};

/// One cached value and the key it was built for.
pub struct Memo<K, V>(Option<(K, V)>);

impl<K, V> Default for Memo<K, V> {
    fn default() -> Self {
        Self(None)
    }
}

impl<K: PartialEq + Clone, V: Clone> Memo<K, V> {
    /// The value for `key`, built by `make` only when `key` is not the one cached.
    pub fn get(&mut self, key: &K, make: impl FnOnce() -> V) -> V {
        if let Some((cached, value)) = &self.0
            && cached == key
        {
            return value.clone();
        }
        let value = make();
        self.0 = Some((key.clone(), value.clone()));
        value
    }

    /// The cached value if it was built for `key`.
    pub fn get_hit(&self, key: &K) -> Option<V> {
        match &self.0 {
            Some((cached, value)) if cached == key => Some(value.clone()),
            _ => None,
        }
    }

    pub fn put(&mut self, key: &K, value: V) {
        self.0 = Some((key.clone(), value));
    }
}

/// What the tab caches. Keys carry the snapshot generation (see `MemoryTab::generation`).
#[derive(Default)]
pub struct Derived {
    pub search: Memo<(u64, String), Arc<Vec<usize>>>,
    pub tree: Memo<(u64, String), Arc<Vec<TreeNode>>>,
    pub rows: Memo<(u64, String, u64), Arc<Vec<Row>>>,
    pub backlinks: Memo<u64, Arc<Backlinks>>,
    pub recent: Memo<u64, Arc<RecentSessions>>,
    pub all_entries: Memo<u64, Arc<Vec<BulletinEntry>>>,
    pub entries: Memo<(u64, BulletinFilter), Arc<Vec<BulletinEntry>>>,
    pub agents: Memo<u64, Arc<Vec<String>>>,
    pub outcomes: Memo<u64, Arc<Vec<String>>>,
}

impl std::fmt::Debug for Derived {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Derived")
    }
}

/// `resolve_link` with the linear scans replaced by lookups. First match wins in each tier, as
/// `position` does there.
pub struct ResolveIndex<'a> {
    paths: HashMap<&'a str, usize>,
    aliases: HashMap<String, usize>,
    stems: HashMap<&'a str, usize>,
    summaries: HashMap<String, usize>,
}

impl<'a> ResolveIndex<'a> {
    pub fn new(notes: &'a [MemoryNote]) -> Self {
        let mut paths = HashMap::new();
        let mut aliases = HashMap::new();
        let mut stems = HashMap::new();
        let mut summaries = HashMap::new();
        for (index, note) in notes.iter().enumerate() {
            paths.entry(note.path.as_str()).or_insert(index);
            for alias in note.note.aliases() {
                aliases.entry(alias.to_ascii_lowercase()).or_insert(index);
            }
            stems.entry(md_stem(&note.path)).or_insert(index);
            if let Some(summary) = note.note.summary() {
                summaries
                    .entry(summary.to_ascii_lowercase())
                    .or_insert(index);
            }
        }
        Self {
            paths,
            aliases,
            stems,
            summaries,
        }
    }

    pub fn resolve(&self, target: &str) -> Option<usize> {
        let (target, with_extension) = link_target(target)?;
        let by_path = match (
            self.paths.get(target).copied(),
            self.paths.get(with_extension.as_str()).copied(),
        ) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        by_path
            .or_else(|| self.aliases.get(&target.to_ascii_lowercase()).copied())
            .or_else(|| self.stems.get(md_stem(target)).copied())
            .or_else(|| self.summaries.get(&target.to_ascii_lowercase()).copied())
    }
}

/// Reverse links: note path -> indices of the notes whose links resolve to it, ascending.
#[derive(Default, Debug, PartialEq, Eq)]
pub struct Backlinks(HashMap<String, Vec<usize>>);

impl Backlinks {
    pub fn build(notes: &[MemoryNote]) -> Self {
        let index = ResolveIndex::new(notes);
        let mut map: HashMap<String, Vec<usize>> = HashMap::new();
        for (from, note) in notes.iter().enumerate() {
            for link in note.note.links() {
                let Some(to) = index.resolve(&link) else {
                    continue;
                };
                let entry = map.entry(notes[to].path.clone()).or_default();
                if entry.last() != Some(&from) {
                    entry.push(from);
                }
            }
        }
        Self(map)
    }

    pub fn to(&self, path: &str) -> Vec<usize> {
        self.0.get(path).cloned().unwrap_or_default()
    }
}
