//! Preparing the Memory graph off the UI thread (T45).
//!
//! A vault read gives a [`Snapshot`]; the derived graph data (edges, importance, neighbours,
//! draw facts, sim input) is O(notes + links) and took hundreds of milliseconds at 50k notes on
//! the UI thread. [`GraphJob::run`] runs it as a pure function on a background task; the UI
//! only swaps the finished [`PreparedGraph`] in (`GraphState::apply`).
//!
//! [`RebuildGate`] starts at most one rebuild every [`REBUILD_INTERVAL`] (ten a second), runs
//! one at a time and keeps only the latest request, so bursts do not rebuild per change. The
//! sidebar card never drives physics: with no physics state it uses a [`PreviewJob`], a bounded
//! seeded layout computed once per graph (`PreviewLayout`).

use std::{
    collections::HashMap,
    ops::Range,
    path::Path,
    rc::Rc,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use super::graph_entry::{entry_flags, without_entry_edges};
use super::graph_filter::GraphFilter;
use super::graph_importance::{Importance, ImportanceParams, importance};
use super::graph_map::{BiomeMap, MapCache};
use super::graph_placement::{FolderSpec, NoteSpec, PlacedRegion, RegionMap, ShapePlacement};
use super::graph_shape::{GraphShape, Vec3};
use super::graph_sim::{GraphInput, GraphSim, Params, Vec2};
use super::lands::Lands;
use super::map_level::{MapNote, map_input_with_links, region_slots};
use super::memory::{
    Clusters, GRAPH_SEED, GraphFacts, GraphNote, MemoryNote, NodeInfo, Snapshot, default_selection,
    graph_edges,
};

/// The shortest time between two graph rebuilds: ten a second at most.
pub const REBUILD_INTERVAL: Duration = Duration::from_millis(100);

/// The last biome map the graph was prepared with: a rebuild that leaves every folder's weight
/// in its 5% step (most edits) reuses it instead of building the map again.
static GRAPH_MAPS: Mutex<MapCache> = Mutex::new(MapCache::new());

/// The biome map for `notes`: one region per land, weighted by importance, with inter-land
/// link counts for subtle directional continent growth.
fn graph_map(
    lands: &Lands,
    folders: &[&str],
    edges: &[(usize, usize)],
    importance: &Importance,
    seed: u64,
) -> Option<Arc<BiomeMap>> {
    if folders.is_empty() {
        return None;
    }
    let map_notes: Vec<MapNote> = folders
        .iter()
        .enumerate()
        .map(|(index, folder)| MapNote {
            folder,
            salt: 0,
            rank: importance.rank_of(index),
            score: importance.score_of(index),
            faded: false,
        })
        .collect();
    let mut input = map_input_with_links(seed, &map_notes, edges);
    for cat in &mut input.cats {
        let name = lands.name(&cat.name);
        cat.label = (*name != *cat.name).then(|| name.to_string());
    }
    let mut cache = GRAPH_MAPS
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    Some(cache.get(&input))
}

/// One decorative 3D point in a shape's point cloud, paired with its region index.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShapeDot {
    pub position: Vec3,
    pub region: u8,
}

/// One placed vault note in the immutable 3D note buffer.
///
/// Indexed 1-to-1 with [`PreparedGraph`] / `GraphState` nodes (`0..len`), so real adjacency
/// (`edges`, `neighbours`, `incident`, `degree`), `info`, `importance` and `visible_mask` all
/// address the same node index without indirection.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NotePoint {
    /// Node index in the vault graph (`0..notes.len()`).
    pub node: usize,
    /// Region index in `0..ShapeBuffer::regions().len()`.
    pub region: u8,
    /// Fixed 3D coordinate in shape space.
    pub position: Vec3,
    /// Deterministic 64-bit identity hash of the note's vault path.
    pub identity_hash: u64,
    /// Vault-wide importance score.
    pub importance_score: f32,
    /// Vault-wide importance rank (`0` = most important).
    pub importance_rank: u32,
    /// Total undirected link degree (excluding self-links).
    pub degree: u32,
    /// Whether the note is faded.
    pub faded: bool,
    /// Whether the note was created or checked in the last day.
    pub recent: bool,
    /// Whether the note is an entry page (no links in the graph).
    pub entry: bool,
}

/// Immutable 3D shape and note buffers prepared off the UI thread for one [`GraphShape`].
///
/// Built alongside [`PreparedGraph`] in [`PreparedGraph::build_with_shape`] and re-projected
/// off-thread via [`ShapeBuffer::with_shape`] or [`ShapeSwitchJob`]. Swapped into `GraphState`
/// in O(1) via `Arc` without touching real adjacency or filtering: every vault note is present
/// at its graph node index, and toggling [`GraphFilter`] updates only `visible_mask`.
#[derive(Clone, Debug, PartialEq)]
pub struct ShapeBuffer {
    /// The 3D shape these coordinates belong to (`Brain`, `World`, or `Galaxy`).
    pub shape: GraphShape,
    /// Complete immutable placement (`RegionMap`, `ShapeCloud`, `PlacedRegion`s, `PlacedNote`s).
    pub placement: Arc<ShapePlacement>,
    /// Decorative region dots flattened by region (`0..regions().len()`).
    pub decorative: Vec<ShapeDot>,
    /// Slice range in [`Self::decorative`] for each region `0..regions().len()`.
    pub region_dot_ranges: Vec<Range<usize>>,
    /// Placed notes indexed 1-to-1 with `GraphState` nodes (`0..n`).
    pub notes: Vec<NotePoint>,
    /// Node indices ordered by descending importance (`(importance_rank, node)`), so bounded note
    /// renderers can project the most important visible notes first in O(budget) without sorting.
    pub notes_by_importance: Vec<usize>,
    /// Node indices grouped by region (`region_notes[r]` is ordered by descending importance).
    pub region_notes: Vec<Vec<usize>>,
}

