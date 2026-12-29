use super::*;

#[derive(Clone, Debug, PartialEq)]
pub struct MemoryNote {
    pub path: String,
    pub note: Note,
    pub state: Staleness,
}

/// What the graph, the biome map and the prepare step read of a note. [`MemoryNote`] answers
/// from its parsed note; [`GraphNote`] answers from facts copied out once, without the body.
pub trait GraphFacts {
    fn path(&self) -> &str;
    fn note_type(&self) -> Option<&str>;
    fn entry_flag(&self) -> bool;
    fn aliases(&self) -> Vec<&str>;
    fn summary(&self) -> Option<&str>;
    /// The `[[wikilinks]]`, in order and without repeats.
    fn links(&self) -> Vec<String>;
    fn created(&self) -> Option<&str>;
    fn checked(&self) -> Option<&str>;
    fn title(&self) -> String;
    fn faded(&self) -> bool;
    fn thick(&self) -> bool;
    fn rebuilt(&self) -> bool;
}

impl GraphFacts for MemoryNote {
    fn path(&self) -> &str {
        &self.path
    }
    fn note_type(&self) -> Option<&str> {
        self.note.note_type()
    }
    fn entry_flag(&self) -> bool {
        self.note
            .field("entry")
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("true"))
    }
    fn aliases(&self) -> Vec<&str> {
        self.note.aliases()
    }
    fn summary(&self) -> Option<&str> {
        self.note.summary()
    }
    fn links(&self) -> Vec<String> {
        self.note.links()
    }
    fn created(&self) -> Option<&str> {
        self.note.created()
    }
    fn checked(&self) -> Option<&str> {
        self.note.checked()
    }
    fn title(&self) -> String {
        note_title(self)
    }
    fn faded(&self) -> bool {
        is_faded(self)
    }
    fn thick(&self) -> bool {
        is_thick_border(self)
    }
    fn rebuilt(&self) -> bool {
        is_rebuilt(self)
    }
}

/// A note as the graph needs it: no body, no frontmatter map. The links and the title are read
/// from the body once, by [`GraphNote::new`].
#[derive(Clone, Debug, PartialEq)]
pub struct GraphNote {
    pub path: String,
    pub note_type: Option<String>,
    pub entry: bool,
    pub aliases: Vec<String>,
    pub summary: Option<String>,
    pub links: Vec<String>,
    pub created: Option<String>,
    pub checked: Option<String>,
    pub title: String,
    pub faded: bool,
    pub thick: bool,
    pub rebuilt: bool,
    /// [`Note::is_unfilled`], read while the body is at hand: a snapshot leaves such notes out.
    pub unfilled: bool,
}

impl GraphNote {
    pub fn new(note: &MemoryNote) -> Self {
        Self {
            path: note.path.clone(),
            note_type: note.note.note_type().map(str::to_owned),
            entry: note.entry_flag(),
            aliases: note.note.aliases().into_iter().map(str::to_owned).collect(),
            summary: note.note.summary().map(str::to_owned),
            links: note.note.links(),
            created: note.note.created().map(str::to_owned),
            checked: note.note.checked().map(str::to_owned),
            title: note_title(note),
            faded: is_faded(note),
            thick: is_thick_border(note),
            rebuilt: is_rebuilt(note),
            unfilled: note.note.is_unfilled(),
        }
    }

    pub fn from_notes(notes: &[MemoryNote]) -> Vec<Self> {
        notes.iter().map(Self::new).collect()
    }
}

impl GraphFacts for GraphNote {
    fn path(&self) -> &str {
        &self.path
    }
    fn note_type(&self) -> Option<&str> {
        self.note_type.as_deref()
    }
    fn entry_flag(&self) -> bool {
        self.entry
    }
    fn aliases(&self) -> Vec<&str> {
        self.aliases.iter().map(String::as_str).collect()
    }
    fn summary(&self) -> Option<&str> {
        self.summary.as_deref()
    }
    fn links(&self) -> Vec<String> {
        self.links.clone()
    }
    fn created(&self) -> Option<&str> {
        self.created.as_deref()
    }
    fn checked(&self) -> Option<&str> {
        self.checked.as_deref()
    }
    fn title(&self) -> String {
        self.title.clone()
    }
    fn faded(&self) -> bool {
        self.faded
    }
    fn thick(&self) -> bool {
        self.thick
    }
    fn rebuilt(&self) -> bool {
        self.rebuilt
    }
}

