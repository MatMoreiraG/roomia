//! Memory tab data and pure note navigation, search and graph logic.

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeSet, HashMap, HashSet},
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use chrono::Utc;
use roomia_core::vault::{
    Listed,
    affects::Affects,
    garden::{
        GardenPlan, GardenRun, GardenSummary, ReviewAgent, ReviewPlan, ReviewSummary,
        cheap_reviewer, garden_summary, review_summary,
    },
    metrics::ReviewRecord,
    note::{Frontmatter, Note},
    schema::Ownership,
    stale::Staleness,
};

use gpui::SharedString;

mod words {
    use roomia_i18n::t;

    pub fn view_graph() -> &'static str {
        t("memory.view_graph", "Graph")
    }
    pub fn view_last_note() -> &'static str {
        t("memory_state.view_last_note", "Last note")
    }
    pub fn rebuild_pages() -> &'static str {
        t("memory_state.rebuild_pages", "Rebuild day and agent pages")
    }
    pub fn rebuilding() -> &'static str {
        t("memory_state.rebuilding", "Rebuilding...")
    }
    pub fn nothing_changed() -> &'static str {
        t("memory_state.nothing_changed", "Nothing changed")
    }
    pub fn rebuilt_pages(days: usize, agents: usize) -> String {
        t(
            "memory_state.rebuilt_pages",
            "Rebuilt {days} day pages and {agents} agent pages",
        )
        .replace("{days}", &days.to_string())
        .replace("{agents}", &agents.to_string())
    }
    pub fn refresh_notes() -> &'static str {
        t("memory_state.refresh_notes", "Refresh notes with AI")
    }
    pub fn refreshing() -> &'static str {
        t("memory_state.refreshing", "Refreshing...")
    }
    pub fn refreshed_notes(filed: &str, failed: &str) -> String {
        t(
            "memory_state.refreshed_notes",
            "Refreshed {filed} notes, {failed} failed",
        )
        .replace("{filed}", filed)
        .replace("{failed}", failed)
    }
    pub fn top_level() -> &'static str {
        t("memory_state.top_level", "(top level)")
    }
    pub fn review_notes() -> &'static str {
        t("memory_state.review_notes", "Review pending notes")
    }
    pub fn reviewing() -> &'static str {
        t("memory_state.reviewing", "Reviewing...")
    }
    pub fn reviewed_notes(reviewed: &str, failed: &str) -> String {
        t(
            "memory_state.reviewed_notes",
            "Reviewed {reviewed} notes, {failed} failed",
        )
        .replace("{reviewed}", reviewed)
        .replace("{failed}", failed)
    }
}

use super::finder::{
    self, Candidate, Hit, MISSING_CONCEPT_MIN_NOTES, MissingConcept, Recents, concept_suggestions,
    missing_concepts,
};
use super::graph_density::{AutoDensity, Budget, Density, budget};
use super::graph_filter::{GraphFilter, SessionAge};
use super::graph_importance::{Importance, WORLD_RADIUS, world_radius};
use super::graph_lens::Lens;
use super::graph_map::{
    BiomeMap, OCEAN, SUBREGION_MIN, assign_subregions, label_propagate, subdivide,
};
use super::graph_prepare::{
    BuiltGraph, Gate, GraphJob, PreparedGraph, PreviewJob, PreviewLayout, RebuildGate, link_lists,
};
use super::graph_sim::{Camera, Frame, GraphInput, Params, SimRunner, Vec2};
use super::hardware::Knobs;
use super::lands::{Lands, is_wiki};
use super::map_level::{
    Level, MAP_ZOOM, MapLevel, MapNote, assigned_slots, ghost_spot, region_members,
};
use super::memory_index::{Backlinks, Derived, ResolveIndex};
use super::note_body::{self, BodyCache, BodySearch, LoadedBody, SearchJob, SearchKey};
use super::note_tree;
use super::wiki_parts::WikiParts;

/// Vault folders in display order, covering both the new layout and legacy folders.
pub const FOLDERS: [&str; 16] = [
    "modules",
    "files",
    "commands",
    "settings",
    "screens",
    "programs",
    "agents",
    "concepts",
    "decisions",
    "problems",
    "sessions",
    "bulletin",
    "knowledge",
    "open",
    "log",
    "user",
];

/// Entry map opened by default when present in the vault.
pub const START_NOTE: &str = "Start.md";

/// Whether `path` belongs to the chronological log/session/bulletin folders.
pub fn is_log_path(path: &str) -> bool {
    path.starts_with("log/") || path.starts_with("sessions/") || path.starts_with("bulletin/")
}

/// Whether `path` is a session or log note, hidden from the graph by default.
/// `bulletin/` is not included: it is always visible in the graph.
pub fn is_session_path(path: &str) -> bool {
    path.starts_with("log/") || path.starts_with("sessions/")
}

/// The layout seed: the same vault always opens to the same picture.
pub(super) const GRAPH_SEED: u64 = 0x5eed_9a7f;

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
    links: Arc<Backlinks>,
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

/// Where the graph was last painted, in window pixels. The paint writes it; pointer events and
/// the next frame read it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Viewport {
    pub origin: Vec2,
    pub size: Vec2,
}

/// What the pointer is doing in the graph.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Drag {
    #[default]
    None,
    /// Panning from empty space. `velocity` is screen pixels per second, smoothed.
    Pan {
        last: Vec2,
        at: Instant,
        velocity: Vec2,
        moved: f32,
    },
    /// Holding a node. `grab` is the node centre minus the pointer, in world units.
    Node {
        node: usize,
        grab: Vec2,
        last: Vec2,
        moved: f32,
    },
}

/// What a built scene depends on in the graph (see [`GraphState::scene_stamp`]), in two parts:
/// the base (nodes, filters, level, layout) and the view (the camera and the pointer).
#[derive(Clone, Debug, PartialEq)]
pub struct SceneStamp {
    pub base: SceneBaseStamp,
    pub view: SceneViewStamp,
}

/// What the camera and the pointer change: a pan, a zoom, the lens, a hover or a held node.
#[derive(Clone, Debug, PartialEq)]
pub struct SceneViewStamp {
    hover: Option<usize>,
    hover_region: Option<u8>,
    drag: Drag,
    camera: Camera,
    lens: Lens,
}

/// Everything else a scene is made from. The shared parts compare by identity: a new layout,
/// region, filter or Map level is a new value, and the stamp holds them, so an identity cannot
/// be reused for another one.
#[derive(Clone, Debug)]
pub struct SceneBaseStamp {
    input: Arc<GraphInput>,
    importance: Arc<Importance>,
    map_level: Option<Rc<MapLevel>>,
    sub_level: Option<Rc<MapLevel>>,
    /// The physics frame the positions come from: its graph and its publish count.
    frame: (u64, u64),
    published: bool,
    bridge: usize,
    build: u64,
    filter_rev: u64,
    region: Option<(u8, Option<u8>)>,
    /// When the position index (which picks the nodes to draw) was last rebuilt.
    space_at: Option<Instant>,
}

impl PartialEq for SceneBaseStamp {
    fn eq(&self, other: &Self) -> bool {
        fn same<T>(a: &Option<Rc<T>>, b: &Option<Rc<T>>) -> bool {
            match (a, b) {
                (Some(a), Some(b)) => Rc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            }
        }
        Arc::ptr_eq(&self.input, &other.input)
            && Arc::ptr_eq(&self.importance, &other.importance)
            && same(&self.map_level, &other.map_level)
            && same(&self.sub_level, &other.sub_level)
            && self.frame == other.frame
            && self.published == other.published
            && self.bridge == other.bridge
            && self.build == other.build
            && self.filter_rev == other.filter_rev
            && self.region == other.region
            && self.space_at == other.space_at
    }
}

/// The graph's physics, camera and pointer state.
#[derive(Debug, Default)]
pub struct GraphState {
    runner: Option<SimRunner>,
    input: Arc<GraphInput>,
    frame: Frame,
    pub camera: Camera,
    /// The fisheye lens over the camera's screen points (set from the theme every frame).
    pub lens: Lens,
    pub edges: Vec<(usize, usize)>,
    pub degree: Vec<u32>,
    /// How much each note matters (backlinks, type, freshness): sizes, orders and ranks nodes.
    pub importance: Arc<Importance>,
    /// The largest radius any node can have, in world units.
    pub max_world_radius: f32,
    /// Entry pages (see `graph_entry`): no links in the graph, born at the centre.
    pub entry: Vec<bool>,
    /// Linked notes, both directions, per note.
    pub neighbours: Vec<Vec<usize>>,
    /// The halo group of each note's land (see [`Lands::group`]).
    pub groups: Vec<usize>,
    /// Notes written or checked in the last day.
    pub recent: Vec<bool>,
    pub hover: Option<usize>,
    /// The region under the pointer at the Map level.
    pub hover_region: Option<u8>,
    /// The Map level of the current layout, built by the view once per layout on the graph's
    /// own map ([`GraphState::map`]); `None` until then, and the graph stays at the Region level.
    /// It stays the whole vault's while a region is open.
    pub map_level: Option<Rc<MapLevel>>,
    /// The open region, if any. While it is open, every per-node field of this struct holds the
    /// region's graph (its notes, then its ghosts) and the whole graph waits inside it.
    region: Option<RegionView>,
    /// Positions for the current graph worked out here, shown until the physics thread has
    /// published its own: entering or leaving a region swaps the graph, and the picture must not
    /// blink or jump while the thread catches up.
    bridge: Vec<Vec2>,
    pub drag: Drag,
    pub viewport: Rc<Cell<Viewport>>,
    seen_viewport: Viewport,
    last_tick: Option<Instant>,
    /// The physics is allowed to step (the Memory tab's graph is on screen). `show` and `hide`
    /// only talk to the runner when this changes, so a repaint never wakes a settled graph.
    shown: bool,
    /// Counts applied graphs, so a card layout is matched with the graph it was drawn for.
    build: u64,
    /// The card's own picture, for when there is no physics state to draw.
    preview: Option<PreviewLayout>,
    preview_busy: bool,
    /// Bumped by every click, so a single click that turns out to be a double does nothing.
    pub click: u64,
    /// What each node draws, worked out once per note list instead of every frame.
    pub info: Vec<NodeInfo>,
    /// The key of every land in the graph, in vault order, for the legend.
    pub folders: Vec<String>,
    /// The lands of the whole vault, also while a region is open.
    pub lands: Arc<Lands>,
    /// Indices into `edges` touching each node.
    pub incident: Vec<Vec<u32>>,
    by_path: HashMap<String, usize>,
    /// Where the nodes are, indexed; rebuilt only when the positions change.
    pub space: Space,
    space_stamp: Option<(u64, u64)>,
    /// The density the theme asks for; `Auto` is resolved by `auto` from measured frames.
    density: Density,
    auto: AutoDensity,
    /// The hardware knobs in effect, once the app has set them: they replace the density's budget.
    knobs: Option<Knobs>,
    /// The rate last sent to the runner, so only a change is sent.
    rate_sent: Option<(u32, usize)>,
    /// Build plus paint time of the last frame in milliseconds, set by the graph's paint
    /// closure and taken by the next frame (0 when there is none).
    pub frame_ms: Rc<Cell<f32>>,
    /// What the last paint drew, for the FPS overlay. Written only while the overlay is on.
    pub drawn: Rc<Cell<super::frame_stats::Drawn>>,
    /// Set by the paint closure when it asked for another frame (`request_animation_frame`), taken
    /// by the next render: the `ROOMIA_FRAME_STATS` interval counts only after such a frame.
    pub frame_requested: Rc<Cell<bool>>,
    /// How many points `space` was built for, and when.
    space_len: usize,
    space_at: Option<Instant>,
    /// Per-node visibility mask for the currently shown graph (empty means all visible).
    pub visible_mask: Vec<bool>,
    /// Bumped whenever `visible_mask` changes, so `MapLevel` rebuilds without resetting physics.
    filter_rev: u64,
}

/// An open region: the graph shows only its notes, and their links to other regions end at
/// ghosts held still just off its coast. Large regions (`own > SUBREGION_MIN`) also carry a
/// nested [`BiomeMap`] of sub-regions and can drill in one level (`sub: Some(sub_id)`).
#[derive(Debug)]
pub struct RegionView {
    pub id: u8,
    /// The key of its land, which finds it again after a refresh.
    pub name: String,
    /// The text shown for it.
    pub label: String,
    /// Active sub-region id when drilled into a sub-region (`None` at the parent region level).
    pub sub: Option<u8>,
    /// Nested biome map built when the region has strictly more than [`SUBREGION_MIN`] notes.
    pub sub_map: Option<Arc<BiomeMap>>,
    /// Prepared map level for `sub_map` (used to render nested lands, dots and labels).
    sub_level: Option<Rc<MapLevel>>,
    /// Per parent-region own note (`0..parent_own`), its assigned sub-region id.
    sub_assignments: Vec<u8>,
    /// Per node of the active graph (the region's, or the open sub-region's), its node in the
    /// whole graph: own notes first, then ghosts.
    pub nodes: Vec<usize>,
    /// How many of `nodes` are the active region/sub-region's own notes.
    pub own: usize,
    /// The whole graph, set aside while the region (or any of its sub-regions) is open.
    whole: PreparedGraph,
    /// The whole graph's positions when the region opened (empty if it had none yet): where
    /// everything outside the region is drawn again on the way out.
    whole_positions: Vec<Vec2>,
    /// The whole graph's visibility mask while the region is open.
    whole_visible_mask: Vec<bool>,
    /// The camera's centre and zoom before the region opened, glided back to when it closes.
    back: (Vec2, f32),
    /// Parent region state set aside while a sub-region (`sub: Some(_)`) is open.
    parent_state: Option<ParentRegionState>,
}

/// The parent region's graph and camera state, kept while drilled into one of its sub-regions.
#[derive(Debug)]
struct ParentRegionState {
    graph: PreparedGraph,
    positions: Vec<Vec2>,
    nodes: Vec<usize>,
    own: usize,
    visible_mask: Vec<bool>,
    /// Local indices in the parent region graph corresponding to the active sub-region's nodes.
    sub_local_nodes: Vec<usize>,
    back: (Vec2, f32),
}

impl RegionView {
    pub fn ghosts(&self) -> usize {
        self.nodes.len() - self.own
    }

    /// Display name of the active sub-region, if drilled into one.
    pub fn sub_name(&self) -> Option<&str> {
        let sub = self.sub? as usize;
        self.sub_map
            .as_ref()?
            .regions
            .get(sub)
            .map(|region| region.name.as_str())
    }
}

