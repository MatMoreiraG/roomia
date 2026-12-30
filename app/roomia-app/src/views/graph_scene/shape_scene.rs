//! The 3D shape view: the whole shape as faint dots with the vault's notes lit on it, their real
//! links and the region names, made into the same [`Scene`] the 2D graph paints.
//!
//! The view is driven by the graph's 2D [`Camera`](crate::state::graph_sim::Camera), so pan, fling,
//! smooth zoom and fitting behave as in the 2D graph. Its world is the shape at zoom 1, in pixels
//! from the viewport's centre.

use super::shape_edges::shape_edges;
use super::shape_labels::{LabelSizes, LabelTarget, SelectedNote, place_shape_labels};
use super::shape_pick::{pick_note, pick_region};
use super::shape_points::{LitNote, PointBudget, ShapePoints, project_shape_points};
use super::*;
use crate::state::{
    graph_camera::{CameraProjection, GraphCamera},
    graph_prepare::ShapeBuffer,
};

/// Strength of the dot's glow for this top share of the notes, by importance.
const GLOW_WEIGHT: f32 = 0.955;
/// Opacity of the backing behind a label.
const BACKING_ALPHA: f32 = 0.85;

/// Everything a shape frame is made from.
#[derive(PartialEq)]
struct ShapeKey {
    camera: GraphCamera,
    viewport: Vec2,
    selected: Option<usize>,
    hover: Option<usize>,
    hover_region: Option<u8>,
    build: u64,
    filter_rev: u64,
    budget: Budget,
}

/// The last shape frame: its scene and paths are painted again while nothing changes, and the
/// pointer is tested against its points.
pub(super) struct ShapeKept {
    key: ShapeKey,
    buffer: Arc<ShapeBuffer>,
    theme: Arc<crate::theme::Theme>,
    pub(super) scene: Rc<Scene>,
    points: ShapePoints,
    projection: CameraProjection,
}

/// The shape camera that shows what the graph's 2D camera looks at.
fn shape_camera(graph: &GraphState, buffer: &ShapeBuffer) -> GraphCamera {
    let view = graph.camera;
    GraphCamera {
        zoom: view.zoom,
        x: -view.center[0] * view.zoom,
        y: -view.center[1] * view.zoom,
        ..GraphCamera::overview(buffer.shape)
    }
}

/// How much a note matters among its vault's, `1.0` for the most important.
fn weight(buffer: &ShapeBuffer, node: usize) -> f32 {
    let rank = buffer
        .note(node)
        .map_or(0, |note| note.importance_rank as usize);
    1.0 - rank as f32 / buffer.notes.len().max(1) as f32
}

/// The drawn radius of a note's dot, in pixels.
fn note_radius(buffer: &ShapeBuffer, node: usize, projection: &CameraProjection, zoom: f32) -> f32 {
    let perspective = buffer
        .note(node)
        .map_or(1.0, |note| projection.project(note.position).perspective);
    ((1.6 + 1.8 * weight(buffer, node)) * perspective * zoom.sqrt()).clamp(1.6, 14.0)
}

fn dot(at: Vec2, radius: f32, fill: Color) -> NodeDraw {
    NodeDraw {
        at,
        radius,
        fill,
        ring: fill.alpha(0.0),
        ring_width: 0.0,
        glow: None,
        shadow: None,
    }
}

impl SceneCache {
    /// The scene of the shape view, or `None` until the graph's shape buffer is prepared.
    pub(in crate::views) fn shape_scene(
        &mut self,
        graph: &GraphState,
        selected: Option<usize>,
        theme: &Arc<crate::theme::Theme>,
        budget: &Budget,
    ) -> Option<Rc<Scene>> {
        let buffer = graph.shape_buffer()?;
        let key = ShapeKey {
            camera: shape_camera(graph, buffer),
            viewport: graph.camera.viewport,
            selected,
            hover: graph.hover,
            hover_region: graph.hover_region,
            build: graph.build_id(),
            filter_rev: graph.filter_rev(),
            budget: *budget,
        };
        if let Some(kept) = &self.shape
            && kept.key == key
            && Arc::ptr_eq(&kept.buffer, buffer)
            && Arc::ptr_eq(&kept.theme, theme)
        {
            return Some(kept.scene.clone());
        }
        let projection = key.camera.projection(buffer.shape, key.viewport);
        let (scene, points) = build_shape_scene(buffer, &projection, &key, graph, theme);
        let scene = Rc::new(scene);
        self.shape = Some(ShapeKept {
            key,
            buffer: buffer.clone(),
            theme: theme.clone(),
            scene: scene.clone(),
            points,
            projection,
        });
        Some(scene)
    }

    /// The note under `at` (pixels from the graph's top left) in the last shape frame.
    pub(in crate::views) fn shape_note_at(&self, at: Vec2) -> Option<usize> {
        let kept = self.shape.as_ref()?;
        pick_note(&kept.points, at, |node| {
            note_radius(&kept.buffer, node, &kept.projection, kept.key.camera.zoom)
        })
    }

    /// Where the last shape frame drew note `node`.
    pub(in crate::views) fn shape_note_point(&self, node: usize) -> Option<Vec2> {
        let points = &self.shape.as_ref()?.points;
        let note = points.notes.iter().find(|note| note.node == node)?;
        Some(note.point.screen())
    }

    /// The region under `at` in the last shape frame.
    pub(in crate::views) fn shape_region_at(&self, at: Vec2) -> Option<u8> {
        pick_region(&self.shape.as_ref()?.points, at)
    }

