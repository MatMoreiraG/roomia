use super::*;
use crate::state::line_input::LineInput;

/// Per-person file in the roomia config folder remembering the chosen 3D graph shape.
const GRAPH_SHAPE_FILE: &str = "graph-shape.toml";

fn graph_shape_name(shape: GraphShape) -> &'static str {
    match shape {
        GraphShape::Brain => "brain",
        GraphShape::World => "world",
        GraphShape::Galaxy => "galaxy",
    }
}

fn parse_graph_shape(text: &str) -> GraphShape {
    let Ok(toml::Value::Table(table)) = toml::from_str::<toml::Value>(text) else {
        return GraphShape::default();
    };
    match table
        .get("shape")
        .and_then(|value| value.as_str())
        .map(|value| value.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("brain") => GraphShape::Brain,
        Some("world") => GraphShape::World,
        Some("galaxy") => GraphShape::Galaxy,
        _ => GraphShape::default(),
    }
}

fn load_graph_shape(path: &Path) -> GraphShape {
    std::fs::read_to_string(path)
        .map(|text| parse_graph_shape(&text))
        .unwrap_or_default()
}

fn save_graph_shape(path: &Path, shape: GraphShape) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let content = format!("shape = \"{}\"\n", graph_shape_name(shape));
    roomia_core::room::atomic_write(path, content.as_bytes())
}

/// What the view should do about a pending graph rebuild (see `MemoryTab::next_graph_step`).
pub enum GraphStep {
    Idle,
    /// Ask again after this long.
    Wait(Duration),
    /// Run the job on a background thread, then `apply_graph` its result.
    Start(GraphJob),
}

/// What a rebuild swapped out. Dropping it frees the old notes and graph; do it off the UI thread.
#[derive(Debug)]
pub struct Retired {
    _snapshot: Option<Arc<Result<Snapshot, String>>>,
    _graph: PreparedGraph,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MemoryView {
    #[default]
    Notes,
    Bulletin,
    Graph,
    /// The wiki parts screen.
    Wiki,
}

/// What the sidebar's "Room vault" card previews. The arrow on the card steps through these.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VaultPreview {
    #[default]
    Graph,
    LastNote,
}

