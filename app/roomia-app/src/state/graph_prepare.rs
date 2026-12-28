//! Preparing the Memory graph off the UI thread (T45).
//!
//! Reading a vault gives a [`Snapshot`]. Everything the graph derives from it (the edge list,
//! importance, neighbours, per-note draw facts, the sim's input) is O(notes + links), and at 50k
//! notes it took hundreds of milliseconds on the UI thread. Here that work is a pure function a
//! background task runs ([`GraphJob::run`]); the UI thread only swaps the finished
//! [`PreparedGraph`] in (`GraphState::apply`, a handful of pointer swaps).
//!
//! A burst of changes (a vault polled while an agent writes notes, a toggle clicked twice)
//! must not start a rebuild per change: [`RebuildGate`] starts at most one every
//! [`REBUILD_INTERVAL`] (ten a second), runs one at a time and keeps only the latest request.
//!
//! The sidebar card never drives the physics. When there is no physics state to draw it asks for
//! a [`PreviewJob`]: a bounded, seeded layout computed once per graph (`PreviewLayout`).

use std::{
    collections::HashMap,
    path::Path,
    rc::Rc,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use super::graph_entry::{entry_flags, without_entry_edges};
use super::graph_filter::GraphFilter;
use super::graph_importance::{Importance, ImportanceParams, WORLD_RADIUS, importance};
use super::graph_map::{BiomeMap, MapCache};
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
}

impl PreparedGraph {
    /// The graph of `notes` (already filtered); `indices[i]` is where `notes[i]` sits in the
    /// snapshot it was taken from. `map_seed` is the vault's (`Snapshot::map_seed`).
    pub fn build(
        notes: &[impl GraphFacts],
        critical: &[String],
        indices: Vec<usize>,
        map_seed: u64,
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
        let info = notes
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
        let recent = notes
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
            discard,
        }
    }

    /// The whole preparation. Runs on a background thread.
    ///
    /// Edges and importance are computed once over the entire vault ("heat without node"),
    /// so backlinks from hidden sessions/notes still contribute to importance and toggling
    /// [`super::graph_filter::GraphFilter`] never rebuilds physics.
    pub fn run(self) -> BuiltGraph {
        let Self {
            epoch,
            snapshot,
            selected,
            filter,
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
            Some(facts) => PreparedGraph::build(facts, critical, indices, map_seed),
            None => {
                let lite = GraphNote::from_notes(notes);
                PreparedGraph::build(&lite, critical, indices, map_seed)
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
#[allow(dead_code)]
pub struct PreviewLayout {
    pub(super) build: u64,
    pub dots: CardDots,
}

/// Sizes the card draws with; the view owns them.
#[derive(Clone, Copy, Debug)]
pub struct CardLimits {
    /// Above this many notes the card draws clusters instead of notes.
    pub point_limit: usize,
    /// Most links the clustered card draws.
    pub point_edges: usize,
}

/// What the card draws: dots as (world position, node whose colour and size it takes) and links
/// between dots.
#[derive(Clone, Debug, Default)]
#[allow(dead_code)]
pub struct CardDots {
    pub nodes: Vec<(Vec2, usize)>,
    pub edges: Vec<(usize, usize)>,
    /// The world rectangle the nodes span.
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
        let dots = card_dots(
            positions,
            bounds,
            &self.importance,
            &self.input.edges,
            limits,
            |level| {
                Rc::new(Clusters::build(
                    positions,
                    &self.importance,
                    &self.input.edges,
                    &[],
                    2f32.powi(level),
                ))
            },
        );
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

/// The dots and links the sidebar card draws for `positions`. A big graph is drawn as the
/// layout's clusters about 160 to the side (`clusters` builds them for a cell level), hubs on
/// top, a link per pair of clusters.
pub fn card_dots(
    positions: &[Vec2],
    bounds: (Vec2, Vec2),
    importance: &Importance,
    edges: &[(usize, usize)],
    limits: CardLimits,
    clusters: impl FnOnce(i32) -> Rc<Clusters>,
) -> CardDots {
    let (lo, hi) = bounds;
    if positions.len() <= limits.point_limit {
        return CardDots {
            nodes: positions.iter().copied().zip(0..).collect(),
            edges: edges.to_vec(),
            bounds,
        };
    }
    let span = (hi[0] - lo[0]).max(hi[1] - lo[1]).max(1.0);
    let clusters = clusters((span / 160.0).log2().ceil() as i32);
    let points = &clusters.points;
    let mut order: Vec<usize> = (0..points.len()).collect();
    order.sort_by_key(|&k| (std::cmp::Reverse(importance.rank_of(points[k].best)), k));
    let mut slot = vec![0; points.len()];
    for (at, &k) in order.iter().enumerate() {
        slot[k] = at;
    }
    let nodes = order
        .iter()
        .map(|&k| (points[k].at, points[k].best))
        .collect();
    let edges = (0..points.len())
        .flat_map(|k| {
            let slot = &slot;
            clusters
                .links(k)
                .iter()
                .filter(move |&&(other, _)| k < other as usize)
                .map(move |&(other, _)| (slot[k], slot[other as usize]))
        })
        .take(limits.point_edges)
        .collect();
    CardDots {
        nodes,
        edges,
        bounds,
    }
}

#[allow(dead_code)] // The card paints a globe now; only tests read the dot radius.
/// The card's dot radius for a node: 1.6 to 3.6 px across the world radius range.
pub fn card_radius(score: f32) -> f32 {
    let (small, large) = WORLD_RADIUS;
    1.6 + 2.0 * (super::graph_importance::world_radius(score) - small) / (large - small)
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
}
