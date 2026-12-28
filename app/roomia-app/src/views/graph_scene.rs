//! The graph scene: what is on screen for a frame, built from the graph state and painted.

use std::{
    borrow::Cow,
    cell::RefCell,
    cmp::Reverse,
    collections::BTreeMap,
    path::Path,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use gpui::{
    Bounds, BoxShadow, ContentMask, Corners, FillOptions, FillRule, FontWeight, PathBuilder,
    PathStyle, Pixels, Point, SharedString, TextAlign, Window, fill, point, px, size,
};

use super::widgets::hsla;
use crate::{
    state::{
        graph_density::Budget,
        graph_filter::hidden_neighbors,
        graph_importance::world_radius,
        graph_lens::Lens,
        graph_map::SPARSE_RADIUS,
        graph_sim::{Camera, Vec2},
        map_level::{Level, MAP_ZOOM, MapLevel},
        memory::{self, Drag, GraphState, MemoryNote, screen_radius},
    },
    theme::Color,
};

// The scene limits (`max_nodes`, `point_limit`, `point_cells`, `point_edges`, `label_limit`,
// `curved_edge_limit`, `shadow_limit`) come from the `Budget` passed to `build_scene`.
// More nodes than `max_nodes.min(point_limit)` on screen: each screen cell of nodes draws one
// plain point (no ring, shadow or label), and links are drawn once per pair of cells. The
// hovered node, its neighbours and the selected one still draw in full on top.
/// The High-density point limits, kept for the sidebar card, which has its own fixed budget.
pub(super) const POINT_LIMIT: usize = 4_000;
pub(super) const POINT_EDGES: usize = 12_000;
/// From this zoom labels that fit show in full, up to `Budget::label_limit` of them.
const LABEL_ZOOM: f32 = 1.15;
// The label cap per frame is `Budget::label_limit`. Past it the hovered node, its neighbours,
// the selected note and then the best linked notes win, and the last ones fade out.
/// Below `LABEL_ZOOM` labels fade in over this much zoom, the best linked first, instead of
/// all appearing at once.
const LABEL_FADE: f32 = 0.2;
/// Label sizes snap to this step (pixels), so a zoom reuses a handful of shaped sizes and
/// rasterized glyphs instead of making new ones every frame.
const LABEL_SIZE_STEP: f32 = 0.5;
const LABEL_GAP: f32 = 3.0;
const LABEL_LINE_HEIGHT: f32 = 1.3;
const LABEL_BACKING_PAD: f32 = 0.35;
const LABEL_CHAR_WIDTH: f32 = 1.05;
/// Start replacing the overview cables with single links before leaving the Map level.
const EDGE_BUNDLE_FADE: f32 = 0.10;
const EDGE_BUNDLE_ZOOM: f32 = MAP_ZOOM - EDGE_BUNDLE_FADE;
/// How much of its colour an open region's ghost (a linked note of another region) and its
/// links keep.
pub(super) const GHOST_ALPHA: f32 = 0.3;

/// One link as drawn: a curve from `from` to `to` that narrows from `start_width` to
/// `end_width`, bowed sideways by `bow` times its length.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct EdgeShape {
    pub(super) from: Vec2,
    pub(super) to: Vec2,
    pub(super) start_width: f32,
    pub(super) end_width: f32,
    pub(super) bow: f32,
}

/// Links of one colour, painted as one path.
#[derive(Debug)]
pub(super) struct EdgeBatch {
    pub(super) color: Color,
    edges: Vec<EdgeShape>,
}

#[derive(Debug)]
struct CableDraw {
    from: Vec2,
    to: Vec2,
    tie: Vec2,
    links: usize,
    color: gpui::Hsla,
    fan: Vec<EdgeShape>,
}

impl CableDraw {
    fn width(&self) -> f32 {
        0.8 + 0.65 * (self.links as f32).sqrt()
    }

    /// Whether the trunk path made for `self` also fits `other`: the colour is applied when
    /// painting, so only the endpoints, tie and width (`links`) matter.
    fn same_trunk(&self, other: &Self) -> bool {
        self.from == other.from
            && self.to == other.to
            && self.tie == other.tie
            && self.links == other.links
    }
}

#[derive(Debug)]
struct NodeDraw {
    at: Vec2,
    radius: f32,
    fill: Color,
    ring: Color,
    ring_width: f32,
    glow: Option<Color>,
    shadow: Option<Color>,
}

#[derive(Debug)]
struct LabelDraw {
    text: SharedString,
    /// Top centre.
    at: Vec2,
    color: Color,
    size: f32,
    bold: bool,
    backing: Option<Color>,
}

/// A soft disc behind a folder's notes.
#[derive(Debug)]
struct Halo {
    at: Vec2,
    radius: f32,
    color: Color,
}

/// One region's land at the Map level: its coast rings on screen, outlined (and softly tinted on
/// hover; dots provide the interior colour).
#[derive(Debug)]
pub(super) struct LandDraw {
    /// The region id in the map (read by the tests; the region click of T51 will need it).
    #[cfg_attr(not(test), allow(dead_code))]
    region: u8,
    /// Closed rings in pixels; holes run the other way, so a non-zero fill leaves them open.
    contours: Vec<Vec<Vec2>>,
    /// Optional faint hover tint; `None` when calm so the dots colour the continent.
    fill: Option<Color>,
    /// Coastline outline, in the folder colour.
    stroke: Option<Color>,
    /// Outline width in pixels: `graph.land_border` scaled by the zoom.
    width: f32,
}

/// Everything one frame of the graph draws, in pixels from the graph's top left, back to front.
#[derive(Debug, Default)]
pub(super) struct Scene {
    /// Map level only: the lands, under everything else.
    lands: Vec<LandDraw>,
    halos: Vec<Halo>,
    folders: Vec<LabelDraw>,
    edges: Vec<EdgeBatch>,
    cables: Vec<CableDraw>,
    nodes: Vec<NodeDraw>,
    labels: Vec<LabelDraw>,
    /// Map level only: region names at their cores, never overlapping, on top.
    region_labels: Vec<LabelDraw>,
    /// The GPUI paths of the links, lands and cables, made by the first paint and kept for the
    /// next ones while the scene is kept (see [`SceneCache`]).
    paths: RefCell<Option<(Point<Pixels>, Rc<ScenePaths>)>>,
    /// The scene this one replaced, until its paths are made (see [`Prior`]).
    prior: Prior,
}

/// The scene before this one, lent to the first `paths_at` so a land whose rings did not move
/// (a hover only recolours it) keeps its tessellated fill and outline. Dropped by that call, and
/// by the next scene's own `inherit_from`, so the chain is never longer than two scenes. Left
/// out of the `Debug` output: it is not part of what is drawn.
#[derive(Default)]
struct Prior(RefCell<Option<Rc<Scene>>>);

impl std::fmt::Debug for Prior {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Prior")
    }
}

impl LandDraw {
    /// Whether the paths made for `self` (rings and outline width) also fit `other`: the colours
    /// are applied when painting, so only their presence matters.
    fn same_shape(&self, other: &Self) -> bool {
        self.region == other.region
            && self.width == other.width
            && self.fill.is_some() == other.fill.is_some()
            && self.stroke.is_some() == other.stroke.is_some()
            && self.contours == other.contours
    }
}

/// The tessellated paths of one scene at one window position, in the order `paint_scene`
/// paints them. Tessellating them is the CPU part of painting links, lands and cables; a
/// kept scene paints the same paths again instead of making them again.
#[derive(Debug)]
struct ScenePaths {
    edges: Vec<Option<gpui::Path>>,
    fans: Vec<Option<gpui::Path>>,
    cables: Vec<Option<gpui::Path>>,
    land_fills: Vec<Option<gpui::Path>>,
    land_outlines: Vec<Option<gpui::Path>>,
}

/// The paths of `prior` at `origin`, with `prior` itself, if it was painted there.
fn painted_prior(prior: &Scene, origin: Point<Pixels>) -> Option<(Rc<ScenePaths>, &Scene)> {
    let kept = prior.paths.borrow();
    let (at, paths) = kept.as_ref()?;
    (*at == origin).then(|| (paths.clone(), prior))
}

impl ScenePaths {
    /// The land path at `index` of `scene`: the one `prior` made when its land has the same
    /// shape, else made now.
    fn land(
        scene: &Scene,
        index: usize,
        prior: Option<&(Rc<ScenePaths>, &Scene)>,
        pick: fn(&ScenePaths) -> &[Option<gpui::Path>],
        make: impl FnOnce(&LandDraw) -> Option<gpui::Path>,
    ) -> Option<gpui::Path> {
        let land = &scene.lands[index];
        if let Some((paths, old_scene)) = prior
            && old_scene
                .lands
                .get(index)
                .is_some_and(|old| old.same_shape(land))
            && let Some(path) = pick(paths).get(index)
        {
            return path.clone();
        }
        make(land)
    }

    fn build(scene: &Scene, origin: Point<Pixels>, prior: Option<&Scene>) -> Self {
        let prior = prior.and_then(|old| painted_prior(old, origin));
        Self {
            edges: scene
                .edges
                .iter()
                .enumerate()
                .map(|(index, batch)| {
                    if let Some((paths, old_scene)) = &prior
                        && old_scene
                            .edges
                            .get(index)
                            .is_some_and(|old| old.edges == batch.edges)
                        && let Some(path) = paths.edges.get(index)
                    {
                        return path.clone();
                    }
                    edge_path(batch, origin)
                })
                .collect(),
            fans: scene
                .cables
                .iter()
                .enumerate()
                .map(|(index, cable)| {
                    if let Some((paths, old_scene)) = &prior
                        && old_scene
                            .cables
                            .get(index)
                            .is_some_and(|old| old.fan == cable.fan)
                        && let Some(path) = paths.fans.get(index)
                    {
                        return path.clone();
                    }
                    (!cable.fan.is_empty())
                        .then(|| edge_shapes_path(&cable.fan, origin))
                        .flatten()
                })
                .collect(),
            cables: scene
                .cables
                .iter()
                .enumerate()
                .map(|(index, cable)| {
                    if let Some((paths, old_scene)) = &prior
                        && old_scene
                            .cables
                            .get(index)
                            .is_some_and(|old| old.same_trunk(cable))
                        && let Some(path) = paths.cables.get(index)
                    {
                        return path.clone();
                    }
                    cable_path(cable, origin)
                })
                .collect(),
            land_fills: (0..scene.lands.len())
                .map(|index| {
                    let pick: fn(&ScenePaths) -> &[Option<gpui::Path>] = |p| &p.land_fills;
                    Self::land(scene, index, prior.as_ref(), pick, |land| {
                        land.fill.and_then(|_| land_path(land, origin))
                    })
                })
                .collect(),
            land_outlines: (0..scene.lands.len())
                .map(|index| {
                    let pick: fn(&ScenePaths) -> &[Option<gpui::Path>] = |p| &p.land_outlines;
                    Self::land(scene, index, prior.as_ref(), pick, |land| {
                        land.stroke
                            .and_then(|stroke| edge_path(&land_outline(land, stroke), origin))
                    })
                })
                .collect(),
        }
    }
}

impl Scene {
    /// The paths of this scene at `origin`: made once, then shared by every paint at it.
    fn paths_at(&self, origin: Point<Pixels>) -> Rc<ScenePaths> {
        let mut kept = self.paths.borrow_mut();
        if let Some((at, paths)) = kept.as_ref()
            && *at == origin
        {
            return paths.clone();
        }
        let prior = self.prior.0.borrow_mut().take();
        let paths = Rc::new(ScenePaths::build(self, origin, prior.as_deref()));
        *kept = Some((origin, paths.clone()));
        paths
    }

    /// Lends `prior` (the scene this one replaces) to the first `paths_at`.
    fn inherit_from(&self, prior: &Rc<Scene>) {
        prior.prior.0.borrow_mut().take();
        *self.prior.0.borrow_mut() = Some(prior.clone());
    }
}

/// The scene kept for the next frame, in two layers. The base holds what neither the camera nor
/// the pointer changes (the nodes' positions, filters, level, Map level, selection, theme and
/// budget; see [`SceneBase`]) and is made once for as long as those stay. The scene itself is
/// made on top of it again when the camera or the pointer changes. The globe's ticker (and
/// anything else that repaints the app) renders the graph about thirty times a second with the
/// layout at rest; those frames reuse the scene and its paths.
#[derive(Default)]
pub(super) struct SceneCache {
    base: Option<BaseEntry>,
    kept: Option<(u64, memory::SceneViewStamp, Rc<Scene>)>,
    /// How many bases were made, read by the tests.
    #[cfg_attr(not(test), allow(dead_code))]
    base_builds: u64,
}

struct BaseEntry {
    key: BaseKey,
    /// Counts the bases made: a scene is kept only with the base it was made on.
    generation: u64,
    shared: Rc<SceneBase>,
}

struct BaseKey {
    stamp: memory::SceneBaseStamp,
    level: Level,
    selected: Option<usize>,
    theme: Arc<crate::theme::Theme>,
    budget: Budget,
}

impl BaseKey {
    fn matches(
        &self,
        stamp: &memory::SceneBaseStamp,
        level: Level,
        selected: Option<usize>,
        theme: &Arc<crate::theme::Theme>,
        budget: &Budget,
    ) -> bool {
        self.level == level
            && self.selected == selected
            && Arc::ptr_eq(&self.theme, theme)
            && self.budget == *budget
            && self.stamp == *stamp
    }
}

impl SceneCache {
    /// What the kept scene holds, for the memory log. Paths are what the GPU is handed.
    pub(super) fn sizes(&self) -> Vec<(&'static str, u64)> {
        let Some((_, _, scene)) = &self.kept else {
            return Vec::new();
        };
        let paths = scene.paths.borrow().as_ref().map_or(0, |(_, paths)| {
            [
                &paths.edges,
                &paths.fans,
                &paths.cables,
                &paths.land_fills,
                &paths.land_outlines,
            ]
            .iter()
            .map(|list| list.iter().flatten().count())
            .sum()
        });
        let edges: usize = scene.edges.iter().map(|batch| batch.edges.len()).sum();
        [
            ("scene_nodes", scene.nodes.len()),
            (
                "scene_labels",
                scene.labels.len() + scene.region_labels.len(),
            ),
            ("scene_edges", edges),
            ("scene_cables", scene.cables.len()),
            ("scene_lands", scene.lands.len()),
            ("scene_paths", paths),
        ]
        .map(|(name, size)| (name, size as u64))
        .to_vec()
    }

    /// The scene for `graph`, and whether it is the one kept from the last frame. The theme
    /// is compared by identity: a changed theme is a new `Arc`.
    pub(super) fn scene(
        &mut self,
        graph: &GraphState,
        selected: Option<usize>,
        theme: &Arc<crate::theme::Theme>,
        budget: &Budget,
    ) -> (Rc<Scene>, bool) {
        let stamp = graph.scene_stamp();
        let (generation, shared) = self.base_for(graph, &stamp.base, selected, theme, budget);
        if let Some((kept_on, view, scene)) = &self.kept
            && *kept_on == generation
            && *view == stamp.view
        {
            return (scene.clone(), true);
        }
        let scene = Rc::new(build_scene_on(&shared, graph, selected, theme, budget));
        if let Some((_, _, prior)) = &self.kept {
            scene.inherit_from(prior);
        }
        self.kept = Some((generation, stamp.view, scene.clone()));
        (scene, false)
    }

    /// The base for the graph as it is: the kept one, else a new one.
    fn base_for(
        &mut self,
        graph: &GraphState,
        stamp: &memory::SceneBaseStamp,
        selected: Option<usize>,
        theme: &Arc<crate::theme::Theme>,
        budget: &Budget,
    ) -> (u64, Rc<SceneBase>) {
        let level = if graph.map_level.is_some() {
            graph.level()
        } else {
            Level::Region
        };
        if let Some(entry) = &self.base
            && entry.key.matches(stamp, level, selected, theme, budget)
        {
            return (entry.generation, entry.shared.clone());
        }
        self.base_builds += 1;
        let shared = Rc::new(SceneBase::new(graph, theme));
        self.base = Some(BaseEntry {
            key: BaseKey {
                stamp: stamp.clone(),
                level,
                selected,
                theme: theme.clone(),
                budget: *budget,
            },
            generation: self.base_builds,
            shared: shared.clone(),
        });
        (self.base_builds, shared)
    }
}

/// What a scene needs that depends on neither the camera nor the pointer, made once per base:
/// the land colours the nodes ask for and the Map level's region colours (each a string-keyed
/// lookup, asked for again by every node, link and dot of every frame before).
///
/// What is left to each frame, because it is in screen pixels or follows the zoom or the hover
/// (and cannot move here without changing the picture): the projection through the camera and
/// the lens, the culling and the point-mode clusters, the choice and order of the links (lit
/// ones first), the link widths, the curve limit, the label thresholds and their placement, the
/// land rings, and the paths tessellated from them (a land keeps its paths only when its rings
/// did not move; see [`Prior`]).
struct SceneBase {
    /// The colour of each of the vault's lands (`GraphState::lands`).
    lands: Vec<Color>,
    /// The Map level's region colours by region id (empty at the Region level).
    regions: Vec<Color>,
}

impl SceneBase {
    fn new(graph: &GraphState, theme: &crate::theme::Theme) -> Self {
        let colors = theme.colors.land_colors(graph.lands.keys());
        Self {
            lands: graph.lands.keys().map(|key| colors.get(key)).collect(),
            regions: map_level_of(graph)
                .map(|level| region_colors(level, theme))
                .unwrap_or_default(),
        }
    }

    /// The region colours of `level`: the base's, or made now should the base be for another
    /// Map level (it never is, as the base's key holds both levels).
    fn region_colors(&self, level: &MapLevel, theme: &crate::theme::Theme) -> Cow<'_, [Color]> {
        if self.regions.len() == level.map.regions.len() {
            Cow::Borrowed(&self.regions)
        } else {
            Cow::Owned(region_colors(level, theme))
        }
    }
}

/// The Map level a Map scene of `graph` is drawn from, if there is one.
fn map_level_of(graph: &GraphState) -> Option<&MapLevel> {
    match graph.sub_level() {
        Some(level) if graph.is_subregion_map() => Some(level),
        _ => graph.map_level.as_deref(),
    }
}

fn region_colors(level: &MapLevel, theme: &crate::theme::Theme) -> Vec<Color> {
    let keys = || level.map.regions.iter().map(|region| region.name.as_str());
    let colors = theme.colors.land_colors(keys());
    keys().map(|key| colors.get(key)).collect()
}

/// Coastline alpha when calm and when hovered, plus the faint hover tint.
const LAND_COAST_ALPHA: f32 = 0.85;
/// The other lands' coastline alpha while one is hovered, kept readable.
const LAND_DIM_COAST_ALPHA: f32 = 0.5;
const LAND_HOVER_COAST_ALPHA: f32 = 0.95;
const LAND_HOVER_TINT: f32 = 0.10;
/// The other lands' coast and dot alpha while one is hovered.
const LAND_DIM: f32 = 0.4;
/// Coast strength of a sparse room's lands with no note.
const LAND_EMPTY_COAST: f32 = 0.6;
/// Largest name, in pixels, of a sparse room's smallest lands.
const SPARSE_LAND_NAME: f32 = 16.0;
/// How much border and region names grow when zoomed out past the Map level, at most.
const MAP_ZOOM_BOOST: f32 = 2.0;

/// Scale for border and names: 1 at the Map level's zoom, up to `MAP_ZOOM_BOOST` far out.
fn map_zoom_boost(zoom: f32) -> f32 {
    (MAP_ZOOM / zoom.max(f32::EPSILON)).clamp(1.0, MAP_ZOOM_BOOST)
}
/// Region name size per pixel of the square root of its area on screen, and its limits as
/// multiples of the small text size.
const REGION_LABEL_SCALE: f32 = 0.075;
const REGION_LABEL_SIZES: (f32, f32) = (1.0, 2.6);

pub(super) fn push_edge(batches: &mut Vec<EdgeBatch>, color: Color, edge: EdgeShape) {
    match batches.iter_mut().find(|batch| batch.color == color) {
        Some(batch) => batch.edges.push(edge),
        None => batches.push(EdgeBatch {
            color,
            edges: vec![edge],
        }),
    }
}

pub(super) fn note_stem(note: &MemoryNote) -> &str {
    Path::new(&note.path)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(&note.path)
}

/// Lays out one frame: culls what is off screen, picks the level of detail, and colours
/// everything for the hover and selection. Pure, so its cost can be measured in tests.
///
/// Its cost follows what is on screen, not the whole graph: big graphs find the visible nodes
/// through the position grid and their links through each node's own list, and a crowded
/// view turns into binned points with a bounded number of links and labels.
#[cfg(test)]
pub(super) fn build_scene(
    graph: &GraphState,
    selected: Option<usize>,
    theme: &crate::theme::Theme,
    budget: &Budget,
) -> Scene {
    build_scene_on(
        &SceneBase::new(graph, theme),
        graph,
        selected,
        theme,
        budget,
    )
}

