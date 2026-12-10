//! Per-snapshot indexes and caches for the Memory tab. The answers match the plain functions in
//! `memory.rs`, which the tests keep as the reference.

use std::{collections::HashMap, sync::Arc};

use super::{
    memory::{BulletinEntry, BulletinFilter, GraphFacts, RecentSessions, link_target, md_stem},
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

/// Snapshot generation, search text, body-search revision (`note_body::BodySearch::rev`).
pub type SearchKey = (u64, String, u64);

/// What the tab caches. Keys carry the snapshot generation (see `MemoryTab::generation`).
#[derive(Default)]
pub struct Derived {
    /// The stub part of a search: snapshot generation and search text.
    pub meta: Memo<(u64, String), Arc<Vec<usize>>>,
    /// The visible notes: generation, search text and the body hits' revision.
    pub search: Memo<SearchKey, Arc<Vec<usize>>>,
    pub tree: Memo<SearchKey, Arc<Vec<TreeNode>>>,
    /// The flattened tree: the search key and the open folders' revision.
    pub rows: Memo<(SearchKey, u64), Arc<Vec<Row>>>,
    pub recent: Memo<u64, Arc<RecentSessions>>,
    pub all_entries: Memo<u64, Arc<Vec<BulletinEntry>>>,
    pub entries: Memo<(u64, BulletinFilter), Arc<Vec<BulletinEntry>>>,
    pub agents: Memo<u64, Arc<Vec<String>>>,
    pub outcomes: Memo<u64, Arc<Vec<String>>>,
    /// The graph filter's `writer` values (`MemoryTab::graph_writers`).
    pub writers: Memo<u64, Arc<Vec<String>>>,
}

impl std::fmt::Debug for Derived {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Derived")
    }
}

/// `resolve_link` with the linear scans replaced by lookups. First match wins in each tier, as
/// `position` does there.
#[derive(Default, Debug, PartialEq, Eq)]
pub struct ResolveIndex {
    paths: HashMap<String, usize>,
    aliases: HashMap<String, usize>,
    stems: HashMap<String, usize>,
    summaries: HashMap<String, usize>,
}

impl ResolveIndex {
    pub fn new<N: GraphFacts>(notes: &[N]) -> Self {
        let mut paths = HashMap::new();
        let mut aliases = HashMap::new();
        let mut stems = HashMap::new();
        let mut summaries = HashMap::new();
        for (index, note) in notes.iter().enumerate() {
            paths.entry(note.path().to_owned()).or_insert(index);
            for alias in note.aliases() {
                aliases.entry(alias.to_ascii_lowercase()).or_insert(index);
            }
            stems
                .entry(md_stem(note.path()).to_owned())
                .or_insert(index);
            if let Some(summary) = note.summary() {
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

/// Per-snapshot link targets and reverse links, in note order.
#[derive(Default, Debug, PartialEq, Eq)]
pub struct Backlinks {
    targets: ResolveIndex,
    incoming: HashMap<String, Vec<usize>>,
}

impl Backlinks {
    /// From full notes (links read from the bodies) or from the index's facts of stubs: both
    /// answer [`GraphFacts`] the same way.
    pub fn build<N: GraphFacts>(notes: &[N]) -> Self {
        let index = ResolveIndex::new(notes);
        let mut map: HashMap<String, Vec<usize>> = HashMap::new();
        for (from, note) in notes.iter().enumerate() {
            for link in note.links() {
                let Some(to) = index.resolve(&link) else {
                    continue;
                };
                let entry = map.entry(notes[to].path().to_owned()).or_default();
                if entry.last() != Some(&from) {
                    entry.push(from);
                }
            }
        }
        Self {
            targets: index,
            incoming: map,
        }
    }

    pub fn to(&self, path: &str) -> &[usize] {
        self.incoming.get(path).map_or(&[], Vec::as_slice)
    }

    pub fn resolve(&self, target: &str) -> Option<usize> {
        self.targets.resolve(target)
    }
}
