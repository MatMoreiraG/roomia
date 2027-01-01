//! The note links of one frame of a 3D memory graph shape: which real links are drawn, and how
//! strongly.
//!
//! Only links between notes the vault really connects are drawn, each as its own straight line
//! (no bundles). The Brain draws thin links between notes of one region, more of them as the
//! camera gets closer, and the Galaxy faint ones between any two notes; the World draws only focused links here
//! (its links are flight arcs and [`streets`](super::streets)). The selected note's links are
//! stronger, reach any region and are drawn whatever the shape's ordinary links have left of the
//! budget. A link needs both of its notes projected and on screen, so the ends culled by
//! [`project_shape_points`](super::shape_points::project_shape_points) take their links with them.
//! A note past the frame's note budget, or filtered out, has no links either.

use std::collections::HashMap;

use super::shape_points::{LitNote, ShapePoints};
use crate::state::{graph_prepare::ShapeBuffer, graph_shape::GraphShape, graph_sim::Vec2};

/// The links revealed at [`FAR_ZOOM`] and farther out.
pub(super) const FAR_LINKS: usize = 24;
/// The most links revealed, from [`NEAR_ZOOM`] on.
pub(super) const NEAR_LINKS: usize = 480;
/// The camera zoom of the overview.
const FAR_ZOOM: f32 = 1.0;
const NEAR_ZOOM: f32 = 5.0;

/// How many links inside regions `zoom` reveals, on the Brain and as the World's streets. Each
/// equal zoom factor multiplies the count alike, as the camera zooms by factors.
pub(super) fn revealed_links(zoom: f32) -> usize {
    let closeness = (zoom / FAR_ZOOM).ln() / (NEAR_ZOOM / FAR_ZOOM).ln();
    let growth = NEAR_LINKS as f32 / FAR_LINKS as f32;
    (FAR_LINKS as f32 * growth.powf(closeness.clamp(0.0, 1.0))).round() as usize
}

/// The width and opacity of one kind of link.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct LinkStyle {
    /// Screen pixels.
    pub(super) width: f32,
    pub(super) alpha: f32,
}

const SELECTED_LINK: LinkStyle = LinkStyle {
    width: 1.2,
    alpha: 0.88,
};

/// One link on screen, between the projected places of two notes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct ShapeEdge {
    /// Graph node indices of the two ends, lowest first.
    pub(super) nodes: [usize; 2],
    pub(super) from: Vec2,
    pub(super) to: Vec2,
    /// Mean camera-space depth of the two ends (`+` toward the viewer).
    pub(super) depth: f32,
    /// Width in screen pixels.
    pub(super) width: f32,
    pub(super) alpha: f32,
    /// Whether it touches the selected note.
    pub(super) selected: bool,
}

/// The links of one frame, at most `limit` (`Budget::edge_limit`), the ordinary ones first so
/// that painting in order leaves the selected note's links on top.
///
/// `neighbours` is the graph's adjacency (`GraphState::neighbours`, both directions, no
/// repeats), and `buffer` the one `points` was projected from. Past the limit the selected note's
/// links win, then those of the most important notes, in the order of [`ShapePoints::notes`].
pub(super) fn shape_edges(
    buffer: &ShapeBuffer,
    points: &ShapePoints,
    neighbours: &[Vec<usize>],
    selected: Option<usize>,
    zoom: f32,
    limit: usize,
) -> Vec<ShapeEdge> {
    if limit == 0 || (buffer.shape == GraphShape::World && selected.is_none()) {
        return Vec::new();
    }
    let ordinary = match (buffer.shape, zoom > 2.3) {
        (GraphShape::Brain, false) => LinkStyle {
            width: 0.85,
            alpha: 0.36,
        },
        (GraphShape::Brain, true) => LinkStyle {
            width: 1.,
            alpha: 0.42,
        },
        (GraphShape::Galaxy, false) => LinkStyle {
            width: 0.7,
            alpha: 0.07,
        },
        (GraphShape::Galaxy, true) => LinkStyle {
            width: 1.,
            alpha: 0.16,
        },
        (GraphShape::World, _) => SELECTED_LINK,
    };
    // Each projected note with its place in the importance order.
    let shown: HashMap<usize, (usize, &LitNote)> = points
        .notes
        .iter()
        .enumerate()
        .map(|(rank, note)| (note.node, (rank, note)))
        .collect();
    let links_of = |node: usize| neighbours.get(node).map_or(&[][..], Vec::as_slice);
    let edge = |from: &LitNote, to: &LitNote, style: LinkStyle, selected: bool| {
        let (from, to) = if from.node <= to.node {
            (from, to)
        } else {
            (to, from)
        };
        let (a, b) = (from.point, to.point);
        ShapeEdge {
            nodes: [from.node, to.node],
            from: a.screen(),
            to: b.screen(),
            depth: (a.depth + b.depth) * 0.5,
            width: style.width,
            alpha: style.alpha,
            selected,
        }
    };

    let selected = selected.and_then(|node| shown.get(&node));
    let lit: Vec<ShapeEdge> = selected
        .into_iter()
        .flat_map(|&(_, from)| {
            links_of(from.node)
                .iter()
                .filter(move |&&other| other != from.node)
                .filter_map(|other| shown.get(other))
                .map(move |&(_, to)| edge(from, to, SELECTED_LINK, true))
        })
        .take(limit)
        .collect();
    if buffer.shape == GraphShape::World {
        return lit;
    }
    let selected = selected.map(|&(_, note)| note.node);
    let by_region = buffer.shape == GraphShape::Brain;
    let region = |node: usize| buffer.note(node).map(|note| note.region);
    let mut count = limit - lit.len();
    if by_region {
        count = count.min(revealed_links(zoom));
    }

    let mut edges: Vec<ShapeEdge> = points
        .notes
        .iter()
        .enumerate()
        .filter(|(_, from)| Some(from.node) != selected)
        .flat_map(|(rank, from)| {
            links_of(from.node)
                .iter()
                .filter(|&&other| Some(other) != selected)
                .filter_map(|other| shown.get(other))
                // Once per pair: from its more important end.
                .filter(move |&&(other, to)| {
                    other > rank && (!by_region || region(to.node) == region(from.node))
                })
                .map(move |&(_, to)| edge(from, to, ordinary, false))
        })
        .take(count)
        .collect();
    edges.extend(lit);
    edges
}