/// How much of the vault a [`ShapeBuffer`] addresses, and how much of it sits in shared regions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NoteCoverage {
    /// Notes prepared, one per graph node.
    pub notes: usize,
    /// Notes listed in a region, so reachable through its aggregate.
    pub addressed: usize,
    /// Folders sharing a region named after another ([`PlacedRegion::overflow`]).
    pub overflow_folders: usize,
    /// Notes of those folders.
    pub overflow_notes: usize,
}

fn build_decorative(placement: &ShapePlacement) -> (Vec<ShapeDot>, Vec<Range<usize>>) {
    let total: usize = placement.cloud.regions.iter().map(Vec::len).sum();
    let mut decorative = Vec::with_capacity(total);
    let mut region_dot_ranges = Vec::with_capacity(placement.cloud.regions.len());
    for (region, dots) in placement.cloud.regions.iter().enumerate() {
        let start = decorative.len();
        let region = region as u8;
        decorative.extend(
            dots.iter()
                .copied()
                .map(|position| ShapeDot { position, region }),
        );
        region_dot_ranges.push(start..decorative.len());
    }
    (decorative, region_dot_ranges)
}

impl ShapeBuffer {
    /// Complete immutable shape buffer for an empty vault (zero notes, `BASE_REGIONS` sections).
    pub fn empty(shape: GraphShape) -> Self {
        let placement = Arc::new(ShapePlacement::empty(shape));
        let (decorative, region_dot_ranges) = build_decorative(&placement);
        let region_notes = vec![Vec::new(); placement.regions.len()];
        Self {
            shape,
            placement,
            decorative,
            region_dot_ranges,
            notes: Vec::new(),
            notes_by_importance: Vec::new(),
            region_notes,
        }
    }

