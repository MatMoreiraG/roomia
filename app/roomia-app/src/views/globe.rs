//! A stippled globe that turns with the Memory graph's lands painted on it: the dotted sea and
//! continents of the World graph, one land per folder in its colour. No disk, grid or rim.

use std::{
    cell::{Cell, RefCell},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use gpui::{Bounds, Pixels, Styled, Window, canvas, fill, point, px, size};

use super::{GLOBE_FRAME, widgets::hsla};
use crate::{
    state::{
        graph_map::BiomeMap,
        graph_shape::{GraphShape, ShapeCloud},
    },
    theme::Color,
};

/// Size of the square the corner globe sits in, in pixels.
pub(super) const GLOBE_SIZE: f32 = 104.0;
/// Radians per second around the globe's own axis (about one turn in 3 minutes).
const YAW_RATE: f32 = 0.035;
/// Where the globe stands before it has turned.
const REST_YAW: f32 = 0.0;
const PITCH: f32 = -0.17;
const LENS: f32 = 10.0;
/// The projection scale as a share of the box's short side.
const SCALE: f32 = 0.47;
/// Every how many dots of the World cloud the small globe draws.
const SPACING: usize = 5;
/// Dots at this depth or behind are on the far side.
const FRONT: f32 = 0.096;
const STARS: u32 = 90;
/// The pointer picks a land's dot closer than this.
const HIT_RADIUS: f32 = 5.0;

/// One folder's land: the name shown over it and its colour.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Land {
    pub name: String,
    pub label: String,
    pub color: Color,
}

/// Where a land dot was painted, in window coordinates, and its land.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Hit {
    pub x: f32,
    pub y: f32,
    pub land: usize,
}

/// The map's lands, each in the colour `color_of` gives its name.
pub(super) fn lands_of(map: &BiomeMap, color_of: impl Fn(&str) -> Color) -> Arc<Vec<Land>> {
    Arc::new(
        map.regions
            .iter()
            .map(|region| Land {
                name: region.name.clone(),
                label: region.label.clone(),
                color: color_of(&region.name),
            })
            .collect(),
    )
}

/// The land whose nearest dot is under the pointer at (`x`, `y`).
pub(super) fn land_at(hits: &[Hit], x: f32, y: f32) -> Option<usize> {
    let mut best = None;
    let mut nearest = HIT_RADIUS;
    for hit in hits {
        let distance = (hit.x - x).hypot(hit.y - y);
        if distance < nearest {
            nearest = distance;
            best = Some(hit.land);
        }
    }
    best
}

thread_local! {
    static CLOUD: RefCell<Option<(usize, Arc<ShapeCloud>)>> = const { RefCell::new(None) };
    static TURN: Cell<(f32, Option<Instant>)> = const { Cell::new((REST_YAW, None)) };
}

fn cloud(regions: usize) -> Arc<ShapeCloud> {
    if let Some(found) = CLOUD.with(|cell| {
        cell.borrow()
            .as_ref()
            .filter(|(n, _)| *n == regions)
            .map(|(_, cloud)| cloud.clone())
    }) {
        return found;
    }
    let cloud = Arc::new(ShapeCloud::build(GraphShape::World, regions));
    CLOUD.with(|cell| *cell.borrow_mut() = Some((regions, cloud.clone())));
    cloud
}

/// The turn so far, advanced by the time since the last paint unless `held`.
fn turn(held: bool) -> f32 {
    let now = Instant::now();
    TURN.with(|cell| {
        let (mut yaw, last) = cell.get();
        if let Some(last) = last
            && !held
        {
            // A long pause (the window was hidden) does not make the globe jump.
            let elapsed = now.duration_since(last).min(GLOBE_FRAME * 3);
            yaw += elapsed.as_secs_f32() * YAW_RATE;
        }
        cell.set((yaw, Some(now)));
        yaw
    })
}

/// A point of the sphere after turning `yaw` and tilting by [`PITCH`]: screen offsets in units
/// of the scale, and its depth (positive faces the viewer).
fn project([x, y, z]: [f32; 3], yaw: f32) -> [f32; 3] {
    let (sin_y, cos_y) = yaw.sin_cos();
    let (sin_p, cos_p) = PITCH.sin_cos();
    let (x, z) = (x * cos_y + z * sin_y, z * cos_y - x * sin_y);
    let (y, depth) = (y * cos_p - z * sin_p, y * sin_p + z * cos_p);
    let k = LENS / (LENS - depth);
    [x * k, y * k, depth]
}

