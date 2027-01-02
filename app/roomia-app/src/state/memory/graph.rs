use super::*;
use crate::state::graph_camera::{CameraFlight, GraphCamera, ease_smoothstep};
use std::f32::consts::{PI, TAU};

/// All 3D memory graph shapes in selector display order.
pub const GRAPH_SHAPES: [GraphShape; 3] =
    [GraphShape::Brain, GraphShape::World, GraphShape::Galaxy];

const fn shape_index(shape: GraphShape) -> usize {
    match shape {
        GraphShape::Brain => 0,
        GraphShape::World => 1,
        GraphShape::Galaxy => 2,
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
    shape_buffer: Option<Arc<ShapeBuffer>>,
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
        fn same_arc<T>(a: &Option<Arc<T>>, b: &Option<Arc<T>>) -> bool {
            match (a, b) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            }
        }
        Arc::ptr_eq(&self.input, &other.input)
            && Arc::ptr_eq(&self.importance, &other.importance)
            && same_arc(&self.shape_buffer, &other.shape_buffer)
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
    pub focus_on_entry: Option<String>,
    /// Entry resolved by begin_shape_frame, for the view's section and note card.
    pub(crate) entered_note: Option<(String, usize)>,
    pub(super) motion: ShapeMotion,
    /// How fast the camera and morphs move, set by the view from the motion settings every frame:
    /// `None` is the normal speed, 0 is motion off.
    pub motion_speed: Option<f32>,
    pub(super) runner: Option<SimRunner>,
    pub(super) input: Arc<GraphInput>,
    pub(super) frame: Frame,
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
    pub(super) region: Option<RegionView>,
    /// Positions for the current graph worked out here, shown until the physics thread has
    /// published its own: entering or leaving a region swaps the graph, and the picture must not
    /// blink or jump while the thread catches up.
    pub(super) bridge: Vec<Vec2>,
    pub drag: Drag,
    pub viewport: Rc<Cell<Viewport>>,
    pub(super) seen_viewport: Viewport,
    pub(super) last_tick: Option<Instant>,
    /// The physics is allowed to step (the Memory tab's graph is on screen). `show` and `hide`
    /// only talk to the runner when this changes, so a repaint never wakes a settled graph.
    pub(super) shown: bool,
    /// Counts applied graphs, so a card layout is matched with the graph it was drawn for.
    pub(super) build: u64,
    /// The card's own picture, for when there is no physics state to draw.
    pub(super) preview: Option<PreviewLayout>,
    pub(super) preview_busy: bool,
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
    pub(super) by_path: HashMap<String, usize>,
    /// Where the nodes are, indexed; rebuilt only when the positions change.
    pub space: Space,
    pub(super) space_stamp: Option<(u64, u64)>,
    /// The density the theme asks for; `Auto` is resolved by `auto` from measured frames.
    pub(super) density: Density,
    pub(super) auto: AutoDensity,
    /// The hardware knobs in effect, once the app has set them: they replace the density's budget.
    pub(super) knobs: Option<Knobs>,
    /// The rate last sent to the runner, so only a change is sent.
    pub(super) rate_sent: Option<(u32, usize)>,
    /// Build plus paint time of the last frame in milliseconds, set by the graph's paint
    /// closure and taken by the next frame (0 when there is none).
    pub frame_ms: Rc<Cell<f32>>,
    /// What the last paint drew, for the FPS overlay. Written only while the overlay is on.
    pub drawn: Rc<Cell<super::frame_stats::Drawn>>,
    /// Set by the paint closure when it asked for another frame (`request_animation_frame`), taken
    /// by the next render: the `ROOMIA_FRAME_STATS` interval counts only after such a frame.
    pub frame_requested: Rc<Cell<bool>>,
    /// How many points `space` was built for, and when.
    pub(super) space_len: usize,
    pub(super) space_at: Option<Instant>,
    /// Per-node visibility mask for the currently shown graph (empty means all visible).
    pub visible_mask: Vec<bool>,
    /// Bumped whenever `visible_mask` changes, so `MapLevel` rebuilds without resetting physics.
    pub(super) filter_rev: u64,
    /// Active 3D memory graph shape (`Brain`, `World`, or `Galaxy`).
    pub(super) shape: GraphShape,
    /// Last camera state saved per 3D shape so switching shapes keeps each view's pan and zoom.
    pub(super) shape_cameras: [Option<Camera>; 3],
    /// Immutable 3D shape and note buffers prepared off the UI thread, swapped in O(1).
    pub(super) shape_buffer: Option<Arc<ShapeBuffer>>,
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

/// Screen pixels kept free around a fitted graph.
pub const FIT_MARGIN: f32 = 36.0;

/// Up to this many notes, fewer than one per known folder, a room is new: the graph frames its
/// whole map, not only its notes.
const NEW_ROOM_NOTES: usize = FOLDERS.len();

/// A radius on screen: the world radius scaled by zoom, within limits.
pub fn screen_radius(world: f32, zoom: f32) -> f32 {
    (world * zoom).clamp(1.6, 30.0)
}

impl GraphState {
    #[cfg(feature = "snapshots")]
    pub fn has_shape_buffer(&self, shape: GraphShape) -> bool {
        self.shape_buffer
            .as_ref()
            .is_some_and(|buffer| buffer.shape == shape)
    }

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

    /// Swaps a prepared graph in and hands the runner its input. The rest of the bookkeeping
    /// (build count, card, open region, bridge) is the caller's.
    pub(super) fn swap_graph(&mut self, mut prepared: PreparedGraph) -> PreparedGraph {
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
        swap(&mut self.shape_buffer, &mut prepared.shape_buffer);
        if let Some(buffer) = &self.shape_buffer {
            self.shape = buffer.shape;
        }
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
        self.motion = ShapeMotion::default();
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

    /// Active 3D memory graph shape (`Brain`, `World`, or `Galaxy`).
    pub fn shape(&self) -> GraphShape {
        self.shape
    }

    /// Switches the active 3D shape, saving the current shape's camera and restoring the target
    /// shape's last camera (or the default overview if it has not been visited yet). Returns
    /// whether the active shape changed.
    pub fn set_shape(&mut self, target: GraphShape) -> bool {
        if self.shape == target {
            return false;
        }
        self.switch_shape_camera(target);
        true
    }

    /// Sets the active shape before any buffer is loaded (or restores the chosen shape when an
    /// older rebuild lands) without altering saved per-shape cameras.
    pub(super) fn set_initial_shape(&mut self, shape: GraphShape) {
        self.shape = shape;
    }

    /// Saved or active camera state for `shape`.
    #[cfg(test)]
    pub fn camera_for_shape(&self, shape: GraphShape) -> Camera {
        if self.shape == shape {
            self.camera
        } else {
            self.shape_cameras[shape_index(shape)].unwrap_or_default()
        }
    }

    fn switch_shape_camera(&mut self, target: GraphShape) {
        let viewport = self.camera.viewport;
        let mut leaving = self.camera;
        leaving.fling([0.0, 0.0]);
        self.shape_cameras[shape_index(self.shape)] = Some(leaving);
        self.shape = target;
        let mut next = self.shape_cameras[shape_index(target)].unwrap_or_default();
        next.viewport = viewport;
        next.fling([0.0, 0.0]);
        self.camera = next;
        self.hover = None;
        self.hover_region = None;
        self.drag = Drag::None;
    }

    /// Immutable 3D shape and note buffers prepared off the UI thread for the whole vault.
    pub fn shape_buffer(&self) -> Option<&Arc<ShapeBuffer>> {
        if self.motion.drawing
            && let Some(frame) = self.motion.frame.as_ref()
        {
            return Some(frame);
        }
        self.region
            .as_ref()
            .and_then(|open| open.whole.shape_buffer.as_ref())
            .or(self.shape_buffer.as_ref())
    }

    /// Creates an off-thread job to re-project the current shape buffer onto `target` without
    /// rebuilding adjacency, importance, lands, or filters. Returns `None` when the active
    /// buffer is already prepared for `target`.
    pub fn shape_switch_job(&self, target: GraphShape) -> Option<ShapeSwitchJob> {
        let current = self.shape_buffer();
        if current.is_some_and(|buf| buf.shape == target) {
            return None;
        }
        Some(ShapeSwitchJob {
            build: self.build,
            target,
            source: current.cloned(),
        })
    }

    /// Swaps in a finished off-thread shape re-projection in O(1), returning the retired buffer
    /// so the caller can drop it off the UI thread. Ignores stale jobs from an older graph build.
    pub fn apply_shape_switch(&mut self, built: BuiltShape) -> Option<Arc<ShapeBuffer>> {
        if built.build != self.build {
            return None;
        }
        if self.shape != built.buffer.shape {
            self.switch_shape_camera(built.buffer.shape);
        }
        if let Some(open) = &mut self.region {
            open.whole.shape_buffer = Some(built.buffer.clone());
        }
        self.shape_buffer.replace(built.buffer)
    }

    /// Everything a scene is built from that can change between two frames, apart from what
    /// the caller passes (the selection, the theme and the budget). Two equal stamps mean the
    /// same scene, so the view builds it once and keeps it until the stamp changes.
    pub fn scene_stamp(&self) -> SceneStamp {
        SceneStamp {
            base: SceneBaseStamp {
                input: self.input.clone(),
                importance: self.importance.clone(),
                shape_buffer: self.shape_buffer().cloned(),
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
        let moving = self.tick_camera(dt, fit);
        let wanted = awake || moving || resized;
        self.last_tick = wanted.then_some(now);
        wanted
    }

    /// [`GraphState::advance`] for the 3D shape view: no physics, and fitting means the
    /// shape's overview. Returns whether another frame is wanted.
    pub fn advance_shape(&mut self, now: Instant) -> bool {
        let viewport = self.viewport.get();
        let resized = viewport.size != self.seen_viewport.size;
        if resized {
            self.seen_viewport = viewport;
            self.camera.viewport = [viewport.size[0].max(1.0), viewport.size[1].max(1.0)];
        }
        let dt = self
            .last_tick
            .map_or(0.0, |last| now.duration_since(last).as_secs_f32());
        if self.motion.journey.is_some() {
            self.last_tick = Some(now);
            return true;
        }
        let fit = self.camera.follow.then_some(([0.0, 0.0], 1.0));
        let wanted = self.tick_camera(dt, fit) || resized;
        self.last_tick = wanted.then_some(now);
        wanted
    }

    fn speed(&self) -> f32 {
        self.motion_speed.unwrap_or(1.0)
    }

    /// Moves the camera `dt` seconds at the motion speed. With motion off it goes straight to
    /// where it was heading. Returns whether it is still moving.
    fn tick_camera(&mut self, dt: f32, fit: Option<(Vec2, f32)>) -> bool {
        let speed = self.speed();
        if speed > 0.0 {
            return self.camera.tick(dt * speed, fit);
        }
        self.camera.fling([0.0, 0.0]);
        // The longest steps the camera takes, all at once; far more than any flight needs.
        for _ in 0..64 {
            if !self.camera.tick(0.1, fit) {
                break;
            }
        }
        false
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

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ShapeStyle {
    Kinetic,
    Orbit,
    Prism,
}

#[derive(Debug)]
struct Journey {
    started: Instant,
    camera: CameraFlight,
    // None on entry. Interrupted morphs start at the last rendered coordinates.
    from: Option<Arc<ShapeBuffer>>,
    flight: bool,
    focus: Option<[f32; 3]>,
    /// The [`path_seeds`] of every note, then every decorative dot, worked out once per morph.
    seeds: Vec<[f32; 4]>,
}

#[derive(Debug, Default)]
pub(super) struct ShapeMotion {
    target: Option<Arc<ShapeBuffer>>,
    last: Option<(Camera, GraphCamera)>,
    journey: Option<Journey>,
    drawing: bool,
    frame: Option<Arc<ShapeBuffer>>,
    spare: Option<Arc<ShapeBuffer>>,
    traces: HashMap<usize, Vec2>,
}

pub struct ShapeEffects {
    pub progress: f32,
    pub center: Vec2,
    pub flight: bool,
    pub trails: Vec<(usize, Vec2, Vec2, f32)>,
}

pub fn shape_random(seed: usize) -> f32 {
    let n = ((seed as f64 + 4.) * 43.12).sin() * 15236.24;
    (n - n.floor()) as f32
}

/// The random numbers that scatter point `id` along its morph path.
fn path_seeds(id: usize) -> [f32; 4] {
    [0, 3200, 6400, 9600].map(|offset| shape_random(id + offset))
}

/// The frame budget of a morph: how many notes on screen get their full path, counted by region
/// on the Brain and all together (one entry) elsewhere. It covers every note the renderer can
/// draw under `limit`, with room to spare; the Brain shares its budget by region, so each region
/// gets twice its share.
fn path_quotas(buffer: &ShapeBuffer, visible_mask: &[bool], limit: usize) -> Vec<usize> {
    if buffer.shape != GraphShape::Brain {
        return vec![limit.saturating_add(limit / 4)];
    }
    let mut counts = vec![0usize; 1 << u8::BITS];
    for note in buffer.visible_notes(visible_mask) {
        counts[usize::from(note.region)] += 1;
    }
    let total = counts.iter().sum::<usize>().max(1);
    counts
        .into_iter()
        .map(|count| {
            count
                .saturating_mul(limit)
                .div_ceil(total)
                .saturating_mul(2)
        })
        .collect()
}

/// Where a point is `t` of the way through a morph. Without `full` it goes straight there, which
/// costs far less: for notes over the frame budget.
fn layout_point(
    style: ShapeStyle,
    t: f32,
    [u, v, w, k]: [f32; 4],
    region: u8,
    from: Option<[f32; 3]>,
    b: [f32; 3],
    full: bool,
) -> [f32; 3] {
    let g = f32::from(region % 8);
    let intro = from.is_none();
    let a = from.unwrap_or_else(|| {
        let (sin, cos) = (v * TAU).sin_cos();
        match style {
            ShapeStyle::Kinetic => [0.03 * cos, 0.03 * sin, u * 0.25],
            ShapeStyle::Orbit => [1.78 * cos, w * 1.4 - 0.7, 1.78 * sin],
            ShapeStyle::Prism => [b[0] * 2.3, (g / 7. - 0.5) * 1.6, u * 0.15],
        }
    });
    let lag = if style == ShapeStyle::Prism {
        0.23 * g / 7.
    } else {
        0.18 * w
    };
    let local = ((t - lag) / (1. - lag)).clamp(0., 1.);
    let q = ease_smoothstep(local);
    let arc = (q * PI).sin();
    let mut p = std::array::from_fn(|i| a[i] + (b[i] - a[i]) * q);
    if !full {
        return p;
    }
    let strand = match style {
        ShapeStyle::Kinetic => {
            let impulse = if intro {
                (q * 1.25 * PI).sin().powi(2) * (1. - q) * 1.6
            } else {
                arc * if k > 0.55 { 0.75 } else { -0.75 }
            };
            for i in 0..3 {
                p[i] += b[i] * impulse;
            }
            p[0] += arc * (u - 0.5) * 0.5;
            p[1] += arc * (v - 0.5) * 0.42;
            return p;
        }
        ShapeStyle::Orbit => {
            let r = if intro { 1.4 } else { 0.94 } + 0.26 * (v - 0.5);
            let angle = (g / 8. + local * (0.85 + u * 0.23)) * TAU + w * 0.3;
            [
                r * angle.cos(),
                0.22 * (angle * 3. + t * TAU).sin() + (k - 0.5) * 0.21,
                r * angle.sin(),
            ]
        }
        ShapeStyle::Prism => {
            let phase = g * TAU / 8. + u * 4. + q * TAU;
            [
                2.35 * (u - 0.5),
                0.53 * phase.sin() + 0.1 * (k - 0.5),
                0.53 * phase.cos() + 0.08 * (v - 0.5),
            ]
        }
    };
    std::array::from_fn(|i| p[i] + (strand[i] - p[i]) * arc)
}

impl GraphState {
    /// Feed the scene a transient buffer only during drawing. Background jobs and
    /// pointer actions outside this pass always see the immutable destination.
    pub fn begin_shape_frame(
        &mut self,
        pose: &mut GraphCamera,
        style: Option<ShapeStyle>,
        now: Instant,
    ) {
        let Some(target) = self.shape_buffer().cloned() else {
            return;
        };
        let viewport = self.camera.viewport;
        if viewport[0] <= 1. || viewport[1] <= 1. {
            return;
        }
        let limit = self.budget().point_limit;
        let entry_path = self.focus_on_entry.take();
        let focus = entry_path
            .as_deref()
            .and_then(|path| self.index_of(path))
            .and_then(|n| target.note(n));
        if let Some(note) = focus {
            self.entered_note = entry_path.map(|path| (path, note.region as usize));
            *pose = pose.focus_point_pose(target.shape, viewport, note.position);
            self.camera
                .glide_to([-pose.x / pose.zoom, -pose.y / pose.zoom], pose.zoom);
        }
        let speed = self.speed();
        let Some(style) = style.filter(|_| speed > 0.0) else {
            // A flight cut off here lands at once, unless the camera was just moved elsewhere.
            if let Some(journey) = &self.motion.journey
                && self.motion.last == Some((self.camera, *pose))
            {
                *pose = journey.camera.to;
                self.camera
                    .glide_to([-pose.x / pose.zoom, -pose.y / pose.zoom], pose.zoom);
            }
            self.motion = ShapeMotion::default();
            return;
        };
        let m = &mut self.motion;
        let entry = m.target.is_none();
        let switch = m
            .target
            .as_ref()
            .is_some_and(|old| old.shape != target.shape);
        let (previous, orientation) = m
            .last
            .unwrap_or((self.camera, GraphCamera::overview(target.shape)));
        let old = GraphCamera {
            x: -previous.center[0] * previous.zoom,
            y: -previous.center[1] * previous.zoom,
            zoom: previous.zoom,
            ..orientation
        };
        // The navigation controls put their destination in pose and request
        // the corresponding glide. A wheel zoom or orbit drag cancels it.
        let mut glide = self.camera;
        glide.glide_to([-pose.x / pose.zoom, -pose.y / pose.zoom], pose.zoom);
        let flight = glide == self.camera
            && (focus.is_some() || *pose != orientation || previous != self.camera);
        if entry || switch || flight {
            let duration = if flight {
                if style == ShapeStyle::Orbit {
                    1440.
                } else {
                    1130.
                }
            } else if entry {
                1580.
            } else {
                1740.
            };
            let to = if flight {
                *pose
            } else {
                GraphCamera::overview(target.shape)
            };
            let from = if switch {
                m.frame.take().or_else(|| m.target.clone())
            } else {
                None
            };
            // Match a navigation flight to its note once. Section and overview
            // flights use the projected centre of the shape instead.
            let focus = focus.map(|n| n.position).or_else(|| {
                if !flight || to.zoom < crate::state::graph_camera::FOCUS_MIN_ZOOM {
                    return None;
                }
                let [w, h] = viewport;
                let end = to.projection(target.shape, viewport);
                let x = w * 0.5 - (w * 0.16).min(166.);
                target
                    .visible_notes(&self.visible_mask)
                    .find(|n| {
                        let p = end.project(n.position);
                        (p.x - x).abs() < 0.1 && (p.y - h * 0.5).abs() < 0.1
                    })
                    .map(|n| n.position)
            });
            m.journey = Some(Journey {
                focus,
                started: now,
                camera: CameraFlight::new(old, to, duration),
                from,
                flight,
                seeds: Vec::new(),
            });
            m.traces.clear();
            m.frame = None;
            m.spare = None;
        } else if previous != self.camera
            || *pose != orientation
            || self.drag != Drag::None
            || m.target.as_ref().is_some_and(|b| !Arc::ptr_eq(b, &target))
        {
            *m = ShapeMotion::default();
        }
        m.target = Some(target.clone());
        let Some(j) = m.journey.as_mut() else { return };
        let elapsed = now.saturating_duration_since(j.started).as_secs_f32() * 1000. * speed;
        let mut view = j.camera.advance(elapsed - j.camera.age_ms);
        let t = j.camera.progress();
        let e = ease_smoothstep(t);
        let arc = (e * PI).sin();
        if !j.camera.is_finished() {
            if j.flight {
                match style {
                    ShapeStyle::Orbit => {
                        view.yaw += arc * 0.68;
                        view.pitch += (e * TAU).sin() * 0.23;
                        view.zoom *= 1. - 0.28 * arc;
                        view.x -= arc * viewport[0] * 0.065;
                    }
                    ShapeStyle::Kinetic => view.zoom *= 1. + 0.12 * arc,
                    ShapeStyle::Prism => {}
                }
            } else {
                let (yaw, pitch, zoom) = match style {
                    ShapeStyle::Orbit => (1.28, 0.42, 0.23),
                    ShapeStyle::Kinetic => (0.23, 0., 0.08),
                    ShapeStyle::Prism => (-0.18, -0.14, 0.08),
                };
                view.yaw += yaw * arc;
                view.pitch += pitch * arc;
                view.zoom *= 1. - zoom * arc;
                // Two working buffers let the scene retain the preceding frame.
                std::mem::swap(&mut m.frame, &mut m.spare);
                let frame = Arc::make_mut(m.frame.get_or_insert_with(|| target.clone()));
                let points = frame.notes.len() + frame.decorative.len();
                if j.seeds.len() != points {
                    j.seeds = (0..points).map(path_seeds).collect();
                }
                let projection = view.projection(target.shape, viewport);
                let mut quotas = path_quotas(&target, &self.visible_mask, limit);
                // Most important first, as the renderer fills its budget.
                for &node in &target.notes_by_importance {
                    let from = j.from.as_ref().and_then(|b| b.note(node));
                    let from = from.map(|n| n.position);
                    let note = &mut frame.notes[node];
                    let quota = if target.shape == GraphShape::Brain {
                        &mut quotas[usize::from(note.region)]
                    } else {
                        &mut quotas[0]
                    };
                    let full = *quota > 0 && self.visible_mask.get(node).copied().unwrap_or(true);
                    note.position = layout_point(
                        style,
                        t,
                        j.seeds[node],
                        note.region,
                        from,
                        target.notes[node].position,
                        full,
                    );
                    if full && projection.is_visible(projection.project(note.position)) {
                        *quota -= 1;
                    }
                }
                for (i, dot) in frame.decorative.iter_mut().enumerate() {
                    let from = j
                        .from
                        .as_ref()
                        .and_then(|b| b.decorative.get(i))
                        .map(|n| n.position);
                    dot.position = layout_point(
                        style,
                        t,
                        j.seeds[i + frame.notes.len()],
                        dot.region,
                        from,
                        target.decorative[i].position,
                        true,
                    );
                }
                m.drawing = true;
            }
        } else {
            m.journey = None;
            m.frame = None;
            m.spare = None;
            m.traces.clear();
        }
        *pose = view;
        self.camera.pan_by([0., 0.]);
        self.camera.center = [-view.x / view.zoom, -view.y / view.zoom];
        self.camera.zoom = view.zoom;
        self.camera.limit_zoom(view.zoom, view.zoom);
    }

    pub fn end_shape_frame(&mut self, pose: GraphCamera) -> Option<ShapeEffects> {
        let limit = self.budget().point_limit;
        let m = &mut self.motion;
        m.drawing = false;
        m.last = Some((self.camera, pose));
        let j = m.journey.as_ref()?;
        let buffer = m.frame.as_ref().or(m.target.as_ref())?;
        let [w, h] = self.camera.viewport;
        let camera = GraphCamera {
            zoom: self.camera.zoom,
            x: -self.camera.center[0] * self.camera.zoom,
            y: -self.camera.center[1] * self.camera.zoom,
            ..pose
        }
        .projection(buffer.shape, [w, h]);
        let mut trails = Vec::new();
        // A trail joins two consecutive frames: a note that was not sampled on screen in the
        // last one (filtered, over budget, out of view) must not reach back to an older place.
        let previous = std::mem::take(&mut m.traces);
        for note in buffer
            .visible_notes(&self.visible_mask)
            .take(limit)
            .step_by(5)
        {
            let point = camera.project(note.position);
            if !camera.is_visible(point) {
                continue;
            }
            let p = point.screen();
            if let Some(&prev) = previous.get(&note.node) {
                trails.push((note.node, p, prev, shape_random(note.node + 9600) + 0.32));
            }
            m.traces.insert(note.node, p);
        }
        let center = j
            .focus
            .map_or(camera.center, |position| camera.project(position).screen());
        Some(ShapeEffects {
            progress: j.camera.progress(),
            flight: j.flight,
            center,
            trails,
        })
    }
}
