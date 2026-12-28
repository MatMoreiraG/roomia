//! The Memory tab graph's physics and camera, with no GPUI types.
//!
//! [`GraphSim`] is a force-directed layout: springs along links, many-body repulsion through a
//! Barnes-Hut quadtree, velocity damping and cooling (`alpha`). One [`GraphSim::step`] is one
//! fixed tick; the same seed, graph and inputs always give the same positions. It falls asleep
//! when it has cooled and its nodes barely move, and stays asleep until it is woken (drag, new
//! data, resize).
//!
//! With a biome map (`GraphInput::map`, the normal case) the layout works in map units and every
//! note lives in its folder's region:
//! - a new note is born at [`BiomeMap::spawn`] inside its region (important notes nearer the
//!   core), so a graph too big for physics is already laid out, without a single step;
//! - repulsion acts within a region only, and a weak pull draws each note toward its region's
//!   core;
//! - the coast is a wall: a step that would leave the region slides along it or stops, and a
//!   note outside (dropped there by a drag) is pulled back in, cooled or not;
//! - a link across regions pulls with a capped force, so linked notes lean toward the facing
//!   coasts instead of dragging regions together;
//! - each region scales its repulsion and link length to its note count and area, so a crowded
//!   region packs tighter instead of spilling over and a sparse one spreads out.
//!
//! Without a map (tests, a graph with no notes yet) the nodes are laid out freely around the
//! origin with a weak centre pull.
//!
//! [`SimRunner`] steps a sim on its own thread at a fixed rate and publishes positions. While the
//! sim sleeps the thread blocks on its command channel, so an idle graph costs nothing.
//!
//! [`Camera`] maps world to screen and back, and animates zoom, inertia and fitting.

use std::{
    collections::HashMap,
    fmt,
    sync::{
        Arc, Mutex, MutexGuard,
        mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use super::graph_lens::Lens;
use super::graph_map::{BiomeMap, OCEAN};

pub type Vec2 = [f32; 2];

/// Tuning of the forces. World units are roughly logical pixels at zoom 1.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Params {
    /// Rest length of a link.
    pub link_distance: f32,
    /// Many-body strength; negative repels.
    pub charge: f32,
    /// Barnes-Hut opening angle: a cell is treated as one body when `size / distance < theta`.
    pub theta: f32,
    /// Pull toward the region's core (with a map).
    pub core_strength: f32,
    /// Pull toward the origin (without a map).
    pub center_strength: f32,
    /// Share of the velocity lost every tick.
    pub velocity_decay: f32,
    /// How fast `alpha` moves toward its target every tick.
    pub alpha_decay: f32,
    /// Below this the sim counts as cooled.
    pub alpha_min: f32,
    /// Mean squared speed (world units per tick) under which a cool sim sleeps.
    pub sleep_energy: f32,
    /// Speed limit, world units per tick.
    pub max_speed: f32,
}

/// Above this many nodes the layout cools about three times faster and then stays frozen
/// until it is woken (drag, new data, resize): a tick costs tens of milliseconds there, and a
/// long settle would keep the view redrawing every node for many seconds.
pub const FREEZE_LIMIT: usize = 10_000;

impl Params {
    /// The default tuning, cooling faster for graphs above [`FREEZE_LIMIT`] nodes.
    pub fn for_nodes(nodes: usize) -> Self {
        let mut params = Self::default();
        if nodes > FREEZE_LIMIT {
            params.alpha_decay = 1.0 - 0.001_f32.powf(1.0 / 100.0);
            params.sleep_energy *= 4.0;
        }
        params
    }
}

impl Default for Params {
    fn default() -> Self {
        Self {
            link_distance: 42.0,
            charge: -70.0,
            theta: 0.9,
            core_strength: 0.05,
            center_strength: 0.012,
            velocity_decay: 0.4,
            // About 300 ticks (five seconds at 60 Hz) from 1 to `alpha_min`.
            alpha_decay: 1.0 - 0.001_f32.powf(1.0 / 300.0),
            alpha_min: 0.001,
            sleep_energy: 0.0004,
            max_speed: 60.0,
        }
    }
}

/// The graph handed to a sim: one key per node, links by node index and, normally, the biome map
/// the nodes live in.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GraphInput {
    pub keys: Vec<String>,
    pub edges: Vec<(usize, usize)>,
    /// Entry pages: born at the map's centre, and with a map no force moves them (they have no
    /// links either, see `graph_entry`).
    pub center: Vec<bool>,
    /// The biome map, in the same world units as the positions. `None` lays the nodes out
    /// freely around the origin.
    pub map: Option<Arc<BiomeMap>>,
    /// Per node, its region in `map` ([`OCEAN`] for none, which holds it still like an entry
    /// page). Missing entries count as none.
    pub regions: Vec<u8>,
    /// Per node, its place among its region's notes by importance, 0 (the best) to 1: where
    /// [`BiomeMap::spawn`] puts it. See `map_level::region_slots`.
    pub spawn_rank: Vec<f32>,
    /// Per node, a spot it is held at: no force moves it and it pushes nothing, but its links
    /// still pull the other end. These are an open region's ghosts (`map_level::ghost_spot`).
    /// Missing entries are free.
    pub fixed: Vec<Option<Vec2>>,
    /// This graph is a part of a bigger one (an open region). The nodes it leaves out keep
    /// their positions aside, by key, for when the whole graph comes back; a graph that is not
    /// a part takes them back and forgets the rest.
    pub part: bool,
}

/// Alpha after new data arrives in a running layout: warm enough to place new nodes, cool
/// enough to keep the rest where the eye left it.
const REHEAT: f32 = 0.4;
/// Share of a region's equal-area radius its notes fill when they settle: snug interior fill
/// with almost no empty margin inside the coastline.
const REGION_FILL: f32 = 0.90;
/// Bounds on a region's repulsion scale on the whole map and when opened as a section.
const REGION_CHARGE: (f32, f32) = (1e-3, 1.5);
const OPEN_REGION_CHARGE_MAX: f32 = 6.0;
/// Desired centre-to-centre node separation (world units) before allowing overlap when full.
const MAP_MIN_SEP: f32 = 14.0;
const OPEN_MIN_SEP: f32 = 28.0;
/// The most a link across regions is stretched for its pull, in units of its rest length:
/// enough to lean the two notes toward the facing coasts, not to drag them onto the coast.
const CROSS_STRETCH: f32 = 1.0;
/// In an open region, the strength all of a note's links to ghosts share at most (each takes
/// `GHOST_PULL / degree`): a lean toward the coast they cross, not a drag onto it.
const GHOST_PULL: f32 = 0.25;
/// Share of an open region's link stiffness counted as a pull toward its core when its
/// repulsion is scaled: links pull with less than their full stretch (they rest at a length), so
/// counting all of it presses half the notes onto the coast.
const LINK_HOLD: f32 = 0.5;
/// Pull per tick toward the core for a note outside its region. Not cooled by `alpha`, so a note
/// dropped in the ocean always goes home.
const WALL_PULL: f32 = 0.02;
/// Ticks a woken sim may keep stepping because a note is still outside its region, after it
/// has otherwise cooled. A guard: a note pulled home gets there in well under a hundred.
const HOMING_TICKS: u32 = 600;
/// Alpha kept while a node is held.
const DRAG_ALPHA: f32 = 0.3;
/// Deepest quadtree level; deeper points share a cell.
const MAX_DEPTH: u32 = 24;
const NONE: u32 = u32::MAX;
/// Ticks in a row, once cool, that the nodes must barely move before the sim falls asleep. A
/// single quiet tick can be a turning point; a few in a row is a layout that has settled.
pub const SETTLE_TICKS: u32 = 8;

/// A set of nodes that repel each other and are pulled toward one point: a region of the map,
/// or the whole graph without a map.
#[derive(Clone, Debug)]
struct Zone {
    /// The region of the map, `None` without a map.
    region: Option<u8>,
    /// Where the pull draws the nodes: the region's core, or the origin.
    core: Vec2,
    /// Pull toward `core` per unit of distance, before cooling.
    pull: f32,
    /// Repulsion scale; link rest lengths scale with its square root, so the layout keeps its
    /// shape and only its size changes.
    charge: f32,
}

#[derive(Clone)]
pub struct GraphSim {
    params: Params,
    seed: u64,
    keys: Vec<String>,
    pos: Vec<Vec2>,
    vel: Vec<Vec2>,
    edges: Vec<(u32, u32)>,
    center: Vec<bool>,
    map: Option<Arc<BiomeMap>>,
    /// Per node, as given (see [`GraphInput::regions`]).
    regions: Vec<u8>,
    spawn_rank: Vec<f32>,
    /// Per node, as given (see [`GraphInput::fixed`]).
    fixed: Vec<Option<Vec2>>,
    part: bool,
    /// Where the nodes a part left out were, by key (see [`GraphInput::part`]).
    parked: HashMap<String, Vec2>,
    zones: Vec<Zone>,
    /// Per node, its index in `zones`, or `NONE` for a node no force moves.
    zone_of: Vec<u32>,
    /// Per zone, its nodes in index order.
    members: Vec<Vec<u32>>,
    /// Per link: its strength and the share of the correction the target takes.
    link_strength: Vec<f32>,
    link_bias: Vec<f32>,
    /// Per link: its rest length, and the most stretch its pull counts (links across regions).
    link_rest: Vec<f32>,
    link_reach: Vec<f32>,
    degree: Vec<u32>,
    alpha: f32,
    alpha_target: f32,
    pinned: Option<(usize, Vec2)>,
    asleep: bool,
    energy: f32,
    /// Ticks in a row with the nodes under `sleep_energy` while cool (see [`SETTLE_TICKS`]).
    quiet: u32,
    steps: u64,
    /// Notes outside their region at the last tick, and the ticks spent cooled waiting for
    /// them (see [`HOMING_TICKS`]).
    outside: usize,
    homing: u32,
    tree: QuadTree,
    /// Per-tick scratch: one zone's positions, and whether each node was inside its region.
    scratch: Vec<Vec2>,
    inside: Vec<bool>,
}

impl fmt::Debug for GraphSim {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GraphSim")
            .field("nodes", &self.pos.len())
            .field("edges", &self.edges.len())
            .field("map", &self.map.is_some())
            .field("alpha", &self.alpha)
            .field("asleep", &self.asleep)
            .field("steps", &self.steps)
            .finish()
    }
}

impl GraphSim {
    pub fn new(input: &GraphInput, seed: u64, params: Params) -> Self {
        let mut sim = Self {
            params,
            seed,
            keys: Vec::new(),
            pos: Vec::new(),
            vel: Vec::new(),
            edges: Vec::new(),
            center: Vec::new(),
            map: None,
            regions: Vec::new(),
            spawn_rank: Vec::new(),
            fixed: Vec::new(),
            part: false,
            parked: HashMap::new(),
            zones: Vec::new(),
            zone_of: Vec::new(),
            members: Vec::new(),
            link_strength: Vec::new(),
            link_bias: Vec::new(),
            link_rest: Vec::new(),
            link_reach: Vec::new(),
            degree: Vec::new(),
            alpha: 1.0,
            alpha_target: 0.0,
            pinned: None,
            asleep: false,
            energy: 0.0,
            quiet: 0,
            steps: 0,
            outside: 0,
            homing: 0,
            tree: QuadTree::default(),
            scratch: Vec::new(),
            inside: Vec::new(),
        };
        sim.set_graph(input, false);
        sim.alpha = 1.0;
        sim
    }

