//! Projecting and culling the points of a 3D memory graph shape for one frame.
//!
//! Decorative dots (the shape itself, plus the World's sea) and illuminated notes have separate
//! draw budgets, so a large vault cannot thin out the shape and the shape cannot crowd out
//! notes. A point is culled when it falls outside the viewport and, on the World, when it is on
//! the far side of the globe.

use crate::state::{
    graph_camera::{CameraProjection, ProjectedPoint},
    graph_density::Budget,
    graph_prepare::ShapeBuffer,
};

/// The fewest decorative dots a hardware budget allows, so the shape stays recognisable.
const MIN_DECORATIVE: usize = 4_000;
/// Decorative dots allowed per note point of the hardware budget.
const DECORATIVE_PER_NOTE: usize = 4;

/// The most points one frame draws, counted apart for decoration and notes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PointBudget {
    pub(super) decorative: usize,
    pub(super) notes: usize,
}

impl PointBudget {
    pub(super) fn from_budget(budget: &Budget) -> Self {
        Self {
            decorative: budget
                .point_limit
                .saturating_mul(DECORATIVE_PER_NOTE)
                .max(MIN_DECORATIVE),
            notes: budget.point_limit,
        }
    }
}

/// One decorative dot on screen.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct DecorativeDot {
    pub(super) point: ProjectedPoint,
    /// `None` for the dots that belong to no region (the World's sea).
    pub(super) region: Option<u8>,
}

/// One note on screen.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct LitNote {
    /// Graph node index, which also addresses `ShapeBuffer::notes`.
    pub(super) node: usize,
    pub(super) point: ProjectedPoint,
}

/// The points of one frame, in viewport pixels.
#[derive(Debug, Default)]
pub(super) struct ShapePoints {
    /// Sea dots first, then region by region.
    pub(super) decorative: Vec<DecorativeDot>,
    /// Most important first: paint in reverse to keep the important notes on top.
    pub(super) notes: Vec<LitNote>,
}

/// Projects `buffer` through `camera`, which must be built for `buffer.shape`.
///
/// The decorative sample is taken before culling, so turning the camera never changes which
/// dots belong to it (no shimmer). The note budget is filled after culling and filtering, by
/// importance, so zooming in brings in the notes left out of the overview. An empty
/// `visible_mask` shows every note.
pub(super) fn project_shape_points(
    buffer: &ShapeBuffer,
    camera: &CameraProjection,
    visible_mask: &[bool],
    budget: PointBudget,
) -> ShapePoints {
    let sea = buffer.background();
    let total = sea.len() + buffer.decorative.len();
    let decorative = sample_indices(total, budget.decorative)
        .filter_map(|index| {
            let (position, region) = match sea.get(index) {
                Some(&position) => (position, None),
                None => {
                    let dot = buffer.decorative[index - sea.len()];
                    (dot.position, Some(dot.region))
                }
            };
            let point = camera.project(position);
            camera
                .is_visible(point)
                .then_some(DecorativeDot { point, region })
        })
        .collect();
    let notes = buffer
        .visible_notes(visible_mask)
        .filter_map(|note| {
            let point = camera.project(note.position);
            camera.is_visible(point).then_some(LitNote {
                node: note.node,
                point,
            })
        })
        .take(budget.notes)
        .collect();
    ShapePoints { decorative, notes }
}

/// `budget.min(total)` increasing indices below `total`, one from each of as many equal slices.
/// The place inside a slice is scattered: a fixed stride would keep only some of the Galaxy's
/// arms, whose dots take turns in the buffer.
fn sample_indices(total: usize, budget: usize) -> impl Iterator<Item = usize> {
    let count = budget.min(total);
    (0..count).map(move |slice| {
        let start = slice * total / count;
        let width = (slice + 1) * total / count - start;
        let scatter = (slice as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 32;
        start + scatter as usize % width
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{
        graph_camera::{GraphCamera, ZOOM_MIN},
        graph_prepare::NotePoint,
        graph_shape::{GraphShape, Vec3},
    };

    const VIEWPORT: [f32; 2] = [1200.0, 800.0];
    const ALL: PointBudget = PointBudget {
        decorative: usize::MAX,
        notes: usize::MAX,
    };

    /// The overview, zoomed out so that nothing falls outside the viewport.
    fn camera(shape: GraphShape) -> CameraProjection {
        let mut camera = GraphCamera::overview(shape);
        camera.zoom = ZOOM_MIN;
        camera.projection(shape, VIEWPORT)
    }

    /// The empty shape with one note per position, most important first.
    fn with_notes(shape: GraphShape, positions: &[Vec3]) -> ShapeBuffer {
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
        buffer
    }

    fn lit(points: &ShapePoints) -> Vec<usize> {
        points.notes.iter().map(|note| note.node).collect()
    }

    #[test]
    fn empty_vault_draws_the_shape_and_no_notes() {
        for shape in [GraphShape::Brain, GraphShape::Galaxy] {
            let buffer = ShapeBuffer::empty(shape);
            let points = project_shape_points(&buffer, &camera(shape), &[], ALL);
            assert_eq!(points.decorative.len(), buffer.decorative.len());
            assert!(points.notes.is_empty());
        }
    }

    #[test]
    fn world_culls_the_far_side() {
        let shape = GraphShape::World;
        let buffer = with_notes(shape, &[[0.0, 0.0, -1.0], [0.0, 0.0, 1.0]]);
        let points = project_shape_points(&buffer, &camera(shape), &[], ALL);
        let total = buffer.background().len() + buffer.decorative.len();
        assert!(!points.decorative.is_empty() && points.decorative.len() < total);
        assert!(
            points
                .decorative
                .iter()
                .all(|dot| dot.point.is_world_front())
        );
        assert!(points.decorative.iter().any(|dot| dot.region.is_none()));
        assert!(points.decorative.iter().any(|dot| dot.region.is_some()));
        assert_eq!(lit(&points), [1]);
    }

    #[test]
    fn budgets_are_separate_and_notes_fill_theirs_after_culling() {
        let shape = GraphShape::Brain;
        // Node 1 is off screen and node 2 is filtered out.
        let buffer = with_notes(
            shape,
            &[
                [0.0, 0.0, 0.0],
                [50.0, 0.0, 0.0],
                [0.1, 0.0, 0.0],
                [0.2, 0.0, 0.0],
                [0.3, 0.0, 0.0],
            ],
        );
        let budget = PointBudget {
            decorative: 100,
            notes: 2,
        };
        let mask = [true, true, false, true, true];
        let points = project_shape_points(&buffer, &camera(shape), &mask, budget);
        assert_eq!(points.decorative.len(), 100);
        assert_eq!(lit(&points), [0, 3]);

        let none = PointBudget {
            decorative: 0,
            notes: 2,
        };
        let points = project_shape_points(&buffer, &camera(shape), &mask, none);
        assert!(points.decorative.is_empty());
        assert_eq!(points.notes.len(), 2);
    }

    #[test]
    fn decorative_sample_is_exact_and_does_not_follow_the_galaxy_arms() {
        let sample: Vec<usize> = sample_indices(3200, 800).collect();
        assert_eq!(sample.len(), 800);
        assert!(sample.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(sample.iter().all(|&index| index < 3200));
        for arm in 0..4 {
            assert!(sample.iter().filter(|&&index| index % 4 == arm).count() > 100);
        }
        assert!(sample_indices(5, 8).eq(0..5));
        assert_eq!(sample_indices(0, 8).count(), 0);
    }
}
