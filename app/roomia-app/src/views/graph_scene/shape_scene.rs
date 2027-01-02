//! The 3D shape view: the whole shape as faint dots with the vault's notes lit on it, their real
//! links and the region names, made into the same [`Scene`] the 2D graph paints.
//!
//! The view is driven by the graph's 2D [`Camera`](crate::state::graph_sim::Camera), so pan, fling,
//! smooth zoom and fitting behave as in the 2D graph. Its world is the shape at zoom 1, in pixels
//! from the viewport's centre.

use super::shape_edges::shape_edges;
use super::shape_labels::{Callouts, LabelTarget, shape_anchors};
use super::shape_pick::{pick_note, pick_region};
use super::shape_points::{LitNote, PointBudget, ShapePoints, project_shape_points};
use super::*;
use crate::state::{
    graph_camera::{CameraProjection, GraphCamera},
    graph_prepare::ShapeBuffer,
    graph_shape::{GraphShape, galaxy_point},
};
use crate::views::globe;

/// Strength of the dot's glow for this top share of the notes, by importance.
const GLOW_WEIGHT: f32 = 0.955;
/// Opacity of the backing behind a label.
const BACKING_ALPHA: f32 = 0.94;

/// The Galaxy's radius over the projection's scale; its glows are sized by it.
const GALAXY_RADIUS: f32 = 0.95;
/// Glows along each arm of the Galaxy, their distance apart in shape space, and their radius
/// (a share of the Galaxy's) and alpha.
const ARM_GLOWS: usize = 32;
const ARM_GLOW_STEP: f32 = 0.034;
const ARM_GLOW_RADIUS: f32 = 0.106;
const ARM_GLOW_ALPHA: f32 = 0.039;

/// Everything a shape frame is made from.
#[derive(PartialEq)]
struct ShapeKey {
    camera: GraphCamera,
    viewport: Vec2,
    selected: Option<usize>,
    hover: Option<usize>,
    hover_region: Option<u8>,
    labels: bool,
    links: bool,
    section: Option<usize>,
    agent_colors: Option<Rc<Vec<Color>>>,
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
    projected_notes: usize,
    links: Rc<flight::FlightLinks>,
    routes: Rc<flight::FlightRoutes>,
    projection: CameraProjection,
    callouts: Rc<Callouts>,
}