    /// Builds immutable shape and note buffers from vault graph facts (off the UI thread).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn from_graph(
        shape: GraphShape,
        lands: &Lands,
        paths: &[&str],
        info: &[NodeInfo],
        importance: &Importance,
        degree: &[u32],
        recent: &[bool],
        entry: &[bool],
    ) -> Self {
        if paths.is_empty() {
            return Self::empty(shape);
        }
        let folder_specs: Vec<FolderSpec> = lands
            .list
            .iter()
            .map(|land| FolderSpec::new(land.key.as_ref(), land.name.as_ref()))
            .collect();
        let note_specs: Vec<NoteSpec> = paths
            .iter()
            .enumerate()
            .map(|(index, &path)| {
                let folder = info.get(index).map_or("other", |item| item.folder.as_ref());
                NoteSpec::new(path, folder)
            })
            .collect();
        let region_map = RegionMap::build(folder_specs).spread_over(&note_specs);
        let placement = Arc::new(region_map.place(shape, &note_specs));
        let (decorative, region_dot_ranges) = build_decorative(&placement);
        let notes: Vec<NotePoint> = placement
            .notes
            .iter()
            .enumerate()
            .map(|(node, placed)| NotePoint {
                node,
                region: placed.region as u8,
                position: placed.position,
                identity_hash: placed.identity_hash,
                importance_score: importance.score_of(node),
                importance_rank: importance.rank_of(node),
                degree: degree.get(node).copied().unwrap_or(0),
                faded: info.get(node).is_some_and(|item| item.faded),
                recent: recent.get(node).copied().unwrap_or(false),
                entry: entry.get(node).copied().unwrap_or(false),
            })
            .collect();
        let mut notes_by_importance: Vec<usize> = (0..notes.len()).collect();
        notes_by_importance.sort_unstable_by_key(|&node| (notes[node].importance_rank, node));
        let mut region_notes = vec![Vec::new(); placement.regions.len()];
        for &node in &notes_by_importance {
            let region = notes[node].region as usize;
            if let Some(bucket) = region_notes.get_mut(region) {
                bucket.push(node);
            }
        }
        Self {
            shape,
            placement,
            decorative,
            region_dot_ranges,
            notes,
            notes_by_importance,
            region_notes,
        }
    }

    /// Re-projects the same regions and placed notes onto `shape`, keeping every folder's and
    /// note's region index, importance order, and node indices unchanged.
    pub fn with_shape(&self, shape: GraphShape) -> Self {
        if shape == self.shape {
            return self.clone();
        }
        let placement = Arc::new(self.placement.with_shape(shape));
        let (decorative, region_dot_ranges) = build_decorative(&placement);
        let notes: Vec<NotePoint> = self
            .notes
            .iter()
            .zip(&placement.notes)
            .map(|(&note, placed)| NotePoint {
                position: placed.position,
                region: placed.region as u8,
                ..note
            })
            .collect();
        Self {
            shape,
            placement,
            decorative,
            region_dot_ranges,
            notes,
            notes_by_importance: self.notes_by_importance.clone(),
            region_notes: self.region_notes.clone(),
        }
    }

    /// Region metadata and 3D centroids (`BASE_REGIONS` = 8 when empty, `1..=MAX_REGIONS` otherwise).
    pub fn regions(&self) -> &[PlacedRegion] {
        &self.placement.regions
    }

    /// Note coverage of the whole vault, whatever the filter shows. Per-region populations are
    /// in [`Self::regions`], per-note addresses in [`Self::note`].
    #[allow(dead_code)]
    pub fn coverage(&self) -> NoteCoverage {
        let mut coverage = NoteCoverage {
            notes: self.notes.len(),
            addressed: self.region_notes.iter().map(Vec::len).sum(),
            ..NoteCoverage::default()
        };
        for member in self.regions().iter().flat_map(PlacedRegion::overflow) {
            coverage.overflow_folders += 1;
            coverage.overflow_notes += member.note_count;
        }
        coverage
    }

    /// Shape-independent folder-to-region assignment.
    #[allow(dead_code)]
    pub fn region_map(&self) -> &RegionMap {
        &self.placement.region_map
    }

    /// Non-region context dots (the dotted ocean sphere for [`GraphShape::World`], empty otherwise).
    pub fn background(&self) -> &[Vec3] {
        &self.placement.cloud.background
    }

    /// Decorative dots belonging to region `region`.
    #[allow(dead_code)]
    pub fn region_dots(&self, region: usize) -> &[ShapeDot] {
        self.region_dot_ranges
            .get(region)
            .and_then(|range| self.decorative.get(range.clone()))
            .unwrap_or(&[])
    }

    /// Importance-ordered node indices belonging to region `region`.
    #[allow(dead_code)]
    pub fn region_notes(&self, region: usize) -> &[usize] {
        self.region_notes.get(region).map_or(&[], Vec::as_slice)
    }

    /// Placed note metadata for graph node `node`.
    pub fn note(&self, node: usize) -> Option<&NotePoint> {
        self.notes.get(node)
    }

    /// Visible placed notes in descending importance order under `visible_mask`
    /// (an empty mask means all notes are visible, matching `GraphState::is_visible`).
    pub fn visible_notes<'a>(
        &'a self,
        visible_mask: &'a [bool],
    ) -> impl Iterator<Item = &'a NotePoint> + 'a {
        self.notes_by_importance
            .iter()
            .copied()
            .filter(move |&node| visible_mask.get(node).copied().unwrap_or(true))
            .map(|node| &self.notes[node])
    }

    /// Number of visible notes under `visible_mask`.
    #[allow(dead_code)]
    pub fn visible_note_count(&self, visible_mask: &[bool]) -> usize {
        if visible_mask.is_empty() {
            return self.notes.len();
        }
        (0..self.notes.len())
            .filter(|&node| visible_mask.get(node).copied().unwrap_or(true))
            .count()
    }

    /// Per-region counts of visible notes under `visible_mask`.
    #[allow(dead_code)]
    pub fn visible_region_counts(&self, visible_mask: &[bool]) -> Vec<usize> {
        let mut counts = vec![0usize; self.placement.regions.len()];
        for (node, note) in self.notes.iter().enumerate() {
            if visible_mask.get(node).copied().unwrap_or(true)
                && let Some(slot) = counts.get_mut(note.region as usize)
            {
                *slot += 1;
            }
        }
        counts
    }
}

/// Off-thread job that re-projects the current [`ShapeBuffer`] onto another [`GraphShape`]
/// without rebuilding adjacency, importance, lands, or filters.
#[derive(Debug)]
#[allow(dead_code)]
pub struct ShapeSwitchJob {
    pub(super) build: u64,
    pub(super) target: GraphShape,
    pub(super) source: Option<Arc<ShapeBuffer>>,
}

/// Finished off-thread shape re-projection, ready to be swapped into `GraphState` in O(1).
#[derive(Debug)]
#[allow(dead_code)]
pub struct BuiltShape {
    pub(super) build: u64,
    pub(super) buffer: Arc<ShapeBuffer>,
}

#[allow(dead_code)]
impl ShapeSwitchJob {
    /// Re-projects the buffer onto the target shape. Pure function; run off the UI thread.
    pub fn run(self) -> BuiltShape {
        let buffer = match self.source {
            Some(source) => Arc::new(source.with_shape(self.target)),
            None => Arc::new(ShapeBuffer::empty(self.target)),
        };
        BuiltShape {
            build: self.build,
            buffer,
        }
    }
}