/// [`build_scene`] on a base made for the same graph, selection, theme and budget.
fn build_scene_on(
    shared: &SceneBase,
    graph: &GraphState,
    selected: Option<usize>,
    theme: &crate::theme::Theme,
    budget: &Budget,
) -> Scene {
    let c = &theme.colors;
    let s = &theme.sizes;
    let positions = graph.positions();
    let n = graph.len();
    if positions.len() != n || n == 0 {
        return Scene::default();
    }
    if graph.is_subregion_map()
        && let Some(level) = graph.sub_level()
    {
        let view = MapView {
            camera: graph.camera,
            lens: graph.lens,
            positions: if level.built_for.0 == graph.build_id() {
                positions
            } else {
                &[]
            },
            edges: &graph.edges,
        };
        let colors = shared.region_colors(level, theme);
        return map_scene(level, &colors, &view, graph.hover_region, theme, budget);
    }
    if graph.level() == Level::Map
        && let Some(level) = &graph.map_level
    {
        let view = MapView {
            camera: graph.camera,
            lens: graph.lens,
            // A Map level left from the previous layout (until the view builds the new one)
            // numbers its notes differently: it keeps its own spawn points.
            positions: if level.built_for.0 == graph.build_id() {
                positions
            } else {
                &[]
            },
            edges: &graph.edges,
        };
        let colors = shared.region_colors(level, theme);
        return map_scene(level, &colors, &view, graph.hover_region, theme, budget);
    }
    let camera = graph.camera;
    let zoom = camera.zoom;
    let size = camera.viewport;
    let lens = graph.lens;
    // The held node sits under the pointer now, not one physics tick later.
    let held = match graph.drag {
        Drag::Node {
            node, grab, last, ..
        } if node < n => {
            // The grab is in world units: add it before the lens, not after.
            let pointer = lens.inverse(size, last);
            Some((
                node,
                lens.forward(
                    size,
                    [pointer[0] + grab[0] * zoom, pointer[1] + grab[1] * zoom],
                ),
            ))
        }
        _ => None,
    };
    let at = |index: usize| -> Vec2 {
        match held {
            Some((node, point)) if node == index => point,
            _ => graph.to_screen(positions[index]),
        }
    };
    // Importance rank, 0 first; `heft` flips it so that bigger sorts first.
    let heft = |index: usize| u32::MAX - graph.importance.rank_of(index);
    let radius = |index: usize| graph.radius(index);
    let inside = |p: Vec2, margin: f32| {
        p[0] >= -margin && p[1] >= -margin && p[0] <= size[0] + margin && p[1] <= size[1] + margin
    };

    // A crowded view of a big graph draws clusters (point mode): the grid says how crowded
    // without looking at the nodes.
    let reach = graph.max_radius() + 2.0;
    // The lens keeps the corners and pulls the middle out, so the world's box is that of the
    // corners seen back through it.
    let corners = [
        [-reach, -reach],
        [size[0] + reach, -reach],
        [-reach, size[1] + reach],
        [size[0] + reach, size[1] + reach],
    ]
    .map(|corner| graph.to_world(corner));
    let lo = [
        corners.iter().fold(f32::MAX, |m, c| m.min(c[0])),
        corners.iter().fold(f32::MAX, |m, c| m.min(c[1])),
    ];
    let hi = [
        corners.iter().fold(f32::MIN, |m, c| m.max(c[0])),
        corners.iter().fold(f32::MIN, |m, c| m.max(c[1])),
    ];
    let indexed = graph.space.indexed();
    let points = graph
        .space
        .count_near(lo, hi)
        .is_some_and(|count| count > budget.point_limit.min(budget.max_nodes));
    let hover = graph.hover;

    // The nodes drawn one by one: every one on screen (in index order for small graphs, in
    // grid order for big ones, with a mask to ask about any node), or in point mode only the
    // hovered neighbourhood and the selected note.
    let mut visible: Vec<usize> = Vec::new();
    let mut mask = vec![false; if indexed && !points { n } else { 0 }];
    {
        let mut consider = |index: usize| {
            if index >= n || !graph.is_visible(index) || !inside(at(index), radius(index) + 2.0) {
                return;
            }
            if let Some(seen) = mask.get_mut(index) {
                if *seen {
                    return;
                }
                *seen = true;
            } else if points && visible.contains(&index) {
                return;
            }
            visible.push(index);
        };
        if points {
            if let Some(hover) = hover {
                consider(hover);
                for &next in graph
                    .neighbours
                    .get(hover)
                    .map(Vec::as_slice)
                    .unwrap_or(&[])
                {
                    consider(next);
                }
            }
            selected.into_iter().for_each(&mut consider);
        } else if graph.space.near(lo, hi, &mut consider).is_none() {
            (0..n).for_each(consider);
        } else if let Some((node, _)) = held {
            consider(node);
        }
    }
    let shown = |index: usize| mask.get(index).copied().unwrap_or(false);
    let visible_count = visible.len();
    // Curves only once zoomed in; `curved_edge_limit` then says how many edges (in drawing
    // order: lit first, then by importance) are curved.
    let curve_ok = !points && zoom >= 0.2;
    // Every link and node asks for its land's colour: they are worked out once per base (see
    // `SceneBase`).
    let color = |index: usize| {
        let info = &graph.info[index];
        (shared.lands.get(info.land).copied()).unwrap_or_else(|| c.folder_color(&info.folder))
    };
    let base = theme.backdrop(c.base);

    // Folder halos and names, from where each folder's notes are (kept per physics frame).
    // In steps, so the shaped folder names are reused while zooming.
    let folder_alpha = (((2.2 - zoom) / 1.4).clamp(0.0, 1.0) * 16.0).round() / 16.0 * 0.9;
    let mut halos = Vec::new();
    let mut folders = Vec::new();
    for (group, &(world, rms, count)) in graph.space.groups.iter().enumerate() {
        if count == 0 {
            continue;
        }
        let flat = camera.to_screen(world);
        let center = lens.forward(size, flat);
        let magnify = lens.scale(size, flat);
        let rms = rms * zoom * magnify;
        let reach = rms * 1.25 + 24.0 * zoom.min(1.5) * magnify;
        if !inside(center, reach) {
            continue;
        }
        halos.push(Halo {
            at: center,
            radius: reach,
            color: c.raised.alpha(0.55),
        });
        if folder_alpha > 0.01 {
            folders.push(LabelDraw {
                text: graph.lands.group_name(group),
                at: [center[0], center[1] - rms - s.text_title * 2.0],
                color: c.muted.fade(folder_alpha),
                size: s.text_title,
                bold: true,
                backing: None,
            });
        }
    }

    // The links worth a look: every one in a small graph, else those touching a visible
    // node, each once; in point mode only the hovered node's (the rest go cluster to cluster).
    let mut candidates: Vec<usize> = Vec::new();
    if points {
        if let Some(hover) = hover {
            let own = graph.incident.get(hover).map(Vec::as_slice).unwrap_or(&[]);
            candidates.extend(own.iter().map(|&edge| edge as usize));
        }
    } else if indexed {
        for &node in &visible {
            for &edge in graph.incident.get(node).map(Vec::as_slice).unwrap_or(&[]) {
                let (from, to) = graph.edges[edge as usize];
                let other = if from == node { to } else { from };
                if from == node || !shown(other) {
                    candidates.push(edge as usize);
                }
            }
        }
    } else {
        candidates.extend(0..graph.edges.len());
    }

    // Point mode: the cluster level whose cells are about `Budget::point_cells` to the screen, and the
    // clusters on screen (in cluster order, so a binary search finds them).
    let mut clusters = None;
    let mut shown_clusters: Vec<usize> = Vec::new();
    if points {
        let cell = (size[0] * size[1] / budget.point_cells).sqrt().max(3.0);
        let level = (cell / zoom).log2().ceil() as i32;
        let level_clusters = graph.clusters(level);
        level_clusters.near(lo, hi, |cluster| shown_clusters.push(cluster));
        clusters = Some((level_clusters, 2f32.powi(level) * zoom));
    }

    // Links, dimmed under a hover except the hovered node's own, which are drawn last.
    let (mut dim, mut normal, mut lit) = (Vec::new(), Vec::new(), Vec::new());
    let on_screen = |a: Vec2, b: Vec2| {
        let length = ((b[0] - a[0]).powi(2) + (b[1] - a[1]).powi(2)).sqrt();
        let margin = length * 0.15 + 4.0;
        !(a[0].max(b[0]) < -margin
            || a[1].max(b[1]) < -margin
            || a[0].min(b[0]) > size[0] + margin
            || a[1].min(b[1]) > size[1] + margin)
    };
    let mut add_link =
        |from: usize, a: Vec2, b: Vec2, touches: bool, ghostly: bool, curved: bool| {
            // A link is as thick as the lens makes things where it is: `a` and `b` are already
            // through the lens, so look at where its middle was before.
            let middle = lens.inverse(size, [(a[0] + b[0]) * 0.5, (a[1] + b[1]) * 0.5]);
            let width = (1.1 * zoom * lens.scale(size, middle)).clamp(0.6, 3.2);
            let shape = EdgeShape {
                from: a,
                to: b,
                start_width: if curved { width * 1.7 } else { width },
                end_width: if curved { width * 0.45 } else { width },
                bow: if curved { 0.12 } else { 0.0 },
            };
            if touches {
                push_edge(
                    &mut lit,
                    color(from).alpha(theme.graph.link_lit_alpha),
                    shape,
                );
            } else if hover.is_some() {
                push_edge(
                    &mut dim,
                    c.line_soft.alpha(theme.graph.link_dim_alpha),
                    shape,
                );
            } else if ghostly {
                push_edge(
                    &mut normal,
                    color(from).alpha(theme.graph.link_rest_alpha * GHOST_ALPHA),
                    shape,
                );
            } else {
                push_edge(
                    &mut normal,
                    color(from).alpha(theme.graph.link_rest_alpha),
                    shape,
                );
            }
        };
    // The region's links, at most `budget.edge_limit`: those touching the hovered or the
    // selected note first, then the most important endpoints; the faintest are dropped.
    // `pending` holds (lit, importance, edge, from, to) for the ones on screen.
    let mut pending: Vec<(bool, f32, usize, usize, usize)> = Vec::new();
    for edge in candidates {
        let (from, to) = graph.edges[edge];
        if !graph.is_visible(from) || !graph.is_visible(to) {
            continue;
        }
        if !on_screen(at(from), at(to)) {
            continue;
        }
        let lit = [hover, selected]
            .into_iter()
            .flatten()
            .any(|node| node == from || node == to);
        let weight = graph.importance.score_of(from) + graph.importance.score_of(to);
        pending.push((lit, weight, edge, from, to));
    }
    // Lit first, then heavier, then the lower edge index (stable across frames).
    let order = |a: &(bool, f32, usize, usize, usize), b: &(bool, f32, usize, usize, usize)| {
        b.0.cmp(&a.0).then(b.1.total_cmp(&a.1)).then(a.2.cmp(&b.2))
    };
    let limit = budget.edge_limit;
    if limit == 0 {
        pending.clear();
    } else if pending.len() > limit {
        pending.select_nth_unstable_by(limit - 1, order);
        pending.truncate(limit);
    }
    pending.sort_unstable_by(order);
    let mut curved_drawn = 0;
    for (_, _, _, from, to) in pending {
        let (a, b) = (at(from), at(to));
        let length = ((b[0] - a[0]).powi(2) + (b[1] - a[1]).powi(2)).sqrt();
        let curved = curve_ok && curved_drawn < budget.curved_edge_limit;
        if !curved && length < 1.5 {
            continue;
        }
        curved_drawn += usize::from(curved);
        let touches = hover.is_some_and(|hover| hover == from || hover == to);
        let ghostly = graph.is_ghost(from) || graph.is_ghost(to);
        add_link(from, a, b, touches, ghostly, curved);
    }
    if let Some((clusters, _)) = &clusters {
        let mut drawn = 0;
        'links: for &cluster in &shown_clusters {
            for &(other, node) in clusters.links(cluster) {
                let other = other as usize;
                if cluster < other || shown_clusters.binary_search(&other).is_err() {
                    if drawn >= budget.point_edges {
                        break 'links;
                    }
                    drawn += 1;
                    let a = graph.to_screen(clusters.points[cluster].at);
                    let b = graph.to_screen(clusters.points[other].at);
                    if on_screen(a, b) && ((b[0] - a[0]).hypot(b[1] - a[1])) >= 1.5 {
                        add_link(node as usize, a, b, false, false, false);
                    }
                }
            }
        }
    }
    let mut edges = dim;
    edges.append(&mut normal);
    edges.append(&mut lit);

    // One node drawn in full: ring, glow and shadow as the view allows.
    let shadows = !points && budget.shadows && visible_count <= budget.shadow_limit;
    let full_node = |index: usize| -> NodeDraw {
        let info = &graph.info[index];
        let dimmed = hover.is_some() && !graph.lit(index);
        let hovered = hover == Some(index);
        let ghost = graph.is_ghost(index);
        let mut fill = color(index);
        if info.faded {
            fill = fill.fade(theme.opacity.missing);
        }
        if dimmed {
            fill = fill.fade(0.22);
        }
        if ghost {
            // A note of another region, linked from this one: held off the coast, quiet.
            fill = fill.fade(GHOST_ALPHA);
            let r = radius(index);
            return NodeDraw {
                at: at(index),
                radius: r,
                fill,
                ring: base,
                ring_width: (r * 0.16).clamp(0.6, 1.4),
                glow: None,
                shadow: None,
            };
        }
        let chosen = selected == Some(index);
        let r = radius(index) * if hovered { 1.25 } else { 1.0 };
        let recent = graph.recent.get(index).copied().unwrap_or(false);
        NodeDraw {
            at: at(index),
            radius: r,
            fill: if info.thick { fill.fade(0.45) } else { fill },
            ring: if chosen {
                c.accent
            } else if info.thick {
                fill
            } else if info.rebuild {
                c.muted
            } else {
                base
            },
            ring_width: if chosen || info.thick {
                (r * 0.28).clamp(1.2, 3.0)
            } else if info.rebuild {
                (r * 0.20).clamp(1.0, 1.8)
            } else {
                (r * 0.16).clamp(0.6, 1.4)
            },
            glow: if hovered {
                Some(color(index).alpha(0.75))
            } else if recent && !dimmed && shadows {
                Some(color(index).alpha(0.45))
            } else {
                None
            },
            shadow: (shadows && !dimmed && r > 2.5).then_some(c.shadow),
        }
    };

    // Nodes back to front: dimmed first, then by importance, so the important and the lit ones
    // sit on top. The index breaks ties, so big graphs (visible in grid order) draw the same
    // every frame.
    // Ghosts go first, under the region's own notes.
    let key = |index: usize| {
        (
            !graph.is_ghost(index),
            graph.lit(index),
            hover == Some(index),
            heft(index),
            index,
        )
    };
    let mut nodes = Vec::new();
    if let Some((clusters, cell)) = &clusters {
        let mut order = shown_clusters.clone();
        order.sort_by_key(|&cluster| (heft(clusters.points[cluster].best), cluster));
        nodes.reserve(order.len() + visible.len());
        for cluster in order {
            let point = clusters.points[cluster];
            let mut fill = color(point.best);
            if graph.info[point.best].faded {
                fill = fill.fade(theme.opacity.missing);
            }
            if hover.is_some() {
                fill = fill.fade(0.22);
            }
            nodes.push(NodeDraw {
                at: graph.to_screen(point.at),
                radius: radius(point.best).min(cell * 0.6).max(1.6),
                fill,
                ring: base,
                ring_width: 0.0,
                glow: None,
                shadow: None,
            });
        }
    }
    // In point mode `visible` is only the hovered neighbourhood and the selected note, which
    // keep their full look on top.
    let mut order = visible.clone();
    order.sort_by_key(|&index| key(index));
    nodes.reserve(order.len());
    nodes.extend(order.into_iter().map(full_node));

    // Labels: at most `budget.label_limit`, by priority (hovered, its neighbours, the selected note,
    // then links), fading in with zoom (hubs first) and out at the end of the budget.
    let label_size = (s.text_small * zoom.powf(0.2).clamp(0.9, 1.25) / LABEL_SIZE_STEP).round()
        * LABEL_SIZE_STEP;
    let first_label_zoom = LABEL_ZOOM - 0.1 - LABEL_FADE;
    let all_labels = zoom > first_label_zoom;
    // In point mode the best linked note of each cluster on screen may get a label too.
    let mut pool = visible;
    if let Some((clusters, _)) = &clusters
        && all_labels
    {
        pool.extend(
            shown_clusters
                .iter()
                .map(|&cluster| clusters.points[cluster].best),
        );
        pool.sort_unstable();
        pool.dedup();
        pool.retain(|&index| inside(at(index), radius(index) + 2.0));
    }
    // (class, links, tie break, node); higher sorts first.
    let mut picks: Vec<(u8, u32, usize, usize)> = pool
        .iter()
        .copied()
        .filter_map(|index| {
            let hovered = hover == Some(index);
            let lit = hovered || graph.lit(index);
            let chosen = selected == Some(index);
            // A ghost is named only when the hovered note links to it.
            if !(lit || chosen || all_labels) || (graph.is_ghost(index) && !lit) {
                return None;
            }
            let class = 4 * u8::from(hovered) + 2 * u8::from(lit) + u8::from(chosen);
            Some((class, heft(index), usize::MAX - index, index))
        })
        .collect();
    let candidates = picks.len();
    if budget.label_limit == 0 {
        picks.clear();
    } else if picks.len() > budget.label_limit {
        picks.select_nth_unstable_by(budget.label_limit - 1, |a, b| b.cmp(a));
        picks.truncate(budget.label_limit);
    }
    picks.sort_unstable_by(|a, b| b.cmp(a));
    let focused = picks.partition_point(|pick| pick.0 > 0);
    let plain = (picks.len() - focused).max(1) as f32;
    let note_label = |rank: usize| {
        let (class, _, _, index) = picks[rank];
        let lit_here = class >= 2;
        let mut alpha = 1.0;
        if class == 0 {
            let q = (rank - focused) as f32 / plain;
            let start = LABEL_ZOOM - 0.1 - LABEL_FADE * (1.0 - q);
            alpha *= ((zoom - start) / 0.1).clamp(0.0, 1.0);
            if candidates > budget.label_limit {
                alpha *= ((budget.label_limit - rank) as f32 / 40.0).clamp(0.0, 1.0);
            }
            // A few steps of fade, so shaped lines are reused while it changes.
            alpha = (alpha * 8.0).round() / 8.0;
            if alpha <= 0.0 {
                return None;
            }
        }
        let info = &graph.info[index];
        let hovered = hover == Some(index);
        let quiet = hover.is_some() && !lit_here;
        let p = at(index);
        let text: SharedString = if hovered {
            let hidden = hidden_neighbors(index, &graph.neighbours, &graph.visible_mask);
            if hidden > 0 {
                format!("{} (+{hidden} hidden)", info.title).into()
            } else {
                info.title.clone()
            }
        } else {
            info.stem.clone()
        };
        Some(LabelDraw {
            text,
            at: [
                p[0],
                p[1] + radius(index) * if hovered { 1.25 } else { 1.0 } + 3.0,
            ],
            color: if quiet {
                c.faint.fade(0.4 * alpha)
            } else {
                c.text.fade(alpha)
            },
            size: label_size,
            bold: hovered,
            backing: (!quiet).then_some(base.alpha(0.72 * alpha)),
        })
    };
    let mut placed = Vec::with_capacity(picks.len() + folders.len());
    let mut labels = Vec::with_capacity(picks.len());
    // Focused notes get first choice of space, then folder names, then ordinary note names.
    labels.extend(
        (0..focused)
            .filter_map(note_label)
            .filter(|label| place_label(&mut placed, label)),
    );
    folders.retain(|label| place_label(&mut placed, label));
    labels.extend(
        (focused..picks.len())
            .filter_map(note_label)
            .filter(|label| place_label(&mut placed, label)),
    );
    labels.reverse();

    Scene {
        halos,
        folders,
        edges,
        nodes,
        labels,
        ..Scene::default()
    }
}

/// How the Map level is seen: the graph's camera and lens, and where the notes are. The map and
/// the nodes share their world units, so the camera maps both.
#[derive(Clone, Copy, Debug)]
pub(super) struct MapView<'a> {
    pub(super) camera: Camera,
    pub(super) lens: Lens,
    /// The nodes' positions; a dot is drawn on its node, so it does not jump when the zoom
    /// crosses into the Region level. Empty (or stale) falls back to the map's spawn point.
    pub(super) positions: &'a [Vec2],
    /// Graph edges `(from, to)` by node index; drawn under the dots on the full map.
    pub(super) edges: &'a [(usize, usize)],
}

/// The estimated `[left, top, right, bottom]` of the text and its backing. Allow a full em
/// per character so wide letters and fallback glyphs have room.
fn label_box(label: &LabelDraw) -> [f32; 4] {
    let pad = label
        .backing
        .map_or(0.0, |_| label.size * LABEL_BACKING_PAD);
    let width = label.text.chars().count() as f32 * label.size * LABEL_CHAR_WIDTH;
    let half_width = width * 0.5 + pad;
    [
        label.at[0] - half_width,
        label.at[1],
        label.at[0] + half_width,
        label.at[1] + label.size * LABEL_LINE_HEIGHT,
    ]
}

fn place_label(placed: &mut Vec<[f32; 4]>, label: &LabelDraw) -> bool {
    let b = label_box(label);
    let clear = placed.iter().all(|p| {
        b[2] + LABEL_GAP <= p[0]
            || p[2] + LABEL_GAP <= b[0]
            || b[3] + LABEL_GAP <= p[1]
            || p[3] + LABEL_GAP <= b[1]
    });
    if clear {
        placed.push(b);
    }
    clear
}

#[derive(Clone, Copy)]
struct MapDot {
    node: usize,
    region: u8,
    at: Vec2,
    in_view: bool,
}

type MapLink = [MapDot; 2];

