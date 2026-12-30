//! Hit testing the projected points of a 3D memory graph shape: which note or region is under
//! the cursor.
//!
//! Both tests read one frame's [`ShapePoints`], so only what was projected and not culled can be
//! hit; on the World that leaves the near side of the globe. Cursor positions are viewport
//! pixels, like the points. Points that overlap are decided by distance to the cursor in whole
//! pixels, then by depth (nearest the viewer), then, for notes, by importance.

use std::cmp::Ordering;

use super::shape_points::ShapePoints;
use crate::state::{graph_camera::ProjectedPoint, graph_sim::Vec2};

/// Pixels around a note's drawn radius that still hit it.
const NOTE_SLACK: f32 = 4.0;
/// How far from the cursor, in pixels, a decorative dot still names the region there.
const REGION_REACH: f32 = 14.0;

/// How close a point is to the cursor, comparable between overlapping points.
#[derive(Clone, Copy, Debug)]
struct Closeness {
    /// Whole pixels from the cursor: points closer together than that count as overlapping.
    pixels: u32,
    depth: f32,
}

impl Closeness {
    /// `None` when `point` is farther than `reach` pixels from `at`.
    fn within(point: ProjectedPoint, at: Vec2, reach: f32) -> Option<Self> {
        let distance = (point.x - at[0]).hypot(point.y - at[1]);
        (distance <= reach).then(|| Self {
            pixels: distance.round() as u32,
            depth: point.depth,
        })
    }

    /// `Less` is the better hit.
    fn compare(&self, other: &Self) -> Ordering {
        self.pixels
            .cmp(&other.pixels)
            .then_with(|| other.depth.total_cmp(&self.depth))
    }
}

/// The graph node of the note under `at`, if any. `radius` is a node's drawn radius in pixels.
pub(super) fn pick_note(
    points: &ShapePoints,
    at: Vec2,
    radius: impl Fn(usize) -> f32,
) -> Option<usize> {
    points
        .notes
        .iter()
        .filter_map(|note| {
            let reach = radius(note.node) + NOTE_SLACK;
            Closeness::within(note.point, at, reach).map(|closeness| (note.node, closeness))
        })
        // The notes come most important first and `min_by` keeps the first of equals.
        .min_by(|(_, a), (_, b)| a.compare(b))
        .map(|(node, _)| node)
}

/// The region under `at`: that of the closest decorative dot. A dot on the near half of the
/// shape (`depth >= 0`) wins over any dot behind it, so the far side of the Brain never takes
/// the hit from the side facing the viewer. `None` away from the shape and over the World's sea.
pub(super) fn pick_region(points: &ShapePoints, at: Vec2) -> Option<u8> {
    points
        .decorative
        .iter()
        .filter_map(|dot| {
            Closeness::within(dot.point, at, REGION_REACH).map(|closeness| (dot.region, closeness))
        })
        .min_by(|(_, a), (_, b)| {
            (a.depth < 0.0)
                .cmp(&(b.depth < 0.0))
                .then_with(|| a.compare(b))
        })
        .and_then(|(region, _)| region)
}

#[cfg(test)]
mod tests {
    use super::super::shape_points::{DecorativeDot, LitNote};
    use super::*;

    fn point(x: f32, y: f32, depth: f32) -> ProjectedPoint {
        ProjectedPoint {
            x,
            y,
            depth,
            perspective: 1.0,
        }
    }

    /// Notes numbered by their place in the list, most important first.
    fn notes(points: &[ProjectedPoint]) -> ShapePoints {
        ShapePoints {
            decorative: Vec::new(),
            notes: points
                .iter()
                .enumerate()
                .map(|(node, &point)| LitNote { node, point })
                .collect(),
        }
    }

    fn dots(points: &[(Option<u8>, ProjectedPoint)]) -> ShapePoints {
        ShapePoints {
            decorative: points
                .iter()
                .map(|&(region, point)| DecorativeDot {
                    point,
                    z: 0.0,
                    region,
                })
                .collect(),
            notes: Vec::new(),
        }
    }

    #[test]
    fn note_is_hit_within_its_radius_and_slack() {
        let points = notes(&[point(100.0, 100.0, 0.0)]);
        let pick = |x| pick_note(&points, [x, 100.0], |_| 6.0);
        assert_eq!(pick(110.0), Some(0));
        assert_eq!(pick(110.5), None);
        assert_eq!(pick_note(&notes(&[]), [0.0, 0.0], |_| 6.0), None);
    }

    #[test]
    fn overlapping_notes_go_by_distance_then_depth_then_importance() {
        let pick = |points: &[ProjectedPoint]| pick_note(&notes(points), [0.0, 0.0], |_| 10.0);
        // Distance beats depth and importance.
        assert_eq!(
            pick(&[point(5.0, 0.0, 1.0), point(1.0, 0.0, -1.0)]),
            Some(1)
        );
        // Within the same pixel, the one nearer the viewer.
        assert_eq!(
            pick(&[point(1.0, 0.0, -0.5), point(1.2, 0.0, 0.5)]),
            Some(1)
        );
        // All else equal, the more important one.
        assert_eq!(pick(&[point(1.0, 0.0, 0.0), point(0.0, 1.0, 0.0)]), Some(0));
    }

    #[test]
    fn each_note_has_its_own_radius() {
        let points = notes(&[point(0.0, 0.0, 0.0), point(30.0, 0.0, 0.0)]);
        let radius = |node| if node == 0 { 2.0 } else { 20.0 };
        assert_eq!(pick_note(&points, [10.0, 0.0], radius), Some(1));
    }

    #[test]
    fn region_is_that_of_the_closest_front_dot() {
        let at = [0.0, 0.0];
        let points = dots(&[
            (Some(1), point(1.0, 0.0, -0.8)),
            (Some(2), point(9.0, 0.0, 0.3)),
            (Some(3), point(6.0, 0.0, 0.1)),
        ]);
        assert_eq!(pick_region(&points, at), Some(3));
        // Only the far side is under the cursor.
        let points = dots(&[(Some(1), point(1.0, 0.0, -0.8))]);
        assert_eq!(pick_region(&points, at), Some(1));
        // Overlapping dots: the nearer in depth.
        let points = dots(&[
            (Some(1), point(2.0, 0.0, 0.2)),
            (Some(2), point(2.1, 0.0, 0.9)),
        ]);
        assert_eq!(pick_region(&points, at), Some(2));
    }

    #[test]
    fn no_region_over_the_sea_or_away_from_the_shape() {
        let points = dots(&[
            (None, point(1.0, 0.0, 0.5)),
            (Some(1), point(8.0, 0.0, 0.5)),
        ]);
        assert_eq!(pick_region(&points, [0.0, 0.0]), None);
        assert_eq!(pick_region(&points, [100.0, 0.0]), None);
    }
}