impl From<Listed> for MemoryNote {
    fn from(note: Listed) -> Self {
        Self {
            path: note.path,
            note: note.note,
            state: note.state,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    pub vault_root: PathBuf,
    pub notes: Vec<MemoryNote>,
    pub obsidian_installed: bool,
    /// `[vault] critical_paths` from room.toml: path prefixes whose notes lead the graph.
    pub critical: Vec<String>,
    /// Stable per-vault seed for the region map (see `memory_read::map_seed`).
    pub map_seed: u64,
    /// A cheap fingerprint of everything above (see [`Snapshot::new`]): two reads with the same
    /// stamp are the same read, so the poll compares one number instead of every note body.
    pub stamp: u64,
    /// The graph facts of `notes`, same order, on every snapshot the app reads (plan H13): its
    /// `notes` are then stubs (the frontmatter, the title as the only body line when there is no
    /// summary, no body), and the links, backlinks and the graph come from here. `None` only on
    /// a snapshot of full notes ([`Snapshot::new`], the tests' reference).
    pub facts: Option<Arc<Vec<GraphNote>>>,
    /// Link targets and backlinks, built with the snapshot off the UI thread.
    pub(super) links: Arc<Backlinks>,
    /// The index's content hash of each note, same order (`NoteRef::content_hash`): a body read
    /// for the note view is kept while it matches. Empty when unknown (no index).
    pub hashes: Vec<u64>,
    /// Painted from the disk index before this room's first refresh (`read_from_index`); the
    /// refresh that follows always replaces it.
    pub early: bool,
}

/// The parts of a [`Snapshot::from_index`] taken from the index, same length and order.
pub struct IndexedNotes {
    pub notes: Vec<MemoryNote>,
    pub facts: Vec<GraphNote>,
    pub hashes: Vec<u64>,
}

/// A note as the snapshot keeps it (plan H13): its frontmatter and staleness, no body. When it
/// has no summary its one body line is `title`, so [`note_title`] answers as for the read note.
pub fn stub_note(
    path: String,
    frontmatter: Option<Frontmatter>,
    title: &str,
    state: Staleness,
) -> MemoryNote {
    let mut note = Note {
        frontmatter,
        body: String::new(),
    };
    if note.summary().is_none() {
        note.body = format!("{title}\n");
    }
    MemoryNote { path, note, state }
}

impl Snapshot {
    pub fn new(
        vault_root: PathBuf,
        notes: Vec<MemoryNote>,
        obsidian_installed: bool,
        critical: Vec<String>,
        map_seed: u64,
    ) -> Self {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        vault_root.hash(&mut hasher);
        notes.len().hash(&mut hasher);
        for note in &notes {
            note.path.hash(&mut hasher);
            note.state.hash(&mut hasher);
            note.note.render().hash(&mut hasher);
        }
        obsidian_installed.hash(&mut hasher);
        critical.hash(&mut hasher);
        map_seed.hash(&mut hasher);
        Self {
            links: Arc::new(Backlinks::build(&notes)),
            vault_root,
            notes,
            obsidian_installed,
            critical,
            map_seed,
            stamp: hasher.finish(),
            facts: None,
            hashes: Vec::new(),
            early: false,
        }
    }

    /// A snapshot of stubs from the disk index. `stamp` fingerprints the index and the read
    /// options (`memory_read`), so an unchanged index is told apart without building this.
    pub fn from_index(
        vault_root: PathBuf,
        indexed: IndexedNotes,
        obsidian_installed: bool,
        critical: Vec<String>,
        map_seed: u64,
        stamp: u64,
    ) -> Self {
        let IndexedNotes {
            notes,
            facts,
            hashes,
        } = indexed;
        debug_assert_eq!(notes.len(), facts.len());
        debug_assert_eq!(notes.len(), hashes.len());
        Self {
            links: Arc::new(Backlinks::build(&facts)),
            vault_root,
            notes,
            obsidian_installed,
            critical,
            map_seed,
            stamp,
            facts: Some(Arc::new(facts)),
            hashes,
            early: false,
        }
    }

    /// The same read without its bodies: stubs plus facts, as the app keeps it when there is no
    /// disk index. The stamp stays the full read's; the content hashes are unknown.
    pub fn into_stubs(self) -> Self {
        let facts = GraphNote::from_notes(&self.notes);
        let notes = self
            .notes
            .into_iter()
            .zip(&facts)
            .map(|(note, fact)| {
                stub_note(note.path, note.note.frontmatter, &fact.title, note.state)
            })
            .collect();
        Self {
            notes,
            facts: Some(Arc::new(facts)),
            hashes: Vec::new(),
            ..self
        }
    }

    /// Whether the notes carry their bodies (only a [`Snapshot::new`] of full notes does).
    #[cfg(test)]
    pub fn has_bodies(&self) -> bool {
        self.facts.is_none()
    }

    /// The index's content hash of `path`, when known. The notes are sorted by path.
    pub fn hash_of(&self, path: &str) -> Option<u64> {
        if self.hashes.len() != self.notes.len() {
            return None;
        }
        let at = self
            .notes
            .binary_search_by(|note| note.path.as_str().cmp(path))
            .ok()?;
        Some(self.hashes[at])
    }

    /// Whether two reads are the same: one stamp compare for a pair of snapshots, else plain
    /// equality (an error text, or a snapshot against an error).
    #[cfg(test)]
    pub fn same_read(a: &Result<Snapshot, String>, b: &Result<Snapshot, String>) -> bool {
        match (a, b) {
            (Ok(a), Ok(b)) => a.stamp == b.stamp,
            _ => a == b,
        }
    }
}