fn map_edges(
    links: impl Iterator<Item = MapLink>,
    zoom: f32,
    hover: Option<u8>,
    limit: usize,
    bundle_links: usize,
    theme: &crate::theme::Theme,
    region_color: impl Fn(u8) -> Color,
) -> (Vec<EdgeBatch>, Vec<CableDraw>) {
    let mut edges = Vec::new();
    let mut cables = Vec::new();
    if limit == 0 {
        return (edges, cables);
    }
    let single_alpha = ((zoom - EDGE_BUNDLE_ZOOM) / (MAP_ZOOM - EDGE_BUNDLE_ZOOM)).clamp(0.0, 1.0);
    let bundle_alpha = 1.0 - single_alpha;
    let muted = theme.colors.muted;
    let &crate::theme::GraphTheme {
        link_rest_alpha,
        link_dim_alpha,
        link_lit_alpha,
        ..
    } = &theme.graph;
    // The Map level keeps its own look (cables and region links); the three theme alphas move it
    // in proportion to their change from the old note-level defaults (0.32, 0.08 and 0.9).
    let rest_scale = link_rest_alpha / 0.32;
    let dim_scale = link_dim_alpha / 0.08;
    let lit_scale = link_lit_alpha / 0.9;
    let mut singles = Vec::new();
    let mut single_count = 0;
    let mut pairs: BTreeMap<(u8, u8), Vec<MapLink>> = BTreeMap::new();
    for [a, b] in links {
        if bundle_alpha > 0.0 && a.region != b.region {
            let [start, end] = if a.region < b.region { [a, b] } else { [b, a] };
            pairs
                .entry((start.region, end.region))
                .or_default()
                .push([start, end]);
        }
        if single_alpha > 0.0 {
            single_count += 1;
            if a.in_view && b.in_view && singles.len() < limit {
                singles.push([a, b]);
            }
            if bundle_alpha == 0.0 && singles.len() == limit {
                break;
            }
        }
    }

    let mut groups = Vec::new();
    for (&pair, links) in &mut pairs {
        links.sort_unstable_by_key(|link| link.map(|end| end.node));
        groups.extend(links.chunks(bundle_links.max(1)).map(|group| (pair, group)));
    }
    // Keep the largest trunks first. The stable sort breaks ties by region pair, then by
    // the notes in each chunk. Panning and simulation affect neither key.
    groups.sort_by_key(|(_, group)| Reverse(group.len()));
    groups.truncate(limit);

    // Reserve singles during the cross-fade using the full link count so their appearing
    // at the viewport edge cannot evict a fan.
    let single_budget = single_count.min(limit - groups.len());
    let mut fan_budget = limit - groups.len() - single_budget;
    for [a, b] in singles.into_iter().take(single_budget) {
        let (ra, rb) = (a.region, b.region);
        let touches_hover = hover.is_some_and(|h| h == ra || h == rb);
        let (color, alpha) = match (ra == rb, touches_hover, hover.is_some()) {
            (true, true, _) => (region_color(ra), 0.42 * lit_scale),
            (true, false, true) => (region_color(ra), 0.06 * dim_scale),
            (true, false, false) => (region_color(ra), 0.22 * rest_scale),
            (false, true, _) => (muted, 0.28 * lit_scale),
            (false, false, true) => (muted, 0.03 * dim_scale),
            (false, false, false) => (muted, 0.11 * rest_scale),
        };
        push_edge(
            &mut edges,
            color.alpha(alpha * single_alpha),
            EdgeShape {
                from: a.at,
                to: b.at,
                start_width: 0.75,
                end_width: 0.75,
                bow: 0.0,
            },
        );
    }
    for ((ra, rb), group) in groups {
        let mut color = blend_region_colors(hsla(region_color(ra)), hsla(region_color(rb)));
        let alpha = match hover {
            Some(h) if h == ra || h == rb => 0.88 * lit_scale,
            Some(_) => 0.35 * dim_scale,
            None => 0.66 * rest_scale,
        };
        color.a = alpha.min(1.0) * bundle_alpha;
        let mut from = [0.0; 2];
        let mut to = [0.0; 2];
        for [a, b] in group {
            for axis in 0..2 {
                from[axis] += a.at[axis];
                to[axis] += b.at[axis];
            }
        }
        let count = group.len() as f32;
        from = from.map(|sum| sum / count);
        to = to.map(|sum| sum / count);
        let tie = [(from[0] + to[0]) * 0.5, (from[1] + to[1]) * 0.5];
        let mut fan = Vec::new();
        let strands = 2 * group.len();
        if strands <= fan_budget {
            fan_budget -= strands;
            fan.reserve(strands);
            for [a, b] in group {
                for (from, to) in [(a.at, from), (to, b.at)] {
                    fan.push(EdgeShape {
                        from,
                        to,
                        start_width: 0.55,
                        end_width: 0.55,
                        bow: 0.0,
                    });
                }
            }
        }
        cables.push(CableDraw {
            from,
            to,
            tie,
            links: group.len(),
            color,
            fan,
        });
    }
    (edges, cables)
}

fn blend_region_colors(a: gpui::Hsla, b: gpui::Hsla) -> gpui::Hsla {
    // Follow the shorter hue arc and keep some saturation even for muted region colours.
    let hue_delta = (b.h - a.h + 0.5).rem_euclid(1.0) - 0.5;
    gpui::Hsla {
        h: (a.h + hue_delta * 0.5).rem_euclid(1.0),
        s: ((a.s + b.s) * 0.5).max(0.32),
        l: (a.l + b.l) * 0.5,
        a: 1.0,
    }
}

/// The Map level's frame: every land, filled with its folder colour, the hovered one outlined
/// and the others dimmed, those with no note shown (empty or filtered out) dimmed too; each
/// region's best `map_dots_per_region` dots; and region names placed greedily by importance, the
/// lands with no note last, so none overlaps another. The overview cables and individual map
/// links connect the prepared dots.
#[cfg(test)]
pub(super) fn build_map_scene(
    level: &MapLevel,
    view: &MapView,
    hover: Option<u8>,
    theme: &crate::theme::Theme,
    budget: &Budget,
) -> Scene {
    let colors = region_colors(level, theme);
    map_scene(level, &colors, view, hover, theme, budget)
}

/// [`build_map_scene`] with the regions' colours (by region id) already worked out.
fn map_scene(
    level: &MapLevel,
    region_colors: &[Color],
    view: &MapView,
    hover: Option<u8>,
    theme: &crate::theme::Theme,
    budget: &Budget,
) -> Scene {
    let c = &theme.colors;
    let s = &theme.sizes;
    let map = &level.map;
    let camera = view.camera;
    let size = camera.viewport;
    let flat = |p: Vec2| camera.to_screen(p);
    let screen = |p: Vec2| view.lens.forward(size, flat(p));
    let inside = |p: Vec2, margin: f32| {
        p[0] >= -margin && p[1] >= -margin && p[0] <= size[0] + margin && p[1] <= size[1] + margin
    };
    // The lens keeps the corners, so a box seen without it is on screen exactly when it is
    // with it.
    let box_shown = |(lo, hi): (Vec2, Vec2)| {
        let (a, b) = (flat(lo), flat(hi));
        a[0] <= size[0] && a[1] <= size[1] && b[0] >= 0.0 && b[1] >= 0.0
    };
    let base = theme.backdrop(c.base);
    let has_notes = |id: usize| level.regions.get(id).is_some_and(|r| r.notes > 0);

    // The regions by id, then the empty continents, which have no region id of their own.
    let every: Vec<_> = map.regions.iter().chain(&map.blank).collect();
    let mut lands = Vec::new();
    for (id, region) in every.iter().enumerate() {
        if !box_shown(region.bbox) {
            continue;
        }
        let color =
            (region_colors.get(id).copied()).unwrap_or_else(|| c.folder_color(&region.name));
        let hovered = hover == Some(id as u8);
        // A sparse room's smallest lands keep their full fill, so they read as places.
        let (fill_strength, coast_strength) = if has_notes(id) {
            (1.0, 1.0)
        } else if region.radius == SPARSE_RADIUS {
            (1.0, LAND_EMPTY_COAST)
        } else {
            (LAND_DIM, LAND_DIM)
        };
        let fill_alpha = if hovered {
            LAND_HOVER_TINT.max(theme.graph.land_fill_alpha)
        } else if hover.is_some() {
            theme.graph.land_fill_alpha * LAND_DIM
        } else {
            theme.graph.land_fill_alpha
        };
        let fill = Some(color.alpha(fill_alpha * fill_strength));
        let coast_alpha = if hovered {
            LAND_HOVER_COAST_ALPHA
        } else if hover.is_some() {
            LAND_DIM_COAST_ALPHA
        } else {
            LAND_COAST_ALPHA
        };
        let stroke = Some(color.alpha(coast_alpha * coast_strength));
        lands.push(LandDraw {
            region: id as u8,
            contours: region
                .contours
                .iter()
                .map(|ring| ring.iter().map(|&p| screen(p)).collect())
                .collect(),
            fill,
            stroke,
            width: theme.graph.land_border * map_zoom_boost(camera.zoom),
        });
    }

    // Dots: the prepared best of each region, best drawn last (on top).
    let zoom = camera.zoom;
    let per_region = budget.map_dots_per_region;
    let mut dots: Vec<(u32, NodeDraw)> = Vec::new();
    let max_node = if view.edges.is_empty() {
        0
    } else {
        level
            .regions
            .iter()
            .flat_map(|r| r.dots.iter().take(per_region).map(|d| d.node + 1))
            .max()
            .unwrap_or(0)
    };
    let mut dot_pos = vec![None; max_node];
    let bundle_links = zoom < MAP_ZOOM && !dot_pos.is_empty();
    for (id, notes) in level.regions.iter().enumerate() {
        let Some(region) = map.regions.get(id) else {
            continue;
        };
        let region_shown = box_shown(region.bbox);
        if notes.dots.is_empty() || (!region_shown && !bundle_links) {
            continue;
        }
        let color = region_colors[id];
        let dim = hover.is_some_and(|hovered| hovered as usize != id);
        for dot in notes.dots.iter().take(per_region) {
            let unlensed = flat(view.positions.get(dot.node).copied().unwrap_or(dot.at));
            let at = view.lens.forward(size, unlensed);
            let r = screen_radius(
                world_radius(dot.score),
                zoom * view.lens.scale(size, unlensed),
            );
            let in_view = region_shown && inside(at, r + 2.0);
            // Bundle the prepared dots even off screen. The content mask clips the finished
            // path, so a crossing survives when either end leaves.
            if let Some(slot) = dot_pos.get_mut(dot.node) {
                *slot = Some(MapDot {
                    node: dot.node,
                    region: id as u8,
                    at,
                    in_view,
                });
            }
            if !in_view {
                continue;
            }
            let mut fill = color;
            if dot.faded {
                fill = fill.fade(theme.opacity.missing);
            }
            if dim {
                fill = fill.fade(LAND_DIM);
            }
            dots.push((
                dot.rank,
                NodeDraw {
                    at,
                    radius: r,
                    fill,
                    ring: base,
                    ring_width: (r * 0.16).clamp(0.6, 1.4),
                    glow: None,
                    shadow: None,
                },
            ));
        }
    }
    let links = view
        .edges
        .iter()
        .filter_map(|&(from, to)| Some([(*dot_pos.get(from)?)?, (*dot_pos.get(to)?)?]));
    let (edges, cables) = map_edges(
        links,
        zoom,
        hover,
        budget.edge_limit.min(budget.point_edges),
        budget.bundle_links,
        theme,
        |id| region_colors[id as usize],
    );
    dots.sort_by_key(|(rank, _)| Reverse(*rank));
    // A crowded map (many regions at a high density) bins its dots per screen cell as the
    // Region level's point mode does: one plain point per cell, the cell's best note.
    if dots.len() > budget.point_limit.min(budget.max_nodes) {
        let cell = (size[0] * size[1] / budget.point_cells).sqrt().max(3.0);
        let mut best: std::collections::HashMap<(i32, i32), usize> =
            std::collections::HashMap::new();
        for (index, (rank, dot)) in dots.iter().enumerate() {
            let key = (
                (dot.at[0] / cell).floor() as i32,
                (dot.at[1] / cell).floor() as i32,
            );
            let slot = best.entry(key).or_insert(index);
            if dots[*slot].0 > *rank {
                *slot = index;
            }
        }
        let mut keep = vec![false; dots.len()];
        for index in best.into_values() {
            keep[index] = true;
        }
        dots = dots
            .into_iter()
            .zip(keep)
            .filter_map(|(dot, keep)| keep.then_some(dot))
            .map(|(rank, mut dot)| {
                dot.radius = dot.radius.min(cell * 0.6).max(1.6);
                dot.ring_width = 0.0;
                (rank, dot)
            })
            .collect();
    }
    let nodes = dots.into_iter().map(|(_, dot)| dot).collect();

    // Region names at their cores, the heaviest first; a name that would touch one already
    // placed is left out.
    let mut placed: Vec<[f32; 4]> = Vec::new();
    let mut region_labels = Vec::new();
    let order = (level.by_weight().into_iter().map(usize::from))
        .chain((0..every.len()).filter(|&id| !has_notes(id)));
    for id in order {
        let Some(region) = every.get(id) else {
            continue;
        };
        let at = screen(region.core);
        if !inside(at, 0.0) {
            continue;
        }
        let area = region.cells as f32 * (map.cell * zoom).powi(2);
        let base_size = (REGION_LABEL_SCALE * area.sqrt()).clamp(
            s.text_small * REGION_LABEL_SIZES.0,
            s.text_small * REGION_LABEL_SIZES.1,
        );
        // Steps of 4 px: each size adds to the GPU glyph atlas, which only grows.
        let scale = theme.graph.region_name_size * map_zoom_boost(zoom);
        let mut size = (base_size * scale / 4.0).round() * 4.0;
        // A bigger name would hide a smallest land's outline or push out its neighbour's name.
        if region.radius == SPARSE_RADIUS {
            size = size.min(SPARSE_LAND_NAME * theme.graph.region_name_size);
        }
        let label = LabelDraw {
            text: region.label.clone().into(),
            at: [at[0], at[1] - size * LABEL_LINE_HEIGHT * 0.5],
            color: if !has_notes(id) {
                c.text.fade(0.5)
            } else if hover.is_some_and(|hovered| hovered as usize != id) {
                c.text.fade(0.75)
            } else {
                c.text
            },
            size,
            bold: true,
            backing: Some(base.alpha(theme.graph.region_name_halo)),
        };
        if place_label(&mut placed, &label) {
            region_labels.push(label);
        }
    }

    Scene {
        lands,
        edges,
        cables,
        nodes,
        region_labels,
        ..Scene::default()
    }
}

/// A land's rings as one filled path (non-zero: holes run the other way).
fn land_path(land: &LandDraw, origin: Point<Pixels>) -> Option<gpui::Path> {
    let mut path = PathBuilder::fill().with_style(PathStyle::Fill(FillOptions {
        fill_rule: FillRule::NonZero,
    }));
    let at = |p: Vec2| origin + point(px(p[0]), px(p[1]));
    for ring in land.contours.iter().filter(|ring| ring.len() >= 3) {
        path.move_to(at(ring[0]));
        for &p in &ring[1..] {
            path.line_to(at(p));
        }
        path.close();
    }
    path.build().ok()
}

/// A land's outline as straight segments grouped into one path.
fn land_outline(land: &LandDraw, color: Color) -> EdgeBatch {
    let mut edges = Vec::new();
    for ring in &land.contours {
        for (i, &from) in ring.iter().enumerate() {
            edges.push(EdgeShape {
                from,
                to: ring[(i + 1) % ring.len()],
                start_width: land.width,
                end_width: land.width,
                bow: 0.0,
            });
        }
    }
    EdgeBatch { color, edges }
}

/// Adds one tapered, bowed link to a fill path. `origin` is the graph's window position.
fn add_edge(path: &mut PathBuilder, edge: &EdgeShape, origin: Point<Pixels>) {
    let at = |p: Vec2| origin + point(px(p[0]), px(p[1]));
    let d = [edge.to[0] - edge.from[0], edge.to[1] - edge.from[1]];
    let length = (d[0] * d[0] + d[1] * d[1]).sqrt();
    if length < 0.01 {
        return;
    }
    let normal = [-d[1] / length, d[0] / length];
    let (w0, w1) = (edge.start_width * 0.5, edge.end_width * 0.5);
    if edge.bow == 0.0 {
        path.move_to(at([
            edge.from[0] + normal[0] * w0,
            edge.from[1] + normal[1] * w0,
        ]));
        path.line_to(at([
            edge.to[0] + normal[0] * w1,
            edge.to[1] + normal[1] * w1,
        ]));
        path.line_to(at([
            edge.to[0] - normal[0] * w1,
            edge.to[1] - normal[1] * w1,
        ]));
        path.line_to(at([
            edge.from[0] - normal[0] * w0,
            edge.from[1] - normal[1] * w0,
        ]));
        path.close();
        return;
    }
    let bend = edge.bow * length;
    let ctrl = [
        (edge.from[0] + edge.to[0]) * 0.5 + normal[0] * bend,
        (edge.from[1] + edge.to[1]) * 0.5 + normal[1] * bend,
    ];
    let unit_normal = |a: Vec2, b: Vec2| {
        let t = [b[0] - a[0], b[1] - a[1]];
        let l = (t[0] * t[0] + t[1] * t[1]).sqrt().max(1e-4);
        [-t[1] / l, t[0] / l]
    };
    let n0 = unit_normal(edge.from, ctrl);
    let n1 = unit_normal(ctrl, edge.to);
    let wc = (w0 + w1) * 0.5;
    path.move_to(at([edge.from[0] + n0[0] * w0, edge.from[1] + n0[1] * w0]));
    path.curve_to(
        at([edge.to[0] + n1[0] * w1, edge.to[1] + n1[1] * w1]),
        at([ctrl[0] + normal[0] * wc, ctrl[1] + normal[1] * wc]),
    );
    path.line_to(at([edge.to[0] - n1[0] * w1, edge.to[1] - n1[1] * w1]));
    path.curve_to(
        at([edge.from[0] - n0[0] * w0, edge.from[1] - n0[1] * w0]),
        at([ctrl[0] - normal[0] * wc, ctrl[1] - normal[1] * wc]),
    );
    path.close();
}

/// The links of one batch as a single filled path (non-zero, so crossings stay solid).
pub(super) fn edge_path(batch: &EdgeBatch, origin: Point<Pixels>) -> Option<gpui::Path> {
    edge_shapes_path(&batch.edges, origin)
}

fn edge_shapes_path(edges: &[EdgeShape], origin: Point<Pixels>) -> Option<gpui::Path> {
    let mut path = PathBuilder::fill().with_style(PathStyle::Fill(FillOptions {
        fill_rule: FillRule::NonZero,
    }));
    for edge in edges {
        add_edge(&mut path, edge, origin);
    }
    path.build().ok()
}

fn cable_path(cable: &CableDraw, origin: Point<Pixels>) -> Option<gpui::Path> {
    let [dx, dy] = [cable.to[0] - cable.from[0], cable.to[1] - cable.from[1]];
    let length = dx.hypot(dy);
    if length < 0.01 {
        return None;
    }
    let half_width = cable.width() * 0.5;
    let normal = [-dy / length * half_width, dx / length * half_width];
    let at = |p: Vec2, side: f32| {
        origin + point(px(p[0] + normal[0] * side), px(p[1] + normal[1] * side))
    };
    // Mirror the two quadratic controls around the tie so both halves share a tangent.
    let first = [
        cable.from[0] + dx / 3.0 - dy * 0.14,
        cable.from[1] + dy / 3.0 + dx * 0.14,
    ];
    let second = [
        cable.to[0] - dx / 3.0 + dy * 0.14,
        cable.to[1] - dy / 3.0 - dx * 0.14,
    ];
    let mut path = PathBuilder::fill();
    path.move_to(at(cable.from, 1.0));
    path.curve_to(at(cable.tie, 1.0), at(first, 1.0));
    path.curve_to(at(cable.to, 1.0), at(second, 1.0));
    path.line_to(at(cable.to, -1.0));
    path.curve_to(at(cable.tie, -1.0), at(second, -1.0));
    path.curve_to(at(cable.from, -1.0), at(first, -1.0));
    path.close();
    path.build().ok()
}

pub(super) fn disc(origin: Point<Pixels>, center: Vec2, radius: f32) -> Bounds<Pixels> {
    Bounds {
        origin: origin + point(px(center[0] - radius), px(center[1] - radius)),
        size: size(px(radius * 2.0), px(radius * 2.0)),
    }
}

/// Paints a scene with GPUI's GPU primitives: shadows for halos, glows and depth, analytic
/// anti-aliased fill paths for the links, rounded quads for the nodes, shaped text for labels.
pub(super) fn paint_scene(
    scene: &Scene,
    bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut gpui::App,
) {
    let origin = bounds.origin;
    window.with_content_mask(Some(ContentMask { bounds }), |window| {
        // Links first, so a continent fill fades them and its border, the dots and the
        // names stay readable on top.
        let paths = scene.paths_at(origin);
        for (batch, path) in scene.edges.iter().zip(&paths.edges) {
            if let Some(path) = path {
                window.paint_path(path.clone(), hsla(batch.color));
            }
        }
        for (cable, path) in scene.cables.iter().zip(&paths.fans) {
            if let Some(path) = path {
                let mut color = cable.color;
                color.a *= 0.22;
                window.paint_path(path.clone(), color);
            }
        }
        for (cable, path) in scene.cables.iter().zip(&paths.cables) {
            if let Some(path) = path {
                window.paint_path(path.clone(), cable.color);
            }
        }
        for (land, path) in scene.lands.iter().zip(&paths.land_fills) {
            if let (Some(fill_color), Some(path)) = (land.fill, path) {
                window.paint_path(path.clone(), hsla(fill_color));
            }
        }
        for (land, path) in scene.lands.iter().zip(&paths.land_outlines) {
            if let (Some(stroke), Some(path)) = (land.stroke, path) {
                window.paint_path(path.clone(), hsla(stroke));
            }
        }
        for halo in &scene.halos {
            let area = disc(origin, halo.at, halo.radius);
            window.paint_drop_shadows(
                area,
                Corners::all(px(halo.radius)),
                &[BoxShadow::new(px(0.0), px(0.0), hsla(halo.color))
                    .blur_radius(px(halo.radius * 0.6))],
            );
        }
        for label in &scene.folders {
            paint_label(label, origin, window, cx);
        }
        for node in &scene.nodes {
            let area = disc(origin, node.at, node.radius);
            let round = Corners::all(px(node.radius));
            if let Some(shadow) = node.shadow {
                window.paint_drop_shadows(
                    area,
                    round,
                    &[
                        BoxShadow::new(px(0.0), px(node.radius * 0.3 + 0.5), hsla(shadow))
                            .blur_radius(px(node.radius * 0.7 + 1.0)),
                    ],
                );
            }
            if let Some(glow) = node.glow {
                window.paint_drop_shadows(
                    area,
                    round,
                    &[BoxShadow::new(px(0.0), px(0.0), hsla(glow))
                        .blur_radius(px(node.radius * 1.4 + 4.0))
                        .spread_radius(px(node.radius * 0.25))],
                );
            }
            window.paint_quad(
                fill(area, hsla(node.fill))
                    .corner_radii(px(node.radius))
                    .border_widths(px(node.ring_width))
                    .border_color(hsla(node.ring)),
            );
        }
        for label in scene.labels.iter().chain(&scene.region_labels) {
            paint_label(label, origin, window, cx);
        }
    });
    LABEL_LINES.with_borrow_mut(LabelLines::end_frame);
}

/// With `ROOMIA_GRAPH_TIMING` set, prints the mean scene build and paint time (UI thread,
/// recording only; the GPU work is not in it) and the label cache's hits every 120 frames.
impl Scene {
    /// Nodes (or map dots) and labels (note or region names) this scene draws.
    pub(super) fn counts(&self) -> (u32, u32) {
        (
            self.nodes.len() as u32,
            (self.labels.len() + self.region_labels.len()) as u32,
        )
    }
}

