//! Motion and effects gates driven by the hardware `Knobs`. System reduce motion always wins.
//! `apply` runs once per frame in the main render; the draw helpers read the stored result.

use std::f32::consts::{SQRT_2, TAU};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use gpui::{
    AnyElement, Bounds, ContentMask, Div, IntoElement, PathBuilder, Pixels, Point, Styled, Window,
    canvas, div, point, prelude::*, px, relative, size,
};

use super::widgets::{Effect, effect, hsla};
use crate::state::hardware::{HardwareLevel, Knobs, ShadowStyle};
use crate::theme::{Color, Colors, Side, Theme};

/// CSS `cubic-bezier` control points of the mockup's transitions.
pub const EASE: [f32; 4] = [0.25, 0.1, 0.25, 1.0];
pub const EASE_IN_OUT: [f32; 4] = [0.42, 0.0, 0.58, 1.0];
pub const EASE_OUT: [f32; 4] = [0.18, 0.84, 0.23, 1.0];
pub const SPRING: [f32; 4] = [0.19, 0.88, 0.32, 1.2];
pub const LIFT: [f32; 4] = [0.28, 0.85, 0.27, 1.08];
/// The dock's lift in the Orbit and Prism styles, and the theme reveals.
pub const ORBIT_LIFT: [f32; 4] = [0.76, 0.01, 0.17, 1.0];
pub const PRISM_LIFT: [f32; 4] = [0.67, 0.02, 0.13, 1.0];
pub const REVEAL: [f32; 4] = [0.58, 0.0, 0.17, 1.0];

/// The value of `cubic-bezier(curve)` at the time `x` of 0..1.
pub fn bezier([x1, y1, x2, y2]: [f32; 4], x: f32) -> f32 {
    if x <= 0.0 {
        return 0.0;
    }
    if x >= 1.0 {
        return 1.0;
    }
    let at = |a: f32, b: f32, s: f32| {
        let r = 1.0 - s;
        3.0 * r * r * s * a + 3.0 * r * s * s * b + s * s * s
    };
    let (mut low, mut high) = (0.0_f32, 1.0_f32);
    for _ in 0..20 {
        let middle = (low + high) * 0.5;
        if at(x1, x2, middle) < x {
            low = middle;
        } else {
            high = middle;
        }
    }
    at(y1, y2, (low + high) * 0.5)
}

/// The animation speed, 0 to 2 (`ROOMIA_MOTION_SPEED`); 0 turns motion off.
pub fn speed() -> f32 {
    static SPEED: OnceLock<f32> = OnceLock::new();
    *SPEED.get_or_init(|| parse_speed(std::env::var("ROOMIA_MOTION_SPEED").ok().as_deref()))
}

fn parse_speed(value: Option<&str>) -> f32 {
    value
        .and_then(|value| value.parse::<f32>().ok())
        .filter(|value| value.is_finite())
        .map_or(1.0, |value| value.clamp(0.0, 2.0))
}

/// The milliseconds of animation time since `at`, at the chosen speed.
pub fn since(at: Instant) -> f32 {
    at.elapsed().as_secs_f32() * 1000.0 * speed()
}

/// The eased progress of an animation of `ms` that starts `delay_ms` after `at`.
pub fn eased(at: Instant, delay_ms: f32, ms: f32, curve: [f32; 4]) -> f32 {
    bezier(curve, (since(at) - delay_ms) / ms)
}

/// The style of one cue (`lift`, `picker`, `page`, `theme`, `activity`): the chosen style,
/// unless `ROOMIA_MOTION_CUES` (`page=Orbit,theme=Calm`) overrides it. With no style chosen,
/// `activity` is Spectrum (the Prism particles). Off and Calm override the cues.
pub(super) fn cue(name: &str) -> Effect {
    let style = effect();
    static CUES: OnceLock<String> = OnceLock::new();
    let cues = CUES.get_or_init(|| std::env::var("ROOMIA_MOTION_CUES").unwrap_or_default());
    static CHOSEN: OnceLock<bool> = OnceLock::new();
    let chosen = *CHOSEN.get_or_init(|| {
        let value = std::env::var("ROOMIA_MOTION_STYLE").ok();
        value.as_deref().and_then(parse_style).is_some()
    });
    resolve_cue(style, chosen, cues, name)
}