#[cfg(test)]
mod tests {
    use super::super::shape_points::{PointBudget, project_shape_points};
    use super::*;
    use crate::state::{
        graph_camera::{GraphCamera, ZOOM_MAX, ZOOM_MIN},
        graph_prepare::NotePoint,
        graph_shape::Vec3,
    };

    const ALL: PointBudget = PointBudget {
        decorative: 0,
        notes: usize::MAX,
    };

    /// Notes of one region, numbered by their place in `positions`, most important first, seen
    /// from the front.
    fn frame(positions: &[Vec3]) -> (ShapeBuffer, ShapePoints) {
        let shape = GraphShape::Brain;
        let mut buffer = ShapeBuffer::empty(shape);
        buffer.notes = positions
            .iter()
            .enumerate()
            .map(|(node, &position)| NotePoint {
                node,
                region: 0,
                position,
                identity_hash: node as u64,
                importance_score: 0.0,
                importance_rank: node as u32,
                degree: 0,
                faded: false,
                recent: false,
                entry: false,
            })
            .collect();
        buffer.notes_by_importance = (0..positions.len()).collect();
        let mut camera = GraphCamera::overview(shape);
        camera.zoom = ZOOM_MIN;
        let camera = camera.projection(shape, [1200.0, 800.0]);
        let points = project_shape_points(&buffer, &camera, &[], ALL);
        (buffer, points)
    }

    const FOUR: [Vec3; 4] = [
        [0.0, 0.0, 0.0],
        [0.2, 0.0, 0.0],
        [0.0, 0.2, 0.0],
        [0.2, 0.2, 0.0],
    ];

    fn pairs(edges: &[ShapeEdge]) -> Vec<[usize; 2]> {
        edges.iter().map(|edge| edge.nodes).collect()
    }

    /// 0–1, 0–2, 1–2, 2–3.
    fn adjacency() -> Vec<Vec<usize>> {
        vec![vec![1, 2], vec![0, 2], vec![0, 1, 3], vec![2]]
    }

    #[test]
    fn real_links_once_each_thin_on_the_brain_and_faint_on_the_galaxy() {
        let (mut buffer, points) = frame(&FOUR);
        let mut draw = |shape| {
            buffer.shape = shape;
            shape_edges(&buffer, &points, &adjacency(), None, ZOOM_MIN, usize::MAX)
        };
        let brain = draw(GraphShape::Brain);
        assert_eq!(pairs(&brain), [[0, 1], [0, 2], [1, 2], [2, 3]]);
        assert_eq!(brain[0].from, points.notes[0].point.screen());
        assert_eq!(brain[0].to, points.notes[1].point.screen());
        let galaxy = draw(GraphShape::Galaxy);
        assert_eq!(pairs(&galaxy), pairs(&brain));
        assert!(galaxy[0].alpha < brain[0].alpha);
        assert!(brain.iter().all(|edge| !edge.selected));
        assert!(draw(GraphShape::World).is_empty());
    }

