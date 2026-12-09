//! A small decorative globe that turns in a corner of the Memory graph.

use std::{sync::OnceLock, time::Instant};

use gpui::{PathBuilder, Pixels, Point, Styled, Window, canvas, point, px};

use super::widgets::hsla;
use crate::theme::Color;

/// Size of the square the globe sits in, in pixels.
pub(super) const GLOBE_SIZE: f32 = 76.0;
/// Radians per second around the globe's own axis (one turn in about 17 s).
const SPIN: f32 = 0.37;
/// Axis tilt toward the viewer, in radians.
const TILT: f32 = 0.41;
const SAMPLES: usize = 48;
const LINE_WIDTH: f32 = 1.0;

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

/// The visible polylines of the globe at `spin`: five parallels and twelve meridians, only the
/// half that faces the viewer, as unit-circle points.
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
        run(&mut (0..=SAMPLES)
            .map(|i| project(lat, TAU * i as f32 / SAMPLES as f32, spin)));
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

/// Paints the globe centred at `center` with the given radius, and asks for the next frame
/// while the window is visible so it keeps turning.
pub(super) fn paint(window: &mut Window, center: Point<Pixels>, radius: f32, color: Color) {
    let at = |p: [f32; 2]| -> Point<Pixels> {
        point(center.x + px(p[0] * radius), center.y + px(p[1] * radius))
    };
    let mut rim = PathBuilder::stroke(px(LINE_WIDTH));
    for i in 0..=SAMPLES * 2 {
        let a = std::f32::consts::TAU * i as f32 / (SAMPLES * 2) as f32;
        let p = at([a.cos(), a.sin()]);
        if i == 0 {
            rim.move_to(p);
        } else {
            rim.line_to(p);
        }
    }
    if let Ok(path) = rim.build() {
        window.paint_path(path, hsla(color.alpha(0.55)));
    }
    let mut grid = PathBuilder::stroke(px(LINE_WIDTH));
    for line in wire(spin_now()) {
        for (i, &p) in line.iter().enumerate() {
            if i == 0 {
                grid.move_to(at(p));
            } else {
                grid.line_to(at(p));
            }
        }
    }
    if let Ok(path) = grid.build() {
        window.paint_path(path, hsla(color.alpha(0.4)));
    }
    if window.is_visible() {
        window.request_animation_frame();
    }
}

/// The globe as an element: a square canvas in a corner of the graph.
pub(super) fn globe(color: Color) -> impl gpui::IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let radius = f32::from(bounds.size.width.min(bounds.size.height)) * 0.5 - 2.0;
            paint(window, bounds.center(), radius, color);
        },
    )
    .size(px(GLOBE_SIZE))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_drawn_point_is_inside_the_unit_circle() {
        for spin in [0.0, 1.0, 3.0, 6.0] {
            for line in wire(spin) {
                for [x, y] in line {
                    assert!(x * x + y * y <= 1.0 + 1e-4, "{x} {y}");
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
    fn a_full_turn_of_a_meridian_set_looks_the_same() {
        // Meridians are every 30 degrees, so a 30 degree turn leaves the same grid.
        let a: usize = wire(0.0).iter().map(Vec::len).sum();
        let b: usize = wire(std::f32::consts::FRAC_PI_6).iter().map(Vec::len).sum();
        assert!(a.abs_diff(b) < 4, "{a} {b}");
    }
}
