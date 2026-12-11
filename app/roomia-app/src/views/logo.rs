use std::f32::consts::{FRAC_PI_2, PI};

use gpui::{IntoElement, ParentElement, PathBuilder, Styled, canvas, div, point, px};

use super::hsla;
use crate::theme::IconColors;

const BOX_SIZE: f32 = 512.0;
const GROUP_SCALE: f32 = 1.22;
const STROKE_RADIUS: f32 = 36.0;
const START: [f32; 2] = [133.0, 330.0];
const END: [f32; 2] = [267.0, 160.0];

fn transform([x, y]: [f32; 2]) -> [f32; 2] {
    [
        256.0 + (x - 212.5) * GROUP_SCALE,
        256.0 + (y - 245.0) * GROUP_SCALE,
    ]
}

fn cap([x, y]: [f32; 2], angle: f32) -> impl Iterator<Item = [f32; 2]> {
    const STEPS: u32 = 12;
    (1..STEPS).map(move |step| {
        let (sin, cos) = (angle - PI * step as f32 / STEPS as f32).sin_cos();
        [x + STROKE_RADIUS * cos, y + STROKE_RADIUS * sin]
    })
}

fn mark_outline() -> Vec<[f32; 2]> {
    const STEPS: u32 = 12;
    let mut inside = vec![[START[0] + STROKE_RADIUS, START[1]]];
    let mut outside = vec![[START[0] - STROKE_RADIUS, START[1]]];

    // Offset the cubic by its unit normal. Its end tangents align with the straight segments.
    for step in 0..=STEPS {
        let t = step as f32 / STEPS as f32;
        let u = 1.0 - t;
        let x = 133.0 * u.powi(3)
            + 3.0 * 133.0 * u * u * t
            + 3.0 * 163.0 * u * t * t
            + 209.0 * t.powi(3);
        let y = 232.0 * u.powi(3)
            + 3.0 * 192.0 * u * u * t
            + 3.0 * 160.0 * u * t * t
            + 160.0 * t.powi(3);
        let dx = 60.0 * u * t + 46.0 * t * t;
        let dy = -40.0 * u * u - 64.0 * u * t;
        let offset = STROKE_RADIUS / dx.hypot(dy);
        inside.push([x - dy * offset, y + dx * offset]);
        outside.push([x + dy * offset, y - dx * offset]);
    }

    inside.push([END[0], END[1] + STROKE_RADIUS]);
    outside.push([END[0], END[1] - STROKE_RADIUS]);
    let mut outline: Vec<_> = inside
        .into_iter()
        .chain(cap(END, FRAC_PI_2))
        .chain(outside.into_iter().rev())
        .chain(cap(START, PI))
        .map(transform)
        .collect();
    outline.push(outline[0]);
    outline
}

pub(super) fn logo(size: f32, colors: IconColors) -> impl IntoElement {
    let scale = size / BOX_SIZE;
    let [accent_x, accent_y] = transform([216.0, 216.0]);

    div()
        .relative()
        .flex_none()
        .size(px(size))
        .rounded(px(128.0 * scale))
        .bg(hsla(colors.bg))
        .child(
            canvas(
                |_, _, _| (),
                move |bounds, _, window, _| {
                    let outline = mark_outline();
                    let at = |[x, y]: [f32; 2]| bounds.origin + point(px(x * scale), px(y * scale));
                    let mut mark = PathBuilder::fill();
                    mark.move_to(at(outline[0]));
                    for &vertex in &outline[1..outline.len() - 1] {
                        mark.line_to(at(vertex));
                    }
                    mark.close();
                    if let Ok(path) = mark.build() {
                        window.paint_path(path, hsla(colors.mark));
                    }
                },
            )
            .size_full(),
        )
        .child(
            div()
                .absolute()
                .left(px(accent_x * scale))
                .top(px(accent_y * scale))
                .size(px(112.0 * GROUP_SCALE * scale))
                .rounded(px(34.0 * GROUP_SCALE * scale))
                .bg(hsla(colors.accent)),
        )
}

#[cfg(test)]
mod tests {
    use super::{BOX_SIZE, mark_outline};

    #[test]
    fn mark_outline_stays_inside_the_logo_box() {
        assert!(
            mark_outline()
                .into_iter()
                .flatten()
                .all(|coordinate| (0.0..=BOX_SIZE).contains(&coordinate))
        );
    }

    #[test]
    fn mark_outline_is_closed_and_has_enough_points() {
        let outline = mark_outline();
        assert!(outline.len() >= 20);
        assert_eq!(outline.first(), outline.last());
    }
}
