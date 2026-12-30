//! Placing the region names and the selected note's label over one frame of a 3D memory graph
//! shape.
//!
//! Placement is greedy, most important first: the selected note, then the regions with the most
//! notes. A label tries its usual place and then others around its anchor, and is dropped when
//! every one would cover too much. An anchor off screen or on the far side of the shape gets no
//! label. Positions are viewport pixels, like the points.

use std::cmp::Reverse;

use gpui::SharedString;

use super::{LABEL_BACKING_PAD, LABEL_CHAR_WIDTH, LABEL_LINE_HEIGHT, shape_points::ShapePoints};
use crate::state::{
    graph_camera::{CameraProjection, ProjectedPoint},
    graph_placement::PlacedRegion,
    graph_shape::GraphShape,
    graph_sim::Vec2,
};

/// The largest share of a label's box that other labels may cover.
const MAX_COVER: f32 = 0.15;
/// Pixels between a note's dot and its label.
const NOTE_GAP: f32 = 3.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LabelTarget {
    /// A region index.
    Region(usize),
    /// A graph node index.
    Note(usize),
}

/// One label that found room.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct ShapeLabel {
    pub(super) target: LabelTarget,
    pub(super) text: SharedString,
    /// Top centre of the text.
    pub(super) at: Vec2,
    pub(super) size: f32,
}

/// The selected note, as the caller knows it.
#[derive(Clone, Debug)]
pub(super) struct SelectedNote {
    pub(super) node: usize,
    pub(super) text: SharedString,
    /// The drawn radius of its dot, in pixels.
    pub(super) radius: f32,
}

/// Text sizes in pixels.
#[derive(Clone, Copy, Debug)]
pub(super) struct LabelSizes {
    pub(super) region: f32,
    pub(super) note: f32,
}

/// The labels of one frame, most important first: paint in reverse to keep the important ones
/// on top.
///
/// `camera` must be the one `points` was projected with. A selected note that is not among
/// `points.notes` (culled, filtered out or past the note budget) has no dot and gets no label.
pub(super) fn place_shape_labels(
    points: &ShapePoints,
    camera: &CameraProjection,
    regions: &[PlacedRegion],
    selected: Option<&SelectedNote>,
    sizes: LabelSizes,
) -> Vec<ShapeLabel> {
    let mut labels = Vec::new();
    let mut placed = Vec::new();

    if let Some(note) = selected
        && let Some(lit) = points.notes.iter().find(|lit| lit.node == note.node)
        && faces_viewer(camera.shape, lit.point)
    {
        let height = sizes.note * LABEL_LINE_HEIGHT;
        let offset = note.radius + NOTE_GAP;
        let [x, y] = lit.point.screen();
        place(
            &mut labels,
            &mut placed,
            LabelTarget::Note(note.node),
            &note.text,
            sizes.note,
            // Below the dot, else above it, else to either side.
            |width| {
                let side = offset + width * 0.5;
                [
                    [x, y + offset],
                    [x, y - offset - height],
                    [x + side, y - height * 0.5],
                    [x - side, y - height * 0.5],
                ]
            },
        );
    }

    let mut order: Vec<&PlacedRegion> = regions.iter().collect();
    order.sort_by_key(|region| (Reverse(region.note_count), region.index));
    let height = sizes.region * LABEL_LINE_HEIGHT;
    for region in order {
        let point = camera.project(region.centroid);
        if !camera.is_visible(point) || !faces_viewer(camera.shape, point) {
            continue;
        }
        let [x, y] = point.screen();
        let top = y - height * 0.5;
        place(
            &mut labels,
            &mut placed,
            LabelTarget::Region(region.index),
            &SharedString::from(region.label.clone()),
            sizes.region,
            // On the centroid, else one line above or below it.
            |_| [[x, top], [x, top - height], [x, top + height]],
        );
    }
    labels
}

/// Whether a label may sit on `point`. The World's far side is already culled by
/// `CameraProjection::is_visible`; the Brain's is the half behind its middle. The Galaxy is a
/// flat disc, so nothing hides its far half.
fn faces_viewer(shape: GraphShape, point: ProjectedPoint) -> bool {
    shape != GraphShape::Brain || point.depth >= 0.0
}

/// A label's `[left, top, right, bottom]` and the area of it that later labels cover.
struct Placed {
    bounds: [f32; 4],
    covered: f32,
}

