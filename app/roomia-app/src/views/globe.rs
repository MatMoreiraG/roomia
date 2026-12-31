//! Lightweight sidebar shape preview and the corner World globe.

use std::{
    cell::RefCell,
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
        graph_camera::{CameraProjection, GraphCamera},
        graph_map::BiomeMap,
        graph_prepare::ShapeBuffer,
        graph_shape::{GraphShape, ShapeCloud},
    },
    theme::{Color, Theme},
};

/// Size of the square the corner globe sits in, in pixels.
pub(super) const GLOBE_SIZE: f32 = 104.0;
/// Radians per second around the globe's own axis (about one turn in 3 minutes).
const YAW_RATE: f32 = 0.035;
/// Every how many dots of the World cloud the small globe draws.
const SPACING: usize = 5;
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

/// The radius and alpha of a Brain tissue dot at shape depth `z`, as `graph.js` shades it, for
/// the preview and the large view alike. The dots thin out towards the grooves and the outline,
/// and the far hemisphere fades behind the near one.
pub(super) fn brain_dot(projection: &CameraProjection, z: f32) -> (f32, f32) {
    let size = (projection.scale / 265.0).clamp(0.65, 1.8);
    (
        size * (0.68 + 0.61 * z.abs()),
        0.27 + 0.2 * projection.hemisphere_facing(z.signum()),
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
    static CORNER: RefCell<Preview> = RefCell::default();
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

#[derive(Default)]
pub(super) struct Preview {
    turn: f32,
    last: Option<Instant>,
    pub hits: Vec<Hit>,
    buffer: std::sync::Weak<ShapeBuffer>,
    theme: std::sync::Weak<Theme>,
    lands: Arc<Vec<Land>>,
}

impl Preview {
    pub fn lands(
        &mut self,
        buffer: &Arc<ShapeBuffer>,
        theme: &Arc<Theme>,
        build: impl FnOnce() -> Vec<Land>,
    ) -> Arc<Vec<Land>> {
        if self.buffer.as_ptr() != Arc::as_ptr(buffer) || self.theme.as_ptr() != Arc::as_ptr(theme)
        {
            self.buffer = Arc::downgrade(buffer);
            self.theme = Arc::downgrade(theme);
            self.lands = Arc::new(build());
        }
        self.lands.clone()
    }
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

impl Preview {
    /// Only the projection and hit positions change during rotation.
    pub(super) fn paint(
        &mut self,
        window: &mut Window,
        bounds: Bounds<Pixels>,
        muted: Color,
        lands: &[Land],
        hot: Option<usize>,
        shape_cloud: Option<&ShapeCloud>,
    ) {
        let moving = hot.is_none() && SPINNING.load(Ordering::Relaxed) && window.is_window_active();
        if moving {
            PAINTED.store(true, Ordering::Relaxed);
            let now = Instant::now();
            if let Some(last) = self.last.replace(now) {
                self.turn += now.duration_since(last).min(GLOBE_FRAME * 3).as_secs_f32() * YAW_RATE;
            }
        } else {
            self.last = None;
        }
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
            dot(
                x,
                y,
                side / 2.0,
                muted.alpha(0.07 + 0.29 * random(1000 + i)),
            );
        }
        let world;
        let cloud = match shape_cloud {
            Some(cloud) => cloud,
            None => {
                world = cloud(lands.len().max(1));
                &world
            }
        };
        let viewport = [width, height];
        let projection = GraphCamera::mini_preview(cloud.shape, self.turn)
            .mini_projection(cloud.shape, viewport);
        let diameter = (projection.scale / 260.0).clamp(0.55, 1.9);
        let spacing = if cloud.shape == GraphShape::Galaxy {
            1
        } else {
            SPACING
        };
        self.hits.clear();
        let mut stipple = |points: &[[f32; 3]], radius: f32, color: Color, land: Option<usize>| {
            for &p in points.iter().step_by(spacing) {
                let q = projection.project(p);
                if !projection.is_visible(q) {
                    continue;
                }
                let (x, y) = (left + q.x, top + q.y);
                if let Some(land) = land {
                    self.hits.push(Hit { x, y, land });
                }
                match cloud.shape {
                    GraphShape::World => {
                        dot(x, y, radius * diameter * (0.64 + 0.36 * q.depth), color)
                    }
                    GraphShape::Brain => {
                        let (size, alpha) = brain_dot(&projection, p[2]);
                        dot(x, y, radius * size, color.alpha(color.a * alpha))
                    }
                    GraphShape::Galaxy => dot(x, y, radius * 0.62, color),
                }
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
    }
}

/// The globe as an element: a square canvas.
pub(super) fn globe(muted: Color, lands: Arc<Vec<Land>>) -> impl gpui::IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            CORNER.with_borrow_mut(|preview| {
                preview.paint(window, bounds, muted, &lands, None, None)
            });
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
    fn brain_tissue_has_relief_and_a_fainter_far_hemisphere() {
        let projection =
            GraphCamera::overview(GraphShape::Brain).projection(GraphShape::Brain, [1200.0, 800.0]);
        let size = projection.scale / 265.0;
        let (crown, near) = brain_dot(&projection, 0.6);
        let (groove, _) = brain_dot(&projection, 0.1);
        let (mirrored, far) = brain_dot(&projection, -0.6);
        assert!((crown - size * 1.046).abs() < 1e-4);
        assert!((groove - size * 0.741).abs() < 1e-4);
        assert_eq!(mirrored, crown);
        assert!((near - 0.47).abs() < 1e-6);
        assert!((far - 0.07).abs() < 1e-6);

        let small = GraphCamera::mini_preview(GraphShape::Brain, 0.0)
            .mini_projection(GraphShape::Brain, [200.0, 200.0]);
        assert!((brain_dot(&small, 0.0).0 - 0.65 * 0.68).abs() < 1e-6);
    }

    #[test]
    fn a_frame_of_the_corner_globe_moves_a_dot_under_a_quarter_pixel() {
        assert!(YAW_RATE * GLOBE_SIZE / 2.0 * GLOBE_FRAME.as_secs_f32() < 0.25);
    }

    #[test]
    fn turning_half_way_round_hides_the_front() {
        let front = [0.0, 0.0, 0.98];
        let visible = |turn| {
            GraphCamera::mini_preview(GraphShape::World, turn)
                .mini_projection(GraphShape::World, [100., 100.])
                .project(front)
                .is_world_front()
        };
        assert!(visible(0.0));
        assert!(!visible(std::f32::consts::PI));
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
