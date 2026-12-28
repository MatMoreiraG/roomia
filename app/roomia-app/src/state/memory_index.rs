//! Per-snapshot indexes and caches for the Memory tab. The answers match the plain functions in
//! `memory.rs`, which the tests keep as the reference.

use std::{collections::HashMap, sync::Arc};

use roomia_core::vault::Names;

use super::{
    memory::{BulletinEntry, BulletinFilter, GraphFacts, link_target},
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

/// Where a `[[link]]` goes: the vault's [`Names`] (path, then title, then alias, as lint and the
/// linker resolve it), then, only in the app, a note's summary.
#[derive(Default, Debug, PartialEq, Eq)]
pub struct ResolveIndex {
    names: Names,
    summaries: HashMap<String, usize>,
}

impl ResolveIndex {
    pub fn new<N: GraphFacts>(notes: &[N]) -> Self {
        let names = Names::new(notes.iter().map(|note| (note.path(), note.aliases())));
        let mut summaries = HashMap::new();
        for (index, note) in notes.iter().enumerate() {
            if let Some(summary) = note.summary() {
                summaries.entry(summary.to_lowercase()).or_insert(index);
            }
        }
        Self { names, summaries }
    }

    pub fn resolve(&self, target: &str) -> Option<usize> {
        let target = link_target(target)?;
        self.names
            .named(target)
            .or_else(|| self.summaries.get(&target.to_lowercase()).copied())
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