    /// Replaces the graph. With `keep`, nodes whose key is already here keep their position and
    /// speed, and nodes a part left out (see [`GraphInput::part`]) come back where they were;
    /// new ones start next to a placed neighbour (in the same region), else where the map
    /// spawns them (without a map, around the origin). A fixed node sits at its spot, and the
    /// spot is never carried into the next graph.
    pub fn set_graph(&mut self, input: &GraphInput, keep: bool) {
        let n = input.keys.len();
        let old_keys = std::mem::take(&mut self.keys);
        let old_fixed = std::mem::take(&mut self.fixed);
        let old: HashMap<&str, usize> = if keep {
            old_keys
                .iter()
                .enumerate()
                .map(|(index, key)| (key.as_str(), index))
                .collect()
        } else {
            HashMap::new()
        };
        self.map = input.map.clone();
        self.regions = (0..n)
            .map(|index| input.regions.get(index).copied().unwrap_or(OCEAN))
            .collect();
        self.spawn_rank = (0..n)
            .map(|index| input.spawn_rank.get(index).copied().unwrap_or(0.5))
            .collect();
        self.center = (0..n)
            .map(|index| input.center.get(index).copied().unwrap_or(false))
            .collect();
        self.fixed = (0..n)
            .map(|index| input.fixed.get(index).copied().flatten())
            .collect();
        self.part = input.part;
        self.edges = input
            .edges
            .iter()
            .filter(|(from, to)| *from < n && *to < n && from != to)
            .map(|&(from, to)| (from as u32, to as u32))
            .collect();
        self.degree = vec![0; n];
        for &(from, to) in &self.edges {
            self.degree[from as usize] += 1;
            self.degree[to as usize] += 1;
        }
        self.link_strength = self
            .edges
            .iter()
            .map(|&(from, to)| {
                1.0 / self.degree[from as usize]
                    .min(self.degree[to as usize])
                    .max(1) as f32
            })
            .collect();
        self.link_bias = self
            .edges
            .iter()
            .map(|&(from, to)| {
                let from = self.degree[from as usize] as f32;
                let to = self.degree[to as usize] as f32;
                from / (from + to)
            })
            .collect();
        // A fixed end takes none of a link's correction: the free end takes all of it.
        for (link, &(from, to)) in self.edges.iter().enumerate() {
            match (
                self.fixed[from as usize].is_some(),
                self.fixed[to as usize].is_some(),
            ) {
                (true, false) => self.link_bias[link] = 1.0,
                (false, true) => self.link_bias[link] = 0.0,
                _ => {}
            }
        }
        self.build_zones(n);

        let mut pos = vec![[f32::NAN, f32::NAN]; n];
        let mut vel = vec![[0.0, 0.0]; n];
        let mut known = 0;
        // Old nodes whose free position went on into this graph.
        let mut carried = vec![false; old_keys.len()];
        let was_free = |before: usize| old_fixed.get(before).is_none_or(Option::is_none);
        for (index, key) in input.keys.iter().enumerate() {
            if let Some(spot) = self.fixed[index] {
                pos[index] = spot;
                known += 1;
                continue;
            }
            if let Some(&before) = old.get(key.as_str())
                && was_free(before)
                && let Some(&point) = self.pos.get(before)
            {
                pos[index] = point;
                vel[index] = self.vel[before];
                carried[before] = true;
                known += 1;
            } else if keep && let Some(point) = self.parked.remove(key.as_str()) {
                pos[index] = point;
                known += 1;
            }
        }
        // Free nodes that did not go on (left out, or held as a ghost now) wait aside.
        if keep {
            for (before, key) in old_keys.iter().enumerate() {
                if !carried[before]
                    && was_free(before)
                    && let Some(&point) = self.pos.get(before)
                {
                    self.parked.insert(key.clone(), point);
                }
            }
        }
        if !self.part {
            self.parked.clear();
        }
        // Linked nodes, in link order, to start a new node beside a placed neighbour. With a
        // map, a whole new graph is spawned by the map instead, the same layout a graph over the
        // physics cap keeps.
        let neighbours = (known < n && (known > 0 || self.map.is_none())).then(|| {
            let mut lists = vec![Vec::new(); n];
            for &(from, to) in &self.edges {
                lists[from as usize].push(to);
                lists[to as usize].push(from);
            }
            lists
        });
        for index in 0..n {
            if !pos[index][0].is_nan() {
                continue;
            }
            let key_hash = hash(&input.keys[index]);
            let mut random = Random::new(self.seed ^ key_hash);
            let neighbour = neighbours.as_ref().and_then(|lists| {
                lists[index].iter().find_map(|&other| {
                    let other = other as usize;
                    (!pos[other][0].is_nan() && self.zone_of[other] == self.zone_of[index])
                        .then_some(pos[other])
                })
            });
            let zone = self.zone_of[index];
            let scale = self
                .zones
                .get(zone as usize)
                .map_or(1.0, |zone| zone.charge.sqrt());
            let jitter = |base: Vec2, spread: f32, random: &mut Random| {
                let angle = random.next() * std::f32::consts::TAU;
                let distance = spread * random.next().sqrt();
                [
                    base[0] + angle.cos() * distance,
                    base[1] + angle.sin() * distance,
                ]
            };
            let near = self.params.link_distance * 0.5 * scale;
            pos[index] = match (&self.map, self.zone(index)) {
                // In a region: beside a placed neighbour if that spot is on the land, else
                // where the map spawns the note.
                (Some(map), Some(region)) => neighbour
                    .map(|point| jitter(point, near, &mut random))
                    .filter(|&point| map.inside(region, point))
                    .unwrap_or_else(|| map.spawn(region, key_hash, self.spawn_rank[index])),
                // Entry pages and notes without land: the map's centre.
                (Some(_), None) => jitter([0.0, 0.0], near, &mut random),
                (None, _) => match neighbour {
                    Some(point) => jitter(point, near, &mut random),
                    None if self.center[index] => jitter([0.0, 0.0], near, &mut random),
                    None => jitter(
                        [0.0, 0.0],
                        self.params.link_distance * (1.0 + (n as f32).sqrt() * 0.15),
                        &mut random,
                    ),
                },
            };
        }
        self.pos = pos;
        self.vel = vel;
        self.inside = vec![true; n];
        self.keys = input.keys.clone();
        if self
            .pinned
            .is_some_and(|(node, _)| node >= n || self.fixed[node].is_some())
        {
            self.pinned = None;
        }
        if keep {
            self.alpha = self.alpha.max(REHEAT);
        }
        self.wake();
    }

    /// The region a node lives in, if it is held in one (with a map, not an entry page).
    fn zone(&self, node: usize) -> Option<u8> {
        self.zones
            .get(self.zone_of[node] as usize)
            .and_then(|zone| zone.region)
    }

    /// Sorts the nodes into zones and sets each link's rest length and reach. Needs `map`,
    /// `regions`, `center` and `edges` for `n` nodes.
    fn build_zones(&mut self, n: usize) {
        let charge = self.params.charge.abs().max(1e-6);
        match &self.map {
            None => {
                self.zones = vec![Zone {
                    region: None,
                    core: [0.0, 0.0],
                    pull: self.params.center_strength,
                    charge: 1.0,
                }];
                self.zone_of = (0..n)
                    .map(|node| if self.fixed[node].is_some() { NONE } else { 0 })
                    .collect();
                self.members = vec![
                    (0..n as u32)
                        .filter(|&node| self.fixed[node as usize].is_none())
                        .collect(),
                ];
            }
            Some(map) => {
                let count = map.regions.len();
                self.zone_of = vec![NONE; n];
                self.members = vec![Vec::new(); count];
                for node in 0..n {
                    let region = self.regions[node] as usize;
                    if !self.center[node] && region < count && self.fixed[node].is_none() {
                        self.zone_of[node] = region as u32;
                        self.members[region].push(node as u32);
                    }
                }
                // A region's notes settle into a disc of radius √(N·|charge|·scale / pull)
                // around the core (2D repulsion against a linear pull fills a disc evenly), so
                // the scale that fills `REGION_FILL` of the region's equal-area radius is:
                let (fill, pull, charge_max) = if self.part {
                    (
                        0.92_f32,
                        self.params.core_strength * 0.55,
                        OPEN_REGION_CHARGE_MAX,
                    )
                } else {
                    (REGION_FILL, self.params.core_strength, REGION_CHARGE.1)
                };
                // In an open region the links between its notes, not the core pull, hold them
                // together: a note linked all over the region is pulled toward the middle about
                // as hard as the sum of its links' strengths. Counted in, the notes fill the
                // land instead of a small disc around the core.
                let mut stiffness = vec![0.0_f32; count];
                if self.part {
                    for (link, &(from, to)) in self.edges.iter().enumerate() {
                        let zone = self.zone_of[from as usize];
                        if zone == self.zone_of[to as usize] && (zone as usize) < count {
                            stiffness[zone as usize] += self.link_strength[link];
                        }
                    }
                }
                self.zones = map
                    .regions
                    .iter()
                    .enumerate()
                    .map(|(id, region)| {
                        let area = region.cells as f32 * map.cell * map.cell;
                        let radius2 = area / std::f32::consts::PI * fill * fill;
                        let notes = self.members[id].len().max(1) as f32;
                        let hold = pull + LINK_HOLD * stiffness[id] / notes;
                        Zone {
                            region: Some(id as u8),
                            core: region.core,
                            pull,
                            charge: (radius2 * hold / (notes * charge))
                                .clamp(REGION_CHARGE.0, charge_max),
                        }
                    })
                    .collect();
            }
        }
        let scale = |zone: u32| {
            self.zones
                .get(zone as usize)
                .map_or(1.0, |zone| zone.charge.sqrt())
        };
        let link_mult = if self.part { 1.4 } else { 1.0 };
        let (rest, reach): (Vec<f32>, Vec<f32>) = self
            .edges
            .iter()
            .enumerate()
            .map(|(link, &(from, to))| {
                let (a, b) = (self.zone_of[from as usize], self.zone_of[to as usize]);
                if a == b {
                    (
                        self.params.link_distance * link_mult * scale(a),
                        f32::INFINITY,
                    )
                } else {
                    // On the whole biome map, cross-continent links must not drag notes onto the
                    // facing coast (continent shape already carries a subtle link tendency). In an
                    // open region (`self.part`), fixed ghosts off the coast still pull gently: a
                    // ghost has few links, so its link would otherwise pull at nearly full
                    // strength and many of them pile the notes on the coast facing the ghosts.
                    if self.map.is_some() && !self.part {
                        self.link_strength[link] = 0.0;
                    } else if self.part {
                        let free = if self.fixed[from as usize].is_some() {
                            to
                        } else {
                            from
                        };
                        self.link_strength[link] =
                            GHOST_PULL / self.degree[free as usize].max(1) as f32;
                    }
                    let rest = self.params.link_distance
                        * link_mult
                        * scale(if a == NONE { b } else { a });
                    (rest, rest * CROSS_STRETCH)
                }
            })
            .unzip();
        self.link_rest = rest;
        self.link_reach = reach;
    }