/// Everything a graph derives from its note list. Built by [`PreparedGraph::build`] on any
/// thread, then swapped into a `GraphState` by `GraphState::apply`.
#[derive(Debug, Default)]
pub struct PreparedGraph {
    /// Per graph node, the index of its note in the snapshot.
    pub(super) indices: Vec<usize>,
    pub(super) entry: Vec<bool>,
    pub(super) edges: Vec<(usize, usize)>,
    pub(super) degree: Vec<u32>,
    pub(super) importance: Arc<Importance>,
    pub(super) neighbours: Vec<Vec<usize>>,
    pub(super) groups: Vec<usize>,
    pub(super) recent: Vec<bool>,
    pub(super) info: Vec<NodeInfo>,
    pub(super) folders: Vec<String>,
    /// The lands of the whole vault, also in an open region's graph.
    pub(super) lands: Arc<Lands>,
    pub(super) incident: Vec<Vec<u32>>,
    pub(super) by_path: HashMap<String, usize>,
    pub(super) input: Arc<GraphInput>,
    /// Immutable 3D shape and note buffers prepared off the UI thread.
    pub(super) shape_buffer: Option<Arc<ShapeBuffer>>,
}

impl PreparedGraph {
    /// The graph of `notes` (already filtered); `indices[i]` is where `notes[i]` sits in the
    /// snapshot it was taken from. `map_seed` is the vault's (`Snapshot::map_seed`).
    #[cfg(test)]
    pub fn build(
        notes: &[impl GraphFacts],
        critical: &[String],
        indices: Vec<usize>,
        map_seed: u64,
    ) -> Self {
        Self::build_with_shape(notes, critical, indices, map_seed, GraphShape::default())
    }

    /// Builds the filtered graph and its immutable 3D [`ShapeBuffer`] for `shape`.
    pub fn build_with_shape(
        notes: &[impl GraphFacts],
        critical: &[String],
        indices: Vec<usize>,
        map_seed: u64,
        shape: GraphShape,
    ) -> Self {
        let entry = entry_flags(notes);
        let edges = without_entry_edges(graph_edges(notes), &entry);
        let importance = importance(
            notes,
            &edges,
            critical,
            None,
            chrono::Utc::now().date_naive(),
            &ImportanceParams::default(),
        );
        let (degree, neighbours, incident) = link_lists(notes.len(), &edges);
        // The whole vault's notes, whatever the filter shows: hiding a land moves no other.
        let paths: Vec<&str> = notes.iter().map(|note| note.path()).collect();
        let lands = Lands::decide(&paths, &edges);
        let land_of = |index: usize| lands.land_of(index).unwrap_or(0);
        let info: Vec<NodeInfo> = notes
            .iter()
            .enumerate()
            .map(|(index, note)| NodeInfo {
                stem: Path::new(note.path())
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .unwrap_or(note.path())
                    .to_owned()
                    .into(),
                title: note.title().into(),
                folder: lands.list[land_of(index)].key.clone(),
                land: land_of(index),
                faded: note.faded(),
                thick: note.thick(),
                rebuild: note.rebuilt(),
            })
            .collect();
        let folders = lands.keys().map(str::to_owned).collect();
        let by_path = notes
            .iter()
            .enumerate()
            .map(|(index, note)| (note.path().to_owned(), index))
            .collect();
        let land_groups: Vec<usize> = (0..lands.list.len()).map(|i| lands.group(i)).collect();
        let groups = (0..notes.len()).map(|i| land_groups[land_of(i)]).collect();
        let today = chrono::Utc::now().date_naive();
        let recent: Vec<bool> = notes
            .iter()
            .map(|note| {
                [note.created(), note.checked()]
                    .into_iter()
                    .flatten()
                    .filter_map(|text| {
                        chrono::NaiveDate::parse_from_str(text.get(..10)?, "%Y-%m-%d").ok()
                    })
                    .any(|date| (today - date).num_days() <= 1)
            })
            .collect();
        let keys: Vec<&str> = (0..notes.len())
            .map(|index| lands.list[land_of(index)].key.as_ref())
            .collect();
        let map = graph_map(&lands, &keys, &edges, &importance, map_seed);
        let (regions, spawn_rank) = map.as_deref().map_or_else(Default::default, |map| {
            let ranks: Vec<u32> = (0..notes.len()).map(|i| importance.rank_of(i)).collect();
            region_slots(map, &keys, &ranks)
        });
        let input = Arc::new(GraphInput {
            keys: notes.iter().map(|note| note.path().to_owned()).collect(),
            edges: edges.clone(),
            center: entry.clone(),
            map,
            regions,
            spawn_rank,
            fixed: Vec::new(),
            part: false,
        });
        let shape_buffer = Some(Arc::new(ShapeBuffer::from_graph(
            shape,
            &lands,
            &paths,
            &info,
            &importance,
            &degree,
            &recent,
            &entry,
        )));
        Self {
            indices,
            entry,
            edges,
            degree,
            importance: Arc::new(importance),
            neighbours,
            groups,
            recent,
            info,
            folders,
            lands: Arc::new(lands),
            incident,
            by_path,
            input,
            shape_buffer,
        }
    }
}

