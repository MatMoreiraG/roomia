//! Shape labels use the measured glyph width at paint time. Keep the resulting
//! hit boxes with that projection, so a title and its anchor pick the same object.
use super::{Color, shape_points::ShapePoints};
use crate::state::{
    graph_camera::{CameraProjection, ProjectedPoint},
    graph_placement::PlacedRegion,
    graph_shape::GraphShape,
    graph_sim::Vec2,
};
use std::{cell::RefCell, cmp::Reverse};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LabelTarget {
    Region(usize),
    Note(usize),
}

pub(super) type Hit = ([f32; 4], LabelTarget);

pub(in crate::views) struct Callouts {
    camera: CameraProjection,
    pub(super) targets: Vec<(LabelTarget, Color)>,
    pub(super) hits: RefCell<Vec<Hit>>,
}

impl Callouts {
    pub(super) fn new(camera: CameraProjection) -> Self {
        Self {
            camera,
            targets: Vec::new(),
            hits: RefCell::default(),
        }
    }

    pub(super) fn hit(&self, [x, y]: Vec2) -> Option<LabelTarget> {
        self.hits
            .borrow()
            .iter()
            .find_map(|&([l, t, r, b], target)| {
                (x >= l && x <= r && y >= t && y <= b).then_some(target)
            })
    }

    pub(super) fn place(
        &self,
        [x, y]: Vec2,
        group: bool,
        width: f32,
        occupied: &[Hit],
        card: Option<Vec2>,
        info: Option<[f32; 4]>,
    ) -> Option<[f32; 4]> {
        let camera = &self.camera;
        let [w, h] = camera.viewport;
        let dx = x - camera.center[0];
        let reach = match camera.shape {
            _ if !group => 25.,
            GraphShape::Brain if camera.sin_yaw.abs() < 0.32 && camera.sin_pitch.abs() < 0.32 => {
                (camera.scale * 1.21 - dx.abs()).max(44.)
            }
            GraphShape::World => (camera.scale * 1.08 - dx.abs()).max(38.),
            _ => 46.,
        };
        let left = (if dx > 0. {
            x + reach
        } else {
            x - width - reach
        })
        .min(w - width - 60.)
        .max(8.);
        let right = left + width;
        for step in [-37., 16., -72., 51., 86.] {
            let top = y + step;
            if top < 10.
                || top > h - 36.
                || right > w - 52.
                || card.is_some_and(|[l, b]| right > l - 8. && top < b + 5.)
                || info.is_some_and(|[l, t, r, b]| {
                    left < r + 6. && right > l - 6. && top < b + 6. && top + 24. > t - 6.
                })
                || occupied.iter().any(|&([l, t, r, _], _)| {
                    left < r + 6. && right > l - 6. && (top - t).abs() < 29.
                })
            {
                continue;
            }
            return Some([left, top, right, top + 24.]);
        }
        None
    }

    pub(super) fn direction(&self, x: f32) -> f32 {
        if x > self.camera.center[0] { 1. } else { -1. }
    }
}

pub(super) fn shape_anchors(
    points: &ShapePoints,
    camera: &CameraProjection,
    regions: &[PlacedRegion],
    focus: Option<usize>,
) -> Vec<(LabelTarget, Vec2)> {
    let visible = |point: ProjectedPoint| camera.shape != GraphShape::Brain || point.depth >= 0.;
    let mut labels = Vec::new();
    if let Some(node) = focus
        && let Some(lit) = points.notes.iter().find(|lit| lit.node == node)
        && visible(lit.point)
    {
        labels.push((LabelTarget::Note(node), lit.point.screen()));
    }
    let mut order: Vec<_> = regions.iter().collect();
    order.sort_by_key(|region| (Reverse(region.note_count), region.index));
    for region in order {
        let point = camera.project(region.centroid);
        if camera.is_visible(point) && visible(point) {
            labels.push((LabelTarget::Region(region.index), point.screen()));
        }
    }
    labels
}

#[cfg(test)]
mod tests {
    use super::super::shape_points::LitNote;
    use super::*;
    use crate::state::{graph_camera::GraphCamera, graph_shape::Vec3};