    /// Starts again from the seeded layout.
    pub fn reset(&mut self) {
        let input = GraphInput {
            keys: std::mem::take(&mut self.keys),
            edges: self
                .edges
                .iter()
                .map(|&(from, to)| (from as usize, to as usize))
                .collect(),
            center: self.center.clone(),
            map: self.map.clone(),
            regions: self.regions.clone(),
            spawn_rank: self.spawn_rank.clone(),
            fixed: self.fixed.clone(),
            part: self.part,
        };
        self.pos.clear();
        self.vel.clear();
        self.pinned = None;
        self.alpha_target = 0.0;
        self.set_graph(&input, false);
        self.alpha = 1.0;
    }

    pub fn positions(&self) -> &[Vec2] {
        &self.pos
    }

    pub fn asleep(&self) -> bool {
        self.asleep
    }

    pub fn steps(&self) -> u64 {
        self.steps
    }

    pub fn wake(&mut self) {
        self.asleep = false;
        self.quiet = 0;
        self.homing = 0;
        self.alpha = self.alpha.max(self.params.alpha_min * 20.0);
    }

    /// Holds `node` at `at` until [`release`](Self::release).
    pub fn pin(&mut self, node: usize, at: Vec2) {
        if node >= self.pos.len() || self.fixed[node].is_some() {
            return;
        }
        self.pinned = Some((node, at));
        self.alpha_target = DRAG_ALPHA;
        self.alpha = self.alpha.max(DRAG_ALPHA);
        self.asleep = false;
        self.quiet = 0;
        self.homing = 0;
    }

    /// Lets the held node go with the speed it was dragged at.
    pub fn release(&mut self) {
        self.pinned = None;
        self.alpha_target = 0.0;
    }

    #[cfg(test)]
    pub fn pinned(&self) -> Option<usize> {
        self.pinned.map(|(node, _)| node)
    }

    /// One fixed tick. Does nothing while asleep.
    pub fn step(&mut self) {
        if self.asleep {
            return;
        }
        let n = self.pos.len();
        let alpha = self.alpha;
        let params = self.params;
        let theta2 = params.theta * params.theta;
        // Repulsion, within each zone: one quadtree per zone, built into the same storage.
        for (zone, members) in self.zones.iter().zip(&self.members) {
            if members.len() < 2 {
                continue;
            }
            self.scratch.clear();
            self.scratch
                .extend(members.iter().map(|&node| self.pos[node as usize]));
            self.tree.build(&self.scratch);
            let strength = params.charge * alpha * zone.charge;
            for (local, &node) in members.iter().enumerate() {
                let push = self
                    .tree
                    .force(local, self.scratch[local], strength, theta2);
                self.vel[node as usize][0] += push[0];
                self.vel[node as usize][1] += push[1];
            }
        }
        for (link, &(from, to)) in self.edges.iter().enumerate() {
            let (from, to) = (from as usize, to as usize);
            let mut x = self.pos[to][0] + self.vel[to][0] - self.pos[from][0] - self.vel[from][0];
            let mut y = self.pos[to][1] + self.vel[to][1] - self.pos[from][1] - self.vel[from][1];
            if x == 0.0 && y == 0.0 {
                (x, y) = jiggle(link as u64);
            }
            let length = (x * x + y * y).sqrt();
            let stretch = (length - self.link_rest[link]).min(self.link_reach[link]);
            let pull = stretch / length * alpha * self.link_strength[link];
            x *= pull;
            y *= pull;
            let bias = self.link_bias[link];
            self.vel[to][0] -= x * bias;
            self.vel[to][1] -= y * bias;
            self.vel[from][0] += x * (1.0 - bias);
            self.vel[from][1] += y * (1.0 - bias);
        }
        // Soft node-separation pass: keeps nodes from overlapping when there is room inside the
        // continent; when a region is genuinely packed, the continent wall wins and allows overlap.
        let min_sep = if self.part { OPEN_MIN_SEP } else { MAP_MIN_SEP };
        let min_sep2 = min_sep * min_sep;
        let sep_push = 0.25 * alpha;
        if sep_push > 0.0 {
            let mut grid: HashMap<(i32, i32), Vec<usize>> = HashMap::new();
            for members in &self.members {
                if members.len() < 2 || members.len() > 2_500 {
                    continue;
                }
                grid.clear();
                for &node in members {
                    let i = node as usize;
                    let cx = (self.pos[i][0] / min_sep).floor() as i32;
                    let cy = (self.pos[i][1] / min_sep).floor() as i32;
                    grid.entry((cx, cy)).or_default().push(i);
                }
                for &node in members {
                    let a = node as usize;
                    let ax = self.pos[a][0];
                    let ay = self.pos[a][1];
                    let cx = (ax / min_sep).floor() as i32;
                    let cy = (ay / min_sep).floor() as i32;
                    for dy in -1..=1 {
                        for dx in -1..=1 {
                            let Some(bucket) = grid.get(&(cx + dx, cy + dy)) else {
                                continue;
                            };
                            for &b in bucket {
                                if b <= a {
                                    continue;
                                }
                                let mut rx = self.pos[b][0] - ax;
                                let mut ry = self.pos[b][1] - ay;
                                let d2 = rx * rx + ry * ry;
                                if d2 >= min_sep2 {
                                    continue;
                                }
                                if d2 < 1e-6 {
                                    (rx, ry) = jiggle((a as u64) << 32 | b as u64);
                                }
                                let d = (rx * rx + ry * ry).sqrt().max(1e-3);
                                let f = (min_sep - d) / d * sep_push;
                                self.vel[a][0] -= rx * f;
                                self.vel[a][1] -= ry * f;
                                self.vel[b][0] += rx * f;
                                self.vel[b][1] += ry * f;
                            }
                        }
                    }
                }
            }
        }
        // The pull toward the core (or the origin). A node outside its region is pulled home
        // whether the layout has cooled or not.
        let mut outside = 0;
        for index in 0..n {
            let Some(zone) = self.zones.get(self.zone_of[index] as usize) else {
                continue;
            };
            let p = self.pos[index];
            let inside = match (&self.map, zone.region) {
                (Some(map), Some(region)) => map.inside(region, p),
                _ => true,
            };
            self.inside[index] = inside;
            let pull = if inside {
                zone.pull * alpha
            } else {
                outside += 1;
                WALL_PULL.max(zone.pull * alpha)
            };
            self.vel[index][0] += (zone.core[0] - p[0]) * pull;
            self.vel[index][1] += (zone.core[1] - p[1]) * pull;
        }
        let mut energy = 0.0;
        let mut free = 0;
        let keep = 1.0 - params.velocity_decay;
        for index in 0..n {
            if self.fixed[index].is_some() {
                self.vel[index] = [0.0, 0.0];
                continue;
            }
            free += 1;
            if let Some((node, at)) = self.pinned
                && node == index
            {
                // A held node goes where the pointer is; its speed is the pointer's, so a
                // release throws it.
                self.vel[index] = [at[0] - self.pos[index][0], at[1] - self.pos[index][1]];
                self.pos[index] = at;
                continue;
            }
            let mut v = [self.vel[index][0] * keep, self.vel[index][1] * keep];
            let speed2 = v[0] * v[0] + v[1] * v[1];
            if speed2 > params.max_speed * params.max_speed {
                let scale = params.max_speed / speed2.sqrt();
                v = [v[0] * scale, v[1] * scale];
            }
            if self.inside[index]
                && let Some(map) = &self.map
                && let Some(zone) = self.zones.get(self.zone_of[index] as usize)
                && let Some(region) = zone.region
            {
                v = wall(map, region, zone.core, self.pos[index], v);
            }
            self.vel[index] = v;
            self.pos[index][0] += v[0];
            self.pos[index][1] += v[1];
            energy += v[0] * v[0] + v[1] * v[1];
        }
        // Held ghosts never move: averaging over them would put a small region to sleep early.
        self.energy = if free == 0 { 0.0 } else { energy / free as f32 };
        self.alpha += (self.alpha_target - self.alpha) * params.alpha_decay;
        self.steps += 1;
        self.outside = outside;
        if self.alpha < 0.05 && self.energy < params.sleep_energy {
            self.quiet += 1;
        } else {
            self.quiet = 0;
        }
        let mut cooled = self.alpha < params.alpha_min || self.quiet >= SETTLE_TICKS;
        // Cooled with a note still outside its region: keep going until it is home (bounded).
        if cooled && outside > 0 && self.homing < HOMING_TICKS {
            self.homing += 1;
            cooled = false;
        }
        if self.pinned.is_none() && cooled {
            self.asleep = true;
            self.vel.fill([0.0, 0.0]);
        }
    }

    /// Nodes outside their region at the last step.
    #[cfg(test)]
    pub fn outside(&self) -> usize {
        self.outside
    }

    /// Repulsion on one node computed against every other node, for checking the quadtree.
    #[cfg(test)]
    fn exact_repulsion(&self, index: usize) -> Vec2 {
        let strength = self.params.charge * self.alpha;
        let mut push = [0.0, 0.0];
        for (other, point) in self.pos.iter().enumerate() {
            if other == index {
                continue;
            }
            let x = point[0] - self.pos[index][0];
            let y = point[1] - self.pos[index][1];
            let l = (x * x + y * y).max(1.0);
            push[0] += x * strength / l;
            push[1] += y * strength / l;
        }
        push
    }
}

/// The coast as a wall for a node inside `region` at `at` about to move by `step`: a step that
/// stays on the land is kept; one that would leave it loses its part pointing away from the
/// core, so the node slides along the coast; if even that leaves, the node stops.
fn wall(map: &BiomeMap, region: u8, core: Vec2, at: Vec2, step: Vec2) -> Vec2 {
    if map.inside(region, [at[0] + step[0], at[1] + step[1]]) {
        return step;
    }
    let out = [at[0] - core[0], at[1] - core[1]];
    let length = (out[0] * out[0] + out[1] * out[1]).sqrt();
    if length > 0.0 {
        let unit = [out[0] / length, out[1] / length];
        let away = step[0] * unit[0] + step[1] * unit[1];
        if away > 0.0 {
            let slide = [step[0] - away * unit[0], step[1] - away * unit[1]];
            if map.inside(region, [at[0] + slide[0], at[1] + slide[1]]) {
                return slide;
            }
        }
    }
    [0.0, 0.0]
}

/// A deterministic nudge for points on top of each other.
fn jiggle(salt: u64) -> (f32, f32) {
    let mut random = Random::new(salt.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0xabcd);
    ((random.next() - 0.5) * 1e-3, (random.next() - 0.5) * 1e-3)
}

fn hash(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// splitmix64, as floats in `0..1`.
struct Random(u64);

impl Random {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next(&mut self) -> f32 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        (z >> 40) as f32 / (1u64 << 24) as f32
    }
}

#[derive(Clone, Copy)]
struct Cell {
    /// Centre and half width of the square.
    center: Vec2,
    half: f32,
    /// Number of bodies and the sum of their positions.
    mass: f32,
    sum: Vec2,
    children: [u32; 4],
    /// The body in a leaf, `NONE` for an empty leaf or an inner cell.
    body: u32,
}

impl Cell {
    fn new(center: Vec2, half: f32) -> Self {
        Self {
            center,
            half,
            mass: 0.0,
            sum: [0.0, 0.0],
            children: [NONE; 4],
            body: NONE,
        }
    }