/// Per node of `n`: its degree, its linked nodes (both directions, sorted, once each) and the
/// indices of the links touching it. A link from a node to itself counts only in `incident`.
pub(super) fn link_lists(
    n: usize,
    edges: &[(usize, usize)],
) -> (Vec<u32>, Vec<Vec<usize>>, Vec<Vec<u32>>) {
    let mut degree = vec![0u32; n];
    let mut neighbours = vec![Vec::new(); n];
    for &(from, to) in edges {
        if from == to {
            continue;
        }
        degree[from] += 1;
        degree[to] += 1;
        neighbours[from].push(to);
        neighbours[to].push(from);
    }
    for list in &mut neighbours {
        list.sort_unstable();
        list.dedup();
    }
    let mut incident = vec![Vec::new(); n];
    for (index, &(from, to)) in edges.iter().enumerate() {
        incident[from].push(index as u32);
        if to != from {
            incident[to].push(index as u32);
        }
    }
    (degree, neighbours, incident)
}

type Shared = Arc<Result<Snapshot, String>>;

/// One rebuild: the snapshot to turn into a graph and what the UI wants kept.
pub struct GraphJob {
    pub(super) epoch: u64,
    snapshot: Shared,
    selected: Option<String>,
    filter: GraphFilter,
    shape: GraphShape,
    /// Snapshots the UI thread replaced; freeing them here keeps that work off it.
    discard: Vec<Shared>,
}

/// A finished rebuild, ready to be applied in O(1).
pub struct BuiltGraph {
    pub(super) epoch: u64,
    pub(super) snapshot: Shared,
    pub(super) graph: PreparedGraph,
    pub(super) filter: GraphFilter,
    pub(super) visible_mask: Vec<bool>,
    pub(super) selected_at_start: Option<String>,
    /// The selection the job started with is still a note of the snapshot.
    pub(super) keep_selected: bool,
    /// The note to open when it is not.
    pub(super) fallback: Option<String>,
}

impl GraphJob {
    pub(super) fn new(
        epoch: u64,
        snapshot: Shared,
        selected: Option<String>,
        filter: GraphFilter,
        discard: Vec<Shared>,
    ) -> Self {
        Self {
            epoch,
            snapshot,
            selected,
            filter,
            shape: GraphShape::default(),
            discard,
        }
    }

    /// Selects the 3D [`GraphShape`] to prepare for this rebuild.
    #[allow(dead_code)]
    pub fn with_shape(mut self, shape: GraphShape) -> Self {
        self.shape = shape;
        self
    }

    /// The whole preparation, run on a background thread. Edges and importance cover the whole
    /// vault ("heat without node"), so hidden notes still count toward importance and toggling
    /// [`super::graph_filter::GraphFilter`] never rebuilds physics.
    pub fn run(self) -> BuiltGraph {
        let Self {
            epoch,
            snapshot,
            selected,
            filter,
            shape,
            discard,
        } = self;
        drop(discard);
        let (notes, critical, map_seed): (&[MemoryNote], &[String], u64) = match &*snapshot {
            Ok(snapshot) => (&snapshot.notes, &snapshot.critical, snapshot.map_seed),
            Err(_) => (&[], &[], 0),
        };
        let indices: Vec<usize> = (0..notes.len()).collect();
        // The graph reads facts, not bodies: `GraphNote` keeps the links and the title. A
        // snapshot from the disk index carries them already (its notes have no bodies).
        let indexed = match &*snapshot {
            Ok(snapshot) => snapshot
                .facts
                .as_deref()
                .filter(|facts| facts.len() == notes.len()),
            Err(_) => None,
        };
        let graph = match indexed {
            Some(facts) => {
                PreparedGraph::build_with_shape(facts, critical, indices, map_seed, shape)
            }
            None => {
                let lite = GraphNote::from_notes(notes);
                PreparedGraph::build_with_shape(&lite, critical, indices, map_seed, shape)
            }
        };
        let keep_selected = selected
            .as_ref()
            .is_some_and(|path| notes.iter().any(|note| &note.path == path));
        let fallback = default_selection(notes);
        let visible_mask = filter.visible_mask(notes, &graph.lands, chrono::Utc::now());
        BuiltGraph {
            epoch,
            snapshot,
            graph,
            filter,
            visible_mask,
            selected_at_start: selected,
            keep_selected,
            fallback,
        }
    }
}

/// Decides when a rebuild may start: at most one running, at most one start per
/// [`REBUILD_INTERVAL`], and only the latest request kept while it waits.
#[derive(Debug)]
pub struct RebuildGate {
    interval: Duration,
    dirty: bool,
    running: bool,
    waiting: bool,
    last_start: Option<Instant>,
}

/// What the caller should do about a pending rebuild.
#[derive(Debug, PartialEq)]
pub enum Gate {
    /// Nothing to start now (nothing asked, one is running, or a timer already waits).
    Idle,
    /// Too soon: call `poll` again after this long (once; the gate remembers it waits).
    Wait(Duration),
    /// Start one now.
    Start,
}

impl Default for RebuildGate {
    fn default() -> Self {
        Self::new(REBUILD_INTERVAL)
    }
}

