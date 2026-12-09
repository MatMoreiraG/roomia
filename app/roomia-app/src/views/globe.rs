//! A globe that turns with the Memory graph's continents painted on it: the same folders, in
//! the same colours and shapes as the biome map, wrapped around a sphere.

use std::{
    cell::RefCell,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use gpui::{
    FillOptions, FillRule, PathBuilder, PathStyle, Pixels, Point, Styled, Window, canvas, point, px,
};

use super::widgets::hsla;
use crate::{state::graph_map::BiomeMap, theme::Color};

/// Size of the square the corner globe sits in, in pixels.
pub(super) const GLOBE_SIZE: f32 = 104.0;
/// Radians per second around the globe's own axis (one turn in about 17 s).
const SPIN: f32 = 0.37;
/// Axis tilt toward the viewer, in radians.
const TILT: f32 = 0.41;
/// Where the globe stands when animations are off.
const REST_SPIN: f32 = 0.9;
const SAMPLES: usize = 48;
const LINE_WIDTH: f32 = 1.0;
/// The map's width spreads over this much longitude, leaving a sea gap where it wraps.
const LON_SPAN: f32 = 5.0;
/// The map's height spreads over this much latitude.
const LAT_SPAN: f32 = 2.3;

/// One folder's land on the sphere: rings of (latitude, longitude) in radians.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Land {
    pub color: Color,
    rings: Vec<Vec<[f32; 2]>>,
}

thread_local! {
    static LANDS: RefCell<Option<(u64, Arc<Vec<Land>>)>> = const { RefCell::new(None) };
}

/// The biome map's lands wrapped on the sphere, cached by the map's key and the colours.
pub(super) fn lands_of(map: &BiomeMap, color_of: impl Fn(&str) -> Color) -> Arc<Vec<Land>> {
    let colors: Vec<Color> = map.regions.iter().map(|r| color_of(&r.name)).collect();
    let key = colors.iter().fold(map.key, |hash, c| {
        (hash ^ (u64::from(c.r) << 16 | u64::from(c.g) << 8 | u64::from(c.b)))
            .wrapping_mul(0x100000001b3)
    });
    if let Some(found) = LANDS.with(|cell| {
        cell.borrow()
            .as_ref()
            .filter(|(k, _)| *k == key)
            .map(|(_, lands)| lands.clone())
    }) {
        return found;
    }
    let lands = Arc::new(wrap(
        map.regions
            .iter()
            .zip(&colors)
            .map(|(region, &color)| (color, region.contours.as_slice())),
    ));
    LANDS.with(|cell| *cell.borrow_mut() = Some((key, lands.clone())));
    lands
}

/// Wraps map-space rings onto the sphere (an equirectangular fit of their bounding box).
fn wrap<'a>(regions: impl Iterator<Item = (Color, &'a [Vec<[f32; 2]>])>) -> Vec<Land> {
    let regions: Vec<_> = regions.collect();
    let mut lo = [f32::MAX; 2];
    let mut hi = [f32::MIN; 2];
    for (_, rings) in &regions {
        for &[x, y] in rings.iter().flatten() {
            lo = [lo[0].min(x), lo[1].min(y)];
            hi = [hi[0].max(x), hi[1].max(y)];
        }
    }
    if lo[0] > hi[0] {
        return Vec::new();
    }
    let mid = [(lo[0] + hi[0]) / 2.0, (lo[1] + hi[1]) / 2.0];
    let span = [(hi[0] - lo[0]).max(1.0), (hi[1] - lo[1]).max(1.0)];
    regions
        .into_iter()
        .map(|(color, rings)| Land {
            color,
            rings: rings
                .iter()
                .filter(|ring| ring.len() >= 3)
                .map(|ring| {
                    ring.iter()
                        .map(|&[x, y]| {
                            [
                                -(y - mid[1]) / span[1] * LAT_SPAN,
                                (x - mid[0]) / span[0] * LON_SPAN,
                            ]
                        })
                        .collect()
                })
                .collect(),
        })
        .collect()
}