    /// The name and note count of region `id` of the last shape frame.
    pub(in crate::views) fn shape_region(&self, id: u8) -> Option<(&str, usize)> {
        let region = self.shape.as_ref()?.buffer.regions().get(id as usize)?;
        Some((&region.label, region.note_count))
    }
}

fn build_shape_scene(
    buffer: &ShapeBuffer,
    projection: &CameraProjection,
    key: &ShapeKey,
    graph: &GraphState,
    theme: &crate::theme::Theme,
) -> (Scene, ShapePoints) {
    let c = &theme.colors;
    let budget = &key.budget;
    let zoom = key.camera.zoom;
    let mut points = project_shape_points(
        buffer,
        projection,
        &graph.visible_mask,
        PointBudget::from_budget(budget),
    );
    // The hovered note, else the selected one: emphasised, named and drawn with all its links.
    let focus = key.hover.or(key.selected);
    // It keeps its dot even when the note budget left it out.
    if let Some(node) = focus
        && !points.notes.iter().any(|note| note.node == node)
        && graph.is_visible(node)
        && let Some(note) = buffer.note(node)
    {
        let point = projection.project(note.position);
        if projection.is_visible(point) {
            points.notes.push(LitNote { node, point });
        }
    }

    // A region's folder has the legend's colour; an empty vault has only the shape's names.
    let region_keys: Vec<&str> = buffer
        .regions()
        .iter()
        .map(|region| region.folder_key.as_deref().unwrap_or(&region.label))
        .collect();
    let lands = if graph.lands.keys().next().is_some() {
        c.land_colors(graph.lands.keys())
    } else {
        c.land_colors(region_keys.iter().copied())
    };
    let region_colors: Vec<Color> = region_keys.iter().map(|key| lands.get(key)).collect();
    let note_color = |node: usize| {
        graph
            .info
            .get(node)
            .map_or(c.neutral, |info| lands.get(&info.folder))
    };

    let mut nodes = Vec::with_capacity(points.decorative.len() + points.notes.len());
    let dot_radius = (projection.scale / 265.0).clamp(0.65, 1.8) * 0.9;
    for decorative in &points.decorative {
        let point = decorative.point;
        let mut alpha = (0.34 + 0.22 * point.depth).clamp(0.14, 0.6);
        let color = match decorative.region {
            Some(region) => {
                if key.hover_region == Some(region) {
                    alpha = (alpha * 1.8).min(0.95);
                }
                region_colors
                    .get(region as usize)
                    .copied()
                    .unwrap_or(c.faint)
            }
            None => c.faint,
        };
        nodes.push(dot(
            point.screen(),
            dot_radius * point.perspective,
            color.alpha(alpha),
        ));
    }

    let linked: &[usize] = focus
        .and_then(|node| graph.neighbours.get(node))
        .map_or(&[], Vec::as_slice);
    let mut glows = budget.shadow_limit;
    let mut top = None;
    // Least important first, so the important notes end on top; the focus after them all.
    for note in points.notes.iter().rev() {
        let node = note.node;
        let focused = focus == Some(node);
        let strong = focused || linked.binary_search(&node).is_ok();
        let color = note_color(node);
        let mut alpha = (0.78 + 0.35 * note.point.depth).clamp(0.35, 1.0);
        if graph.info.get(node).is_some_and(|info| info.faded) && !strong {
            alpha *= 0.45;
        }
        let mut radius = note_radius(buffer, node, projection, zoom);
        if strong {
            radius = radius.max(3.0);
        }
        let mut draw = dot(note.point.screen(), radius, color.alpha(alpha));
        if (strong || weight(buffer, node) > GLOW_WEIGHT) && glows > 0 {
            glows -= 1;
            draw.glow = Some(color.alpha(if strong { 0.7 } else { 0.3 }));
        }
        if focused {
            draw.ring = c.text;
            draw.ring_width = 1.5;
            top = Some(draw);
        } else {
            nodes.push(draw);
        }
    }
    nodes.extend(top);

    let mut edges = Vec::new();
    for edge in shape_edges(
        buffer.shape,
        &points,
        &graph.neighbours,
        focus,
        budget.edge_limit,
    ) {
        let source = match focus {
            Some(node) if edge.selected => node,
            _ => edge.nodes[0],
        };
        push_edge(
            &mut edges,
            note_color(source).alpha(edge.alpha),
            EdgeShape {
                from: edge.from,
                to: edge.to,
                start_width: edge.width,
                end_width: edge.width,
                bow: 0.0,
            },
        );
    }

    let named = focus.and_then(|node| {
        graph.info.get(node).map(|info| SelectedNote {
            node,
            text: info.stem.clone(),
            radius: note_radius(buffer, node, projection, zoom),
        })
    });
    let sizes = LabelSizes {
        region: theme.sizes.text_small,
        note: theme.sizes.text_small,
    };
    let labels = place_shape_labels(&points, projection, buffer.regions(), named.as_ref(), sizes)
        .into_iter()
        .rev()
        .map(|label| {
            let (color, bold) = match label.target {
                LabelTarget::Region(region) => {
                    (region_colors.get(region).copied().unwrap_or(c.text), true)
                }
                LabelTarget::Note(_) => (c.text, false),
            };
            LabelDraw {
                text: label.text,
                at: label.at,
                color,
                size: label.size,
                bold,
                backing: Some(c.raised.alpha(BACKING_ALPHA)),
            }
        })
        .collect();

    let scene = Scene {
        edges,
        nodes,
        labels,
        ..Scene::default()
    };
    (scene, points)
}
