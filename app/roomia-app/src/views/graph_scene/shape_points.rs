//! Projecting and culling the points of a 3D memory graph shape for one frame.
//!
//! Decorative dots (the shape itself, plus the World's sea) and illuminated notes have separate
//! draw budgets, so a large vault cannot thin out the shape and the shape cannot crowd out
//! notes. A point is culled when it falls outside the viewport and, on the World, when it is on
//! the far side of the globe. The Brain also draws fewer of both when it is small on screen.

use crate::state::{
    graph_camera::{CameraProjection, ProjectedPoint},
    graph_density::Budget,
    graph_prepare::ShapeBuffer,
    graph_shape::GraphShape,
};

/// The fewest decorative dots a hardware budget allows, so the shape stays recognisable.
const MIN_DECORATIVE: usize = 4_000;
/// Decorative dots allowed per note point of the hardware budget.
const DECORATIVE_PER_NOTE: usize = 4;

/// About the area of the Brain's profile, in squared shape units.
const BRAIN_AREA: f32 = 2.0;
/// Screen area in square pixels for each decorative dot and each note of the Brain. Packed
/// closer, they fill its grooves and merge into a blot.
const DOT_AREA: f32 = 6.0;
const NOTE_AREA: f32 = 48.0;
/// The fewest dots and notes a Brain is narrowed to, however small.
const MIN_FITTED_DECORATIVE: usize = 2_048;
const MIN_FITTED_NOTES: usize = 200;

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

    /// Narrows a Brain's budget to what its size on screen holds. The dots go up in doublings,
    /// so a zoom does not reshuffle the sample at every step.
    pub(super) fn fitted(self, camera: &CameraProjection) -> Self {
        if camera.shape != GraphShape::Brain {
            return self;
        }
        let area = (BRAIN_AREA * camera.scale * camera.scale).min(1e9);
        let decorative = ((area / DOT_AREA) as usize)
            .max(MIN_FITTED_DECORATIVE)
            .next_power_of_two();
        let notes = ((area / NOTE_AREA) as usize).max(MIN_FITTED_NOTES);
        Self {
            decorative: self.decorative.min(decorative),
            notes: self.notes.min(notes),
        }
    }
}

/// One decorative dot on screen.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct DecorativeDot {
    pub(super) point: ProjectedPoint,
    /// The dot's `z` in shape space, whatever the camera: the Brain is shaded by it.
    pub(super) z: f32,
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
/// importance (on the Brain, within each region's share), so zooming in brings in the notes left
/// out of the overview. An empty `visible_mask` shows every note.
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
            camera.is_visible(point).then_some(DecorativeDot {
                point,
                z: position[2],
                region,
            })
        })
        .collect();
    let on_screen = buffer.visible_notes(visible_mask).filter_map(|note| {
        let point = camera.project(note.position);
        let lit = LitNote {
            node: note.node,
            point,
        };
        camera.is_visible(point).then_some((note.region, lit))
    });
    // The Brain's regions are sized by their notes, so a share for each keeps them even.
    let notes = if buffer.shape == GraphShape::Brain {
        share_by_region(on_screen.collect(), budget.notes)
    } else {
        on_screen.map(|(_, lit)| lit).take(budget.notes).collect()
    };
    ShapePoints { decorative, notes }
}

/// `budget` of `notes`, which come with their region and most important first, keeping that
/// order. Each region gets room in proportion to the notes it has here; what rounding leaves
/// over goes to the most important of the rest.
fn share_by_region(notes: Vec<(u8, LitNote)>, budget: usize) -> Vec<LitNote> {
    let total = notes.len();
    if total <= budget {
        return notes.into_iter().map(|(_, note)| note).collect();
    }
    let mut room = [0usize; 1 << u8::BITS];
    for &(region, _) in &notes {
        room[usize::from(region)] += 1;
    }
    for share in &mut room {
        *share = *share * budget / total;
    }
    let mut spare = budget - room.iter().sum::<usize>();
    notes
        .into_iter()
        .filter_map(|(region, note)| {
            let room = &mut room[usize::from(region)];
            if *room > 0 {
                *room -= 1;
            } else if spare > 0 {
                spare -= 1;
            } else {
                return None;
            }
            Some(note)
        })
        .collect()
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
        graph_shape::Vec3,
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
    fn a_crowded_brain_gives_each_region_its_share_of_the_notes() {
        let mut buffer = with_notes(GraphShape::Brain, &[[0.0, 0.0, 0.0]; 10]);
        // The important notes are all in region 0; region 1 holds most of the vault.
        for note in buffer.notes.iter_mut().skip(4) {
            note.region = 1;
        }
        let budget = PointBudget {
            decorative: 0,
            notes: 5,
        };
        let points = project_shape_points(&buffer, &camera(GraphShape::Brain), &[], budget);
        assert_eq!(lit(&points), [0, 1, 4, 5, 6]);
    }

    #[test]
    fn a_brain_draws_less_the_smaller_it_is_on_screen() {
        let budget = PointBudget {
            decorative: 16_000,
            notes: 4_000,
        };
        let at = |shape, viewport| {
            budget.fitted(&GraphCamera::overview(shape).projection(shape, viewport))
        };
        assert_eq!(at(GraphShape::Brain, VIEWPORT), budget);
        let small = at(GraphShape::Brain, [400.0, 300.0]);
        assert!(small.decorative < budget.decorative && small.notes < 1_000);
        let tiny = at(GraphShape::Brain, [0.0, 0.0]);
        assert_eq!(
            (tiny.decorative, tiny.notes),
            (MIN_FITTED_DECORATIVE, MIN_FITTED_NOTES)
        );
        assert_eq!(at(GraphShape::World, [400.0, 300.0]), budget);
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