/// A point of the unit sphere (latitude, longitude, radians) seen after the globe turned by
/// `spin` radians: screen x and y in -1..1 (y down) and its depth (positive faces the viewer).
fn project(lat: f32, lon: f32, spin: f32) -> [f32; 3] {
    let (x, y, z) = (
        lat.cos() * (lon + spin).sin(),
        lat.sin(),
        lat.cos() * (lon + spin).cos(),
    );
    let (sin_t, cos_t) = TILT.sin_cos();
    let (y, z) = (y * cos_t - z * sin_t, y * sin_t + z * cos_t);
    [x, -y, z]
}

/// A land's rings at `spin` as unit-circle points. Rings wholly on the far side are left out; a
/// ring that crosses the horizon keeps its far points pushed onto the rim.
pub(super) fn visible_rings(land: &Land, spin: f32) -> Vec<Vec<[f32; 2]>> {
    land.rings
        .iter()
        .filter_map(|ring| {
            let points: Vec<[f32; 3]> = ring
                .iter()
                .map(|&[lat, lon]| project(lat, lon, spin))
                .collect();
            if points.iter().all(|p| p[2] < 0.0) {
                return None;
            }
            Some(
                points
                    .into_iter()
                    .map(|[x, y, z]| {
                        if z >= 0.0 {
                            [x, y]
                        } else {
                            let len = (x * x + y * y).sqrt();
                            if len > 1e-4 {
                                [x / len, y / len]
                            } else {
                                [1.0, 0.0]
                            }
                        }
                    })
                    .collect(),
            )
        })
        .collect()
}

/// The visible polylines of the faint grid at `spin`: five parallels and twelve meridians, only
/// the half that faces the viewer, as unit-circle points.
pub(super) fn wire(spin: f32) -> Vec<Vec<[f32; 2]>> {
    use std::f32::consts::{FRAC_PI_6, PI, TAU};
    let mut lines: Vec<Vec<[f32; 2]>> = Vec::new();
    let mut run = |samples: &mut dyn Iterator<Item = [f32; 3]>| {
        let mut current: Vec<[f32; 2]> = Vec::new();
        for [x, y, z] in samples {
            if z >= 0.0 {
                current.push([x, y]);
            } else if current.len() > 1 {
                lines.push(std::mem::take(&mut current));
            } else {
                current.clear();
            }
        }
        if current.len() > 1 {
            lines.push(current);
        }
    };
    for parallel in -2..=2 {
        let lat = parallel as f32 * FRAC_PI_6;
        run(&mut (0..=SAMPLES).map(|i| project(lat, TAU * i as f32 / SAMPLES as f32, spin)));
    }
    for meridian in 0..12 {
        let lon = meridian as f32 * FRAC_PI_6;
        run(&mut (0..=SAMPLES)
            .map(|i| project(-PI / 2.0 + PI * i as f32 / SAMPLES as f32, lon, spin)));
    }
    lines
}

fn spin_now() -> f32 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f32() * SPIN
}

/// Set by `paint`: a globe was drawn since the ticker last looked.
static PAINTED: AtomicBool = AtomicBool::new(false);

/// Whether a globe was painted since the last call, and clears the mark. The ticker owned by
/// `RoomiaApp` reads this: while it is true and motion is on, it repaints the root about every
/// 66 ms; when it is false the ticker ends, so nothing runs while no globe is on screen.
pub(super) fn visible_this_frame() -> bool {
    PAINTED.swap(false, Ordering::Relaxed)
}

