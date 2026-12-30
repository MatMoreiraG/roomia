//! The streets of one frame of a 3D memory graph shape: real links between notes of different
//! regions, revealed as the camera gets closer.
//!
//! Far out only the strongest few show; zooming in adds weaker ones, up to a fixed count. The
//! adjacency has no weights, so a street is as strong as the less important of its two notes,
//! then as the other one. Both notes must be in the frame's [`ShapePoints`], so a street with an
//! end off screen, filtered out, past the note budget or on the far side of the World is hidden.

use std::collections::HashMap;

use super::{
    shape_edges::{LinkStyle, ShapeEdge},
    shape_points::{LitNote, ShapePoints},
};
use crate::state::graph_prepare::ShapeBuffer;

const STREET: LinkStyle = LinkStyle {
    width: 0.9,
    alpha: 0.40,
};
/// The streets shown at [`FAR_ZOOM`] and farther out.
const FAR_STREETS: usize = 24;
/// The most streets of a frame, shown from [`NEAR_ZOOM`] on.
const NEAR_STREETS: usize = 480;
/// The camera zoom of the overview.
const FAR_ZOOM: f32 = 1.0;
const NEAR_ZOOM: f32 = 5.0;

/// How many streets `zoom` reveals. Each equal zoom factor multiplies the count alike, as the
/// camera zooms by factors.
fn street_count(zoom: f32) -> usize {
    let closeness = (zoom / FAR_ZOOM).ln() / (NEAR_ZOOM / FAR_ZOOM).ln();
    let growth = NEAR_STREETS as f32 / FAR_STREETS as f32;
    (FAR_STREETS as f32 * growth.powf(closeness.clamp(0.0, 1.0))).round() as usize
}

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
    let count = street_count(zoom).min(limit);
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
                .filter(|&&other| region(other) != home)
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
        width: STREET.width * (start.perspective + end.perspective) * 0.5,
        alpha: STREET.alpha,
        selected: false,
    }
}

#[cfg(test)]
mod tests {
    use super::super::shape_points::{PointBudget, project_shape_points};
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

    /// Notes 0 and 1 share a region; 2 and 3 have one each.
    const FOUR: [(u8, Vec3); 4] = [
        (0, [0.0, 0.0, 0.0]),
        (0, [0.2, 0.0, 0.0]),
        (1, [0.0, 0.2, 0.0]),
        (2, [0.2, 0.2, 0.0]),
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
    fn only_links_between_regions_the_strongest_painted_last() {
        let (buffer, points) = frame(GraphShape::Brain, &FOUR);
        let draw = |limit| pairs(&streets(&buffer, &points, &complete(4), ZOOM_MAX, limit));
        assert_eq!(draw(usize::MAX), [[2, 3], [1, 3], [0, 3], [1, 2], [0, 2]]);
        assert_eq!(draw(2), [[1, 2], [0, 2]]);
        assert!(draw(0).is_empty());
    }

    #[test]
    fn zooming_in_reveals_more_up_to_a_fixed_count() {
        assert_eq!(street_count(ZOOM_MIN), FAR_STREETS);
        assert_eq!(street_count(FAR_ZOOM), FAR_STREETS);
        assert!(street_count(2.0) > FAR_STREETS && street_count(2.0) < street_count(3.0));
        assert_eq!(street_count(NEAR_ZOOM), NEAR_STREETS);
        assert_eq!(street_count(ZOOM_MAX), NEAR_STREETS);

        // 40 notes of 40 regions: 780 links.
        let notes: Vec<(u8, Vec3)> = (0..40)
            .map(|node| (node, [f32::from(node) * 0.01, 0.0, 0.0]))
            .collect();
        let (buffer, points) = frame(GraphShape::Brain, &notes);
        let draw = |zoom| pairs(&streets(&buffer, &points, &complete(40), zoom, usize::MAX));
        let (far, near) = (draw(FAR_ZOOM), draw(ZOOM_MAX));
        assert_eq!((far.len(), near.len()), (FAR_STREETS, NEAR_STREETS));
        // Zooming in only adds weaker streets below the ones already shown.
        assert!(near.ends_with(&far));
    }

    #[test]
    fn the_far_side_of_the_world_has_no_streets() {
        let (buffer, points) = frame(
            GraphShape::World,
            &[
                (0, [0.0, 0.0, 1.0]),
                (1, [0.0, 0.0, -1.0]),
                (2, [0.3, 0.0, 0.95]),
            ],
        );
        let edges = streets(&buffer, &points, &complete(3), FAR_ZOOM, usize::MAX);
        assert_eq!(pairs(&edges), [[0, 2]]);
    }
}