/// Adds the label at the first of `candidates` (given the box's width) where it fits.
fn place<const N: usize>(
    labels: &mut Vec<ShapeLabel>,
    placed: &mut Vec<Placed>,
    target: LabelTarget,
    text: &SharedString,
    size: f32,
    candidates: impl FnOnce(f32) -> [Vec2; N],
) {
    if text.is_empty() {
        return;
    }
    let pad = size * LABEL_BACKING_PAD;
    let width = text.chars().count() as f32 * size * LABEL_CHAR_WIDTH + 2.0 * pad;
    for at in candidates(width) {
        let bounds = [
            at[0] - width * 0.5,
            at[1],
            at[0] + width * 0.5,
            at[1] + size * LABEL_LINE_HEIGHT,
        ];
        if claim(placed, bounds) {
            labels.push(ShapeLabel {
                target,
                text: text.clone(),
                at,
                size,
            });
            return;
        }
    }
}

/// Takes `bounds` if neither it nor any placed box ends up covered past [`MAX_COVER`]. Covered
/// areas are summed, so three boxes over one spot count twice: the bound errs on the safe side.
fn claim(placed: &mut Vec<Placed>, bounds: [f32; 4]) -> bool {
    let overlaps: Vec<f32> = placed
        .iter()
        .map(|other| overlap(other.bounds, bounds))
        .collect();
    let fits = overlaps.iter().sum::<f32>() <= MAX_COVER * area(bounds)
        && placed
            .iter()
            .zip(&overlaps)
            .all(|(other, &shared)| other.covered + shared <= MAX_COVER * area(other.bounds));
    if fits {
        for (other, shared) in placed.iter_mut().zip(overlaps) {
            other.covered += shared;
        }
        placed.push(Placed {
            bounds,
            covered: 0.0,
        });
    }
    fits
}

fn area(b: [f32; 4]) -> f32 {
    (b[2] - b[0]) * (b[3] - b[1])
}

fn overlap(a: [f32; 4], b: [f32; 4]) -> f32 {
    let width = a[2].min(b[2]) - a[0].max(b[0]);
    let height = a[3].min(b[3]) - a[1].max(b[1]);
    width.max(0.0) * height.max(0.0)
}

#[cfg(test)]
mod tests {
    use super::super::shape_points::LitNote;
    use super::*;
    use crate::state::{graph_camera::GraphCamera, graph_shape::Vec3};

    const SIZES: LabelSizes = LabelSizes {
        region: 10.0,
        note: 10.0,
    };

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
        }
    }

    fn targets(labels: &[ShapeLabel]) -> Vec<LabelTarget> {
        labels.iter().map(|label| label.target).collect()
    }

    fn selected() -> SelectedNote {
        SelectedNote {
            node: 7,
            text: "note".into(),
            radius: 5.0,
        }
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
        let labels = place_shape_labels(&points, &camera, &regions, Some(&selected()), SIZES);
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
        let regions: Vec<_> = (0..4).map(|i| region(i, 10 - i, [0.0; 3])).collect();
        let labels = place_shape_labels(&ShapePoints::default(), &camera, &regions, None, SIZES);
        assert_eq!(
            targets(&labels),
            [
                LabelTarget::Region(0),
                LabelTarget::Region(1),
                LabelTarget::Region(2)
            ]
        );
        assert!(labels[1].at[1] < labels[0].at[1]);
        assert!(labels[2].at[1] > labels[0].at[1]);
    }

    #[test]
    fn coverage_is_bounded_for_both_boxes() {
        let mut placed = Vec::new();
        assert!(claim(&mut placed, [0.0, 0.0, 100.0, 10.0]));
        // 10% of the first box.
        assert!(claim(&mut placed, [90.0, 0.0, 190.0, 10.0]));
        // Another 10% would leave the first one 20% covered.
        assert!(!claim(&mut placed, [-90.0, 0.0, 10.0, 10.0]));
        // A small box wholly inside a large one.
        assert!(!claim(&mut placed, [40.0, 2.0, 44.0, 4.0]));
        assert_eq!(placed.len(), 2);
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
            let labels =
                place_shape_labels(&ShapePoints::default(), &camera, &regions, None, SIZES);
            assert_eq!(targets(&labels), [LabelTarget::Region(2)], "{shape:?}");
        }
    }

    #[test]
    fn selected_note_without_a_near_dot_gets_no_label() {
        let camera = camera(GraphShape::Brain);
        for points in [ShapePoints::default(), lit(&camera, [0.0, 0.0, -1.0])] {
            let labels = place_shape_labels(&points, &camera, &[], Some(&selected()), SIZES);
            assert!(labels.is_empty());
        }
    }
}