/// Paints the globe centred at `center` with the given radius. It asks for no frame itself: the
/// app's globe ticker repaints at about 15 frames per second, and the spin reads the wall clock
/// so its speed does not depend on the frame rate.
pub(super) fn paint(
    window: &mut Window,
    center: Point<Pixels>,
    radius: f32,
    color: Color,
    lands: &[Land],
) {
    let at = |p: [f32; 2]| -> Point<Pixels> {
        point(center.x + px(p[0] * radius), center.y + px(p[1] * radius))
    };
    // Turning needs frames; with animations off (Light, reduce motion) the globe stands still
    // at a fixed angle and asks for none.
    PAINTED.store(true, Ordering::Relaxed);
    let moving = super::motion::moving();
    let spin = if moving { spin_now() } else { REST_SPIN };
    let circle = |path: &mut PathBuilder| {
        for i in 0..=SAMPLES * 2 {
            let a = std::f32::consts::TAU * i as f32 / (SAMPLES * 2) as f32;
            let p = at([a.cos(), a.sin()]);
            if i == 0 {
                path.move_to(p);
            } else {
                path.line_to(p);
            }
        }
    };
    let mut sea = PathBuilder::fill();
    circle(&mut sea);
    sea.close();
    if let Ok(path) = sea.build() {
        window.paint_path(path, hsla(color.alpha(0.12)));
    }
    let mut grid = PathBuilder::stroke(px(LINE_WIDTH));
    for line in wire(spin) {
        for (i, &p) in line.iter().enumerate() {
            if i == 0 {
                grid.move_to(at(p));
            } else {
                grid.line_to(at(p));
            }
        }
    }
    if let Ok(path) = grid.build() {
        window.paint_path(path, hsla(color.alpha(0.16)));
    }
    for land in lands {
        let rings = visible_rings(land, spin);
        if rings.is_empty() {
            continue;
        }
        let mut body = PathBuilder::fill().with_style(PathStyle::Fill(FillOptions {
            fill_rule: FillRule::NonZero,
        }));
        let mut coast = PathBuilder::stroke(px(LINE_WIDTH * 0.8));
        for ring in &rings {
            for (i, &p) in ring.iter().enumerate() {
                if i == 0 {
                    body.move_to(at(p));
                    coast.move_to(at(p));
                } else {
                    body.line_to(at(p));
                    coast.line_to(at(p));
                }
            }
            body.close();
            coast.line_to(at(ring[0]));
        }
        if let Ok(path) = body.build() {
            window.paint_path(path, hsla(land.color.alpha(0.55)));
        }
        if let Ok(path) = coast.build() {
            window.paint_path(path, hsla(land.color.alpha(0.95)));
        }
    }
    let mut rim = PathBuilder::stroke(px(LINE_WIDTH));
    circle(&mut rim);
    if let Ok(path) = rim.build() {
        window.paint_path(path, hsla(color.alpha(0.6)));
    }
}

/// The globe as an element: a square canvas.
pub(super) fn globe(color: Color, lands: Arc<Vec<Land>>) -> impl gpui::IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let radius = f32::from(bounds.size.width.min(bounds.size.height)) * 0.5 - 2.0;
            paint(window, bounds.center(), radius, color, &lands);
        },
    )
    .size(px(GLOBE_SIZE))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn square(color: Color) -> Vec<Land> {
        let ring = vec![[0.0, 0.0], [100.0, 0.0], [100.0, 100.0], [0.0, 100.0]];
        wrap(std::iter::once((color, std::slice::from_ref(&ring))))
    }

    #[test]
    fn every_drawn_point_is_inside_the_unit_circle() {
        let lands = square(Color::rgb(0x3388ff));
        for spin in [0.0, 1.0, 3.0, 6.0] {
            for line in wire(spin) {
                for [x, y] in line {
                    assert!(x * x + y * y <= 1.0 + 1e-4, "{x} {y}");
                }
            }
            for land in &lands {
                for [x, y] in visible_rings(land, spin).into_iter().flatten() {
                    assert!(x * x + y * y <= 1.0 + 1e-3, "{x} {y}");
                }
            }
        }
    }

    #[test]
    fn the_globe_draws_lines_and_they_change_as_it_turns() {
        let (a, b) = (wire(0.0), wire(0.5));
        assert!(!a.is_empty() && !b.is_empty());
        assert_ne!(a, b);
    }

    #[test]
    fn a_land_comes_around_and_hides_on_the_far_side() {
        // A small land at the map's left edge; a wide one gives the map its width.
        let small = vec![[0.0, 40.0], [8.0, 40.0], [8.0, 60.0], [0.0, 60.0]];
        let wide = vec![[0.0, 0.0], [100.0, 0.0], [100.0, 100.0], [0.0, 100.0]];
        let color = Color::rgb(0x3388ff);
        let lands = wrap(
            [
                (color, std::slice::from_ref(&small)),
                (color, std::slice::from_ref(&wide)),
            ]
            .into_iter(),
        );
        let seen: Vec<bool> = (0..24)
            .map(|i| !visible_rings(&lands[0], i as f32 * 0.27).is_empty())
            .collect();
        assert!(
            seen.iter().any(|&s| s) && seen.iter().any(|&s| !s),
            "{seen:?}"
        );
    }

    #[test]
    fn an_empty_map_wraps_to_no_land() {
        assert!(wrap(std::iter::empty()).is_empty());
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