    fn is_leaf(&self) -> bool {
        self.children == [NONE; 4]
    }
}

/// A Barnes-Hut quadtree, rebuilt every tick into reused storage.
#[derive(Clone, Default)]
struct QuadTree {
    cells: Vec<Cell>,
    stack: Vec<u32>,
}

impl QuadTree {
    fn build(&mut self, points: &[Vec2]) {
        self.cells.clear();
        let (mut min, mut max) = ([f32::MAX; 2], [f32::MIN; 2]);
        for point in points {
            min = [min[0].min(point[0]), min[1].min(point[1])];
            max = [max[0].max(point[0]), max[1].max(point[1])];
        }
        let half = ((max[0] - min[0]).max(max[1] - min[1]) * 0.5).max(1.0) * 1.0001;
        let center = [(min[0] + max[0]) * 0.5, (min[1] + max[1]) * 0.5];
        self.cells.push(Cell::new(center, half));
        for (body, point) in points.iter().enumerate() {
            self.insert(body as u32, *point, points);
        }
    }

    fn quadrant(cell: &Cell, point: Vec2) -> usize {
        usize::from(point[0] >= cell.center[0]) | (usize::from(point[1] >= cell.center[1]) << 1)
    }

    fn child(&mut self, parent: usize, quadrant: usize) -> usize {
        let existing = self.cells[parent].children[quadrant];
        if existing != NONE {
            return existing as usize;
        }
        let cell = self.cells[parent];
        let half = cell.half * 0.5;
        let center = [
            cell.center[0] + if quadrant & 1 == 1 { half } else { -half },
            cell.center[1] + if quadrant & 2 == 2 { half } else { -half },
        ];
        self.cells.push(Cell::new(center, half));
        let index = self.cells.len() - 1;
        self.cells[parent].children[quadrant] = index as u32;
        index
    }

    fn insert(&mut self, body: u32, point: Vec2, points: &[Vec2]) {
        let mut node = 0;
        let mut depth = 0;
        loop {
            let cell = &mut self.cells[node];
            cell.mass += 1.0;
            cell.sum[0] += point[0];
            cell.sum[1] += point[1];
            if cell.is_leaf() {
                if cell.body == NONE && cell.mass == 1.0 {
                    cell.body = body;
                    return;
                }
                if depth >= MAX_DEPTH {
                    // Points this close share the leaf.
                    return;
                }
                // Push the resident body one level down, then keep inserting the new one.
                let resident = cell.body;
                cell.body = NONE;
                let at = points[resident as usize];
                let quadrant = Self::quadrant(&self.cells[node], at);
                let child = self.child(node, quadrant);
                let below = &mut self.cells[child];
                below.mass = 1.0;
                below.sum = at;
                below.body = resident;
            }
            let quadrant = Self::quadrant(&self.cells[node], point);
            node = self.child(node, quadrant);
            depth += 1;
        }
    }

    /// The velocity change on `body` at `point` from every other body.
    fn force(&mut self, body: usize, point: Vec2, strength: f32, theta2: f32) -> Vec2 {
        let mut push = [0.0, 0.0];
        self.stack.clear();
        self.stack.push(0);
        while let Some(node) = self.stack.pop() {
            let cell = self.cells[node as usize];
            if cell.mass == 0.0 {
                continue;
            }
            let leaf = cell.is_leaf();
            if leaf && cell.body == body as u32 {
                // The node itself, maybe with others on the same spot; those are skipped.
                continue;
            }
            let center = [cell.sum[0] / cell.mass, cell.sum[1] / cell.mass];
            let mut x = center[0] - point[0];
            let mut y = center[1] - point[1];
            let mut l = x * x + y * y;
            let width = cell.half * 2.0;
            if leaf || width * width < theta2 * l {
                if l == 0.0 {
                    (x, y) = jiggle(body as u64);
                    l = x * x + y * y;
                }
                let l = l.max(1.0);
                let w = strength * cell.mass / l;
                push[0] += x * w;
                push[1] += y * w;
            } else {
                self.stack
                    .extend(cell.children.iter().copied().filter(|child| *child != NONE));
            }
        }
        push
    }
}

/// What the runner thread publishes after each tick.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Frame {
    pub positions: Vec<Vec2>,
    /// Steps still coming; the view keeps drawing frames while this holds.
    pub awake: bool,
    pub steps: u64,
    /// Counts `set_graph` calls, so a frame is matched with the graph it belongs to.
    pub generation: u64,
    /// Counts publishes, so a reader copies the positions only when they changed.
    pub version: u64,
}

enum Command {
    Graph(Arc<GraphInput>, u64),
    Pin(usize, Vec2),
    Release,
    Wake,
    Reset,
    Pause(bool),
    /// Physics steps per second, and the node count above which the sim does not run.
    Rate(u32, usize),
}

/// A [`GraphSim`] on its own thread, stepped `TICKS_PER_SECOND` times a second while awake (or the rate set by
/// [`SimRunner::set_rate`]).
pub struct SimRunner {
    commands: Sender<Command>,
    frame: Arc<Mutex<Frame>>,
    generation: u64,
    thread: Option<JoinHandle<()>>,
}

pub const TICKS_PER_SECOND: u32 = 60;

impl fmt::Debug for SimRunner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SimRunner")
            .field("generation", &self.generation)
            .finish()
    }
}

impl SimRunner {
    pub fn start(input: impl Into<Arc<GraphInput>>, seed: u64, params: Params) -> Self {
        let input: Arc<GraphInput> = input.into();
        let (commands, receiver) = mpsc::channel();
        let frame = Arc::new(Mutex::new(Frame {
            awake: true,
            generation: 1,
            ..Frame::default()
        }));
        let shared = frame.clone();
        let thread = std::thread::Builder::new()
            .name("graph-sim".into())
            .spawn(move || run(GraphSim::new(&input, seed, params), &receiver, &shared))
            .ok();
        let runner = Self {
            commands,
            frame,
            generation: 1,
            thread,
        };
        if runner.thread.is_none() {
            runner.lock().awake = false;
        }
        runner
    }

    fn lock(&self) -> MutexGuard<'_, Frame> {
        self.frame
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn send(&self, command: Command, wakes: bool) {
        if self.commands.send(command).is_ok() && wakes {
            self.lock().awake = true;
        }
    }

