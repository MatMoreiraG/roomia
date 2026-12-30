//! Motion and effects gates driven by the hardware `Knobs`. System reduce motion always wins.
//! `apply` runs once per frame in the main render; the draw helpers read the stored result.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::Instant;

use gpui::{IntoElement, Styled, canvas, px};

use crate::state::hardware::{HardwareLevel, Knobs, ShadowStyle};
use crate::theme::{Color, Colors};

/// CSS `cubic-bezier` control points of the mockup's transitions.
pub const EASE: [f32; 4] = [0.25, 0.1, 0.25, 1.0];
pub const EASE_IN_OUT: [f32; 4] = [0.42, 0.0, 0.58, 1.0];
pub const EASE_OUT: [f32; 4] = [0.18, 0.84, 0.23, 1.0];
pub const SPRING: [f32; 4] = [0.19, 0.88, 0.32, 1.2];
pub const LIFT: [f32; 4] = [0.28, 0.85, 0.27, 1.08];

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

/// The eased progress of an animation of `ms` that starts `delay_ms` after `at`.
pub fn eased(at: Instant, delay_ms: f32, ms: f32, curve: [f32; 4]) -> f32 {
    let elapsed = at.elapsed().as_secs_f32() * 1000.0;
    bezier(curve, (elapsed - delay_ms) / ms)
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
    // While the window is unfocused only the Max level's animations run (plan row 2); at High
    // only the graph keeps animating (see `graph_unfocused`).
    let focus = window_active || animate_unfocused(level);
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
    fn graph_unfocused_allows_high_and_max() {
        assert!(!graph_unfocused(HardwareLevel::Light));
        assert!(!graph_unfocused(HardwareLevel::Medium));
        assert!(graph_unfocused(HardwareLevel::High));
        assert!(graph_unfocused(HardwareLevel::Max));
    }
}