pub(super) fn frame_timing(built: Duration, painted: Duration, scene: &Scene) {
    thread_local! {
        static ON: bool = std::env::var_os("ROOMIA_GRAPH_TIMING").is_some();
        static SUM: std::cell::Cell<(u32, Duration, Duration)> =
            const { std::cell::Cell::new((0, Duration::ZERO, Duration::ZERO)) };
    }
    if !ON.with(|on| *on) {
        return;
    }
    let (frames, build, paint) = SUM.get();
    let (frames, build, paint) = (frames + 1, build + built, paint + painted);
    if frames < 120 {
        SUM.set((frames, build, paint));
        return;
    }
    SUM.set((0, Duration::ZERO, Duration::ZERO));
    let (hits, misses, kept) = LABEL_LINES.with_borrow_mut(|lines| {
        let counts = (lines.hits, lines.misses, lines.lines.len());
        (lines.hits, lines.misses) = (0, 0);
        counts
    });
    eprintln!(
        "graph: build {:.2} ms, paint {:.2} ms per frame; {} nodes, {} labels; \
         label lines {hits} reused, {misses} shaped, {kept} kept",
        build.as_secs_f64() * 1000.0 / f64::from(frames),
        paint.as_secs_f64() * 1000.0 / f64::from(frames),
        scene.nodes.len(),
        scene.labels.len(),
    );
}

/// Moving frames summed into one `ROOMIA_GRAPH_PRESENT_TIMING` line.
const PRESENT_WINDOW: usize = 120;
/// A longer wait between two presents means the graph left the screen: not a frame interval.
const PRESENT_GAP: Duration = Duration::from_secs(1);

/// Frame times of the moving graph, in milliseconds.
#[derive(Default)]
struct PresentLog {
    /// When the previous moving frame's present returned; `None` after a still frame.
    last: Option<Instant>,
    /// Present return to the next present return.
    intervals: Vec<f64>,
    /// End of the graph's paint to present returned.
    submits: Vec<f64>,
    /// Scene build plus the graph's paint.
    cpu: Vec<f64>,
    gaps: u32,
}

impl PresentLog {
    /// One moving frame; returns the line to print when the window is full.
    fn presented(&mut self, painted_at: Instant, now: Instant, cpu: Duration) -> Option<String> {
        let ms = |time: Duration| time.as_secs_f64() * 1000.0;
        if let Some(last) = self.last.replace(now) {
            let interval = now.duration_since(last);
            if interval > PRESENT_GAP {
                self.gaps += 1;
            } else {
                self.intervals.push(ms(interval));
            }
        }
        self.submits.push(ms(now.duration_since(painted_at)));
        self.cpu.push(ms(cpu));
        (self.submits.len() >= PRESENT_WINDOW)
            .then(|| self.report())
            .flatten()
    }

    /// The graph stopped moving: returns what is left, and ends the chain of intervals.
    fn stopped(&mut self) -> Option<String> {
        self.last = None;
        let line = self.report();
        (self.intervals, self.submits, self.cpu, self.gaps) = Default::default();
        line
    }

    /// The window's line, emptying it; `None` with no interval in it.
    fn report(&mut self) -> Option<String> {
        if self.intervals.is_empty() {
            return None;
        }
        let spread = |values: &mut Vec<f64>| {
            values.sort_by(f64::total_cmp);
            let at = |q: f64| values[((values.len() - 1) as f64 * q).round() as usize];
            let text = format!("{:.2}/{:.2}/{:.2}", at(0.5), at(0.95), at(1.0));
            values.clear();
            text
        };
        let frames = self.submits.len();
        let gaps = std::mem::take(&mut self.gaps);
        Some(format!(
            "graph present: {frames} moving frames, ms median/p95/max: present-to-present {}, \
             paint end to present returned {}, graph build+paint {}; {gaps} gaps over 1 s \
             left out; GPU time not measured",
            spread(&mut self.intervals),
            spread(&mut self.submits),
            spread(&mut self.cpu),
        ))
    }
}

/// With `ROOMIA_GRAPH_PRESENT_TIMING` set, logs present-to-present intervals while the graph's
/// nodes move. GPUI owns the wgpu device and queue and gives no GPU timestamps. The nearest point
/// the app can see is a deferred call, which runs after the window's draw and `present` (surface
/// acquire, encode, submit, present) have returned; a GPU or compositor that falls behind shows
/// there as waiting. Call it from the graph's paint.
pub(super) fn present_timing(moving: bool, cpu: Duration, cx: &mut gpui::App) {
    thread_local! {
        static ON: bool = std::env::var_os("ROOMIA_GRAPH_PRESENT_TIMING").is_some();
        static LOG: RefCell<PresentLog> = RefCell::default();
    }
    if !ON.with(|on| *on) {
        return;
    }
    if !moving {
        if let Some(line) = LOG.with_borrow_mut(PresentLog::stopped) {
            eprintln!("{line}");
        }
        return;
    }
    let painted_at = Instant::now();
    cx.defer(move |_| {
        let now = Instant::now();
        if let Some(line) = LOG.with_borrow_mut(|log| log.presented(painted_at, now, cpu)) {
            eprintln!("{line}");
        }
    });
}

/// What a shaped label line depends on.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct LabelKey {
    text: SharedString,
    font: gpui::Font,
    size: u32,
    /// `0xRRGGBB` and the alpha's bits: a shaped line carries its colour.
    color: (u32, u32),
}

/// Shaped label lines kept across frames. GPUI's own line cache only keeps the last frame's
/// lines; this one keeps a label shaped while it stays on screen or comes back soon, so
/// panning and zooming (with sizes snapped to `LABEL_SIZE_STEP`) shape almost nothing.
#[derive(Default)]
struct LabelLines {
    frame: u64,
    lines: std::collections::HashMap<LabelKey, (gpui::ShapedLine, u64)>,
    hits: u64,
    misses: u64,
    /// Lines kept before old ones are dropped; 0 means [`LABEL_LINES_KEEP`].
    keep: usize,
}

/// Lines kept before old ones are dropped, until a label limit is set: four frames of the Max
/// label limit.
const LABEL_LINES_KEEP: usize = 4 * 600;
/// Frames of labels the cache keeps, as a multiple of the label limit.
const LABEL_CACHE_FRAMES: usize = 4;

/// Sizes the shaped-line cache for a label limit: four frames of labels.
pub(super) fn set_label_limit(limit: usize) {
    LABEL_LINES.with_borrow_mut(|lines| lines.keep = LABEL_CACHE_FRAMES * limit.max(1));
}

impl LabelLines {
    fn line(
        &mut self,
        key: LabelKey,
        shape: impl FnOnce(&LabelKey) -> gpui::ShapedLine,
    ) -> gpui::ShapedLine {
        let frame = self.frame;
        if let Some((line, used)) = self.lines.get_mut(&key) {
            *used = frame;
            self.hits += 1;
            return line.clone();
        }
        self.misses += 1;
        let line = shape(&key);
        self.lines.insert(key, (line.clone(), frame));
        line
    }

    fn end_frame(&mut self) {
        let keep = if self.keep == 0 {
            LABEL_LINES_KEEP
        } else {
            self.keep
        };
        if self.lines.len() > keep {
            let frame = self.frame;
            // Keep what was used in the last second or so, else only this frame's.
            self.lines.retain(|_, (_, used)| frame - *used < 60);
            if self.lines.len() > 2 * keep {
                self.lines.retain(|_, (_, used)| *used == frame);
            }
        }
        self.frame += 1;
    }
}

thread_local! {
    /// The paint runs on the UI thread only; one cache serves every graph view.
    static LABEL_LINES: std::cell::RefCell<LabelLines> = std::cell::RefCell::default();
}

/// The shaped label lines kept now and the distinct font sizes among them (each size fills the
/// GPU's glyph atlas anew), for the memory log.
pub(super) fn label_cache_sizes() -> (usize, usize) {
    LABEL_LINES.with_borrow(|cache| {
        let sizes: std::collections::HashSet<u32> =
            cache.lines.keys().map(|key| key.size).collect();
        (cache.lines.len(), sizes.len())
    })
}

