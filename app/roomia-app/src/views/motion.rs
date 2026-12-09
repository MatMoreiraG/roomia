//! Motion and effects gates driven by the hardware `Knobs`. System reduce motion always wins.
//! `apply` runs once per frame in the main render; the draw helpers read the stored result.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use crate::state::hardware::{Knobs, ShadowStyle};

static MOTION: AtomicBool = AtomicBool::new(true);
static PULSE: AtomicBool = AtomicBool::new(true);
static SHADOWS: AtomicU8 = AtomicU8::new(2);

/// Animations (marquee, sidebar slide, room fade) may run.
pub fn motion_allowed(knobs: &Knobs, reduce_motion: bool) -> bool {
    knobs.animations && !reduce_motion
}

/// The merge pulse repeats only at the levels that draw full shadows (High, Max).
pub fn pulse_allowed(knobs: &Knobs, reduce_motion: bool) -> bool {
    motion_allowed(knobs, reduce_motion) && knobs.shadows == ShadowStyle::Full
}

/// The window may be see-through: the theme asks for it and the level allows it.
pub fn transparency_allowed(knobs: &Knobs, theme_enabled: bool) -> bool {
    theme_enabled && knobs.transparency
}

pub fn apply(knobs: &Knobs, reduce_motion: bool) {
    MOTION.store(motion_allowed(knobs, reduce_motion), Ordering::Relaxed);
    PULSE.store(pulse_allowed(knobs, reduce_motion), Ordering::Relaxed);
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
}