/// The shape camera that shows what the graph's 2D camera looks at.
fn shape_camera(graph: &GraphState, orientation: GraphCamera) -> GraphCamera {
    let view = graph.camera;
    GraphCamera {
        zoom: view.zoom,
        x: -view.center[0] * view.zoom,
        y: -view.center[1] * view.zoom,
        ..orientation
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
fn note_radius(shape: GraphShape, k: f32, perspective: f32, zoom: f32, hot: bool) -> f32 {
    let base = match shape {
        GraphShape::Brain => 0.95 + 0.87 * k,
        GraphShape::World => 0.76 + 0.65 * k,
        GraphShape::Galaxy => 0.65 + 1.08 * k.powi(3),
    };
    base * perspective.powf(1.6) * zoom.sqrt() * if hot { 1.55 } else { 1. }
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
            camera: shape_camera(graph, self.nav.pose),
            labels: !self.nav.hide_labels,
            links: !self.nav.hide_links,
            section: self.nav.section,
            agent_colors: self.nav.agent_colors.clone(),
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
        let last = self
            .shape
            .take()
            .filter(|old| old.key.build == key.build && old.key.filter_rev == key.filter_rev);
        // The frames of a morph are new buffers sharing their target's placement: the notes
        // move, the order of the links does not.
        let links = last
            .as_ref()
            .filter(|old| Arc::ptr_eq(&old.buffer.placement, &buffer.placement))
            .map(|old| old.links.clone())
            .unwrap_or_else(|| {
                Rc::new(flight::FlightLinks::sort(
                    buffer,
                    &graph.edges,
                    &graph.visible_mask,
                ))
            });
        let prior = last.filter(|old| Arc::ptr_eq(&old.buffer, buffer));
        let routes = prior
            .as_ref()
            .filter(|old| old.key.budget.edge_limit == budget.edge_limit)
            .map(|old| old.routes.clone())
            .unwrap_or_else(|| {
                let mut routes = flight::FlightRoutes::between(buffer, &links);
                routes.limit(budget.edge_limit);
                Rc::new(routes)
            });
        let mut prior = prior.filter(|old| {
            old.projection == projection && old.key.budget.point_limit == budget.point_limit
        });
        let mut points = if let Some(old) = &mut prior {
            // Remove any extra focus note admitted beyond the ordinary point budget.
            old.points.notes.truncate(old.projected_notes);
            std::mem::take(&mut old.points)
        } else {
            project_shape_points(
                buffer,
                &projection,
                &graph.visible_mask,
                PointBudget::from_budget(budget).fitted(&projection),
            )
        };
        let projected_notes = points.notes.len();
        let prior = prior.as_ref().filter(|old| Arc::ptr_eq(&old.theme, theme));
        let mut scene = Scene::default();
        let callouts = build_shape_scene(
            &mut scene,
            &mut points,
            graph,
            ShapeFrame {
                buffer,
                projection: &projection,
                key: &key,
                theme,
                routes: &routes,
                prior,
            },
        );
        let scene = Rc::new(scene);
        self.shape = Some(ShapeKept {
            key,
            buffer: buffer.clone(),
            theme: theme.clone(),
            scene: scene.clone(),
            points,
            projected_notes,
            links,
            routes,
            projection,
            callouts,
        });
        Some(scene)
    }

    pub(in crate::views) fn callouts(&self) -> Option<Rc<Callouts>> {
        Some(self.shape.as_ref()?.callouts.clone())
    }

    /// The note under `at` (pixels from the graph's top left) in the last shape frame.
    pub(in crate::views) fn shape_note_at(&self, at: Vec2) -> Option<usize> {
        let kept = self.shape.as_ref()?;
        match kept.callouts.hit(at) {
            Some(LabelTarget::Note(node)) => return Some(node),
            Some(_) => return None,
            None => {}
        }
        pick_note(&kept.points, at, |node| {
            let note = &kept.buffer.notes[node];
            note_radius(
                kept.buffer.shape,
                weight(&kept.buffer, node),
                kept.projection.project(note.position).perspective,
                kept.key.camera.zoom,
                kept.key.hover_region == Some(note.region),
            )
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
        let kept = self.shape.as_ref()?;
        if let Some(LabelTarget::Region(index)) = kept.callouts.hit(at) {
            return u8::try_from(index).ok();
        }
        pick_region(&kept.points, at)
    }
}

/// The glows along the Galaxy's arms, each arm in its region's colour. Under a hovered region
/// only its own arm glows.
fn arm_glows(
    projection: &CameraProjection,
    colors: &[Color],
    hover_region: Option<u8>,
) -> Vec<Halo> {
    let radius = projection.scale * GALAXY_RADIUS * ARM_GLOW_RADIUS;
    let [width, height] = projection.viewport;
    let mut glows = Vec::with_capacity(colors.len() * ARM_GLOWS);
    for (arm, color) in colors.iter().enumerate() {
        if hover_region.is_some_and(|region| region as usize != arm) {
            continue;
        }
        for step in 1..=ARM_GLOWS {
            // The `u` that puts `galaxy_point` this far out, on the middle line of the arm.
            let distance = step as f32 * ARM_GLOW_STEP;
            let u = ((distance - 0.012) / 1.12).powf(1.0 / 0.84);
            let at = projection
                .project(galaxy_point(arm, colors.len(), u, 0.5, 0.5, 0.5))
                .screen();
            let on_screen = at[0] + radius > 0.0
                && at[1] + radius > 0.0
                && at[0] - radius < width
                && at[1] - radius < height;
            if on_screen {
                glows.push(Halo {
                    at,
                    radius,
                    color: color.alpha(ARM_GLOW_ALPHA),
                });
            }
        }
    }
    glows
}

// Streets and arcs are sorted back to front. Only adjacent colours may be batched.
fn push_ordered(batches: &mut Vec<EdgeBatch>, color: Color, edge: EdgeShape) {
    if let Some(last) = batches.last_mut().filter(|batch| batch.color == color) {
        last.edges.push(edge);
    } else {
        batches.push(EdgeBatch {
            color,
            edges: vec![edge],
        });
    }
}

struct ShapeFrame<'a> {
    buffer: &'a ShapeBuffer,
    projection: &'a CameraProjection,
    key: &'a ShapeKey,
    theme: &'a crate::theme::Theme,
    routes: &'a Rc<flight::FlightRoutes>,
    // Same graph, filter, point budget, projection and theme.
    prior: Option<&'a ShapeKept>,
}

fn build_shape_scene(
    scene: &mut Scene,
    points: &mut ShapePoints,
    graph: &GraphState,
    frame: ShapeFrame<'_>,
) -> Rc<Callouts> {
    let ShapeFrame {
        buffer,
        projection,
        key,
        theme,
        routes,
        prior,
    } = frame;
    let c = &theme.colors;
    let budget = &key.budget;
    let zoom = key.camera.zoom;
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
        if let Some(color) = key
            .agent_colors
            .as_ref()
            .and_then(|colors| colors.get(node))
        {
            return *color;
        }
        graph
            .info
            .get(node)
            .map_or(c.neutral, |info| lands.get(&info.folder))
    };

    let same_region = prior.filter(|old| old.key.hover_region == key.hover_region);
    if let Some(old) = same_region {
        scene.decorative = old.scene.decorative.clone();
    } else {
        let nodes = Rc::make_mut(&mut scene.decorative);
        nodes.reserve(points.decorative.len());
        let dot_radius = (projection.scale / 265.0).clamp(0.65, 1.8) * 0.9;
        for decorative in &points.decorative {
            let point = decorative.point;
            let (radius, mut alpha) = if buffer.shape == GraphShape::Brain {
                globe::brain_dot(projection, decorative.z)
            } else {
                (
                    dot_radius * point.perspective,
                    (0.34 + 0.22 * point.depth).clamp(0.14, 0.6),
                )
            };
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
            nodes.push(dot(point.screen(), radius, color.alpha(alpha)));
        }
    }
    let same_focus = prior.filter(|old| {
        old.key.hover.or(old.key.selected) == focus && old.key.agent_colors == key.agent_colors
    });
    if let Some(old) = same_focus.filter(|old| {
        old.key.hover_region == key.hover_region
            && old.key.links == key.links
            && old.key.budget.shadow_limit == budget.shadow_limit
    }) {
        scene.nodes.clone_from(&old.scene.nodes);
        scene.halos.clone_from(&old.scene.halos);
    } else {
        let nodes = &mut scene.nodes;
        nodes.reserve(points.notes.len());
        let linked: &[usize] = focus
            .and_then(|node| graph.neighbours.get(node))
            .map_or(&[], Vec::as_slice);
        // Reserve the limited glows for the focus and its visible neighbours first.
        let strong_count = if focus.is_some() {
            points
                .notes
                .iter()
                .filter(|n| Some(n.node) == focus || linked.binary_search(&n.node).is_ok())
                .count()
        } else {
            0
        };
        let mut ordinary_glows = budget.shadow_limit.saturating_sub(strong_count);
        let mut neighbour_glows = budget.shadow_limit.saturating_sub(1);
        let mut top = None;
        // Give the most important notes first choice of the remaining glows.
        for note in &points.notes {
            let node = note.node;
            let focused = focus == Some(node);
            let strong = focused || linked.binary_search(&node).is_ok();
            let color = note_color(node);
            let meta = &buffer.notes[node];
            let hot = key.hover_region == Some(meta.region);
            let dim = if key.hover_region.is_some() && !hot {
                0.16
            } else {
                1.
            };
            let galaxy = buffer.shape == GraphShape::Galaxy;
            // Two stable samples per note for the mockup's brightness and white stars.
            let u = (meta.identity_hash & 0xffff) as f32 / 65536.;
            let w = ((meta.identity_hash >> 16) & 0xffff) as f32 / 65536.;
            let white = galaxy && w < 0.12;
            let depth = if galaxy { 0.26 } else { 0.43 };
            let mut alpha = (0.74 + depth * note.point.depth + u * 0.19).clamp(0.24, 1.) * dim;
            if graph.info.get(node).is_some_and(|info| info.faded) && !strong {
                alpha *= 0.45;
            }
            let k = weight(buffer, node);
            let size = note_radius(buffer.shape, k, note.point.perspective, zoom, hot);
            let glow = if focused {
                budget.shadow_limit > 0
            } else if strong && neighbour_glows > 0 {
                neighbour_glows -= 1;
                true
            } else if !strong && k > GLOW_WEIGHT && ordinary_glows > 0 {
                ordinary_glows -= 1;
                true
            } else {
                false
            };
            if glow {
                scene.halos.push(Halo {
                    at: note.point.screen(),
                    radius: size * 4.,
                    color: color.alpha(dim * if strong { 0.85 } else { 0.31 }),
                });
            }
            let radius = if strong {
                size.max(if focused || !key.links { 3. } else { 3.1 })
            } else {
                size
            };
            let fill = if strong && !focused && key.links {
                color
            } else {
                (if white { c.text } else { color }).alpha(alpha)
            };
            let draw = dot(note.point.screen(), radius, fill);
            if focused {
                top = Some(draw);
            } else {
                nodes.push(draw);
            }
        }
        // Paint the most important notes last, with the focus on top.
        nodes.reverse();
        nodes.extend(top);
    }
    if let Some(old) = same_focus
        .filter(|old| old.key.links == key.links && old.key.budget.edge_limit == budget.edge_limit)
    {
        SceneCache::reuse_shape_edges(scene, &old.scene);
        scene.planes = old.scene.planes.clone();
    } else if key.links {
        if let Some(old) = prior {
            scene.inherit_from(&old.scene);
        }
        let mut remaining = budget.edge_limit;
        let mut flown = std::collections::HashSet::new();
        if buffer.shape == GraphShape::World && remaining > 0 {
            let flights = routes.project(projection, None);
            for arc in flights.arcs.iter().rev() {
                remaining -= 1;
                flown.insert([arc.from.min(arc.to), arc.from.max(arc.to)]);
                let color = note_color(arc.from).alpha(0.42);
                for run in &arc.runs {
                    for pair in run.windows(2) {
                        push_ordered(
                            &mut scene.edges,
                            color,
                            EdgeShape {
                                from: pair[0].screen(),
                                to: pair[1].screen(),
                                start_width: 1.0,
                                end_width: 1.0,
                                bow: 0.,
                            },
                        );
                    }
                }
            }
            scene.planes = Some(flight::PlaneLayer {
                routes: routes.clone(),
                camera: *projection,
                resting: flights.planes,
                color: c.text,
            });
        }
        // Streets are the World's alone, and it has no ordinary links.
        let world = buffer.shape == GraphShape::World;
        let ordinary = shape_edges(buffer, points, &graph.neighbours, focus, zoom, remaining);
        let mut streets = if world {
            remaining -= ordinary.len();
            streets::streets(buffer, points, &graph.neighbours, zoom, remaining)
        } else {
            Vec::new()
        };
        streets.retain(|edge| {
            !flown.contains(&edge.nodes) && !focus.is_some_and(|node| edge.nodes.contains(&node))
        });
        for edge in streets.into_iter().chain(ordinary) {
            let source = match focus {
                Some(node) if edge.selected => node,
                _ => edge.nodes[0],
            };
            let push = if world || edge.selected {
                push_ordered
            } else {
                push_edge
            };
            push(
                &mut scene.edges,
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
    }
    if let Some(old) = same_region {
        scene.core_glows.clone_from(&old.scene.core_glows);
        scene.arm_glows.clone_from(&old.scene.arm_glows);
    } else {
        let (core_glows, arm_glows) = if buffer.shape == GraphShape::Galaxy {
            let glow = |radius: f32, color: Color| Halo {
                at: projection.center,
                radius: projection.scale * GALAXY_RADIUS * radius,
                color,
            };
            // The theme's purple is the colour of the `programs` folder.
            let core = vec![
                glow(0.46, c.folder_color("programs").alpha(0.40)),
                glow(0.12, c.accent_3.alpha(0.75)),
            ];
            (
                core,
                arm_glows(projection, &region_colors, key.hover_region),
            )
        } else {
            Default::default()
        };

        scene.core_glows = core_glows;
        scene.arm_glows = arm_glows;
    }
    scene.sky = Some(SkyDraw {
        edge: theme.backdrop(c.sidebar),
        star: c.muted,
    });

    if let Some(old) =
        same_focus.filter(|old| old.key.labels == key.labels && old.key.section == key.section)
    {
        scene.labels.clone_from(&old.scene.labels);
        return old.callouts.clone();
    }
    let mut callouts = Callouts::new(*projection);
    let mut labels = Vec::new();
    if key.labels {
        let mut anchors = shape_anchors(
            points,
            projection,
            if key.section.is_some() {
                &[]
            } else {
                buffer.regions()
            },
            focus,
        );
        if let Some(section) = key.section {
            // A section labels up to 18 notes, prioritising the focus and its links.
            let links: std::collections::HashSet<_> = focus
                .and_then(|i| graph.neighbours.get(i))
                .into_iter()
                .flatten()
                .copied()
                .collect();
            let mut candidates = Vec::new();
            for lit in &points.notes {
                if Some(lit.node) == focus {
                    continue;
                }
                let Some(note) = buffer.note(lit.node) else {
                    continue;
                };
                if note.region as usize != section {
                    continue;
                }
                let linked = links.contains(&lit.node);
                if linked
                    || weight(buffer, lit.node) > 0.92
                    || buffer.region_notes(section).len() < 45
                {
                    candidates.push((!linked, note.importance_rank, lit.node, lit.point.screen()));
                }
            }
            let limit = 18usize.saturating_sub(anchors.len());
            if candidates.len() > limit {
                candidates
                    .select_nth_unstable_by_key(limit, |&(weak, rank, node, _)| (weak, rank, node));
                candidates.truncate(limit);
            }
            candidates.sort_unstable_by_key(|&(weak, rank, node, _)| (weak, rank, node));
            anchors.extend(
                candidates
                    .into_iter()
                    .map(|(_, _, node, at)| (LabelTarget::Note(node), at)),
            );
        }
        for (target, at) in anchors {
            let (text, tint, bold) = match target {
                LabelTarget::Region(index) => {
                    let Some(region) = buffer.regions().get(index) else {
                        continue;
                    };
                    (
                        SharedString::from(region.label.clone()),
                        region_colors[index],
                        true,
                    )
                }
                LabelTarget::Note(node) => {
                    let Some(info) = graph.info.get(node) else {
                        continue;
                    };
                    (info.stem.clone(), note_color(node), false)
                }
            };
            callouts.targets.push((target, tint));
            labels.push(LabelDraw {
                text,
                at,
                color: c.text,
                bold,
                size: if bold { 13.0 } else { 12.0 },
                backing: Some(c.raised.alpha(BACKING_ALPHA)),
            });
        }
    }

    scene.labels = labels;
    Rc::new(callouts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{
        graph_density::{Density, budget},
        memory::{ShapeEffects, ShapeStyle},
    };
    use roomia_core::vault::{note::Note, stale::Staleness};

    const DENSE: usize = 6_000;

    /// A dense vault in the entry morph of `shape`, its frame budgeted for `density`.
    fn morphing(shape: GraphShape, density: Density) -> (GraphState, GraphCamera) {
        let folders = ["modules", "decisions", "problems", "files"];
        let notes: Vec<MemoryNote> = (0..DENSE)
            .map(|i| MemoryNote {
                path: format!("{}/n{i}.md", folders[i % folders.len()]),
                note: Note::parse("---\n---\n"),
                state: Staleness::Fresh,
            })
            .collect();
        let mut graph = GraphState::default();
        graph.camera.viewport = [1200.0, 800.0];
        graph.set_density(density);
        graph.set_notes(&notes, &[]);
        if let Some(job) = graph.shape_switch_job(shape) {
            graph.apply_shape_switch(job.run());
        }
        (graph, GraphCamera::overview(shape))
    }

    /// Draws one morph frame: the buffer drawn and the notes a Light budget puts on screen.
    fn frame(
        graph: &mut GraphState,
        pose: &mut GraphCamera,
        at: Instant,
    ) -> (Arc<ShapeBuffer>, CameraProjection, ShapePoints) {
        graph.begin_shape_frame(pose, Some(ShapeStyle::Kinetic), at);
        let buffer = graph.shape_buffer().expect("a buffer").clone();
        let projection = shape_camera(graph, *pose).projection(buffer.shape, graph.camera.viewport);
        let points = project_shape_points(
            &buffer,
            &projection,
            &graph.visible_mask,
            PointBudget::from_budget(&budget(Density::Light)).fitted(&projection),
        );
        let effects: Option<ShapeEffects> = graph.end_shape_frame(*pose);
        assert!(effects.is_some(), "still morphing");
        (buffer, projection, points)
    }

    #[test]
    fn note_sizes_follow_shape_perspective_zoom_and_region_hover() {
        for (shape, base) in [
            (GraphShape::Brain, 1.385),
            (GraphShape::World, 1.085),
            (GraphShape::Galaxy, 0.785),
        ] {
            assert!((note_radius(shape, 0.5, 1., 1., false) - base).abs() < 1e-5);
            assert!(
                (note_radius(shape, 0.5, 0.5, 4., true) - base * 0.5_f32.powf(1.6) * 2. * 1.55)
                    .abs()
                    < 1e-5
            );
        }
    }

    #[test]
    fn a_dense_morph_over_its_frame_budget_picks_the_same_notes() {
        for (shape, times) in [
            // The Brain shares its budget by what is on screen: compared once all of it is.
            (GraphShape::Brain, &[1_400][..]),
            (GraphShape::World, &[600, 1_400][..]),
            (GraphShape::Galaxy, &[600, 1_400][..]),
        ] {
            let (mut budgeted, mut pose) = morphing(shape, Density::Light);
            // A budget with room for every note: the frame as if there were none.
            let (mut whole, mut whole_pose) = morphing(shape, Density::Max);
            let start = Instant::now();
            frame(&mut budgeted, &mut pose, start);
            frame(&mut whole, &mut whole_pose, start);
            for &ms in times {
                let at = start + Duration::from_millis(ms);
                let (buffer, projection, points) = frame(&mut budgeted, &mut pose, at);
                let (full, full_projection, expected) = frame(&mut whole, &mut whole_pose, at);
                assert_eq!(projection, full_projection);
                assert_eq!(points.notes, expected.notes, "{shape:?} at {ms} ms");
                for note in &expected.notes {
                    let pick = |points: &ShapePoints, buffer: &ShapeBuffer| {
                        pick_note(points, note.point.screen(), |node| {
                            note_radius(
                                buffer.shape,
                                weight(buffer, node),
                                projection.project(buffer.notes[node].position).perspective,
                                pose.zoom,
                                false,
                            )
                        })
                    };
                    assert_eq!(pick(&points, &buffer), pick(&expected, &full));
                }
                // The budget did leave notes on the short path.
                if ms == 1_400 {
                    assert_ne!(buffer.notes, full.notes, "{shape:?}");
                }
            }
        }
    }

    #[test]
    fn every_arm_glows_from_the_core_out_and_a_hovered_one_glows_alone() {
        let projection = GraphCamera::overview(GraphShape::Galaxy)
            .projection(GraphShape::Galaxy, [1200.0, 800.0]);
        let colors = [Color::rgb(0x7aa2f7); 8];
        let glows = arm_glows(&projection, &colors, None);
        assert_eq!(glows.len(), 8 * ARM_GLOWS);
        for glow in &glows {
            assert!((glow.radius - 0.106 * 0.95 * projection.scale).abs() < 1e-3);
            assert_eq!(glow.color.a, 0.039);
        }
        // `graph.js`: r = .034, angle = r * 3.25 for the first glow of the first arm.
        let (r, angle) = (0.034_f32, 0.034_f32 * 3.25);
        let first = projection
            .project([
                r * angle.cos(),
                0.034 * (2.0 * angle).sin() * r,
                r * angle.sin(),
            ])
            .screen();
        assert!((glows[0].at[0] - first[0]).abs() < 0.05);
        assert!((glows[0].at[1] - first[1]).abs() < 0.05);
        assert_eq!(arm_glows(&projection, &colors, Some(3)).len(), ARM_GLOWS);
    }
}