/// `cue` for the global `style`; `chosen` is whether the user named that style.
fn resolve_cue(style: Effect, chosen: bool, cues: &str, name: &str) -> Effect {
    if matches!(style, Effect::Off | Effect::Calm) {
        return style;
    }
    let fallback = if name == "activity" && !chosen {
        Effect::Prism
    } else {
        style
    };
    cue_override(cues, name).unwrap_or(fallback)
}

fn cue_override(cues: &str, name: &str) -> Option<Effect> {
    let (_, value) = cues
        .split(',')
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, _)| key.trim() == name)?;
    parse_style(value.trim())
}

fn parse_style(value: &str) -> Option<Effect> {
    match value {
        "Off" => Some(Effect::Off),
        "Calm" => Some(Effect::Calm),
        "Kinetic" => Some(Effect::Kinetic),
        "Orbit" => Some(Effect::Orbit),
        "Prism" => Some(Effect::Prism),
        _ => None,
    }
}

/// Where CSS `perspective(distance)` draws a point, both relative to the perspective origin.
pub fn project(distance: f32, [x, y, z]: [f32; 3]) -> [f32; 2] {
    let scale = distance / (distance - z).max(distance * 0.1);
    [x * scale, y * scale]
}

fn circle([x, y]: [f32; 2], radius: f32) -> Vec<[f32; 2]> {
    (0..128)
        .map(|i| {
            let (sin, cos) = (TAU * i as f32 / 128.0).sin_cos();
            [x + radius * cos, y + radius * sin]
        })
        .collect()
}

