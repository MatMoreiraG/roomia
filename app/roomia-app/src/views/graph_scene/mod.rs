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
    Bounds, BoxShadow, ContentMask, Corners, FillOptions, FillRule, FontWeight, Image, ImageFormat,
    PathBuilder, PathStyle, Pixels, Point, PointShape, PointSprite, RenderImage, SharedString,
    TextAlign, Window, fill, linear_color_stop, point, px, radial_gradient, size,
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
/// The High-density point limit, kept for the sidebar card, which has its own fixed budget.
pub(super) const POINT_LIMIT: usize = 4_000;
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

mod build;
mod cache;
mod flight;
mod map;
mod paint;
mod paths;
mod shape_edges;
mod shape_labels;
mod shape_pick;
mod shape_points;
mod shape_scene;
mod streets;
#[cfg(test)]
mod tests;
mod timing;

use build::*;
pub(super) use cache::*;
pub(super) use map::*;
pub(super) use paint::*;
pub(super) use paths::*;
pub(super) use timing::*;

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
#[derive(Clone, Debug)]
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

#[derive(Clone, Debug)]
struct NodeDraw {
    at: Vec2,
    radius: f32,
    fill: Color,
    ring: Color,
    ring_width: f32,
    glow: Option<Color>,
    shadow: Option<Color>,
}

#[derive(Clone, Debug)]
struct LabelDraw {
    text: SharedString,
    /// Top centre.
    at: Vec2,
    color: Color,
    size: f32,
    bold: bool,
    backing: Option<Color>,
}

/// A soft disc of light: behind a folder's notes, or one of the Galaxy's glows.
#[derive(Clone, Debug)]
struct Halo {
    at: Vec2,
    radius: f32,
    color: Color,
}

/// The backdrop of the 3D shape view: a radial gradient from the clear centre to `edge` in the
/// corners, with faint stars over it.
#[derive(Debug)]
struct SkyDraw {
    edge: Color,
    star: Color,
}

/// One region's land at the Map level: its coast rings on screen, outlined (and softly tinted on
/// hover; dots provide the interior colour).
#[derive(Debug)]
pub(super) struct LandDraw {
    /// The region id in the map (read by the tests; the region click of T51 will need it).
    region: u8,
    /// Closed rings in pixels; holes run the other way, so a non-zero fill leaves them open.
    contours: Rings,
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
    /// Shape view only: the backdrop, under everything else.
    sky: Option<SkyDraw>,
    /// The Galaxy's two core glows, then the glows along its arms.
    core_glows: Vec<Halo>,
    arm_glows: Vec<Halo>,
    /// Map level only: the lands, under everything else.
    lands: Vec<LandDraw>,
    halos: Vec<Halo>,
    folders: Vec<LabelDraw>,
    edges: Vec<EdgeBatch>,
    cables: Vec<CableDraw>,
    decorative: Rc<Vec<NodeDraw>>,
    planes: Option<flight::PlaneLayer>,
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
            && (Rc::ptr_eq(&self.contours, &other.contours) || self.contours == other.contours)
    }
}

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
