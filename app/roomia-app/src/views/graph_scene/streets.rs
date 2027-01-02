//! The streets of one frame of the World: real links between notes of one region, revealed as
//! the camera gets closer. Only the World has them.
//!
//! Far out only the strongest few show; zooming in adds weaker ones, up to a fixed count
//! ([`revealed_links`]). The adjacency has no weights, so a street is as strong as the less
//! important of its two notes, then as the other one. Both notes must be in the frame's
//! [`ShapePoints`], so a street with an end off screen, filtered out, past the note budget or on
//! the far side of the World is hidden.

use std::collections::HashMap;

use super::{
    shape_edges::{LinkStyle, ShapeEdge, revealed_links},
    shape_points::{LitNote, ShapePoints},
};
use crate::state::graph_prepare::ShapeBuffer;

const STREET: LinkStyle = LinkStyle {
    width: 0.85,
    alpha: 0.55,
};

/// The streets of one frame, the weakest first so that painting in order leaves the strongest
/// on top. There are at most `limit` (`Budget::edge_limit`), and fewer the farther out `zoom`
/// is.
///
/// `neighbours` is the graph's adjacency (`GraphState::neighbours`, both directions, no
/// repeats), and `buffer` the one `points` was projected from.
pub(super) fn streets(
    buffer: &ShapeBuffer,
    points: &ShapePoints,
    neighbours: &[Vec<usize>],
    zoom: f32,
    limit: usize,
) -> Vec<ShapeEdge> {
    let count = revealed_links(zoom).min(limit);
    let region = |node: usize| buffer.notes.get(node).map(|note| note.region);
    // Each projected note's place in the importance order.
    let ranks: HashMap<usize, usize> = points
        .notes
        .iter()
        .enumerate()
        .map(|(rank, note)| (note.node, rank))
        .collect();

    // Strongest first: by the weaker end, then the stronger one. Nothing past `count` is read.
    let mut edges: Vec<ShapeEdge> = points
        .notes
        .iter()
        .enumerate()
        .flat_map(|(rank, weaker)| {
            let home = region(weaker.node);
            let mut stronger: Vec<usize> = neighbours
                .get(weaker.node)
                .into_iter()
                .flatten()
                .filter(|&&other| region(other) == home)
                .filter_map(|other| ranks.get(other).copied())
                .filter(|&other| other < rank)
                .collect();
            stronger.sort_unstable();
            stronger
                .into_iter()
                .map(move |other| street(&points.notes[other], weaker))
        })
        .take(count)
        .collect();
    edges.reverse();
    edges
}

fn street(a: &LitNote, b: &LitNote) -> ShapeEdge {
    let (from, to) = if a.node <= b.node { (a, b) } else { (b, a) };
    let (start, end) = (from.point, to.point);
    ShapeEdge {
        nodes: [from.node, to.node],
        from: start.screen(),
        to: end.screen(),
        depth: (start.depth + end.depth) * 0.5,
        width: STREET.width,
        alpha: STREET.alpha,
        selected: false,
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        shape_edges::{FAR_LINKS, NEAR_LINKS},
        shape_points::{PointBudget, project_shape_points},
    };
    use super::*;
    use crate::state::{
        graph_camera::{GraphCamera, ZOOM_MAX, ZOOM_MIN},
        graph_prepare::NotePoint,
        graph_shape::{GraphShape, Vec3},
    };

    const ALL: PointBudget = PointBudget {
        decorative: 0,
        notes: usize::MAX,
    };

    /// One note per `(region, position)`, most important first, seen from the front.
    fn frame(shape: GraphShape, notes: &[(u8, Vec3)]) -> (ShapeBuffer, ShapePoints) {
        let mut buffer = ShapeBuffer::empty(shape);
        buffer.notes = notes
            .iter()
            .enumerate()
            .map(|(node, &(region, position))| NotePoint {
                node,
                region,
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
        buffer.notes_by_importance = (0..notes.len()).collect();
        let mut camera = GraphCamera::overview(shape);
        camera.zoom = ZOOM_MIN;
        let camera = camera.projection(shape, [1200.0, 800.0]);
        let points = project_shape_points(&buffer, &camera, &[], ALL);
        (buffer, points)
    }

    /// Notes 0, 1 and 2 share a region; 3 and 4 another.
    const FIVE: [(u8, Vec3); 5] = [
        (0, [0.0, 0.0, 1.0]),
        (0, [0.2, 0.0, 0.95]),
        (0, [0.0, 0.2, 0.95]),
        (1, [0.2, 0.2, 0.95]),
        (1, [0.1, 0.1, 1.0]),
    ];

    fn pairs(edges: &[ShapeEdge]) -> Vec<[usize; 2]> {
        edges.iter().map(|edge| edge.nodes).collect()
    }

    /// Every note linked to every other, the neighbours listed weakest first.
    fn complete(len: usize) -> Vec<Vec<usize>> {
        (0..len)
            .map(|node| (0..len).rev().filter(|&other| other != node).collect())
            .collect()
    }

    #[test]
    fn only_links_inside_regions_the_strongest_painted_last() {
        let (buffer, points) = frame(GraphShape::World, &FIVE);
        let edge = streets(&buffer, &points, &complete(5), ZOOM_MAX, 1)[0];
        assert_eq!((edge.width, edge.alpha), (0.85, 0.55));
        let draw = |limit| pairs(&streets(&buffer, &points, &complete(5), ZOOM_MAX, limit));
        assert_eq!(draw(usize::MAX), [[3, 4], [1, 2], [0, 2], [0, 1]]);
        assert_eq!(draw(2), [[0, 2], [0, 1]]);
        assert!(draw(0).is_empty());
    }

    #[test]
    fn zooming_in_adds_weaker_streets() {
        // 40 notes of one region: 780 links.
        let notes: Vec<(u8, Vec3)> = (0..40u8)
            .map(|node| (0, [f32::from(node) * 0.005, 0.0, 1.0]))
            .collect();
        let (buffer, points) = frame(GraphShape::World, &notes);
        let draw = |zoom| pairs(&streets(&buffer, &points, &complete(40), zoom, usize::MAX));
        let (far, near) = (draw(ZOOM_MIN), draw(ZOOM_MAX));
        assert_eq!((far.len(), near.len()), (FAR_LINKS, NEAR_LINKS));
        // Zooming in only adds weaker streets below the ones already shown.
        assert!(near.ends_with(&far));
    }

    #[test]
    fn the_far_side_of_the_world_has_no_streets() {
        let (buffer, points) = frame(
            GraphShape::World,
            &[
                (0, [0.0, 0.0, 1.0]),
                (0, [0.0, 0.0, -1.0]),
                (0, [0.3, 0.0, 0.95]),
            ],
        );
        let edges = streets(&buffer, &points, &complete(3), ZOOM_MIN, usize::MAX);
        assert_eq!(pairs(&edges), [[0, 2]]);
    }
}