fn paint_label(label: &LabelDraw, origin: Point<Pixels>, window: &mut Window, cx: &mut gpui::App) {
    let style = window.text_style();
    let mut font = style.font();
    if label.bold {
        font.weight = FontWeight::SEMIBOLD;
    }
    let key = LabelKey {
        text: label.text.clone(),
        font,
        size: label.size.to_bits(),
        color: (label.color.rgb_u32(), label.color.a.to_bits()),
    };
    let line = LABEL_LINES.with_borrow_mut(|lines| {
        lines.line(key, |key| {
            let mut run = style.to_run(key.text.len());
            run.font = key.font.clone();
            run.color = hsla(label.color);
            window
                .text_system()
                .shape_line(key.text.clone(), px(label.size), &[run], None)
        })
    });
    let width = f32::from(line.width());
    let height = label.size * LABEL_LINE_HEIGHT;
    let left = label.at[0] - width * 0.5;
    if let Some(backing) = label.backing {
        let pad = label.size * LABEL_BACKING_PAD;
        window.paint_quad(
            fill(
                Bounds {
                    origin: origin + point(px(left - pad), px(label.at[1])),
                    size: size(px(width + pad * 2.0), px(height)),
                },
                hsla(backing),
            )
            .corner_radii(px(height * 0.5)),
        );
    }
    let _ = line.paint(
        origin + point(px(left), px(label.at[1])),
        px(height),
        TextAlign::Left,
        None,
        window,
        cx,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::graph_density::{Density, budget};
    use crate::state::graph_filter::GraphFilter;
    use crate::state::graph_prepare::PreparedGraph;
    use crate::state::graph_sim::{GraphSim, Params};
    use crate::state::map_level::tests::{
        FOLDERS as MAP_FOLDERS, level as map_level_of, notes as map_notes,
    };
    use crate::state::map_level::{self, MAP_ZOOM};
    use crate::state::memory::tests::{
        REALISTIC_MIX, print_table, realistic_folders, realistic_vault, synthetic_notes,
        synthetic_notes_worded,
    };
    use crate::state::memory::{Snapshot, Viewport, note_title};
    use crate::views::memory_graph::card_notes;
    use roomia_core::vault::{note::Note, stale::Staleness};
    use std::collections::BTreeSet;
    use std::time::Instant;

    #[test]
    fn present_log_counts_intervals_between_moving_frames_only() {
        let mut log = PresentLog::default();
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let cpu = Duration::from_millis(1);
        assert_eq!(log.presented(at(0), at(2), cpu), None);
        assert_eq!(log.presented(at(16), at(18), cpu), None);
        let line = log.stopped().expect("one interval");
        assert!(line.contains("2 moving frames"), "{line}");
        assert!(
            line.contains("present-to-present 16.00/16.00/16.00"),
            "{line}"
        );
        // The still time before the next movement is not an interval.
        assert_eq!(log.presented(at(500), at(502), cpu), None);
        assert_eq!(log.stopped(), None);
        // A full window reports itself, without the wait while the graph was off screen.
        log.presented(at(1000), at(1000), cpu);
        log.presented(at(3000), at(3000), cpu);
        let mut lines = (2..PRESENT_WINDOW as u64)
            .filter_map(|n| log.presented(at(3000 + n * 10), at(3000 + n * 10), cpu));
        let line = lines.next().expect("a line at the window's end");
        assert!(line.contains("1 gaps over 1 s"), "{line}");
        assert_eq!(lines.next(), None);
    }

    /// Shows the graph for `notes` in an 1200 by 800 view and waits until the physics sleeps.
    fn settled(notes: &[MemoryNote]) -> GraphState {
        settled_with(notes, None)
    }

    /// [`settled`] under hardware `knobs`, so the physics follows the profile's tick rate and
    /// `graph_sim_node_cap` (a vault above the cap keeps its spawn layout).
    fn settled_with(
        notes: &[MemoryNote],
        knobs: Option<crate::state::hardware::Knobs>,
    ) -> GraphState {
        let mut graph = GraphState::default();
        graph.lens = Lens::OFF;
        if let Some(knobs) = knobs {
            graph.set_knobs(knobs);
        }
        graph.set_notes(notes, &[]);
        graph.viewport.set(Viewport {
            origin: [0.0, 0.0],
            size: [1200.0, 800.0],
        });
        graph.show();
        let deadline = Instant::now() + Duration::from_secs(120);
        while graph.advance(Instant::now()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(15));
        }
        settle_camera(&mut graph);
        graph
    }

    /// Runs the camera on a made-up 60 Hz clock until it stops moving.
    fn settle_camera(graph: &mut GraphState) {
        let mut at = Instant::now();
        for _ in 0..600 {
            at += Duration::from_millis(16);
            if !graph.advance(at) {
                break;
            }
        }
    }

    #[test]
    fn a_light_scene_has_no_shadows_and_at_most_label_limit_labels() {
        let notes = synthetic_notes(300, 4);
        let theme = crate::theme::Theme::default();
        let mut graph = settled(&notes);
        let light = budget(Density::Light);
        // Zoomed in until the labels are all shown, so only the limit holds them back.
        graph.camera.zoom_at([600.0, 400.0], 3.0);
        settle_camera(&mut graph);
        let scene = build_scene(&graph, None, &theme, &light);
        assert!(!scene.nodes.is_empty());
        assert!(scene.nodes.iter().all(|node| node.shadow.is_none()));
        assert!(scene.labels.len() <= light.label_limit);
        // The same view at High has more detail to draw.
        let high = build_scene(&graph, None, &theme, &budget(Density::High));
        assert!(high.labels.len() >= scene.labels.len());
    }

    fn knob_budget(preset: crate::state::hardware::Preset) -> Budget {
        let knobs = crate::state::hardware::presets()
            .into_iter()
            .find(|entry| entry.0 == preset)
            .map(|entry| entry.1)
            .unwrap();
        Budget::from_knobs(&knobs)
    }

    #[test]
    fn a_scene_built_from_light_knobs_has_no_shadows_and_at_most_60_labels() {
        use crate::state::hardware::Preset;
        let notes = synthetic_notes(300, 4);
        let theme = crate::theme::Theme::default();
        let mut graph = settled(&notes);
        graph.camera.zoom_at([600.0, 400.0], 3.0);
        settle_camera(&mut graph);
        let light = knob_budget(Preset::Light);
        assert!(!light.shadows);
        let scene = build_scene(&graph, None, &theme, &light);
        assert!(!scene.nodes.is_empty());
        assert!(scene.nodes.iter().all(|node| node.shadow.is_none()));
        assert!(scene.labels.len() <= 60);
        // High knobs give the High density's budget.
        assert_eq!(knob_budget(Preset::High), budget(Density::High));
    }

    #[test]
    fn the_shadows_flag_turns_every_shadow_off() {
        let notes = synthetic_notes(40, 3);
        let theme = crate::theme::Theme::default();
        let graph = settled(&notes);
        let high = budget(Density::High);
        let lit = build_scene(&graph, None, &theme, &high);
        assert!(lit.nodes.iter().any(|node| node.shadow.is_some()));
        let flat = Budget {
            shadows: false,
            ..high
        };
        let scene = build_scene(&graph, None, &theme, &flat);
        assert!(scene.nodes.iter().all(|node| node.shadow.is_none()));
    }

    /// Asks `cache` for the scene of `graph` as the view does and checks the answer is what a
    /// fresh build gives, whether it was kept or not. Returns whether it was kept.
    fn cached(
        cache: &mut SceneCache,
        graph: &GraphState,
        selected: Option<usize>,
        theme: &Arc<crate::theme::Theme>,
        budget: &Budget,
    ) -> (Rc<Scene>, bool) {
        let (scene, kept) = cache.scene(graph, selected, theme, budget);
        let fresh = build_scene(graph, selected, theme, budget);
        assert_eq!(format!("{scene:?}"), format!("{fresh:?}"));
        (scene, kept)
    }

    #[test]
    fn a_scene_is_kept_until_something_it_is_made_from_changes() {
        let notes = synthetic_notes(120, 5);
        let theme = Arc::new(crate::theme::Theme::default());
        let high = budget(Density::High);
        let mut graph = settled(&notes);
        let mut cache = SceneCache::default();

        let (first, kept) = cached(&mut cache, &graph, None, &theme, &high);
        assert!(!kept);
        assert!(!first.nodes.is_empty());
        // A repaint with nothing changed: the same scene.
        let (again, kept) = cached(&mut cache, &graph, None, &theme, &high);
        assert!(kept && Rc::ptr_eq(&first, &again));
        // An unchanged theme clone of the same `Arc` is the same theme.
        let (_, kept) = cached(&mut cache, &graph, None, &theme.clone(), &high);
        assert!(kept);

        // Each of these changes the scene and builds a new one.
        graph.hover = Some(3);
        let (_, kept) = cached(&mut cache, &graph, None, &theme, &high);
        assert!(!kept, "a hover");
        let (_, kept) = cached(&mut cache, &graph, None, &theme, &high);
        assert!(kept);
        graph.hover = None;
        let (_, kept) = cached(&mut cache, &graph, None, &theme, &high);
        assert!(!kept, "the hover leaving");
        let (_, kept) = cached(&mut cache, &graph, Some(2), &theme, &high);
        assert!(!kept, "the selection");
        let (_, kept) = cached(&mut cache, &graph, Some(2), &theme, &high);
        assert!(kept);
        let other = Arc::new(crate::theme::Theme::default());
        let (_, kept) = cached(&mut cache, &graph, Some(2), &other, &high);
        assert!(!kept, "a new theme");
        let light = budget(Density::Light);
        let (_, kept) = cached(&mut cache, &graph, Some(2), &other, &light);
        assert!(!kept, "a new budget");
        graph.camera.zoom_at([600.0, 400.0], 1.5);
        settle_camera(&mut graph);
        let (_, kept) = cached(&mut cache, &graph, Some(2), &other, &light);
        assert!(!kept, "a zoom");
        graph.camera.pan_by([40.0, 0.0]);
        settle_camera(&mut graph);
        let (_, kept) = cached(&mut cache, &graph, Some(2), &other, &light);
        assert!(!kept, "a pan");
        graph.lens = Lens { d: 0.3 };
        let (_, kept) = cached(&mut cache, &graph, Some(2), &other, &light);
        assert!(!kept, "the lens");
        graph.drag = Drag::Node {
            node: 1,
            grab: [0.0, 0.0],
            last: [300.0, 300.0],
            moved: 0.0,
        };
        let (_, kept) = cached(&mut cache, &graph, Some(2), &other, &light);
        assert!(!kept, "a held node");
        graph.drag = Drag::None;
        let (_, kept) = cached(&mut cache, &graph, Some(2), &other, &light);
        assert!(!kept, "the node let go");
        let (_, kept) = cached(&mut cache, &graph, Some(2), &other, &light);
        assert!(kept);
        // A new layout (the vault changed) is a new scene even where the numbers agree.
        graph.set_notes(&notes, &[]);
        let (_, kept) = cached(&mut cache, &graph, Some(2), &other, &light);
        assert!(!kept, "a new layout");
    }

    /// A graph, a cache that has seen it once (one base made), and the usual theme and budget.
    fn warm_cache() -> (GraphState, SceneCache, Arc<crate::theme::Theme>, Budget) {
        let notes = synthetic_notes(120, 5);
        let theme = Arc::new(crate::theme::Theme::default());
        let high = budget(Density::High);
        let graph = settled(&notes);
        let mut cache = SceneCache::default();
        cached(&mut cache, &graph, None, &theme, &high);
        assert_eq!(cache.base_builds, 1);
        (graph, cache, theme, high)
    }

    #[test]
    fn a_camera_change_reuses_the_base_and_builds_a_scene_equal_to_a_direct_one() {
        let (mut graph, mut cache, theme, high) = warm_cache();
        graph.camera.zoom_at([600.0, 400.0], 1.5);
        settle_camera(&mut graph);
        let (zoomed, kept) = cached(&mut cache, &graph, None, &theme, &high);
        assert!(!kept && cache.base_builds == 1, "a zoom");
        graph.camera.pan_by([40.0, -25.0]);
        settle_camera(&mut graph);
        let (panned, kept) = cached(&mut cache, &graph, None, &theme, &high);
        assert!(!kept && cache.base_builds == 1, "a pan");
        assert!(!Rc::ptr_eq(&zoomed, &panned));
        graph.lens = Lens { d: 0.3 };
        let (_, kept) = cached(&mut cache, &graph, None, &theme, &high);
        assert!(!kept && cache.base_builds == 1, "the lens");
    }

    #[test]
    fn a_hover_or_a_held_node_reuses_the_base() {
        let (mut graph, mut cache, theme, high) = warm_cache();
        for hover in [Some(3), Some(7), None] {
            graph.hover = hover;
            let (_, kept) = cached(&mut cache, &graph, None, &theme, &high);
            assert!(!kept && cache.base_builds == 1, "hover {hover:?}");
        }
        graph.drag = Drag::Node {
            node: 1,
            grab: [0.0, 0.0],
            last: [300.0, 300.0],
            moved: 0.0,
        };
        let (_, kept) = cached(&mut cache, &graph, None, &theme, &high);
        assert!(!kept && cache.base_builds == 1, "a held node");
        // Back to a view seen before the base changed nothing: the scene is kept again.
        let (_, kept) = cached(&mut cache, &graph, None, &theme, &high);
        assert!(kept && cache.base_builds == 1);
    }

    #[test]
    fn a_filter_theme_selection_budget_or_layout_change_rebuilds_the_base() {
        let (mut graph, mut cache, theme, high) = warm_cache();
        let mut mask = vec![true; graph.len()];
        mask[0] = false;
        graph.set_visible_mask(mask);
        let (_, kept) = cached(&mut cache, &graph, None, &theme, &high);
        assert!(!kept && cache.base_builds == 2, "a filter");
        let other = Arc::new(crate::theme::Theme::default());
        let (_, kept) = cached(&mut cache, &graph, None, &other, &high);
        assert!(!kept && cache.base_builds == 3, "a theme");
        let (_, kept) = cached(&mut cache, &graph, Some(2), &other, &high);
        assert!(!kept && cache.base_builds == 4, "the selection");
        let light = budget(Density::Light);
        let (_, kept) = cached(&mut cache, &graph, Some(2), &other, &light);
        assert!(!kept && cache.base_builds == 5, "the budget");
        graph.set_notes(&synthetic_notes(120, 5), &[]);
        let (_, kept) = cached(&mut cache, &graph, Some(2), &other, &light);
        assert!(!kept && cache.base_builds == 6, "a new layout");
        let (_, kept) = cached(&mut cache, &graph, Some(2), &other, &light);
        assert!(kept && cache.base_builds == 6, "nothing changed");
    }

    /// A graph at the Map level with its lands, and a cache that has seen it once.
    fn map_cache() -> (GraphState, SceneCache, Arc<crate::theme::Theme>, Snapshot) {
        let notes = realistic_vault(400, 3);
        let snapshot = Snapshot::new(
            std::path::PathBuf::from("/tmp/vault"),
            notes.clone(),
            false,
            Vec::new(),
            0,
        );
        let mut graph = settled(&notes);
        let (_, _, level) = apply_ui_cost(&graph, &snapshot);
        graph.map_level = Some(Rc::new(level));
        graph
            .camera
            .zoom_at([600.0, 400.0], (MAP_ZOOM * 0.5) / graph.camera.zoom);
        settle_camera(&mut graph);
        assert_eq!(graph.level(), Level::Map);
        let theme = Arc::new(crate::theme::Theme::default());
        let mut cache = SceneCache::default();
        cached(&mut cache, &graph, None, &theme, &budget(Density::High));
        (graph, cache, theme, snapshot)
    }

    #[test]
    fn the_map_level_reuses_its_base_for_a_region_hover_and_rebuilds_for_a_new_level() {
        let (mut graph, mut cache, theme, snapshot) = map_cache();
        let high = budget(Density::High);
        assert_eq!(cache.base_builds, 1);
        for hover in [Some(0), Some(1), None] {
            graph.hover_region = hover;
            let (scene, kept) = cached(&mut cache, &graph, None, &theme, &high);
            assert!(!kept && !scene.lands.is_empty() && cache.base_builds == 1);
        }
        graph.camera.pan_by([30.0, 10.0]);
        settle_camera(&mut graph);
        let (_, kept) = cached(&mut cache, &graph, None, &theme, &high);
        assert!(!kept && cache.base_builds == 1, "a pan");
        let (_, _, level) = apply_ui_cost(&graph, &snapshot);
        graph.map_level = Some(Rc::new(level));
        let (_, kept) = cached(&mut cache, &graph, None, &theme, &high);
        assert!(!kept && cache.base_builds == 2, "a new Map level");
    }

    #[test]
    fn a_hovered_land_keeps_its_paths_and_a_moved_one_makes_them_again() {
        let (mut graph, mut cache, theme, _) = map_cache();
        let high = budget(Density::High);
        let origin = point(px(10.0), px(20.0));
        let (calm, _) = cache.scene(&graph, None, &theme, &high);
        calm.paths_at(origin);
        graph.hover_region = Some(0);
        let (lit, _) = cache.scene(&graph, None, &theme, &high);
        assert!(calm.lands[0].same_shape(&lit.lands[0]));
        assert_eq!(calm.cables.len(), lit.cables.len());
        for (before, after) in calm.cables.iter().zip(&lit.cables) {
            assert!(before.same_trunk(after));
            assert_eq!(before.fan, after.fan);
        }
        let lent = lit.paths_at(origin);
        assert!(lit.prior.0.borrow().is_none(), "the prior scene is let go");
        let fresh = ScenePaths::build(&lit, origin, None);
        assert_eq!(format!("{lent:?}"), format!("{fresh:?}"));
        // A pan moves the rings: no land keeps its paths.
        graph.camera.pan_by([30.0, 10.0]);
        settle_camera(&mut graph);
        let (moved, _) = cache.scene(&graph, None, &theme, &high);
        assert!(!lit.lands[0].same_shape(&moved.lands[0]));
        let again = moved.paths_at(origin);
        let fresh = ScenePaths::build(&moved, origin, None);
        assert_eq!(format!("{again:?}"), format!("{fresh:?}"));
    }

    #[test]
    fn cache_key_reuses_across_pan_same_tier_zoom_and_hover_and_rebuilds_on_geometry_changes() {
        let (mut graph, mut cache, theme, _) = map_cache();
        let high = budget(Density::High);
        assert_eq!(cache.base_builds, 1);
        assert_eq!(graph.level(), Level::Map);

        // Pan, zoom within the same level tier, and hover all reuse the base.
        graph.camera.pan_by([30.0, -15.0]);
        settle_camera(&mut graph);
        cached(&mut cache, &graph, None, &theme, &high);
        assert_eq!(cache.base_builds, 1, "pan within Map tier");

        graph.camera.zoom_at([600.0, 400.0], 1.1);
        settle_camera(&mut graph);
        assert_eq!(graph.level(), Level::Map);
        cached(&mut cache, &graph, None, &theme, &high);
        assert_eq!(cache.base_builds, 1, "zoom within Map tier");

        graph.hover_region = Some(0);
        cached(&mut cache, &graph, None, &theme, &high);
        assert_eq!(cache.base_builds, 1, "hover within Map tier");
        graph.hover_region = None;
        cached(&mut cache, &graph, None, &theme, &high);
        assert_eq!(cache.base_builds, 1, "unhover within Map tier");

        // Crossing the zoom level tier forces a base rebuild.
        graph
            .camera
            .zoom_at([600.0, 400.0], 1.5 / graph.camera.zoom);
        settle_camera(&mut graph);
        assert_eq!(graph.level(), Level::Region);
        cached(&mut cache, &graph, None, &theme, &high);
        assert_eq!(cache.base_builds, 2, "changed level tier to Region");

        // Pan, same-tier zoom, and hover at the Region tier keep the base at 2.
        graph.camera.pan_by([-20.0, 10.0]);
        settle_camera(&mut graph);
        cached(&mut cache, &graph, None, &theme, &high);
        assert_eq!(cache.base_builds, 2, "pan within Region tier");

        graph.camera.zoom_at([600.0, 400.0], 1.2);
        settle_camera(&mut graph);
        assert_eq!(graph.level(), Level::Region);
        cached(&mut cache, &graph, None, &theme, &high);
        assert_eq!(cache.base_builds, 2, "zoom within Region tier");

        graph.hover = Some(0);
        cached(&mut cache, &graph, None, &theme, &high);
        assert_eq!(cache.base_builds, 2, "hover within Region tier");
        graph.hover = None;
        cached(&mut cache, &graph, None, &theme, &high);
        assert_eq!(cache.base_builds, 2, "unhover within Region tier");

        // A moved node forces a rebuild.
        let before = graph.positions()[0];
        graph.pin(0, [before[0] + 60.0, before[1] + 60.0]);
        let deadline = Instant::now() + Duration::from_secs(10);
        while graph.positions()[0] == before && Instant::now() < deadline {
            graph.advance(Instant::now());
            std::thread::sleep(Duration::from_millis(5));
        }
        graph.release();
        assert_ne!(graph.positions()[0], before, "pinned node moved");
        cached(&mut cache, &graph, None, &theme, &high);
        assert_eq!(cache.base_builds, 3, "a moved node");

        // A changed filter forces a rebuild.
        let mut mask = vec![true; graph.len()];
        mask[0] = false;
        graph.set_visible_mask(mask);
        cached(&mut cache, &graph, None, &theme, &high);
        assert_eq!(cache.base_builds, 4, "a changed filter");

        // A changed theme forces a rebuild.
        let other = Arc::new(crate::theme::Theme::default());
        cached(&mut cache, &graph, None, &other, &high);
        assert_eq!(cache.base_builds, 5, "a changed theme");

        // Crossing back to the Map level tier forces a rebuild.
        graph
            .camera
            .zoom_at([600.0, 400.0], (MAP_ZOOM * 0.5) / graph.camera.zoom);
        settle_camera(&mut graph);
        assert_eq!(graph.level(), Level::Map);
        cached(&mut cache, &graph, None, &other, &high);
        assert_eq!(cache.base_builds, 6, "changed level tier back to Map");
    }

    #[test]
    fn moving_nodes_change_the_stamp_and_a_resting_graph_does_not() {
        let notes = synthetic_notes(200, 9);
        let mut graph = GraphState::default();
        graph.lens = Lens::OFF;
        graph.set_notes(&notes, &[]);
        graph.viewport.set(Viewport {
            origin: [0.0, 0.0],
            size: [1200.0, 800.0],
        });
        graph.show();
        let mut stamps = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let awake = graph.advance(Instant::now());
            let stamp = graph.scene_stamp();
            if !graph.positions().is_empty() && stamps.last() != Some(&stamp) {
                stamps.push(stamp);
            }
            if (!awake && !graph.positions().is_empty()) || Instant::now() > deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        // The positions arrived and moved on the way to rest: several distinct stamps.
        assert!(
            stamps.len() >= 2,
            "{} stamps while the nodes moved",
            stamps.len()
        );
        settle_camera(&mut graph);
        let rest = graph.scene_stamp();
        assert!(!graph.advance(Instant::now()));
        assert!(graph.scene_stamp() == rest);
    }

    #[test]
    fn a_kept_scene_keeps_its_paths_for_one_window_position() {
        let notes = synthetic_notes(120, 5);
        let theme = Arc::new(crate::theme::Theme::default());
        let graph = settled(&notes);
        let mut cache = SceneCache::default();
        let (scene, _) = cache.scene(&graph, None, &theme, &budget(Density::High));
        assert!(!scene.edges.is_empty());
        let origin = point(px(10.0), px(20.0));
        let first = scene.paths_at(origin);
        assert_eq!(first.edges.len(), scene.edges.len());
        assert!(first.edges.iter().all(Option::is_some));
        assert!(Rc::ptr_eq(&first, &scene.paths_at(origin)));
        // The paths hold window positions, so a moved graph makes them again.
        let moved = scene.paths_at(point(px(30.0), px(20.0)));
        assert!(!Rc::ptr_eq(&first, &moved));
    }

    #[test]
    fn the_map_level_scene_is_kept_with_its_lands_and_cables() {
        let theme = Arc::new(crate::theme::Theme::default());
        let high = budget(Density::High);
        let notes = realistic_vault(400, 3);
        let snapshot = Snapshot::new(
            std::path::PathBuf::from("/tmp/vault"),
            notes.clone(),
            false,
            Vec::new(),
            0,
        );
        let mut graph = settled(&notes);
        let (_, _, level) = apply_ui_cost(&graph, &snapshot);
        graph.map_level = Some(Rc::new(level));
        graph
            .camera
            .zoom_at([600.0, 400.0], (MAP_ZOOM * 0.5) / graph.camera.zoom);
        settle_camera(&mut graph);
        assert_eq!(graph.level(), Level::Map);
        let mut cache = SceneCache::default();
        let (scene, kept) = cached(&mut cache, &graph, None, &theme, &high);
        assert!(!kept && !scene.lands.is_empty());
        let (_, kept) = cached(&mut cache, &graph, None, &theme, &high);
        assert!(kept);
        graph.hover_region = Some(0);
        let (_, kept) = cached(&mut cache, &graph, None, &theme, &high);
        assert!(!kept, "a land hovered");
        // A rebuilt Map level (a filter or a new layout) is a new scene.
        graph.map_level = graph.map_level.as_ref().map(|level| level.clone());
        let (_, kept) = cached(&mut cache, &graph, None, &theme, &high);
        assert!(kept, "the same Map level");
        let (_, _, level) = apply_ui_cost(&graph, &snapshot);
        graph.map_level = Some(Rc::new(level));
        let (_, kept) = cached(&mut cache, &graph, None, &theme, &high);
        assert!(!kept, "a new Map level");
    }

    #[test]
    fn the_label_cache_holds_four_times_the_label_limit() {
        set_label_limit(60);
        assert_eq!(LABEL_LINES.with_borrow(|lines| lines.keep), 240);
        set_label_limit(0);
        assert_eq!(LABEL_LINES.with_borrow(|lines| lines.keep), 4);
    }

    #[test]
    fn overlapping_labels_keep_the_first_and_distant_labels_fit() {
        let label = |text: &'static str, at| LabelDraw {
            text: text.into(),
            at,
            color: crate::theme::Theme::default().colors.text,
            size: 12.0,
            bold: false,
            backing: None,
        };
        let candidates = [
            label("first", [100.0, 100.0]),
            label("second", [100.0, 100.0]),
            label("third", [100.0, 100.0]),
            label("distant", [300.0, 100.0]),
        ];
        let mut placed = Vec::new();
        let kept = candidates
            .iter()
            .filter(|label| place_label(&mut placed, label))
            .map(|label| label.text.as_ref())
            .collect::<Vec<&str>>();
        assert_eq!(kept, ["first", "distant"]);
    }

    #[test]
    fn hovered_label_wins_a_collision_with_the_selection() {
        let notes = [
            note("files/first.md", ""),
            note("files/second.md", ""),
            note("files/third.md", ""),
        ];
        let mut graph = placed(&notes);
        let theme = crate::theme::Theme::default();
        let high = budget(Density::High);
        graph.camera.zoom = 0.00001;
        let selected = build_scene(&graph, Some(0), &theme, &high);
        assert_eq!(selected.labels.len(), 1);
        assert_eq!(selected.labels[0].text, graph.info[0].stem);
        graph.hover = Some(2);
        let hovered = build_scene(&graph, Some(0), &theme, &high);
        assert_eq!(hovered.labels.len(), 1);
        assert_eq!(hovered.labels[0].text, graph.info[2].title);
    }

    #[test]
    fn a_scene_draws_every_note_in_view_and_labels_the_hovered_one() {
        let notes = synthetic_notes(60, 3);
        let theme = crate::theme::Theme::default();
        let mut graph = settled(&notes);
        assert_eq!(graph.positions().len(), 60);
        let scene = build_scene(&graph, None, &theme, &budget(Density::High));
        // Fit all keeps every note on screen.
        assert_eq!(scene.nodes.len(), 60);
        let links: usize = scene.edges.iter().map(|batch| batch.edges.len()).sum();
        assert_eq!(links, graph.edges.len());
        for batch in &scene.edges {
            assert!(edge_path(batch, Point::default()).is_some());
        }

        let hovered = (0..notes.len())
            .min_by_key(|&index| graph.importance.rank_of(index))
            .unwrap();
        graph.hover = Some(hovered);
        let lit = build_scene(&graph, None, &theme, &budget(Density::High));
        let title = note_title(&notes[hovered]);
        assert!(lit.labels.iter().any(|label| label.text.as_ref() == title));
        // The hovered note is drawn last, on top.
        let top = lit.nodes.last().unwrap().at;
        let at = graph.camera.to_screen(graph.positions()[hovered]);
        assert!((top[0] - at[0]).abs() < 0.01 && (top[1] - at[1]).abs() < 0.01);
    }

    fn note(path: &str, front: &str) -> MemoryNote {
        MemoryNote {
            path: path.into(),
            note: Note::parse(&format!("---\n{front}\n---\n")),
            state: Staleness::Fresh,
        }
    }

    /// The node the scene draws for graph node `index`, found by its screen position.
    fn drawn<'a>(scene: &'a Scene, graph: &GraphState, index: usize) -> &'a NodeDraw {
        let at = graph.to_screen(graph.positions()[index]);
        scene
            .nodes
            .iter()
            .find(|node| (node.at[0] - at[0]).abs() < 0.01 && (node.at[1] - at[1]).abs() < 0.01)
            .unwrap()
    }

    /// The graph for `notes` where the physics first placed it (not settled), fitted to an
    /// 1200 by 800 view, physics paused: fast enough for thousands of notes in a debug test.
    fn placed(notes: &[MemoryNote]) -> GraphState {
        let mut graph = GraphState::default();
        graph.lens = Lens::OFF;
        graph.set_notes(notes, &[]);
        graph.viewport.set(Viewport {
            origin: [0.0, 0.0],
            size: [1200.0, 800.0],
        });
        graph.show();
        let deadline = Instant::now() + Duration::from_secs(60);
        while graph.positions().len() != notes.len() && Instant::now() < deadline {
            graph.advance(Instant::now());
            std::thread::sleep(Duration::from_millis(5));
        }
        graph.hide();
        graph.poll();
        graph.camera.fit();
        settle_camera(&mut graph);
        graph
    }

    fn label_alpha(scene: &Scene, theme: &crate::theme::Theme) -> Vec<f32> {
        let full = theme.colors.text.a;
        scene
            .labels
            .iter()
            .map(|label| label.color.a / full)
            .collect()
    }

    #[test]
    fn a_rebuild_tag_draws_a_thin_ring_and_writer_alone_does_not() {
        let notes = vec![
            note("knowledge/tagged.md", "tags: [rebuild]"),
            note("decisions/plain.md", ""),
            note("knowledge/writer.md", "writer: rebuild"),
        ];
        let theme = crate::theme::Theme::default();
        let c = &theme.colors;
        let base = theme.backdrop(c.base);
        let graph = placed(&notes);
        let index_of = |stem: &str| {
            graph
                .info
                .iter()
                .position(|info| info.stem.as_ref() == stem)
                .unwrap()
        };
        let tagged = index_of("tagged");
        assert!(graph.info[tagged].rebuild);
        assert!(!graph.info[index_of("plain")].rebuild);
        assert!(!graph.info[index_of("writer")].rebuild);
        let scene = build_scene(&graph, None, &theme, &budget(Density::High));
        let node = drawn(&scene, &graph, tagged);
        assert_eq!(node.ring, c.muted);
        assert_ne!(node.ring, base);
        assert!(node.ring_width >= 1.0);
        for stem in ["plain", "writer"] {
            assert_eq!(drawn(&scene, &graph, index_of(stem)).ring, base);
        }
    }

    #[test]
    fn labels_fade_in_by_links_and_show_in_full_once_zoomed_in() {
        let notes = synthetic_notes(60, 3);
        let theme = crate::theme::Theme::default();
        let mut graph = placed(&notes);
        let center = [600.0, 400.0];
        let zoom_to = |graph: &mut GraphState, zoom: f32| {
            graph.camera.zoom_at(center, zoom / graph.camera.zoom);
            settle_camera(graph);
        };
        // Far out: no names.
        zoom_to(&mut graph, 0.5);
        assert!(
            build_scene(&graph, None, &theme, &budget(Density::High))
                .labels
                .is_empty()
        );
        // Halfway through the fade: some names, the best linked first.
        zoom_to(&mut graph, LABEL_ZOOM - 0.1 - LABEL_FADE * 0.5);
        let scene = build_scene(&graph, None, &theme, &budget(Density::High));
        let visible = scene.nodes.len();
        assert!(!scene.labels.is_empty() && scene.labels.len() < visible);
        let rank_of = |text: &str| {
            let index = graph
                .info
                .iter()
                .position(|info| info.stem.as_ref() == text)
                .unwrap();
            graph.importance.rank_of(index)
        };
        let mut by_rank: Vec<_> = scene
            .labels
            .iter()
            .zip(label_alpha(&scene, &theme))
            .map(|(label, alpha)| (rank_of(&label.text), alpha))
            .collect();
        by_rank.sort_unstable_by_key(|&(rank, _)| rank);
        assert!(by_rank.windows(2).all(|pair| pair[0].1 >= pair[1].1));
        // Zoomed in: the names that fit are at full opacity.
        zoom_to(&mut graph, LABEL_ZOOM);
        let scene = build_scene(&graph, None, &theme, &budget(Density::High));
        assert!(!scene.labels.is_empty() && scene.labels.len() <= scene.nodes.len());
        assert!(
            label_alpha(&scene, &theme)
                .iter()
                .all(|a| (a - 1.0).abs() < 1e-4)
        );
        // Sizes snap, so a zoom reuses shaped lines.
        for label in &scene.labels {
            assert_eq!(label.size % LABEL_SIZE_STEP, 0.0);
        }
    }

    #[test]
    fn a_crowded_view_draws_points_within_budgets_and_keeps_the_hover_on_top() {
        let notes = synthetic_notes(budget(Density::High).point_limit * 2, 5);
        let theme = crate::theme::Theme::default();
        let mut graph = placed(&notes);
        let scene = build_scene(&graph, None, &theme, &budget(Density::High));
        let edges: usize = scene.edges.iter().map(|batch| batch.edges.len()).sum();
        assert!(
            scene.nodes.len() < notes.len(),
            "not binned: {}",
            scene.nodes.len()
        );
        assert!(scene.nodes.len() as f32 <= budget(Density::High).point_cells * 1.2);
        assert!(
            scene
                .nodes
                .iter()
                .all(|node| node.shadow.is_none() && node.ring_width == 0.0)
        );
        assert!(edges <= budget(Density::High).point_edges);
        assert!(scene.labels.len() <= budget(Density::High).label_limit);

        let hub = (0..notes.len())
            .min_by_key(|&index| graph.importance.rank_of(index))
            .unwrap();
        graph.hover = Some(hub);
        let scene = build_scene(&graph, Some(hub), &theme, &budget(Density::High));
        let top = scene.nodes.last().unwrap();
        let at = graph.camera.to_screen(graph.positions()[hub]);
        assert!((top.at[0] - at[0]).abs() < 0.01 && (top.at[1] - at[1]).abs() < 0.01);
        assert!(top.ring_width > 0.0, "the hovered node keeps its full look");
        assert!(
            scene
                .labels
                .iter()
                .any(|label| label.text == graph.info[hub].title)
        );

        // Zoomed in on a corner: only what is on screen, drawn in full, labels capped.
        graph.hover = None;
        graph.camera.zoom_at([600.0, 400.0], 6.0);
        settle_camera(&mut graph);
        let scene = build_scene(&graph, None, &theme, &budget(Density::High));
        assert!(scene.nodes.len() < budget(Density::High).point_limit);
        assert!(scene.labels.len() <= budget(Density::High).label_limit);
        let brute = (0..notes.len())
            .filter(|&index| {
                let p = graph.camera.to_screen(graph.positions()[index]);
                let r = graph.radius(index) + 2.0;
                p[0] >= -r && p[1] >= -r && p[0] <= 1200.0 + r && p[1] <= 800.0 + r
            })
            .count();
        assert_eq!(
            scene.nodes.len(),
            brute,
            "the grid finds exactly the visible nodes"
        );
    }

    /// A view of the whole map (in its own units) in an 1200 by 800 view, no lens, its zoom
    /// times `shrink`.
    fn map_view(level: &MapLevel, shrink: f32) -> MapView<'static> {
        let mut camera = Camera::default();
        camera.viewport = [1200.0, 800.0];
        let (lo, hi) = level.bounds;
        let (center, zoom) = camera.fit_for(&[lo, hi], 20.0, Lens::OFF).unwrap();
        camera.center = center;
        camera.zoom = zoom * shrink;
        MapView {
            camera,
            lens: Lens::OFF,
            positions: &[],
            edges: &[],
        }
    }

    fn regions_with_notes(level: &MapLevel) -> usize {
        level.regions.iter().filter(|r| r.notes > 0).count()
    }

    /// Builds the Map level for the graph's notes, as the view does: on the map the physics
    /// lays the notes out in.
    fn attach_map(graph: &mut GraphState) {
        let notes: Vec<map_level::MapNote> = (0..graph.len())
            .map(|i| map_level::MapNote {
                folder: graph.info[i].folder.as_ref(),
                salt: i as u64,
                rank: graph.importance.rank_of(i),
                score: graph.importance.score_of(i),
                faded: false,
            })
            .collect();
        let map = graph.map().cloned().expect("the graph has a map");
        let level = MapLevel::build(map, &notes, (graph.build_id(), 0));
        graph.map_level = Some(std::rc::Rc::new(level));
    }

    #[test]
    fn a_new_rooms_two_unlinked_notes_are_both_drawn_through_the_lens() {
        let theme = crate::theme::Theme::default();
        let notes = [note("index.md", "type: index"), note("guide.md", "")];
        // A wide view and a tall one: whichever way the two notes lie, one of them has them
        // close to the middle of two opposite edges, where the lens stretches the most.
        for size in [[1400.0, 400.0], [400.0, 1400.0], [800.0, 600.0]] {
            let mut graph = GraphState::default();
            graph.lens = Lens {
                d: theme.graph.lens,
            };
            graph.set_notes(&notes, &[]);
            let mask =
                GraphFilter::default().visible_mask(&notes, &graph.lands, chrono::Utc::now());
            graph.set_visible_mask(mask);
            graph.viewport.set(Viewport {
                origin: [0.0, 0.0],
                size,
            });
            graph.show();
            let deadline = Instant::now() + Duration::from_secs(60);
            while graph.advance(Instant::now()) || graph.positions().len() != 2 {
                assert!(Instant::now() < deadline, "never settled");
                std::thread::sleep(Duration::from_millis(15));
            }
            settle_camera(&mut graph);
            attach_map(&mut graph);
            assert!(graph.edges.is_empty());
            let scene = build_scene(&graph, None, &theme, &budget(Density::High));
            assert_eq!(scene.nodes.len(), 2, "{size:?}");
            for node in 0..2 {
                let at = graph.to_screen(graph.positions()[node]);
                assert!(
                    (0.0..=size[0]).contains(&at[0]) && (0.0..=size[1]).contains(&at[1]),
                    "note {node} is off a {size:?} view at {at:?}"
                );
            }
        }
    }

    #[test]
    fn map_and_nodes_share_their_units_so_nothing_jumps_at_the_map_zoom() {
        let theme = crate::theme::Theme::default();
        let notes = synthetic_notes(300, 4);
        let mut graph = placed(&notes);
        attach_map(&mut graph);
        // The map the Map level draws is the one the physics placed the nodes in, unscaled:
        // every node stands on its own folder's land.
        let level = graph.map_level.clone().unwrap();
        assert!(std::sync::Arc::ptr_eq(&level.map, graph.map().unwrap()));
        let positions = graph.positions().to_vec();
        for (node, p) in positions.iter().enumerate() {
            let region = graph.region_at(*p).expect("a node in the ocean");
            assert_eq!(
                level.map.regions[region as usize].name,
                &*graph.info[node].folder
            );
        }
        // Just below the Map zoom, each dot is drawn where its node is: at the same screen
        // point the Region level draws the node, one step of zoom later.
        graph
            .camera
            .zoom_at([600.0, 400.0], MAP_ZOOM * 0.98 / graph.camera.zoom);
        settle_camera(&mut graph);
        assert_eq!(graph.level(), Level::Map);
        let scene = build_scene(&graph, None, &theme, &budget(Density::High));
        let mut checked = 0;
        for region in &level.regions {
            for dot in region.dots.iter().take(5) {
                let want = graph.camera.to_screen(positions[dot.node]);
                let onscreen =
                    (0.0..=1200.0).contains(&want[0]) && (0.0..=800.0).contains(&want[1]);
                if !onscreen {
                    continue;
                }
                let drawn = scene.nodes.iter().any(|node| {
                    (node.at[0] - want[0]).abs() < 0.01 && (node.at[1] - want[1]).abs() < 0.01
                });
                assert!(drawn, "dot of note {} not on its node", dot.node);
                checked += 1;
            }
        }
        assert!(checked >= 5, "only {checked} dots on screen");
    }

    /// Waits until the (paused) physics thread has taken every command and published, and
    /// takes its positions.
    fn caught_up(graph: &mut GraphState) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while (graph.awake() || graph.positions_pending()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
            graph.poll();
        }
        graph.poll();
        assert!(!graph.positions_pending(), "the physics never caught up");
    }

    #[test]
    fn a_click_on_a_land_opens_its_region_with_ghosts_and_leaving_brings_everything_back() {
        let theme = crate::theme::Theme::default();
        let notes = synthetic_notes(300, 4);
        let mut graph = placed(&notes);
        caught_up(&mut graph);
        attach_map(&mut graph);
        graph
            .camera
            .zoom_at([600.0, 400.0], MAP_ZOOM * 0.5 / graph.camera.zoom);
        settle_camera(&mut graph);
        assert_eq!(graph.level(), Level::Map);
        let whole = graph.positions().to_vec();
        let n = whole.len();
        // At the Map level no note is hit, even right on one.
        for (node, &p) in whole.iter().enumerate().take(40) {
            assert_eq!(graph.node_at(graph.to_screen(p)), None, "note {node} hit");
        }

        let level = graph.map_level.clone().unwrap();
        let id = level.by_weight()[0];
        let name = level.map.regions[id as usize].name.clone();
        let own: Vec<usize> = (0..n)
            .filter(|&i| *graph.info[i].folder == *name && !graph.entry[i])
            .collect();
        let ghosts: BTreeSet<usize> = own
            .iter()
            .flat_map(|&i| graph.neighbours[i].iter().copied())
            .filter(|&j| *graph.info[j].folder != *name && !graph.entry[j])
            .collect();
        assert!(!own.is_empty() && !ghosts.is_empty());
        let back = (graph.camera.center, graph.camera.zoom);

        // A click on the land opens it.
        let core = level.map.regions[id as usize].core;
        assert!(graph.click_map(graph.to_screen(core)));
        assert_eq!(graph.level(), Level::Region);
        let open = graph.region().unwrap();
        assert_eq!((open.id, open.name.as_str()), (id, name.as_str()));
        assert_eq!(&open.nodes[..open.own], &own[..]);
        assert_eq!(
            open.nodes[open.own..]
                .iter()
                .copied()
                .collect::<BTreeSet<_>>(),
            ghosts
        );
        assert_eq!(graph.len(), own.len() + ghosts.len());
        assert_eq!(
            graph.whole_len(),
            n,
            "the card and the map still see the vault"
        );
        // The physics gets only the region: its notes free, the ghosts held, all one hop out.
        let input = graph.input();
        assert!(input.part);
        assert_eq!(input.keys.len(), graph.len());
        for (index, fixed) in input.fixed.iter().enumerate() {
            assert_eq!(fixed.is_some(), index >= own.len(), "node {index}");
        }
        for &(from, to) in &input.edges {
            assert!(
                from < own.len() || to < own.len(),
                "a link between two ghosts"
            );
        }
        for (index, &node) in own.iter().enumerate() {
            assert_eq!(input.keys[index], notes[node].path);
        }
        // The notes are drawn where they were at once (no blank frame, no jump), the ghosts
        // off the land; the physics thread agrees once it has caught up.
        let bridged = graph.positions().to_vec();
        for (index, &node) in own.iter().enumerate() {
            assert_eq!(bridged[index], whole[node]);
        }
        for &spot in &bridged[own.len()..] {
            assert!(!level.map.inside(id, spot), "a ghost on the land");
        }
        caught_up(&mut graph);
        assert_eq!(graph.positions(), &bridged[..]);

        // Notes can be clicked now; ghosts cannot.
        graph.camera.center = core;
        graph.camera.zoom = 1.0;
        let note = graph.to_screen(bridged[0]);
        assert_eq!(graph.node_at(note), Some(0));
        let ghost = own.len();
        assert_eq!(graph.node_at(graph.to_screen(bridged[ghost])), None);
        // Ghosts are drawn dim, under the region's notes, and nameless unless lit.
        let scene = build_scene(&graph, None, &theme, &budget(Density::High));
        let ghost_at = graph.to_screen(bridged[ghost]);
        let drawn = scene
            .nodes
            .iter()
            .position(|node| {
                (node.at[0] - ghost_at[0]).abs() < 0.01 && (node.at[1] - ghost_at[1]).abs() < 0.01
            })
            .expect("the ghost is drawn");
        let full = theme.colors.folder_color(&graph.info[ghost].folder).a;
        assert!(scene.nodes[drawn].fill.a <= full * GHOST_ALPHA + 1e-4);
        assert!(scene.nodes[drawn].glow.is_none() && scene.nodes[drawn].shadow.is_none());
        let stem = &graph.info[ghost].stem;
        assert!(!scene.labels.iter().any(|label| &label.text == stem));

        // A vault refresh keeps the region open and its notes where they are.
        graph.set_notes(&notes, &[]);
        assert_eq!(graph.region().map(|open| open.own), Some(own.len()));
        assert_eq!(graph.positions(), &bridged[..]);
        caught_up(&mut graph);

        // Leaving: the whole graph comes back with every note outside the region exactly where
        // it was, and the region's notes where the region left them.
        let shown = graph.positions().to_vec();
        assert!(graph.leave_region());
        assert!(graph.region().is_none() && !graph.leave_region());
        assert_eq!(graph.len(), n);
        let restored = graph.positions().to_vec();
        let mut expected = whole.clone();
        for (index, &node) in own.iter().enumerate() {
            expected[node] = shown[index];
        }
        assert_eq!(restored, expected);
        caught_up(&mut graph);
        assert_eq!(
            graph.positions(),
            &expected[..],
            "the physics put a note elsewhere"
        );
        // The camera heads back to the map view it came from: the Map level, already.
        assert_eq!(graph.level(), Level::Map);
        settle_camera(&mut graph);
        assert_eq!((graph.camera.center, graph.camera.zoom), back);
    }

    #[test]
    fn map_zoom_is_where_note_names_start() {
        assert!((MAP_ZOOM - (LABEL_ZOOM - 0.1 - LABEL_FADE)).abs() < 1e-6);
    }

    fn map_link_end(node: usize, region: u8, at: Vec2) -> MapDot {
        MapDot {
            node,
            region,
            at,
            in_view: true,
        }
    }

    #[test]
    fn map_links_form_cables_of_at_most_twenty_and_fade_to_single_edges() {
        let theme = crate::theme::Theme::default();
        let colors = &theme.colors;
        let region = |id| colors.folder_color(["notes", "files", "decisions"][id as usize]);
        let links = || {
            (0..250)
                .rev()
                .map(|row| {
                    let from = map_link_end(row, 1, [25.0, row as f32]);
                    let to = map_link_end(row + 250, 2, [225.0, row as f32 + 10.0]);
                    if row % 2 == 0 { [from, to] } else { [to, from] }
                })
                .chain([[
                    map_link_end(0, 1, [25.0, 0.0]),
                    map_link_end(10, 1, [25.0, 10.0]),
                ]])
        };
        let count_edges =
            |edges: &[EdgeBatch]| edges.iter().map(|batch| batch.edges.len()).sum::<usize>();
        let bundle_links = budget(Density::High).bundle_links;
        assert_eq!(bundle_links, 20);
        let (edges, cables) = map_edges(
            links(),
            EDGE_BUNDLE_ZOOM * 0.8,
            None,
            1_000,
            bundle_links,
            &theme,
            region,
        );
        assert!(edges.is_empty());
        let mut expected = vec![bundle_links; 12];
        expected.push(10);
        assert_eq!(
            cables.iter().map(|cable| cable.links).collect::<Vec<_>>(),
            expected
        );
        assert!(cables.iter().all(|cable| cable.links <= bundle_links));
        assert_eq!(cables.iter().map(|cable| cable.links).sum::<usize>(), 250);
        assert_eq!(cables[0].from, [25.0, 9.5]);
        assert_eq!(cables[0].to, [225.0, 19.5]);
        assert_eq!(cables[0].tie, [125.0, 14.5]);
        assert_eq!(cables[0].fan.len(), 40);
        assert!(cables[0].width() > cables[12].width());
        let expected = 0.66 * theme.graph.link_rest_alpha / 0.32;
        assert!((cables[0].color.a - expected).abs() < 1e-5);
        assert!(cables[0].color.s > 0.0);
        assert!(cable_path(&cables[0], Point::default()).is_some());

        let zoom = (EDGE_BUNDLE_ZOOM + MAP_ZOOM) * 0.5;
        let (edges, fading) = map_edges(links(), zoom, None, 1_000, bundle_links, &theme, region);
        assert_eq!(count_edges(&edges), 251);
        assert_eq!(fading.len(), 13);
        assert!((fading[0].color.a * 2.0 - cables[0].color.a).abs() < 1e-5);

        let (edges, cables) =
            map_edges(links(), MAP_ZOOM, None, 1_000, bundle_links, &theme, region);
        assert_eq!(count_edges(&edges), 251);
        assert!(cables.is_empty());

        let links = links().chain([[
            map_link_end(500, 0, [5.0, 0.0]),
            map_link_end(0, 1, [25.0, 0.0]),
        ]]);
        let (edges, cables) = map_edges(
            links,
            EDGE_BUNDLE_ZOOM * 0.8,
            None,
            3,
            bundle_links,
            &theme,
            region,
        );
        assert!(edges.is_empty());
        assert_eq!(cables.len(), 3);
        for (index, cable) in cables.iter().enumerate() {
            assert_eq!(cable.links, bundle_links);
            assert_eq!(cable.from, [25.0, 9.5 + 20.0 * index as f32]);
            assert!(cable.fan.is_empty());
        }
    }

    #[test]
    fn light_cables_carry_up_to_100_links_and_max_up_to_10() {
        let theme = crate::theme::Theme::default();
        let colors = &theme.colors;
        let region = |id| colors.folder_color(["notes", "files", "decisions"][id as usize]);
        let links = || {
            (0..250).map(|row| {
                let from = map_link_end(row, 1, [25.0, row as f32]);
                let to = map_link_end(row + 250, 2, [225.0, row as f32 + 10.0]);
                [from, to]
            })
        };
        let largest_cable = |density| {
            let bundle_links = budget(density).bundle_links;
            let (_, cables) = map_edges(
                links(),
                EDGE_BUNDLE_ZOOM * 0.8,
                None,
                1_000,
                bundle_links,
                &theme,
                region,
            );
            assert!(cables.iter().all(|cable| cable.links <= bundle_links));
            cables.iter().map(|cable| cable.links).max()
        };
        assert_eq!(largest_cable(Density::Light), Some(100));
        assert_eq!(largest_cable(Density::Max), Some(10));
    }

    #[test]
    fn moving_map_dots_preserves_members_of_each_cable() {
        let theme = crate::theme::Theme::default();
        let colors = &theme.colors;
        let cables = |offset: f32| {
            let links = (0..41).rev().map(|node| {
                // Move neighbours on either side of a chunk boundary past each other.
                let y = node as f32 + if node % 2 == 0 { -offset } else { offset };
                [
                    map_link_end(node, 0, [node as f32, y]),
                    map_link_end(node + 41, 1, [(node + 41) as f32, y]),
                ]
            });
            map_edges(
                links,
                EDGE_BUNDLE_ZOOM,
                None,
                100,
                budget(Density::High).bundle_links,
                &theme,
                |_| colors.muted,
            )
            .1
        };
        let members = |cables: &[CableDraw]| {
            cables
                .iter()
                .map(|cable| {
                    cable
                        .fan
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|[first, second]| [first.from[0] as usize, second.to[0] as usize])
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>()
        };
        let before = cables(0.0);
        let after = cables(0.75);
        assert_eq!(members(&before)[0].len(), 20);
        assert_eq!(members(&before), members(&after));
        assert_ne!(before[2].from, after[2].from);
    }

    #[test]
    fn a_map_cable_crossing_the_view_survives_panning_its_end_off_screen() {
        let theme = crate::theme::Theme::default();
        let notes = map_notes(300, &MAP_FOLDERS);
        let level = map_level_of(&notes);
        let mut dots = level.regions.iter().filter_map(|r| r.dots.first());
        let from = dots.next().unwrap().node;
        let to = dots.next().unwrap().node;
        let edges = [(from, to)];
        let mut view = map_view(&level, 1.0);
        let [width, height] = view.camera.viewport;
        view.camera.zoom = view.camera.zoom.min(EDGE_BUNDLE_ZOOM);
        let mut positions = vec![[0.0; 2]; notes.len()];
        positions[from] = view.camera.to_world([12.0, height * 0.5]);
        positions[to] = view.camera.to_world([width * 0.75, height * 0.5]);
        view.positions = &positions;
        view.edges = &edges;
        let budget = budget(Density::High);

        let before = build_map_scene(&level, &view, None, &theme, &budget);
        view.camera.pan_by([-48.0, 0.0]);
        let after = build_map_scene(&level, &view, None, &theme, &budget);
        assert_eq!(before.cables.len(), 1);
        assert_eq!(after.cables.len(), 1);
        assert!(before.cables[0].from[0] > 0.0);
        assert!(after.cables[0].from[0] < 0.0 && after.cables[0].to[0] > 0.0);
        assert_eq!(before.cables[0].color, after.cables[0].color);
        let path = cable_path(&after.cables[0], Point::default()).unwrap();
        let mask = ContentMask {
            bounds: Bounds {
                origin: Point::default(),
                size: size(px(width), px(height)),
            },
        };
        assert!(
            gpui::PaintedPath::new(path, 1.0, mask, after.cables[0].color.into()).tile_count() > 0
        );
    }

    #[test]
    fn the_map_level_draws_lands_and_region_names_but_no_note_names() {
        let theme = crate::theme::Theme::default();
        let notes = synthetic_notes(300, 4);
        let mut graph = placed(&notes);
        attach_map(&mut graph);
        let regions = regions_with_notes(graph.map_level.as_ref().unwrap());
        assert!(regions >= 2);
        // Zoomed out: the Map level.
        graph
            .camera
            .zoom_at([600.0, 400.0], MAP_ZOOM * 0.5 / graph.camera.zoom);
        settle_camera(&mut graph);
        assert_eq!(graph.level(), Level::Map);
        // A note hover left over from the Region level names nothing here.
        graph.hover = Some(0);
        let scene = build_scene(&graph, Some(0), &theme, &budget(Density::High));
        let ids = graph.map_level.as_ref().unwrap().regions.len();
        let with_notes = scene.lands.iter().filter(|l| usize::from(l.region) < ids);
        assert_eq!(with_notes.count(), regions);
        assert!(scene.labels.is_empty(), "note names at the Map level");
        assert!(scene.halos.is_empty() && scene.folders.is_empty());
        assert!(!scene.region_labels.is_empty());
        assert!(!scene.nodes.is_empty());
        assert!(scene.lands.iter().all(|land| {
            land.fill
                .is_some_and(|f| f.a <= theme.graph.land_fill_alpha + 1e-6)
                && land.stroke.is_some()
        }));
        graph.hover = None;

        // The pointer over a region's core hovers that region, not a note.
        let level = graph.map_level.clone().unwrap();
        let id = level.by_weight()[0];
        let core = level.map.regions[id as usize].core;
        let at = graph.to_screen(core);
        assert!(graph.hover_at(at));
        assert_eq!((graph.hover, graph.hover_region), (None, Some(id)));
        let scene = build_scene(&graph, None, &theme, &budget(Density::High));
        let hovered = scene.lands.iter().find(|land| land.region == id).unwrap();
        assert!(hovered.fill.is_some());
        assert!(hovered.stroke.is_some_and(|s| s.a > LAND_COAST_ALPHA));

        // Zoomed in on a continent: the Region level, note by note, as before.
        graph.camera.zoom_at(at, 2.0 / graph.camera.zoom);
        settle_camera(&mut graph);
        assert_eq!(graph.level(), Level::Region);
        graph.hover_region = None;
        let scene = build_scene(&graph, None, &theme, &budget(Density::High));
        assert!(scene.lands.is_empty() && scene.region_labels.is_empty());
        assert!(!scene.nodes.is_empty() && !scene.labels.is_empty());
    }

    #[test]
    fn map_lands_match_the_regions_with_notes() {
        let theme = crate::theme::Theme::default();
        let notes = map_notes(1_000, &MAP_FOLDERS);
        let level = map_level_of(&notes);
        let scene = build_map_scene(
            &level,
            &map_view(&level, 1.0),
            None,
            &theme,
            &budget(Density::High),
        );
        // The empty continents come after the regions.
        let lands: Vec<_> = (scene.lands.iter())
            .filter(|land| usize::from(land.region) < level.regions.len())
            .collect();
        assert_eq!(lands.len(), regions_with_notes(&level));
        assert_eq!(lands.len(), MAP_FOLDERS.len());
        assert!(scene.labels.is_empty());
        for land in lands {
            assert!(!land.contours.is_empty());
            assert!(
                land.fill
                    .is_some_and(|f| f.a <= theme.graph.land_fill_alpha + 1e-6)
            );
            let stroke = land.stroke.expect("coastline stroke");
            let folder = theme
                .colors
                .folder_color(&level.map.regions[land.region as usize].name);
            assert_eq!(stroke.rgb_u32(), folder.rgb_u32());
            assert!(land.width >= theme.graph.land_border);
        }
    }

    #[test]
    fn region_names_never_overlap() {
        let theme = crate::theme::Theme::default();
        let mut folders: Vec<&'static str> = memory::FOLDERS.to_vec();
        folders.extend(["archive", "drafts", "zettel"]);
        let level = map_level_of(&map_notes(2_000, &folders));
        let mut fewest = usize::MAX;
        for shrink in [1.6, 1.0, 0.5, 0.25, 0.1] {
            let scene = build_map_scene(
                &level,
                &map_view(&level, shrink),
                None,
                &theme,
                &budget(Density::High),
            );
            let boxes: Vec<[f32; 4]> = scene.region_labels.iter().map(label_box).collect();
            for (i, a) in boxes.iter().enumerate() {
                for b in &boxes[i + 1..] {
                    let apart = a[2] <= b[0] || b[2] <= a[0] || a[3] <= b[1] || b[3] <= a[1];
                    assert!(apart, "region names overlap at {shrink}: {a:?} {b:?}");
                }
            }
            fewest = fewest.min(boxes.len());
        }
        // Far out the names collide, and the collision test drops some.
        assert!(fewest < folders.len(), "no name was dropped");
        assert!(fewest >= 1, "the heaviest region always has its name");
    }

    #[test]
    fn hovering_a_region_dims_the_other_lands() {
        let theme = crate::theme::Theme::default();
        let level = map_level_of(&map_notes(1_200, &MAP_FOLDERS));
        let view = map_view(&level, 1.0);
        let high = budget(Density::High);
        let calm = build_map_scene(&level, &view, None, &theme, &high);
        let k = level.by_weight()[2];
        let lit = build_map_scene(&level, &view, Some(k), &theme, &high);
        assert_eq!(calm.lands.len(), lit.lands.len());
        for (before, after) in calm.lands.iter().zip(&lit.lands) {
            assert_eq!(before.region, after.region);
            if after.region == k {
                assert!(after.fill.is_some());
                assert!(after.stroke.unwrap().a > before.stroke.unwrap().a);
            } else {
                assert!(after.fill.unwrap().a < before.fill.unwrap().a);
                assert!(
                    after.stroke.unwrap().a < before.stroke.unwrap().a,
                    "region {} not dimmed",
                    after.region
                );
            }
        }
    }

    #[test]
    fn map_dot_count_does_not_grow_with_the_vault() {
        let theme = crate::theme::Theme::default();
        let high = budget(Density::High);
        let count = |n: usize| {
            let level = map_level_of(&map_notes(n, &MAP_FOLDERS));
            build_map_scene(&level, &map_view(&level, 1.0), None, &theme, &high)
                .nodes
                .len()
        };
        // A 1k-note vault shows all its dots; huge vaults stay bounded by the screen-cell budget.
        let small = count(1_000);
        assert_eq!(small, 1_000);
        let huge = count(100_000);
        assert!(huge > 0 && huge <= high.point_cells as usize);
    }

    #[test]
    fn a_crowded_map_bins_its_dots() {
        let theme = crate::theme::Theme::default();
        let level = map_level_of(&map_notes(6_000, &MAP_FOLDERS));
        let tight = Budget {
            point_limit: 500,
            point_cells: 300.0,
            ..budget(Density::Max)
        };
        let scene = build_map_scene(&level, &map_view(&level, 1.0), None, &theme, &tight);
        assert!(!scene.nodes.is_empty());
        assert!(scene.nodes.len() < MAP_FOLDERS.len() * tight.map_dots_per_region);
        assert!(scene.nodes.len() as f32 <= tight.point_cells * 1.2);
        assert!(scene.nodes.iter().all(|node| node.ring_width == 0.0));
    }

    /// The platform's text shaper (cosmic-text on Linux) and a UI font, as the paint uses them,
    /// for timing label shaping without a window. `None` when no font can be resolved.
    fn bench_text() -> Option<(std::sync::Arc<dyn gpui::PlatformTextSystem>, gpui::FontId)> {
        let text = gpui_platform::current_platform(true).text_system();
        let theme = crate::theme::Theme::default();
        let installed: Vec<String> = text.all_font_names();
        let family = theme
            .fonts
            .ui
            .iter()
            .find(|family| {
                installed
                    .iter()
                    .any(|name| name.eq_ignore_ascii_case(family))
            })
            .cloned()
            .or_else(|| installed.first().cloned())?;
        let id = text.font_id(&gpui::font(SharedString::from(family))).ok()?;
        Some((text, id))
    }

    /// The four hardware profiles (Light, Medium, High, Max) with the budgets
    /// `Budget::from_knobs` gives them, as the benches loop over them.
    fn profiles() -> Vec<(String, crate::state::hardware::Knobs, Budget)> {
        crate::state::hardware::presets()
            .into_iter()
            .map(|(preset, knobs)| (format!("{preset:?}"), knobs, Budget::from_knobs(&knobs)))
            .collect()
    }

    /// Zooms in around the middle until no more than `budget.label_limit` notes are on screen and
    /// the zoom is past `LABEL_ZOOM`, so the names that fit are fully opaque.
    fn zoom_to_labels(graph: &mut GraphState, theme: &crate::theme::Theme, budget: &Budget) {
        for _ in 0..80 {
            let scene = build_scene(graph, None, theme, budget);
            if graph.camera.zoom >= LABEL_ZOOM && scene.nodes.len() <= budget.label_limit {
                return;
            }
            graph.camera.zoom_at([600.0, 400.0], 1.15);
            settle_camera(graph);
        }
    }

    /// One frame's cost on the UI thread, in ms: what the view does before the scene
    /// (`prep`), the scene, the link paths and the label shaping. `zooming` gives the labels a
    /// new size every frame, as a wheel zoom does; GPUI's own line cache only keeps the last
    /// frame's layouts, keyed by size, so every label is shaped again then.
    #[derive(Default)]
    struct FrameCost {
        prep: f64,
        scene: f64,
        paths: f64,
        shape: f64,
        raster: f64,
        first: f64,
        nodes: usize,
        labels: usize,
        shaped: usize,
        rastered: usize,
    }

    /// Builds the GPUI paths `paint_scene` builds for `scene`: the lands' fills and outlines and
    /// every link batch (the CPU part of painting them; the GPU part is not timed).
    fn build_paths(scene: &Scene) {
        for land in &scene.lands {
            if land.fill.is_some() {
                let _ = land_path(land, Point::default());
            }
            if let Some(stroke) = land.stroke {
                let _ = edge_path(&land_outline(land, stroke), Point::default());
            }
        }
        for batch in &scene.edges {
            let _ = edge_path(batch, Point::default());
        }
        for cable in &scene.cables {
            let _ = cable_path(cable, Point::default());
            if !cable.fan.is_empty() {
                let _ = edge_shapes_path(&cable.fan, Point::default());
            }
        }
    }

    /// Mean ms to build `scene`'s paths over `rounds` runs.
    fn paths_cost(scene: &Scene, rounds: usize) -> f64 {
        let started = Instant::now();
        for _ in 0..rounds {
            build_paths(scene);
        }
        started.elapsed().as_secs_f64() * 1000.0 / rounds as f64
    }

    fn frame_cost(
        graph: &mut GraphState,
        notes: &[MemoryNote],
        theme: &crate::theme::Theme,
        text: Option<&(std::sync::Arc<dyn gpui::PlatformTextSystem>, gpui::FontId)>,
        budget: &Budget,
        zooming: bool,
    ) -> FrameCost {
        let rounds = 20;
        let mut cost = FrameCost::default();
        let mut seen = std::collections::HashSet::new();
        let mut atlas = std::collections::HashSet::new();
        let mut glyphs = Vec::new();
        let ms = |since: Instant| since.elapsed().as_secs_f64() * 1000.0 / f64::from(rounds);
        for round in 0..=rounds {
            if zooming {
                // A slow wheel zoom in: a new zoom, so a new label size, every frame.
                graph.camera.zoom_at([600.0, 400.0], 1.01);
                settle_camera(graph);
            }
            let started = Instant::now();
            // What `memory_graph_view` does every frame before the scene.
            let folders = graph.folders.clone();
            assert!(!folders.is_empty());
            let selected = graph.index_of(&notes[0].path);
            cost.prep += ms(started);
            let started = Instant::now();
            let scene = build_scene(graph, selected, theme, budget);
            cost.scene += ms(started);
            let started = Instant::now();
            build_paths(&scene);
            cost.paths += ms(started);
            cost.nodes = scene.nodes.len();
            cost.labels = scene.labels.len() + scene.folders.len();
            let started = Instant::now();
            if let Some((system, font)) = text {
                // `LabelLines`: a line shaped once is kept while it is used.
                for label in scene.labels.iter().chain(&scene.folders) {
                    let key = (
                        label.text.clone(),
                        label.size.to_bits(),
                        label.bold,
                        label.color.rgb_u32(),
                        label.color.a.to_bits(),
                    );
                    if !seen.insert(key) {
                        continue;
                    }
                    let runs = [gpui::FontRun {
                        len: label.text.len(),
                        font_id: *font,
                    }];
                    let layout = system.layout_line(&label.text, px(label.size), &runs);
                    assert!(layout.len == label.text.len());
                    cost.shaped += 1;
                    for run in &layout.runs {
                        for glyph in &run.glyphs {
                            let x = f32::from(glyph.position.x);
                            glyphs.push(gpui::RenderGlyphParams {
                                font_id: run.font_id,
                                glyph_id: glyph.id,
                                font_size: px(label.size),
                                subpixel_variant: point((x.fract() * 4.0) as u8, 0),
                                scale_factor: 1.0,
                                is_emoji: false,
                                subpixel_rendering: false,
                                dilation: 0,
                            });
                        }
                    }
                }
            }
            cost.shape += ms(started);
            // The glyph atlas keeps every glyph ever drawn, keyed by size: a new size rasterizes
            // each glyph again.
            let started = Instant::now();
            if let Some((system, _)) = text {
                for params in glyphs.drain(..) {
                    if atlas.contains(&params) {
                        continue;
                    }
                    if let Ok(bounds) = system.glyph_raster_bounds(&params)
                        && bounds.size.width.0 > 0
                    {
                        let _ = system.rasterize_glyph(&params, bounds);
                        cost.rastered += 1;
                    }
                    atlas.insert(params);
                }
            }
            cost.raster += ms(started);
            if round == 0 {
                // A warm-up frame, so the steady state is timed; it is reported as `first`
                // (it builds the cluster level and shapes every label).
                let first = (cost.prep + cost.scene + cost.paths + cost.shape + cost.raster)
                    * f64::from(rounds);
                cost = FrameCost {
                    first,
                    ..FrameCost::default()
                };
            }
        }
        cost.shaped /= rounds as usize;
        cost.rastered /= rounds as usize;
        cost
    }

    /// Frame cost on the UI thread for 300, 5,000, 25,000 and 50,000 notes under each hardware
    /// profile (Light, Medium, High, Max: `Budget::from_knobs`, and the profile's knobs on the
    /// graph so the physics follows its `graph_sim_node_cap`), on the overview, zoomed in until
    /// every name shows, and while zooming there. Prints one table, a row per size, profile and
    /// view. The plan's CPU gate: scene + paths + shape <= 6 ms at 50k, first frame <= 16 ms at
    /// Max. Run with
    /// `cargo test --release --manifest-path app/roomia-app/Cargo.toml graph_frame_cost -- --ignored --nocapture --test-threads=1`.
    #[test]
    #[ignore = "timing; run by hand in release"]
    fn graph_frame_cost() {
        let theme = crate::theme::Theme::default();
        let text = bench_text();
        if text.is_none() {
            println!("no font found: label shaping not timed");
        }
        let mut rows = Vec::new();
        for n in [300, 5_000, 25_000, 50_000] {
            let notes = synthetic_notes_worded(n, 7);
            for (profile, knobs, budget) in profiles() {
                let started = Instant::now();
                let mut graph = settled_with(&notes, Some(knobs));
                println!(
                    "{n} notes, {} links, {profile}: settled in {:.1} s",
                    graph.edges.len(),
                    started.elapsed().as_secs_f64()
                );
                let mut report = |what: &str, zoom: f32, cost: FrameCost| {
                    let work = cost.scene + cost.paths + cost.shape;
                    rows.push(vec![
                        n.to_string(),
                        profile.clone(),
                        what.to_owned(),
                        format!("{zoom:.2}"),
                        format!("{:.2}", cost.prep),
                        format!("{:.2}", cost.scene),
                        format!("{:.2}", cost.paths),
                        format!("{:.2}", cost.shape),
                        format!("{:.2}", cost.raster),
                        format!("{:.2}", cost.prep + work + cost.raster),
                        format!("{:.2}", cost.first),
                        cost.nodes.to_string(),
                        cost.labels.to_string(),
                        cost.shaped.to_string(),
                        cost.rastered.to_string(),
                        if work <= 6.0 { "ok" } else { "OVER" }.to_owned(),
                    ]);
                };
                let zoom = graph.camera.zoom;
                let cost = frame_cost(&mut graph, &notes, &theme, text.as_ref(), &budget, false);
                report("overview", zoom, cost);
                zoom_to_labels(&mut graph, &theme, &budget);
                let zoom = graph.camera.zoom;
                let cost = frame_cost(&mut graph, &notes, &theme, text.as_ref(), &budget, false);
                report("zoomed", zoom, cost);
                let cost = frame_cost(&mut graph, &notes, &theme, text.as_ref(), &budget, true);
                report("zooming", graph.camera.zoom, cost);
            }
        }
        print_table(
            "graph_frame_cost (ms per frame; total = prep + scene + paths + shape + raster; \
             first = the warm-up frame; gate: scene + paths + shape <= 6 ms)",
            3,
            &[
                "notes", "profile", "view", "zoom", "prep", "scene", "paths", "shape", "raster",
                "total", "first", "nodes", "labels", "shaped", "glyphs", "gate",
            ],
            &rows,
        );
    }

    /// The best of five batches' mean ms of `work` over `rounds` runs: a busy machine slows
    /// a batch, never speeds it up.
    fn mean_ms(rounds: usize, mut work: impl FnMut()) -> f64 {
        (0..5)
            .map(|_| {
                let started = Instant::now();
                for _ in 0..rounds {
                    work();
                }
                started.elapsed().as_secs_f64() * 1000.0 / rounds as f64
            })
            .fold(f64::MAX, f64::min)
    }

    /// The link, land and cable paths of `scene`, each timed on its own (ms): what
    /// `paint_scene` spends building the GPUI paths, which tessellates them.
    fn path_parts(scene: &Scene, rounds: usize) -> (f64, f64, f64) {
        let origin = Point::default();
        let edges = mean_ms(rounds, || {
            for batch in &scene.edges {
                let _ = edge_path(batch, origin);
            }
        });
        let lands = mean_ms(rounds, || {
            for land in &scene.lands {
                if land.fill.is_some() {
                    let _ = land_path(land, origin);
                }
                if let Some(stroke) = land.stroke {
                    let _ = edge_path(&land_outline(land, stroke), origin);
                }
            }
        });
        let cables = mean_ms(rounds, || {
            for cable in &scene.cables {
                let _ = cable_path(cable, origin);
                if !cable.fan.is_empty() {
                    let _ = edge_shapes_path(&cable.fan, origin);
                }
            }
        });
        (edges, lands, cables)
    }

    /// Label preparation of `scene`, in ms: shaping every distinct line cold (the first frame
    /// and every new zoom size), rasterizing its glyphs cold, and the warm per-frame lookup
    /// `paint_label` does (building the `LabelKey` and finding it in a map). The paint itself
    /// (quads, glyph quads) needs a window and is not here.
    fn label_parts(
        scene: &Scene,
        text: Option<&(std::sync::Arc<dyn gpui::PlatformTextSystem>, gpui::FontId)>,
        rounds: usize,
    ) -> (f64, f64, f64, usize) {
        let labels: Vec<&LabelDraw> = scene
            .folders
            .iter()
            .chain(&scene.labels)
            .chain(&scene.region_labels)
            .collect();
        let family = gpui::font(SharedString::from("Inter"));
        let key = |label: &LabelDraw| LabelKey {
            text: label.text.clone(),
            font: family.clone(),
            size: label.size.to_bits(),
            color: (label.color.rgb_u32(), label.color.a.to_bits()),
        };
        let mut kept: std::collections::HashMap<LabelKey, ()> = std::collections::HashMap::new();
        for label in &labels {
            kept.insert(key(label), ());
        }
        let warm = mean_ms(rounds, || {
            for label in &labels {
                assert!(kept.contains_key(&key(label)));
            }
        });
        let Some((system, font)) = text else {
            return (0.0, 0.0, warm, labels.len());
        };
        let started = Instant::now();
        let mut glyphs = Vec::new();
        for label in &labels {
            let runs = [gpui::FontRun {
                len: label.text.len(),
                font_id: *font,
            }];
            let layout = system.layout_line(&label.text, px(label.size), &runs);
            for run in &layout.runs {
                for glyph in &run.glyphs {
                    glyphs.push(gpui::RenderGlyphParams {
                        font_id: run.font_id,
                        glyph_id: glyph.id,
                        font_size: px(label.size),
                        subpixel_variant: point(
                            (f32::from(glyph.position.x).fract() * 4.0) as u8,
                            0,
                        ),
                        scale_factor: 1.0,
                        is_emoji: false,
                        subpixel_rendering: false,
                        dilation: 0,
                    });
                }
            }
        }
        let shape = started.elapsed().as_secs_f64() * 1000.0;
        let started = Instant::now();
        let mut seen = std::collections::HashSet::new();
        for params in glyphs {
            if !seen.insert(params.clone()) {
                continue;
            }
            if let Ok(bounds) = system.glyph_raster_bounds(&params)
                && bounds.size.width.0 > 0
            {
                let _ = system.rasterize_glyph(&params, bounds);
            }
        }
        let raster = started.elapsed().as_secs_f64() * 1000.0;
        (shape, raster, warm, labels.len())
    }

    /// Frame cost of the graph on about 2,000 notes, one headless table (no window, so GPU
    /// submission and `Window::paint_*` bookkeeping are not in it): per view, `build_scene`, the
    /// links', lands' and cables' path building (tessellation) and label preparation, timed
    /// separately. The vault is `realistic_vault(2000, 42)`; the profile is High.
    /// Run with
    /// `cargo test --release --manifest-path app/roomia-app/Cargo.toml frame_cost_2000_notes -- --ignored --nocapture --test-threads=1`.
    #[test]
    #[ignore = "timing; run by hand in release"]
    fn frame_cost_2000_notes() {
        let n = 2_000;
        let theme = crate::theme::Theme::default();
        let text = bench_text();
        let notes = realistic_vault(n, 42);
        let snapshot = Snapshot::new(
            std::path::PathBuf::from("/tmp/vault"),
            notes.clone(),
            false,
            Vec::new(),
            0,
        );
        let (_, knobs, high) = profiles()
            .into_iter()
            .find(|(name, ..)| name == "High")
            .unwrap();
        let prepared = PreparedGraph::build(&notes, &[], (0..notes.len()).collect(), 0);
        let mut graph = GraphState::default();
        // As the view sets it every frame: the theme's fisheye lens is on.
        graph.lens = Lens {
            d: theme.graph.lens,
        };
        graph.set_knobs(knobs);
        graph.apply(prepared);
        let (_, _, level) = apply_ui_cost(&graph, &snapshot);
        graph.map_level = Some(std::rc::Rc::new(level));
        graph.viewport.set(Viewport {
            origin: [0.0, 0.0],
            size: [1200.0, 800.0],
        });
        graph.show();
        let deadline = Instant::now() + Duration::from_secs(120);
        while graph.advance(Instant::now()) || graph.positions().is_empty() {
            assert!(Instant::now() < deadline, "the physics never settled");
            std::thread::sleep(Duration::from_millis(15));
        }
        graph.hide();
        graph.poll();
        graph.camera.fit();
        settle_camera(&mut graph);
        println!(
            "{n} notes, {} links, {} regions",
            graph.edges.len(),
            graph.map_level.as_ref().map_or(0, |m| m.map.regions.len())
        );

        let rounds = 30;
        let mut rows = Vec::new();
        let mut measure = |view: &str, graph: &GraphState, high: &Budget| {
            let scene_ms = mean_ms(rounds, || {
                let _ = build_scene(graph, None, &theme, high);
            });
            let scene = build_scene(graph, None, &theme, high);
            let (edges, lands, cables) = path_parts(&scene, rounds);
            let (shape, raster, warm, labels) = label_parts(&scene, text.as_ref(), rounds);
            let edge_count: usize = scene.edges.iter().map(|batch| batch.edges.len()).sum();
            let curved = scene
                .edges
                .iter()
                .flat_map(|batch| &batch.edges)
                .filter(|edge| edge.bow != 0.0)
                .count();
            let paths = edges + lands + cables;
            // A repaint that changes nothing: the kept scene found by its stamp, and its paths
            // cloned for the paint.
            let shared = Arc::new(theme.clone());
            let mut cache = SceneCache::default();
            let (kept, _) = cache.scene(graph, None, &shared, high);
            let held = kept.paths_at(Point::default());
            let key_ms = mean_ms(rounds * 10, || {
                let (_, reused) = cache.scene(graph, None, &shared, high);
                assert!(reused);
            });
            let clone_ms = mean_ms(rounds, || {
                for path in [&held.edges, &held.fans, &held.cables, &held.land_fills]
                    .into_iter()
                    .chain([&held.land_outlines])
                    .flatten()
                    .flatten()
                {
                    let copy = path.clone();
                    std::hint::black_box(&copy);
                }
            });
            rows.push(vec![
                view.to_owned(),
                format!("{scene_ms:.3}"),
                format!("{edges:.3}"),
                format!("{lands:.3}"),
                format!("{cables:.3}"),
                format!("{paths:.3}"),
                format!("{warm:.3}"),
                format!("{shape:.3}"),
                format!("{raster:.3}"),
                format!("{:.3}", scene_ms + paths + warm),
                format!("{:.3}", key_ms + clone_ms + warm),
                scene.nodes.len().to_string(),
                format!("{edge_count} ({curved} curved)"),
                scene.lands.len().to_string(),
                scene.cables.len().to_string(),
                labels.to_string(),
            ]);
        };

        // The Map level: the whole vault zoomed out.
        graph
            .camera
            .zoom_at([600.0, 400.0], (MAP_ZOOM * 0.5) / graph.camera.zoom);
        settle_camera(&mut graph);
        assert_eq!(graph.level(), Level::Map);
        measure("map", &graph, &high);
        graph.hover_region = Some(0);
        measure("map, region hovered", &graph, &high);
        graph.hover_region = None;
        // The Region level, as the overview and zoomed in until the names show.
        graph
            .camera
            .zoom_at([600.0, 400.0], 1.0 / graph.camera.zoom);
        settle_camera(&mut graph);
        assert_eq!(graph.level(), Level::Region);
        measure("region", &graph, &high);
        graph.hover = (0..graph.len()).max_by_key(|&index| graph.neighbours[index].len());
        measure("region, node hovered", &graph, &high);
        graph.hover = None;
        // Where the region scene's time goes: no curved links, no links, no names.
        for (what, variant) in [
            (
                "region, straight links",
                Budget {
                    curved_edge_limit: 0,
                    ..high
                },
            ),
            (
                "region, no links",
                Budget {
                    edge_limit: 0,
                    ..high
                },
            ),
            (
                "region, no names",
                Budget {
                    label_limit: 0,
                    ..high
                },
            ),
        ] {
            measure(what, &graph, &variant);
        }
        zoom_to_labels(&mut graph, &theme, &high);
        measure("region, zoomed to names", &graph, &high);
        print_table(
            "frame_cost_2000_notes (ms per frame, High profile, 1200x800; paths = links + lands + \
             cables; names warm = LabelKey lookup per frame; shape and glyphs = cold, once per size; \
             repaint = the same frame when nothing changed: stamp compare + path clones + names \
             warm)",
            1,
            &[
                "view",
                "scene",
                "link paths",
                "land paths",
                "cable paths",
                "paths",
                "names warm",
                "shape",
                "glyphs",
                "frame",
                "repaint",
                "nodes",
                "links",
                "lands",
                "cables",
                "names",
            ],
            &rows,
        );
    }

    /// CPU cost of `build_scene` alone on about 2,000 notes (`realistic_vault(2000, 42)`) under
    /// each hardware profile (Light, Medium, High, Max: the profile's knobs go on the graph, its
    /// `Budget::from_knobs` builds the scenes), at the Map level, the Region level and zoomed in
    /// until the names show. One table, a row per profile and view; no paths, text or GPU
    /// (`frame_cost_2000_notes` has the parts at High). Run with
    /// `cargo test --release --manifest-path app/roomia-app/Cargo.toml profile_scene_cost_2000_notes -- --ignored --nocapture --test-threads=1`.
    #[test]
    #[ignore = "timing; run by hand in release"]
    fn profile_scene_cost_2000_notes() {
        let n = 2_000;
        let theme = crate::theme::Theme::default();
        let notes = realistic_vault(n, 42);
        let snapshot = Snapshot::new(
            std::path::PathBuf::from("/tmp/vault"),
            notes.clone(),
            false,
            Vec::new(),
            0,
        );
        let rounds = 30;
        let mut rows = Vec::new();
        for (profile, knobs, budget) in profiles() {
            let prepared = PreparedGraph::build(&notes, &[], (0..notes.len()).collect(), 0);
            let mut graph = GraphState::default();
            graph.lens = Lens {
                d: theme.graph.lens,
            };
            graph.set_knobs(knobs);
            graph.apply(prepared);
            let (_, _, level) = apply_ui_cost(&graph, &snapshot);
            graph.map_level = Some(std::rc::Rc::new(level));
            graph.viewport.set(Viewport {
                origin: [0.0, 0.0],
                size: [1200.0, 800.0],
            });
            graph.show();
            let deadline = Instant::now() + Duration::from_secs(120);
            while graph.advance(Instant::now()) || graph.positions().is_empty() {
                assert!(
                    Instant::now() < deadline,
                    "{profile}: physics never settled"
                );
                std::thread::sleep(Duration::from_millis(15));
            }
            graph.hide();
            graph.poll();
            graph.camera.fit();
            settle_camera(&mut graph);

            let mut measure = |view: &str, graph: &GraphState| {
                let scene_ms = mean_ms(rounds, || {
                    let _ = build_scene(graph, None, &theme, &budget);
                });
                let scene = build_scene(graph, None, &theme, &budget);
                let (nodes, labels, edges) = drawn_counts(&scene);
                rows.push(vec![
                    profile.clone(),
                    view.to_owned(),
                    format!("{:.2}", graph.camera.zoom),
                    format!("{scene_ms:.3}"),
                    nodes.to_string(),
                    edges.to_string(),
                    scene.lands.len().to_string(),
                    labels.to_string(),
                ]);
            };

            graph
                .camera
                .zoom_at([600.0, 400.0], (MAP_ZOOM * 0.5) / graph.camera.zoom);
            settle_camera(&mut graph);
            assert_eq!(graph.level(), Level::Map);
            measure("map", &graph);
            graph
                .camera
                .zoom_at([600.0, 400.0], 1.0 / graph.camera.zoom);
            settle_camera(&mut graph);
            assert_eq!(graph.level(), Level::Region);
            measure("region", &graph);
            zoom_to_labels(&mut graph, &theme, &budget);
            measure("region, zoomed to names", &graph);
        }
        print_table(
            "profile_scene_cost_2000_notes (ms per build_scene, best of 5 batches, 1200x800)",
            2,
            &[
                "profile", "view", "zoom", "scene", "nodes", "links", "lands", "names",
            ],
            &rows,
        );
    }

    #[test]
    fn hidden_nodes_and_edges_are_skipped_and_hover_shows_hidden_neighbor_count() {
        let mk = |path: &str, body: &str| MemoryNote {
            path: path.into(),
            note: Note::parse(&format!("---\nsummary: {path}\n---\n{body}")),
            state: Staleness::Fresh,
        };
        let notes = vec![
            mk("files/a.md", "Links [[files/b]]"),
            mk("files/b.md", "Target"),
            mk("sessions/2026-12-08-s1.md", "Links [[files/a]]"),
            mk("sessions/2026-12-08-s2.md", "Links [[files/a]]"),
        ];
        let mut graph = settled(&notes);
        let theme = crate::theme::Theme::default();
        let b = budget(Density::High);

        // Hide the two session notes (indices 2 and 3).
        graph.set_visible_mask(vec![true, true, false, false]);
        let scene = build_scene(&graph, None, &theme, &b);
        assert_eq!(scene.nodes.len(), 2, "only visible nodes are drawn");
        let edge_count: usize = scene.edges.iter().map(|batch| batch.edges.len()).sum();
        assert_eq!(edge_count, 1, "edges to hidden nodes are not drawn");

        // Hover node 0 (files/a.md), which has 2 hidden session neighbors.
        graph.hover = Some(0);
        let hovered_scene = build_scene(&graph, None, &theme, &b);
        let hovered_label = hovered_scene
            .labels
            .iter()
            .find(|label| label.bold)
            .expect("hovered node has a bold label");
        assert!(
            hovered_label.text.ends_with(" (+2 hidden)"),
            "expected (+2 hidden) suffix, got: {}",
            hovered_label.text
        );

        // Hover node 1 (files/b.md), which has 0 hidden neighbors: no suffix.
        graph.hover = Some(1);
        let clean_scene = build_scene(&graph, None, &theme, &b);
        let clean_label = clean_scene
            .labels
            .iter()
            .find(|label| label.bold)
            .expect("hovered node has a bold label");
        assert!(
            !clean_label.text.contains("hidden"),
            "unexpected hidden suffix: {}",
            clean_label.text
        );
    }

    #[test]
    fn large_region_renders_subregion_lands_hover_and_drills_in_on_click() {
        let theme = crate::theme::Theme::default();
        let high = budget(Density::High);
        let n_large = crate::state::graph_map::SUBREGION_MIN + 20;
        let clusters = 6usize;
        let per_cluster = n_large / clusters;
        let mut notes = Vec::with_capacity(n_large + 2);
        for i in 0..n_large {
            let c = (i / per_cluster).min(clusters - 1);
            let head = c * per_cluster;
            let body = if i > head {
                format!("[[files/n{head}]] [[files/n{}]]", i - 1)
            } else if c > 0 {
                format!("[[files/n{}]] [[decisions/d0]]", (c - 1) * per_cluster)
            } else {
                "[[decisions/d0]]".to_owned()
            };
            notes.push(MemoryNote {
                path: format!("files/n{i}.md"),
                note: Note::parse(&format!("---\nsummary: item {i}\n---\n{body}\n")),
                state: Staleness::Fresh,
            });
        }
        notes.push(MemoryNote {
            path: "decisions/d0.md".into(),
            note: Note::parse("---\nsummary: root decision\n---\n"),
            state: Staleness::Fresh,
        });

        let mut graph = placed(&notes);
        caught_up(&mut graph);
        attach_map(&mut graph);

        let files_id = graph.map().unwrap().region("files").unwrap();
        assert!(graph.open_region(files_id));
        settle_camera(&mut graph);
        assert!(graph.is_subregion_map());

        // Inside the large region (`sub: None`): renders nested sub-region lands and labels,
        // no per-note edges or note labels.
        let sub_map = graph.region().unwrap().sub_map.clone().unwrap();
        assert!(sub_map.regions.len() >= 2, "expected multiple sub-regions");
        let scene = build_scene(&graph, None, &theme, &high);
        assert_eq!(scene.lands.len(), sub_map.regions.len());
        assert!(!scene.region_labels.is_empty());
        assert!(scene.labels.is_empty());

        // Hovering a sub-region highlights it with a stroke and dims other sub-regions.
        let target_sub = 0u8;
        let core = sub_map.regions[target_sub as usize].core;
        let screen_core = graph.to_screen(core);
        assert!(graph.hover_at(screen_core));
        assert_eq!((graph.hover, graph.hover_region), (None, Some(target_sub)));
        let hovered_scene = build_scene(&graph, None, &theme, &high);
        let hovered_land = hovered_scene
            .lands
            .iter()
            .find(|l| l.region == target_sub)
            .expect("hovered sub-region land drawn");
        assert!(hovered_land.fill.is_some());
        assert!(hovered_land.stroke.unwrap().a > LAND_COAST_ALPHA);
        for other in hovered_scene
            .lands
            .iter()
            .filter(|l| l.region != target_sub)
        {
            assert!(other.fill.unwrap().a <= theme.graph.land_fill_alpha + 1e-6);
            let calm_other = scene
                .lands
                .iter()
                .find(|l| l.region == other.region)
                .unwrap();
            assert!(other.stroke.unwrap().a < calm_other.stroke.unwrap().a);
        }

        // Clicking the sub-region drills into `sub: Some(target_sub)` and switches to note view.
        assert!(graph.click_map(screen_core));
        assert_eq!(graph.region().unwrap().sub, Some(target_sub));
        assert!(!graph.is_subregion_map());
        let sub_scene = build_scene(&graph, None, &theme, &high);
        assert!(sub_scene.lands.is_empty());
        assert!(sub_scene.region_labels.is_empty());
        assert!(!sub_scene.nodes.is_empty());
    }

    /// `build_scene` timed over `rounds` frames; returns the mean ms and the last scene.
    fn scene_cost(
        graph: &GraphState,
        theme: &crate::theme::Theme,
        budget: &Budget,
        rounds: usize,
    ) -> (f64, Scene) {
        let mut total = Duration::ZERO;
        let mut last = Scene::default();
        for _ in 0..rounds {
            let started = Instant::now();
            last = build_scene(graph, None, theme, budget);
            total += started.elapsed();
        }
        (total.as_secs_f64() * 1000.0 / rounds as f64, last)
    }

    /// What a scene drew, for the bench's report line.
    fn drawn_counts(scene: &Scene) -> (usize, usize, usize) {
        (
            scene.nodes.len(),
            scene.labels.len() + scene.folders.len(),
            scene.edges.iter().map(|batch| batch.edges.len()).sum(),
        )
    }

    /// What the view's `prepare_map_level` costs the UI thread on every apply: the real
    /// `memory_graph::card_notes` and the `MapLevel` built from them. Returns the two times in
    /// ms and the level.
    fn apply_ui_cost(graph: &GraphState, snapshot: &Snapshot) -> (f64, f64, MapLevel) {
        let started = Instant::now();
        let cards = card_notes(snapshot, graph);
        let cards_ms = started.elapsed().as_secs_f64() * 1000.0;
        let started = Instant::now();
        let info = graph.whole_info();
        let map = graph.map().cloned().expect("the graph has a map");
        let map_notes: Vec<map_level::MapNote> = cards
            .iter()
            .enumerate()
            .map(|(index, note)| map_level::MapNote {
                folder: &note.folder,
                // FNV-1a over the key, as `memory_graph::key_hash`.
                salt: note.key.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
                    (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
                }),
                rank: note.rank,
                score: note.score,
                faded: info[index].faded,
            })
            .collect();
        let level = MapLevel::build_visible(
            map,
            &map_notes,
            graph.whole_visible_mask(),
            (graph.build_id(), 0),
            graph.filter_rev(),
        );
        (cards_ms, started.elapsed().as_secs_f64() * 1000.0, level)
    }

    /// T54 scale check on a realistic vault (the folder skew and hub links of
    /// `memory::tests::realistic_vault`), at 5,000, 25,000 and 50,000 notes under each hardware
    /// profile (Light, Medium, High, Max; the profile's knobs go on the graph, its
    /// `Budget::from_knobs` builds the scenes). Per size and profile: prepare and apply, the
    /// biome map, the per-apply UI cost (`card_notes` + `MapLevel`), `Space::build` +
    /// `Clusters::build`, time to the first Region-level frame, and scene + paths at the Map and
    /// Region levels. One table. The plan's CPU gate: a frame (scene + paths) <= 6 ms and the
    /// per-apply UI cost <= 8 ms at 50k. Run with
    /// `cargo test --release --manifest-path app/roomia-app/Cargo.toml t54_scale_check_5k_and_50k -- --ignored --nocapture --test-threads=1`.
    #[test]
    #[ignore = "timing; run by hand in release"]
    fn t54_scale_check_5k_and_50k() {
        let theme = crate::theme::Theme::default();
        let mut rows = Vec::new();
        let mut sim_line = String::new();
        for n in [5_000usize, 25_000, 50_000] {
            let notes = realistic_vault(n, 42);
            let snapshot = Snapshot::new(
                std::path::PathBuf::from("/tmp/vault"),
                notes.clone(),
                false,
                Vec::new(),
                0,
            );
            for (profile, knobs, high) in profiles() {
                let started = Instant::now();
                let prepared = PreparedGraph::build(&notes, &[], (0..notes.len()).collect(), 0);
                let prepare_ms = started.elapsed().as_secs_f64() * 1000.0;
                let mut graph = GraphState::default();
                graph.lens = Lens::OFF;
                graph.set_knobs(knobs);
                let started = Instant::now();
                graph.apply(prepared);
                let apply_ms = started.elapsed().as_secs_f64() * 1000.0;

                // The biome map on its own (the GraphJob builds it, off the UI thread).
                let map_notes: Vec<map_level::MapNote> = (0..graph.len())
                    .map(|i| map_level::MapNote {
                        folder: graph.info[i].folder.as_ref(),
                        salt: i as u64,
                        rank: graph.importance.rank_of(i),
                        score: graph.importance.score_of(i),
                        faded: graph.info[i].faded,
                    })
                    .collect();
                let started = Instant::now();
                let input = map_level::map_input(0, &map_notes);
                let _biome = crate::state::graph_map::build(&input);
                let biome_ms = started.elapsed().as_secs_f64() * 1000.0;
                drop(map_notes);
                // What the UI thread pays per apply: `card_notes` and the Map level.
                let (cards_ms, level_ms, level) = apply_ui_cost(&graph, &snapshot);
                graph.map_level = Some(std::rc::Rc::new(level));

                // Time to the first Region-level frame: physics publishes, the camera fits and
                // zooms in, one scene builds.
                graph.viewport.set(Viewport {
                    origin: [0.0, 0.0],
                    size: [1200.0, 800.0],
                });
                let started = Instant::now();
                graph.show();
                let deadline = started + Duration::from_secs(180);
                while graph.positions().is_empty() {
                    assert!(Instant::now() < deadline, "{n}: physics never published");
                    graph.advance(Instant::now());
                    std::thread::sleep(Duration::from_millis(5));
                }
                graph.hide();
                graph.poll();
                graph.camera.fit();
                settle_camera(&mut graph);
                graph
                    .camera
                    .zoom_at([600.0, 400.0], 1.0 / graph.camera.zoom.max(0.01));
                settle_camera(&mut graph);
                assert_eq!(graph.level(), Level::Region);
                let first = build_scene(&graph, None, &theme, &high);
                let first_frame_ms = started.elapsed().as_secs_f64() * 1000.0;
                assert!(!first.nodes.is_empty(), "{n} {profile}: empty first frame");
                // A profile whose physics runs at this size (n within `sim_node_cap`) first waits for
                // the thread to publish, which is no frame cost; the bound is for the skipped ones.
                if n >= 50_000 && n > high.sim_node_cap {
                    assert!(
                        first_frame_ms < 1_000.0,
                        "first Region-level frame {first_frame_ms:.1} ms at {n} ({profile})"
                    );
                }

                // Steady-state frames: the whole vault at the Map level, then zoomed in.
                graph
                    .camera
                    .zoom_at([600.0, 400.0], (MAP_ZOOM * 0.5) / graph.camera.zoom);
                settle_camera(&mut graph);
                assert_eq!(graph.level(), Level::Map);
                let (map_ms, map_scene) = scene_cost(&graph, &theme, &high, 10);
                let map_paths_ms = paths_cost(&map_scene, 10);
                graph
                    .camera
                    .zoom_at([600.0, 400.0], 1.0 / graph.camera.zoom);
                settle_camera(&mut graph);
                assert_eq!(graph.level(), Level::Region);
                let (region_ms, region_scene) = scene_cost(&graph, &theme, &high, 10);
                let region_paths_ms = paths_cost(&region_scene, 10);
                let (region_nodes, _, region_edges) = drawn_counts(&region_scene);

                // What the UI thread pays when the positions change: the position index and the
                // clusters of the level this view draws (as `scene_cost`'s scene picked it).
                let cell = (1200.0 * 800.0 / high.point_cells).sqrt().max(3.0);
                let cluster_level = (cell / graph.camera.zoom).log2().ceil() as i32;
                let rounds = 5;
                let started = Instant::now();
                for _ in 0..rounds {
                    graph.rebuild_space();
                    let _ = graph.clusters(cluster_level);
                }
                let space_ms = started.elapsed().as_secs_f64() * 1000.0 / f64::from(rounds);

                let map_total = map_ms + map_paths_ms;
                let region_total = region_ms + region_paths_ms;
                let ui_ms = cards_ms + level_ms;
                rows.push(vec![
                    n.to_string(),
                    profile.clone(),
                    format!("{prepare_ms:.1}"),
                    format!("{apply_ms:.1}"),
                    format!("{biome_ms:.1}"),
                    format!("{cards_ms:.2}"),
                    format!("{level_ms:.2}"),
                    format!("{ui_ms:.2}"),
                    format!("{space_ms:.2}"),
                    format!("{first_frame_ms:.1}"),
                    format!("{map_ms:.2}"),
                    format!("{map_paths_ms:.2}"),
                    format!("{map_total:.2}"),
                    format!("{region_ms:.2}"),
                    format!("{region_paths_ms:.2}"),
                    format!("{region_total:.2}"),
                    region_nodes.to_string(),
                    region_edges.to_string(),
                    if map_total.max(region_total) <= 6.0 && ui_ms <= 8.0 {
                        "ok"
                    } else {
                        "OVER"
                    }
                    .to_owned(),
                ]);
                println!("{n} notes, {} links, {profile}: done", graph.edges.len());
                if n == 5_000 && profile == "High" {
                    let mut sim = GraphSim::new(graph.input(), 1, Params::for_nodes(n));
                    let started = Instant::now();
                    for _ in 0..120 {
                        sim.step();
                    }
                    sim_line = format!(
                        "sim_step at {n} notes: {:.3} ms/step (`sim_step_cost` has the other sizes)",
                        started.elapsed().as_secs_f64() * 1000.0 / 120.0
                    );
                }
            }
        }
        print_table(
            "t54_scale_check_5k_and_50k (ms; apply UI = card_notes + MapLevel; Space+Clus = \
             Space::build + Clusters::build; first = wall time to the first Region frame, \
             including the wait for physics to publish; gate: frame <= 6 and apply UI <= 8)",
            2,
            &[
                "notes",
                "profile",
                "prepare",
                "apply",
                "biome",
                "card_notes",
                "MapLevel",
                "apply UI",
                "Space+Clus",
                "first",
                "Map scene",
                "Map paths",
                "Map total",
                "Reg scene",
                "Reg paths",
                "Reg total",
                "Reg nodes",
                "Reg edges",
                "gate",
            ],
            &rows,
        );
        println!("{sim_line}");
    }

    /// T54 map-level scale check: one million notes as map entries only (folder, salt,
    /// rank, score — no `MemoryNote` bodies) through the importance weights, the biome
    /// map, the Map level's dots and one Map-level scene. Run with
    /// `cargo test --release --manifest-path app/roomia-app/Cargo.toml t54_scale_check_1m_map_level -- --ignored --nocapture`.
    #[test]
    #[ignore = "timing; run by hand in release"]
    fn t54_scale_check_1m_map_level() {
        let n = 1_000_000usize;
        let theme = crate::theme::Theme::default();
        let started = Instant::now();
        let folders = realistic_folders(n, 7);
        // Importance-like scores per folder (type weight plus link heat folded in); the
        // rank is the index order, which is all the dots' ordering needs.
        let score_of = |folder: usize| match REALISTIC_MIX[folder].0 {
            "concepts" | "decisions" => 1.7,
            "rules" | "traps" => 1.5,
            "open" => 1.2,
            "files" => 0.9,
            "other" => 0.8,
            "sessions" => 0.5,
            _ => 0.4,
        };
        let notes: Vec<map_level::MapNote> = (0..n)
            .map(|i| {
                let folder = folders[i];
                let hash = (i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                map_level::MapNote {
                    folder: REALISTIC_MIX[folder].0,
                    salt: hash,
                    rank: i as u32,
                    score: score_of(folder) + ((hash >> 40) as f32) * (1.0 / 16_777_216.0),
                    faded: i % 211 == 0,
                }
            })
            .collect();
        let entries_ms = started.elapsed().as_secs_f64() * 1000.0;
        let started = Instant::now();
        let input = map_level::map_input(7, &notes);
        let map = std::sync::Arc::new(crate::state::graph_map::build(&input));
        let map_ms = started.elapsed().as_secs_f64() * 1000.0;
        let started = Instant::now();
        let level = MapLevel::build(map, &notes, (1, 7));
        let level_ms = started.elapsed().as_secs_f64() * 1000.0;
        let view = map_view(&level, 1.0);
        let kept: usize = level.regions.iter().map(|region| region.dots.len()).sum();
        println!(
            "1M map entries in {entries_ms:.1} ms (UI thread, per apply), biome map {map_ms:.1} ms \
             (background), MapLevel {level_ms:.1} ms (UI thread, per apply; {kept} dots kept)"
        );
        let mut rows = Vec::new();
        for (profile, _, budget) in profiles() {
            let started = Instant::now();
            let scene = build_map_scene(&level, &view, None, &theme, &budget);
            let scene_ms = started.elapsed().as_secs_f64() * 1000.0;
            let paths_ms = paths_cost(&scene, 10);
            if profile == "High" {
                assert!(
                    scene_ms < 4.0,
                    "Map-level scene {scene_ms:.2} ms at 1M notes"
                );
            }
            rows.push(vec![
                profile,
                format!("{scene_ms:.2}"),
                format!("{paths_ms:.2}"),
                format!("{:.2}", scene_ms + paths_ms),
                scene.lands.len().to_string(),
                scene.nodes.len().to_string(),
                scene.region_labels.len().to_string(),
            ]);
        }
        print_table(
            "t54_scale_check_1m_map_level (ms; one Map scene of 1M notes per profile)",
            1,
            &[
                "profile",
                "scene",
                "paths",
                "total",
                "lands",
                "dots drawn",
                "names",
            ],
            &rows,
        );
    }
}