impl VaultPreview {
    pub fn next(self) -> Self {
        match self {
            Self::Graph => Self::LastNote,
            Self::LastNote => Self::Graph,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Graph => words::view_graph(),
            Self::LastNote => words::view_last_note(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NavTarget {
    Note(String),
    Bulletin,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Editor {
    pub path: String,
    pub text: String,
    pub is_new: bool,
}

/// Whether core takes a comment on the note at `path`: an agent or the leader wrote it, and it
/// is in a folder comments may change (`Vault::change_note` refuses the rest).
pub fn can_comment(path: &str, writer: Option<&str>) -> bool {
    matches!(
        path.split_once('/'),
        Some(("knowledge" | "decisions" | "open", _))
    ) && writer.is_some_and(|writer| writer != "roomia")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommentStatus {
    Editing,
    Saving,
    /// The text now in the note.
    Saved(String),
    /// Why it was not saved; the draft is kept.
    Failed(String),
}

/// The comment being written on one note.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoteComment {
    /// The note the draft belongs to, whichever note is selected by the time it is saved.
    pub path: String,
    pub input: LineInput,
    pub status: CommentStatus,
}

impl NoteComment {
    fn new(path: &str) -> Self {
        Self {
            path: path.to_owned(),
            input: LineInput::default(),
            status: CommentStatus::Editing,
        }
    }

    pub fn saving(&self) -> bool {
        self.status == CommentStatus::Saving
    }

    /// The text to save, unless it is blank or a save is in flight.
    pub fn submit(&mut self) -> Option<String> {
        let text = self.input.text().trim().to_owned();
        if self.saving() || text.is_empty() {
            return None;
        }
        self.status = CommentStatus::Saving;
        Some(text)
    }

    fn finish(&mut self, result: Result<(), String>) {
        if !self.saving() {
            return;
        }
        self.status = match result {
            Ok(()) => {
                let saved = self.input.text().trim().to_owned();
                self.input = LineInput::default();
                CommentStatus::Saved(saved)
            }
            Err(error) => CommentStatus::Failed(error),
        };
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VaultResultKind {
    Rebuild,
    Refresh,
    Review,
}

#[derive(Debug)]
pub struct VaultResult {
    pub kind: VaultResultKind,
    pub text: String,
    pub failed: bool,
}

/// One flattened tree row paired with its note index in [`MemoryTab::notes`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexedTreeRow {
    pub row: note_tree::Row,
    /// Index into `MemoryTab::notes()` for this snapshot generation (`None` for folders).
    pub note_index: Option<usize>,
}

/// Per-snapshot path-to-index map, rebuilt lazily on first lookup after `generation` changes.
#[derive(Debug, Default)]
struct PathIndex {
    generation: u64,
    ready: bool,
    by_path: HashMap<String, usize>,
    #[cfg(test)]
    builds: usize,
}

impl PathIndex {
    fn clear(&mut self) {
        self.ready = false;
        self.by_path.clear();
    }
}

/// Minimum note count at which metadata search builds a per-generation lowercased index.
const SEARCH_META_THRESHOLD: usize = 64;

/// Per-snapshot lowercased `(path, title)` entries for metadata search without per-keystroke
/// allocations across thousands of notes.
#[derive(Debug, Default)]
struct SearchMetaIndex {
    generation: u64,
    ready: bool,
    entries: Vec<(String, String)>,
    #[cfg(test)]
    builds: usize,
}

impl SearchMetaIndex {
    fn clear(&mut self) {
        self.ready = false;
        self.entries.clear();
    }
}

/// Cache key for indexed tree rows: snapshot generation, normalized query, active body-search
/// revision and open-folders revision.
type TreeRowsKey = (u64, String, u64, u64);

#[derive(Debug, Default)]
struct IndexedTreeCache {
    key: Option<TreeRowsKey>,
    rows: Arc<Vec<IndexedTreeRow>>,
}

impl IndexedTreeCache {
    fn clear(&mut self) {
        self.key = None;
        self.rows = Arc::new(Vec::new());
    }
}

#[derive(Debug)]
pub struct MemoryTab {
    room: Option<PathBuf>,
    /// The snapshot the lists and graph show, replaced with its graph (see
    /// [`MemoryTab::apply_graph`]) so a node always maps to its note.
    snapshot: Option<Arc<Result<Snapshot, String>>>,
    /// The latest read, waiting for its graph to be built.
    pending: Option<Arc<Result<Snapshot, String>>>,
    /// A pending read replaced before use; freed by the next job.
    displaced: Vec<Arc<Result<Snapshot, String>>>,
    /// Counts applied snapshots (and room changes); keys the caches in `derived`.
    generation: u64,
    /// Counts changes to `open_folders`; keys the flattened tree.
    folders_rev: u64,
    /// Per-snapshot caches of what the views used to recompute every render.
    derived: RefCell<Derived>,
    /// Per-snapshot path -> note index map for O(1) tree row and selection lookup.
    path_index: RefCell<PathIndex>,
    /// Per-snapshot lowercased path and title metadata for fast filtering.
    search_meta: RefCell<SearchMetaIndex>,
    /// Flattened tree rows paired with their snapshot note indices.
    indexed_rows: RefCell<IndexedTreeCache>,
    /// Starts graph rebuilds, ten a second at most.
    pub(super) gate: RebuildGate,
    /// Counts rooms shown, so a rebuild for a left room is dropped.
    epoch: u64,
    selected: Option<String>,
    pub search: String,
    /// Finder box text, arrow row and recent notes. Not persisted.
    pub finder_query: String,
    pub finder_row: usize,
    /// The Graph view's "Find a note": box text, arrow row and the notes it lists.
    pub graph_find_query: String,
    pub graph_find_row: usize,
    pub graph_find_hits: Vec<Hit>,
    pub recents: Recents,
    pub view: MemoryView,
    /// Read sessions, bulletin and logs by default; `views::mod` passes this to `memory_read`.
    pub show_logs: bool,
    /// Graph visibility filter ("heat without node": drawing/interaction only, not physics).
    pub graph_filter: GraphFilter,
    /// Where `graph_filter` is saved when changed (`None` in tests so user config is untouched).
    graph_filter_path: Option<PathBuf>,
    /// Chosen 3D memory graph shape; app preference kept across room changes and restarts.
    graph_shape: GraphShape,
    /// Where `graph_shape` is saved when changed (`None` in tests so user config is untouched).
    graph_shape_path: Option<PathBuf>,
    /// In-flight off-thread shape switch `(build_id, target)`, preventing duplicate jobs.
    shape_switch_in_flight: Option<(u64, GraphShape)>,
    pub bulletin_filter: BulletinFilter,
    /// Whether the Bulletin "about" filter input owns the shared search focus handle.
    pub about_focused: bool,
    history: Vec<NavTarget>,
    graph_indices: Vec<usize>,
    pub editor: Option<Editor>,
    pub saving: bool,
    /// The comment box of the note view. Not persisted.
    pub comment: Option<NoteComment>,
    /// Vault folder for "Open folder as vault" help, after the Obsidian button found the vault
    /// unknown or its config unreadable. Not persisted.
    pub obsidian_help: Option<PathBuf>,
    /// "Update summaries" dialog, run and last result. Not persisted.
    pub page_rebuild: PageRebuild,
    /// "Update notes" dialog, run and last result. Not persisted.
    pub note_refresh: NoteRefresh,
    /// That card's writer and model, read with its plan.
    pub garden_pick: GardenPick,
    /// "Verify notes" dialog, run and last result. Not persisted.
    pub note_review: NoteReview,
    /// Latest result for this room, in completion order.
    pub vault_result: Option<VaultResult>,
    /// Wiki parts screen's read and picks. Not persisted.
    pub wiki: WikiParts,
    pub error: Option<String>,
    pub graph: GraphState,
    /// Sidebar card mode; app preference kept across room changes.
    pub preview: VaultPreview,
    /// Paths of folders open in the note list. Kept across vault refreshes.
    open_folders: HashSet<String>,
    /// The selection whose parents were last opened (see `reveal_selected`).
    revealed: Option<String>,
    /// Bodies read for the note view (plan H13); the snapshot keeps none.
    bodies: RefCell<BodyCache>,
    /// Body hits of the current search, streamed in by the view's search job.
    body_search: BodySearch,
    /// When this room's last staleness pass started (see [`MemoryTab::take_staleness_due`]).
    staleness_at: Option<Instant>,
    /// What the selected file note's file affects (see [`MemoryTab::request_affects`]).
    affects: RefCell<AffectsSlot>,
}

/// The last file note asked about and its answer.
#[derive(Debug, Default)]
struct AffectsSlot {
    path: String,
    /// The `generation` and the time of the last request.
    generation: u64,
    asked: Option<Instant>,
    loading: bool,
    answer: Option<Result<Option<Arc<Affects>>, String>>,
}

/// An answer the note view needs, for the view to read off the UI thread with
/// `memory_read::affects` and hand back to [`MemoryTab::finish_affects`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AffectsRequest {
    pub room: PathBuf,
    pub path: String,
    epoch: u64,
}

/// What the note view shows about what a file note's file affects.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AffectsView {
    /// Being read (or not asked yet).
    Reading,
    Ready(Arc<Affects>),
    /// The note names no file.
    Nothing,
    Failed(String),
}

/// A body the note view needs, for the view to read off the UI thread with
/// [`note_body::load`] and hand back to [`MemoryTab::finish_body`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BodyRequest {
    pub root: PathBuf,
    pub path: String,
    epoch: u64,
}

/// Rows the Finder lists at most.
pub const FINDER_ROWS: usize = 12;

/// Rows the Graph view's "Find a note" lists at most.
pub const GRAPH_FIND_ROWS: usize = 6;

/// How often the full read that computes staleness runs while a room stays open. The refresh
/// between two passes reads only the notes the stat walk or `git diff` names; a new note shows
/// `Unknown` until the next pass. TODO(H13): no hardware knob sets this yet.
pub const STALENESS_EVERY: Duration = Duration::from_secs(60);

/// What the note view shows for the selected note's body.
#[derive(Clone, Debug, PartialEq)]
pub enum BodyView {
    /// Read and current: the note with its frontmatter from disk.
    Loaded(Arc<LoadedBody>),
    /// Being read (or not asked yet).
    Reading,
    Failed(String),
}

impl Default for MemoryTab {
    fn default() -> Self {
        Self {
            room: None,
            snapshot: None,
            pending: None,
            displaced: Vec::new(),
            generation: 0,
            folders_rev: 0,
            derived: RefCell::default(),
            path_index: RefCell::default(),
            search_meta: RefCell::default(),
            indexed_rows: RefCell::default(),
            gate: RebuildGate::default(),
            epoch: 0,
            selected: None,
            search: String::new(),
            finder_query: String::new(),
            finder_row: 0,
            graph_find_query: String::new(),
            graph_find_row: 0,
            graph_find_hits: Vec::new(),
            recents: Recents::default(),
            view: MemoryView::Notes,
            show_logs: true,
            graph_filter: GraphFilter::default(),
            graph_filter_path: None,
            graph_shape: GraphShape::default(),
            graph_shape_path: None,
            shape_switch_in_flight: None,
            bulletin_filter: BulletinFilter::default(),
            about_focused: false,
            history: Vec::new(),
            graph_indices: Vec::new(),
            editor: None,
            saving: false,
            comment: None,
            obsidian_help: None,
            page_rebuild: PageRebuild::Idle,
            note_refresh: NoteRefresh::Idle,
            garden_pick: GardenPick::default(),
            note_review: NoteReview::Idle,
            vault_result: None,
            wiki: WikiParts::default(),
            error: None,
            graph: GraphState::default(),
            preview: VaultPreview::default(),
            open_folders: HashSet::new(),
            revealed: None,
            bodies: RefCell::default(),
            body_search: BodySearch::default(),
            staleness_at: None,
            affects: RefCell::default(),
        }
    }
}

impl MemoryTab {
    pub fn record_vault_result(&mut self, kind: VaultResultKind) {
        let message = match kind {
            VaultResultKind::Rebuild => self.page_rebuild.message(),
            VaultResultKind::Refresh => self.note_refresh.message(),
            VaultResultKind::Review => self.note_review.message(),
        };
        if let Some((text, failed)) = message {
            self.vault_result = Some(VaultResult { kind, text, failed });
        }
    }

    /// Creates a `MemoryTab` backed by the user's persisted `graph-filters.toml` and
    /// `graph-shape.toml`.
    pub fn with_persisted_filter() -> Self {
        let path = GraphFilter::default_path();
        let graph_filter = path.as_deref().map(GraphFilter::load).unwrap_or_default();
        let shape_path = crate::theme::config_file(GRAPH_SHAPE_FILE);
        let graph_shape = shape_path
            .as_deref()
            .map(load_graph_shape)
            .unwrap_or_default();
        let mut graph = GraphState::default();
        graph.set_initial_shape(graph_shape);
        Self {
            graph_filter,
            graph_filter_path: path,
            graph_shape,
            graph_shape_path: shape_path,
            graph,
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub fn with_filter_path(path: PathBuf) -> Self {
        let graph_filter = GraphFilter::load(&path);
        Self {
            graph_filter,
            graph_filter_path: Some(path),
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub fn with_shape_path(path: PathBuf) -> Self {
        let graph_shape = load_graph_shape(&path);
        let mut graph = GraphState::default();
        graph.set_initial_shape(graph_shape);
        Self {
            graph_shape,
            graph_shape_path: Some(path),
            graph,
            ..Self::default()
        }
    }

    /// The arrow on the sidebar card: the next mode.
    pub fn cycle_preview(&mut self) {
        self.preview = self.preview.next();
    }

    /// Called every frame the sidebar card may be drawing the graph. The card never drives the
    /// physics: it draws the current state (taking the latest positions with `poll`, which
    /// wakes nothing). When there is no state because the physics never ran, it returns a job
    /// that computes the card's picture once.
    pub fn sync_preview(&mut self, on_screen: bool) -> Option<PreviewJob> {
        if !on_screen || self.preview != VaultPreview::Graph {
            return None;
        }
        self.graph.poll();
        self.graph.preview_job()
    }

    pub fn show_room(&mut self, room: &Path) {
        if self.room.as_deref() == Some(room) {
            return;
        }
        self.room = Some(room.to_owned());
        self.epoch += 1;
        self.snapshot = None;
        self.generation += 1;
        self.pending = None;
        self.displaced.clear();
        self.gate = RebuildGate::default();
        self.selected = None;
        self.search.clear();
        self.view = MemoryView::Notes;
        self.show_logs = true;
        self.graph_filter.temp_revealed = None;
        self.bulletin_filter.clear();
        self.about_focused = false;
        self.history.clear();
        self.graph_indices.clear();
        self.set_graph_find_query(String::new());
        self.editor = None;
        self.saving = false;
        self.comment = None;
        self.page_rebuild.clear();
        self.note_refresh.clear();
        self.note_review.clear();
        self.vault_result = None;
        self.wiki.clear();
        self.error = None;
        self.graph = GraphState::default();
        self.graph.set_initial_shape(self.graph_shape);
        self.shape_switch_in_flight = None;
        self.open_folders.clear();
        self.revealed = None;
        self.folders_rev += 1;
        self.path_index.get_mut().clear();
        self.search_meta.get_mut().clear();
        self.indexed_rows.get_mut().clear();
        self.bodies.get_mut().clear();
        self.body_search.clear();
        self.staleness_at = None;
        *self.affects.get_mut() = AffectsSlot::default();
    }

    /// A read of what the file of the file note at `path` affects, for the view to start: `None`
    /// while one is running or the last answer still holds. An answer holds until the notes
    /// change or [`STALENESS_EVERY`] passes, so edits made outside the app show.
    pub fn request_affects(&self, path: &str, now: Instant) -> Option<AffectsRequest> {
        let room = self.room.clone()?;
        let mut slot = self.affects.borrow_mut();
        if slot.path != path {
            *slot = AffectsSlot {
                path: path.to_owned(),
                ..AffectsSlot::default()
            };
        } else if slot.loading
            || (slot.generation == self.generation
                && slot
                    .asked
                    .is_some_and(|at| now.saturating_duration_since(at) < STALENESS_EVERY))
        {
            return None;
        }
        slot.generation = self.generation;
        slot.asked = Some(now);
        slot.loading = true;
        Some(AffectsRequest {
            room,
            path: path.to_owned(),
            epoch: self.epoch,
        })
    }

    /// Keeps a finished read. One for a room or a note that has been left is dropped.
    pub fn finish_affects(
        &mut self,
        request: &AffectsRequest,
        result: Result<Option<Affects>, String>,
    ) {
        let slot = self.affects.get_mut();
        if request.epoch != self.epoch || slot.path != request.path {
            return;
        }
        slot.loading = false;
        slot.answer = Some(result.map(|found| found.map(Arc::new)));
    }

    /// The answer for `path`. The last one stays while a newer one is read.
    pub fn affects_view(&self, path: &str) -> AffectsView {
        let slot = self.affects.borrow();
        match slot.answer.as_ref().filter(|_| slot.path == path) {
            Some(Ok(Some(found))) => AffectsView::Ready(Arc::clone(found)),
            Some(Ok(None)) => AffectsView::Nothing,
            Some(Err(error)) => AffectsView::Failed(error.clone()),
            None => AffectsView::Reading,
        }
    }

    /// Whether the refresh about to start should also run the staleness pass: the room's first
    /// refresh, then every [`STALENESS_EVERY`]. Marks it started, so overlapping refreshes run
    /// one pass.
    pub fn take_staleness_due(&mut self, now: Instant) -> bool {
        let due = self
            .staleness_at
            .is_none_or(|at| now.saturating_duration_since(at) >= STALENESS_EVERY);
        if due {
            self.staleness_at = Some(now);
        }
        due
    }

    /// Bodies the cache may hold: the hardware level's `memory.body_cache`.
    fn body_capacity(&self) -> usize {
        self.graph
            .knobs()
            .map_or(note_body::DEFAULT_CAPACITY, |knobs| knobs.memory_body_cache)
    }

    /// The body of `path` for the note view, marking it as just used.
    pub fn body(&self, path: &str) -> BodyView {
        match self.bodies.borrow_mut().get(path) {
            Some(Ok(body)) => BodyView::Loaded(body),
            Some(Err(error)) => BodyView::Failed(error),
            None => BodyView::Reading,
        }
    }

    /// A read the view should start for `path`: `None` when it is cached, already being read,
    /// not a note of the snapshot, or there is no vault.
    pub fn request_body(&self, path: &str) -> Option<BodyRequest> {
        let root = self.vault_root()?.to_owned();
        self.note_index(path)?;
        self.bodies
            .borrow_mut()
            .begin_load(path)
            .then(|| BodyRequest {
                root,
                path: path.to_owned(),
                epoch: self.epoch,
            })
    }

    /// Keeps a finished read. One for a room that has been left is dropped.
    pub fn finish_body(&mut self, request: &BodyRequest, result: Result<LoadedBody, String>) {
        if request.epoch != self.epoch {
            return;
        }
        let capacity = self.body_capacity();
        self.bodies
            .get_mut()
            .insert(&request.path, result.map(Arc::new), capacity);
    }

    pub fn release_bodies(&mut self) {
        // Preserve in-flight loads so the next render cannot duplicate them.
        self.bodies.get_mut().retain(|_, _| false);
    }

    /// Bodies held now, and their bytes (tests, reports and the memory log).
    pub fn body_cache_stats(&self) -> (usize, usize) {
        let bodies = self.bodies.borrow();
        (bodies.held(), bodies.resident_bytes())
    }

    /// Drops the bodies the new snapshot no longer vouches for: gone, edited (another content
    /// hash), unknown hash, or a failed read (tried again on the next view).
    fn check_bodies(&mut self) {
        let snapshot = match self.snapshot.as_deref() {
            Some(Ok(snapshot)) => snapshot,
            _ => {
                self.bodies.get_mut().clear();
                return;
            }
        };
        self.bodies.get_mut().retain(|path, body| {
            body.as_ref()
                .is_ok_and(|body| snapshot.hash_of(path) == Some(body.hash))
        });
    }

    /// The current search's key, `None` without a search.
    fn search_key(&self) -> Option<SearchKey> {
        let query = note_body::query_key(&self.search);
        (!query.is_empty()).then_some(SearchKey {
            generation: self.generation,
            query,
        })
    }

    /// The body search the view should run now: once per search text and snapshot, over the
    /// notes the stub match left out. The stub matches show at once; the body hits stream in
    /// through [`MemoryTab::add_body_hits`] while the user keeps typing.
    pub fn search_job(&mut self) -> Option<SearchJob> {
        let Some(key) = self.search_key() else {
            self.body_search.clear();
            return None;
        };
        self.body_search.follow(&key);
        let root = self.vault_root()?.to_owned();
        if !self.body_search.start() {
            return None;
        }
        let meta = self.meta_cached();
        let mut meta = meta.iter().copied().peekable();
        let candidates: Vec<(usize, String)> = self
            .notes()
            .iter()
            .enumerate()
            .filter(|(index, _)| meta.next_if_eq(index).is_none())
            .map(|(index, note)| (index, note.path.clone()))
            .collect();
        Some(SearchJob::new(key, root, candidates))
    }

    /// Takes one chunk's hits. Returns `(alive, changed)`; a job whose search is no longer the
    /// current one gets `alive == false` and stops.
    pub fn add_body_hits(&mut self, key: &SearchKey, hits: Vec<usize>) -> (bool, bool) {
        // The text or snapshot may have changed since the last render, before anything followed it.
        if self.search_key().as_ref() != Some(key) {
            return (false, false);
        }
        let len = self.notes().len();
        let hits = hits.into_iter().filter(|&index| index < len).collect();
        self.body_search.add(key, hits)
    }

    /// The job for `key` read every candidate. Returns whether that is news.
    pub fn finish_body_search(&mut self, key: &SearchKey) -> bool {
        if self.search_key().as_ref() != Some(key) {
            return false;
        }
        self.body_search.finish(key)
    }

    /// Whether note bodies are still being searched for the current search text.
    pub fn searching_bodies(&self) -> bool {
        self.search_key()
            .is_some_and(|key| self.body_search.running(&key))
    }

    /// Takes a read of the vault. O(1): the notes are not compared, copied or turned into a
    /// graph here. The caller has already checked, off the UI thread, that they differ from
    /// [`latest_snapshot`](Self::latest_snapshot); the graph is built by a [`GraphJob`] (see
    /// [`next_graph_step`](Self::next_graph_step)) and the notes appear with it. Returns whether
    /// a rebuild was asked for (false for another room's read).
    pub fn set_snapshot(&mut self, room: &Path, snapshot: Result<Snapshot, String>) -> bool {
        if self.room.as_deref() != Some(room) {
            return false;
        }
        if let Some(old) = self.pending.replace(Arc::new(snapshot)) {
            self.displaced.push(old);
        }
        self.gate.request();
        true
    }

    /// The newest read, applied or not: what a new read is compared with.
    pub fn latest_snapshot(&self) -> Option<Arc<Result<Snapshot, String>>> {
        self.pending.clone().or_else(|| self.snapshot.clone())
    }

    /// Whether a refresh has landed for this room: the early paint from the disk index alone
    /// does not count.
    pub fn has_full_read(&self) -> bool {
        self.latest_snapshot().is_some_and(|latest| match &*latest {
            Ok(snapshot) => !snapshot.early,
            Err(_) => true,
        })
    }

    pub fn set_view(&mut self, view: MemoryView) {
        self.view = view;
        if view != MemoryView::Graph {
            self.graph.hide();
        }
        if view != MemoryView::Bulletin {
            self.about_focused = false;
        }
    }

    /// Recomputes `graph.visible_mask` from `graph_filter` without rebuilding physics.
    pub fn recompute_visible_mask(&mut self) {
        let lands = &self.graph.lands;
        let mask = (self.graph_filter).visible_mask(self.notes(), lands, Utc::now());
        self.graph.set_visible_mask(mask);
    }

    fn apply_filter_change(&mut self) {
        self.graph_filter.temp_revealed = None;
        self.recompute_visible_mask();
        if let Some(path) = &self.graph_filter_path
            && let Err(error) = self.graph_filter.save(path)
        {
            eprintln!("graph filter: could not save {}: {error:#}", path.display());
        }
    }

    pub fn set_session_age(&mut self, age: SessionAge) {
        if self.graph_filter.sessions != age {
            self.graph_filter.sessions = age;
            self.apply_filter_change();
        }
    }

    pub fn toggle_bulletin(&mut self) {
        self.graph_filter.bulletin = !self.graph_filter.bulletin;
        self.apply_filter_change();
    }

    pub fn toggle_graph_folder(&mut self, folder: &str) {
        self.graph_filter.toggle_land(folder, &self.graph.lands);
        self.apply_filter_change();
    }

    pub fn toggle_writer(&mut self, writer: &str) {
        if !self.graph_filter.writers.remove(writer) {
            self.graph_filter.writers.insert(writer.to_owned());
        }
        self.apply_filter_change();
    }

    pub fn clear_writers(&mut self) {
        if !self.graph_filter.writers.is_empty() {
            self.graph_filter.writers.clear();
            self.apply_filter_change();
        }
    }

    pub fn toggle_inactive_status(&mut self) {
        self.graph_filter.hide_inactive_status = !self.graph_filter.hide_inactive_status;
        self.apply_filter_change();
    }

    pub fn set_temp_revealed(&mut self, path: Option<String>) {
        if self.graph_filter.temp_revealed != path {
            self.graph_filter.temp_revealed = path;
            self.recompute_visible_mask();
        }
    }

    /// Sorted distinct non-empty `writer` frontmatter values across the vault.
    /// Cached per snapshot generation.
    pub fn graph_writers(&self) -> Arc<Vec<String>> {
        self.derived.borrow_mut().writers.get(&self.generation, || {
            Arc::new(
                self.notes()
                    .iter()
                    .filter_map(|note| note.note.field("writer"))
                    .map(str::trim)
                    .filter(|writer| !writer.is_empty())
                    .map(str::to_owned)
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect(),
            )
        })
    }

    fn update_temp_revealed_for(&mut self, path: &str) {
        let now = Utc::now();
        let prev = self.graph_filter.temp_revealed.take();
        let hidden = self.note_index(path).is_some_and(|index| {
            let land = self.graph.lands.key_of(index);
            let land = land.unwrap_or_else(|| note_folder(path));
            !(self.graph_filter).is_visible_in(&self.notes()[index], land, now)
        });
        self.graph_filter.temp_revealed = prev;
        self.set_temp_revealed(hidden.then(|| path.to_owned()));
    }

    /// Active 3D memory graph shape (`Brain`, `World`, or `Galaxy`).
    pub fn graph_shape(&self) -> GraphShape {
        self.graph_shape
    }

    /// Whether the memory snapshot and the 3D shape buffer for `shape` have finished loading.
    #[cfg(feature = "snapshots")]
    pub fn is_graph_ready(&self, shape: GraphShape) -> bool {
        self.snapshot.is_some()
            && self.pending.is_none()
            && self.shape_switch_in_flight.is_none()
            && !self.graph.positions_pending()
            && (self.graph.is_empty() || self.graph.has_shape_buffer(shape))
    }

    /// Selects a 3D memory graph shape, keeping per-shape camera state and saving the choice.
    /// Returns a background [`ShapeSwitchJob`] when the loaded shape buffer needs re-projection.
    pub fn set_graph_shape(&mut self, shape: GraphShape) -> Option<ShapeSwitchJob> {
        let changed = self.graph_shape != shape;
        self.graph_shape = shape;
        self.graph.set_shape(shape);
        if changed
            && let Some(path) = &self.graph_shape_path
            && let Err(error) = save_graph_shape(path, shape)
        {
            eprintln!("graph shape: could not save {}: {error:#}", path.display());
        }
        self.take_shape_switch_job()
    }

    /// Returns a [`ShapeSwitchJob`] when the loaded shape buffer does not match the chosen shape
    /// and no matching switch job is already running.
    pub fn take_shape_switch_job(&mut self) -> Option<ShapeSwitchJob> {
        let target = self.graph_shape;
        let build = self.graph.build_id();
        if self.shape_switch_in_flight == Some((build, target)) {
            return None;
        }
        let job = self.graph.shape_switch_job(target)?;
        self.shape_switch_in_flight = Some((build, target));
        Some(job)
    }

    /// Applies a finished off-thread shape re-projection if it still matches the chosen shape and
    /// current graph build. Returns any retired buffer to drop off the UI thread.
    pub fn apply_shape_switch(&mut self, built: BuiltShape) -> Option<Arc<ShapeBuffer>> {
        if self.shape_switch_in_flight == Some((built.build, built.buffer.shape)) {
            self.shape_switch_in_flight = None;
        }
        if built.buffer.shape != self.graph_shape {
            return None;
        }
        self.graph.apply_shape_switch(built)
    }

    /// What to do about a pending graph rebuild: start a job now, wait (once) and ask again,
    /// or nothing. Rebuilds start at most ten a second, one at a time.
    pub fn next_graph_step(&mut self, now: Instant) -> GraphStep {
        match self.gate.poll(now) {
            Gate::Idle => GraphStep::Idle,
            Gate::Wait(after) => GraphStep::Wait(after),
            Gate::Start => {
                let snapshot = self
                    .pending
                    .clone()
                    .or_else(|| self.snapshot.clone())
                    .unwrap_or_else(|| Arc::new(Ok(self.empty_snapshot())));
                GraphStep::Start(
                    GraphJob::new(
                        self.epoch,
                        snapshot,
                        self.selected.clone(),
                        self.graph_filter.clone(),
                        std::mem::take(&mut self.displaced),
                    )
                    .with_shape(self.graph_shape),
                )
            }
        }
    }

    fn empty_snapshot(&self) -> Snapshot {
        Snapshot::new(PathBuf::new(), Vec::new(), false, Vec::new(), 0)
    }

    /// The timer a [`GraphStep::Wait`] asked for ran out.
    pub fn graph_timer_fired(&mut self) {
        self.gate.timer_fired();
    }

    /// Swaps in a finished rebuild and its prepared visibility mask. If the filter changed
    /// during the job, refreshes the mask against the new snapshot. Returns what was swapped
    /// out for the caller to free on another thread, or `None` for a room no longer shown.
    pub fn apply_graph(&mut self, built: BuiltGraph) -> Option<Retired> {
        if built.epoch != self.epoch {
            return None;
        }
        self.gate.finished();
        let BuiltGraph {
            snapshot,
            mut graph,
            filter,
            visible_mask,
            selected_at_start,
            keep_selected,
            fallback,
            ..
        } = built;
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| Arc::ptr_eq(pending, &snapshot))
        {
            self.pending = None;
        }
        if self.selected == selected_at_start {
            if !keep_selected {
                self.selected = fallback;
            }
        } else if self
            .selected
            .as_ref()
            .is_some_and(|path| !graph.by_path.contains_key(path))
        {
            // The user picked a note while this was being built: check the new graph's index.
            self.selected = fallback;
        }
        self.graph_indices = std::mem::take(&mut graph.indices);
        let old_graph = self.graph.apply(graph);
        self.shape_switch_in_flight = None;
        if self.graph.shape() != self.graph_shape {
            self.graph.set_initial_shape(self.graph_shape);
        }
        let old_snapshot = self.snapshot.replace(snapshot);
        self.generation += 1;
        self.check_bodies();
        if self.graph_filter == filter {
            self.graph.set_visible_mask(visible_mask);
        } else {
            self.recompute_visible_mask();
        }
        // The listed notes came from the old snapshot.
        self.graph_find_hits = self.graph_search();
        Some(Retired {
            _snapshot: old_snapshot,
            _graph: old_graph,
        })
    }

    /// Builds and applies every pending rebuild here, ignoring the pace limit (tests).
    #[cfg(test)]
    pub fn settle_graph(&mut self) {
        loop {
            self.gate.forget_clock();
            match self.next_graph_step(Instant::now()) {
                GraphStep::Start(job) => {
                    self.apply_graph(job.run());
                }
                GraphStep::Wait(_) | GraphStep::Idle => break,
            }
        }
    }

    #[cfg(test)]
    pub fn graph_notes(&self) -> Vec<MemoryNote> {
        let notes = self.notes();
        self.graph_indices
            .iter()
            .enumerate()
            .filter(|&(node, _)| self.graph.is_whole_visible(node))
            .filter_map(|(_, &index)| notes.get(index).cloned())
            .collect()
    }

    /// The note of node `node` of the graph shown (an open region's, or the whole one).
    pub fn graph_note(&self, node: usize) -> Option<&MemoryNote> {
        let index = *self.graph_indices.get(self.graph.whole_node(node)?)?;
        self.notes().get(index)
    }

    pub fn snapshot(&self) -> Option<&Result<Snapshot, String>> {
        self.snapshot.as_deref()
    }

    pub fn notes(&self) -> &[MemoryNote] {
        match self.snapshot.as_deref() {
            Some(Ok(snapshot)) => &snapshot.notes,
            _ => &[],
        }
    }

    /// Snapshot generation counter; increments whenever the active snapshot or room changes.
    #[cfg(test)]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    fn ensure_path_index(&self) {
        let mut index = self.path_index.borrow_mut();
        if index.ready && index.generation == self.generation {
            return;
        }
        let notes = self.notes();
        index.by_path.clear();
        index.by_path.reserve(notes.len());
        for (i, note) in notes.iter().enumerate() {
            // Keep the first note for a path, matching `iter().find(...)`.
            index.by_path.entry(note.path.clone()).or_insert(i);
        }
        index.generation = self.generation;
        index.ready = true;
        #[cfg(test)]
        {
            index.builds += 1;
        }
    }

    fn ensure_search_meta(&self) {
        let mut index = self.search_meta.borrow_mut();
        if index.ready && index.generation == self.generation {
            return;
        }
        let notes = self.notes();
        index.entries.clear();
        index.entries.reserve(notes.len());
        for note in notes {
            index
                .entries
                .push((note.path.to_lowercase(), note_title(note).to_lowercase()));
        }
        index.generation = self.generation;
        index.ready = true;
        #[cfg(test)]
        {
            index.builds += 1;
        }
    }

    /// Index of the first note at `path` in [`Self::notes`], cached per snapshot generation.
    pub fn note_index(&self, path: &str) -> Option<usize> {
        self.ensure_path_index();
        self.path_index.borrow().by_path.get(path).copied()
    }

    /// The note at `path` in [`Self::notes`], resolved in O(1) from the per-generation path index.
    pub fn note_by_path(&self, path: &str) -> Option<&MemoryNote> {
        let index = self.note_index(path)?;
        self.notes().get(index).filter(|note| note.path == path)
    }

    pub fn selected(&self) -> Option<&MemoryNote> {
        let path = self.selected.as_deref()?;
        self.note_by_path(path)
    }

    pub fn select(&mut self, path: &str) {
        if self.note_index(path).is_some() {
            self.selected = Some(path.to_owned());
            self.recents.touch(path);
            self.update_temp_revealed_for(path);
            self.editor = None;
            self.error = None;
            if self.view != MemoryView::Notes {
                self.set_view(MemoryView::Notes);
            }
        }
    }

    /// Opens `path` in place, recording the previous note or Bulletin view for [`Self::go_back`].
    pub fn open_link(&mut self, path: &str) -> bool {
        if self.note_index(path).is_none() {
            return false;
        }
        let previous = match self.view {
            MemoryView::Bulletin => Some(NavTarget::Bulletin),
            MemoryView::Notes | MemoryView::Graph | MemoryView::Wiki => self
                .selected
                .as_deref()
                .filter(|current| *current != path)
                .map(|current| NavTarget::Note(current.to_owned())),
        };
        if let Some(target) = previous
            && self.history.last() != Some(&target)
        {
            self.history.push(target);
        }
        self.recents.touch(path);
        self.selected = Some(path.to_owned());
        self.update_temp_revealed_for(path);
        self.editor = None;
        self.error = None;
        self.set_view(MemoryView::Notes);
        true
    }

    pub fn can_go_back(&self) -> bool {
        !self.history.is_empty()
    }

    pub fn go_back(&mut self) -> bool {
        while let Some(target) = self.history.pop() {
            match target {
                NavTarget::Bulletin => {
                    self.editor = None;
                    self.error = None;
                    self.set_view(MemoryView::Bulletin);
                    return true;
                }
                NavTarget::Note(path) => {
                    if self.note_index(&path).is_some() {
                        self.selected = Some(path.clone());
                        self.update_temp_revealed_for(&path);
                        self.editor = None;
                        self.error = None;
                        self.set_view(MemoryView::Notes);
                        return true;
                    }
                }
            }
        }
        false
    }

    pub fn selected_path(&self) -> Option<&str> {
        self.selected.as_deref()
    }

    /// The Finder rows for the box text: the best notes, or the recent ones when it is empty.
    pub fn finder_hits(&self) -> Vec<Hit> {
        self.with_finder_candidates(|candidates| {
            finder::search(&self.finder_query, candidates, &self.recents, FINDER_ROWS)
        })
    }

    /// The missing concepts (linked from several notes, explained by none) that fit the box text.
    pub fn finder_concepts(&self) -> Vec<MissingConcept> {
        self.with_finder_candidates(|candidates| {
            // The wiki's pages neither ask for a concept nor explain one.
            let notes: Vec<Candidate> = (candidates.iter())
                .filter(|note| !is_wiki(note.path))
                .copied()
                .collect();
            let mut missing = missing_concepts(&notes, MISSING_CONCEPT_MIN_NOTES);
            missing.retain(|concept| !is_wiki(&concept.term));
            concept_suggestions(&self.finder_query, &missing, 3)
                .into_iter()
                .cloned()
                .collect()
        })
    }

    /// Sets the Graph view's box text and lists the notes that fit it, best first.
    pub fn set_graph_find_query(&mut self, query: String) {
        self.graph_find_query = query;
        self.graph_find_row = 0;
        self.graph_find_hits = self.graph_search();
    }

    /// The notes with a point in the graph that fit the box text; none while it is blank.
    fn graph_search(&self) -> Vec<Hit> {
        if self.graph_find_query.trim().is_empty() {
            return Vec::new();
        }
        self.with_finder_candidates(|candidates| {
            let points: Vec<Candidate> = (candidates.iter())
                .filter(|note| self.graph.index_of(note.path).is_some())
                .copied()
                .collect();
            finder::search(
                &self.graph_find_query,
                &points,
                &self.recents,
                GRAPH_FIND_ROWS,
            )
        })
    }

    /// Asks the graph to aim at the point of the note at `path`, revealing it if the filters
    /// hide it. The view and the reader's selected note stay as they are. `false` when the
    /// note has no point.
    pub fn focus_graph_note(&mut self, path: &str) -> bool {
        if self.graph.index_of(path).is_none() {
            return false;
        }
        self.update_temp_revealed_for(path);
        self.graph.focus_on_entry = Some(path.to_owned());
        // Drops a click on another point that still waits for the double-click time.
        self.graph.click += 1;
        self.graph.hover = None;
        self.graph.hover_region = None;
        true
    }

    /// Builds the Finder's candidates from the notes and hands them to `f`.
    fn with_finder_candidates<R>(&self, f: impl FnOnce(&[Candidate]) -> R) -> R {
        let notes = self.notes();
        let aliases: Vec<Vec<&str>> = notes.iter().map(|note| note.note.aliases()).collect();
        let tags: Vec<Vec<&str>> = notes.iter().map(|note| note.note.list("tags")).collect();
        let links: Vec<Vec<String>> = notes.iter().map(|note| note.note.links()).collect();
        let titles: Vec<String> = notes.iter().map(note_title).collect();
        let candidates: Vec<Candidate> = notes
            .iter()
            .enumerate()
            .map(|(index, note)| Candidate {
                path: &note.path,
                title: &titles[index],
                aliases: &aliases[index],
                link_target: md_stem(&note.path),
                links: &links[index],
                author: note.note.writer(),
                tags: &tags[index],
                summary: note.note.summary(),
                body: &note.note.body,
                date: note.note.created(),
                written: note.note.belongs_to_user(),
            })
            .collect();
        f(&candidates)
    }

    #[cfg(test)]
    pub fn visible_indices(&self) -> Vec<usize> {
        self.visible_cached().as_ref().clone()
    }

    /// Active body-search revision for `(self.generation, query)`, or `0` when no body hits
    /// apply to the current snapshot generation and query.
    fn body_hits_rev(&self, query: &str) -> u64 {
        if query.is_empty() {
            return 0;
        }
        let key = SearchKey {
            generation: self.generation,
            query: query.to_owned(),
        };
        match self.body_search.hits_for(&key) {
            Some(hits) if !hits.is_empty() => self.body_search.rev(),
            _ => 0,
        }
    }

    fn tree_key(&self) -> (u64, String, u64) {
        let query = note_body::query_key(&self.search);
        let body_rev = self.body_hits_rev(&query);
        (self.generation, query, body_rev)
    }

    /// The notes the stub part of the search keeps (no file read), per snapshot generation and
    /// normalized query.
    fn meta_cached(&self) -> Arc<Vec<usize>> {
        let query = note_body::query_key(&self.search);
        let key = (self.generation, query.clone());
        self.derived.borrow_mut().meta.get(&key, || {
            let notes = self.notes();
            if query.is_empty() {
                return Arc::new((0..notes.len()).collect());
            }
            if notes.len() < SEARCH_META_THRESHOLD {
                return Arc::new(
                    notes
                        .iter()
                        .enumerate()
                        .filter(|(_, note)| note_body::meta_matches(note, &query))
                        .map(|(index, _)| index)
                        .collect(),
                );
            }
            self.ensure_search_meta();
            let search_meta = self.search_meta.borrow();
            Arc::new(
                search_meta
                    .entries
                    .iter()
                    .enumerate()
                    .filter(|(_, (path, title))| path.contains(&query) || title.contains(&query))
                    .map(|(index, _)| index)
                    .collect(),
            )
        })
    }

    /// The search's notes in vault order: the stub matches plus the body hits streamed so far.
    fn visible_cached(&self) -> Arc<Vec<usize>> {
        let key = self.tree_key();
        let cached = self.derived.borrow().search.get_hit(&key);
        if let Some(visible) = cached {
            return visible;
        }
        let meta = self.meta_cached();
        let visible = match self
            .search_key()
            .and_then(|search| self.body_search.hits_for(&search))
        {
            Some(hits) if !hits.is_empty() => Arc::new(note_body::merge_hits(&meta, hits)),
            _ => meta,
        };
        self.derived.borrow_mut().search.put(&key, visible.clone());
        visible
    }

    /// The note list as drawn: the tree of the notes the search keeps, folders closed except the
    /// ones in `open_folders`, and every folder open while a search is active. Built once per
    /// snapshot, search text and set of open folders.
    pub fn tree_rows(&mut self) -> Arc<Vec<note_tree::Row>> {
        self.reveal_selected();
        let tree_key = self.tree_key();
        let key = (tree_key.clone(), self.folders_rev);
        let cached = self.derived.borrow().rows.get_hit(&key);
        if let Some(rows) = cached {
            return rows;
        }
        let cached = self.derived.borrow().tree.get_hit(&tree_key);
        let tree = cached.unwrap_or_else(|| {
            let visible = self.visible_cached();
            let notes = self.notes();
            let paths: Vec<String> = visible
                .iter()
                .filter_map(|&i| notes.get(i).map(|note| note.path.clone()))
                .collect();
            let tree = Arc::new(note_tree::build_tree(&paths));
            self.derived.borrow_mut().tree.put(&tree_key, tree.clone());
            tree
        });
        let filtering = !tree_key.1.is_empty();
        let rows = Arc::new(note_tree::flatten(&tree, &self.open_folders, filtering));
        self.derived.borrow_mut().rows.put(&key, rows.clone());
        rows
    }

    /// Flattened tree rows paired with their snapshot note indices, cached per snapshot
    /// generation, normalized search query, active body hits and open folders.
    pub fn indexed_tree_rows(&mut self) -> Arc<Vec<IndexedTreeRow>> {
        self.reveal_selected();
        let (generation, query, body_rev) = self.tree_key();
        let key = (generation, query, body_rev, self.folders_rev);
        {
            let cache = self.indexed_rows.borrow();
            if cache.key.as_ref() == Some(&key) {
                return Arc::clone(&cache.rows);
            }
        }
        let rows = self.tree_rows();
        self.ensure_path_index();
        let path_index = self.path_index.borrow();
        let indexed = Arc::new(
            rows.iter()
                .map(|row| {
                    let note_index = (!row.is_folder)
                        .then(|| path_index.by_path.get(&row.path).copied())
                        .flatten();
                    IndexedTreeRow {
                        row: row.clone(),
                        note_index,
                    }
                })
                .collect(),
        );
        drop(path_index);
        let mut cache = self.indexed_rows.borrow_mut();
        cache.key = Some(key);
        cache.rows = Arc::clone(&indexed);
        indexed
    }

    #[cfg(test)]
    pub fn open_folders_for_test(&self) -> HashSet<String> {
        self.open_folders.clone()
    }

    /// Opens the parents of the selected note once per selection, so the open note is always in
    /// view but the user can close a parent afterwards.
    fn reveal_selected(&mut self) {
        if self.revealed == self.selected {
            return;
        }
        if let Some(path) = &self.selected {
            let mut changed = false;
            for folder in note_tree::ancestors(path) {
                changed |= self.open_folders.insert(folder);
            }
            if changed {
                self.folders_rev += 1;
            }
        }
        self.revealed = self.selected.clone();
    }

    pub fn toggle_folder(&mut self, path: &str) {
        if !self.open_folders.remove(path) {
            self.open_folders.insert(path.to_owned());
        }
        self.folders_rev += 1;
    }

    pub fn all_bulletin_entries(&self) -> Arc<Vec<BulletinEntry>> {
        self.derived
            .borrow_mut()
            .all_entries
            .get(&self.generation, || {
                Arc::new(bulletin_entries(
                    self.notes(),
                    self.facts(),
                    &BulletinFilter::default(),
                ))
            })
    }

    pub fn bulletin_entries(&self) -> Arc<Vec<BulletinEntry>> {
        let key = (self.generation, self.bulletin_filter.clone());
        self.derived.borrow_mut().entries.get(&key, || {
            Arc::new(bulletin_entries(
                self.notes(),
                self.facts(),
                &self.bulletin_filter,
            ))
        })
    }

    /// The graph facts of [`MemoryTab::notes`] when the notes are stubs.
    fn facts(&self) -> Option<&[GraphNote]> {
        match self.snapshot.as_deref() {
            Some(Ok(snapshot)) => snapshot
                .facts
                .as_deref()
                .map(Vec::as_slice)
                .filter(|facts| facts.len() == snapshot.notes.len()),
            _ => None,
        }
    }

    pub fn bulletin_agents(&self) -> Arc<Vec<String>> {
        let all = self.all_bulletin_entries();
        self.derived.borrow_mut().agents.get(&self.generation, || {
            let agents: BTreeSet<String> = all
                .iter()
                .filter(|entry| !entry.agent.is_empty())
                .map(|entry| entry.agent.clone())
                .collect();
            Arc::new(agents.into_iter().collect())
        })
    }

    pub fn bulletin_outcomes(&self) -> Arc<Vec<String>> {
        let all = self.all_bulletin_entries();
        self.derived
            .borrow_mut()
            .outcomes
            .get(&self.generation, || {
                let outcomes: BTreeSet<String> = all
                    .iter()
                    .filter(|entry| !entry.outcome.is_empty())
                    .map(|entry| entry.outcome.clone())
                    .collect();
                Arc::new(outcomes.into_iter().collect())
            })
    }

    /// The notes linking to the selected one, from a reverse index built once per snapshot.
    #[cfg(test)]
    pub fn backlinks(&self) -> Vec<usize> {
        self.selected()
            .zip(self.note_links())
            .map_or_else(Vec::new, |(selected, links)| {
                links.to(&selected.path).to_vec()
            })
    }

    /// Shared index for link targets and incoming links in this snapshot.
    pub fn note_links(&self) -> Option<&Backlinks> {
        self.snapshot()?
            .as_ref()
            .ok()
            .map(|snapshot| &*snapshot.links)
    }

    pub fn vault_root(&self) -> Option<&Path> {
        match self.snapshot.as_deref()? {
            Ok(snapshot) => Some(snapshot.vault_root.as_path()),
            Err(_) => None,
        }
    }

    pub fn obsidian_installed(&self) -> bool {
        self.snapshot
            .as_deref()
            .is_some_and(|snapshot| matches!(snapshot, Ok(snapshot) if snapshot.obsidian_installed))
    }

    /// Opens the comment box on the note at `path`, keeping an unsaved draft for it. A save in
    /// flight keeps the box it came from.
    pub fn open_comment(&mut self, path: &str) {
        let keep = self.comment.as_ref().is_some_and(|comment| {
            comment.saving()
                || (comment.path == path && !matches!(comment.status, CommentStatus::Saved(_)))
        });
        if !keep {
            self.comment = Some(NoteComment::new(path));
        }
    }

    pub fn finish_comment(&mut self, path: &str, result: Result<(), String>) {
        if let Some(comment) = self.comment.as_mut().filter(|comment| comment.path == path) {
            comment.finish(result);
        }
    }

    pub fn begin_edit(&mut self, path: String, text: String, is_new: bool) {
        self.editor = Some(Editor { path, text, is_new });
        self.error = None;
        self.set_view(MemoryView::Notes);
    }

    pub fn open_new_note(&mut self, path: String, text: String) {
        self.selected = Some(path.clone());
        self.editor = Some(Editor {
            path,
            text,
            is_new: true,
        });
        self.error = None;
        self.set_view(MemoryView::Notes);
    }

    pub fn finish_save(&mut self, result: Result<(), String>) {
        self.saving = false;
        match result {
            Ok(()) => {
                self.error = None;
                // Saved once, the note is the user's even if empty.
                if let Some(editor) = &mut self.editor {
                    editor.is_new = false;
                }
            }
            Err(error) => self.error = Some(error),
        }
    }

    /// Closes the editor. Returns the path of a note created by "New note" and never saved, for
    /// the caller to remove if it is still empty on disk.
    pub fn close_editor(&mut self) -> Option<String> {
        self.error = None;
        self.editor
            .take()
            .filter(|editor| editor.is_new)
            .map(|editor| editor.path)
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::*;
    use super::*;

    #[test]
    fn path_index_builds_once_per_generation_and_tracks_updates() {
        let room = Path::new("/tmp/room-f26-index");
        let mut tab = MemoryTab::default();
        tab.show_room(room);
        let mut notes = synthetic_notes(3_000, 3);
        notes.push(note("files/dup.md", "first", "summary: First"));
        notes.push(note("files/dup.md", "second", "summary: Second"));
        tab.set_snapshot(room, Ok(snapshot(notes)));
        tab.settle_graph();
        let gen1 = tab.generation();

        assert_eq!(
            tab.path_index.borrow().builds,
            0,
            "path index builds lazily so apply_graph stays O(1)"
        );
        assert_eq!(tab.note_index("modules/n-0.md"), Some(0));
        assert_eq!(tab.note_index("files/n-2997.md"), Some(2_997));
        assert_eq!(tab.note_index("files/dup.md"), Some(3_000));
        assert_eq!(
            tab.note_by_path("files/dup.md")
                .and_then(|note| note.note.summary()),
            Some("First")
        );
        assert_eq!(tab.note_index("missing/note.md"), None);
        assert_eq!(tab.path_index.borrow().builds, 1);

        let rows = tab.indexed_tree_rows();
        assert!(!rows.is_empty());
        assert_eq!(
            tab.path_index.borrow().builds,
            1,
            "same generation reuses path index"
        );

        // New snapshot replaces the generation and invalidates the old index.
        let mut updated = synthetic_notes(3_000, 3);
        updated.remove(0);
        updated.push(note("files/added.md", "fresh", "summary: Fresh"));
        tab.set_snapshot(room, Ok(snapshot(updated)));
        tab.settle_graph();
        assert_eq!(tab.generation(), gen1 + 1);
        assert_eq!(tab.note_index("modules/n-0.md"), None);
        assert_eq!(tab.note_index("files/added.md"), Some(2_999));
        assert_eq!(tab.path_index.borrow().builds, 2);

        tab.show_room(Path::new("/tmp/room-f26-other"));
        assert_eq!(tab.note_index("files/added.md"), None);
    }

    #[test]
    fn indexed_tree_rows_stay_cached_across_idle_search_polls_and_same_folder_selection() {
        let (mut tab, _) = tab_with(3_000);
        tab.toggle_folder("files");
        let first = tab.indexed_tree_rows();
        let plain = tab.tree_rows();
        assert_eq!(first.len(), plain.len());
        let notes = tab.notes();
        for (entry, raw) in first.iter().zip(plain.iter()) {
            assert_eq!(entry.row, *raw);
            if entry.row.is_folder {
                assert_eq!(entry.note_index, None);
            } else {
                let index = entry.note_index.expect("note row carries index");
                assert_eq!(notes[index].path, entry.row.path);
            }
        }

        // Calling search_job on every render with an empty search must not invalidate the cache.
        for _ in 0..5 {
            assert!(tab.search_job().is_none());
            assert!(Arc::ptr_eq(&first, &tab.indexed_tree_rows()));
            assert!(Arc::ptr_eq(&plain, &tab.tree_rows()));
        }

        // Selecting another note inside an already-open folder reuses the cached rows.
        tab.select("files/n-1.md");
        assert!(Arc::ptr_eq(&first, &tab.indexed_tree_rows()));
        tab.select("files/n-2997.md");
        assert!(Arc::ptr_eq(&first, &tab.indexed_tree_rows()));

        // Selecting a note in a closed folder opens that folder and refreshes the rows.
        tab.select("settings/n-3.md");
        let after = tab.indexed_tree_rows();
        assert!(!Arc::ptr_eq(&first, &after));
        assert!(
            after
                .iter()
                .any(|entry| !entry.row.is_folder && entry.row.path == "settings/n-3.md")
        );
    }

    #[test]
    fn search_filters_by_snapshot_generation_and_rejects_stale_body_results() {
        let dir = tempfile::tempdir().unwrap();
        let (full, stubbed) = stub_vault(dir.path(), 70);
        let room = Path::new("/tmp/room-f26-search");
        let mut tab = MemoryTab::default();
        tab.show_room(room);
        tab.set_snapshot(room, Ok(stubbed.clone()));
        tab.settle_graph();

        // Normalized queries share the cached filter results and match meta_matches exactly.
        tab.search = "heading 7".into();
        let exact = tab.indexed_tree_rows();
        let expected: Vec<usize> = tab
            .notes()
            .iter()
            .enumerate()
            .filter(|(_, note)| note_body::meta_matches(note, "heading 7"))
            .map(|(index, _)| index)
            .collect();
        assert_eq!(tab.visible_indices(), expected);
        tab.search = "  HEADING 7  ".into();
        assert!(Arc::ptr_eq(&exact, &tab.indexed_tree_rows()));
        assert_eq!(tab.search_meta.borrow().builds, 1);

        // Stream body hits for generation 1, then advance to generation 2.
        tab.search = "secret1".into();
        let mut job = tab.search_job().expect("body search job");
        let old_key = job.key.clone();
        let chunk = job.next_chunk(20).unwrap();
        let hits = note_body::scan_bodies(&job.root, &chunk, &job.key.query);
        assert_eq!(tab.add_body_hits(&old_key, hits), (true, true));
        // Out-of-bounds indices are dropped safely without panicking tree indexing.
        assert_eq!(tab.add_body_hits(&old_key, vec![99_999]), (true, false));
        let gen1_rows = tab.indexed_tree_rows();
        assert!(
            gen1_rows
                .iter()
                .any(|entry| !entry.row.is_folder && entry.note_index.is_some())
        );

        let mut next_snapshot = stubbed;
        next_snapshot.stamp ^= 1;
        tab.set_snapshot(room, Ok(next_snapshot));
        tab.settle_graph();
        assert_eq!(tab.generation(), old_key.generation + 1);
        assert!(
            tab.visible_indices().is_empty(),
            "old generation body hits must not leak into the new snapshot"
        );
        assert_eq!(tab.add_body_hits(&old_key, vec![0]), (false, false));
        assert!(!tab.finish_body_search(&old_key));

        let fresh_job = tab
            .search_job()
            .expect("new snapshot starts a new body search");
        assert_eq!(fresh_job.key.generation, tab.generation());
        assert_eq!(full.len(), tab.notes().len());
    }

    #[test]
    fn selection_and_open_folders_stay_stable_across_refresh_and_reset_on_room_change() {
        let room_a = Path::new("/tmp/room-f26-a");
        let room_b = Path::new("/tmp/room-f26-b");
        let mut tab = MemoryTab::default();
        tab.show_room(room_a);
        let base = synthetic_notes(2_000, 7);
        tab.set_snapshot(room_a, Ok(snapshot(base.clone())));
        tab.settle_graph();

        tab.toggle_folder("files");
        tab.toggle_folder("commands");
        tab.select("files/n-1501.md");
        let before = tab.indexed_tree_rows();
        assert_eq!(tab.selected_path(), Some("files/n-1501.md"));
        assert!(
            before
                .iter()
                .any(|entry| entry.row.path == "files/n-1501.md")
        );

        // Refreshing with extra notes keeps selection and open folders intact.
        let mut extended = base.clone();
        extended.push(note("files/n-2001.md", "new", "summary: New"));
        tab.set_snapshot(room_a, Ok(snapshot(extended)));
        tab.settle_graph();
        assert_eq!(tab.selected_path(), Some("files/n-1501.md"));
        assert!(tab.open_folders.contains("files"));
        assert!(tab.open_folders.contains("commands"));
        let refreshed = tab.indexed_tree_rows();
        let selected_row = refreshed
            .iter()
            .find(|entry| entry.row.path == "files/n-1501.md")
            .expect("selected note remains in tree");
        assert_eq!(
            selected_row
                .note_index
                .map(|i| tab.notes()[i].path.as_str()),
            Some("files/n-1501.md")
        );

        // Removing the selected note falls back cleanly.
        let remaining: Vec<MemoryNote> = base
            .into_iter()
            .filter(|note| note.path != "files/n-1501.md")
            .collect();
        tab.set_snapshot(room_a, Ok(snapshot(remaining)));
        tab.settle_graph();
        assert_ne!(tab.selected_path(), Some("files/n-1501.md"));
        assert!(tab.selected().is_some());

        // Switching rooms clears open folders and revealed state so the new room reveals cleanly.
        tab.show_room(room_b);
        assert!(tab.open_folders.is_empty());
        assert_eq!(tab.revealed, None);
        tab.set_snapshot(
            room_b,
            Ok(snapshot(vec![note("files/n-1501.md", "b", "summary: B")])),
        );
        tab.settle_graph();
        let rows_b = tab.indexed_tree_rows();
        assert!(tab.open_folders.contains("files"));
        assert!(
            rows_b
                .iter()
                .any(|entry| !entry.row.is_folder && entry.row.path == "files/n-1501.md")
        );
    }
}