impl RebuildGate {
    pub fn new(interval: Duration) -> Self {
        Self {
            interval,
            dirty: false,
            running: false,
            waiting: false,
            last_start: None,
        }
    }

    /// Something changed; a rebuild is wanted.
    pub fn request(&mut self) {
        self.dirty = true;
    }

    pub fn poll(&mut self, now: Instant) -> Gate {
        if !self.dirty || self.running {
            return Gate::Idle;
        }
        if let Some(last) = self.last_start {
            let since = now.saturating_duration_since(last);
            if since < self.interval {
                if self.waiting {
                    return Gate::Idle;
                }
                self.waiting = true;
                return Gate::Wait(self.interval - since);
            }
        }
        self.dirty = false;
        self.running = true;
        self.waiting = false;
        self.last_start = Some(now);
        Gate::Start
    }

    /// The timer a [`Gate::Wait`] asked for has run out.
    pub fn timer_fired(&mut self) {
        self.waiting = false;
    }

    /// The running rebuild has been applied (or dropped).
    pub fn finished(&mut self) {
        self.running = false;
    }

    #[cfg(test)]
    pub fn forget_clock(&mut self) {
        self.last_start = None;
    }
}

/// How many node-updates a card layout may cost. About a second of one core in the worst case,
/// off the UI thread, and once per graph.
const PREVIEW_WORK: usize = 240_000;
/// Fewer ticks than a full settle (about 300): the card is 160 pixels wide.
const PREVIEW_MAX_TICKS: usize = 150;

/// What the sidebar card needs to draw a graph that has no physics state yet.
#[derive(Debug)]
pub struct PreviewJob {
    pub(super) build: u64,
    pub(super) input: Arc<GraphInput>,
    pub(super) importance: Arc<Importance>,
}

/// The card's picture, computed once per graph. The card now draws the biome map, so only the
/// tests read this layout.
#[derive(Debug)]
pub struct PreviewLayout {
    pub(super) build: u64,
    #[cfg_attr(not(test), allow(dead_code))] // read by the tests
    pub dots: CardDots,
}

/// Sizes the card draws with; the view owns them.
#[derive(Clone, Copy, Debug)]
pub struct CardLimits {
    /// Above this many notes the card draws clusters instead of notes.
    pub point_limit: usize,
}

/// What the card draws: dots as (world position, node whose colour and size it takes).
#[derive(Clone, Debug, Default)]
pub struct CardDots {
    #[cfg_attr(not(test), allow(dead_code))] // read by the tests
    pub nodes: Vec<(Vec2, usize)>,
    /// The world rectangle the nodes span.
    #[cfg_attr(not(test), allow(dead_code))] // read by the tests
    pub bounds: (Vec2, Vec2),
}

impl PreviewJob {
    /// A seeded layout stopped after a bounded number of ticks. Runs on a background thread.
    pub fn run(self, limits: CardLimits) -> PreviewLayout {
        let n = self.input.keys.len();
        let mut sim = GraphSim::new(&self.input, GRAPH_SEED, Params::for_nodes(n));
        let ticks = (PREVIEW_WORK / n.max(1)).min(PREVIEW_MAX_TICKS);
        for _ in 0..ticks {
            if sim.asleep() {
                break;
            }
            sim.step();
        }
        let positions = sim.positions();
        let bounds = bounds_of(positions);
        let dots = card_dots(positions, bounds, &self.importance, limits, |level| {
            Rc::new(Clusters::build(
                positions,
                &self.importance,
                &self.input.edges,
                &[],
                2f32.powi(level),
            ))
        });
        PreviewLayout {
            build: self.build,
            dots,
        }
    }
}

/// The smallest and largest world coordinates of `points`.
pub fn bounds_of(points: &[Vec2]) -> (Vec2, Vec2) {
    let (mut lo, mut hi) = ([f32::MAX; 2], [f32::MIN; 2]);
    for p in points {
        for axis in 0..2 {
            lo[axis] = lo[axis].min(p[axis]);
            hi[axis] = hi[axis].max(p[axis]);
        }
    }
    if points.is_empty() {
        ([0.0; 2], [0.0; 2])
    } else {
        (lo, hi)
    }
}