/// A canvas over its whole parent that only paints.
fn overlay(paint: impl FnOnce(Bounds<Pixels>, &mut Window) + 'static) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| paint(bounds, window),
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

/// Paints `color` over the part of `area` outside the closed polygon `hole`.
fn paint_outside(window: &mut Window, area: Bounds<Pixels>, hole: &[Point<Pixels>], color: Color) {
    let reach = px(4.0 * f32::from(area.size.width).max(f32::from(area.size.height)));
    let (left, top) = (area.left() - reach, area.top() - reach);
    let (right, bottom) = (area.right() + reach, area.bottom() + reach);
    let mut path = PathBuilder::fill();
    path.add_polygon(
        &[
            point(left, top),
            point(right, top),
            point(right, bottom),
            point(left, bottom),
        ],
        true,
    );
    // Filled even-odd, so the inner contour is a hole.
    if hole.len() > 2 {
        path.add_polygon(hole, true);
    }
    if let Ok(path) = path.build() {
        window.with_content_mask(Some(ContentMask { bounds: area }), |window| {
            window.paint_path(path, hsla(color));
        });
    }
}

fn placed(origin: Point<Pixels>, points: &[[f32; 2]]) -> Vec<Point<Pixels>> {
    points
        .iter()
        .map(|[x, y]| origin + point(px(*x), px(*y)))
        .collect()
}

/// Stands in for CSS `clip-path` and subtree transforms, which GPUI lacks: paints `color`
/// outside the polygon `shape` gives for the parent's width and height. Nothing is resized.
pub fn cover(
    color: Color,
    shape: impl FnOnce(f32, f32) -> Vec<[f32; 2]> + 'static,
) -> impl IntoElement {
    overlay(move |area, window| {
        let points = shape(f32::from(area.size.width), f32::from(area.size.height));
        paint_outside(window, area, &placed(area.origin, &points), color);
    })
}

/// A view switch: when it started and its direction (1 towards a later tab, -1 back).
#[derive(Clone, Copy)]
pub struct Turn {
    pub at: Instant,
    pub dir: f32,
}

/// How long each style's page transition lasts (`motion.js` `pageMotion`).
fn turn_ms(style: Effect) -> f32 {
    match style {
        Effect::Off => 0.0,
        Effect::Calm => 135.0,
        Effect::Kinetic => 470.0,
        Effect::Orbit => 630.0,
        Effect::Prism => 730.0,
    }
}

/// Draws `content` as it turns into view (`motion.js` `pageMotion`). The content keeps its size,
/// so no terminal is resized.
pub(super) fn page(
    content: impl IntoElement,
    turn: Option<Turn>,
    style: Effect,
    theme: &Theme,
) -> Div {
    let frame = || {
        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .relative()
            .flex()
            .flex_col()
    };
    let outer = frame();
    let inner = frame().child(content);
    let Some(Turn { at, dir }) = turn else {
        return outer.child(inner);
    };
    let ms = since(at);
    let total = turn_ms(style);
    if ms >= total {
        return outer.child(inner);
    }
    let paper = theme.colors.base;
    let outer = outer.overflow_hidden().child(frames());
    match style {
        Effect::Off => outer.child(inner),
        Effect::Calm => outer.child(inner.opacity(0.66 + 0.34 * bezier(EASE_OUT, ms / total))),
        Effect::Kinetic => {
            let t = bezier(SPRING, ms / total);
            let shift = dir * 0.07 * (1.0 - t);
            // The 96% scale, as the edges it leaves bare.
            let inset = 0.02 * (1.0 - t);
            outer
                .child(inner.left(relative(shift)).opacity(t.clamp(0.0, 1.0)))
                .when(inset > 0.0, |el| {
                    el.child(cover(paper, move |w, h| {
                        let (left, right) = ((shift + inset) * w, (shift + 1.0 - inset) * w);
                        let (top, bottom) = (inset * h, (1.0 - inset) * h);
                        vec![[left, top], [right, top], [right, bottom], [left, bottom]]
                    }))
                })
        }
        Effect::Orbit => {
            let t = bezier(EASE_OUT, ms / total);
            let (z, angle, opacity) = if t < 0.78 {
                let u = t / 0.78;
                let angle = -dir * 28.0 + (1.0 + dir * 28.0) * u;
                (-360.0 + 372.0 * u, angle, 0.1 + 0.9 * u)
            } else {
                let u = (t - 0.78) / 0.22;
                (12.0 * (1.0 - u), 1.0 - u, 1.0)
            };
            let (sin, cos) = angle.to_radians().sin_cos();
            outer
                .child(inner.opacity(opacity.clamp(0.0, 1.0)))
                .child(cover(paper, move |w, h| {
                    [[-0.5, -0.5], [0.5, -0.5], [0.5, 0.5], [-0.5, 0.5]]
                        .map(|[x, y]: [f32; 2]| {
                            let (x, y) = (x * w, y * h);
                            let [x, y] = project(1100.0, [x * cos, y, z - x * sin]);
                            [w * 0.5 + x, h * 0.5 + y]
                        })
                        .to_vec()
                }))
        }
        Effect::Prism => {
            let t = bezier(EASE_OUT, ms / total);
            let x = if dir > 0.0 { 0.15 } else { 0.85 };
            outer
                .child(inner)
                .when(ms < 670.0, |el| {
                    el.child(super::jobs::sweep(theme, ms / 670.0))
                })
                .child(cover(paper, move |w, h| {
                    circle([x * w, 0.1 * h], 1.47 * t * w.hypot(h) / SQRT_2)
                }))
        }
    }
}

/// The shape of the new theme at `q` (0 to 1) of a reveal in a `w` by `h` window.
fn reveal_shape(style: Effect, q: f32, w: f32, h: f32) -> Vec<[f32; 2]> {
    let blend = |from: [[f32; 2]; 4], to: [[f32; 2]; 4], t: f32| -> Vec<[f32; 2]> {
        from.iter()
            .zip(to)
            .map(|(a, b)| {
                [
                    (a[0] + (b[0] - a[0]) * t) * w,
                    (a[1] + (b[1] - a[1]) * t) * h,
                ]
            })
            .collect()
    };
    match style {
        Effect::Kinetic => circle(
            [0.87 * w, 0.1 * h],
            1.45 * bezier(REVEAL, q) * w.hypot(h) / SQRT_2,
        ),
        // CSS eases every keyframe segment of an animation on its own.
        Effect::Orbit => {
            let diamond = [[0.5, 0.0], [0.87, 0.5], [0.5, 1.0], [0.13, 0.5]];
            if q < 0.45 {
                blend([[0.5, 0.5]; 4], diamond, bezier(REVEAL, q / 0.45))
            } else {
                let end = [[1.3, -0.65], [1.55, 1.25], [-0.35, 1.65], [-0.5, -0.25]];
                blend(diamond, end, bezier(REVEAL, (q - 0.45) / 0.55))
            }
        }
        Effect::Prism => blend(
            [[-0.3, 0.0], [-0.04, 0.0], [-0.3, 1.0], [-0.3, 1.0]],
            [[-0.3, 0.0], [1.3, 0.0], [1.04, 1.0], [-0.3, 1.0]],
            bezier(REVEAL, q),
        ),
        Effect::Off | Effect::Calm => Vec::new(),
    }
}

/// How long each style's theme reveal lasts.
fn reveal_ms(style: Effect) -> f32 {
    match style {
        Effect::Off => 0.0,
        Effect::Calm => 140.0,
        _ => 830.0,
    }
}

/// The reveal that leaves `old` for the theme chosen `at`. It takes the place of one still
/// running; `None` with motion off, so that one ends too.
pub(super) fn start_reveal(
    old: &Arc<Theme>,
    style: Effect,
    at: Instant,
) -> Option<(Instant, Arc<Theme>)> {
    (style != Effect::Off).then(|| (at, old.clone()))
}

/// The window-wide reveal of a new theme (`motion.css` colour reveals), `None` once it is over.
/// GPUI keeps no picture of the last frame, so outside the growing shape the old theme's window,
/// bar and sidebar are painted flat.
pub(super) fn theme_reveal(
    at: Instant,
    old: &Theme,
    now: &Theme,
    sidebar_open: bool,
) -> Option<AnyElement> {
    let style = theme_style();
    let ms = since(at);
    let total = reveal_ms(style);
    if ms >= total {
        return None;
    }
    let q = ms / total;
    let alpha = if style == Effect::Calm {
        1.0 - bezier(REVEAL, q)
    } else {
        1.0
    };
    let (base, sidebar) = (old.colors.base, old.colors.sidebar);
    let sizes = now.sizes.clone();
    let bar_height = now.sizes.top_bar_height;
    let right = now.layout.sidebar_side == Side::Right;
    let paint = overlay(move |area, window| {
        let (w, h) = (f32::from(area.size.width), f32::from(area.size.height));
        let hole = placed(area.origin, &reveal_shape(style, q, w, h));
        paint_outside(window, area, &hole, base.fade(alpha));
        let top = Bounds::new(area.origin, size(area.size.width, px(bar_height)));
        paint_outside(window, top, &hole, sidebar.fade(alpha));
        if sidebar_open {
            let sidebar_width = sizes.sidebar_width_at(f32::from(window.viewport_size().width));
            let x = if right { w - sidebar_width } else { 0.0 };
            let side = Bounds::new(
                area.origin + point(px(x), px(0.0)),
                size(px(sidebar_width), area.size.height),
            );
            paint_outside(window, side, &hole, sidebar.fade(alpha));
        }
    });
    Some(
        div()
            .absolute()
            .inset_0()
            .child(paint)
            .child(frames())
            .into_any_element(),
    )
}

/// Linear interpolation between keyframes of `(offset, value)`.
pub fn keyframes(frames: &[(f32, f32)], t: f32) -> f32 {
    for pair in frames.windows(2) {
        let [(from, a), (to, b)] = [pair[0], pair[1]];
        if t <= to {
            return a + (b - a) * ((t - from) / (to - from));
        }
    }
    frames.last().map_or(0.0, |frame| frame.1)
}

/// `color-mix(in srgb, to t, from)`.
pub fn mix(from: Color, to: Color, t: f32) -> Color {
    let t = t.clamp(0.0, 1.0);
    let channel = |a: u8, b: u8| (f32::from(a) + (f32::from(b) - f32::from(a)) * t).round() as u8;
    Color {
        r: channel(from.r, to.r),
        g: channel(from.g, to.g),
        b: channel(from.b, to.b),
        a: from.a + (to.a - from.a) * t,
    }
}

/// The mockup's `blue`, `cyan` and `purple`: the theme has them as vault folder colours.
pub fn blue(colors: &Colors) -> Color {
    colors.folder_color("modules")
}

pub fn cyan(colors: &Colors) -> Color {
    colors.folder_color("sessions")
}

pub fn purple(colors: &Colors) -> Color {
    colors.folder_color("programs")
}

/// Asks for the next frame while it is in the tree; a running transition draws it.
pub fn frames() -> impl IntoElement {
    canvas(
        |_, _, _| (),
        |_, _, window, _| window.request_animation_frame(),
    )
    .absolute()
    .size(px(0.0))
}

static MOTION: AtomicBool = AtomicBool::new(true);
static PULSE: AtomicBool = AtomicBool::new(true);
static SHADOWS: AtomicU8 = AtomicU8::new(2);
static THEME_STYLE: AtomicU8 = AtomicU8::new(Effect::Off as u8);

/// CSS `cubic-bezier(x1, y1, x2, y2)` at the time fraction `t`.
pub fn cubic_bezier(x1: f32, y1: f32, x2: f32, y2: f32, t: f32) -> f32 {
    let at = |a: f32, b: f32, u: f32| {
        let v = 1.0 - u;
        3.0 * v * v * u * a + 3.0 * v * u * u * b + u * u * u
    };
    let t = t.clamp(0.0, 1.0);
    // `x` grows with the curve's parameter, so bisection finds the one at `t`.
    let (mut low, mut high) = (0.0_f32, 1.0_f32);
    for _ in 0..20 {
        let mid = (low + high) / 2.0;
        if at(x1, x2, mid) < t {
            low = mid;
        } else {
            high = mid;
        }
    }
    at(y1, y2, (low + high) / 2.0)
}

/// Animations (marquee, sidebar slide, room fade) may run.
pub fn motion_allowed(knobs: &Knobs, reduce_motion: bool) -> bool {
    knobs.animations && !reduce_motion
}

/// The merge pulse repeats only at the levels that draw full shadows (High, Max).
pub fn pulse_allowed(knobs: &Knobs, reduce_motion: bool) -> bool {
    motion_allowed(knobs, reduce_motion) && knobs.shadows == ShadowStyle::Full
}

/// The theme reveal may play. It is one short answer to a choice, not an ambient animation,
/// so window focus has no say.
fn reveal_allowed(knobs: &Knobs, reduce_motion: bool, speed: f32) -> bool {
    motion_allowed(knobs, reduce_motion) && speed > 0.0
}

/// Whether the frame-requesting animations other than the graph (marquee, merge pulse, globe
/// ticker) may run while the window is unfocused, for this level (plan row 2: Light and Medium
/// have no animation, High only the graph, Max all).
pub fn animate_unfocused(level: HardwareLevel) -> bool {
    matches!(level, HardwareLevel::Max)
}

/// Whether the graph may request frames while the window is unfocused, for this level (plan
/// row 2: at High only the graph, at Max all).
pub fn graph_unfocused(level: HardwareLevel) -> bool {
    matches!(level, HardwareLevel::High | HardwareLevel::Max)
}

/// The window may be see-through: the theme asks for it and the level allows it.
pub fn transparency_allowed(knobs: &Knobs, theme_enabled: bool) -> bool {
    theme_enabled && knobs.transparency
}

pub fn apply(knobs: &Knobs, reduce_motion: bool, level: HardwareLevel, window_active: bool) {
    // `cue` reads `MOTION`, so the reveal's style is taken before focus narrows it.
    MOTION.store(
        reveal_allowed(knobs, reduce_motion, speed()),
        Ordering::Relaxed,
    );
    THEME_STYLE.store(cue("theme") as u8, Ordering::Relaxed);
    // While the window is unfocused only the Max level's animations run (plan row 2); at High
    // only the graph keeps animating (see `graph_unfocused`).
    let focus = (window_active || animate_unfocused(level)) && speed() > 0.0;
    MOTION.store(
        motion_allowed(knobs, reduce_motion) && focus,
        Ordering::Relaxed,
    );
    PULSE.store(
        pulse_allowed(knobs, reduce_motion) && focus,
        Ordering::Relaxed,
    );
    SHADOWS.store(knobs.shadows as u8, Ordering::Relaxed);
}

/// The theme reveal's style, from the last `apply`; focus does not turn it off.
pub(super) fn theme_style() -> Effect {
    let stored = THEME_STYLE.load(Ordering::Relaxed);
    [Effect::Calm, Effect::Kinetic, Effect::Orbit, Effect::Prism]
        .into_iter()
        .find(|style| *style as u8 == stored)
        .unwrap_or(Effect::Off)
}

pub fn moving() -> bool {
    MOTION.load(Ordering::Relaxed)
}

pub fn pulsing() -> bool {
    PULSE.load(Ordering::Relaxed)
}

/// Whether a card keeps its drop shadow: Soft (Medium) and Full do, Flat does not.
pub fn shadow_allowed(style: ShadowStyle) -> bool {
    style != ShadowStyle::Flat
}

/// Whether a card keeps its glow: only Full (High, Max) does; Soft keeps the shadow alone.
pub fn glow_allowed(style: ShadowStyle) -> bool {
    style == ShadowStyle::Full
}

/// The drop shadow, from the style stored by `apply`.
pub fn shadow() -> bool {
    shadow_allowed(stored_style())
}

/// The glow, from the style stored by `apply`.
pub fn glow() -> bool {
    glow_allowed(stored_style())
}

fn stored_style() -> ShadowStyle {
    match SHADOWS.load(Ordering::Relaxed) {
        0 => ShadowStyle::Flat,
        1 => ShadowStyle::Soft,
        _ => ShadowStyle::Full,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::hardware::{Preset, presets};

    #[test]
    fn soft_keeps_the_shadow_but_not_the_glow_and_flat_neither() {
        assert!(shadow_allowed(ShadowStyle::Soft));
        assert!(!glow_allowed(ShadowStyle::Soft));
        assert!(!shadow_allowed(ShadowStyle::Flat));
        assert!(!glow_allowed(ShadowStyle::Flat));
        assert!(shadow_allowed(ShadowStyle::Full) && glow_allowed(ShadowStyle::Full));
    }

    fn knobs(preset: Preset) -> Knobs {
        presets().into_iter().find(|(p, _)| *p == preset).unwrap().1
    }

    #[test]
    fn light_has_no_motion_and_reduce_motion_wins() {
        let light = knobs(Preset::Light);
        assert!(!motion_allowed(&light, false));
        assert!(!pulse_allowed(&light, false));
        assert!(!transparency_allowed(&light, true));
        for p in [Preset::Medium, Preset::High, Preset::Max] {
            assert!(!motion_allowed(&knobs(p), true));
            assert!(!pulse_allowed(&knobs(p), true));
        }
    }

    #[test]
    fn medium_animates_without_pulse_and_high_pulses() {
        assert!(motion_allowed(&knobs(Preset::Medium), false));
        assert!(!pulse_allowed(&knobs(Preset::Medium), false));
        assert!(pulse_allowed(&knobs(Preset::High), false));
        assert!(pulse_allowed(&knobs(Preset::Max), false));
    }

    #[test]
    fn animate_unfocused_allows_only_max() {
        assert!(!animate_unfocused(HardwareLevel::Light));
        assert!(!animate_unfocused(HardwareLevel::Medium));
        assert!(!animate_unfocused(HardwareLevel::High));
        assert!(animate_unfocused(HardwareLevel::Max));
    }

    #[test]
    fn speed_and_cue_overrides_are_read() {
        assert_eq!(parse_speed(None), 1.0);
        assert_eq!(parse_speed(Some("5")), 2.0);
        assert_eq!(parse_speed(Some("0")), 0.0);
        assert_eq!(parse_speed(Some("fast")), 1.0);
        assert!(cue_override("page=Orbit, theme=Calm", "theme") == Some(Effect::Calm));
        assert!(cue_override("page=Orbit", "lift").is_none());
    }

    #[test]
    fn activity_is_spectrum_until_the_user_chooses() {
        let kinetic = Effect::Kinetic;
        assert!(resolve_cue(kinetic, false, "", "activity") == Effect::Prism);
        for name in ["lift", "picker", "page", "theme", "queue", "message"] {
            assert!(resolve_cue(kinetic, false, "", name) == kinetic);
        }
        assert!(resolve_cue(kinetic, false, "page=Orbit", "activity") == Effect::Prism);
        assert!(resolve_cue(kinetic, false, "activity=fast", "activity") == Effect::Prism);
        assert!(resolve_cue(kinetic, false, "activity=Kinetic", "activity") == kinetic);
        assert!(resolve_cue(kinetic, false, "activity=Off", "activity") == Effect::Off);
        assert!(resolve_cue(kinetic, true, "", "activity") == kinetic);
        assert!(resolve_cue(Effect::Orbit, true, "", "activity") == Effect::Orbit);
        // Reduced motion and speed 0 reach `cue` as Off.
        for style in [Effect::Off, Effect::Calm] {
            assert!(resolve_cue(style, false, "activity=Prism", "activity") == style);
            assert!(resolve_cue(style, false, "", "activity") == style);
        }
    }

    #[test]
    fn a_theme_change_starts_the_reveal_whatever_has_focus() {
        // Neither window nor element focus is an input, so an open dialog changes nothing.
        assert!(reveal_allowed(&knobs(Preset::Medium), false, 1.0));
        let old = Arc::new(Theme::default());
        let at = Instant::now();
        let (started, from) = start_reveal(&old, Effect::Kinetic, at).unwrap();
        assert_eq!(started, at);
        assert!(Arc::ptr_eq(&from, &old));
    }

    #[test]
    fn off_and_speed_zero_start_no_reveal() {
        assert!(!reveal_allowed(&knobs(Preset::Medium), false, 0.0));
        assert!(!reveal_allowed(&knobs(Preset::Medium), true, 1.0));
        assert!(!reveal_allowed(&knobs(Preset::Light), false, 1.0));
        let old = Arc::new(Theme::default());
        assert!(start_reveal(&old, Effect::Off, Instant::now()).is_none());
    }

    #[test]
    fn a_second_change_replaces_the_reveal_and_it_ends() {
        let (first, second) = (Arc::new(Theme::default()), Arc::new(Theme::default()));
        let at = Instant::now();
        let mut reveal = start_reveal(&first, Effect::Kinetic, at);
        assert!(reveal.is_some());
        let later = at + std::time::Duration::from_millis(10);
        reveal = start_reveal(&second, Effect::Kinetic, later);
        let (started, from) = reveal.unwrap();
        assert_eq!(started, later);
        assert!(Arc::ptr_eq(&from, &second));
        for style in [Effect::Calm, Effect::Kinetic, Effect::Orbit, Effect::Prism] {
            // Past this time `theme_reveal` draws nothing and the app drops the reveal.
            assert!(reveal_ms(style) > 0.0 && reveal_ms(style) <= 830.0);
        }
    }

    #[test]
    fn graph_unfocused_allows_high_and_max() {
        assert!(!graph_unfocused(HardwareLevel::Light));
        assert!(!graph_unfocused(HardwareLevel::Medium));
        assert!(graph_unfocused(HardwareLevel::High));
        assert!(graph_unfocused(HardwareLevel::Max));
    }
}