/// A value in 0..1 that depends only on `seed`, as the mockup scatters its stars.
fn random(seed: u32) -> f32 {
    let n = (f64::from(seed + 4) * 43.12).sin() * 15236.24;
    (n - n.floor()) as f32
}

static SPINNING: AtomicBool = AtomicBool::new(false);
static PAINTED: AtomicBool = AtomicBool::new(false);

/// Begins a root frame with the current focus, power, and motion policy.
pub(super) fn set_spinning(spinning: bool) {
    SPINNING.store(spinning, Ordering::Relaxed);
    PAINTED.store(false, Ordering::Relaxed);
}

/// Whether a spinning globe was painted since the ticker last looked.
pub(super) fn visible_this_frame() -> bool {
    PAINTED.swap(false, Ordering::Relaxed)
}

/// Paints the globe in `bounds`, the stars and sea in `muted`. A `hot` land is lit, the others
/// dim and the globe holds still. Returns where the land dots went, for hit testing. The app's
/// ticker repaints at 30 fps.
pub(super) fn paint(
    window: &mut Window,
    bounds: Bounds<Pixels>,
    muted: Color,
    lands: &[Land],
    hot: Option<usize>,
) -> Vec<Hit> {
    let moving = SPINNING.load(Ordering::Relaxed) && window.is_window_active();
    if moving {
        PAINTED.store(true, Ordering::Relaxed);
    }
    let yaw = turn(!moving || hot.is_some());
    let width = f32::from(bounds.size.width);
    let height = f32::from(bounds.size.height);
    let left = f32::from(bounds.origin.x);
    let top = f32::from(bounds.origin.y);
    let mut dot = |x: f32, y: f32, radius: f32, color: Color| {
        window.paint_quad(
            fill(
                Bounds {
                    origin: point(px(x - radius), px(y - radius)),
                    size: size(px(radius * 2.0), px(radius * 2.0)),
                },
                hsla(color),
            )
            .corner_radii(px(radius)),
        );
    };
    for i in 0..STARS {
        let side = if i % 7 == 0 { 1.6 } else { 1.0 };
        let x = left + random(i + 30) * width;
        let y = top + random(i + 600) * height;
        dot(x, y, side / 2.0, muted.alpha(0.07 + 0.29 * random(1000 + i)));
    }
    let scale = width.min(height) * SCALE;
    let diameter = (scale / 260.0).clamp(0.55, 1.9);
    let cloud = cloud(lands.len().max(1));
    let mut hits = Vec::new();
    let mut stipple = |points: &[[f32; 3]], radius: f32, color: Color, land: Option<usize>| {
        for &p in points.iter().step_by(SPACING) {
            let [x, y, z] = project(p, yaw);
            let x = left + width / 2.0 + x * scale;
            let y = top + height / 2.0 + y * scale;
            if z < FRONT || x < left || y < top || x > left + width || y > top + height {
                continue;
            }
            if let Some(land) = land {
                hits.push(Hit { x, y, land });
            }
            dot(x, y, radius * diameter * (0.64 + 0.36 * z), color);
        }
    };
    stipple(&cloud.background, 1.03, muted.alpha(0.45), None);
    for (i, (land, points)) in lands.iter().zip(&cloud.regions).enumerate() {
        let (radius, alpha) = match hot {
            Some(hot) if hot == i => (1.55, 1.0),
            Some(_) => (1.13, 0.10),
            None => (1.13, 0.88),
        };
        stipple(points, radius, land.color.alpha(alpha), Some(i));
    }
    hits
}

/// The globe as an element: a square canvas.
pub(super) fn globe(muted: Color, lands: Arc<Vec<Land>>) -> impl gpui::IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            paint(window, bounds, muted, &lands, None);
        },
    )
    .size(px(GLOBE_SIZE))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_nearest_dot_within_reach_picks_its_land() {
        let hits = [
            Hit {
                x: 10.0,
                y: 10.0,
                land: 0,
            },
            Hit {
                x: 13.0,
                y: 10.0,
                land: 1,
            },
        ];
        assert_eq!(land_at(&hits, 12.5, 10.0), Some(1));
        assert_eq!(land_at(&hits, 30.0, 10.0), None);
    }

    #[test]
    fn turning_half_way_round_hides_the_front() {
        let front = [0.0, 0.0, 0.98];
        assert!(project(front, 0.0)[2] > FRONT);
        assert!(project(front, std::f32::consts::PI)[2] < FRONT);
    }
}

#[cfg(test)]
mod painted_tests {
    use super::*;

    #[test]
    fn the_painted_mark_is_read_once() {
        PAINTED.store(true, Ordering::Relaxed);
        assert!(visible_this_frame());
        assert!(!visible_this_frame());
    }
}