    #[test]
    fn widths_are_screen_pixels_and_zoom_changes_style_only_above_2_3() {
        let (mut buffer, mut points) = frame(&FOUR);
        points.notes[0].point.perspective = 1.5;
        for (shape, far, near) in [
            (GraphShape::Brain, (0.85, 0.36), (1., 0.42)),
            (GraphShape::Galaxy, (0.7, 0.07), (1., 0.16)),
        ] {
            buffer.shape = shape;
            for (zoom, expected) in [(2.3, far), (2.31, near)] {
                let edges = shape_edges(&buffer, &points, &adjacency(), None, zoom, 1);
                assert_eq!((edges[0].width, edges[0].alpha), expected);
            }
        }
        for shape in [GraphShape::Brain, GraphShape::World, GraphShape::Galaxy] {
            buffer.shape = shape;
            let edges = shape_edges(&buffer, &points, &adjacency(), Some(0), 3., 1);
            assert_eq!(pairs(&edges), [[0, 1]]);
            assert_eq!((edges[0].width, edges[0].alpha), (1.2, 0.88));
        }
    }

    #[test]
    fn the_brain_keeps_to_regions_but_for_the_selected_note() {
        let (mut buffer, points) = frame(&FOUR);
        buffer.notes[2].region = 1;
        buffer.notes[3].region = 1;
        let mut draw = |shape, selected| {
            buffer.shape = shape;
            pairs(&shape_edges(
                &buffer,
                &points,
                &adjacency(),
                selected,
                ZOOM_MAX,
                usize::MAX,
            ))
        };
        assert_eq!(draw(GraphShape::Brain, None), [[0, 1], [2, 3]]);
        assert_eq!(draw(GraphShape::Brain, Some(0)), [[2, 3], [0, 1], [0, 2]]);
        assert_eq!(
            draw(GraphShape::Galaxy, None),
            [[0, 1], [0, 2], [1, 2], [2, 3]]
        );
    }

    #[test]
    fn zooming_in_reveals_more_brain_links_but_not_galaxy_ones() {
        assert_eq!(revealed_links(ZOOM_MIN), FAR_LINKS);
        assert_eq!(revealed_links(FAR_ZOOM), FAR_LINKS);
        assert!(revealed_links(2.0) > FAR_LINKS && revealed_links(2.0) < revealed_links(3.0));
        assert_eq!(revealed_links(NEAR_ZOOM), NEAR_LINKS);
        assert_eq!(revealed_links(ZOOM_MAX), NEAR_LINKS);

        // 40 notes all linked: 780 links.
        let positions: Vec<Vec3> = (0..40u8)
            .map(|node| [f32::from(node) * 0.01, 0.0, 0.0])
            .collect();
        let complete: Vec<Vec<usize>> = (0..40)
            .map(|node| (0..40).filter(|&other| other != node).collect())
            .collect();
        let (mut buffer, points) = frame(&positions);
        let mut draw = |shape, zoom| {
            buffer.shape = shape;
            pairs(&shape_edges(
                &buffer,
                &points,
                &complete,
                None,
                zoom,
                usize::MAX,
            ))
        };
        let far = draw(GraphShape::Brain, FAR_ZOOM);
        let near = draw(GraphShape::Brain, ZOOM_MAX);
        assert_eq!((far.len(), near.len()), (FAR_LINKS, NEAR_LINKS));
        assert!(near.starts_with(&far));
        assert_eq!(draw(GraphShape::Galaxy, FAR_ZOOM).len(), 780);
    }

    #[test]
    fn selected_links_are_stronger_and_last() {
        let (buffer, points) = frame(&FOUR);
        let edges = shape_edges(
            &buffer,
            &points,
            &adjacency(),
            Some(2),
            ZOOM_MIN,
            usize::MAX,
        );
        assert_eq!(pairs(&edges), [[0, 1], [0, 2], [1, 2], [2, 3]]);
        assert_eq!(
            edges.iter().map(|edge| edge.selected).collect::<Vec<_>>(),
            [false, true, true, true]
        );
        assert!(edges[1].alpha > edges[0].alpha && edges[1].width > edges[0].width);
    }

    #[test]
    fn the_limit_keeps_selected_links_then_the_important_ones() {
        let (buffer, points) = frame(&FOUR);
        let draw = |selected, limit| {
            pairs(&shape_edges(
                &buffer,
                &points,
                &adjacency(),
                selected,
                ZOOM_MIN,
                limit,
            ))
        };
        assert_eq!(draw(None, 2), [[0, 1], [0, 2]]);
        assert_eq!(draw(Some(3), 2), [[0, 1], [2, 3]]);
        assert_eq!(draw(Some(2), 2), [[0, 2], [1, 2]]);
        assert!(draw(Some(2), 0).is_empty());
    }

    #[test]
    fn a_link_to_an_end_off_screen_is_not_drawn() {
        let mut positions = FOUR;
        positions[2] = [50.0, 0.0, 0.0];
        let (buffer, points) = frame(&positions);
        let edges = shape_edges(
            &buffer,
            &points,
            &adjacency(),
            Some(2),
            ZOOM_MIN,
            usize::MAX,
        );
        assert_eq!(pairs(&edges), [[0, 1]]);
    }
}
