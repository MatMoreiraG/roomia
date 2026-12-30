//! The note links of one frame of a 3D memory graph shape: which real links are drawn, and how
//! strongly.
//!
//! Only links between notes the vault really connects are drawn, each as its own straight line
//! (no bundles). The Brain draws thin links and the Galaxy faint ones; the World draws none here
//! (its links are flight arcs). The selected note's links are stronger and drawn whatever the
//! shape's ordinary links have left of the budget. A link needs both of its notes projected and
//! on screen (and, on the World, on the near side), so the ends culled by
//! [`project_shape_points`](super::shape_points::project_shape_points) take their links with them.
//! A note past the frame's note budget, or filtered out, has no links either.

use std::collections::HashMap;

use super::shape_points::{LitNote, ShapePoints};
use crate::state::{graph_shape::GraphShape, graph_sim::Vec2};

/// The width and opacity of one kind of link.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct LinkStyle {
    /// Pixels, before perspective.
    pub(super) width: f32,
    pub(super) alpha: f32,
}

const BRAIN_LINK: LinkStyle = LinkStyle {
    width: 0.7,
    alpha: 0.30,
};
const GALAXY_LINK: LinkStyle = LinkStyle {
    width: 0.6,
    alpha: 0.12,
};
const SELECTED_LINK: LinkStyle = LinkStyle {
    width: 1.5,
    alpha: 0.85,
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
    /// The kind's width scaled by the mean perspective of the two ends.
    pub(super) width: f32,
    pub(super) alpha: f32,
    /// Whether it touches the selected note.
    pub(super) selected: bool,
}

/// The links of one frame, at most `limit` (`Budget::edge_limit`), the ordinary ones first so
/// that painting in order leaves the selected note's links on top.
///
/// `neighbours` is the graph's adjacency (`GraphState::neighbours`, both directions, no
/// repeats). Past the limit the selected note's links win, then those of the most important
/// notes, in the order of [`ShapePoints::notes`].
pub(super) fn shape_edges(
    shape: GraphShape,
    points: &ShapePoints,
    neighbours: &[Vec<usize>],
    selected: Option<usize>,
    limit: usize,
) -> Vec<ShapeEdge> {
    let ordinary = match shape {
        GraphShape::Brain => BRAIN_LINK,
        GraphShape::Galaxy => GALAXY_LINK,
        GraphShape::World => return Vec::new(),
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
            width: style.width * (a.perspective + b.perspective) * 0.5,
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
    let selected = selected.map(|&(_, note)| note.node);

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
                .filter(move |&&(other, _)| other > rank)
                .map(move |&(_, to)| edge(from, to, ordinary, false))
        })
        .take(limit - lit.len())
        .collect();
    edges.extend(lit);
    edges
}

#[cfg(test)]
mod tests {
    use super::super::shape_points::{PointBudget, project_shape_points};
    use super::*;
    use crate::state::{
        graph_camera::{GraphCamera, ZOOM_MIN},
        graph_prepare::{NotePoint, ShapeBuffer},
        graph_shape::Vec3,
    };

    const ALL: PointBudget = PointBudget {
        decorative: 0,
        notes: usize::MAX,
    };

    /// Notes numbered by their place in `positions`, most important first, seen from the front.
    fn points(positions: &[Vec3]) -> ShapePoints {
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
        project_shape_points(&buffer, &camera, &[], ALL)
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
        let points = points(&FOUR);
        let draw = |shape| shape_edges(shape, &points, &adjacency(), None, usize::MAX);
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
    fn selected_links_are_stronger_and_last() {
        let points = points(&FOUR);
        let edges = shape_edges(
            GraphShape::Brain,
            &points,
            &adjacency(),
            Some(2),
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
        let points = points(&FOUR);
        let draw = |selected, limit| {
            pairs(&shape_edges(
                GraphShape::Brain,
                &points,
                &adjacency(),
                selected,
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
        let edges = shape_edges(
            GraphShape::Brain,
            &points(&positions),
            &adjacency(),
            Some(2),
            usize::MAX,
        );
        assert_eq!(pairs(&edges), [[0, 1]]);
    }
}