    /// A camera looking straight down the z axis.
    fn camera(shape: GraphShape) -> CameraProjection {
        let mut camera = GraphCamera::overview(shape);
        camera.yaw = 0.0;
        camera.pitch = 0.0;
        camera.projection(shape, [1200.0, 800.0])
    }

    fn region(index: usize, note_count: usize, centroid: Vec3) -> PlacedRegion {
        PlacedRegion {
            index,
            folder_key: None,
            label: "name".to_owned(),
            place: "name".to_owned(),
            centroid,
            note_count,
            members: Vec::new(),
        }
    }

    fn targets(labels: &[(LabelTarget, Vec2)]) -> Vec<LabelTarget> {
        labels.iter().map(|label| label.0).collect()
    }

    fn lit(camera: &CameraProjection, position: Vec3) -> ShapePoints {
        ShapePoints {
            decorative: Vec::new(),
            notes: vec![LitNote {
                node: 7,
                point: camera.project(position),
            }],
        }
    }

    #[test]
    fn selected_note_first_then_regions_by_note_count() {
        let camera = camera(GraphShape::Galaxy);
        let regions = [
            region(0, 1, [-0.5, 0.0, 0.0]),
            region(1, 9, [0.5, 0.0, 0.0]),
        ];
        let points = lit(&camera, [0.0, 0.5, 0.0]);
        let labels = shape_anchors(&points, &camera, &regions, Some(7));
        assert_eq!(
            targets(&labels),
            [
                LabelTarget::Note(7),
                LabelTarget::Region(1),
                LabelTarget::Region(0)
            ]
        );
    }

    #[test]
    fn crowded_labels_move_and_then_drop_the_least_important() {
        let camera = camera(GraphShape::Galaxy);
        let calls = Callouts::new(camera);
        let mut placed = Vec::new();
        for expected in [-37., 16., -72., 51., 86.] {
            let rect = calls
                .place([600., 400.], true, 80., &placed, None, None)
                .unwrap();
            assert_eq!(rect[1], 400. + expected);
            placed.push((rect, LabelTarget::Region(0)));
        }
        assert!(
            calls
                .place([600., 400.], true, 80., &placed, None, None)
                .is_none()
        );
    }

    #[test]
    fn labels_keep_clear_of_the_information_block() {
        let calls = Callouts::new(camera(GraphShape::Galaxy));
        let info = Some([21., 21., 121., 59.]);
        let top = |y, info| {
            calls
                .place([200., y], true, 80., &[], None, info)
                .unwrap()[1]
        };
        assert_eq!(top(60., None), 23.);
        assert_eq!(top(60., info), 76.);
        // 6px below the block is free; 5px is not.
        assert_eq!(top(102., info), 65.);
        assert_eq!(top(101., info), 117.);
    }

    #[test]
    fn card_and_dock_leave_no_room_on_right() {
        let calls = Callouts::new(camera(GraphShape::Galaxy));
        assert!(
            calls
                .place([1100., 100.], true, 80., &[], Some([836., 300.]), None)
                .is_none()
        );
        assert_eq!(
            calls
                .place([1100., 100.], true, 80., &[], None, None)
                .unwrap()[2],
            1140.
        );
    }

    #[test]
    fn far_side_and_off_screen_anchors_get_no_label() {
        for shape in [GraphShape::Brain, GraphShape::World] {
            let camera = camera(shape);
            let regions = [
                region(0, 1, [0.0, 0.0, -1.0]),
                region(1, 1, [50.0, 0.0, 0.0]),
                region(2, 1, [0.0, 0.0, 1.0]),
            ];
            let labels = shape_anchors(&ShapePoints::default(), &camera, &regions, None);
            assert_eq!(targets(&labels), [LabelTarget::Region(2)], "{shape:?}");
        }
    }

    #[test]
    fn selected_note_without_a_near_dot_gets_no_label() {
        let camera = camera(GraphShape::Brain);
        for points in [ShapePoints::default(), lit(&camera, [0.0, 0.0, -1.0])] {
            let labels = shape_anchors(&points, &camera, &[], Some(7));
            assert!(labels.is_empty());
        }
    }
}