/// FNV-1a over a note key, matching `memory_graph::key_hash`.
fn key_hash(key: &str) -> u64 {
    key.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// Builds a [`MapLevel`] for a nested sub-region [`BiomeMap`] from the parent region's own notes.
#[allow(clippy::too_many_arguments)]
fn build_sub_level(
    sub_map: &Arc<BiomeMap>,
    sub_assignments: &[u8],
    info: &[NodeInfo],
    importance: &Importance,
    keys: &[String],
    visible_mask: &[bool],
    build_id: u64,
    filter_rev: u64,
) -> MapLevel {
    let notes: Vec<MapNote> = info
        .iter()
        .enumerate()
        .map(|(index, item)| MapNote {
            folder: item.folder.as_ref(),
            salt: keys.get(index).map_or(index as u64, |k| key_hash(k)),
            rank: importance.rank_of(index),
            score: importance.score_of(index),
            faded: item.faded,
        })
        .collect();
    MapLevel::build_assigned(
        sub_map.clone(),
        sub_assignments,
        &notes,
        visible_mask,
        (build_id, sub_map.key),
        filter_rev,
    )
}

/// The per-note facts the graph draws with, so a frame never touches the notes themselves.
#[derive(Clone, Debug, Default)]
pub struct NodeInfo {
    /// The file name without `.md`: the label.
    pub stem: SharedString,
    /// The summary or first line: the hovered label.
    pub title: SharedString,
    /// The key of the note's land.
    pub folder: SharedString,
    /// The same land as an index into `Lands::list`, which picks its colour.
    pub land: usize,
    pub faded: bool,
    pub thick: bool,
    /// Tagged `rebuild`: drawn with a thin ring.
    pub rebuild: bool,
}

/// Graphs with at least this many nodes keep a grid of their positions, so a frame only looks
/// at what is on screen. Smaller ones look at every node, as before.
pub const GRID_MIN: usize = 2_000;

/// The group of a node that counts in no folder's halo or name: an open region's ghosts.
pub const NO_GROUP: usize = usize::MAX;

/// Positions as a frame needs them, derived when they change instead of every frame.
#[derive(Debug, Default)]
pub struct Space {
    /// Per folder group: world centre, root mean square spread, node count.
    pub groups: Vec<(Vec2, f32, usize)>,
    grid: Option<Grid>,
    /// Cluster levels built for these positions so far, by level.
    clusters: std::cell::RefCell<Vec<(i32, Rc<Clusters>)>>,
}

/// The nodes merged by world cell (`2^level` world units a side) for a far view of a big
/// graph, with the links between cells once each. Built once per layout and level, so a far
/// frame walks the cells on screen instead of every node and link.
#[derive(Debug)]
pub struct Clusters {
    cell: f32,
    /// `(row, column)` per cluster, sorted.
    keys: Vec<(i32, i32)>,
    pub points: Vec<Cluster>,
    /// Per cluster, `link_start[c]..link_start[c + 1]` in `links`: the other cluster and the
    /// first linked node on this side (for the colour).
    link_start: Vec<u32>,
    links: Vec<(u32, u32)>,
}

#[derive(Clone, Copy, Debug)]
pub struct Cluster {
    /// Mean world position of its nodes.
    pub at: Vec2,
    pub count: u32,
    /// Its best linked node, which gives it its colour and size.
    pub best: usize,
}

impl Clusters {
    pub(super) fn build(
        points: &[Vec2],
        rank: &Importance,
        edges: &[(usize, usize)],
        visible_mask: &[bool],
        cell: f32,
    ) -> Self {
        let is_visible = |index: usize| visible_mask.get(index).copied().unwrap_or(true);
        let key = |p: Vec2| ((p[1] / cell).floor() as i32, (p[0] / cell).floor() as i32);
        let mut keyed: Vec<((i32, i32), u32)> = points
            .iter()
            .enumerate()
            .filter(|&(index, _)| is_visible(index))
            .map(|(index, p)| (key(*p), index as u32))
            .collect();
        keyed.sort_unstable();
        let mut keys = Vec::new();
        let mut clusters: Vec<Cluster> = Vec::new();
        let mut sums: Vec<[f64; 2]> = Vec::new();
        let mut of_node = vec![u32::MAX; points.len()];
        for &(k, index) in &keyed {
            let index = index as usize;
            if keys.last() != Some(&k) {
                keys.push(k);
                clusters.push(Cluster {
                    at: [0.0, 0.0],
                    count: 0,
                    best: index,
                });
                sums.push([0.0, 0.0]);
            }
            let c = clusters.len() - 1;
            let cluster = &mut clusters[c];
            cluster.count += 1;
            if rank.rank_of(index) < rank.rank_of(cluster.best) {
                cluster.best = index;
            }
            sums[c][0] += f64::from(points[index][0]);
            sums[c][1] += f64::from(points[index][1]);
            of_node[index] = c as u32;
        }
        for (cluster, sum) in clusters.iter_mut().zip(&sums) {
            let n = f64::from(cluster.count);
            cluster.at = [(sum[0] / n) as f32, (sum[1] / n) as f32];
        }
        // Links between clusters, once per pair, in both directions.
        let mut pairs: Vec<(u32, u32, u32, u32)> = edges
            .iter()
            .filter_map(|&(from, to)| {
                let (a, b) = (*of_node.get(from)?, *of_node.get(to)?);
                (a != u32::MAX && b != u32::MAX && a != b).then_some(if a < b {
                    (a, b, from as u32, to as u32)
                } else {
                    (b, a, to as u32, from as u32)
                })
            })
            .collect();
        pairs.sort_unstable();
        pairs.dedup_by_key(|pair| (pair.0, pair.1));
        let mut link_start = vec![0u32; clusters.len() + 1];
        for &(a, b, ..) in &pairs {
            link_start[a as usize + 1] += 1;
            link_start[b as usize + 1] += 1;
        }
        for c in 0..clusters.len() {
            link_start[c + 1] += link_start[c];
        }
        let mut fill = link_start.clone();
        let mut links = vec![(0u32, 0u32); pairs.len() * 2];
        for &(a, b, node_a, node_b) in &pairs {
            links[fill[a as usize] as usize] = (b, node_a);
            fill[a as usize] += 1;
            links[fill[b as usize] as usize] = (a, node_b);
            fill[b as usize] += 1;
        }
        Self {
            cell,
            keys,
            points: clusters,
            link_start,
            links,
        }
    }

    /// Clusters whose cell overlaps the world rectangle `lo`..`hi`.
    pub fn near(&self, lo: Vec2, hi: Vec2, mut each: impl FnMut(usize)) {
        let (r0, r1) = (
            (lo[1] / self.cell).floor() as i32,
            (hi[1] / self.cell).floor() as i32,
        );
        let (c0, c1) = (
            (lo[0] / self.cell).floor() as i32,
            (hi[0] / self.cell).floor() as i32,
        );
        let first = self.keys.partition_point(|k| *k < (r0, i32::MIN));
        let last = self.keys.partition_point(|k| *k <= (r1, i32::MAX));
        let mut at = first;
        while at < last {
            let row = self.keys[at].0;
            let start = at + self.keys[at..last].partition_point(|k| *k < (row, c0));
            let end = at + self.keys[at..last].partition_point(|k| *k <= (row, c1));
            (start..end).for_each(&mut each);
            at += self.keys[at..last].partition_point(|k| k.0 <= row);
        }
    }

    /// The clusters linked to `cluster`, each with a node of the link on this side.
    pub fn links(&self, cluster: usize) -> &[(u32, u32)] {
        let start = self.link_start[cluster] as usize;
        let end = self.link_start[cluster + 1] as usize;
        &self.links[start..end]
    }
}

/// A uniform bucket grid over the world positions (a counting sort: `start` per cell indexes
/// `items`).
#[derive(Debug)]
struct Grid {
    origin: Vec2,
    cell: f32,
    cols: usize,
    rows: usize,
    start: Vec<u32>,
    items: Vec<u32>,
}

impl Grid {
    fn build(points: &[Vec2], visible_mask: &[bool]) -> Self {
        let is_visible = |index: usize| visible_mask.get(index).copied().unwrap_or(true);
        let (mut lo, mut hi) = ([f32::MAX; 2], [f32::MIN; 2]);
        let mut count = 0usize;
        for (index, p) in points.iter().enumerate() {
            if !is_visible(index) {
                continue;
            }
            count += 1;
            for axis in 0..2 {
                lo[axis] = lo[axis].min(p[axis]);
                hi[axis] = hi[axis].max(p[axis]);
            }
        }
        let span = [(hi[0] - lo[0]).max(1.0), (hi[1] - lo[1]).max(1.0)];
        // About four nodes per cell, at most 1024 cells a side.
        let cell = (span[0] * span[1] / (count as f32 / 4.0).max(1.0))
            .sqrt()
            .max(span[0].max(span[1]) / 1024.0)
            .max(1e-3);
        let cols = ((span[0] / cell) as usize + 1).min(1025);
        let rows = ((span[1] / cell) as usize + 1).min(1025);
        let mut grid = Self {
            origin: lo,
            cell,
            cols,
            rows,
            start: vec![0; cols * rows + 1],
            items: vec![0; count],
        };
        let cells: Vec<(usize, usize)> = points
            .iter()
            .enumerate()
            .filter(|&(index, _)| is_visible(index))
            .map(|(index, p)| (index, grid.cell_of(*p)))
            .collect();
        for &(_, c) in &cells {
            grid.start[c + 1] += 1;
        }
        for c in 0..cols * rows {
            grid.start[c + 1] += grid.start[c];
        }
        let mut fill = grid.start.clone();
        for &(index, c) in &cells {
            grid.items[fill[c] as usize] = index as u32;
            fill[c] += 1;
        }
        grid
    }

    fn column(&self, x: f32) -> usize {
        (((x - self.origin[0]) / self.cell).max(0.0) as usize).min(self.cols - 1)
    }

    fn row(&self, y: f32) -> usize {
        (((y - self.origin[1]) / self.cell).max(0.0) as usize).min(self.rows - 1)
    }

    fn cell_of(&self, p: Vec2) -> usize {
        self.row(p[1]) * self.cols + self.column(p[0])
    }

    /// Every node in the cells overlapping the world rectangle `lo`..`hi`: a superset of the
    /// nodes inside it.
    fn near(&self, lo: Vec2, hi: Vec2, mut each: impl FnMut(usize)) {
        if hi[0] < self.origin[0]
            || hi[1] < self.origin[1]
            || lo[0] > self.origin[0] + self.cell * self.cols as f32
            || lo[1] > self.origin[1] + self.cell * self.rows as f32
        {
            return;
        }
        let (c0, c1) = (self.column(lo[0]), self.column(hi[0]));
        let (r0, r1) = (self.row(lo[1]), self.row(hi[1]));
        for row in r0..=r1 {
            let first = self.start[row * self.cols + c0] as usize;
            let last = self.start[row * self.cols + c1 + 1] as usize;
            for &item in &self.items[first..last] {
                each(item as usize);
            }
        }
    }
}

impl Space {
    fn build(points: &[Vec2], groups: &[usize], group_count: usize, visible_mask: &[bool]) -> Self {
        let is_visible = |index: usize| visible_mask.get(index).copied().unwrap_or(true);
        let mut sums = vec![[0.0f64; 3]; group_count.max(1)];
        let last = sums.len() - 1;
        let group_of = |index: usize| {
            if !is_visible(index) {
                return None;
            }
            match groups.get(index).copied().unwrap_or(0) {
                NO_GROUP => None,
                group => Some(group.min(last)),
            }
        };
        let mut visible_count = 0usize;
        for (index, p) in points.iter().enumerate() {
            if is_visible(index) {
                visible_count += 1;
            }
            let Some(group) = group_of(index) else {
                continue;
            };
            sums[group][0] += f64::from(p[0]);
            sums[group][1] += f64::from(p[1]);
            sums[group][2] += 1.0;
        }
        let centers: Vec<Vec2> = sums
            .iter()
            .map(|s| {
                let n = s[2].max(1.0);
                [(s[0] / n) as f32, (s[1] / n) as f32]
            })
            .collect();
        let mut spread = vec![0.0f64; sums.len()];
        for (index, p) in points.iter().enumerate() {
            let Some(group) = group_of(index) else {
                continue;
            };
            let c = centers[group];
            spread[group] += f64::from((p[0] - c[0]).powi(2) + (p[1] - c[1]).powi(2));
        }
        Self {
            groups: sums
                .iter()
                .zip(centers)
                .zip(spread)
                .map(|((s, center), spread)| {
                    let rms = (spread / s[2].max(1.0)).sqrt() as f32;
                    (center, rms, s[2] as usize)
                })
                .collect(),
            grid: (visible_count >= GRID_MIN).then(|| Grid::build(points, visible_mask)),
            clusters: Default::default(),
        }
    }

    /// About how many nodes lie in the world rectangle `lo`..`hi` (counted by whole grid
    /// cells, so a little over), or `None` when not indexed. Costs the cells, not the nodes.
    pub fn count_near(&self, lo: Vec2, hi: Vec2) -> Option<usize> {
        let grid = self.grid.as_ref()?;
        if hi[0] < grid.origin[0]
            || hi[1] < grid.origin[1]
            || lo[0] > grid.origin[0] + grid.cell * grid.cols as f32
            || lo[1] > grid.origin[1] + grid.cell * grid.rows as f32
        {
            return Some(0);
        }
        let (c0, c1) = (grid.column(lo[0]), grid.column(hi[0]));
        let (r0, r1) = (grid.row(lo[1]), grid.row(hi[1]));
        Some(
            (r0..=r1)
                .map(|row| {
                    (grid.start[row * grid.cols + c1 + 1] - grid.start[row * grid.cols + c0])
                        as usize
                })
                .sum(),
        )
    }

    /// Whether the nodes are indexed (big graphs).
    pub fn indexed(&self) -> bool {
        self.grid.is_some()
    }

    /// Calls `each` for the nodes that may lie in the world rectangle `lo`..`hi`; `None`
    /// when the nodes are not indexed (small graphs), and the caller scans them all.
    pub fn near(&self, lo: Vec2, hi: Vec2, each: impl FnMut(usize)) -> Option<()> {
        self.grid.as_ref().map(|grid| grid.near(lo, hi, each))
    }
}

impl GraphState {
    /// Builds the graph of `notes` and applies it, all on the calling thread. The app prepares
    /// graphs in the background ([`GraphJob`]); this is for tests and small fixtures.
    #[cfg(test)]
    pub(crate) fn set_notes(&mut self, notes: &[MemoryNote], critical: &[String]) {
        let indices = (0..notes.len()).collect();
        self.apply(PreparedGraph::build(notes, critical, indices, 0));
    }

    /// Swaps a prepared whole graph in: a handful of pointer swaps, whatever the size. Returns
    /// what was swapped out, so the caller can free it on another thread. An open region stays
    /// open on the new graph (a vault refresh while an agent writes notes must not throw the
    /// reader out), its notes and ghosts where they were; if its land is gone, the view goes back.
    pub fn apply(&mut self, prepared: PreparedGraph) -> PreparedGraph {
        let open = self.region.take();
        let sub_name = open
            .as_ref()
            .and_then(|open| open.sub_name().map(str::to_owned));
        let sub_back = open
            .as_ref()
            .and_then(|open| open.parent_state.as_ref().map(|p| p.back));
        let before: HashMap<String, Vec2> = match &open {
            Some(open) => {
                let mut map: HashMap<String, Vec2> = HashMap::new();
                if let Some(parent) = &open.parent_state {
                    for (key, &pos) in parent.graph.input.keys.iter().zip(&parent.positions) {
                        map.insert(key.clone(), pos);
                    }
                }
                for (key, &pos) in self.input.keys.iter().zip(self.positions().iter()) {
                    map.insert(key.clone(), pos);
                }
                map
            }
            None => HashMap::new(),
        };
        let mut retired = self.swap_graph(prepared);
        self.build += 1;
        self.preview = None;
        self.preview_busy = false;
        if let Some(open) = open {
            self.bridge_whole(&open, &before);
            // What came out was the region's graph; the whole graph it stood for retires.
            retired = open.whole;
            self.hover = None;
            self.drag = Drag::None;
            let id = self.map().and_then(|map| map.region(&open.name));
            if !id.is_some_and(|id| self.enter(id, open.back, &before)) {
                self.camera.glide_to(open.back.0, open.back.1);
            } else if let Some(sub_name) = sub_name {
                let sub_id = self
                    .region
                    .as_ref()
                    .and_then(|r| r.sub_map.as_ref())
                    .and_then(|m| m.region(&sub_name));
                if let Some(sub_id) = sub_id {
                    let back = sub_back.unwrap_or((self.camera.center, self.camera.resting_zoom()));
                    self.enter_subregion_with_back(sub_id, back);
                }
            }
        }
        retired
    }

    /// Bridges a new whole graph (just swapped in while `open` was open) with where its notes
    /// were: the old whole graph's positions by key, the region's own notes from `before`. A
    /// note new to the vault starts at its region's core until the physics places it.
    fn bridge_whole(&mut self, open: &RegionView, before: &HashMap<String, Vec2>) {
        let old_keys = &open.whole.input.keys;
        if open.whole_positions.len() != old_keys.len() {
            return;
        }
        let mut fresh: Vec<Option<Vec2>> = vec![None; self.input.keys.len()];
        let own_slice = match &open.parent_state {
            Some(parent) => &parent.nodes[..parent.own],
            None => &open.nodes[..open.own],
        };
        let own_keys = own_slice.iter().filter_map(|&node| old_keys.get(node));
        for (key, &at) in old_keys.iter().zip(&open.whole_positions) {
            if let Some(&node) = self.by_path.get(key) {
                fresh[node] = Some(at);
            }
        }
        for key in own_keys {
            if let (Some(&node), Some(&at)) = (self.by_path.get(key), before.get(key)) {
                fresh[node] = Some(at);
            }
        }
        let map = self.input.map.clone();
        self.bridge = fresh
            .into_iter()
            .enumerate()
            .map(|(node, at)| {
                at.unwrap_or_else(|| {
                    let region = self.input.regions.get(node).copied().unwrap_or(OCEAN);
                    map.as_ref()
                        .and_then(|map| map.regions.get(region as usize))
                        .map_or([0.0, 0.0], |region| region.core)
                })
            })
            .collect();
    }

    /// The open region, if any.
    pub fn region(&self) -> Option<&RegionView> {
        self.region.as_ref()
    }

    /// Whether the view is currently showing a large region's nested sub-region map
    /// (`Region { id, sub: None }` with `sub_map: Some(_)`).
    pub fn is_subregion_map(&self) -> bool {
        self.region
            .as_ref()
            .is_some_and(|open| open.sub.is_none() && open.sub_map.is_some())
    }

    /// The prepared [`MapLevel`] for the open large region's nested sub-region map, if active.
    pub fn sub_level(&self) -> Option<&Rc<MapLevel>> {
        let open = self.region.as_ref()?;
        open.sub.is_none().then_some(open.sub_level.as_ref())?
    }

    /// The sub-region with notes under `world` when viewing a large region's nested map.
    pub fn subregion_at(&self, world: Vec2) -> Option<u8> {
        self.sub_level()?.region_at(world)
    }

    /// A click at `at` (pixels from the graph's top left): at the Map level, on a land with
    /// notes, it opens that region; inside a large region's sub-region map, clicking a sub-region
    /// drills into it. Returns whether it did.
    pub fn click_map(&mut self, at: Vec2) -> bool {
        if self.is_subregion_map() {
            return self
                .subregion_at(self.to_world(at))
                .is_some_and(|sub_id| self.enter_subregion(sub_id));
        }
        self.level() == Level::Map
            && self
                .region_at(self.to_world(at))
                .is_some_and(|id| self.open_region(id))
    }

    /// Opens region `id` of the map: the camera glides to it and the physics runs on its notes
    /// alone, their links to other regions ending at ghosts held off its coast. From another
    /// open region it switches. Returns whether it opened (a land with notes).
    pub fn open_region(&mut self, id: u8) -> bool {
        if let Some(open) = &self.region
            && open.id == id
        {
            return if open.sub.is_some() {
                self.leave_region()
            } else {
                false
            };
        }
        let back = match &self.region {
            Some(open) => open.back,
            None => (self.camera.center, self.camera.resting_zoom()),
        };
        self.close_all_regions();
        self.hover = None;
        self.hover_region = None;
        self.drag = Drag::None;
        if self.enter(id, back, &HashMap::new()) {
            self.camera.fit();
            true
        } else {
            self.camera.glide_to(back.0, back.1);
            false
        }
    }

    /// Drills into sub-region `sub_id` of an open large region: narrows the active view/sim
    /// subset to that sub-region's nodes + 1-hop ghosts pinned on the sub-region contour, and
    /// glides the camera to the sub-region's bounding box.
    pub fn enter_subregion(&mut self, sub_id: u8) -> bool {
        let back = (self.camera.center, self.camera.resting_zoom());
        if !self.enter_subregion_with_back(sub_id, back) {
            return false;
        }
        if let Some(bbox) = self
            .region
            .as_ref()
            .and_then(|open| open.sub_map.as_ref())
            .and_then(|map| map.regions.get(sub_id as usize))
            .map(|region| region.bbox)
            && let Some((center, zoom)) =
                self.camera
                    .fit_for(&[bbox.0, bbox.1], FIT_MARGIN, self.lens)
        {
            self.camera.glide_to(center, zoom);
        } else {
            self.camera.fit();
        }
        true
    }

    fn enter_subregion_with_back(&mut self, sub_id: u8, back: (Vec2, f32)) -> bool {
        let (sub_map, sub_assignments, parent_nodes, parent_own) = {
            let Some(open) = &self.region else {
                return false;
            };
            if open.sub.is_some() {
                return false;
            }
            let Some(sub_map) = open.sub_map.clone() else {
                return false;
            };
            if (sub_id as usize) >= sub_map.regions.len() {
                return false;
            }
            (
                sub_map,
                open.sub_assignments.clone(),
                open.nodes.clone(),
                open.own,
            )
        };
        let local_regions: Vec<u8> = (0..parent_nodes.len())
            .map(|i| {
                if i < parent_own {
                    sub_assignments.get(i).copied().unwrap_or(OCEAN)
                } else {
                    OCEAN
                }
            })
            .collect();
        let (local_nodes, sub_own) =
            region_members(&local_regions, &self.neighbours, &self.entry, sub_id);
        if sub_own == 0 {
            return false;
        }
        let parent_positions = self.positions().to_vec();
        let spots: Vec<Vec2> = local_nodes[sub_own..]
            .iter()
            .map(|&local_ghost| {
                let toward = parent_positions
                    .get(local_ghost)
                    .copied()
                    .unwrap_or_else(|| {
                        let home = local_regions.get(local_ghost).copied().unwrap_or(OCEAN);
                        sub_map
                            .regions
                            .get(home as usize)
                            .map_or([0.0, 0.0], |region| region.core)
                    });
                ghost_spot(&sub_map, sub_id, toward)
            })
            .collect();
        let own_ranks: Vec<u32> = local_nodes[..sub_own]
            .iter()
            .map(|&local_idx| self.importance.rank_of(local_idx))
            .collect();
        let own_sub_ids = vec![sub_id; sub_own];
        let own_slots = assigned_slots(&own_sub_ids, sub_map.regions.len(), &own_ranks);
        let bridge: Vec<Vec2> = local_nodes[..sub_own]
            .iter()
            .enumerate()
            .map(|(slot_i, &local_idx)| {
                parent_positions
                    .get(local_idx)
                    .copied()
                    .filter(|&p| sub_map.inside(sub_id, p))
                    .unwrap_or_else(|| {
                        sub_map.spawn(
                            sub_id,
                            key_hash(&self.input.keys[local_idx]),
                            own_slots[slot_i],
                        )
                    })
            })
            .chain(spots.iter().copied())
            .collect();

        let parent_visible_mask = self.visible_mask.clone();
        let sub_visible_mask: Vec<bool> = local_nodes
            .iter()
            .map(|&local_idx| parent_visible_mask.get(local_idx).copied().unwrap_or(true))
            .collect();

        let mut graph = self.region_graph(&local_nodes, sub_own, &spots);
        let mut input = (*graph.input).clone();
        input.map = Some(sub_map.clone());
        input.regions = (0..local_nodes.len())
            .map(|i| if i < sub_own { sub_id } else { OCEAN })
            .collect();
        input.spawn_rank = (0..local_nodes.len())
            .map(|i| own_slots.get(i).copied().unwrap_or(0.5))
            .collect();
        graph.input = Arc::new(input);

        let sub_whole_nodes: Vec<usize> = local_nodes
            .iter()
            .map(|&local_idx| parent_nodes[local_idx])
            .collect();
        let parent_graph = self.swap_graph(graph);
        self.visible_mask = sub_visible_mask;
        self.bridge = bridge;
        self.hover = None;
        self.hover_region = None;
        self.drag = Drag::None;
        if let Some(open) = &mut self.region {
            let old_nodes = std::mem::replace(&mut open.nodes, sub_whole_nodes);
            let old_own = std::mem::replace(&mut open.own, sub_own);
            open.sub = Some(sub_id);
            open.parent_state = Some(ParentRegionState {
                graph: parent_graph,
                positions: parent_positions,
                nodes: old_nodes,
                own: old_own,
                visible_mask: parent_visible_mask,
                sub_local_nodes: local_nodes,
                back,
            });
        }
        true
    }

    /// Steps back one level: from an open sub-region (`Region { id, sub: Some(_) }`) back to its
    /// parent region (`Region { id, sub: None }`); from a parent region (`sub: None`) back to
    /// `Level::Map`. Returns whether a step back occurred.
    pub fn leave_region(&mut self) -> bool {
        if let Some(back) = self.close_subregion() {
            self.hover = None;
            self.hover_region = None;
            self.drag = Drag::None;
            self.camera.glide_to(back.0, back.1);
            return true;
        }
        let Some(back) = self.close_region() else {
            return false;
        };
        self.hover = None;
        self.hover_region = None;
        self.drag = Drag::None;
        self.camera.glide_to(back.0, back.1);
        true
    }

    /// Leaves directly back to `Level::Map`, closing any open sub-region and its parent region.
    /// Returns whether a region was open.
    pub fn leave_to_map(&mut self) -> bool {
        let Some(back) = self.close_all_regions() else {
            return false;
        };
        self.hover = None;
        self.hover_region = None;
        self.drag = Drag::None;
        self.camera.glide_to(back.0, back.1);
        true
    }

    /// Closes an open sub-region back into its parent region, preserving the sub-region's own
    /// updated positions. Returns the parent camera view to glide back to, if a sub-region was open.
    fn close_subregion(&mut self) -> Option<(Vec2, f32)> {
        let has_sub = self
            .region
            .as_ref()
            .is_some_and(|open| open.parent_state.is_some());
        if !has_sub {
            return None;
        }
        let shown = self.positions().to_vec();
        let (parent, sub_own) = {
            let open = self.region.as_mut()?;
            let sub_own = open.own;
            let parent = open.parent_state.take()?;
            open.sub = None;
            open.nodes = parent.nodes.clone();
            open.own = parent.own;
            (parent, sub_own)
        };
        let mut bridge = parent.positions;
        if bridge.len() == parent.graph.input.keys.len()
            && shown.len() == parent.sub_local_nodes.len()
        {
            for (sub_idx, &local_idx) in parent.sub_local_nodes[..sub_own].iter().enumerate() {
                if local_idx < bridge.len() {
                    bridge[local_idx] = shown[sub_idx];
                }
            }
        } else {
            bridge.clear();
        }
        drop(self.swap_graph(parent.graph));
        self.visible_mask = parent.visible_mask;
        self.bridge = bridge;
        Some(parent.back)
    }

    /// Closes any open sub-region and then the parent region, returning the vault map camera view.
    fn close_all_regions(&mut self) -> Option<(Vec2, f32)> {
        let _ = self.close_subregion();
        self.close_region()
    }

    /// Swaps the whole graph back in, bridged with the positions it had plus the region's notes
    /// where they are now. Returns the view to go back to, if a region was open.
    fn close_region(&mut self) -> Option<(Vec2, f32)> {
        let open = self.region.take()?;
        let shown = self.positions();
        let mut bridge = open.whole_positions;
        if bridge.len() == open.whole.input.keys.len() && shown.len() == open.nodes.len() {
            for (index, &node) in open.nodes[..open.own].iter().enumerate() {
                bridge[node] = shown[index];
            }
        } else {
            bridge.clear();
        }
        drop(self.swap_graph(open.whole));
        self.visible_mask = open.whole_visible_mask;
        self.bridge = bridge;
        Some(open.back)
    }

    /// Swaps the whole graph (in `self`) for region `id`'s. Nodes take their position from
    /// `before` by key if there, else from the whole graph; ghosts are held off the coast
    /// facing their note. False, changing nothing, when the region has no notes.
    fn enter(&mut self, id: u8, back: (Vec2, f32), before: &HashMap<String, Vec2>) -> bool {
        let Some(map) = self.input.map.clone() else {
            return false;
        };
        let Some((name, label)) = map
            .regions
            .get(id as usize)
            .map(|region| (region.name.clone(), region.label.clone()))
        else {
            return false;
        };
        let (nodes, own) = region_members(&self.input.regions, &self.neighbours, &self.entry, id);
        if own == 0 {
            return false;
        }
        let whole_positions = self.positions().to_vec();
        let at = |node: usize| {
            before
                .get(&self.input.keys[node])
                .or_else(|| whole_positions.get(node))
                .copied()
        };
        let spots: Vec<Vec2> = nodes[own..]
            .iter()
            .map(|&node| {
                if let Some(&spot) = before.get(&self.input.keys[node]) {
                    return spot;
                }
                let toward = whole_positions.get(node).copied().unwrap_or_else(|| {
                    let home = self.input.regions.get(node).copied().unwrap_or(OCEAN);
                    map.regions
                        .get(home as usize)
                        .map_or([0.0, 0.0], |region| region.core)
                });
                ghost_spot(&map, id, toward)
            })
            .collect();
        let mut bridge: Option<Vec<Vec2>> = nodes[..own]
            .iter()
            .map(|&node| at(node))
            .chain(spots.iter().copied().map(Some))
            .collect();
        let whole_visible_mask = self.visible_mask.clone();
        let region_visible_mask: Vec<bool> = nodes
            .iter()
            .map(|&node| whole_visible_mask.get(node).copied().unwrap_or(true))
            .collect();
        let mut graph = self.region_graph(&nodes, own, &spots);

        // Large regions (`own > SUBREGION_MIN`) subdivide into nested sub-regions via
        // deterministic label propagation + clipped `BiomeMap`.
        let (sub_map, sub_level, sub_assignments) = if own > SUBREGION_MIN {
            let intra: Vec<(usize, usize)> = graph
                .edges
                .iter()
                .copied()
                .filter(|&(a, b)| a < own && b < own)
                .collect();
            let labels = label_propagate(own, &intra, 10);
            let scores: Vec<f32> = (0..own).map(|i| graph.importance.score_of(i)).collect();
            let stems: Vec<&str> = (0..own).map(|i| graph.info[i].stem.as_ref()).collect();
            let plan = assign_subregions(&labels, &scores, Some(&stems));
            let sub_seed = map.key ^ u64::from(id);
            let sub_map = Arc::new(subdivide(&map, id, &plan.names, &plan.weights, sub_seed));
            let own_ranks: Vec<u32> = (0..own).map(|i| graph.importance.rank_of(i)).collect();
            let sub_slots = assigned_slots(&plan.subregions, sub_map.regions.len(), &own_ranks);

            let mut input = (*graph.input).clone();
            input.map = Some(sub_map.clone());
            input.regions = (0..nodes.len())
                .map(|i| plan.subregions.get(i).copied().unwrap_or(OCEAN))
                .collect();
            input.spawn_rank = (0..nodes.len())
                .map(|i| sub_slots.get(i).copied().unwrap_or(0.5))
                .collect();
            graph.input = Arc::new(input);

            if let Some(pos) = &mut bridge {
                for (i, slot) in pos.iter_mut().take(own).enumerate() {
                    let sub_id = plan.subregions[i];
                    if !sub_map.inside(sub_id, *slot) {
                        *slot = sub_map.spawn(sub_id, key_hash(&graph.input.keys[i]), sub_slots[i]);
                    }
                }
            }
            let level = build_sub_level(
                &sub_map,
                &plan.subregions,
                &graph.info[..own],
                &graph.importance,
                &graph.input.keys[..own],
                &region_visible_mask,
                self.build,
                self.filter_rev,
            );
            (Some(sub_map), Some(Rc::new(level)), plan.subregions)
        } else {
            (None, None, Vec::new())
        };

        let whole = self.swap_graph(graph);
        self.visible_mask = region_visible_mask;
        self.bridge = bridge.unwrap_or_default();
        self.region = Some(RegionView {
            id,
            name,
            label,
            sub: None,
            sub_map,
            sub_level,
            sub_assignments,
            nodes,
            own,
            whole,
            whole_positions,
            whole_visible_mask,
            back,
            parent_state: None,
        });
        true
    }

    /// The graph of `nodes` (nodes of the whole graph in `self`): the first `own` free, the
    /// rest ghosts held at `spots`. Each note keeps its vault-wide importance, so sizes and the
    /// label order do not change on the way in. Only links touching one of the region's own
    /// notes are kept.
    fn region_graph(&self, nodes: &[usize], own: usize, spots: &[Vec2]) -> PreparedGraph {
        let n = nodes.len();
        let mut local = vec![u32::MAX; self.info.len()];
        for (index, &node) in nodes.iter().enumerate() {
            local[node] = index as u32;
        }
        let edges: Vec<(usize, usize)> = self
            .edges
            .iter()
            .filter_map(|&(from, to)| {
                let (a, b) = (*local.get(from)? as usize, *local.get(to)? as usize);
                (a < n && b < n && (a < own || b < own)).then_some((a, b))
            })
            .collect();
        let (degree, neighbours, incident) = link_lists(n, &edges);
        let pick = |list: &[bool]| -> Vec<bool> {
            nodes
                .iter()
                .map(|&node| list.get(node).copied().unwrap_or(false))
                .collect()
        };
        let info: Vec<NodeInfo> = nodes.iter().map(|&node| self.info[node].clone()).collect();
        let present: HashSet<&str> = info.iter().map(|note| note.folder.as_ref()).collect();
        let folders = self
            .folders
            .iter()
            .filter(|folder| present.contains(folder.as_str()))
            .cloned()
            .collect();
        let keys: Vec<String> = nodes
            .iter()
            .map(|&node| self.input.keys[node].clone())
            .collect();
        let entry = pick(&self.entry);
        let input = Arc::new(GraphInput {
            keys: keys.clone(),
            edges: edges.clone(),
            center: entry.clone(),
            map: self.input.map.clone(),
            regions: nodes
                .iter()
                .map(|&node| self.input.regions.get(node).copied().unwrap_or(OCEAN))
                .collect(),
            spawn_rank: nodes
                .iter()
                .map(|&node| self.input.spawn_rank.get(node).copied().unwrap_or(0.5))
                .collect(),
            fixed: (0..n)
                .map(|index| index.checked_sub(own).map(|ghost| spots[ghost]))
                .collect(),
            part: true,
        });
        PreparedGraph {
            indices: Vec::new(),
            entry,
            edges,
            degree,
            importance: Arc::new(Importance {
                score: nodes
                    .iter()
                    .map(|&node| self.importance.score_of(node))
                    .collect(),
                rank: nodes
                    .iter()
                    .map(|&node| self.importance.rank_of(node))
                    .collect(),
            }),
            neighbours,
            // Ghosts count in no folder's halo or name: those belong to the region's notes.
            groups: nodes
                .iter()
                .enumerate()
                .map(|(index, &node)| {
                    if index < own {
                        self.groups[node]
                    } else {
                        NO_GROUP
                    }
                })
                .collect(),
            recent: pick(&self.recent),
            info,
            folders,
            lands: self.lands.clone(),
            incident,
            by_path: keys
                .into_iter()
                .enumerate()
                .map(|(i, key)| (key, i))
                .collect(),
            input,
        }
    }

    /// The node of the whole graph that node `node` of the shown graph is.
    pub fn whole_node(&self, node: usize) -> Option<usize> {
        match &self.region {
            Some(open) => open.nodes.get(node).copied(),
            None => (node < self.info.len()).then_some(node),
        }
    }

    /// Whether node `node` is a ghost of the open region: drawn dim, never hit or dragged.
    pub fn is_ghost(&self, node: usize) -> bool {
        self.region
            .as_ref()
            .is_some_and(|open| node >= open.own && node < open.nodes.len())
    }

    /// How many notes the whole graph has, also while a region is open.
    pub fn whole_len(&self) -> usize {
        self.whole_info().len()
    }

    /// The whole graph's per-note facts, also while a region is open (the sidebar card and the
    /// Map level draw the whole vault).
    pub fn whole_info(&self) -> &[NodeInfo] {
        self.region
            .as_ref()
            .map_or(&self.info, |open| &open.whole.info)
    }

    /// Whether node `node` is visible under the current filter (an empty mask means all visible).
    pub fn is_visible(&self, node: usize) -> bool {
        self.visible_mask.get(node).copied().unwrap_or(true)
    }

    /// The whole graph's visibility mask, also while a region is open.
    pub fn whole_visible_mask(&self) -> &[bool] {
        self.region
            .as_ref()
            .map_or(&self.visible_mask, |open| &open.whole_visible_mask)
    }

    /// Whether whole-graph node `node` is visible under the current filter.
    #[cfg(test)]
    pub fn is_whole_visible(&self, node: usize) -> bool {
        self.whole_visible_mask().get(node).copied().unwrap_or(true)
    }

    /// Bumped whenever the visibility mask changes, so `MapLevel` rebuilds without resetting physics.
    pub fn filter_rev(&self) -> u64 {
        self.filter_rev
    }

    /// Replaces the whole graph's visibility mask without touching physics positions or importance.
    pub fn set_visible_mask(&mut self, whole_mask: Vec<bool>) {
        let next_rev = self.filter_rev.wrapping_add(1);
        if let Some(open) = &mut self.region {
            self.visible_mask = open
                .nodes
                .iter()
                .map(|&node| whole_mask.get(node).copied().unwrap_or(true))
                .collect();
            if let Some(parent) = &mut open.parent_state {
                parent.visible_mask = parent
                    .nodes
                    .iter()
                    .map(|&node| whole_mask.get(node).copied().unwrap_or(true))
                    .collect();
                if let Some(sub_map) = &open.sub_map {
                    let level = build_sub_level(
                        sub_map,
                        &open.sub_assignments,
                        &parent.graph.info[..parent.own],
                        &parent.graph.importance,
                        &parent.graph.input.keys[..parent.own],
                        &parent.visible_mask,
                        self.build,
                        next_rev,
                    );
                    open.sub_level = Some(Rc::new(level));
                }
            } else if let Some(sub_map) = &open.sub_map {
                let level = build_sub_level(
                    sub_map,
                    &open.sub_assignments,
                    &self.info[..open.own],
                    &self.importance,
                    &self.input.keys[..open.own],
                    &self.visible_mask,
                    self.build,
                    next_rev,
                );
                open.sub_level = Some(Rc::new(level));
            }
            open.whole_visible_mask = whole_mask;
        } else {
            self.visible_mask = whole_mask;
        }
        if self.hover.is_some_and(|hover| !self.is_visible(hover)) {
            self.hover = None;
        }
        if matches!(self.drag, Drag::Node { node, .. } if !self.is_visible(node)) {
            self.drag = Drag::None;
        }
        self.filter_rev = next_rev;
        self.space_stamp = None;
        self.space.clusters.borrow_mut().clear();
    }

    /// The whole graph's importance, also while a region is open.
    pub fn whole_importance(&self) -> &Importance {
        self.region
            .as_ref()
            .map_or(&self.importance, |open| &open.whole.importance)
    }

    /// Swaps a prepared graph in and hands the runner its input. The rest of the bookkeeping
    /// (build count, card, open region, bridge) is the caller's.
    fn swap_graph(&mut self, mut prepared: PreparedGraph) -> PreparedGraph {
        use std::mem::swap;
        swap(&mut self.entry, &mut prepared.entry);
        swap(&mut self.edges, &mut prepared.edges);
        swap(&mut self.degree, &mut prepared.degree);
        swap(&mut self.importance, &mut prepared.importance);
        swap(&mut self.neighbours, &mut prepared.neighbours);
        swap(&mut self.groups, &mut prepared.groups);
        swap(&mut self.recent, &mut prepared.recent);
        swap(&mut self.info, &mut prepared.info);
        swap(&mut self.incident, &mut prepared.incident);
        swap(&mut self.by_path, &mut prepared.by_path);
        swap(&mut self.input, &mut prepared.input);
        // `folders` is a few names; the rest of `PreparedGraph` stays with the tab.
        swap(&mut self.folders, &mut prepared.folders);
        swap(&mut self.lands, &mut prepared.lands);
        self.max_world_radius = WORLD_RADIUS.1;
        self.space_stamp = None;
        self.space_at = None;
        self.bridge.clear();
        let nodes = self.info.len();
        if self.hover.is_some_and(|hover| hover >= nodes) {
            self.hover = None;
        }
        // The old Map level keeps drawing until the view builds the new one (next frame).
        self.hover_region = None;
        if matches!(self.drag, Drag::Node { node, .. } if node >= nodes) {
            self.drag = Drag::None;
        }
        if let Some(runner) = &mut self.runner {
            runner.set_graph(self.input.clone());
        }
        prepared
    }

    /// The sidebar card has no physics state to draw (the physics never ran): a job that
    /// computes its picture once. The graph is ready and nothing has asked yet.
    pub fn preview_job(&mut self) -> Option<PreviewJob> {
        if self.runner.is_some()
            || self.info.is_empty()
            || self.preview.is_some()
            || self.preview_busy
        {
            return None;
        }
        self.preview_busy = true;
        Some(PreviewJob {
            build: self.build,
            input: self.input.clone(),
            importance: self.importance.clone(),
        })
    }

    /// Takes a finished card picture, unless the graph has changed since it was asked for.
    pub fn apply_preview(&mut self, layout: PreviewLayout) -> bool {
        if layout.build != self.build {
            return false;
        }
        self.preview = Some(layout);
        self.preview_busy = false;
        true
    }

    #[cfg(test)]
    pub fn preview(&self) -> Option<&PreviewLayout> {
        self.preview.as_ref()
    }

    /// A runner exists and has not yet published positions for the current graph.
    pub fn positions_pending(&self) -> bool {
        self.runner.is_some() && !self.info.is_empty() && !self.published()
    }

    /// The physics thread has published positions for the current graph.
    fn published(&self) -> bool {
        self.runner
            .as_ref()
            .is_some_and(|runner| runner.generation() == self.frame.generation)
            && self.frame.positions.len() == self.input.keys.len()
    }

    /// The graph is on screen: the physics may run (starting it the first time). Calling it
    /// again while shown does nothing, so a repaint never wakes a settled layout.
    pub fn show(&mut self) {
        match &self.runner {
            Some(runner) => {
                if !self.shown {
                    runner.pause(false);
                }
            }
            None => {
                self.runner = Some(SimRunner::start(
                    self.input.clone(),
                    GRAPH_SEED,
                    Params::for_nodes(self.input.keys.len()),
                ));
                self.rate_sent = None;
                self.apply_rate();
            }
        }
        self.shown = true;
    }

    /// Sets the density the theme asks for.
    pub fn set_density(&mut self, density: Density) {
        if self.density != density {
            self.density = density;
            self.apply_rate();
        }
    }

    /// The level in effect: the chosen one, or what `Auto` stepped to. Never `Auto`.
    pub fn effective_density(&self) -> Density {
        match self.density {
            Density::Auto => self.auto.level(),
            chosen => chosen,
        }
    }

    /// Sets the hardware knobs the budget follows from now on (and, while shown, the physics rate).
    pub fn set_knobs(&mut self, knobs: Knobs) {
        if self.knobs != Some(knobs) {
            self.knobs = Some(knobs);
            self.apply_rate();
        }
    }

    /// The hardware knobs in effect, once the app has set them.
    pub fn knobs(&self) -> Option<&Knobs> {
        self.knobs.as_ref()
    }

    /// The draw and physics limits: from the hardware knobs when set, else from the density.
    pub fn budget(&self) -> Budget {
        match &self.knobs {
            Some(knobs) => Budget::from_knobs(knobs),
            None => budget(self.effective_density()),
        }
    }

    /// Feeds one measured frame (milliseconds) to the `Auto` stepping. A level change applies
    /// its physics rate at once; a chosen level ignores frame times.
    pub fn density_frame(&mut self, frame_ms: f32) {
        if self.density == Density::Auto && self.auto.frame(frame_ms).is_some() {
            self.apply_rate();
        }
    }

    /// Takes the last frame's measured time into `density_frame`.
    pub fn take_frame_time(&mut self) {
        let ms = self.frame_ms.replace(0.0);
        if ms > 0.0 {
            self.density_frame(ms);
        }
    }

    fn apply_rate(&mut self) {
        let budget = self.budget();
        let rate = (budget.sim_ticks_per_second, budget.sim_node_cap);
        if let Some(runner) = &self.runner
            && self.rate_sent != Some(rate)
        {
            runner.set_rate(rate.0, rate.1);
            self.rate_sent = Some(rate);
        }
    }

    /// The graph left the screen (another tab, another view, no notes): the physics stops
    /// stepping and keeps its positions. Calling it again while hidden does nothing.
    pub fn hide(&mut self) {
        if self.shown
            && let Some(runner) = &self.runner
        {
            runner.pause(true);
        }
        self.shown = false;
        self.drag = Drag::None;
        self.hover = None;
        self.hover_region = None;
    }

    /// Counts applied graphs: a new value means a new layout.
    pub fn build_id(&self) -> u64 {
        self.build
    }

    /// Everything a scene is built from that can change between two frames, apart from what
    /// the caller passes (the selection, the theme and the budget). Two equal stamps mean the
    /// same scene, so the view builds it once and keeps it until the stamp changes.
    pub fn scene_stamp(&self) -> SceneStamp {
        SceneStamp {
            base: SceneBaseStamp {
                input: self.input.clone(),
                importance: self.importance.clone(),
                map_level: self.map_level.clone(),
                sub_level: self.sub_level().cloned(),
                frame: (self.frame.generation, self.frame.version),
                published: self.published(),
                bridge: self.bridge.len(),
                build: self.build,
                filter_rev: self.filter_rev,
                region: self.region.as_ref().map(|open| (open.id, open.sub)),
                space_at: self.space_at,
            },
            view: SceneViewStamp {
                hover: self.hover,
                hover_region: self.hover_region,
                drag: self.drag,
                camera: self.camera,
                lens: self.lens,
            },
        }
    }

    /// The level shown: the Region level while a region is open; else the Map below
    /// [`MAP_ZOOM`] (or gliding there) once a Map level is built, else the Region level.
    pub fn level(&self) -> Level {
        if self.region.is_some() {
            return Level::Region;
        }
        if self.map_level.is_some() && self.camera.resting_zoom() < MAP_ZOOM {
            Level::Map
        } else {
            Level::Region
        }
    }

    /// The whole vault's biome map (prepared with the graph, off the UI thread). Always returns
    /// the whole vault's map even while a region or sub-region is open.
    pub fn map(&self) -> Option<&Arc<BiomeMap>> {
        self.region
            .as_ref()
            .map_or(self.input.map.as_ref(), |open| {
                open.whole.input.map.as_ref()
            })
    }

    /// The region with notes under a point of the world, at any level.
    pub fn region_at(&self, world: Vec2) -> Option<u8> {
        self.map_level.as_ref()?.region_at(world)
    }

    /// Updates the hover for the pointer at `at` (pixels from the graph's top left): the
    /// region at the Map level (or nested sub-region inside a large region's sub-map), which has
    /// no note hit-test, else the note. Returns whether it changed.
    pub fn hover_at(&mut self, at: Vec2) -> bool {
        let (node, region) = if self.is_subregion_map() {
            (None, self.subregion_at(self.to_world(at)))
        } else {
            match self.level() {
                Level::Map => (None, self.region_at(self.to_world(at))),
                Level::Region => (self.node_at(at), None),
            }
        };
        let changed = node != self.hover || region != self.hover_region;
        self.hover = node;
        self.hover_region = region;
        changed
    }

    /// How many physics steps the runner has published (read only).
    pub fn steps(&self) -> u64 {
        self.runner
            .as_ref()
            .map_or(0, |runner| runner.published_steps())
    }

    #[cfg(test)]
    pub fn has_runner(&self) -> bool {
        self.runner.is_some()
    }

    /// What the physics was last handed.
    #[cfg(test)]
    pub fn input(&self) -> &GraphInput {
        &self.input
    }

    /// Takes the latest positions and advances the camera. Returns whether another frame is
    /// wanted (the physics is awake, the camera is moving or the size changed).
    pub fn advance(&mut self, now: Instant) -> bool {
        let awake = self.poll();
        let viewport = self.viewport.get();
        let resized = viewport.size != self.seen_viewport.size;
        if resized {
            self.seen_viewport = viewport;
            self.camera.viewport = [viewport.size[0].max(1.0), viewport.size[1].max(1.0)];
            if let Some(runner) = &self.runner {
                runner.wake();
            }
        }
        let dt = self
            .last_tick
            .map_or(0.0, |last| now.duration_since(last).as_secs_f32());
        // Fits the notes the filter shows: hidden ones must not push them off or shrink them.
        // With nothing shown, the whole graph. A new room fits its whole map too.
        let fit = self
            .camera
            .follow
            .then(|| {
                let shown = (self.positions().iter().enumerate())
                    .filter(|&(node, _)| self.is_visible(node))
                    .map(|(_, at)| at);
                let lens = self.lens;
                // The corners of the whole map, empty continents included.
                let land: Vec<Vec2> = (self.map())
                    .filter(|_| self.region.is_none() && self.len() <= NEW_ROOM_NOTES)
                    .and_then(|map| map.bounds())
                    .map_or_else(Vec::new, |(lo, hi)| vec![lo, hi]);
                (self.camera.fit_for(shown.chain(&land), FIT_MARGIN, lens))
                    .or_else(|| self.camera.fit_for(self.positions(), FIT_MARGIN, lens))
            })
            .flatten();
        let moving = self.camera.tick(dt, fit);
        let wanted = awake || moving || resized;
        self.last_tick = wanted.then_some(now);
        wanted
    }

    /// Takes the latest physics positions without touching the camera (the sidebar preview fits
    /// its own box). Returns whether the physics is still moving.
    pub fn poll(&mut self) -> bool {
        let awake = self
            .runner
            .as_ref()
            .is_some_and(|runner| runner.latest(&mut self.frame));
        if !self.bridge.is_empty() && self.published() {
            self.bridge = Vec::new();
            self.space_stamp = None;
        }
        let stamp = (self.frame.generation, self.frame.version);
        if self.space_stamp != Some(stamp) {
            let len = self.positions().len();
            let interval = self.budget().space_interval();
            if space_due(
                len,
                self.space_len,
                awake,
                self.space_at,
                Instant::now(),
                interval,
            ) {
                self.space_stamp = Some(stamp);
                self.space_len = len;
                self.space_at = Some(Instant::now());
                self.space = Space::build(
                    self.positions(),
                    &self.groups,
                    self.lands.group_count(),
                    &self.visible_mask,
                );
            }
        }
        awake
    }

    /// The clusters with cells `2^level` world units wide for the current positions, built on
    /// first use and kept until the positions change.
    pub fn clusters(&self, level: i32) -> Rc<Clusters> {
        let mut cache = self.space.clusters.borrow_mut();
        if let Some((_, clusters)) = cache.iter().find(|(at, _)| *at == level) {
            return clusters.clone();
        }
        let built = Rc::new(Clusters::build(
            self.positions(),
            &self.importance,
            &self.edges,
            &self.visible_mask,
            2f32.powi(level),
        ));
        // A zoom moves through levels one by one; a few are enough.
        if cache.len() >= 4 {
            cache.remove(0);
        }
        cache.push((level, built.clone()));
        built
    }

    /// How many notes the graph has.
    pub fn len(&self) -> usize {
        self.info.len()
    }

    /// The node of the note at `path`.
    pub fn index_of(&self, path: &str) -> Option<usize> {
        self.by_path.get(path).copied()
    }

    /// The positions for the current notes: the physics thread's, else the bridge across a
    /// region change (see [`GraphState::open_region`]), else empty until the physics catches up.
    pub fn positions(&self) -> &[Vec2] {
        if self.published() {
            &self.frame.positions
        } else if self.bridge.len() == self.input.keys.len() {
            &self.bridge
        } else {
            &[]
        }
    }

    /// Rebuilds `space` for the current positions, as `poll` does when they change (and drops
    /// the cluster levels with it). For the benches, which time `Space::build` and
    /// `Clusters::build` (through [`GraphState::clusters`]).
    #[cfg(test)]
    pub fn rebuild_space(&mut self) {
        self.space = Space::build(
            self.positions(),
            &self.groups,
            self.lands.group_count(),
            &self.visible_mask,
        );
    }

    pub fn awake(&self) -> bool {
        self.runner.as_ref().is_some_and(SimRunner::awake)
    }

    pub fn pin(&self, node: usize, at: Vec2) {
        if let Some(runner) = &self.runner {
            runner.pin(node, at);
        }
    }

    pub fn release(&self) {
        if let Some(runner) = &self.runner {
            runner.release();
        }
    }

    /// Runs the layout again from its seed and fits it.
    pub fn reset(&mut self) {
        if let Some(runner) = &self.runner {
            runner.reset();
        }
        self.camera.fit();
    }

    /// Screen radius of note `index` at the current zoom, enlarged by the lens where it sits.
    pub fn radius(&self, index: usize) -> f32 {
        let scale = self.positions().get(index).map_or(1.0, |world| {
            self.lens
                .scale(self.camera.viewport, self.camera.to_screen(*world))
        });
        screen_radius(
            world_radius(self.importance.score_of(index)),
            self.camera.zoom * scale,
        )
    }

    /// The largest screen radius any node can have at the current zoom.
    pub fn max_radius(&self) -> f32 {
        screen_radius(
            self.max_world_radius.max(WORLD_RADIUS.1),
            self.camera.zoom * self.lens.most_scale(),
        )
    }

    /// A screen point (through the lens) as a point of the world.
    pub fn to_world(&self, at: Vec2) -> Vec2 {
        self.camera
            .to_world(self.lens.inverse(self.camera.viewport, at))
    }

    /// A point of the world on screen, through the lens.
    pub fn to_screen(&self, world: Vec2) -> Vec2 {
        self.lens
            .forward(self.camera.viewport, self.camera.to_screen(world))
    }

    /// The note under a point of the graph (pixels from its top left), if any. Never one at the
    /// Map level or inside a large region's sub-region map (a click there drills in) and never a
    /// ghost.
    pub fn node_at(&self, at: Vec2) -> Option<usize> {
        if self.level() == Level::Map || self.is_subregion_map() {
            return None;
        }
        let slack = 4.0;
        let positions = self.positions();
        let mut best: Option<(usize, f32)> = None;
        let mut check = |index: usize| {
            let Some(world) = positions.get(index) else {
                return;
            };
            if self.is_ghost(index) || !self.is_visible(index) {
                return;
            }
            let screen = self.to_screen(*world);
            let radius = self.radius(index) + slack;
            let d2 = (screen[0] - at[0]).powi(2) + (screen[1] - at[1]).powi(2);
            // Ties go to the lower index, as a scan in order would give.
            if d2 <= radius * radius
                && best.is_none_or(|(i, best)| d2 < best || (d2 == best && index < i))
            {
                best = Some((index, d2));
            }
        };
        // No node is wider than the largest radius, so only cells that close can hold it. A
        // distance on screen is at most `1 / least_stretch` times longer in the world's pixels.
        let zoom = self.camera.zoom.max(1e-3);
        let reach = (self.max_radius() + slack) / (zoom * self.lens.least_stretch());
        let world = self.to_world(at);
        let lo = [world[0] - reach, world[1] - reach];
        let hi = [world[0] + reach, world[1] + reach];
        if self.space.near(lo, hi, &mut check).is_none() {
            (0..positions.len()).for_each(check);
        }
        best.map(|(index, _)| index)
    }

    /// Whether `note` is the hovered node or linked to it.
    pub fn lit(&self, note: usize) -> bool {
        self.is_visible(note)
            && self.hover.is_some_and(|hover| {
                hover == note
                    || self
                        .neighbours
                        .get(hover)
                        .is_some_and(|list| list.binary_search(&note).is_ok())
            })
    }
}

/// The longest a big graph's position index may lag the physics while it moves at the default
/// rate: the index is a sort of every node, so it is rebuilt ten times a second at most, not
/// every frame. The hardware knobs change it (`Budget::space_hz`).
#[cfg(test)]
pub const SPACE_INTERVAL: Duration = Duration::from_millis(100);

/// Whether the position index should be rebuilt now. Small graphs always (it is cheap and the
/// folder labels follow the nodes); big ones while moving at most every `interval`, and
/// at once when they stop or when the number of nodes changed (the old index would point past
/// the end).
fn space_due(
    len: usize,
    built_for: usize,
    awake: bool,
    built_at: Option<Instant>,
    now: Instant,
    interval: Duration,
) -> bool {
    len < GRID_MIN
        || !awake
        || len != built_for
        || built_at.is_none_or(|at| now.saturating_duration_since(at) >= interval)
}

/// Screen pixels kept free around a fitted graph.
pub const FIT_MARGIN: f32 = 36.0;

/// Up to this many notes, fewer than one per known folder, a room is new: the graph frames its
/// whole map, not only its notes.
const NEW_ROOM_NOTES: usize = FOLDERS.len();

/// A radius on screen: the world radius scaled by zoom, within limits.
pub fn screen_radius(world: f32, zoom: f32) -> f32 {
    (world * zoom).clamp(1.6, 30.0)
}

pub(super) fn folder_group(path: &str) -> usize {
    let top = path.split('/').next().unwrap_or_default();
    FOLDERS
        .iter()
        .position(|folder| *folder == top)
        .unwrap_or(FOLDERS.len())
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

/// The note written or checked last (its newest `created` or `checked` stamp), if any carries one.
pub fn newest_note(notes: &[MemoryNote]) -> Option<&MemoryNote> {
    notes
        .iter()
        .filter(|note| !is_wiki(&note.path))
        .filter_map(|note| {
            let stamp = [note.note.created(), note.note.checked()]
                .into_iter()
                .flatten()
                .max()?;
            Some((stamp, note))
        })
        .max_by(|a, b| a.0.cmp(b.0).then_with(|| b.1.path.cmp(&a.1.path)))
        .map(|(_, note)| note)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NavTarget {
    Note(String),
    Bulletin,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutcomeTone {
    Good,
    Warn,
    Bad,
    Neutral,
}

/// Colour category for a job or session outcome.
pub fn outcome_tone(outcome: &str) -> OutcomeTone {
    let lower = outcome.trim().to_ascii_lowercase();
    if lower.is_empty() || lower == "leader" {
        return OutcomeTone::Neutral;
    }
    if matches!(lower.as_str(), "merged" | "done" | "ok" | "passed") {
        OutcomeTone::Good
    } else if matches!(lower.as_str(), "failed" | "error" | "killed") || lower.starts_with("failed")
    {
        OutcomeTone::Bad
    } else if matches!(
        lower.as_str(),
        "blocked" | "timeout" | "quota" | "quota stop" | "cancelled" | "canceled" | "stopped"
    ) || lower.starts_with("blocked")
        || lower.contains("quota")
        || lower.contains("timeout")
    {
        OutcomeTone::Warn
    } else {
        OutcomeTone::Neutral
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BulletinFilter {
    pub agent: Option<String>,
    pub outcome: Option<String>,
    pub about: String,
}

impl BulletinFilter {
    pub fn is_active(&self) -> bool {
        self.agent.is_some() || self.outcome.is_some() || !self.about.trim().is_empty()
    }

    pub fn clear(&mut self) {
        self.agent = None;
        self.outcome = None;
        self.about.clear();
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BulletinEntry {
    pub index: usize,
    pub path: String,
    pub date: String,
    pub sort_key: String,
    pub agent: String,
    pub outcome: String,
    pub summary: String,
    pub is_leader: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Editor {
    pub path: String,
    pub text: String,
    pub is_new: bool,
}

/// The header's "Rebuild day and agent pages" button: `Vault::rebuild` run off the UI thread,
/// and the one line it leaves behind. Pure, so a test drives it without a window.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PageRebuild {
    #[default]
    Idle,
    Running,
    Done {
        days: usize,
        agents: usize,
        committed: bool,
    },
    Failed(String),
}

impl PageRebuild {
    /// Marks a click. `false` while a rebuild runs: the second click is ignored.
    pub fn start(&mut self) -> bool {
        if self.is_running() {
            return false;
        }
        *self = Self::Running;
        true
    }

    pub fn finish(&mut self, result: Result<roomia_core::vault::RebuildReport, String>) {
        *self = match result {
            Ok(report) => Self::Done {
                days: report.days,
                agents: report.agents,
                committed: report.committed,
            },
            Err(error) => Self::Failed(error),
        };
    }

    /// Forgets the last result (on a change of room); a running rebuild stays running.
    pub fn clear(&mut self) {
        if !self.is_running() {
            *self = Self::Idle;
        }
    }

    pub fn is_running(&self) -> bool {
        matches!(self, Self::Running)
    }

    pub fn label(&self) -> &'static str {
        if self.is_running() {
            words::rebuilding()
        } else {
            words::rebuild_pages()
        }
    }

    /// The result text and whether it is an error.
    pub fn message(&self) -> Option<(String, bool)> {
        match self {
            Self::Idle | Self::Running => None,
            Self::Done {
                committed: false, ..
            } => Some((words::nothing_changed().to_owned(), false)),
            Self::Done { days, agents, .. } => Some((words::rebuilt_pages(*days, *agents), false)),
            Self::Failed(error) => {
                Some((error.split_whitespace().collect::<Vec<_>>().join(" "), true))
            }
        }
    }
}

#[cfg(test)]
mod page_rebuild_tests {
    use super::PageRebuild;
    use roomia_core::vault::RebuildReport;

    fn report(days: usize, agents: usize, committed: bool) -> RebuildReport {
        RebuildReport {
            days,
            agents,
            committed,
        }
    }

    #[test]
    fn idle_shows_the_label_and_no_line() {
        let state = PageRebuild::default();
        assert_eq!(state, PageRebuild::Idle);
        assert!(!state.is_running());
        assert_eq!(state.label(), "Rebuild day and agent pages");
        assert_eq!(state.message(), None);
    }

    #[test]
    fn running_disables_and_relabels() {
        let mut state = PageRebuild::default();
        assert!(state.start());
        assert!(state.is_running());
        assert_eq!(state.label(), "Rebuilding...");
        assert_eq!(state.message(), None);
    }

    #[test]
    fn done_with_counts() {
        let mut state = PageRebuild::default();
        state.start();
        state.finish(Ok(report(3, 2, true)));
        assert!(!state.is_running());
        assert_eq!(state.label(), "Rebuild day and agent pages");
        assert_eq!(
            state.message(),
            Some(("Rebuilt 3 day pages and 2 agent pages".to_owned(), false))
        );
    }

    #[test]
    fn nothing_changed_when_not_committed() {
        let mut state = PageRebuild::default();
        state.start();
        state.finish(Ok(report(3, 2, false)));
        assert_eq!(state.message(), Some(("Nothing changed".to_owned(), false)));
    }

    #[test]
    fn error_is_one_line() {
        let mut state = PageRebuild::default();
        state.start();
        state.finish(Err("could not run git\n  in the vault".to_owned()));
        assert!(!state.is_running());
        assert_eq!(
            state.message(),
            Some(("could not run git in the vault".to_owned(), true))
        );
    }

    #[test]
    fn second_click_is_ignored_while_running() {
        let mut state = PageRebuild::default();
        assert!(state.start());
        assert!(!state.start());
        assert_eq!(state, PageRebuild::Running);
        state.finish(Ok(report(1, 1, true)));
        assert!(state.start(), "a click after the end starts again");
    }

    #[test]
    fn clear_keeps_a_running_rebuild() {
        let mut state = PageRebuild::Running;
        state.clear();
        assert!(state.is_running());
        state.finish(Ok(report(1, 1, true)));
        state.clear();
        assert_eq!(state, PageRebuild::Idle);
    }
}

/// The header's "Refresh notes with AI" button and its card: the garden plan computed off the
/// UI thread (no agent), the count the person picks, then `roomia vault garden --apply --count
/// N` run off the UI thread with its progress, and the one line it leaves behind. Pure, so a
/// test drives it without a window.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum NoteRefresh {
    #[default]
    Idle,
    /// The card is open and the plan is being computed.
    Planning,
    /// The card shows `plan` and the chosen `count`.
    Planned {
        plan: GardenPlan,
        count: usize,
    },
    /// The agents run for `count` notes; `done` notes and `tokens` so far.
    Running {
        count: usize,
        done: usize,
        tokens: u64,
    },
    Done {
        filed: usize,
        failed: usize,
    },
    Failed(String),
}

impl NoteRefresh {
    /// The card's quick counts; `None` is "All".
    pub const CHOICES: [Option<usize>; 4] = [Some(100), Some(500), Some(1_000), None];

    /// Marks a click on the button: opens the card and asks for a plan. `false` while a plan is
    /// computed or a run goes on (the click is ignored) and when the card is already open.
    pub fn open(&mut self) -> bool {
        if self.card_open() {
            return false;
        }
        *self = Self::Planning;
        true
    }

    /// The plan computed for the open card. Ignored when the card was closed meanwhile.
    pub fn planned(&mut self, result: Result<GardenPlan, String>) {
        if !matches!(self, Self::Planning) {
            return;
        }
        *self = match result {
            Ok(plan) => {
                let count = plan.fitting_count();
                Self::Planned { plan, count }
            }
            Err(error) => Self::Failed(error),
        };
    }

    /// Picks how many notes to refresh, capped at the notes that need writing; `None` is all.
    pub fn set_count(&mut self, wanted: Option<usize>) {
        if let Self::Planned { plan, count } = self {
            let notes = plan.notes();
            *count = wanted.unwrap_or(notes).min(notes);
        }
    }

    /// Moves the count by `step` notes, within 0 and the notes that need writing.
    pub fn step_count(&mut self, step: isize) {
        if let Self::Planned { count, .. } = self {
            let wanted = count.saturating_add_signed(step);
            self.set_count(Some(wanted));
        }
    }

    pub fn count(&self) -> Option<usize> {
        match self {
            Self::Planned { count, .. } => Some(*count),
            _ => None,
        }
    }

    /// The plan for the chosen count, recomputed from the stored plan (no file is read).
    pub fn summary(&self) -> Option<GardenSummary> {
        match self {
            Self::Planned { plan, count } => Some(garden_summary(plan, *count)),
            _ => None,
        }
    }

    pub fn plan(&self) -> Option<&GardenPlan> {
        match self {
            Self::Planned { plan, .. } => Some(plan),
            _ => None,
        }
    }

    /// The plan holds no note to write: the card says so and has no Run.
    pub fn nothing_to_refresh(&self) -> bool {
        self.plan().is_some_and(|plan| plan.notes() == 0)
    }

    /// Run is offered and enabled: some notes chosen, within today's budget, an agent to call.
    pub fn can_run(&self) -> bool {
        match (self.plan(), self.summary()) {
            (Some(plan), Some(summary)) => {
                summary.notes > 0 && !summary.over_budget && !plan.agents.is_empty()
            }
            _ => false,
        }
    }

    /// Marks a click on Run. Returns the count to send, or `None` when Run is disabled.
    pub fn run(&mut self) -> Option<usize> {
        if !self.can_run() {
            return None;
        }
        let count = self.summary()?.notes;
        *self = Self::Running {
            count,
            done: 0,
            tokens: 0,
        };
        Some(count)
    }

    /// The notes done and tokens spent so far, read from the garden log as each batch ends.
    pub fn progress(&mut self, notes_done: usize, tokens_spent: u64) {
        if let Self::Running { done, tokens, .. } = self {
            *done = notes_done;
            *tokens = tokens_spent;
        }
    }

    /// The run ended: notes filed and failed, or the error.
    pub fn finish(&mut self, result: Result<(usize, usize), String>) {
        if !self.is_running() {
            return;
        }
        *self = match result {
            Ok((filed, failed)) => Self::Done { filed, failed },
            Err(error) => Self::Failed(error),
        };
    }

    /// Cancel, Escape or a click outside: closes the card without running. A run goes on.
    pub fn close(&mut self) {
        if matches!(self, Self::Planning | Self::Planned { .. }) {
            *self = Self::Idle;
        }
    }

    /// Forgets the card and the last result (on a change of room); a running refresh stays.
    pub fn clear(&mut self) {
        if !self.is_running() {
            *self = Self::Idle;
        }
    }

    pub fn is_running(&self) -> bool {
        matches!(self, Self::Running { .. })
    }

    pub fn card_open(&self) -> bool {
        matches!(
            self,
            Self::Planning | Self::Planned { .. } | Self::Running { .. }
        )
    }

    pub fn label(&self) -> &'static str {
        if self.is_running() {
            words::refreshing()
        } else {
            words::refresh_notes()
        }
    }

    /// The result text and whether it is an error.
    pub fn message(&self) -> Option<(String, bool)> {
        match self {
            Self::Done { filed, failed } => Some((
                words::refreshed_notes(&thousands(*filed as u64), &thousands(*failed as u64)),
                false,
            )),
            Self::Failed(error) => {
                Some((error.split_whitespace().collect::<Vec<_>>().join(" "), true))
            }
            _ => None,
        }
    }
}

/// The models a writer's picker offers: none first (the CLI's own default), then those listed
/// for `agent`, and `current` when it is not among them.
pub fn model_choices(agent: &ReviewAgent, current: Option<&str>) -> Vec<Option<String>> {
    let mut choices: Vec<Option<String>> = vec![None];
    let mut seen: HashSet<&str> = HashSet::new();
    let listed = agent.model.iter().chain(&agent.models).map(String::as_str);
    for model in listed.chain(current) {
        if seen.insert(model) {
            choices.push(Some(model.to_owned()));
        }
    }
    choices
}

/// The writer of the "Refresh notes with AI" card. Without an agent routing picks one, and no
/// model is named.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GardenPick {
    /// The agents routing `vault` that the room can call.
    pub agents: Vec<ReviewAgent>,
    agent: Option<String>,
    model: Option<String>,
}

impl GardenPick {
    /// The pick saved for the room, dropped with its model when the agent is no longer offered.
    pub fn new(
        agents: Vec<ReviewAgent>,
        saved_agent: Option<String>,
        saved_model: Option<String>,
    ) -> Self {
        let agent = saved_agent.filter(|name| agents.iter().any(|a| a.agent == *name));
        let model = saved_model.filter(|_| agent.is_some());
        Self {
            agents,
            agent,
            model,
        }
    }

    pub fn agent(&self) -> Option<&ReviewAgent> {
        self.agents
            .iter()
            .find(|agent| Some(&agent.agent) == self.agent.as_ref())
    }

    pub fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    /// A change of agent clears the model.
    pub fn pick_agent(&mut self, name: Option<&str>) {
        if self.agent.as_deref() != name {
            self.agent = name.map(str::to_owned);
            self.model = None;
        }
    }

    /// Ignored without an agent.
    pub fn pick_model(&mut self, model: Option<String>) {
        if self.agent.is_some() {
            self.model = model;
        }
    }

    /// What Run sends: the agent and its model.
    pub fn writer(&self) -> Option<(&str, Option<&str>)> {
        Some((self.agent.as_deref()?, self.model()))
    }
}

/// `3000` as `3,000`.
pub fn thousands(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// Progress of a refresh from the garden log runs it appended: notes whose first call ended,
/// and tokens of every call.
pub fn refresh_progress(runs: &[GardenRun]) -> (usize, u64) {
    let done = runs
        .iter()
        .filter(|run| run.attempt <= 1)
        .map(|run| run.notes.len())
        .sum();
    (done, runs.iter().map(|run| run.tokens).sum())
}

/// Notes filed and failed by a refresh, from the garden log runs it appended: a note failed
/// when its batch ran and no attempt filed it.
pub fn refresh_outcome(runs: &[GardenRun]) -> (usize, usize) {
    let filed: usize = runs.iter().map(|run| run.filed.len()).sum();
    let (done, _) = refresh_progress(runs);
    (filed, done.saturating_sub(filed))
}

#[cfg(test)]
mod note_refresh_tests {
    use super::{
        GardenPick, NoteRefresh, model_choices, refresh_outcome, refresh_progress, thousands,
    };
    use roomia_core::vault::garden::{
        BatchCost, GardenPlan, GardenRun, ReviewAgent, garden_summary,
    };

    /// Batches of 8 notes, `batches` of them, with `left` tokens left today.
    fn plan(batches: usize, left: u64) -> GardenPlan {
        GardenPlan {
            costs: vec![
                BatchCost {
                    head: 4_000,
                    items: vec![400; 8],
                    calls: vec![1; 8],
                };
                batches
            ],
            spent: 1_000,
            limit: 1_000 + left,
            agents: vec!["opencode".into()],
            order: Vec::new(),
        }
    }

    fn planned(batches: usize, left: u64) -> NoteRefresh {
        let mut state = NoteRefresh::default();
        assert!(state.open());
        state.planned(Ok(plan(batches, left)));
        state
    }

    #[test]
    fn the_garden_model_applies_only_with_its_agent() {
        let agent = |name: &str| ReviewAgent {
            agent: name.into(),
            models: vec!["small".into(), "big".into()],
            ..ReviewAgent::default()
        };
        let agents = vec![agent("one"), agent("two")];
        let gone = GardenPick::new(agents.clone(), Some("old".into()), Some("small".into()));
        assert_eq!(gone.writer(), None);

        let mut pick = GardenPick::new(agents, Some("one".into()), Some("small".into()));
        assert_eq!(pick.writer(), Some(("one", Some("small"))));
        pick.pick_agent(Some("one"));
        assert_eq!(pick.model(), Some("small"));
        pick.pick_agent(Some("two"));
        assert_eq!(pick.writer(), Some(("two", None)));
        pick.pick_agent(None);
        pick.pick_model(Some("big".into()));
        assert_eq!(pick.writer(), None);
    }

    #[test]
    fn model_choices_start_with_the_cli_default() {
        let agent = ReviewAgent {
            models: vec!["small".into(), "big".into()],
            model: Some("big".into()),
            ..ReviewAgent::default()
        };
        let named = |name: &str| Some(name.to_owned());
        assert_eq!(
            model_choices(&agent, Some("other")),
            [None, named("big"), named("small"), named("other")]
        );
    }

    #[test]
    fn model_choices_offer_cached_opencode_models_without_routing_list() {
        let agent = ReviewAgent {
            agent: "opencode".into(),
            models: vec![
                "cheapllm/deepseek-v4".into(),
                "opencode/big-pickle".into(),
                "cheapllm/deepseek-v4".into(),
            ],
            ..ReviewAgent::default()
        };
        let named = |name: &str| Some(name.to_owned());
        assert_eq!(
            model_choices(&agent, Some("opencode/big-pickle")),
            [
                None,
                named("cheapllm/deepseek-v4"),
                named("opencode/big-pickle"),
            ]
        );
    }

    #[test]
    fn idle_shows_the_label_and_no_card() {
        let state = NoteRefresh::default();
        assert_eq!(state.label(), "Refresh notes with AI");
        assert!(!state.card_open());
        assert!(!state.is_running());
        assert_eq!(state.message(), None);
        assert_eq!(state.summary(), None);
    }

    #[test]
    fn a_click_opens_the_card_while_planning() {
        let mut state = NoteRefresh::default();
        assert!(state.open());
        assert_eq!(state, NoteRefresh::Planning);
        assert!(state.card_open());
        assert!(!state.can_run());
        assert!(!state.open(), "a second click while planning is ignored");
    }

    #[test]
    fn planned_starts_at_the_count_the_budget_fits() {
        let all = planned(375, 100_000_000);
        assert_eq!(all.count(), Some(3_000), "never above the notes");
        assert!(all.can_run());

        let fit = garden_summary(&plan(1, 0), 8).tokens * 2;
        let capped = planned(375, fit);
        assert_eq!(capped.count(), Some(16));
        let summary = capped.summary().unwrap();
        assert_eq!(summary.notes, 16);
        assert_eq!(summary.batches, 2);
        assert!(!summary.over_budget);
        assert_eq!(summary.budget_left, 0);
    }

    #[test]
    fn changing_the_count_updates_tokens_and_budget_left() {
        let mut state = planned(375, 100_000_000);
        state.set_count(Some(100));
        let hundred = state.summary().unwrap();
        assert_eq!(hundred.notes, 100);
        state.set_count(Some(500));
        let five_hundred = state.summary().unwrap();
        assert!(five_hundred.tokens > hundred.tokens);
        assert!(five_hundred.budget_left < hundred.budget_left);
        state.step_count(1);
        assert_eq!(state.count(), Some(501));
        state.step_count(-1_000);
        assert_eq!(state.count(), Some(0));
        assert!(!state.can_run(), "nothing chosen, nothing to run");
        state.set_count(None);
        assert_eq!(state.count(), Some(3_000));
        state.set_count(Some(9_999));
        assert_eq!(state.count(), Some(3_000), "capped at the notes");
    }

    #[test]
    fn over_budget_disables_run() {
        let mut state = planned(10, 20_000);
        let fitting = state.count().unwrap();
        state.set_count(Some(fitting + 1));
        let summary = state.summary().unwrap();
        assert!(summary.over_budget);
        assert_eq!(summary.budget_left, 0);
        assert!(!state.can_run());
        assert_eq!(state.run(), None);
        assert!(matches!(state, NoteRefresh::Planned { .. }));
    }

    #[test]
    fn no_agent_disables_run() {
        let mut state = NoteRefresh::Planning;
        state.planned(Ok(GardenPlan {
            agents: Vec::new(),
            ..plan(2, 1_000_000)
        }));
        assert!(!state.can_run());
        assert_eq!(state.run(), None);
    }

    #[test]
    fn running_shows_progress_and_ignores_clicks() {
        let mut state = planned(10, 100_000_000);
        state.set_count(Some(20));
        assert_eq!(state.run(), Some(20));
        assert!(state.is_running());
        assert_eq!(state.label(), "Refreshing...");
        assert!(state.card_open());
        assert!(!state.open(), "a second click while running is ignored");
        state.close();
        assert!(state.is_running(), "Escape does not stop a run");
        state.progress(8, 12_000);
        assert_eq!(
            state,
            NoteRefresh::Running {
                count: 20,
                done: 8,
                tokens: 12_000
            }
        );
    }

    #[test]
    fn done_shows_one_line() {
        let mut state = planned(1, 100_000_000);
        state.run();
        state.finish(Ok((3_000, 2)));
        assert!(!state.card_open());
        assert_eq!(state.label(), "Refresh notes with AI");
        assert_eq!(
            state.message(),
            Some(("Refreshed 3,000 notes, 2 failed".to_owned(), false))
        );
        assert!(state.open(), "a click after the end opens a new card");
    }

    #[test]
    fn failed_shows_the_error_on_one_line() {
        let mut state = planned(1, 100_000_000);
        state.run();
        state.finish(Err("no agent lists routes\n  in routing.toml".to_owned()));
        assert_eq!(
            state.message(),
            Some(("no agent lists routes in routing.toml".to_owned(), true))
        );
        let mut planning = NoteRefresh::Planning;
        planning.planned(Err("no vault yet".to_owned()));
        assert_eq!(planning.message(), Some(("no vault yet".to_owned(), true)));
    }

    #[test]
    fn nothing_to_refresh_has_no_run() {
        let state = planned(0, 300_000);
        assert!(state.nothing_to_refresh());
        assert_eq!(state.count(), Some(0));
        assert!(!state.can_run());
    }

    #[test]
    fn cancel_closes_and_a_late_plan_is_dropped() {
        let mut state = planned(2, 300_000);
        state.close();
        assert_eq!(state, NoteRefresh::Idle);
        let mut closed = NoteRefresh::Planning;
        closed.close();
        closed.planned(Ok(plan(2, 300_000)));
        assert_eq!(closed, NoteRefresh::Idle);
    }

    #[test]
    fn progress_and_outcome_come_from_the_log() {
        let first = GardenRun {
            attempt: 1,
            tokens: 9_000,
            notes: vec!["a".into(), "b".into(), "c".into()],
            filed: vec!["a".into()],
            ..GardenRun::default()
        };
        let retry = GardenRun {
            attempt: 2,
            tokens: 4_000,
            notes: vec!["b".into(), "c".into()],
            filed: vec!["b".into()],
            ..GardenRun::default()
        };
        assert_eq!(refresh_progress(std::slice::from_ref(&first)), (3, 9_000));
        assert_eq!(
            refresh_progress(&[first.clone(), retry.clone()]),
            (3, 13_000)
        );
        assert_eq!(refresh_outcome(&[first, retry]), (2, 1));
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(300_000), "300,000");
    }
}

/// What the review card's Run sends to `roomia vault review --apply`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewRun {
    pub count: usize,
    pub agent: String,
    /// `None`: no model is named.
    pub model: Option<String>,
}

/// The header's "Review pending notes" button and its card: the review plan computed off the
/// UI thread (no agent), the count and reviewer the person picks, then `roomia vault review
/// --apply --count N --agent A [--model M]` run off the UI thread with its progress from
/// `vault-reviews.jsonl`, and the one line it leaves behind. Pure, so a test drives it without a
/// window.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum NoteReview {
    #[default]
    Idle,
    Planning,
    /// The card shows `plan`, the chosen `count`, and the reviewer: an index into
    /// `plan.agents` and a model (`None`: no model is named).
    Planned {
        plan: ReviewPlan,
        count: usize,
        reviewer: Option<usize>,
        model: Option<String>,
    },
    /// The reviewer runs for `count` notes; `done` notes and `tokens` so far.
    Running {
        count: usize,
        done: usize,
        tokens: u64,
    },
    Done {
        reviewed: usize,
        failed: usize,
    },
    Failed(String),
}

/// The vault section (first folder of the path) with the most notes found stale, and how many.
/// Ties go to the first name in alphabetical order. `None` when no note is stale.
pub fn stale_section(notes: &[MemoryNote]) -> Option<(String, usize)> {
    let mut counts: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
    for note in notes.iter().filter(|note| is_stale(note)) {
        let section = note.path.split_once('/').map_or("", |(dir, _)| dir);
        *counts.entry(section).or_default() += 1;
    }
    counts
        .into_iter()
        .max_by_key(|(name, count)| (*count, std::cmp::Reverse(*name)))
        .map(|(name, count)| {
            let name = if name.is_empty() {
                words::top_level()
            } else {
                name
            };
            (name.to_owned(), count)
        })
}

fn is_stale(note: &MemoryNote) -> bool {
    !is_wiki(&note.path) && matches!(note.state, Staleness::MaybeOutdated | Staleness::AnchorLost)
}

impl NoteReview {
    /// The card's quick counts, as the refresh card's; `None` is "All".
    pub const CHOICES: [Option<usize>; 4] = NoteRefresh::CHOICES;

    /// Marks a click on the button: opens the card and asks for a plan. `false` while the card
    /// is open (planning, planned or running).
    pub fn open(&mut self) -> bool {
        if self.card_open() {
            return false;
        }
        *self = Self::Planning;
        true
    }

    /// The plan computed for the open card: the count that fits today's budget and the
    /// strongest reviewer with quota left. Ignored when the card was closed meanwhile.
    pub fn planned(&mut self, result: Result<ReviewPlan, String>) {
        if !matches!(self, Self::Planning) {
            return;
        }
        *self = match result {
            Ok(plan) => {
                let count = plan.fitting_count();
                let reviewer = cheap_reviewer(&plan.agents);
                let model = reviewer.and_then(|index| plan.agents[index].model.clone());
                Self::Planned {
                    plan,
                    count,
                    reviewer,
                    model,
                }
            }
            Err(error) => Self::Failed(error),
        };
    }

    /// Picks how many pending notes to review, capped at the pending notes; `None` is all.
    pub fn set_count(&mut self, wanted: Option<usize>) {
        if let Self::Planned { plan, count, .. } = self {
            let notes = plan.notes();
            *count = wanted.unwrap_or(notes).min(notes);
        }
    }

    /// Moves the count by `step` notes, within 0 and the pending notes.
    pub fn step_count(&mut self, step: isize) {
        if let Self::Planned { count, .. } = self {
            let wanted = count.saturating_add_signed(step);
            self.set_count(Some(wanted));
        }
    }

    /// Picks the reviewer at `index` of the plan's agents, with no model named.
    pub fn set_reviewer(&mut self, index: usize) {
        if let Self::Planned {
            plan,
            reviewer,
            model,
            ..
        } = self
            && let Some(agent) = plan.agents.get(index)
        {
            *reviewer = Some(index);
            *model = agent.model.clone();
        }
    }

    /// Picks the reviewer's model; `None` names none.
    pub fn set_model(&mut self, wanted: Option<String>) {
        if let Self::Planned { model, .. } = self {
            *model = wanted;
        }
    }

    pub fn count(&self) -> Option<usize> {
        match self {
            Self::Planned { count, .. } => Some(*count),
            _ => None,
        }
    }

    pub fn plan(&self) -> Option<&ReviewPlan> {
        match self {
            Self::Planned { plan, .. } => Some(plan),
            _ => None,
        }
    }

    /// The chosen reviewer and model.
    pub fn reviewer(&self) -> Option<(&ReviewAgent, Option<&str>)> {
        match self {
            Self::Planned {
                plan,
                reviewer: Some(index),
                model,
                ..
            } => Some((plan.agents.get(*index)?, model.as_deref())),
            _ => None,
        }
    }

    /// The estimate for the chosen count, recomputed from the stored plan (no file is read).
    pub fn summary(&self) -> Option<ReviewSummary> {
        match self {
            Self::Planned { plan, count, .. } => Some(review_summary(plan, *count)),
            _ => None,
        }
    }

    /// No note waits for a review: the card says so and has no Run.
    pub fn nothing_to_review(&self) -> bool {
        self.plan().is_some_and(|plan| plan.notes() == 0)
    }

    /// Run is enabled: some notes chosen, within today's budget, a reviewer picked.
    pub fn can_run(&self) -> bool {
        self.summary()
            .is_some_and(|summary| summary.notes > 0 && !summary.over_budget)
            && self.reviewer().is_some()
    }

    /// Marks a click on Run. Returns what to send, or `None` when Run is disabled.
    pub fn run(&mut self) -> Option<ReviewRun> {
        if !self.can_run() {
            return None;
        }
        let count = self.summary()?.notes;
        let (agent, model) = self.reviewer()?;
        let run = ReviewRun {
            count,
            agent: agent.agent.clone(),
            model: model.map(str::to_owned),
        };
        *self = Self::Running {
            count,
            done: 0,
            tokens: 0,
        };
        Some(run)
    }

    /// The notes reviewed and tokens spent so far, read from `vault-reviews.jsonl`.
    pub fn progress(&mut self, notes_done: usize, tokens_spent: u64) {
        if let Self::Running { done, tokens, .. } = self {
            *done = notes_done;
            *tokens = tokens_spent;
        }
    }

    /// The run ended: notes reviewed and failed, or the error.
    pub fn finish(&mut self, result: Result<(usize, usize), String>) {
        if !self.is_running() {
            return;
        }
        *self = match result {
            Ok((reviewed, failed)) => Self::Done { reviewed, failed },
            Err(error) => Self::Failed(error),
        };
    }

    /// Cancel, Escape or a click outside: closes the card without running. A run goes on.
    pub fn close(&mut self) {
        if matches!(self, Self::Planning | Self::Planned { .. }) {
            *self = Self::Idle;
        }
    }

    /// Forgets the card and the last result (on a change of room); a running review stays.
    pub fn clear(&mut self) {
        if !self.is_running() {
            *self = Self::Idle;
        }
    }

    pub fn is_running(&self) -> bool {
        matches!(self, Self::Running { .. })
    }

    pub fn card_open(&self) -> bool {
        matches!(
            self,
            Self::Planning | Self::Planned { .. } | Self::Running { .. }
        )
    }

    pub fn label(&self) -> &'static str {
        if self.is_running() {
            words::reviewing()
        } else {
            words::review_notes()
        }
    }

    /// The result text and whether it is an error.
    pub fn message(&self) -> Option<(String, bool)> {
        match self {
            Self::Done { reviewed, failed } => Some((
                words::reviewed_notes(&thousands(*reviewed as u64), &thousands(*failed as u64)),
                false,
            )),
            Self::Failed(error) => {
                Some((error.split_whitespace().collect::<Vec<_>>().join(" "), true))
            }
            _ => None,
        }
    }
}

/// Progress of a review run from the `vault-reviews.jsonl` lines it appended: notes reviewed
/// and tokens spent.
pub fn review_progress(reviews: &[ReviewRecord]) -> (usize, u64) {
    (
        reviews.len(),
        reviews.iter().map(|review| review.tokens).sum(),
    )
}

#[cfg(test)]
mod note_review_tests {
    use super::{MemoryNote, NoteReview, ReviewRun, Staleness, review_progress, stale_section};
    use roomia_core::vault::note::Note;
    use roomia_core::vault::{
        garden::{PendingReview, ReviewAgent, ReviewPlan, ReviewState},
        metrics::ReviewRecord,
    };

    fn agent(name: &str, model: Option<&str>, quota_left: bool) -> ReviewAgent {
        ReviewAgent {
            agent: name.into(),
            models: vec!["opus".into(), "sonnet".into()],
            model: model.map(str::to_owned),
            heavy: true,
            weight: 1,
            quota_left,
            leader: false,
        }
    }

    /// `notes` pending notes of 1,000 tokens each, `left` tokens left today.
    fn plan(notes: usize, left: u64) -> ReviewPlan {
        ReviewPlan {
            pending: (0..notes)
                .map(|index| PendingReview {
                    note: format!("files/{index}.md"),
                    state: ReviewState::Never,
                    author: "opencode".into(),
                    tokens: 1_000,
                })
                .collect(),
            current: 4,
            never: notes,
            changed: 0,
            spent: 1_000,
            limit: 1_000 + left,
            agents: vec![
                agent("spent", None, false),
                agent("claude2", Some("opus"), true),
            ],
        }
    }

    fn planned(notes: usize, left: u64) -> NoteReview {
        let mut state = NoteReview::default();
        assert!(state.open());
        state.planned(Ok(plan(notes, left)));
        state
    }

    #[test]
    fn idle_shows_the_label_and_no_card() {
        let state = NoteReview::default();
        assert_eq!(state.label(), "Review pending notes");
        assert!(!state.card_open());
        assert_eq!(state.message(), None);
        assert_eq!(state.summary(), None);
    }

    #[test]
    fn planned_starts_at_the_budget_and_the_strongest_reviewer_with_quota() {
        let state = planned(50, 20_500);
        assert_eq!(state.count(), Some(20));
        let (reviewer, model) = state.reviewer().expect("a reviewer");
        assert_eq!(reviewer.agent, "claude2", "the first one has no quota left");
        assert_eq!(model, Some("opus"));
        assert!(state.can_run());
        let all = planned(50, 100_000_000);
        assert_eq!(all.count(), Some(50), "never above the pending notes");
    }

    #[test]
    fn the_default_reviewer_is_never_the_leaders_account() {
        let mut only = plan(5, 100_000);
        only.agents = vec![agent("mine", None, true)];
        only.agents[0].leader = true;
        let mut state = NoteReview::default();
        assert!(state.open());
        state.planned(Ok(only));
        assert!(state.reviewer().is_none(), "the person must choose");
        assert!(!state.can_run());
        state.set_reviewer(0);
        assert!(state.can_run(), "a choice runs");
    }

    #[test]
    fn the_stale_section_is_the_folder_with_most_stale_notes() {
        let made = |path: &str, state| MemoryNote {
            path: path.into(),
            note: Note::parse("---\n---\nx"),
            state,
        };
        let stale = |path: &str| made(path, Staleness::MaybeOutdated);
        let notes = vec![
            stale("concepts/a.md"),
            stale("problems/b.md"),
            stale("problems/c.md"),
            made("decisions/d.md", Staleness::Fresh),
        ];
        assert_eq!(stale_section(&notes), Some(("problems".to_owned(), 2)));
        assert_eq!(stale_section(&notes[3..]), None);
    }

    #[test]
    fn the_estimate_follows_the_count_and_the_reviewer() {
        let mut state = planned(1_200, 100_000_000);
        state.set_count(Some(100));
        let hundred = state.summary().unwrap();
        assert_eq!(
            (hundred.notes, hundred.batches, hundred.tokens),
            (100, 100, 100_000)
        );
        state.set_count(Some(1_000));
        assert!(state.summary().unwrap().budget_left < hundred.budget_left);
        state.step_count(-1_001);
        assert_eq!(state.count(), Some(0));
        assert!(!state.can_run());
        state.set_count(None);
        assert_eq!(state.count(), Some(1_200));
        state.set_reviewer(0);
        assert_eq!(state.reviewer().unwrap().0.agent, "spent");
        assert_eq!(state.reviewer().unwrap().1, None);
        state.set_model(Some("sonnet".into()));
        assert_eq!(state.reviewer().unwrap().1, Some("sonnet"));
        state.set_reviewer(9);
        assert_eq!(
            state.reviewer().unwrap().0.agent,
            "spent",
            "an unknown index is ignored"
        );
    }

    #[test]
    fn over_budget_or_no_reviewer_disables_run() {
        let mut state = planned(10, 3_000);
        state.set_count(Some(4));
        assert!(state.summary().unwrap().over_budget);
        assert_eq!(state.run(), None);
        let mut none = NoteReview::Planning;
        none.planned(Ok(ReviewPlan {
            agents: Vec::new(),
            ..plan(3, 100_000)
        }));
        assert!(!none.can_run());
        assert!(planned(0, 100_000).nothing_to_review());
    }

    #[test]
    fn run_sends_count_agent_and_model_then_shows_progress_and_one_line() {
        let mut state = planned(30, 100_000_000);
        state.set_count(Some(12));
        assert_eq!(
            state.run(),
            Some(ReviewRun {
                count: 12,
                agent: "claude2".into(),
                model: Some("opus".into()),
            })
        );
        assert_eq!(state.label(), "Reviewing...");
        assert!(!state.open(), "a click while running is ignored");
        state.close();
        assert!(state.is_running(), "Escape does not stop a run");
        let record = |tokens| ReviewRecord {
            note: "files/a.md".into(),
            author: "opencode".into(),
            model: String::new(),
            score: 8.0,
            sentence: String::new(),
            at: None,
            tokens,
        };
        let (done, tokens) = review_progress(&[record(900), record(1_100)]);
        state.progress(done, tokens);
        assert_eq!(
            state,
            NoteReview::Running {
                count: 12,
                done: 2,
                tokens: 2_000
            }
        );
        state.finish(Ok((11, 1)));
        assert_eq!(
            state.message(),
            Some(("Reviewed 11 notes, 1 failed".to_owned(), false))
        );
        assert!(state.open(), "a click after the end opens a new card");
    }

    #[test]
    fn cancel_closes_and_a_late_plan_is_dropped() {
        let mut state = planned(2, 300_000);
        state.close();
        assert_eq!(state, NoteReview::Idle);
        let mut closed = NoteReview::Planning;
        closed.close();
        closed.planned(Ok(plan(2, 300_000)));
        assert_eq!(closed, NoteReview::Idle);
        let mut failed = NoteReview::Planning;
        failed.planned(Err("no vault\n yet".into()));
        assert_eq!(failed.message(), Some(("no vault yet".to_owned(), true)));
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

#[derive(Debug)]
pub struct MemoryTab {
    room: Option<PathBuf>,
    /// The snapshot the lists and the graph show. Replaced together with the graph built from
    /// it (see [`MemoryTab::apply_graph`]), so a node always maps to its note.
    snapshot: Option<Arc<Result<Snapshot, String>>>,
    /// The latest read, waiting for its graph to be built.
    pending: Option<Arc<Result<Snapshot, String>>>,
    /// A pending read replaced by a newer one before it was used; freed by the next job.
    displaced: Vec<Arc<Result<Snapshot, String>>>,
    /// Counts the snapshots applied (and room changes); keys the caches in `derived`.
    generation: u64,
    /// Counts changes to `open_folders`; keys the flattened tree.
    folders_rev: u64,
    /// Per-snapshot caches of what the views used to recompute every render.
    derived: RefCell<Derived>,
    /// Starts graph rebuilds, ten a second at most.
    gate: RebuildGate,
    /// Counts rooms shown, so a rebuild for a room that has been left is dropped.
    epoch: u64,
    selected: Option<String>,
    pub search: String,
    /// The Finder box text, the row the arrows are on, and the notes opened lately. Not persisted.
    pub finder_query: String,
    pub finder_row: usize,
    pub recents: Recents,
    pub view: MemoryView,
    /// Read sessions, bulletin and logs by default; `views::mod` passes this to `memory_read`.
    pub show_logs: bool,
    /// Graph visibility filter ("heat without node": filters drawing/interaction, not physics).
    pub graph_filter: GraphFilter,
    /// Where `graph_filter` is saved when changed (`None` in tests so user config is untouched).
    graph_filter_path: Option<PathBuf>,
    pub bulletin_filter: BulletinFilter,
    /// Whether the Bulletin "about" filter input owns the shared search focus handle.
    pub about_focused: bool,
    history: Vec<NavTarget>,
    graph_indices: Vec<usize>,
    pub editor: Option<Editor>,
    pub saving: bool,
    /// The vault folder to show the "Open folder as vault" help for, after a click on the
    /// Obsidian button found the vault unknown or Obsidian's config unreadable. Not persisted.
    pub obsidian_help: Option<PathBuf>,
    /// The "Rebuild day and agent pages" button's run and last result. Not persisted.
    pub page_rebuild: PageRebuild,
    /// The "Refresh notes with AI" button's card, run and last result. Not persisted.
    pub note_refresh: NoteRefresh,
    /// That card's writer and model, read with its plan.
    pub garden_pick: GardenPick,
    /// The "Review pending notes" button's card, run and last result. Not persisted.
    pub note_review: NoteReview,
    /// The review card was opened from the rebuild button and shows the stale section first.
    pub rebuild_choice: bool,
    /// The latest result for this room, in completion order.
    pub vault_result: Option<VaultResult>,
    /// The wiki parts screen's read and picks. Not persisted.
    pub wiki: WikiParts,
    pub error: Option<String>,
    pub graph: GraphState,
    /// The sidebar card's mode. A preference of the app: it survives a change of room.
    pub preview: VaultPreview,
    /// Paths of the folders open in the note list. Kept across vault refreshes.
    open_folders: HashSet<String>,
    /// The selection whose parents were last opened (see `reveal_selected`).
    revealed: Option<String>,
    /// Bodies read for the note view (plan H13); the snapshot keeps none.
    bodies: RefCell<BodyCache>,
    /// The body hits of the current search, streamed in by the view's search job.
    body_search: BodySearch,
    /// When this room's last staleness pass started (see [`MemoryTab::take_staleness_due`]).
    staleness_at: Option<Instant>,
    /// What the file of the selected file note affects (see [`MemoryTab::request_affects`]).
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
            gate: RebuildGate::default(),
            epoch: 0,
            selected: None,
            search: String::new(),
            finder_query: String::new(),
            finder_row: 0,
            recents: Recents::default(),
            view: MemoryView::Notes,
            show_logs: true,
            graph_filter: GraphFilter::default(),
            graph_filter_path: None,
            bulletin_filter: BulletinFilter::default(),
            about_focused: false,
            history: Vec::new(),
            graph_indices: Vec::new(),
            editor: None,
            saving: false,
            obsidian_help: None,
            page_rebuild: PageRebuild::Idle,
            note_refresh: NoteRefresh::Idle,
            garden_pick: GardenPick::default(),
            note_review: NoteReview::Idle,
            rebuild_choice: false,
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

    /// Creates a `MemoryTab` backed by the user's persisted `graph-filters.toml`.
    pub fn with_persisted_filter() -> Self {
        let path = GraphFilter::default_path();
        let graph_filter = path.as_deref().map(GraphFilter::load).unwrap_or_default();
        Self {
            graph_filter,
            graph_filter_path: path,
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
        self.editor = None;
        self.saving = false;
        self.page_rebuild.clear();
        self.note_refresh.clear();
        self.note_review.clear();
        self.vault_result = None;
        self.wiki.clear();
        self.error = None;
        self.graph = GraphState::default();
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
        if !self.notes().iter().any(|note| note.path == path) {
            return None;
        }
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
        // The text may have changed since the last render, before anything followed it.
        if self.search_key().as_ref() != Some(key) {
            return (false, false);
        }
        self.body_search.add(key, hits)
    }

    /// The job for `key` read every candidate. Returns whether that is news.
    pub fn finish_body_search(&mut self, key: &SearchKey) -> bool {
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
        let hidden = self
            .notes()
            .iter()
            .position(|note| note.path == path)
            .is_some_and(|index| {
                let land = self.graph.lands.key_of(index);
                let land = land.unwrap_or_else(|| note_folder(path));
                !(self.graph_filter).is_visible_in(&self.notes()[index], land, now)
            });
        self.graph_filter.temp_revealed = prev;
        self.set_temp_revealed(hidden.then(|| path.to_owned()));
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
                GraphStep::Start(GraphJob::new(
                    self.epoch,
                    snapshot,
                    self.selected.clone(),
                    self.graph_filter.clone(),
                    std::mem::take(&mut self.displaced),
                ))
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
        let old_snapshot = self.snapshot.replace(snapshot);
        self.generation += 1;
        self.check_bodies();
        if self.graph_filter == filter {
            self.graph.set_visible_mask(visible_mask);
        } else {
            self.recompute_visible_mask();
        }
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

    pub fn selected(&self) -> Option<&MemoryNote> {
        let path = self.selected.as_deref()?;
        self.notes().iter().find(|note| note.path == path)
    }

    pub fn select(&mut self, path: &str) {
        if self.notes().iter().any(|note| note.path == path) {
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
        if !self.notes().iter().any(|note| note.path == path) {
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
                    if self.notes().iter().any(|note| note.path == path) {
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

    /// The notes the stub part of the search keeps (no file read), per snapshot and text.
    fn meta_cached(&self) -> Arc<Vec<usize>> {
        let key = (self.generation, self.search.clone());
        self.derived.borrow_mut().meta.get(&key, || {
            let query = note_body::query_key(&self.search);
            Arc::new(
                self.notes()
                    .iter()
                    .enumerate()
                    .filter(|(_, note)| note_body::meta_matches(note, &query))
                    .map(|(index, _)| index)
                    .collect(),
            )
        })
    }

    /// The search's notes in vault order: the stub matches plus the body hits streamed so far.
    fn visible_cached(&self) -> Arc<Vec<usize>> {
        let key = (self.generation, self.search.clone(), self.body_search.rev());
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
        let tree_key = (self.generation, self.search.clone(), self.body_search.rev());
        let key = (tree_key.clone(), self.folders_rev);
        let cached = self.derived.borrow().rows.get_hit(&key);
        if let Some(rows) = cached {
            return rows;
        }
        let cached = self.derived.borrow().tree.get_hit(&tree_key);
        let tree = cached.unwrap_or_else(|| {
            let visible = self.visible_cached();
            let notes = self.notes();
            let paths: Vec<String> = visible.iter().map(|&i| notes[i].path.clone()).collect();
            let tree = Arc::new(note_tree::build_tree(&paths));
            self.derived.borrow_mut().tree.put(&tree_key, tree.clone());
            tree
        });
        let filtering = !self.search.trim().is_empty();
        let rows = Arc::new(note_tree::flatten(&tree, &self.open_folders, filtering));
        self.derived.borrow_mut().rows.put(&key, rows.clone());
        rows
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
            self.open_folders.extend(note_tree::ancestors(path));
            self.folders_rev += 1;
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

/// Opens on `Start.md` when present, falling back to the first note.
pub fn default_selection(notes: &[MemoryNote]) -> Option<String> {
    notes
        .iter()
        .find(|note| note.path == START_NOTE)
        .or_else(|| notes.first())
        .map(|note| note.path.clone())
}

pub fn is_proposed(note: &MemoryNote) -> bool {
    !is_wiki(&note.path) && note.note.status() == Some("proposed")
}

/// Collective note prose whose `verified_by` field is empty (stubs and removed notes excluded).
pub fn is_unverified(note: &MemoryNote) -> bool {
    if is_wiki(&note.path) {
        return false;
    }
    let Some(front) = &note.note.frontmatter else {
        return false;
    };
    let collective = note
        .note
        .kind()
        .is_some_and(|kind| kind.ownership() == Ownership::Collective);
    if !collective && front.get("verified_by").is_none() {
        return false;
    }
    if matches!(note.note.status(), Some("stub" | "removed")) {
        return false;
    }
    note.note.list("verified_by").is_empty()
}

pub fn is_session_note(note: &MemoryNote) -> bool {
    (note.note.note_type() == Some("session") && !is_wiki(&note.path))
        || note.path.starts_with("sessions/")
        || note.path.starts_with("log/jobs/")
}

pub fn is_leader_session(note: &MemoryNote) -> bool {
    if !is_session_note(note) || note.note.field("job").is_some() {
        return false;
    }
    note.note.field("leader").is_some()
        || note.note.field("number").is_some()
        || Path::new(&note.path)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .is_some_and(|stem| stem.starts_with("Session "))
}

fn date_from_path(path: &str) -> Option<&str> {
    let open = path.rfind('(')?;
    let rest = &path[open + 1..];
    let close = rest.find(')')?;
    let candidate = &rest[..close];
    is_iso_date(candidate).then_some(candidate)
}

fn is_iso_date(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[..4].iter().all(u8::is_ascii_digit)
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[8..10].iter().all(u8::is_ascii_digit)
}

fn session_date(note: &MemoryNote) -> String {
    if let Some(started) = note.note.field("started").and_then(|text| text.get(..10))
        && is_iso_date(started)
    {
        return started.to_owned();
    }
    if let Some(created) = note.note.created().and_then(|text| text.get(..10))
        && is_iso_date(created)
    {
        return created.to_owned();
    }
    date_from_path(&note.path).unwrap_or_default().to_owned()
}

fn session_sort_key(note: &MemoryNote, date: &str) -> String {
    let timestamp = note
        .note
        .field("started")
        .map(|started| {
            chrono::DateTime::parse_from_rfc3339(started)
                .map(|dt| {
                    dt.with_timezone(&chrono::Utc)
                        .format("%Y-%m-%dT%H:%M:%S%.9fZ")
                        .to_string()
                })
                .unwrap_or_else(|_| started.to_owned())
        })
        .unwrap_or_else(|| date.to_owned());
    let number = note
        .note
        .field("number")
        .and_then(|raw| raw.parse::<u64>().ok())
        .map(|n| format!("{n:010}"))
        .unwrap_or_default();
    format!("{timestamp}|{number}|{}", note.path)
}

fn session_summary(note: &MemoryNote) -> String {
    note.note
        .summary()
        .map(str::to_owned)
        .or_else(|| {
            note.note
                .body
                .lines()
                .map(|line| line.trim().trim_start_matches('#').trim())
                .find(|line| !line.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| {
            Path::new(&note.path)
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or(&note.path)
                .to_owned()
        })
}

fn bulletin_entry(index: usize, note: &MemoryNote) -> BulletinEntry {
    let is_leader = is_leader_session(note);
    let date = session_date(note);
    let sort_key = session_sort_key(note, &date);
    let agent = if is_leader {
        note.note
            .field("leader")
            .or_else(|| note.note.field("account"))
            .or_else(|| note.note.writer())
            .unwrap_or_default()
            .to_owned()
    } else {
        note.note
            .field("account")
            .or_else(|| note.note.field("agent"))
            .or_else(|| note.note.list("authors").into_iter().next())
            .or_else(|| note.note.writer())
            .unwrap_or_default()
            .to_owned()
    };
    let outcome = if is_leader {
        note.note.field("outcome").unwrap_or("leader").to_owned()
    } else {
        note.note
            .field("outcome")
            .or_else(|| note.note.status())
            .unwrap_or_default()
            .to_owned()
    };
    BulletinEntry {
        index,
        path: note.path.clone(),
        date,
        sort_key,
        agent,
        outcome,
        summary: session_summary(note),
        is_leader,
    }
}

/// Session entries in newest-first order, filtered by `filter`. `facts` (same order) give the
/// links of stub notes; without them the links are read from the bodies. The "about" text is
/// matched against the summary, path, anchors and body: a stub's body is its title line only.
pub fn bulletin_entries(
    notes: &[MemoryNote],
    facts: Option<&[GraphNote]>,
    filter: &BulletinFilter,
) -> Vec<BulletinEntry> {
    let agent_filter = filter
        .agent
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_ascii_lowercase);
    let outcome_filter = filter
        .outcome
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_ascii_lowercase);
    let about_raw = filter.about.trim();
    let about_lower = about_raw.to_ascii_lowercase();
    let links_index = (!about_raw.is_empty()).then(|| ResolveIndex::new(notes));
    let about_target = links_index
        .as_ref()
        .and_then(|index| index.resolve(about_raw));

    let mut entries: Vec<BulletinEntry> = notes
        .iter()
        .enumerate()
        .filter(|(_, note)| is_session_note(note))
        .map(|(index, note)| (note, bulletin_entry(index, note)))
        .filter(|(note, entry)| {
            if let Some(wanted) = &agent_filter {
                let matches_agent = entry.agent.eq_ignore_ascii_case(wanted)
                    || note
                        .note
                        .field("agent")
                        .is_some_and(|value| value.eq_ignore_ascii_case(wanted))
                    || note
                        .note
                        .field("account")
                        .is_some_and(|value| value.eq_ignore_ascii_case(wanted))
                    || note
                        .note
                        .field("leader")
                        .is_some_and(|value| value.eq_ignore_ascii_case(wanted));
                if !matches_agent {
                    return false;
                }
            }
            if let Some(wanted) = &outcome_filter
                && !entry.outcome.eq_ignore_ascii_case(wanted)
            {
                return false;
            }
            if !about_lower.is_empty() {
                let text_match = entry.summary.to_ascii_lowercase().contains(&about_lower)
                    || entry.path.to_ascii_lowercase().contains(&about_lower)
                    || note.note.body.to_ascii_lowercase().contains(&about_lower)
                    || note
                        .note
                        .paths()
                        .iter()
                        .any(|path| path.to_ascii_lowercase().contains(&about_lower));
                let link_match = about_target.is_some_and(|target| {
                    let links = match facts.and_then(|facts| facts.get(entry.index)) {
                        Some(fact) => fact.links.clone(),
                        None => note.note.links(),
                    };
                    links.iter().any(|link| {
                        links_index.as_ref().and_then(|index| index.resolve(link)) == Some(target)
                    })
                });
                if !text_match && !link_match {
                    return false;
                }
            }
            true
        })
        .map(|(_, entry)| entry)
        .collect();
    entries.sort_by(|a, b| b.sort_key.cmp(&a.sort_key));
    entries
}

/// The search over full notes, bodies included: the reference the streamed search
/// (`note_body`) is tested against.
#[cfg(test)]
pub fn search(notes: &[MemoryNote], query: &str) -> Vec<usize> {
    let query = query.trim().to_lowercase();
    notes
        .iter()
        .enumerate()
        .filter(|(_, note)| {
            query.is_empty()
                || note.path.to_lowercase().contains(&query)
                || note
                    .note
                    .summary()
                    .is_some_and(|summary| summary.to_lowercase().contains(&query))
                || note.note.body.to_lowercase().contains(&query)
        })
        .map(|(index, _)| index)
        .collect()
}

pub(super) fn md_stem(path: &str) -> &str {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.strip_suffix(".md").unwrap_or(name)
}

/// A link target without its `|alias` / `#heading`, `./` and the `\` of a table's `\|`.
pub(super) fn link_target(target: &str) -> Option<&str> {
    let target = target
        .split(['|', '#'])
        .next()
        .unwrap_or_default()
        .trim()
        .trim_end_matches('\\')
        .trim()
        .trim_start_matches("./");
    (!target.is_empty()).then_some(target)
}

/// [`ResolveIndex`] built for one link: for tests only.
#[cfg(test)]
pub fn resolve_link(notes: &[MemoryNote], target: &str) -> Option<usize> {
    ResolveIndex::new(notes).resolve(target)
}

/// The plain O(n²·L) backlinks, kept as the reference the cached index is tested against.
#[cfg(test)]
pub fn backlinks(notes: &[MemoryNote], path: &str) -> Vec<usize> {
    let index = ResolveIndex::new(notes);
    notes
        .iter()
        .enumerate()
        .filter(|(_, note)| {
            note.note.links().iter().any(|target| {
                index
                    .resolve(target)
                    .is_some_and(|target| notes[target].path == path)
            })
        })
        .map(|(index, _)| index)
        .collect()
}

/// The folder a note lives in: the first segment of its path, or `other` at the root.
pub fn note_folder(path: &str) -> &str {
    match path.split_once('/') {
        Some((folder, _)) if !folder.is_empty() => folder,
        _ => "other",
    }
}

/// A note's display title: its summary, else its first non-empty line, else its file name.
pub fn note_title(note: &MemoryNote) -> String {
    note.note
        .summary()
        .map(str::to_owned)
        .or_else(|| {
            note.note
                .body
                .lines()
                .map(|line| line.trim().trim_start_matches('#').trim())
                .find(|line| !line.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| {
            Path::new(&note.path)
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or(&note.path)
                .to_owned()
        })
}

pub fn is_faded(note: &MemoryNote) -> bool {
    if is_wiki(&note.path) {
        return false;
    }
    matches!(note.state, Staleness::MaybeOutdated | Staleness::AnchorLost)
        || matches!(
            note.note.status(),
            Some("wrong" | "outdated" | "superseded" | "closed" | "done" | "dropped")
        )
}

pub fn is_thick_border(note: &MemoryNote) -> bool {
    matches!(note.note.note_type(), Some("trap" | "rule"))
}

/// Tagged `rebuild` in the note's `tags` list (case-insensitive); `writer` plays no part.
pub fn is_rebuilt(note: &MemoryNote) -> bool {
    note.note
        .list("tags")
        .iter()
        .any(|tag| tag.trim().eq_ignore_ascii_case("rebuild"))
}

/// Every resolved link as `(source, target)`, once each, in note and link order.
pub fn graph_edges<N: GraphFacts>(notes: &[N]) -> Vec<(usize, usize)> {
    let index = ResolveIndex::new(notes);
    let mut seen = HashSet::new();
    let mut edges = Vec::new();
    for (source, note) in notes.iter().enumerate() {
        for target in note.links() {
            if let Some(target) = index.resolve(&target)
                && seen.insert((source, target))
            {
                edges.push((source, target));
            }
        }
    }
    edges
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::state::graph_prepare::CardLimits;
    use roomia_core::vault::note::Note;

    fn note(path: &str, body: &str, front: &str) -> MemoryNote {
        MemoryNote {
            path: path.into(),
            note: Note::parse(&format!("---\n{front}\n---\n{body}")),
            state: Staleness::Fresh,
        }
    }

    #[test]
    fn vault_result_follows_completion_order_and_clears_on_room_change() {
        let mut tab = MemoryTab::default();
        tab.show_room(Path::new("/room-a"));
        assert!(tab.vault_result.is_none());

        tab.note_review.open();
        tab.note_review.planned(Err("Review plan failed".into()));
        tab.record_vault_result(VaultResultKind::Review);
        let result = tab.vault_result.as_ref().unwrap();
        assert_eq!(result.kind, VaultResultKind::Review);
        assert_eq!(result.text, "Review plan failed");
        assert!(result.failed);

        tab.page_rebuild.start();
        tab.page_rebuild
            .finish(Ok(roomia_core::vault::RebuildReport {
                days: 2,
                agents: 1,
                committed: true,
            }));
        tab.record_vault_result(VaultResultKind::Rebuild);
        let result = tab.vault_result.as_ref().unwrap();
        assert_eq!(result.kind, VaultResultKind::Rebuild);
        assert_eq!(result.text, "Rebuilt 2 day pages and 1 agent pages");
        assert!(!result.failed);

        tab.note_refresh.open();
        tab.record_vault_result(VaultResultKind::Refresh);
        assert_eq!(
            tab.vault_result.as_ref().unwrap().kind,
            VaultResultKind::Rebuild
        );
        tab.note_refresh.planned(Err("Refresh plan failed".into()));
        tab.record_vault_result(VaultResultKind::Refresh);
        assert_eq!(
            tab.vault_result.as_ref().unwrap().kind,
            VaultResultKind::Refresh
        );
        tab.show_room(Path::new("/room-b"));
        assert!(tab.vault_result.is_none());
    }

    #[test]
    fn graph_writers_are_memoized_per_generation() {
        let room = Path::new("/tmp/room-writers-memo");
        let mut tab = MemoryTab::default();
        tab.show_room(room);
        tab.set_snapshot(
            room,
            Ok(snapshot(vec![
                note("a.md", "", "writer: zed"),
                note("b.md", "", "writer:  amy "),
                note("c.md", "", "writer: zed"),
                note("d.md", "", "writer: "),
            ])),
        );
        tab.settle_graph();
        let first = tab.graph_writers();
        assert_eq!(*first, ["amy", "zed"]);
        assert!(
            Arc::ptr_eq(&first, &tab.graph_writers()),
            "same generation: the cached value"
        );
        tab.set_snapshot(room, Ok(snapshot(vec![note("a.md", "", "writer: bob")])));
        tab.settle_graph();
        let second = tab.graph_writers();
        assert!(!Arc::ptr_eq(&first, &second), "a new generation rebuilds");
        assert_eq!(*second, ["bob"]);
    }

    #[test]
    fn auto_density_follows_measured_frames_and_a_chosen_level_ignores_them() {
        let mut graph = GraphState::default();
        assert_eq!(graph.effective_density(), Density::High);
        for _ in 0..29 {
            graph.frame_ms.set(30.0);
            graph.take_frame_time();
        }
        assert_eq!(graph.effective_density(), Density::High);
        graph.frame_ms.set(30.0);
        graph.take_frame_time();
        assert_eq!(graph.effective_density(), Density::Medium);
        assert_eq!(graph.budget(), budget(Density::Medium));
        // A taken measurement is not counted twice.
        graph.take_frame_time();
        assert_eq!(graph.frame_ms.get(), 0.0);
        // A chosen level is used as is and never reports Auto.
        graph.set_density(Density::Max);
        for _ in 0..100 {
            graph.density_frame(40.0);
        }
        assert_eq!(graph.effective_density(), Density::Max);
        graph.set_density(Density::Auto);
        assert_ne!(graph.effective_density(), Density::Auto);
    }

    #[test]
    fn resolves_wikilinks_and_builds_backlinks_and_search_results() {
        let notes = vec![
            note(
                "knowledge/merge.md",
                "[[decisions/locking|locking]]",
                "summary: Merge locking",
            ),
            note("decisions/locking.md", "A rule", "type: rule"),
            note("user/scratch.md", "nothing", ""),
        ];
        assert_eq!(resolve_link(&notes, "decisions/locking|locking"), Some(1));
        assert_eq!(backlinks(&notes, "decisions/locking.md"), [0]);
        assert_eq!(search(&notes, "merge lock"), [0]);
        assert_eq!(search(&notes, "nothing"), [2]);
    }

    #[test]
    fn graph_positions_and_folder_colours_are_stable() {
        let notes = vec![
            note("knowledge/a.md", "[[decisions/b]]", "writer: one"),
            note("decisions/b.md", "", "writer: two"),
            note("log/today.md", "", ""),
        ];
        assert_eq!(graph_edges(&notes), [(0, 1)]);
        let colors = crate::theme::Theme::default().colors;
        // The colour follows the folder, whoever wrote the note.
        assert_eq!(note_folder("knowledge/a.md"), "knowledge");
        assert_eq!(note_folder("Start.md"), "other");
        assert_ne!(
            colors.folder_color(note_folder(&notes[0].path)),
            colors.folder_color(note_folder(&notes[1].path))
        );
        let mut graph = GraphState::default();
        graph.set_notes(&notes, &[]);
        assert_eq!(graph.folders, ["decisions", "knowledge", "log"]);
        assert_eq!(&*graph.info[0].folder, "knowledge");
    }

    #[test]
    fn indexed_edges_resolve_like_resolve_link() {
        let mut notes = synthetic_notes(300, 4);
        notes.push(note(
            "user/dup.md",
            "[[Dup]] [[knowledge/n-1]] [[nothing]]",
            "",
        ));
        notes.push(note("open/dup.md", "", "summary: Dup"));
        let mut slow = Vec::new();
        for (source, note) in notes.iter().enumerate() {
            for target in note.note.links() {
                if let Some(target) = resolve_link(&notes, &target)
                    && !slow.contains(&(source, target))
                {
                    slow.push((source, target));
                }
            }
        }
        assert!(slow.len() > 300);
        assert_eq!(graph_edges(&notes), slow);
    }

    #[test]
    fn graph_state_counts_links_marks_recent_notes_and_finds_nodes() {
        let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
        let notes = vec![
            note("knowledge/a.md", "[[decisions/b]] [[c]]", "writer: one"),
            note(
                "decisions/b.md",
                "[[knowledge/a]]",
                &format!("created: {today}"),
            ),
            note("elsewhere/c.md", "", "created: 2001-01-01"),
        ];
        let mut graph = GraphState::default();
        graph.set_notes(&notes, &[]);
        assert_eq!(graph.edges, [(0, 1), (0, 2), (1, 0)]);
        assert_eq!(graph.degree, [3, 2, 1]);
        assert_eq!(graph.neighbours, [vec![1, 2], vec![0], vec![0]]);
        assert_eq!(
            graph.groups,
            [
                folder_group("knowledge/a.md"),
                folder_group("decisions/b.md"),
                FOLDERS.len()
            ]
        );
        assert_eq!(graph.recent, [false, true, false]);
        // The graph lives on a biome map with one region per folder with notes.
        let map = graph.map().expect("a graph with notes has a map");
        assert_eq!(map.regions.len(), 3);
        assert_eq!(graph.input.regions.len(), 3);
        for (node, path) in ["knowledge/a.md", "decisions/b.md", "elsewhere/c.md"]
            .iter()
            .enumerate()
        {
            let region = &map.regions[graph.input.regions[node] as usize];
            assert_eq!(region.name, note_folder(path));
        }
        graph.hover = Some(2);
        assert!(graph.lit(0) && graph.lit(2) && !graph.lit(1));
        // Nothing is placed until the physics has published positions for these notes.
        assert!(graph.positions().is_empty());
        assert_eq!(graph.node_at([0.0, 0.0]), None);
        assert_eq!(graph.importance.score.len(), 3);
        // The size follows importance, not links: the decision note outranks the others.
        assert!(graph.radius(1) >= graph.radius(2));
        assert_eq!(screen_radius(4.0, 0.0001), 1.6);
        assert_eq!(screen_radius(18.0, 100.0), 30.0);
    }

    fn entry_vault(with_index: Option<(&str, &str)>) -> Vec<MemoryNote> {
        let mut notes = Vec::new();
        if let Some((path, front)) = with_index {
            let links: Vec<String> = (0..200)
                .map(|i| format!("[[{}/n{i}]]", ["knowledge", "decisions", "log"][i % 3]))
                .collect();
            notes.push(note(path, &links.join(" "), front));
        }
        for i in 0..200 {
            let link = if i > 0 {
                format!(
                    "[[{}/n{}]]",
                    ["knowledge", "decisions", "log"][(i - 1) % 3],
                    i - 1
                )
            } else {
                String::new()
            };
            notes.push(note(
                &format!("{}/n{i}.md", ["knowledge", "decisions", "log"][i % 3]),
                &link,
                "",
            ));
        }
        notes
    }

    #[test]
    fn entry_pages_are_left_out_of_edges_and_importance() {
        let plain = entry_vault(None);
        let mut base = GraphState::default();
        base.set_notes(&plain, &[]);
        for (path, front) in [
            ("index.md", ""),
            ("Start.md", ""),
            ("INDEX.md", ""),
            ("knowledge/home.md", "type: index"),
            ("knowledge/home.md", "entry: true"),
        ] {
            let notes = entry_vault(Some((path, front)));
            let mut graph = GraphState::default();
            graph.set_notes(&notes, &[]);
            // Same links (shifted by the one extra node), none touching the entry page.
            let shifted: Vec<(usize, usize)> =
                base.edges.iter().map(|&(a, b)| (a + 1, b + 1)).collect();
            assert_eq!(graph.edges, shifted, "{path} {front}");
            assert_eq!(graph.input.edges, shifted);
            assert!(graph.input.center[0]);
            // Importance of everything else is as without the page, which ranks last.
            assert_eq!(&graph.importance.score[1..], &base.importance.score[..]);
            assert_eq!(graph.importance.rank_of(0), 200);
            for i in 0..200 {
                assert_eq!(graph.importance.rank_of(i + 1), base.importance.rank_of(i));
            }
            assert_eq!(world_radius(graph.importance.score_of(0)), WORLD_RADIUS.0);
            assert_eq!(graph.degree[0], 0);
        }
        // Not entries: a nested index.md links count as usual.
        let notes = entry_vault(Some(("concepts/index.md", "")));
        let mut graph = GraphState::default();
        graph.set_notes(&notes, &[]);
        assert!(!graph.entry[0]);
        assert_eq!(graph.edges.len(), base.edges.len() + 200);
    }

    #[test]
    fn an_entry_page_is_still_a_clickable_node() {
        let notes = entry_vault(Some(("index.md", "")));
        let mut graph = GraphState {
            lens: Lens::OFF,
            ..GraphState::default()
        };
        graph.set_notes(&notes, &[]);
        graph.viewport.set(Viewport {
            origin: [0.0, 0.0],
            size: [800.0, 600.0],
        });
        graph.show();
        let deadline = Instant::now() + std::time::Duration::from_secs(30);
        while graph.advance(Instant::now()) {
            assert!(Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        assert_eq!(graph.positions().len(), 201);
        let screen = graph.camera.to_screen(graph.positions()[0]);
        assert!(graph.node_at(screen).is_some());
        assert_eq!(graph.node_at(screen), Some(0));
        graph.hide();
    }

    #[test]
    fn fit_all_at_rest_brings_the_shown_notes_back_on_screen() {
        let notes = synthetic_notes(40, 2);
        let mut graph = GraphState::default();
        graph.set_notes(&notes, &[]);
        // A new room's default filter: a few notes shown, most hidden.
        graph.set_visible_mask((0..40).map(|node| node < 3).collect());
        graph.viewport.set(Viewport {
            origin: [0.0, 0.0],
            size: [800.0, 600.0],
        });
        graph.show();
        let settle = |graph: &mut GraphState| {
            let deadline = Instant::now() + std::time::Duration::from_secs(20);
            while graph.advance(Instant::now()) {
                assert!(Instant::now() < deadline, "never settled");
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
        };
        settle(&mut graph);
        graph.camera.pan_by([50_000.0, 0.0]);
        settle(&mut graph);
        graph.camera.fit();
        assert!(
            graph.advance(Instant::now()),
            "\"Fit all\" asked for no frame"
        );
        std::thread::sleep(std::time::Duration::from_millis(15));
        settle(&mut graph);
        for node in 0..3 {
            let at = graph.camera.to_screen(graph.positions()[node]);
            assert!(
                (0.0..=800.0).contains(&at[0]) && (0.0..=600.0).contains(&at[1]),
                "note {node} is off screen at {at:?}"
            );
        }
        // The hidden notes take no part in the framing.
        let shown = &graph.positions()[..3];
        let lens = graph.lens;
        let (center, _) = graph.camera.fit_for(shown, FIT_MARGIN, lens).unwrap();
        let at = graph.camera.to_screen(center);
        assert!((at[0] - 400.0).abs() < 1.0 && (at[1] - 300.0).abs() < 1.0);
    }

    #[test]
    fn the_graph_physics_starts_when_shown_and_publishes_positions() {
        let notes = synthetic_notes(40, 2);
        let mut graph = GraphState {
            lens: Lens::OFF,
            ..GraphState::default()
        };
        graph.set_notes(&notes, &[]);
        graph.viewport.set(Viewport {
            origin: [0.0, 0.0],
            size: [800.0, 600.0],
        });
        graph.show();
        let deadline = Instant::now() + std::time::Duration::from_secs(20);
        while graph.advance(Instant::now()) {
            assert!(Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        assert_eq!(graph.positions().len(), 40);
        assert!(!graph.awake());
        // Each placed node is found where it is drawn.
        let world = graph.positions()[7];
        let screen = graph.camera.to_screen(world);
        assert_eq!(graph.node_at(screen), Some(7));
        // With the lens on, a node is found where the lens draws it, for every node.
        graph.lens = Lens { d: 0.6 };
        for index in 0..40 {
            let seen = graph.to_screen(graph.positions()[index]);
            let found = graph.node_at(seen).expect("a node under its own centre");
            let there = graph.to_screen(graph.positions()[found]);
            assert!(
                found == index
                    || (there[0] - seen[0]).hypot(there[1] - seen[1]) <= graph.radius(found) + 4.0
            );
            let back = graph.to_world(seen);
            let world = graph.positions()[index];
            assert!((back[0] - world[0]).abs() < 0.05 && (back[1] - world[1]).abs() < 0.05);
        }
        graph.hide();
        assert!(!graph.awake());
    }

    #[test]
    fn a_pan_keeps_the_grabbed_point_under_the_pointer_through_the_lens() {
        let lens = Lens { d: 0.6 };
        let mut camera = Camera::default();
        camera.viewport = [1200.0, 800.0];
        camera.zoom = 1.7;
        camera.center = [30.0, -12.0];
        let vp = camera.viewport;
        let mut last = [980.0, 150.0];
        let grabbed = camera.to_world(lens.inverse(vp, last));
        for at in [[960.0, 190.0], [700.0, 420.0], [300.0, 700.0], [20.0, 30.0]] {
            let delta = {
                let (from, to) = (lens.inverse(vp, last), lens.inverse(vp, at));
                [to[0] - from[0], to[1] - from[1]]
            };
            camera.pan_by(delta);
            let under = lens.forward(vp, camera.to_screen(grabbed));
            assert!((under[0] - at[0]).abs() < 0.01 && (under[1] - at[1]).abs() < 0.01);
            last = at;
        }
    }

    /// `n` notes spread over the folders, each linking to a few earlier ones. Built in memory
    /// for tests and timings; nothing is written to a vault.
    pub(crate) fn synthetic_notes(n: usize, seed: u64) -> Vec<MemoryNote> {
        synthetic_notes_named(n, seed, |index| format!("n-{index}"))
    }

    /// Like [`synthetic_notes`], with names as long and varied as real ones ("Graph labels
    /// fade 412"), for timing text.
    pub(crate) fn synthetic_notes_worded(n: usize, seed: u64) -> Vec<MemoryNote> {
        const WORDS: [&str; 24] = [
            "Graph",
            "labels",
            "fade",
            "Memory",
            "tab",
            "vault",
            "crash",
            "report",
            "Leader",
            "keeps",
            "going",
            "plan",
            "sidebar",
            "preview",
            "quota",
            "refresh",
            "Job",
            "merge",
            "approvals",
            "terminal",
            "Zoom",
            "physics",
            "sleep",
            "budget",
        ];
        synthetic_notes_named(n, seed, |index| {
            let mut words = Vec::new();
            let mut rest = index.wrapping_mul(2_654_435_761);
            for _ in 0..3 + index % 3 {
                words.push(WORDS[rest % WORDS.len()]);
                rest /= WORDS.len();
                rest += index;
            }
            format!("{} {index}", words.join(" "))
        })
    }

    fn synthetic_notes_named(
        n: usize,
        seed: u64,
        name: impl Fn(usize) -> String,
    ) -> Vec<MemoryNote> {
        let mut state = seed;
        let mut next = move |below: usize| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((state >> 33) as usize) % below.max(1)
        };
        let path = |index: usize| format!("{}/{}", FOLDERS[index % 4], name(index));
        (0..n)
            .map(|index| {
                let links: Vec<String> = if index == 0 {
                    Vec::new()
                } else {
                    (0..1 + next(3))
                        .map(|_| format!("[[{}]]", path(next(index))))
                        .collect()
                };
                let writer = ["one", "two", "three", "roomia"][next(4)];
                note(
                    &format!("{}.md", path(index)),
                    &links.join(" "),
                    &format!("writer: {writer}"),
                )
            })
            .collect()
    }

    /// The folders of a realistic vault and each one's share of the notes, in percent.
    /// `other` is the vault root's loose notes.
    pub(crate) const REALISTIC_MIX: [(&str, u32); 9] = [
        ("files", 45),
        ("concepts", 15),
        ("sessions", 12),
        ("decisions", 8),
        ("open", 6),
        ("rules", 5),
        ("traps", 4),
        ("bulletin", 3),
        ("other", 2),
    ];

    /// The folder (an index into [`REALISTIC_MIX`]) of each of `n` notes of a realistic
    /// vault: the [`REALISTIC_MIX`] shares by largest remainder, then a seeded shuffle.
    /// Deterministic in `seed`.
    pub(crate) fn realistic_folders(n: usize, seed: u64) -> Vec<usize> {
        let mut state = seed;
        let mut next = move |below: usize| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((state >> 33) as usize) % below.max(1)
        };
        let total: usize = REALISTIC_MIX.iter().map(|&(_, share)| share as usize).sum();
        let mut counts: Vec<usize> = REALISTIC_MIX
            .iter()
            .map(|&(_, share)| n * share as usize / total)
            .collect();
        let mut rest = n - counts.iter().sum::<usize>();
        // The leftover notes go to the largest remainders, ties to the earlier folder.
        let mut by_remainder: Vec<usize> = (0..REALISTIC_MIX.len()).collect();
        by_remainder
            .sort_by_key(|&folder| std::cmp::Reverse(n * REALISTIC_MIX[folder].1 as usize % total));
        for &folder in &by_remainder {
            if rest == 0 {
                break;
            }
            counts[folder] += 1;
            rest -= 1;
        }
        let mut folders = Vec::with_capacity(n);
        for (folder, &count) in counts.iter().enumerate() {
            folders.extend(std::iter::repeat_n(folder, count));
        }
        for index in (1..n).rev() {
            folders.swap(index, next(index + 1));
        }
        folders
    }

    /// `n` notes of a vault shaped like a real one: the [`REALISTIC_MIX`] folder skew, a few
    /// hub notes most links point at, mostly one to four links per note (mostly inside the
    /// note's own folder, more outward for sessions), and an `index.md` entry page up front.
    /// Deterministic in `seed`; built in memory for tests and timings.
    pub(crate) fn realistic_vault(n: usize, seed: u64) -> Vec<MemoryNote> {
        if n == 0 {
            return Vec::new();
        }
        let mut state = seed ^ 0x5eed_5eed;
        let mut next = move |below: usize| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((state >> 33) as usize) % below.max(1)
        };
        const SLUGS: [&str; 12] = [
            "graph", "vault", "merge", "quota", "leader", "note", "plan", "job", "theme", "room",
            "card", "index",
        ];
        // Note 0 is the entry page; the rest take the folder mix.
        let folders = realistic_folders(n - 1, seed);
        let mut by_folder: Vec<Vec<usize>> = vec![Vec::new(); REALISTIC_MIX.len()];
        let mut paths: Vec<String> = Vec::with_capacity(n);
        paths.push("index.md".to_owned());
        for (slot, &folder) in folders.iter().enumerate() {
            let index = slot + 1;
            by_folder[folder].push(index);
            let name = format!("{}-{slot}", SLUGS[next(SLUGS.len())]);
            paths.push(match REALISTIC_MIX[folder].0 {
                "other" => format!("{name}.md"),
                folder => format!("{folder}/{name}.md"),
            });
        }
        // A few hubs spread through the vault; most links point at them.
        let hub_count = ((n - 1) / 400).clamp(4, 16).min(n - 1);
        let hubs: Vec<usize> = (0..hub_count)
            .map(|hub| 1 + hub * (n - 1) / hub_count)
            .collect();
        // The entry page links across the vault; the graph leaves its edges out.
        let entry_links = if n > 1 { (n / 200).clamp(8, 40) } else { 0 };
        let entry_targets: Vec<usize> = (0..entry_links)
            .map(|k| 1 + k * (n - 1) / entry_links)
            .collect();
        (0..n)
            .map(|index| {
                let path = paths[index].clone();
                let mut front = String::new();
                let targets: Vec<usize> = if index == 0 {
                    front.push_str("type: index\n");
                    entry_targets.clone()
                } else {
                    let folder = folders[index - 1];
                    let name = REALISTIC_MIX[folder].0;
                    let kind = match name {
                        "files" => "file",
                        "concepts" => "concept",
                        "decisions" => "decision",
                        "rules" => "rule",
                        "traps" => "trap",
                        "sessions" => "session",
                        "bulletin" => "log",
                        "open" => "problem",
                        _ => "",
                    };
                    if !kind.is_empty() {
                        front.push_str(&format!("type: {kind}\n"));
                    }
                    let created = if name == "sessions" {
                        format!("2026-12-{:02}", 1 + index % 8)
                    } else {
                        format!("2025-{:02}-{:02}", 1 + index % 12, 1 + index * 7 % 28)
                    };
                    front.push_str(&format!(
                        "summary: {name} note {index}\ncreated: {created}\n"
                    ));
                    if index % 53 == 0 {
                        front.push_str("tags: [rebuild]\n");
                    }
                    // Most notes link one to four others; sessions point outward more.
                    let count = if next(100) < 10 { 0 } else { 1 + next(4) };
                    let (intra, hub) = if name == "sessions" {
                        (35, 80)
                    } else {
                        (55, 85)
                    };
                    let mut picked: Vec<usize> = Vec::new();
                    for _ in 0..count {
                        let roll = next(100);
                        let target = if roll < intra {
                            let list = &by_folder[folder];
                            list[next(list.len())]
                        } else if roll < hub {
                            hubs[next(hubs.len())]
                        } else {
                            1 + next(n - 1)
                        };
                        if target != index && !picked.contains(&target) {
                            picked.push(target);
                        }
                    }
                    picked
                };
                let links: Vec<String> = targets
                    .iter()
                    .map(|&target| format!("[[{}]]", paths[target].trim_end_matches(".md")))
                    .collect();
                note(&path, &links.join(" "), front.trim_end())
            })
            .collect()
    }

    /// Writes `realistic_vault(n, 11)` as markdown files under
    /// `/var/tmp/roomia-bench-vaults/<n>/` (replacing what an earlier run left there) and prints
    /// the path, so the vault can be opened in the app by hand.
    fn write_bench_vault(n: usize) {
        let root = std::path::Path::new("/var/tmp/roomia-bench-vaults").join(n.to_string());
        if root.exists() {
            std::fs::remove_dir_all(&root).unwrap();
        }
        for memory_note in realistic_vault(n, 11) {
            let file = root.join(&memory_note.path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, memory_note.note.render()).unwrap();
        }
        println!("bench vault, {n} notes: {}", root.display());
    }

    #[test]
    #[ignore = "writes /var/tmp/roomia-bench-vaults/5000; run by hand with --ignored"]
    fn write_bench_vault_5k() {
        write_bench_vault(5_000);
    }

    #[test]
    #[ignore = "writes /var/tmp/roomia-bench-vaults/25000; run by hand with --ignored"]
    fn write_bench_vault_25k() {
        write_bench_vault(25_000);
    }

    #[test]
    #[ignore = "writes /var/tmp/roomia-bench-vaults/50000; run by hand with --ignored"]
    fn write_bench_vault_50k() {
        write_bench_vault(50_000);
    }

    #[test]
    #[ignore = "writes /var/tmp/roomia-bench-vaults/100000; run by hand with --ignored"]
    fn write_bench_vault_100k() {
        write_bench_vault(100_000);
    }

    #[test]
    fn realistic_vault_has_skewed_folders_and_is_deterministic() {
        let vault = realistic_vault(5_000, 11);
        assert_eq!(vault, realistic_vault(5_000, 11));
        assert_eq!(vault.len(), 5_000);
        assert_eq!(vault[0].path, "index.md");
        let mut folders: HashMap<&str, usize> = HashMap::new();
        for note in &vault {
            *folders.entry(note_folder(&note.path)).or_default() += 1;
        }
        let share = |name: &str| folders.get(name).copied().unwrap_or(0) as f64 / 4_999.0;
        for (name, (low, high)) in [
            ("files", (0.42, 0.48)),
            ("concepts", (0.13, 0.17)),
            ("sessions", (0.10, 0.14)),
            ("decisions", (0.06, 0.10)),
            ("open", (0.04, 0.08)),
            ("rules", (0.03, 0.07)),
            ("traps", (0.02, 0.06)),
            ("bulletin", (0.01, 0.05)),
            ("other", (0.005, 0.035)),
        ] {
            let share = share(name);
            assert!(
                (low..=high).contains(&share),
                "{name}: {share:.3} of the vault"
            );
        }
        // The vault prepares cleanly, entry links stay out, and the hubs collect backlinks.
        let mut graph = GraphState::default();
        graph.set_notes(&vault, &[]);
        assert_eq!(graph.len(), 5_000);
        assert_eq!(graph.map().map(|map| map.regions.len()), Some(9));
        assert!(graph.entry[0]);
        assert!(
            graph.edges.iter().all(|&(from, to)| from != 0 && to != 0),
            "the entry page's links are not edges"
        );
        let linked = graph.degree.iter().filter(|&&degree| degree > 0).count();
        assert!(linked > 4_000, "most notes have links: {linked}");
        let hubs = graph.degree.iter().max().copied().unwrap_or(0);
        assert!(hubs > 50, "a hub collects backlinks, max degree {hubs}");
    }

    #[test]
    fn the_vault_card_mode_switches_and_survives_a_room_change() {
        let mut tab = MemoryTab::default();
        assert_eq!(tab.preview, VaultPreview::Graph);
        tab.cycle_preview();
        assert_eq!(tab.preview, VaultPreview::LastNote);
        tab.show_room(Path::new("/tmp/other-room"));
        assert_eq!(tab.preview, VaultPreview::LastNote);
        tab.cycle_preview();
        assert_eq!(tab.preview, VaultPreview::Graph);
        // The card never runs the physics, in any mode.
        assert!(tab.sync_preview(false).is_none());
        tab.cycle_preview();
        assert!(tab.sync_preview(true).is_none());
        assert!(!tab.graph.has_runner());
    }

    #[test]
    fn the_last_note_is_the_newest_stamped_one() {
        let notes = vec![
            note("a.md", "", "created: 2026-12-01"),
            note("b.md", "", "created: 2026-11-01\nchecked: 2026-12-07"),
            note("c.md", "", ""),
        ];
        assert_eq!(newest_note(&notes).map(|n| n.path.as_str()), Some("b.md"));
        assert!(newest_note(&notes[2..]).is_none());
    }

    #[test]
    fn identifies_faded_notes_and_thick_border_types() {
        let mut outdated = note("knowledge/trap.md", "", "type: trap\nstatus: outdated");
        outdated.state = Staleness::MaybeOutdated;
        assert!(is_faded(&outdated));
        assert!(is_thick_border(&outdated));
    }

    #[test]
    fn rebuild_comes_from_the_tag_not_the_writer() {
        assert!(is_rebuilt(&note("knowledge/a.md", "", "tags: [ Rebuild ]")));
        assert!(!is_rebuilt(&note("knowledge/b.md", "", "writer: rebuild")));
        assert!(!is_rebuilt(&note("knowledge/c.md", "", "")));
    }

    #[test]
    fn closing_a_new_note_before_saving_hands_back_its_path() {
        let mut tab = MemoryTab::default();
        tab.open_new_note("user/note-1.md".into(), String::new());
        assert_eq!(tab.close_editor().as_deref(), Some("user/note-1.md"));
        assert!(tab.editor.is_none());

        tab.open_new_note("user/note-2.md".into(), String::new());
        tab.finish_save(Ok(()));
        assert_eq!(tab.close_editor(), None);

        tab.begin_edit("user/old.md".into(), "text".into(), false);
        assert_eq!(tab.close_editor(), None);
    }

    fn snapshot(notes: Vec<MemoryNote>) -> Snapshot {
        Snapshot::new(PathBuf::from("/tmp/vault"), notes, false, Vec::new(), 0)
    }

    /// A vault with long bodies and every kind of link the graph resolves: by path, by stem,
    /// by alias and by summary, plus entry pages, tags, statuses and dates.
    fn lite_vault(n: usize) -> Vec<MemoryNote> {
        let mut state = 0xfeed_u64;
        let mut next = move |below: usize| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((state >> 33) as usize) % below.max(1)
        };
        let folders = [
            "files",
            "concepts",
            "sessions",
            "decisions",
            "traps",
            "rules",
        ];
        let path = |i: usize| format!("{}/n-{i}", folders[i % folders.len()]);
        (0..n)
            .map(|i| {
                let mut front = format!("summary: Note number {i}\naliases: [alias-{i}]\n");
                match i % 7 {
                    0 => front.push_str("status: done\n"),
                    1 => front.push_str("tags: [Rebuild, x]\n"),
                    2 => front.push_str(&format!("created: {}\n", chrono::Utc::now().date_naive())),
                    3 => front.push_str("checked: 2020-01-01\ntype: decision\n"),
                    _ => {}
                }
                if i % 50 == 5 {
                    front.push_str("entry: true\n");
                }
                if i % 90 == 6 {
                    front.push_str("type: index\n");
                }
                let mut body = if i % 11 == 0 {
                    String::new()
                } else {
                    format!("# Title {i}\n")
                };
                for _ in 0..if i == 0 { 0 } else { 1 + next(4) } {
                    let target = next(i);
                    body.push_str(&match next(4) {
                        0 => format!("[[{}]] ", path(target)),
                        1 => format!("[[n-{target}|shown]] "),
                        2 => format!("[[alias-{target}]] "),
                        _ => format!("[[Note number {target}]] "),
                    });
                }
                body.push_str(&"lorem ipsum dolor sit amet ".repeat(80));
                let mut made = note(&format!("{}.md", path(i)), &body, &front);
                if i % 13 == 0 {
                    made.state = Staleness::MaybeOutdated;
                }
                made
            })
            .collect()
    }

    #[test]
    fn graph_built_from_lite_notes_matches_the_one_built_from_full_notes() {
        let notes = lite_vault(600);
        let lite = GraphNote::from_notes(&notes);
        let critical = vec!["rules/".to_owned()];
        let full = PreparedGraph::build(&notes, &critical, (0..notes.len()).collect(), 7);
        let from_lite = PreparedGraph::build(&lite, &critical, (0..notes.len()).collect(), 7);
        assert_eq!(graph_edges(&notes), graph_edges(&lite));
        assert!(!full.edges.is_empty());
        assert!(full.entry.iter().any(|&entry| entry));
        assert_eq!(full.indices, from_lite.indices);
        assert_eq!(full.entry, from_lite.entry);
        assert_eq!(full.edges, from_lite.edges);
        assert_eq!(full.degree, from_lite.degree);
        assert_eq!(*full.importance, *from_lite.importance);
        assert_eq!(full.neighbours, from_lite.neighbours);
        assert_eq!(full.groups, from_lite.groups);
        assert_eq!(full.recent, from_lite.recent);
        assert!(full.recent.iter().any(|&recent| recent));
        assert_eq!(format!("{:?}", full.info), format!("{:?}", from_lite.info));
        assert!(full.info.iter().any(|info| info.faded));
        assert!(full.info.iter().any(|info| info.rebuild));
        assert_eq!(full.folders, from_lite.folders);
        assert_eq!(full.incident, from_lite.incident);
        assert_eq!(full.by_path, from_lite.by_path);
        assert!(full.input.map.is_some());
        assert_eq!(*full.input, *from_lite.input);
    }

    /// Bytes the graph input holds per note before (the whole `MemoryNote` cloned: path, body and
    /// the frontmatter text) and after (`GraphNote`: path, title, links, aliases, summary, dates),
    /// on 50k notes with 2 KB bodies. Counts string payloads, not allocator overhead.
    /// `cargo test --release --manifest-path app/Cargo.toml graph_note_bytes -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn graph_note_bytes() {
        let notes = lite_vault(50_000);
        let full: usize = notes
            .iter()
            .map(|note| {
                std::mem::size_of::<MemoryNote>()
                    + note.path.len()
                    + note.note.body.len()
                    + note
                        .note
                        .frontmatter
                        .as_ref()
                        .map_or(0, |f| format!("{f:?}").len())
            })
            .sum();
        let lite = GraphNote::from_notes(&notes);
        let small: usize = lite
            .iter()
            .map(|note| {
                let text = |s: &Option<String>| s.as_ref().map_or(0, String::len);
                std::mem::size_of::<GraphNote>()
                    + note.path.len()
                    + text(&note.note_type)
                    + note.aliases.iter().map(|a| a.len() + 24).sum::<usize>()
                    + text(&note.summary)
                    + note.links.iter().map(|l| l.len() + 24).sum::<usize>()
                    + text(&note.created)
                    + text(&note.checked)
                    + note.title.len()
            })
            .sum();
        eprintln!(
            "graph_note_bytes n=50000: MemoryNote {} MB, GraphNote {} MB",
            full / 1_000_000,
            small / 1_000_000
        );
    }

    /// Prints `rows` as a table under `title`: the first `left` columns left-aligned, the rest
    /// right-aligned, each as wide as its widest cell. The benches use it so a run reads as one
    /// table (profile by size) instead of a wall of lines.
    pub(crate) fn print_table(title: &str, left: usize, header: &[&str], rows: &[Vec<String>]) {
        let mut widths: Vec<usize> = header.iter().map(|cell| cell.chars().count()).collect();
        for row in rows {
            for (width, cell) in widths.iter_mut().zip(row) {
                *width = (*width).max(cell.chars().count());
            }
        }
        let line = |cells: &mut dyn Iterator<Item = &str>| {
            let mut out = String::new();
            for (column, (cell, width)) in cells.zip(&widths).enumerate() {
                if column > 0 {
                    out.push_str("  ");
                }
                if column < left {
                    out.push_str(&format!("{cell:<width$}"));
                } else {
                    out.push_str(&format!("{cell:>width$}"));
                }
            }
            out
        };
        println!("\n== {title}");
        println!("{}", line(&mut header.iter().copied()));
        println!(
            "{}",
            "-".repeat(widths.iter().sum::<usize>() + 2 * widths.len().saturating_sub(1))
        );
        for row in rows {
            println!("{}", line(&mut row.iter().map(String::as_str)));
        }
    }

    /// Timing of what the UI thread pays for a vault read and a sessions toggle (`set_snapshot`,
    /// `apply_graph`, the toggle) next to what the background pays (`Snapshot::new`,
    /// `GraphJob::run`, the card's `PreviewJob`), on 5k, 25k and 50k mixed-folder notes.
    /// `set_snapshot` is O(1) (it swaps an `Arc`), so the snapshot is built before the timer
    /// starts: in the app `Snapshot::new` runs on the background executor (`memory_read::refresh`).
    /// The plan's target is `set_snapshot` <= 0.1 ms at every size.
    /// "UI total" is only those three calls: the view's `prepare_map_level`, which the UI thread
    /// also pays after an apply, is not in it (`t54_scale_check_5k_and_50k` times it).
    /// `cargo test --release --manifest-path app/roomia-app/Cargo.toml set_snapshot_sync_graph_cost -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn set_snapshot_sync_graph_cost() {
        const MIX: [&str; 20] = [
            "modules",
            "modules",
            "modules",
            "modules",
            "modules",
            "modules",
            "files",
            "files",
            "files",
            "files",
            "files",
            "files",
            "concepts",
            "concepts",
            "problems",
            "problems",
            "decisions",
            "decisions",
            "sessions",
            "sessions",
        ];
        let mut rows = Vec::new();
        for n in [5_000usize, 25_000, 50_000] {
            let mut state = 0x1234_5678_u64;
            let mut next = move |below: usize| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                ((state >> 33) as usize) % below.max(1)
            };
            let path = |i: usize| format!("{}/n-{i}", MIX[i % MIX.len()]);
            let notes: Vec<MemoryNote> = (0..n)
                .map(|i| {
                    let links: Vec<String> = if i == 0 {
                        Vec::new()
                    } else {
                        (0..3).map(|_| format!("[[{}]]", path(next(i)))).collect()
                    };
                    note(&format!("{}.md", path(i)), &links.join(" "), "writer: one")
                })
                .collect();
            let room = Path::new("/tmp/room");
            let mut tab = MemoryTab::default();
            tab.show_room(room);
            let ms = |at: Instant| at.elapsed().as_secs_f64() * 1e3;
            // Background work: renders and hashes every note and builds the backlinks.
            let start = Instant::now();
            let built_snapshot = snapshot(notes);
            let snapshot_new = ms(start);
            // The UI thread's part: swap the new read in.
            let start = Instant::now();
            assert!(tab.set_snapshot(room, Ok(built_snapshot)));
            let set = ms(start);
            let GraphStep::Start(job) = tab.next_graph_step(Instant::now()) else {
                panic!("a rebuild should start");
            };
            let start = Instant::now();
            let built = job.run();
            let prep = ms(start);
            let start = Instant::now();
            let retired = tab.apply_graph(built);
            let apply = ms(start);
            drop(retired);
            let start = Instant::now();
            tab.set_session_age(SessionAge::All);
            let toggle = ms(start);
            let preview = tab.graph.preview_job().expect("a card layout is wanted");
            let start = Instant::now();
            let layout = preview.run(CardLimits {
                point_limit: 4_000,
                point_edges: 12_000,
            });
            let card = ms(start);
            assert!(tab.graph.apply_preview(layout));
            rows.push(vec![
                n.to_string(),
                format!("{set:.3}"),
                format!("{apply:.3}"),
                format!("{toggle:.3}"),
                format!("{:.3}", set + apply + toggle),
                format!("{snapshot_new:.1}"),
                format!("{prep:.1}"),
                format!("{card:.1}"),
                if set <= 0.1 { "ok" } else { "OVER" }.to_owned(),
            ]);
        }
        print_table(
            "set_snapshot_sync_graph_cost (ms; UI thread = set_snapshot + apply_graph + filter, \
             background = Snapshot::new + GraphJob + card layout; target: set_snapshot <= 0.1)",
            1,
            &[
                "notes",
                "set_snapshot",
                "apply_graph",
                "filter",
                "UI total",
                "Snapshot::new",
                "GraphJob",
                "card layout",
                "set<=0.1",
            ],
            &rows,
        );
    }

    #[test]
    fn defaults_to_showing_logs_and_opens_on_start_md() {
        let mut tab = MemoryTab::default();
        assert!(tab.show_logs);
        assert_eq!(tab.graph_filter.sessions, SessionAge::None);
        assert!(!tab.graph_filter.bulletin);
        let room = Path::new("/tmp/room");
        tab.show_room(room);
        assert!(tab.show_logs);
        assert_eq!(tab.graph_filter.sessions, SessionAge::None);
        assert!(!tab.graph_filter.bulletin);

        let notes = vec![
            note("Start.md", "# Start", "type: map"),
            note("agents/claude2.md", "Agent", "type: agent"),
            note("files/a.rs.md", "File", "type: file"),
        ];
        assert!(tab.set_snapshot(room, Ok(snapshot(notes))));
        tab.settle_graph();
        assert_eq!(tab.selected_path(), Some("Start.md"));

        // When Start.md is absent, fall back to the first note.
        let mut no_start = MemoryTab::default();
        no_start.show_room(room);
        let other = vec![
            note("agents/claude2.md", "Agent", "type: agent"),
            note("files/a.rs.md", "File", "type: file"),
        ];
        assert!(no_start.set_snapshot(room, Ok(snapshot(other))));
        no_start.settle_graph();
        assert_eq!(no_start.selected_path(), Some("agents/claude2.md"));
    }

    #[test]
    fn graph_filter_controls_visibility_only_for_the_graph() {
        let mut tab = MemoryTab::default();
        let room = Path::new("/tmp/room");
        tab.show_room(room);
        let today = Utc::now().format("%Y-%m-%d").to_string();
        let notes = vec![
            note("Start.md", "Start", "type: map"),
            note("files/vault.rs.md", "Vault", "type: file"),
            note(
                &format!("sessions/{today}-job-ab12c.md"),
                "Done [[files/vault.rs]]",
                &format!(
                    "type: session\njob: ab12c\naccount: claude2\noutcome: merged\ncreated: {today}\nstarted: {today}T12:00:00Z"
                ),
            ),
            note(&format!("log/{today}.md"), "Log", "type: log"),
            note(&format!("bulletin/{today}.md"), "Day", "type: day"),
        ];
        tab.set_snapshot(room, Ok(snapshot(notes)));
        tab.settle_graph();
        let visible_sessions = |tab: &MemoryTab| {
            tab.graph_notes()
                .iter()
                .filter(|n| n.path.starts_with("sessions/"))
                .count()
        };
        let has_log =
            |tab: &MemoryTab| tab.graph_notes().iter().any(|n| n.path.starts_with("log/"));
        let has_bulletin = |tab: &MemoryTab| {
            tab.graph_notes()
                .iter()
                .any(|n| n.path.starts_with("bulletin/"))
        };
        // Default: SessionAge::None, bulletin off, log/ always hidden.
        assert_eq!(tab.graph_filter.sessions, SessionAge::None);
        assert!(!tab.graph_filter.bulletin);
        assert_eq!(tab.graph.whole_len(), 5, "all notes stay in graph for heat");
        assert_eq!(visible_sessions(&tab), 0);
        assert!(!has_log(&tab));
        assert!(!has_bulletin(&tab));
        assert_eq!(tab.graph_notes().len(), 2);
        assert_eq!(tab.bulletin_entries().len(), 1);

        // Switching session age reveals sessions without showing log/ or bulletin/.
        tab.set_session_age(SessionAge::Days7);
        assert_eq!(visible_sessions(&tab), 1);
        assert!(!has_log(&tab));
        assert!(!has_bulletin(&tab));
        assert_eq!(tab.graph_notes().len(), 3);

        // Toggling bulletin reveals bulletin/ while log/ stays hidden.
        tab.toggle_bulletin();
        assert!(tab.graph_filter.bulletin);
        assert!(has_bulletin(&tab));
        assert!(!has_log(&tab));
        assert_eq!(tab.graph_notes().len(), 4);

        // Switching back to SessionAge::None hides sessions again; sidebar lists stay intact.
        tab.set_session_age(SessionAge::None);
        tab.toggle_bulletin();
        assert!(tab.show_logs);
        assert_eq!(tab.graph_notes().len(), 2);
        assert_eq!(tab.bulletin_entries().len(), 1);
    }

    #[test]
    fn applying_a_graph_respects_filter_changes_during_the_build() {
        let mut tab = MemoryTab::default();
        let room = Path::new("/tmp/room");
        tab.show_room(room);
        let notes = vec![note("sessions/job.md", "Done", "type: session")];
        assert!(tab.set_snapshot(room, Ok(snapshot(notes))));
        let GraphStep::Start(job) = tab.next_graph_step(Instant::now()) else {
            panic!("a rebuild should start");
        };
        tab.set_session_age(SessionAge::All);
        assert!(tab.apply_graph(job.run()).is_some());
        assert_eq!(tab.graph_notes()[0].path, "sessions/job.md");
    }

    #[test]
    fn toggling_graph_filter_preserves_positions_and_importance_heat() {
        let mut tab = MemoryTab::default();
        let room = Path::new("/tmp/room");
        tab.show_room(room);
        let notes = vec![
            note("files/cold.md", "Cold", "type: file"),
            note("files/hot.md", "Hot", "type: file"),
            note(
                "sessions/2026-12-08-s1.md",
                "Ref [[files/hot]]",
                "type: session\ncreated: 2026-12-08",
            ),
            note(
                "sessions/2026-12-08-s2.md",
                "Ref [[files/hot]]",
                "type: session\ncreated: 2026-12-08",
            ),
        ];
        tab.set_snapshot(room, Ok(snapshot(notes)));
        tab.settle_graph();
        tab.graph.viewport.set(Viewport {
            origin: [0.0, 0.0],
            size: [800.0, 600.0],
        });
        tab.graph.show();
        let deadline = Instant::now() + Duration::from_secs(10);
        while tab.graph.advance(Instant::now()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }

        // Hidden sessions still contribute heat to files/hot.md.
        let cold = tab.graph.index_of("files/cold.md").unwrap();
        let hot = tab.graph.index_of("files/hot.md").unwrap();
        let s1 = tab.graph.index_of("sessions/2026-12-08-s1.md").unwrap();
        assert!(!tab.graph.is_visible(s1));
        assert!(
            tab.graph.importance.score_of(hot) > tab.graph.importance.score_of(cold),
            "hidden sessions must still add importance heat"
        );

        let positions_before = tab.graph.positions().to_vec();
        let scores_before = tab.graph.importance.score.clone();
        let build_before = tab.graph.build_id();

        // Toggling filters must not trigger a rebuild, reset positions, or alter importance.
        tab.set_session_age(SessionAge::All);
        assert!(tab.graph.is_visible(s1));
        assert!(matches!(
            tab.next_graph_step(Instant::now()),
            GraphStep::Idle
        ));
        assert_eq!(tab.graph.build_id(), build_before);
        assert_eq!(tab.graph.positions(), positions_before.as_slice());
        assert_eq!(tab.graph.importance.score, scores_before);

        // Hidden nodes are skipped by node_at.
        tab.set_session_age(SessionAge::None);
        assert!(!tab.graph.is_visible(s1));
        let s1_screen = tab.graph.to_screen(tab.graph.positions()[s1]);
        assert_ne!(tab.graph.node_at(s1_screen), Some(s1));
        let hot_screen = tab.graph.to_screen(tab.graph.positions()[hot]);
        assert_eq!(tab.graph.node_at(hot_screen), Some(hot));
    }

    #[test]
    fn selecting_hidden_note_temporarily_reveals_it() {
        let mut tab = MemoryTab::default();
        let room = Path::new("/tmp/room");
        tab.show_room(room);
        let notes = vec![
            note("files/a.md", "A", "type: file"),
            note(
                "sessions/2026-12-08-hidden.md",
                "Hidden session",
                "type: session\ncreated: 2026-12-08",
            ),
        ];
        tab.set_snapshot(room, Ok(snapshot(notes)));
        tab.settle_graph();
        let hidden_idx = tab.graph.index_of("sessions/2026-12-08-hidden.md").unwrap();
        assert!(!tab.graph.is_visible(hidden_idx));
        assert_eq!(tab.graph_filter.temp_revealed, None);

        // Selecting the hidden note sets temp_revealed and makes it visible.
        tab.select("sessions/2026-12-08-hidden.md");
        assert_eq!(
            tab.graph_filter.temp_revealed.as_deref(),
            Some("sessions/2026-12-08-hidden.md")
        );
        assert!(tab.graph.is_visible(hidden_idx));

        // Selecting a visible note clears temp_revealed and hides the session again.
        tab.select("files/a.md");
        assert_eq!(tab.graph_filter.temp_revealed, None);
        assert!(!tab.graph.is_visible(hidden_idx));
    }

    #[test]
    fn graph_filter_persists_to_configured_path_without_temp_revealed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("graph-filters.toml");
        let mut tab = MemoryTab::with_filter_path(path.clone());
        tab.set_session_age(SessionAge::Days7);
        tab.toggle_bulletin();
        tab.toggle_graph_folder("files");
        tab.set_temp_revealed(Some("log/x.md".into()));

        let reloaded = MemoryTab::with_filter_path(path);
        assert_eq!(reloaded.graph_filter.sessions, SessionAge::Days7);
        assert!(reloaded.graph_filter.bulletin);
        assert!(reloaded.graph_filter.hidden_folders.contains("files"));
        assert_eq!(reloaded.graph_filter.temp_revealed, None);
    }

    #[test]
    fn the_position_grid_finds_every_node_in_a_rectangle() {
        let mut state = 7_u64;
        let mut next = move || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((state >> 40) as f32 / (1u64 << 24) as f32) * 2000.0 - 1000.0
        };
        // Clustered and spread points, with duplicates.
        let mut points: Vec<Vec2> = (0..GRID_MIN * 2).map(|_| [next(), next() * 0.3]).collect();
        points.extend(std::iter::repeat_n([12.5, -3.0], 50));
        let space = Space::build(&points, &vec![0; points.len()], 1, &[]);
        assert!(space.indexed());
        for (lo, hi) in [
            ([-50.0, -50.0], [80.0, 20.0]),
            ([-2000.0, -2000.0], [2000.0, 2000.0]),
            ([900.0, 250.0], [1500.0, 900.0]),
            ([5000.0, 5000.0], [6000.0, 6000.0]),
        ] {
            let mut found = Vec::new();
            space.near(lo, hi, |index| found.push(index)).unwrap();
            found.sort_unstable();
            let found: HashSet<usize> = found.into_iter().collect();
            for (index, p) in points.iter().enumerate() {
                let inside = p[0] >= lo[0] && p[0] <= hi[0] && p[1] >= lo[1] && p[1] <= hi[1];
                assert!(!inside || found.contains(&index), "missed {index} at {p:?}");
            }
        }
        // Folder stats: one group, its centre is the mean.
        let mean = points.iter().fold([0.0f64; 2], |sum, p| {
            [sum[0] + f64::from(p[0]), sum[1] + f64::from(p[1])]
        });
        let n = points.len() as f64;
        let (center, _, count) = space.groups[0];
        assert_eq!(count, points.len());
        assert!((f64::from(center[0]) - mean[0] / n).abs() < 1e-2);
        // Small graphs are not indexed.
        assert!(!Space::build(&points[..10], &[0; 10], 1, &[]).indexed());

        // Clusters: every node in exactly one, found by a rectangle, links once per pair.
        let edges: Vec<(usize, usize)> = (1..points.len()).map(|i| (i, i / 2)).collect();
        let rank = Importance {
            score: vec![0.0; points.len()],
            rank: (0..points.len() as u32).collect(),
        };
        let clusters = Clusters::build(&points, &rank, &edges, &[], 64.0);
        let total: u32 = clusters.points.iter().map(|cluster| cluster.count).sum();
        assert_eq!(total as usize, points.len());
        let mut all = Vec::new();
        clusters.near([-5000.0, -5000.0], [5000.0, 5000.0], |k| all.push(k));
        assert_eq!(all, (0..clusters.points.len()).collect::<Vec<_>>());
        let mut some = Vec::new();
        clusters.near([0.0, 0.0], [130.0, 60.0], |k| some.push(k));
        for (k, cluster) in clusters.points.iter().enumerate() {
            let inside = cluster.at[0] >= 0.0
                && cluster.at[0] < 128.0
                && cluster.at[1] >= 0.0
                && cluster.at[1] < 64.0;
            assert!(
                !inside || some.contains(&k),
                "cluster {k} at {:?}",
                cluster.at
            );
        }
        for k in 0..clusters.points.len() {
            for &(other, _) in clusters.links(k) {
                assert_ne!(other as usize, k);
                let back = clusters.links(other as usize);
                assert_eq!(back.iter().filter(|(o, _)| *o as usize == k).count(), 1);
            }
        }
    }

    #[test]
    fn outcome_tone_maps_outcomes() {
        assert_eq!(outcome_tone("merged"), OutcomeTone::Good);
        assert_eq!(outcome_tone("failed"), OutcomeTone::Bad);
        assert_eq!(outcome_tone("blocked"), OutcomeTone::Warn);
        assert_eq!(outcome_tone("timeout"), OutcomeTone::Warn);
    }

    #[test]
    fn bulletin_filters_by_agent_outcome_and_about_newest_first() {
        let notes = vec![
            note(
                "files/merge_queue.rs.md",
                "Queue logic",
                "type: file\naliases: [crates/roomia-core/src/merge_queue.rs]",
            ),
            note(
                "sessions/2026-12/Job a1 (2026-12-05).md",
                "Fixed [[merge_queue.rs]] deadlock.",
                "type: session\njob: a1\nagent: claude\naccount: claude2\noutcome: merged\nstarted: 2026-12-05T09:00:00Z\nsummary: Fixed deadlock",
            ),
            note(
                "sessions/2026-12/Job b2 (2026-12-06).md",
                "Tests failed on sandbox.",
                "type: session\njob: b2\nagent: codex\naccount: codex1\noutcome: failed\nstarted: 2026-12-06T11:30:00Z\nsummary: Sandbox check failed",
            ),
            note(
                "sessions/2026-12/Job c3 (2026-12-06).md",
                "Blocked on merge_queue conflict.",
                "type: session\njob: c3\nagent: claude\naccount: claude2\noutcome: blocked\nstarted: 2026-12-06T14:00:00Z\nsummary: Merge conflict",
            ),
        ];

        let all = bulletin_entries(&notes, None, &BulletinFilter::default());
        assert_eq!(
            all.iter().map(|e| e.summary.as_str()).collect::<Vec<_>>(),
            ["Merge conflict", "Sandbox check failed", "Fixed deadlock"]
        );

        let by_agent = bulletin_entries(
            &notes,
            None,
            &BulletinFilter {
                agent: Some("claude2".into()),
                ..Default::default()
            },
        );
        assert_eq!(by_agent.len(), 2);
        assert_eq!(by_agent[0].summary, "Merge conflict");
        assert_eq!(by_agent[1].summary, "Fixed deadlock");

        let by_outcome = bulletin_entries(
            &notes,
            None,
            &BulletinFilter {
                outcome: Some("failed".into()),
                ..Default::default()
            },
        );
        assert_eq!(by_outcome.len(), 1);
        assert_eq!(by_outcome[0].summary, "Sandbox check failed");

        // "about" matches both text and wikilink targets resolved by alias.
        let by_about = bulletin_entries(
            &notes,
            None,
            &BulletinFilter {
                about: "crates/roomia-core/src/merge_queue.rs".into(),
                ..Default::default()
            },
        );
        assert_eq!(by_about.len(), 1);
        assert_eq!(by_about[0].summary, "Fixed deadlock");

        let combined = bulletin_entries(
            &notes,
            None,
            &BulletinFilter {
                agent: Some("claude2".into()),
                outcome: Some("blocked".into()),
                about: "merge_queue".into(),
            },
        );
        assert_eq!(combined.len(), 1);
        assert_eq!(combined[0].summary, "Merge conflict");
    }

    #[test]
    fn in_place_links_and_back_navigation_return_through_notes_and_bulletin() {
        let mut tab = MemoryTab::default();
        let room = Path::new("/tmp/room");
        tab.show_room(room);
        let notes = vec![
            note("Start.md", "[[files/a.rs.md]]", "type: map"),
            note("files/a.rs.md", "A", "type: file"),
            note(
                "sessions/2026-12/Job j1 (2026-12-06).md",
                "Touched [[files/a.rs.md]]",
                "type: session\njob: j1\naccount: claude2\noutcome: merged",
            ),
        ];
        tab.set_snapshot(room, Ok(snapshot(notes)));
        tab.settle_graph();
        tab.set_view(MemoryView::Bulletin);
        tab.bulletin_filter.agent = Some("claude2".into());

        assert!(tab.open_link("sessions/2026-12/Job j1 (2026-12-06).md"));
        assert_eq!(tab.view, MemoryView::Notes);
        assert_eq!(
            tab.selected_path(),
            Some("sessions/2026-12/Job j1 (2026-12-06).md")
        );
        assert!(tab.can_go_back());

        assert!(tab.open_link("files/a.rs.md"));
        assert_eq!(tab.selected_path(), Some("files/a.rs.md"));

        assert!(tab.go_back());
        assert_eq!(tab.view, MemoryView::Notes);
        assert_eq!(
            tab.selected_path(),
            Some("sessions/2026-12/Job j1 (2026-12-06).md")
        );

        assert!(tab.go_back());
        assert_eq!(tab.view, MemoryView::Bulletin);
        assert_eq!(tab.bulletin_filter.agent.as_deref(), Some("claude2"));
        assert!(!tab.can_go_back());
    }

    #[test]
    fn a_wiki_page_never_counts_as_a_note_to_look_at() {
        let front = "type: decision\nstatus: proposed\nverified_by: []\ncreated: 2026-12-01";
        let mut page = note("wiki/files/a.rs.md", "", front);
        page.state = Staleness::AnchorLost;
        assert!(!is_proposed(&page) && !is_unverified(&page) && !is_faded(&page));
        assert!(newest_note(std::slice::from_ref(&page)).is_none());
        assert_eq!(stale_section(&[page]), None);

        // Links between pages ask for no concept; the same links from notes do.
        let concepts = |folder: &str| {
            let mut tab = MemoryTab::default();
            let room = Path::new("/tmp/room");
            tab.show_room(room);
            let body = "[[locking]] [[wiki/files/gone.rs]]";
            let notes = (0..3).map(|i| note(&format!("{folder}/n{i}.md"), body, ""));
            tab.set_snapshot(room, Ok(snapshot(notes.collect())));
            tab.settle_graph();
            let concepts = tab.finder_concepts().into_iter();
            concepts.map(|concept| concept.term).collect::<Vec<_>>()
        };
        assert!(concepts("wiki/files").is_empty());
        assert_eq!(concepts("knowledge"), ["locking"]);
    }

    #[test]
    fn identifies_unverified_and_proposed_badges() {
        let unverified = note(
            "files/vault.rs.md",
            "body",
            "type: file\nstatus: written\nverified_by: []",
        );
        let verified = note(
            "files/vault.rs.md",
            "body",
            "type: file\nstatus: written\nverified_by: [claude2]",
        );
        let stub = note(
            "files/stub.rs.md",
            "body",
            "type: file\nstatus: stub\nverified_by: []",
        );
        let proposed = note(
            "decisions/use-report.md",
            "body",
            "type: decision\nstatus: proposed",
        );
        let user_note = note("user/scratch.md", "plain text", "");

        assert!(is_unverified(&unverified));
        assert!(!is_proposed(&unverified));
        assert!(!is_unverified(&verified));
        assert!(!is_unverified(&stub));
        assert!(is_proposed(&proposed));
        assert!(!is_unverified(&proposed));
        assert!(!is_unverified(&user_note));
        assert!(!is_proposed(&user_note));
    }

    fn tab_with(n: usize) -> (MemoryTab, &'static Path) {
        let room = Path::new("/tmp/room-t45");
        let mut tab = MemoryTab::default();
        tab.show_room(room);
        assert!(tab.set_snapshot(room, Ok(snapshot(synthetic_notes(n, 3)))));
        tab.settle_graph();
        assert_eq!(tab.graph.len(), n);
        (tab, room)
    }

    /// H12: a snapshot from the disk index has body-less stubs, so the graph can only come from
    /// its facts; the full read that follows gives the same graph and the bodies.
    #[test]
    fn a_disk_index_snapshot_paints_the_graph_from_its_facts_until_the_full_read() {
        let room = Path::new("/tmp/room-h12");
        let notes = lite_vault(300);
        let stubs: Vec<MemoryNote> = notes
            .iter()
            .map(|note| MemoryNote {
                path: note.path.clone(),
                note: Note {
                    frontmatter: None,
                    body: String::new(),
                },
                state: note.state,
            })
            .collect();
        let hashes = vec![0; stubs.len()];
        let mut early = Snapshot::from_index(
            PathBuf::from("/tmp/vault"),
            IndexedNotes {
                notes: stubs,
                facts: GraphNote::from_notes(&notes),
                hashes,
            },
            false,
            Vec::new(),
            0,
            1,
        );
        early.early = true;
        let mut tab = MemoryTab::default();
        tab.show_room(room);
        assert!(tab.set_snapshot(room, Ok(early)));
        assert!(!tab.has_full_read(), "an index snapshot is not a full read");
        tab.settle_graph();
        assert_eq!(tab.graph.len(), notes.len());
        let early_edges = tab.graph.edges.clone();
        assert!(!early_edges.is_empty(), "links came from the facts");

        assert!(tab.set_snapshot(room, Ok(snapshot(notes))));
        assert!(tab.has_full_read());
        tab.settle_graph();
        assert_eq!(tab.graph.edges, early_edges);
    }

    /// A vault on disk, its full notes, and the snapshot the app keeps of it: stubs plus facts
    /// with the content hash of each file (what `memory_read` builds from the index).
    fn stub_vault(dir: &Path, n: usize) -> (Vec<MemoryNote>, Snapshot) {
        let mut files: Vec<(String, String)> = (0..n)
            .map(|i| {
                let path = format!("knowledge/n{i:03}.md");
                let text = if i % 2 == 0 {
                    format!(
                        "---\ntype: knowledge\nwriter: w{}\nsummary: Note {i}\n---\nLinks [[n{:03}]]. Secret{i}\n",
                        i % 3,
                        (i + 1) % n
                    )
                } else {
                    format!("# Heading {i}\n\nSee [[n{:03}]] and body word{i}.\n", (i + 2) % n)
                };
                (path, text)
            })
            .collect();
        files.sort();
        let mut full = Vec::new();
        let mut hashes = Vec::new();
        for (path, text) in &files {
            let at = dir.join(path);
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::fs::write(&at, text).unwrap();
            full.push(MemoryNote {
                path: path.clone(),
                note: Note::parse(text),
                state: Staleness::Fresh,
            });
            hashes.push(crate::state::vault_index::hash64(text.as_bytes()));
        }
        let mut stubbed =
            Snapshot::new(dir.to_owned(), full.clone(), false, Vec::new(), 0).into_stubs();
        stubbed.hashes = hashes;
        (full, stubbed)
    }

    #[test]
    fn stubs_answer_lists_filters_and_backlinks_like_the_full_notes() {
        let dir = tempfile::tempdir().unwrap();
        let (full, stubbed) = stub_vault(dir.path(), 40);
        assert!(!stubbed.has_bodies());
        for (stub, real) in stubbed.notes.iter().zip(&full) {
            assert_eq!(note_title(stub), note_title(real));
            assert_eq!(stub.note.frontmatter, real.note.frontmatter);
            assert!(
                stub.note.body.len() <= note_title(real).len() + 1,
                "no body kept"
            );
        }
        let room = Path::new("/tmp/room-h13-stubs");
        let mut stub_tab = MemoryTab::default();
        stub_tab.show_room(room);
        stub_tab.set_snapshot(room, Ok(stubbed));
        stub_tab.settle_graph();
        let mut full_tab = MemoryTab::default();
        full_tab.show_room(room);
        full_tab.set_snapshot(room, Ok(snapshot(full.clone())));
        full_tab.settle_graph();
        assert_eq!(stub_tab.graph_writers(), full_tab.graph_writers());
        assert_eq!(stub_tab.graph.edges, full_tab.graph.edges);
        for note in &full {
            stub_tab.select(&note.path);
            full_tab.select(&note.path);
            assert_eq!(stub_tab.backlinks(), full_tab.backlinks(), "{}", note.path);
            assert_eq!(stub_tab.backlinks(), backlinks(&full, &note.path));
        }
    }

    #[test]
    fn the_note_view_reads_its_body_on_demand_and_a_new_hash_drops_it() {
        let dir = tempfile::tempdir().unwrap();
        let (full, stubbed) = stub_vault(dir.path(), 12);
        let room = Path::new("/tmp/room-h13-body");
        let mut tab = MemoryTab::default();
        tab.show_room(room);
        tab.set_snapshot(room, Ok(stubbed.clone()));
        tab.settle_graph();
        let path = full[3].path.clone();
        tab.select(&path);
        assert_eq!(tab.body(&path), BodyView::Reading, "a stub until read");
        let reads = note_body::reads();
        let request = tab.request_body(&path).unwrap();
        assert_eq!(tab.request_body(&path), None, "asked once");
        assert_eq!(tab.request_body("not/a/note.md"), None);
        let loaded = note_body::load(&request.root, &request.path);
        tab.finish_body(&request, loaded);
        assert_eq!(note_body::reads() - reads, 1, "one file read, no other");
        let BodyView::Loaded(body) = tab.body(&path) else {
            panic!("expected the body");
        };
        assert_eq!(body.note, full[3].note);
        assert_eq!(tab.request_body(&path), None, "cached");

        // The same snapshot again (same hashes) keeps it.
        tab.set_snapshot(room, Ok(stubbed.clone()));
        tab.settle_graph();
        assert!(matches!(tab.body(&path), BodyView::Loaded(_)));
        // The index saw an edit: another content hash for the path drops it.
        let mut edited = stubbed.clone();
        edited.hashes[3] ^= 1;
        edited.stamp ^= 1;
        tab.set_snapshot(room, Ok(edited));
        tab.settle_graph();
        assert_eq!(tab.body(&path), BodyView::Reading);
        assert!(tab.request_body(&path).is_some());

        // A read for a room that was left is dropped.
        let stale = tab.request_body(&full[4].path).unwrap();
        tab.show_room(Path::new("/tmp/other-room"));
        tab.finish_body(&stale, Err("late".into()));
        assert_eq!(tab.body_cache_stats(), (0, 0));
    }

    #[test]
    fn the_body_cache_holds_the_hardware_levels_count() {
        let dir = tempfile::tempdir().unwrap();
        let (full, stubbed) = stub_vault(dir.path(), 30);
        let room = Path::new("/tmp/room-h13-lru");
        let mut tab = MemoryTab::default();
        tab.show_room(room);
        tab.set_snapshot(room, Ok(stubbed));
        tab.settle_graph();
        let mut knobs = crate::state::hardware::presets()[1].1;
        knobs.memory_body_cache = 5;
        tab.graph.set_knobs(knobs);
        for note in &full {
            let request = tab.request_body(&note.path).unwrap();
            let loaded = note_body::load(&request.root, &request.path);
            tab.finish_body(&request, loaded);
        }
        let (count, bytes) = tab.body_cache_stats();
        assert_eq!(count, 5);
        let biggest = full.iter().map(|note| note.note.body.len()).max().unwrap();
        assert!(bytes <= 5 * biggest);
        // The newest five stay.
        for note in &full[25..] {
            assert!(matches!(tab.body(&note.path), BodyView::Loaded(_)));
        }
        assert_eq!(tab.body(&full[0].path), BodyView::Reading);
    }

    #[test]
    fn search_shows_stub_matches_at_once_and_streams_body_hits_while_typing() {
        let dir = tempfile::tempdir().unwrap();
        let (full, stubbed) = stub_vault(dir.path(), 60);
        let room = Path::new("/tmp/room-h13-search");
        let mut tab = MemoryTab::default();
        tab.show_room(room);
        tab.set_snapshot(room, Ok(stubbed));
        tab.settle_graph();

        // The word is in bodies only: nothing shows until a chunk is read.
        tab.search = "secret1".into();
        let reads = note_body::reads();
        assert!(tab.visible_indices().is_empty(), "no stub has the word");
        let mut job = tab.search_job().expect("a body search");
        assert!(tab.search_job().is_none(), "one job per text");
        assert!(tab.searching_bodies());
        assert_eq!(note_body::reads(), reads, "starting a search reads nothing");
        let chunk = job.next_chunk(20).unwrap();
        let hits = note_body::scan_bodies(&job.root, &chunk, &job.key.query);
        assert_eq!(tab.add_body_hits(&job.key, hits), (true, true));
        let after_one_chunk = tab.visible_indices();
        assert!(
            !after_one_chunk.is_empty(),
            "hits show before the search ends"
        );

        // The user types on: the old job's next chunk is refused and it stops.
        tab.search = "secret10".into();
        let chunk = job.next_chunk(8).unwrap();
        let hits = note_body::scan_bodies(&job.root, &chunk, &job.key.query);
        assert!(
            !tab.add_body_hits(&job.key, hits).0,
            "a chunk of the old text is refused"
        );
        let mut job = tab.search_job().expect("the new text gets its own job");
        while let Some(chunk) = job.next_chunk(note_body::SEARCH_CHUNK) {
            let hits = note_body::scan_bodies(&job.root, &chunk, &job.key.query);
            assert!(tab.add_body_hits(&job.key, hits).0);
        }
        assert!(tab.finish_body_search(&job.key));
        assert!(!tab.searching_bodies());
        assert_eq!(tab.visible_indices(), search(&full, "secret10"));
        assert_ne!(tab.tree_rows().len(), 0);

        // A title match needs no body read at all.
        tab.search = "heading 7".into();
        assert_eq!(tab.visible_indices(), search(&full, "heading 7"));
        // Clearing the search shows everything and runs no job.
        tab.search.clear();
        assert!(tab.search_job().is_none());
        assert_eq!(tab.visible_indices().len(), full.len());
    }

    #[test]
    fn what_a_file_affects_is_read_once_and_kept_while_read_again() {
        let mut tab = MemoryTab::default();
        let start = Instant::now();
        tab.show_room(Path::new("/tmp/a"));
        let first = tab.request_affects("files/a.rs.md", start).expect("a read");
        assert_eq!(tab.request_affects("files/a.rs.md", start), None, "running");
        assert_eq!(tab.affects_view("files/a.rs.md"), AffectsView::Reading);

        tab.finish_affects(&first, Err("no".into()));
        assert_eq!(
            tab.affects_view("files/a.rs.md"),
            AffectsView::Failed("no".into())
        );
        assert_eq!(tab.request_affects("files/a.rs.md", start), None, "holds");

        let later = start + STALENESS_EVERY;
        assert!(tab.request_affects("files/a.rs.md", later).is_some());
        assert_eq!(
            tab.affects_view("files/a.rs.md"),
            AffectsView::Failed("no".into()),
            "the last answer stays"
        );

        let other = tab.request_affects("files/b.rs.md", later).expect("a read");
        tab.finish_affects(&first, Ok(None));
        assert_eq!(tab.affects_view("files/b.rs.md"), AffectsView::Reading);
        tab.show_room(Path::new("/tmp/b"));
        tab.finish_affects(&other, Ok(None));
        assert_eq!(tab.affects_view("files/b.rs.md"), AffectsView::Reading);
    }

    #[test]
    fn a_staleness_pass_runs_first_then_once_a_minute() {
        let mut tab = MemoryTab::default();
        let start = Instant::now();
        tab.show_room(Path::new("/tmp/a"));
        assert!(tab.take_staleness_due(start));
        assert!(!tab.take_staleness_due(start + Duration::from_secs(2)));
        assert!(tab.take_staleness_due(start + STALENESS_EVERY));
        tab.show_room(Path::new("/tmp/b"));
        assert!(
            tab.take_staleness_due(start + STALENESS_EVERY),
            "a new room starts over"
        );
    }

    /// RAM evidence: what a snapshot keeps per note, full notes against stubs. Prints with
    /// `--nocapture`.
    #[test]
    fn stub_snapshot_keeps_no_body_bytes() {
        let notes = lite_vault(5_000);
        let body_bytes =
            |notes: &[MemoryNote]| -> usize { notes.iter().map(|note| note.note.body.len()).sum() };
        let full_bytes = body_bytes(&notes);
        let stubbed = Snapshot::new(PathBuf::new(), notes, false, Vec::new(), 0).into_stubs();
        let stub_bytes = body_bytes(&stubbed.notes);
        let title_bytes: usize = stubbed
            .facts
            .as_deref()
            .unwrap()
            .iter()
            .map(|fact| fact.title.len() + 1)
            .sum();
        assert!(stub_bytes <= title_bytes);
        eprintln!(
            "h13 5k notes: body bytes full {full_bytes}, stubs {stub_bytes} (title lines only)"
        );
    }

    const CARD: CardLimits = CardLimits {
        point_limit: 4_000,
        point_edges: 12_000,
    };

    #[test]
    fn set_snapshot_on_the_ui_thread_is_o1_and_the_graph_is_swapped_in_o1() {
        const N: usize = 10_000;
        let room = Path::new("/tmp/room-t45");
        let mut tab = MemoryTab::default();
        tab.show_room(room);
        // Built (and stamped) by the read, off the UI thread, before `set_snapshot` is called.
        let read = snapshot(synthetic_notes(N, 5));
        let start = Instant::now();
        assert!(tab.set_snapshot(room, Ok(read)));
        let set = start.elapsed();
        // Nothing was built or copied: the graph and the notes are still the old (empty) ones.
        assert_eq!(tab.graph.len(), 0);
        assert!(tab.notes().is_empty());
        assert!(set < Duration::from_millis(5), "set_snapshot took {set:?}");

        // The work is a job a background thread runs; the result is applied by swapping.
        let GraphStep::Start(job) = tab.next_graph_step(Instant::now()) else {
            panic!("a rebuild should have been due");
        };
        let built = std::thread::spawn(move || job.run()).join().unwrap();
        let start = Instant::now();
        let retired = tab.apply_graph(built);
        let apply = start.elapsed();
        assert!(
            apply < Duration::from_millis(5),
            "apply_graph took {apply:?}"
        );
        assert_eq!(tab.graph.len(), N);
        assert_eq!(tab.notes().len(), N);
        drop(retired);

        // Filtering updates only the visibility mask without rebuilding the graph.
        let start = Instant::now();
        tab.set_session_age(SessionAge::All);
        assert!(start.elapsed() < Duration::from_millis(50));
        assert_eq!(tab.graph.len(), N, "not rebuilt on the UI thread");
    }

    #[test]
    fn a_burst_of_reads_rebuilds_at_most_ten_times_a_second_and_ends_on_the_latest() {
        let room = Path::new("/tmp/room-t45");
        let mut tab = MemoryTab::default();
        tab.show_room(room);
        let start = Instant::now();
        let mut starts = 0;
        let mut wake: Option<u64> = None;
        for ms in 0..=1_000u64 {
            // A new read every 5 ms, each with one more note than the last.
            if ms % 5 == 0 {
                let count = 1 + (ms / 5) as usize;
                assert!(tab.set_snapshot(room, Ok(snapshot(synthetic_notes(count, 1)))));
            }
            if wake == Some(ms) {
                tab.graph_timer_fired();
                wake = None;
            }
            match tab.next_graph_step(start + Duration::from_millis(ms)) {
                GraphStep::Start(job) => {
                    starts += 1;
                    assert!(tab.apply_graph(job.run()).is_some());
                }
                GraphStep::Wait(after) => {
                    assert!(wake.is_none(), "one timer at a time");
                    wake = Some(ms + after.as_millis() as u64);
                }
                GraphStep::Idle => {}
            }
        }
        assert!(starts <= 11, "{starts} rebuilds in one second");
        assert!(starts >= 9, "the burst should still be served ({starts})");
        // Quiet again: the last read is built, none is lost.
        let last = start + Duration::from_millis(1_200);
        if let GraphStep::Start(job) = tab.next_graph_step(last) {
            tab.apply_graph(job.run());
        }
        assert_eq!(tab.notes().len(), 201);
        assert_eq!(tab.graph.len(), 201);
    }

    #[test]
    fn a_rebuild_for_a_room_that_was_left_is_dropped() {
        let (mut tab, room) = tab_with(10);
        tab.gate.forget_clock();
        assert!(tab.set_snapshot(room, Ok(snapshot(synthetic_notes(11, 1)))));
        let GraphStep::Start(job) = tab.next_graph_step(Instant::now()) else {
            panic!("due");
        };
        tab.show_room(Path::new("/tmp/another-room"));
        assert!(tab.apply_graph(job.run()).is_none());
        assert!(tab.notes().is_empty());
        assert_eq!(tab.graph.len(), 0);
    }

    #[test]
    fn the_card_with_the_tab_hidden_takes_zero_physics_steps_and_draws_its_own_layout() {
        let (mut tab, _) = tab_with(200);
        // The sidebar card is on screen, the Memory tab's graph is not.
        tab.preview = VaultPreview::Graph;
        tab.view = MemoryView::Notes;
        let mut asked = 0;
        for _ in 0..60 {
            if let Some(job) = tab.sync_preview(true) {
                asked += 1;
                assert!(tab.graph.apply_preview(job.run(CARD)));
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(asked, 1, "the card layout is computed once");
        assert!(!tab.graph.has_runner(), "no physics thread for a card");
        assert_eq!(tab.graph.steps(), 0);
        let layout = tab.graph.preview().expect("a picture to draw");
        assert_eq!(layout.dots.nodes.len(), 200);
        let (lo, hi) = layout.dots.bounds;
        assert!(lo[0] < hi[0] && lo[1] < hi[1]);
        assert!(
            layout
                .dots
                .nodes
                .iter()
                .all(|(p, _)| p[0].is_finite() && p[1].is_finite())
        );
        // Off screen or in the other mode the card does not even look.
        assert!(tab.sync_preview(false).is_none());
    }

    #[test]
    fn a_stale_card_layout_is_dropped_when_the_graph_changed() {
        let (mut tab, room) = tab_with(30);
        let job = tab.sync_preview(true).expect("asked");
        assert!(tab.set_snapshot(room, Ok(snapshot(synthetic_notes(31, 3)))));
        tab.settle_graph();
        assert!(
            !tab.graph.apply_preview(job.run(CARD)),
            "built for the old graph"
        );
        assert!(
            tab.sync_preview(true).is_some(),
            "asked again for the new one"
        );
    }

    #[test]
    fn hiding_the_graph_stops_the_physics_and_a_repeated_show_does_not_wake_it() {
        let mut graph = GraphState {
            lens: Lens::OFF,
            ..GraphState::default()
        };
        graph.set_notes(&synthetic_notes(400, 4), &[]);
        graph.viewport.set(Viewport {
            origin: [0.0, 0.0],
            size: [800.0, 600.0],
        });
        graph.show();
        std::thread::sleep(Duration::from_millis(60));
        graph.hide();
        std::thread::sleep(Duration::from_millis(40));
        let paused_at = graph.steps();
        assert!(paused_at > 0, "it was stepping while shown");
        for _ in 0..20 {
            // Repainting a hidden graph (the card, another tab) does not step it.
            graph.hide();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(graph.steps(), paused_at);

        // Shown again it settles; then showing it on every repaint changes nothing.
        graph.show();
        let deadline = Instant::now() + Duration::from_secs(60);
        while graph.advance(Instant::now()) {
            assert!(Instant::now() < deadline, "never settled");
            std::thread::sleep(Duration::from_millis(10));
        }
        let settled_at = graph.steps();
        for _ in 0..50 {
            graph.show();
            assert!(!graph.advance(Instant::now()), "a repaint asked for frames");
            std::thread::sleep(Duration::from_millis(4));
        }
        assert_eq!(graph.steps(), settled_at, "stepped after settling");
        // An event wakes it: a new note is a new graph.
        graph.set_notes(&synthetic_notes(401, 4), &[]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while graph.steps() == settled_at {
            assert!(Instant::now() < deadline, "the new graph never stepped");
            std::thread::sleep(Duration::from_millis(5));
        }
        graph.hide();
    }

    #[test]
    fn the_position_index_interval_follows_the_knob_rate() {
        let now = Instant::now();
        let ago = Some(now - Duration::from_millis(80));
        let slow = Duration::from_millis(200);
        let fast = Duration::from_millis(50);
        assert!(!space_due(GRID_MIN, GRID_MIN, true, ago, now, slow));
        assert!(space_due(GRID_MIN, GRID_MIN, true, ago, now, fast));
    }

    #[test]
    fn the_position_index_of_a_big_moving_graph_is_rebuilt_ten_times_a_second_at_most() {
        let now = Instant::now();
        let ago = |ms: u64| Some(now - Duration::from_millis(ms));
        // Small graphs always follow the nodes.
        assert!(space_due(300, 300, true, ago(1), now, SPACE_INTERVAL));
        // Big and moving: not before the interval has passed.
        assert!(!space_due(
            GRID_MIN,
            GRID_MIN,
            true,
            ago(30),
            now,
            SPACE_INTERVAL
        ));
        assert!(space_due(
            GRID_MIN,
            GRID_MIN,
            true,
            ago(100),
            now,
            SPACE_INTERVAL
        ));
        // At rest, a new index at once; so when the node count changed or none was built.
        assert!(space_due(
            GRID_MIN,
            GRID_MIN,
            false,
            ago(1),
            now,
            SPACE_INTERVAL
        ));
        assert!(space_due(
            GRID_MIN + 1,
            GRID_MIN,
            true,
            ago(1),
            now,
            SPACE_INTERVAL
        ));
        assert!(space_due(
            GRID_MIN,
            GRID_MIN,
            true,
            None,
            now,
            SPACE_INTERVAL
        ));
    }

    /// Builds `large_count` notes in `files/` grouped into `clusters` tightly linked clusters
    /// (with cross-cluster links and cross-region links to `decisions/`).
    fn large_region_notes(large_count: usize, clusters: usize) -> Vec<MemoryNote> {
        let mut notes = Vec::with_capacity(large_count + 4);
        let per_cluster = (large_count / clusters).max(1);
        for i in 0..large_count {
            let c = (i / per_cluster).min(clusters - 1);
            let cluster_start = c * per_cluster;
            let mut body = String::new();
            // Link to cluster head and previous node in cluster to form tight clusters.
            if i > cluster_start {
                body.push_str(&format!("[[files/n{cluster_start}]] "));
                body.push_str(&format!("[[files/n{}]] ", i - 1));
            }
            // Add occasional cross-cluster links so sub-regions have sibling ghosts.
            if i == cluster_start && c > 0 {
                let prev_head = (c - 1) * per_cluster;
                body.push_str(&format!("[[files/n{prev_head}]] "));
            }
            // Link cluster heads to another region (`decisions/`) for cross-region ghosts.
            if i == cluster_start {
                body.push_str(&format!("[[decisions/d{}]]", c % 4));
            }
            notes.push(MemoryNote {
                path: format!("files/n{i}.md"),
                note: Note::parse(&format!("---\nsummary: note {i}\n---\n{body}\n")),
                state: Staleness::Fresh,
            });
        }
        for d in 0..4 {
            notes.push(MemoryNote {
                path: format!("decisions/d{d}.md"),
                note: Note::parse(&format!("---\nsummary: decision {d}\n---\n")),
                state: Staleness::Fresh,
            });
        }
        notes
    }

    #[test]
    fn large_region_builds_sub_map_and_small_region_does_not() {
        // Exactly `SUBREGION_MIN` (1,500) notes: does NOT build `sub_map`.
        let small_notes = large_region_notes(SUBREGION_MIN, 6);
        let mut small = GraphState {
            lens: Lens::OFF,
            ..GraphState::default()
        };
        small.set_notes(&small_notes, &[]);
        let files_id = small.map().unwrap().region("files").unwrap();
        assert!(small.open_region(files_id));
        let open = small.region().unwrap();
        assert_eq!(open.own, SUBREGION_MIN);
        assert!(open.sub_map.is_none());
        assert!(open.sub.is_none());
        assert!(!small.is_subregion_map());

        // `SUBREGION_MIN + 1` (1,501) notes: builds `sub_map`.
        let big_notes = large_region_notes(SUBREGION_MIN + 1, 16);
        let mut big = GraphState {
            lens: Lens::OFF,
            ..GraphState::default()
        };
        big.set_notes(&big_notes, &[]);
        let files_id = big.map().unwrap().region("files").unwrap();
        assert!(big.open_region(files_id));
        let open = big.region().unwrap();
        assert_eq!(open.own, SUBREGION_MIN + 1);
        assert!(open.sub.is_none());
        let sub_map = open
            .sub_map
            .as_ref()
            .expect("sub_map built for > 1500 notes");
        assert!(!sub_map.regions.is_empty());
        assert!(sub_map.regions.len() <= crate::state::graph_map::MAX_SUBREGIONS);
        assert!(big.is_subregion_map());
    }

    #[test]
    fn entering_and_leaving_subregion_steps_back_to_parent_then_map() {
        let notes = large_region_notes(SUBREGION_MIN + 20, 8);
        let mut graph = GraphState {
            lens: Lens::OFF,
            ..GraphState::default()
        };
        graph.viewport.set(Viewport {
            origin: [0.0, 0.0],
            size: [1200.0, 800.0],
        });
        graph.camera.viewport = [1200.0, 800.0];
        graph.set_notes(&notes, &[]);

        // Open the large `files` region.
        let files_id = graph.map().unwrap().region("files").unwrap();
        assert!(graph.open_region(files_id));
        let parent_own = graph.region().unwrap().own;
        let parent_len = graph.len();
        assert_eq!(parent_own, SUBREGION_MIN + 20);
        assert!(graph.is_subregion_map());
        let sub_map = graph.region().unwrap().sub_map.clone().unwrap();
        assert!(sub_map.regions.len() >= 2);

        // Drill into sub-region 0.
        assert!(graph.enter_subregion(0));
        assert!(!graph.is_subregion_map());
        let open = graph.region().unwrap();
        assert_eq!(open.id, files_id);
        assert_eq!(open.sub, Some(0));
        assert!(open.sub_name().is_some());
        assert!(open.own > 0 && open.own < parent_own);
        assert!(
            open.ghosts() > 0,
            "cross-cluster / cross-region 1-hop ghosts"
        );
        // Ghosts are pinned off the sub-region's coast, own nodes are free.
        let input = graph.input();
        assert!(input.part);
        for (i, fixed) in input.fixed.iter().enumerate() {
            assert_eq!(fixed.is_some(), i >= open.own);
            if let Some(spot) = fixed {
                assert!(
                    !sub_map.inside(0, *spot),
                    "ghost {i} sits inside sub-region 0"
                );
            }
        }
        // Cannot drill a second level inside a sub-region.
        assert!(!graph.enter_subregion(1));

        // First `leave_region`: returns from `Region { id, sub: Some(0) }` to `Region { id, sub: None }`.
        assert!(graph.leave_region());
        let open = graph.region().unwrap();
        assert_eq!(open.id, files_id);
        assert_eq!(open.sub, None);
        assert_eq!(open.own, parent_own);
        assert_eq!(graph.len(), parent_len);
        assert!(graph.is_subregion_map());

        // Second `leave_region`: returns from `Region { id, sub: None }` back to whole vault / Map.
        assert!(graph.leave_region());
        assert!(graph.region().is_none());
        assert_eq!(graph.len(), notes.len());

        // Re-enter region + sub-region, then `leave_to_map` jumps straight back to Map.
        assert!(graph.open_region(files_id));
        assert!(graph.enter_subregion(0));
        assert_eq!(graph.region().unwrap().sub, Some(0));
        assert!(graph.leave_to_map());
        assert!(graph.region().is_none());
        assert_eq!(graph.len(), notes.len());
    }
}