/// The dots the sidebar card draws for `positions`. A big graph uses the layout's clusters
/// about 160 to the side (`clusters` builds them for a cell level), hubs on top.
pub fn card_dots(
    positions: &[Vec2],
    bounds: (Vec2, Vec2),
    importance: &Importance,
    limits: CardLimits,
    clusters: impl FnOnce(i32) -> Rc<Clusters>,
) -> CardDots {
    let (lo, hi) = bounds;
    if positions.len() <= limits.point_limit {
        return CardDots {
            nodes: positions.iter().copied().zip(0..).collect(),
            bounds,
        };
    }
    let span = (hi[0] - lo[0]).max(hi[1] - lo[1]).max(1.0);
    let clusters = clusters((span / 160.0).log2().ceil() as i32);
    let points = &clusters.points;
    let mut order: Vec<usize> = (0..points.len()).collect();
    order.sort_by_key(|&k| (std::cmp::Reverse(importance.rank_of(points[k].best)), k));
    let nodes = order
        .iter()
        .map(|&k| (points[k].at, points[k].best))
        .collect();
    CardDots { nodes, bounds }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(ms: u64, start: Instant) -> Instant {
        start + Duration::from_millis(ms)
    }

    #[test]
    fn the_gate_starts_at_once_then_at_most_ten_a_second() {
        let start = Instant::now();
        let mut gate = RebuildGate::default();
        assert_eq!(gate.poll(at(0, start)), Gate::Idle, "nothing asked");
        gate.request();
        assert_eq!(gate.poll(at(0, start)), Gate::Start);
        gate.finished();

        // A burst: a change every 3 ms for a second, polled each time and when timers fire.
        let mut starts = 1;
        let mut wake: Option<u64> = None;
        for ms in 1..=1000 {
            gate.request();
            if wake == Some(ms) {
                gate.timer_fired();
                wake = None;
            }
            match gate.poll(at(ms, start)) {
                Gate::Start => {
                    starts += 1;
                    gate.finished();
                }
                Gate::Wait(after) => {
                    assert!(wake.is_none(), "one timer at a time");
                    wake = Some(ms + after.as_millis() as u64);
                }
                Gate::Idle => {}
            }
        }
        // The first start plus one per 100 ms.
        assert!((10..=11).contains(&starts), "{starts} rebuilds in a second");
    }

    #[test]
    fn one_rebuild_runs_at_a_time_and_the_last_request_is_kept() {
        let start = Instant::now();
        let mut gate = RebuildGate::default();
        gate.request();
        assert_eq!(gate.poll(at(0, start)), Gate::Start);
        // Many requests while it runs: nothing else starts, even long after.
        for _ in 0..50 {
            gate.request();
        }
        assert_eq!(gate.poll(at(5_000, start)), Gate::Idle);
        gate.finished();
        // The requests made meanwhile are one rebuild, due at once (the interval has passed).
        assert_eq!(gate.poll(at(5_000, start)), Gate::Start);
        gate.finished();
        assert_eq!(gate.poll(at(9_000, start)), Gate::Idle);
    }

    #[test]
    fn a_request_inside_the_interval_waits_for_what_is_left_of_it() {
        let start = Instant::now();
        let mut gate = RebuildGate::default();
        gate.request();
        assert_eq!(gate.poll(at(0, start)), Gate::Start);
        gate.finished();
        gate.request();
        assert_eq!(
            gate.poll(at(30, start)),
            Gate::Wait(Duration::from_millis(70))
        );
        assert_eq!(gate.poll(at(40, start)), Gate::Idle, "the timer is armed");
        gate.timer_fired();
        assert_eq!(gate.poll(at(100, start)), Gate::Start);
    }

    #[test]
    fn empty_vault_prepares_complete_shape_buffer_across_all_shapes() {
        use super::super::graph_shape::BASE_REGIONS;

        for shape in [GraphShape::Brain, GraphShape::World, GraphShape::Galaxy] {
            let empty: &[GraphNote] = &[];
            let prepared = PreparedGraph::build_with_shape(empty, &[], Vec::new(), 0, shape);
            let buffer = prepared
                .shape_buffer
                .as_ref()
                .expect("empty vault still prepares a complete shape buffer");
            assert_eq!(buffer.shape, shape);
            assert_eq!(buffer.regions().len(), BASE_REGIONS);
            assert!(buffer.decorative.len() > 1000);
            if shape == GraphShape::World {
                assert!(buffer.background().len() > 5000);
            } else {
                assert!(buffer.background().is_empty());
            }
            assert!(buffer.notes.is_empty());
            assert!(buffer.notes_by_importance.is_empty());
            assert_eq!(buffer.region_notes.len(), BASE_REGIONS);
            assert!(buffer.region_notes.iter().all(Vec::is_empty));
            let mut covered = 0usize;
            for region in 0..BASE_REGIONS {
                let dots = buffer.region_dots(region);
                assert!(dots.iter().all(|dot| dot.region as usize == region));
                covered += dots.len();
            }
            assert_eq!(covered, buffer.decorative.len());
        }
    }

    fn test_note(path: &str, body: &str, front: &str) -> MemoryNote {
        use roomia_core::vault::{note::Note, stale::Staleness};

        MemoryNote {
            path: path.into(),
            note: Note::parse(&format!("---\n{front}\n---\n{body}")),
            state: Staleness::Fresh,
        }
    }

    #[test]
    fn graph_job_prepares_immutable_shape_and_note_buffers_with_adjacency_and_filtering() {
        use std::path::PathBuf;

        let notes = vec![
            test_note("decisions/a.md", "[[modules/b]]", ""),
            test_note("modules/b.md", "[[decisions/a]] [[sessions/s1]]", ""),
            test_note("sessions/s1.md", "[[decisions/a]]", ""),
            test_note("Start.md", "[[decisions/a]] [[modules/b]]", ""),
        ];
        let snapshot = Arc::new(Ok(Snapshot::new(
            PathBuf::new(),
            notes,
            false,
            Vec::new(),
            42,
        )));
        let built = GraphJob::new(1, snapshot, None, GraphFilter::default(), Vec::new())
            .with_shape(GraphShape::World)
            .run();
        let buffer = built
            .graph
            .shape_buffer
            .as_ref()
            .expect("GraphJob builds shape buffer off-thread");
        assert_eq!(buffer.shape, GraphShape::World);
        assert_eq!(buffer.notes.len(), 4);
        assert!(buffer.background().len() > 5000);

        // Real adjacency is preserved and every edge endpoint addresses the note buffer directly.
        assert!(!built.graph.edges.is_empty());
        for &(from, to) in &built.graph.edges {
            assert_eq!(buffer.note(from).expect("from note").node, from);
            assert_eq!(buffer.note(to).expect("to note").node, to);
        }
        for (i, item) in buffer.notes.iter().enumerate() {
            assert_eq!(item.node, i);
            assert_eq!(item.degree, built.graph.degree[i]);
            assert_eq!(item.importance_rank, built.graph.importance.rank_of(i));
            assert_eq!(item.entry, built.graph.entry[i]);
            assert!(item.position.iter().all(|c| c.is_finite()));
        }

        // Importance order is precomputed for bounded note projection.
        assert_eq!(buffer.notes_by_importance.len(), 4);
        for pair in buffer.notes_by_importance.windows(2) {
            let a = buffer.notes[pair[0]];
            let b = buffer.notes[pair[1]];
            assert!((a.importance_rank, a.node) <= (b.importance_rank, b.node));
        }

        // Default GraphFilter hides sessions/s1.md while keeping it in the immutable buffer.
        assert_eq!(built.visible_mask, vec![true, true, false, true]);
        assert_eq!(buffer.visible_note_count(&built.visible_mask), 3);
        let visible_nodes: Vec<usize> = buffer
            .visible_notes(&built.visible_mask)
            .map(|n| n.node)
            .collect();
        assert_eq!(visible_nodes.len(), 3);
        assert!(!visible_nodes.contains(&2));
        let region_counts = buffer.visible_region_counts(&built.visible_mask);
        assert_eq!(region_counts.iter().sum::<usize>(), 3);
    }

    #[test]
    fn shape_buffer_with_shape_preserves_regions_order_and_round_trips() {
        let notes = vec![
            test_note("decisions/one.md", "[[modules/two]]", ""),
            test_note("modules/two.md", "[[concepts/three]]", ""),
            test_note("concepts/three.md", "", ""),
        ];
        let prepared = PreparedGraph::build_with_shape(
            &notes,
            &[],
            (0..notes.len()).collect(),
            7,
            GraphShape::Brain,
        );
        let brain = prepared.shape_buffer.expect("brain buffer");
        let world = brain.with_shape(GraphShape::World);
        let galaxy = world.with_shape(GraphShape::Galaxy);
        let back = galaxy.with_shape(GraphShape::Brain);

        assert_eq!(brain.region_map(), world.region_map());
        assert_eq!(brain.region_map(), galaxy.region_map());
        assert_eq!(brain.notes_by_importance, world.notes_by_importance);
        assert_eq!(brain.region_notes, galaxy.region_notes);
        assert_eq!(*brain, back);

        for i in 0..notes.len() {
            assert_eq!(brain.notes[i].region, world.notes[i].region);
            assert_eq!(brain.notes[i].region, galaxy.notes[i].region);
            assert_eq!(brain.notes[i].degree, world.notes[i].degree);
            assert_eq!(
                brain.notes[i].importance_rank,
                galaxy.notes[i].importance_rank
            );
            assert_ne!(brain.notes[i].position, world.notes[i].position);
            assert_ne!(world.notes[i].position, galaxy.notes[i].position);
        }
    }

    #[test]
    fn preparation_accounts_for_every_note_and_addresses_it_independently_of_order() {
        use super::super::graph_shape::MAX_REGIONS;

        let mut notes: Vec<MemoryNote> = (0..20)
            .flat_map(|folder| {
                (0..2).map(move |note| test_note(&format!("f{folder:02}/{note}.md"), "", ""))
            })
            .collect();
        let prepare = |notes: &[MemoryNote]| {
            let indices = (0..notes.len()).collect();
            PreparedGraph::build_with_shape(notes, &[], indices, 7, GraphShape::Galaxy)
                .shape_buffer
                .expect("shape buffer")
        };
        let buffer = prepare(&notes);
        assert_eq!(
            buffer.coverage(),
            NoteCoverage {
                notes: 40,
                addressed: 40,
                overflow_folders: 20 - MAX_REGIONS,
                overflow_notes: 2 * (20 - MAX_REGIONS),
            }
        );
        for (index, region) in buffer.regions().iter().enumerate() {
            assert_eq!(region.note_count, buffer.region_notes(index).len());
        }

        notes.reverse();
        let reversed = prepare(&notes);
        assert_eq!(buffer.regions(), reversed.regions());
        for (node, item) in buffer.notes.iter().enumerate() {
            let other = reversed.note(notes.len() - 1 - node).expect("same note");
            assert_eq!(item.identity_hash, other.identity_hash);
            assert_eq!(item.region, other.region);
            assert_eq!(item.position, other.position);
        }
    }
}