    /// Replaces the graph; known keys keep their place.
    pub fn set_graph(&mut self, input: impl Into<Arc<GraphInput>>) {
        self.generation += 1;
        self.send(Command::Graph(input.into(), self.generation), true);
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn pin(&self, node: usize, at: Vec2) {
        self.send(Command::Pin(node, at), true);
    }

    pub fn release(&self) {
        self.send(Command::Release, true);
    }

    pub fn wake(&self) {
        self.send(Command::Wake, true);
    }

    pub fn reset(&self) {
        self.send(Command::Reset, true);
    }

    /// Sets the step rate (clamped to 1..=240 a second) and the node count above which whole-graph
    /// physics does not run: the nodes keep the positions they have.
    pub fn set_rate(&self, ticks_per_second: u32, node_cap: usize) {
        self.send(Command::Rate(ticks_per_second, node_cap), true);
    }

    /// A paused runner takes commands but does not step (the graph is not shown).
    pub fn pause(&self, paused: bool) {
        self.send(Command::Pause(paused), !paused);
    }

    /// Copies the latest frame into `into` and returns whether more frames are coming. The
    /// positions are copied only when they changed since `into` was last filled, so an idle
    /// graph costs nothing per frame however many nodes it has.
    pub fn latest(&self, into: &mut Frame) -> bool {
        let frame = self.lock();
        if into.version != frame.version || into.positions.len() != frame.positions.len() {
            into.positions.clone_from(&frame.positions);
            into.version = frame.version;
        }
        into.awake = frame.awake;
        into.steps = frame.steps;
        into.generation = frame.generation;
        frame.awake
    }

    pub fn awake(&self) -> bool {
        self.lock().awake
    }

    /// Steps the runner thread has taken, as last published (read only).
    pub fn published_steps(&self) -> u64 {
        self.lock().steps
    }
}

impl Drop for SimRunner {
    fn drop(&mut self) {
        // Closing the channel ends the thread's wait; it exits at its next look.
        let (closed, _) = mpsc::channel();
        drop(std::mem::replace(&mut self.commands, closed));
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The runner thread's own state.
struct Worker {
    sim: GraphSim,
    generation: u64,
    paused: bool,
    /// The positions changed since they were last published.
    stale: bool,
    tick: Duration,
    /// Above this many nodes the sim does not step.
    node_cap: usize,
}

impl Worker {
    fn apply(&mut self, command: Command) {
        match command {
            Command::Graph(input, generation) => {
                self.sim.set_graph(&input, true);
                self.generation = generation;
                self.stale = true;
            }
            Command::Pin(node, at) => self.sim.pin(node, at),
            Command::Release => self.sim.release(),
            Command::Wake => self.sim.wake(),
            Command::Reset => {
                self.sim.reset();
                self.stale = true;
            }
            Command::Pause(paused) => self.paused = paused,
            Command::Rate(ticks_per_second, node_cap) => {
                self.tick = tick_for(ticks_per_second);
                self.node_cap = node_cap;
            }
        }
    }

    fn idle(&self) -> bool {
        self.paused || self.sim.asleep() || self.sim.pos.len() > self.node_cap
    }

    /// Publishes the state. The positions are copied (and the version bumped, which makes the
    /// reader copy and re-index them) only when they changed: a command that moves nothing, such
    /// as pausing a sleeping sim, costs the reader nothing.
    fn publish(&mut self, frame: &Mutex<Frame>) {
        let mut shared = frame.lock().unwrap_or_else(|poison| poison.into_inner());
        if self.stale || shared.positions.len() != self.sim.pos.len() {
            shared.positions.clone_from(&self.sim.pos);
            shared.version += 1;
            self.stale = false;
        }
        shared.awake = !self.idle();
        shared.steps = self.sim.steps();
        shared.generation = self.generation;
    }
}

fn tick_for(ticks_per_second: u32) -> Duration {
    Duration::from_secs(1) / ticks_per_second.clamp(1, 240)
}

fn run(sim: GraphSim, commands: &Receiver<Command>, frame: &Mutex<Frame>) {
    let mut worker = Worker {
        sim,
        generation: 1,
        paused: false,
        stale: true,
        tick: tick_for(TICKS_PER_SECOND),
        node_cap: usize::MAX,
    };
    let mut next = Instant::now();
    loop {
        if worker.idle() {
            worker.publish(frame);
            // Nothing to do until a command arrives: no timer, no spinning.
            match commands.recv() {
                Ok(command) => worker.apply(command),
                Err(_) => return,
            }
            next = Instant::now();
            continue;
        }
        loop {
            match commands.try_recv() {
                Ok(command) => worker.apply(command),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return,
            }
        }
        if worker.idle() {
            continue;
        }
        worker.sim.step();
        worker.stale = true;
        worker.publish(frame);
        next += worker.tick;
        // A wait that ran long (timers are coarse on macOS) is made up by the next ticks, so the
        // rate holds on average; only a long stall starts the schedule afresh.
        let now = Instant::now();
        if next + worker.tick * 4 < now {
            next = now;
        }
        // Wait for the next tick, taking commands as they come.
        while let Some(wait) = next.checked_duration_since(Instant::now()) {
            if wait.is_zero() {
                break;
            }
            match commands.recv_timeout(wait) {
                Ok(command) => worker.apply(command),
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }
}

pub const MIN_ZOOM: f32 = 0.05;
pub const MAX_ZOOM: f32 = 8.0;

/// The view onto the world: `screen = (world - center) * zoom + viewport / 2`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Camera {
    pub center: Vec2,
    pub zoom: f32,
    pub viewport: Vec2,
    target_zoom: f32,
    /// The screen point a zoom keeps fixed.
    zoom_anchor: Vec2,
    /// Pan speed in screen pixels per second, for inertia.
    velocity: Vec2,
    /// Where a double click asked to centre.
    target_center: Option<Vec2>,
    /// Keep fitting the whole graph until the user moves the view.
    pub follow: bool,
    /// A view (centre and zoom) to glide to with the fit's easing, then stop.
    glide: Option<(Vec2, f32)>,
}

impl Default for Camera {
    fn default() -> Self {
        Self {
            center: [0.0, 0.0],
            zoom: 1.0,
            viewport: [1.0, 1.0],
            target_zoom: 1.0,
            zoom_anchor: [0.0, 0.0],
            velocity: [0.0, 0.0],
            target_center: None,
            follow: true,
            glide: None,
        }
    }
}

impl Camera {
    pub fn to_screen(self, world: Vec2) -> Vec2 {
        [
            (world[0] - self.center[0]) * self.zoom + self.viewport[0] * 0.5,
            (world[1] - self.center[1]) * self.zoom + self.viewport[1] * 0.5,
        ]
    }

    pub fn to_world(self, screen: Vec2) -> Vec2 {
        [
            (screen[0] - self.viewport[0] * 0.5) / self.zoom + self.center[0],
            (screen[1] - self.viewport[1] * 0.5) / self.zoom + self.center[1],
        ]
    }

    /// Moves the view with the pointer (screen pixels).
    pub fn pan_by(&mut self, delta: Vec2) {
        self.center[0] -= delta[0] / self.zoom;
        self.center[1] -= delta[1] / self.zoom;
        self.follow = false;
        self.target_center = None;
        self.glide = None;
        self.velocity = [0.0, 0.0];
    }

    /// Lets go of a pan moving at `velocity` screen pixels per second.
    pub fn fling(&mut self, velocity: Vec2) {
        self.velocity = velocity;
    }

    /// Zooms by `factor` around the screen point `at`, smoothly.
    pub fn zoom_at(&mut self, at: Vec2, factor: f32) {
        self.target_zoom = (self.target_zoom * factor).clamp(MIN_ZOOM, MAX_ZOOM);
        self.zoom_anchor = at;
        self.follow = false;
        self.glide = None;
        self.velocity = [0.0, 0.0];
    }

    /// Glides to put `world` in the middle.
    pub fn center_on(&mut self, world: Vec2) {
        self.target_center = Some(world);
        self.follow = false;
        self.glide = None;
        self.velocity = [0.0, 0.0];
    }

    /// Fits the whole graph from now on, until the user moves the view.
    pub fn fit(&mut self) {
        self.follow = true;
        self.target_center = None;
        self.glide = None;
        self.velocity = [0.0, 0.0];
    }

    /// Glides to a centre and zoom with the fit's easing, then stays there.
    pub fn glide_to(&mut self, center: Vec2, zoom: f32) {
        self.glide = Some((center, zoom.clamp(MIN_ZOOM, MAX_ZOOM)));
        self.follow = false;
        self.target_center = None;
        self.target_zoom = self.zoom;
        self.velocity = [0.0, 0.0];
    }

    /// The zoom the camera is heading for: a glide's, else the current one.
    pub fn resting_zoom(&self) -> f32 {
        self.glide.map_or(self.zoom, |(_, zoom)| zoom)
    }

    /// Moves one eased step toward `center` and `zoom`. Returns how far that moved on screen.
    fn ease_toward(&mut self, center: Vec2, zoom: f32, ease: f32) -> f32 {
        let next_zoom = (self.zoom.ln() + (zoom.ln() - self.zoom.ln()) * ease).exp();
        let next_center = [
            self.center[0] + (center[0] - self.center[0]) * ease,
            self.center[1] + (center[1] - self.center[1]) * ease,
        ];
        let delta = ((next_zoom - self.zoom) * self.viewport[0]).abs()
            + ((next_center[0] - self.center[0]) * self.zoom).abs()
            + ((next_center[1] - self.center[1]) * self.zoom).abs();
        self.zoom = next_zoom;
        self.target_zoom = next_zoom;
        self.center = next_center;
        delta
    }

    /// How far the view still is from `center` and `zoom`, in screen pixels.
    fn gap_to(&self, center: Vec2, zoom: f32) -> f32 {
        ((zoom - self.zoom) * self.viewport[0]).abs()
            + ((center[0] - self.center[0]) * self.zoom).abs()
            + ((center[1] - self.center[1]) * self.zoom).abs()
    }

    /// The centre and zoom that show every point, seen through `lens`, with a margin of
    /// `margin` screen pixels.
    pub fn fit_for<'a>(
        &self,
        points: impl IntoIterator<Item = &'a Vec2>,
        margin: f32,
        lens: Lens,
    ) -> Option<(Vec2, f32)> {
        let mut min = [f32::MAX; 2];
        let mut max = [f32::MIN; 2];
        for point in points {
            if !point[0].is_finite() || !point[1].is_finite() {
                continue;
            }
            min = [min[0].min(point[0]), min[1].min(point[1])];
            max = [max[0].max(point[0]), max[1].max(point[1])];
        }
        if min[0] > max[0] {
            return None;
        }
        let width = (max[0] - min[0]).max(1.0);
        let height = (max[1] - min[1]).max(1.0);
        // The lens pushes points outwards, so the room is measured before it: the points it
        // sends to the margin on each axis through the middle, where it stretches the most.
        let half = [self.viewport[0] * 0.5, self.viewport[1] * 0.5];
        let edge = [(half[0] - margin).max(0.0), (half[1] - margin).max(0.0)];
        let right = lens.inverse(self.viewport, [half[0] + edge[0], half[1]]);
        let bottom = lens.inverse(self.viewport, [half[0], half[1] + edge[1]]);
        let room = [
            (2.0 * (right[0] - half[0])).max(1.0),
            (2.0 * (bottom[1] - half[1])).max(1.0),
        ];
        let zoom = (room[0] / width).min(room[1] / height).clamp(MIN_ZOOM, 2.0);
        Some(([(min[0] + max[0]) * 0.5, (min[1] + max[1]) * 0.5], zoom))
    }

    /// Advances the animations by `dt` seconds. `fit` is the current fit, used while
    /// following. Returns whether anything is still moving.
    pub fn tick(&mut self, dt: f32, fit: Option<(Vec2, f32)>) -> bool {
        let dt = dt.clamp(0.0, 0.1);
        let ease = 1.0 - (-dt * 14.0).exp();
        let mut moving = false;
        let fit_ease = 1.0 - (-dt * 6.0).exp();
        if self.follow
            && let Some((center, zoom)) = fit
        {
            self.ease_toward(center, zoom, fit_ease);
            // What is left of the way, not what this frame moved: the first frame after a rest
            // has no `dt` and moves nothing, yet "Fit all" must still ask for the next one.
            moving |= self.gap_to(center, zoom) > 0.5;
        } else if let Some((center, zoom)) = self.glide {
            self.ease_toward(center, zoom, fit_ease);
            if self.gap_to(center, zoom) > 0.5 {
                moving = true;
            } else {
                self.center = center;
                self.zoom = zoom;
                self.target_zoom = zoom;
                self.glide = None;
            }
        }
        if self.zoom != self.target_zoom {
            let anchor = self.to_world(self.zoom_anchor);
            if (self.target_zoom / self.zoom - 1.0).abs() > 1e-3 {
                self.zoom =
                    (self.zoom.ln() + (self.target_zoom.ln() - self.zoom.ln()) * ease).exp();
                moving = true;
            } else {
                self.zoom = self.target_zoom;
            }
            // Keep the world point under the anchor where it was on screen.
            self.center = [
                anchor[0] - (self.zoom_anchor[0] - self.viewport[0] * 0.5) / self.zoom,
                anchor[1] - (self.zoom_anchor[1] - self.viewport[1] * 0.5) / self.zoom,
            ];
        }
        if let Some(target) = self.target_center {
            let gap = [target[0] - self.center[0], target[1] - self.center[1]];
            if (gap[0].abs() + gap[1].abs()) * self.zoom < 0.5 {
                self.center = target;
                self.target_center = None;
            } else {
                self.center[0] += gap[0] * ease;
                self.center[1] += gap[1] * ease;
                moving = true;
            }
        }
        let speed = self.velocity[0].abs() + self.velocity[1].abs();
        if speed > 8.0 {
            self.center[0] -= self.velocity[0] * dt / self.zoom;
            self.center[1] -= self.velocity[1] * dt / self.zoom;
            let decay = (-dt * 5.0).exp();
            self.velocity = [self.velocity[0] * decay, self.velocity[1] * decay];
            moving = true;
        } else {
            self.velocity = [0.0, 0.0];
        }
        moving
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A graph of `n` nodes in `groups` folders, each linked to a few earlier nodes of mostly
    /// the same folder.
    pub(crate) fn synthetic(n: usize, groups: usize, seed: u64) -> GraphInput {
        let mut random = Random::new(seed);
        let keys = (0..n).map(|index| format!("note-{index}")).collect();
        let node_groups: Vec<usize> = (0..n).map(|index| index % groups).collect();
        let mut edges = Vec::new();
        for index in 1..n {
            let links = 1 + (random.next() * 2.5) as usize;
            for _ in 0..links {
                let other = (random.next() * index as f32) as usize;
                let same = node_groups[other] == node_groups[index];
                if same || random.next() < 0.15 {
                    edges.push((index, other));
                }
            }
        }
        GraphInput {
            keys,
            edges,
            ..GraphInput::default()
        }
    }

    /// The folder `synthetic` gives node `index`.
    fn group_of(index: usize, groups: usize) -> usize {
        index % groups
    }

    /// Folder names with fixed anchors, in lattice order (centre, then ring 1).
    const MAP_FOLDERS: [&str; 7] = [
        "concepts",
        "decisions",
        "problems",
        "agents",
        "files",
        "modules",
        "knowledge",
    ];

    /// `input` (from [`synthetic`] with `groups` folders) laid out on a biome map: one region
    /// per folder, weighted by note count, importance in index order.
    pub(crate) fn mapped(mut input: GraphInput, groups: usize, seed: u64) -> GraphInput {
        use crate::state::graph_map::{CatInput, MapInput, build};
        use crate::state::map_level::region_slots;
        let n = input.keys.len();
        let folders: Vec<&str> = (0..n)
            .map(|index| MAP_FOLDERS[group_of(index, groups)])
            .collect();
        let cats = (0..groups)
            .map(|group| {
                let notes = (0..n).filter(|&i| group_of(i, groups) == group).count() as u32;
                CatInput {
                    name: MAP_FOLDERS[group].to_owned(),
                    label: None,
                    weight: notes as f32,
                    notes,
                }
            })
            .collect();
        let map = Arc::new(build(&MapInput {
            seed,
            cats,
            links: Vec::new(),
        }));
        let ranks: Vec<u32> = (0..n as u32).collect();
        let (regions, spawn_rank) = region_slots(&map, &folders, &ranks);
        input.map = Some(map);
        input.regions = regions;
        input.spawn_rank = spawn_rank;
        input
    }

    /// Share of the nodes that sit on their own region's land.
    fn share_inside(sim: &GraphSim, input: &GraphInput) -> f32 {
        let map = input.map.as_ref().unwrap();
        let inside = sim
            .positions()
            .iter()
            .zip(&input.regions)
            .filter(|(p, region)| map.owner_at(**p) == Some(**region))
            .count();
        inside as f32 / sim.positions().len() as f32
    }

    fn distance(a: Vec2, b: Vec2) -> f32 {
        ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2)).sqrt()
    }

    fn settle(sim: &mut GraphSim, limit: usize) -> usize {
        for step in 0..limit {
            if sim.asleep() {
                return step;
            }
            sim.step();
        }
        limit
    }

    #[test]
    fn the_same_seed_gives_the_same_layout_and_another_seed_does_not() {
        let input = synthetic(120, 5, 7);
        let mut first = GraphSim::new(&input, 42, Params::default());
        let mut second = GraphSim::new(&input, 42, Params::default());
        let mut other = GraphSim::new(&input, 43, Params::default());
        for _ in 0..150 {
            first.step();
            second.step();
            other.step();
        }
        assert_eq!(first.positions(), second.positions());
        assert_ne!(first.positions(), other.positions());
    }

    #[test]
    fn cools_down_falls_asleep_and_stops_moving() {
        let input = synthetic(200, 5, 1);
        let mut sim = GraphSim::new(&input, 1, Params::default());
        let steps = settle(&mut sim, 2000);
        assert!(sim.asleep(), "still awake after {steps} steps");
        assert!(steps <= 400, "took {steps} steps");
        assert!(
            sim.positions()
                .iter()
                .all(|p| p[0].is_finite() && p[1].is_finite())
        );
        let before = sim.positions().to_vec();
        let count = sim.steps();
        sim.step();
        assert_eq!(sim.positions(), before.as_slice());
        assert_eq!(sim.steps(), count);
        sim.wake();
        assert!(!sim.asleep());
    }

    #[test]
    fn it_sleeps_after_a_few_quiet_ticks_and_only_an_event_wakes_it() {
        // Cool from the first tick and always "still": the sim must still wait for
        // SETTLE_TICKS quiet ticks in a row, not stop on the first one.
        let params = Params {
            alpha_decay: 0.5,
            alpha_min: 0.0,
            sleep_energy: f32::MAX,
            ..Params::default()
        };
        let input = synthetic(50, 3, 2);
        let mut sim = GraphSim::new(&input, 1, params);
        let mut quiet_from = 0;
        while !sim.asleep() {
            sim.step();
            if sim.alpha < 0.05 && quiet_from == 0 {
                quiet_from = sim.steps();
            }
            assert!(sim.steps() < 100, "never slept");
        }
        // Alpha halves every tick: it is under 0.05 from tick 5, and the eighth quiet tick in
        // a row is tick 12.
        assert_eq!(quiet_from, 5);
        assert_eq!(sim.steps(), u64::from(SETTLE_TICKS) + 4);

        // Asleep: further ticks cost nothing and change nothing.
        let (steps, before) = (sim.steps(), sim.positions().to_vec());
        for _ in 0..100 {
            sim.step();
        }
        assert_eq!(sim.steps(), steps);
        assert_eq!(sim.positions(), before.as_slice());

        // Each kind of interaction wakes it.
        let mut pinned = sim.clone();
        pinned.pin(0, [10.0, 10.0]);
        assert!(!pinned.asleep());
        let mut woken = sim.clone();
        woken.wake();
        assert!(!woken.asleep());
        let mut grown = input.clone();
        grown.keys.push("late".into());
        sim.set_graph(&grown, true);
        assert!(!sim.asleep());
        // And it settles again once the event is over.
        for _ in 0..400 {
            sim.step();
        }
        assert!(sim.asleep());
    }

    #[test]
    fn links_pull_together_without_a_map() {
        let input = synthetic(300, 5, 3);
        let mut sim = GraphSim::new(&input, 9, Params::default());
        settle(&mut sim, 2000);
        let pos = sim.positions();
        let linked: f32 = input
            .edges
            .iter()
            .map(|&(a, b)| distance(pos[a], pos[b]))
            .sum::<f32>()
            / input.edges.len() as f32;
        let mut random = Random::new(5);
        let unlinked: f32 = (0..500)
            .map(|_| {
                let a = (random.next() * 300.0) as usize;
                let b = (random.next() * 300.0) as usize;
                distance(pos[a], pos[b])
            })
            .sum::<f32>()
            / 500.0;
        assert!(
            linked * 2.0 < unlinked,
            "linked {linked}, random {unlinked}"
        );
    }

    #[test]
    fn notes_settle_inside_their_regions() {
        // About a third of the links cross folders, and every region is crowded or sparse.
        for (n, groups) in [(300, 5), (1_500, 7), (40, 3)] {
            let input = mapped(synthetic(n, groups, 3), groups, 11);
            let mut sim = GraphSim::new(&input, 9, Params::for_nodes(n));
            // Born inside.
            assert_eq!(
                share_inside(&sim, &input),
                1.0,
                "{n} spawned off their land"
            );
            let steps = settle(&mut sim, 5000);
            assert!(sim.asleep(), "{n}: still awake after {steps} steps");
            let inside = share_inside(&sim, &input);
            assert!(inside >= 0.98, "{n}: {:.1}% inside", inside * 100.0);
            assert_eq!(sim.outside(), 0);
            // Linked notes still sit closer than random pairs of the same region.
            let pos = sim.positions();
            let same: Vec<&(usize, usize)> = input
                .edges
                .iter()
                .filter(|(a, b)| input.regions[*a] == input.regions[*b])
                .collect();
            let linked = same
                .iter()
                .map(|&&(a, b)| distance(pos[a], pos[b]))
                .sum::<f32>()
                / same.len() as f32;
            let mut random = Random::new(5);
            let mut pairs = 0.0;
            let mut apart = 0.0;
            while pairs < 500.0 {
                let a = (random.next() * n as f32) as usize;
                let b = (random.next() * n as f32) as usize;
                if a != b && input.regions[a] == input.regions[b] {
                    apart += distance(pos[a], pos[b]);
                    pairs += 1.0;
                }
            }
            assert!(
                linked < apart / pairs,
                "{n}: linked {linked}, random {}",
                apart / pairs
            );
        }
    }

    #[test]
    fn an_isolated_note_sits_near_its_core_not_on_a_ring() {
        // A crowded region of linked notes, with a few notes linked to nothing.
        let mut input = synthetic(600, 3, 4);
        let isolated: Vec<usize> = (0..600).step_by(37).collect();
        input
            .edges
            .retain(|(a, b)| !isolated.contains(a) && !isolated.contains(b));
        let input = mapped(input, 3, 5);
        let map = input.map.clone().unwrap();
        let mut sim = GraphSim::new(&input, 2, Params::default());
        settle(&mut sim, 5000);
        assert!(sim.asleep());
        for &node in &isolated {
            let region = &map.regions[input.regions[node] as usize];
            let from_core = distance(sim.positions()[node], region.core);
            assert!(
                from_core <= region.radius,
                "note {node} is {from_core} from the core of {} (radius {})",
                region.name,
                region.radius
            );
        }
        // And no note is pushed onto the coast by its own region: the notes farther out than
        // the radius are the ones a link to another region leans toward the facing coast.
        let crosses = |node: usize| {
            input
                .edges
                .iter()
                .any(|&(a, b)| (a == node || b == node) && input.regions[a] != input.regions[b])
        };
        let far: Vec<usize> = (0..600)
            .filter(|&node| {
                let region = &map.regions[input.regions[node] as usize];
                distance(sim.positions()[node], region.core) > region.radius
            })
            .collect();
        let far_home = far.iter().filter(|&&node| !crosses(node)).count();
        assert!(far_home * 50 <= 600, "{far_home} of 600 notes on the coast");
    }

    #[test]
    fn the_same_seed_gives_the_same_layout_on_the_map() {
        let input = mapped(synthetic(240, 4, 7), 4, 3);
        let mut first = GraphSim::new(&input, 42, Params::default());
        let mut second = GraphSim::new(&input, 42, Params::default());
        assert_eq!(first.positions(), second.positions());
        for _ in 0..150 {
            first.step();
            second.step();
        }
        assert_eq!(first.positions(), second.positions());
        // Another vault seed draws another map, so another layout.
        let other_map = mapped(synthetic(240, 4, 7), 4, 4);
        let mut other = GraphSim::new(&other_map, 42, Params::default());
        for _ in 0..150 {
            other.step();
        }
        assert_ne!(first.positions(), other.positions());
    }

    #[test]
    fn over_the_node_cap_the_map_places_every_note_without_a_step() {
        let input = mapped(synthetic(3_000, 6, 2), 6, 9);
        let map = input.map.clone().unwrap();
        // The layout a sim starts from, before any step, is the map's placement: every note on
        // its land, where the map spawns it, the same every time.
        let sim = GraphSim::new(&input, 1, Params::for_nodes(3_000));
        assert_eq!(sim.steps(), 0);
        for (node, p) in sim.positions().iter().enumerate() {
            let region = input.regions[node];
            assert!(map.inside(region, *p), "note {node} off its land");
            let key = hash(&input.keys[node]);
            assert_eq!(*p, map.spawn(region, key, input.spawn_rank[node]));
        }
        let again = GraphSim::new(&input, 7, Params::for_nodes(3_000));
        assert_eq!(again.positions(), sim.positions());
        // Over the cap the runner publishes that placement and never steps.
        let runner = SimRunner::start(input.clone(), 1, Params::for_nodes(3_000));
        runner.set_rate(60, 1_000);
        let mut frame = Frame::default();
        let deadline = Instant::now() + Duration::from_secs(20);
        while frame.positions.len() != 3_000 || runner.latest(&mut frame) {
            runner.latest(&mut frame);
            assert!(Instant::now() < deadline, "no settled positions published");
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(100));
        assert!(!runner.latest(&mut frame), "ran over the cap");
        assert!(frame.steps <= 1, "{} steps over the cap", frame.steps);
        let inside = frame
            .positions
            .iter()
            .zip(&input.regions)
            .filter(|(p, region)| map.inside(**region, **p))
            .count();
        assert!(inside * 100 >= 3_000 * 98, "{inside} of 3000 inside");
    }

    #[test]
    fn a_note_dropped_in_the_ocean_goes_home_and_the_coast_holds() {
        let input = mapped(synthetic(200, 4, 6), 4, 2);
        let map = input.map.clone().unwrap();
        let mut sim = GraphSim::new(&input, 3, Params::default());
        settle(&mut sim, 5000);
        // Drag a note far out to sea and let go.
        let (lo, _) = map
            .regions
            .iter()
            .fold(([f32::MAX; 2], [f32::MIN; 2]), |acc, r| {
                (
                    [acc.0[0].min(r.bbox.0[0]), acc.0[1].min(r.bbox.0[1])],
                    acc.1,
                )
            });
        let sea = [lo[0] - 200.0, lo[1] - 200.0];
        assert_eq!(map.owner_at(sea), None);
        sim.pin(7, sea);
        for _ in 0..10 {
            sim.step();
        }
        assert!(sim.outside() >= 1);
        sim.release();
        settle(&mut sim, 5000);
        assert!(sim.asleep());
        assert!(
            map.inside(input.regions[7], sim.positions()[7]),
            "note 7 did not go home"
        );
        assert!(share_inside(&sim, &input) >= 0.98);
    }

    #[test]
    fn entry_pages_rest_at_the_map_centre() {
        let mut input = mapped(synthetic(120, 3, 1), 3, 1);
        input.keys.push("index.md".into());
        input.regions.push(OCEAN);
        input.spawn_rank.push(1.0);
        input.center = vec![false; 121];
        input.center[120] = true;
        let mut sim = GraphSim::new(&input, 1, Params::default());
        let start = sim.positions()[120];
        assert!(distance(start, [0.0, 0.0]) <= Params::default().link_distance);
        settle(&mut sim, 5000);
        // No force moves it.
        assert_eq!(sim.positions()[120], start);
    }

    #[test]
    fn the_quadtree_matches_the_exact_repulsion() {
        let input = synthetic(400, 4, 11);
        let mut sim = GraphSim::new(&input, 5, Params::default());
        for _ in 0..30 {
            sim.step();
        }
        let strength = sim.params.charge * sim.alpha;
        let mut tree = QuadTree::default();
        tree.build(&sim.pos);
        // With theta near zero the tree is exact.
        for index in [0, 17, 199, 399] {
            let exact = sim.exact_repulsion(index);
            let tree_exact = tree.force(index, sim.pos[index], strength, 1e-6);
            assert!(distance(exact, tree_exact) <= 1e-3 * (1.0 + exact[0].abs() + exact[1].abs()));
            let approx = tree.force(index, sim.pos[index], strength, 0.81);
            let size = (exact[0].powi(2) + exact[1].powi(2)).sqrt();
            assert!(
                distance(exact, approx) <= 0.15 * size + 1e-3,
                "{exact:?} vs {approx:?}"
            );
        }
    }

    #[test]
    fn coincident_points_do_not_break_the_tree() {
        let input = GraphInput {
            keys: (0..5).map(|i| i.to_string()).collect(),
            edges: vec![(0, 1)],
            ..GraphInput::default()
        };
        let mut sim = GraphSim::new(&input, 1, Params::default());
        sim.pos.fill([3.0, 3.0]);
        for _ in 0..50 {
            sim.step();
        }
        assert!(
            sim.positions()
                .iter()
                .all(|p| p[0].is_finite() && p[1].is_finite())
        );
        assert!(distance(sim.positions()[0], sim.positions()[2]) > 1.0);
    }

    #[test]
    fn a_held_node_follows_the_pointer_and_is_thrown_on_release() {
        let input = synthetic(50, 3, 2);
        let mut sim = GraphSim::new(&input, 2, Params::default());
        settle(&mut sim, 2000);
        assert!(sim.asleep());
        let [x, y] = sim.positions()[4];
        sim.pin(4, [x, y]);
        assert!(!sim.asleep());
        sim.step();
        assert_eq!(sim.positions()[4], [x, y]);
        sim.pin(4, [x + 10.0, y]);
        sim.step();
        assert_eq!(sim.positions()[4], [x + 10.0, y]);
        // Held, it never sleeps.
        for _ in 0..600 {
            sim.step();
        }
        assert!(!sim.asleep());
        assert_eq!(sim.pinned(), Some(4));
        // Dragged 20 px in the last tick and let go: it keeps going the same way.
        sim.pin(4, [x + 30.0, y]);
        sim.step();
        sim.release();
        sim.step();
        assert!(sim.positions()[4][0] > x + 35.0, "{:?}", sim.positions()[4]);
        settle(&mut sim, 3000);
        assert!(sim.asleep());
    }

    #[test]
    fn new_data_keeps_known_nodes_and_places_new_ones_near_a_neighbour() {
        let input = synthetic(80, 4, 4);
        let mut sim = GraphSim::new(&input, 3, Params::default());
        settle(&mut sim, 2000);
        let before = sim.positions().to_vec();
        let mut bigger = input.clone();
        bigger.keys.push("new".into());
        bigger.edges.push((80, 10));
        sim.set_graph(&bigger, true);
        assert!(!sim.asleep());
        assert_eq!(&sim.positions()[..80], before.as_slice());
        assert!(distance(sim.positions()[80], before[10]) <= Params::default().link_distance);
        // Removing a node maps the rest by key.
        let mut smaller = input.clone();
        smaller.keys.remove(0);
        smaller.edges = Vec::new();
        sim.set_graph(&smaller, true);
        assert_eq!(sim.positions()[0], before[1]);
        // A reset starts again from the seed.
        let mut fresh = GraphSim::new(&smaller, 3, Params::default());
        sim.reset();
        assert_eq!(sim.positions(), fresh.positions());
        sim.step();
        fresh.step();
        assert_eq!(sim.positions(), fresh.positions());
    }

    #[test]
    fn the_runner_follows_the_rate_and_skips_graphs_over_the_node_cap() {
        let input = synthetic(60, 3, 8);
        // Over the cap: never steps, never awake.
        let runner = SimRunner::start(input.clone(), 1, Params::default());
        runner.set_rate(60, 10);
        std::thread::sleep(Duration::from_millis(300));
        let mut frame = Frame::default();
        assert!(!runner.latest(&mut frame), "ran over the cap");
        assert!(frame.steps <= 1, "{} steps over the cap", frame.steps);
        // Raising the cap lets it run.
        runner.set_rate(60, 1000);
        let deadline = Instant::now() + Duration::from_secs(20);
        while runner.latest(&mut frame) {
            assert!(Instant::now() < deadline, "never slept");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(frame.steps > 3);
        // A slower rate takes more time for the same ticks.
        let timed = |rate: u32| {
            let runner = SimRunner::start(input.clone(), 1, Params::default());
            runner.set_rate(rate, usize::MAX);
            let began = Instant::now();
            let mut frame = Frame::default();
            while runner.latest(&mut frame) {
                assert!(began.elapsed() < Duration::from_secs(30), "never slept");
                std::thread::sleep(Duration::from_millis(5));
            }
            began.elapsed()
        };
        assert!(timed(20) > timed(240));
    }

    #[test]
    fn the_runner_sleeps_without_stepping_and_wakes_on_commands() {
        let input = synthetic(60, 3, 8);
        let mut runner = SimRunner::start(input.clone(), 1, Params::default());
        let mut frame = Frame::default();
        let deadline = Instant::now() + Duration::from_secs(20);
        while runner.latest(&mut frame) {
            assert!(Instant::now() < deadline, "never slept");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(frame.positions.len(), 60);
        let steps = frame.steps;
        std::thread::sleep(Duration::from_millis(150));
        runner.latest(&mut frame);
        assert_eq!(frame.steps, steps, "stepped while asleep");

        runner.pin(3, [900.0, 900.0]);
        assert!(runner.awake());
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            runner.latest(&mut frame);
            if frame.positions[3] == [900.0, 900.0] {
                break;
            }
            assert!(Instant::now() < deadline, "the pin never landed");
            std::thread::sleep(Duration::from_millis(10));
        }
        runner.release();
        let mut more = input;
        more.keys.push("late".into());
        runner.set_graph(more);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            runner.latest(&mut frame);
            if frame.generation == runner.generation() && frame.positions.len() == 61 {
                break;
            }
            assert!(Instant::now() < deadline, "the new graph never arrived");
            std::thread::sleep(Duration::from_millis(10));
        }
        // Paused, it takes commands but does not step.
        runner.pause(true);
        std::thread::sleep(Duration::from_millis(50));
        runner.latest(&mut frame);
        let steps = frame.steps;
        runner.wake();
        std::thread::sleep(Duration::from_millis(100));
        runner.latest(&mut frame);
        assert_eq!(frame.steps, steps);
        drop(runner);
    }

    #[test]
    fn the_camera_maps_both_ways_and_zooms_around_the_pointer() {
        let mut camera = Camera {
            viewport: [800.0, 600.0],
            ..Camera::default()
        };
        camera.center = [10.0, -20.0];
        camera.zoom = 2.0;
        camera.target_zoom = 2.0;
        let world = [33.0, 44.0];
        let back = camera.to_world(camera.to_screen(world));
        assert!(distance(world, back) < 1e-4);

        let pointer = [600.0, 150.0];
        let under = camera.to_world(pointer);
        camera.zoom_at(pointer, 1.5);
        for _ in 0..120 {
            camera.tick(1.0 / 60.0, None);
        }
        assert!((camera.zoom - 3.0).abs() < 1e-3, "{}", camera.zoom);
        assert!(distance(camera.to_world(pointer), under) < 1e-2);
        assert!(!camera.tick(1.0 / 60.0, None));
        camera.zoom_at(pointer, 1e9);
        for _ in 0..600 {
            camera.tick(1.0 / 60.0, None);
        }
        assert_eq!(camera.zoom, MAX_ZOOM);
    }

    #[test]
    fn the_camera_fits_everything_and_glides_after_a_fling() {
        let mut camera = Camera {
            viewport: [400.0, 300.0],
            ..Camera::default()
        };
        let points = [[-500.0, 0.0], [500.0, 100.0], [0.0, -200.0]];
        let fit = camera.fit_for(&points, 20.0, Lens::OFF);
        for _ in 0..240 {
            camera.tick(1.0 / 60.0, fit);
        }
        for point in points {
            let screen = camera.to_screen(point);
            assert!((0.0..=400.0).contains(&screen[0]) && (0.0..=300.0).contains(&screen[1]));
        }
        camera.pan_by([10.0, 0.0]);
        assert!(!camera.follow);
        let start = camera.center;
        camera.fling([600.0, 0.0]);
        let mut frames = 0;
        while camera.tick(1.0 / 60.0, fit) {
            frames += 1;
            assert!(frames < 600);
        }
        assert!(camera.center[0] < start[0]);
        camera.center_on([1000.0, 1000.0]);
        while camera.tick(1.0 / 60.0, fit) {}
        assert_eq!(camera.center, [1000.0, 1000.0]);
    }

    /// Prints, as one table, the cost of one tick and the steps until sleep at 300, 5,000,
    /// 25,000 and 50,000 notes, on three graphs: `free` (no map) and `map` from [`synthetic`]
    /// (about 0.58 links per note, `Params::default()`), and `realistic` from
    /// `memory::tests::realistic_vault` as the app prepares it (folder skew, hub links, about
    /// 2.2 links per note, `Params::for_nodes`, as `GraphJob` runs it). Run with
    /// `cargo test --release --manifest-path app/roomia-app/Cargo.toml sim_step_cost -- --ignored --nocapture`.
    #[test]
    #[ignore = "timing; run by hand in release"]
    fn sim_step_cost() {
        use crate::state::graph_prepare::PreparedGraph;
        use crate::state::memory::GraphState;
        use crate::state::memory::tests::{print_table, realistic_vault};

        let mut rows = Vec::new();
        for n in [300, 5_000, 25_000, 50_000] {
            let free = synthetic(n, 5, 1);
            let on_map = mapped(free.clone(), 5, 1);
            let notes = realistic_vault(n, 42);
            let mut graph = GraphState::default();
            graph.apply(PreparedGraph::build(
                &notes,
                &[],
                (0..notes.len()).collect(),
                0,
            ));
            let realistic = graph.input().clone();
            drop(graph);
            for (name, params, input) in [
                ("free", Params::default(), free),
                ("map", Params::default(), on_map),
                ("realistic", Params::for_nodes(n), realistic),
            ] {
                let mut sim = GraphSim::new(&input, 1, params);
                // Time up to 120 awake steps (a sim that sleeps sooner, as the big `realistic`
                // ones do under `Params::for_nodes`, must not average in free steps).
                let started = Instant::now();
                let mut steps = 0;
                while steps < 120 && !sim.asleep() {
                    sim.step();
                    steps += 1;
                }
                let per = started.elapsed() / steps.max(1);
                let settled = settle(&mut sim, 5000) + steps as usize;
                let inside = if input.map.is_some() {
                    format!("{:.1}%", share_inside(&sim, &input) * 100.0)
                } else {
                    "-".to_owned()
                };
                rows.push(vec![
                    n.to_string(),
                    name.to_owned(),
                    input.edges.len().to_string(),
                    format!("{:.2}", per.as_secs_f64() * 1000.0),
                    settled.to_string(),
                    inside,
                ]);
            }
        }
        print_table(
            "sim_step_cost (ms per awake step, from up to 120 timed steps; asleep after = steps until the sim sleeps)",
            2,
            &[
                "notes",
                "graph",
                "links",
                "ms/step",
                "asleep after",
                "inside",
            ],
            &rows,
        );
    }

    /// Region `open`'s graph of `whole` (as `GraphState` builds it): its notes free, then its
    /// 1-hop ghosts held off the coast facing where they sit in `at`. Returns it with the nodes.
    fn region_part(whole: &GraphInput, at: &[Vec2], open: u8) -> (GraphInput, Vec<usize>, usize) {
        use crate::state::map_level::{ghost_spot, region_members};
        let map = whole.map.clone().unwrap();
        let mut neighbours = vec![Vec::new(); whole.keys.len()];
        for &(from, to) in &whole.edges {
            neighbours[from].push(to);
            neighbours[to].push(from);
        }
        let (nodes, own) = region_members(&whole.regions, &neighbours, &whole.center, open);
        let mut local = vec![usize::MAX; whole.keys.len()];
        for (index, &node) in nodes.iter().enumerate() {
            local[node] = index;
        }
        let pick = |node: usize| local[node];
        let input = GraphInput {
            keys: nodes.iter().map(|&node| whole.keys[node].clone()).collect(),
            edges: whole
                .edges
                .iter()
                .map(|&(from, to)| (pick(from), pick(to)))
                .filter(|&(a, b)| a != usize::MAX && b != usize::MAX && (a < own || b < own))
                .collect(),
            center: vec![false; nodes.len()],
            map: Some(map.clone()),
            regions: nodes.iter().map(|&node| whole.regions[node]).collect(),
            spawn_rank: nodes.iter().map(|&node| whole.spawn_rank[node]).collect(),
            fixed: nodes
                .iter()
                .enumerate()
                .map(|(index, &node)| (index >= own).then(|| ghost_spot(&map, open, at[node])))
                .collect(),
            part: true,
        };
        (input, nodes, own)
    }

    #[test]
    fn an_open_region_holds_its_ghosts_and_leaving_it_restores_every_other_note() {
        let whole = mapped(synthetic(400, 4, 3), 4, 3);
        let mut sim = GraphSim::new(&whole, 7, Params::for_nodes(400));
        settle(&mut sim, 3_000);
        let before = sim.positions().to_vec();
        let (part, nodes, own) = region_part(&whole, &before, whole.regions[0]);
        assert!(
            own > 0 && nodes.len() > own,
            "the region has notes and ghosts"
        );

        sim.set_graph(&part, true);
        // The region's notes start where they were; the ghosts at their spots, off the land.
        let map = whole.map.as_ref().unwrap();
        for (index, &node) in nodes.iter().enumerate() {
            match part.fixed[index] {
                None => assert_eq!(sim.positions()[index], before[node]),
                Some(spot) => {
                    assert_eq!(sim.positions()[index], spot);
                    assert!(!map.inside(whole.regions[0], spot), "a ghost on the land");
                }
            }
        }
        // Drag a note of the region somewhere and let the region's physics run.
        sim.pin(0, [before[nodes[0]][0] + 40.0, before[nodes[0]][1]]);
        for _ in 0..30 {
            sim.step();
        }
        sim.release();
        settle(&mut sim, 3_000);
        let inside = sim.positions()[..own]
            .iter()
            .filter(|&&p| map.inside(whole.regions[0], p))
            .count();
        assert!(inside * 100 >= own * 98, "{inside} of {own} inside");
        for (index, spot) in part.fixed.iter().enumerate() {
            if let Some(spot) = spot {
                assert_eq!(sim.positions()[index], *spot, "a ghost moved");
            }
        }
        // A ghost cannot be held either.
        sim.pin(own, [0.0, 0.0]);
        assert_eq!(sim.pinned(), None);
        let region_after = sim.positions().to_vec();

        sim.set_graph(&whole, true);
        let mut in_region = vec![None; whole.keys.len()];
        for (index, &node) in nodes[..own].iter().enumerate() {
            in_region[node] = Some(index);
        }
        for (node, &point) in sim.positions().iter().enumerate() {
            match in_region[node] {
                Some(index) => assert_eq!(point, region_after[index], "region note {node}"),
                None => assert_eq!(point, before[node], "note {node} moved while away"),
            }
        }
    }

    #[test]
    fn a_graph_that_is_not_a_part_forgets_parked_notes() {
        let whole = mapped(synthetic(120, 3, 5), 3, 5);
        let mut sim = GraphSim::new(&whole, 7, Params::for_nodes(120));
        settle(&mut sim, 2_000);
        let (part, ..) = region_part(&whole, sim.positions(), whole.regions[0]);
        sim.set_graph(&part, true);
        assert!(!sim.parked.is_empty());
        // A new whole graph comes back as a part's whole: nothing stays parked after it.
        sim.set_graph(&whole, true);
        assert!(sim.parked.is_empty());
    }

    #[test]
    fn a_glide_ends_on_its_view_and_reports_where_it_is_heading() {
        let mut camera = Camera {
            viewport: [800.0, 600.0],
            ..Camera::default()
        };
        camera.glide_to([300.0, -120.0], 0.4);
        assert_eq!(camera.resting_zoom(), 0.4);
        assert!(!camera.follow);
        let mut frames = 0;
        while camera.tick(1.0 / 60.0, None) {
            frames += 1;
            assert!(frames < 600, "the glide never ends");
        }
        assert_eq!(camera.center, [300.0, -120.0]);
        assert_eq!(camera.zoom, 0.4);
        assert_eq!(camera.resting_zoom(), 0.4);
        // A pan takes over from a glide at once.
        camera.glide_to([0.0, 0.0], 2.0);
        camera.pan_by([5.0, 0.0]);
        assert_eq!(camera.resting_zoom(), camera.zoom);
    }

    #[test]
    fn steps_per_second_follow_the_rate() {
        // A chain the physics keeps stepping (no cooling) while the rate is measured.
        let input = GraphInput {
            keys: (0..40).map(|i| format!("n{i}")).collect(),
            edges: (1..40).map(|i| (i - 1, i)).collect(),
            ..GraphInput::default()
        };
        let params = Params {
            alpha_decay: 0.0,
            sleep_energy: 0.0,
            ..Params::default()
        };
        let runner = SimRunner::start(input, 1, params);
        let measure = |runner: &SimRunner, rate: u32| {
            runner.set_rate(rate, usize::MAX);
            std::thread::sleep(Duration::from_millis(100));
            let before = runner.published_steps();
            let start = Instant::now();
            std::thread::sleep(Duration::from_millis(1000));
            let steps = runner.published_steps() - before;
            steps as f32 / start.elapsed().as_secs_f32()
        };
        // A shared runner, busy with the other tests, loses steps to stalls longer than the
        // catch-up allows, and how busy it is changes from one second to the next. So the rate
        // is checked as a ceiling and against the slow rate measured just before, not against
        // what the machine did flat out at another moment.
        let most = measure(&runner, 10_000);
        let slow = measure(&runner, 20);
        let fast = measure(&runner, 80);
        assert!((12.0..=28.0).contains(&slow), "{slow} steps/s at 20");
        let floor = 55.0_f32.min(most * 0.8).min(slow * 2.0);
        assert!(
            (floor..=105.0).contains(&fast),
            "{fast} steps/s at 80, {most} flat out"
        );
    }

    /// A vault like the owner's: `n` notes in seven folders, each linked to about nine others,
    /// most in its own folder.
    fn dense(n: usize, seed: u64) -> GraphInput {
        let groups = MAP_FOLDERS.len();
        let mut random = Random::new(seed);
        let mut edges = Vec::new();
        for index in 1..n {
            for _ in 0..9 {
                let other = if random.next() < 0.75 {
                    let same = (index / groups) as f32;
                    (random.next() * same) as usize * groups + group_of(index, groups)
                } else {
                    (random.next() * index as f32) as usize
                };
                if other != index {
                    edges.push((index, other));
                }
            }
        }
        mapped(
            GraphInput {
                keys: (0..n).map(|index| format!("note-{index}")).collect(),
                edges,
                ..GraphInput::default()
            },
            groups,
            seed,
        )
    }

    #[test]
    fn an_open_region_spreads_its_notes_over_its_land() {
        let whole = dense(1_050, 11);
        let mut sim = GraphSim::new(&whole, 5, Params::for_nodes(whole.keys.len()));
        settle(&mut sim, 3_000);
        let open = whole.map.as_ref().unwrap().region("modules").unwrap();
        let (part, _, own) = region_part(&whole, sim.positions(), open);
        let ghosts = part.keys.len() - own;
        assert!((130..=170).contains(&own), "{own} notes");
        assert!(ghosts >= 40, "{ghosts} ghosts");
        assert!(part.edges.len() >= 600, "{} links", part.edges.len());
        sim.set_graph(&part, true);
        settle(&mut sim, 3_000);

        let notes = &sim.positions()[..own];
        let mut min = [f32::MAX; 2];
        let mut max = [f32::MIN; 2];
        for p in notes {
            min = [min[0].min(p[0]), min[1].min(p[1])];
            max = [max[0].max(p[0]), max[1].max(p[1])];
        }
        let (lo, hi) = part.map.as_ref().unwrap().regions[open as usize].bbox;
        eprintln!(
            "own {own} ghosts {ghosts} links {} notes {min:?}..{max:?} land {lo:?}..{hi:?}",
            part.edges.len()
        );
        for axis in 0..2 {
            let strip = (max[axis] - min[axis]) * 0.15;
            let low = notes
                .iter()
                .filter(|p| p[axis] <= min[axis] + strip)
                .count();
            let high = notes
                .iter()
                .filter(|p| p[axis] >= max[axis] - strip)
                .count();
            assert!(
                low * 100 <= own * 35 && high * 100 <= own * 35,
                "axis {axis}: {low} and {high} of {own} notes in the outer strips"
            );
        }
        let spread = max[0] - min[0];
        let land = hi[0] - lo[0];
        assert!(spread >= land * 0.6, "notes span {spread} of {land}");
    }
}
