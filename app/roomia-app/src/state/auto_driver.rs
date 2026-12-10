//! The running app's side of Auto mode (H4b): owns the [`AutoController`], the knobs in effect and
//! the knobs waiting for a gesture to end, and the once-a-second frame statistics line.
//!
//! Pure: no GPUI and no clock of its own. The caller passes `now_s` (seconds on any monotonic
//! clock) and says whether a drag, pan or zoom is running.

use super::hardware::{HardwareConfig, HardwareLevel, Knobs};
use super::hardware_auto::{AutoController, Dial};
use super::sysload::SysSample;

/// Seconds between two statistics lines.
pub const STATS_EVERY_S: f64 = 1.0;

/// Frames seen since the last statistics line.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Window {
    frames: u32,
    sum_ms: f32,
    worst_ms: f32,
}

#[derive(Clone, Debug)]
pub struct AutoDriver {
    controller: AutoController,
    /// Whether the file's level is Auto; otherwise the file's knobs are used untouched.
    auto: bool,
    /// The knobs the app draws and polls with now.
    active: Knobs,
    /// Knobs Auto chose that wait for the gesture in progress to end.
    pending: Option<Knobs>,
    /// The graph's build plus paint milliseconds of its last frame, taken by the next
    /// [`AutoDriver::finish_render`].
    graph_ms: f32,
    window: Window,
    stats_at: f64,
    /// Whether to return a statistics line (`ROOMIA_FRAME_STATS`).
    stats_on: bool,
}

impl AutoDriver {
    /// Starts from the file's config. `probe` is the first-start system sample, applied to the
    /// starting level when Auto is on.
    pub fn new(config: &HardwareConfig, probe: Option<&SysSample>, stats_on: bool) -> Self {
        let mut controller = AutoController::from_config(config);
        if let Some(sample) = probe {
            controller.first_start_probe(sample);
        }
        let auto = config.level == HardwareLevel::Auto;
        let mut driver = Self {
            controller,
            auto,
            active: config.knobs,
            pending: None,
            graph_ms: 0.0,
            window: Window::default(),
            stats_at: 0.0,
            stats_on,
        };
        driver.active = driver.effective(config);
        driver
    }

    fn effective(&self, config: &HardwareConfig) -> Knobs {
        if self.auto {
            self.controller.effective_knobs(config)
        } else {
            config.knobs
        }
    }

    /// The knobs in effect.
    pub fn knobs(&self) -> &Knobs {
        &self.active
    }

    /// The Auto controller's status line, for the Settings Performance page.
    pub fn status_line(&self) -> String {
        self.controller.status_line()
    }

    #[cfg(test)]
    pub fn controller(&self) -> &AutoController {
        &self.controller
    }

    /// The file was read again: the controller restarts from the new bounds and pins, and the new
    /// effective knobs are returned when they differ from the ones in effect. A file edit is the
    /// owner's act, not a gesture's side effect, so it applies at once and drops anything pending.
    ///
    /// When Auto was on and still is, the dials keep the presets Auto had reached (clamped into
    /// the new bounds), no first-start probe runs again, and the new knobs wait for the gesture
    /// hold like any other Auto change (`None` is returned; [`AutoDriver::take_pending`] hands
    /// them over).
    pub fn reload(&mut self, config: &HardwareConfig) -> Option<Knobs> {
        let keep = self.auto && config.level == HardwareLevel::Auto;
        let mut controller = AutoController::from_config(config);
        if keep {
            for dial in Dial::ALL {
                controller.set_preset(dial, self.controller.preset(dial));
            }
        }
        self.controller = controller;
        self.auto = config.level == HardwareLevel::Auto;
        self.pending = None;
        let knobs = self.effective(config);
        if keep {
            self.pending = (knobs != self.active).then_some(knobs);
            return None;
        }
        (knobs != self.active).then(|| {
            self.active = knobs;
            knobs
        })
    }

    /// The graph's last frame (build plus paint) in milliseconds, for the next render's frame.
    pub fn note_graph_ms(&mut self, ms: f32) {
        if ms > 0.0 {
            self.graph_ms = ms;
        }
    }

    /// One render took `root_ms`; the frame cost is the larger of it and the graph's last frame.
    /// Returns a statistics line when one is due.
    pub fn finish_render(
        &mut self,
        root_ms: f32,
        now_s: f64,
        config: &HardwareConfig,
    ) -> Option<String> {
        let ms = root_ms.max(std::mem::take(&mut self.graph_ms));
        self.window.frames += 1;
        self.window.sum_ms += ms;
        self.window.worst_ms = self.window.worst_ms.max(ms);
        if self.auto && self.controller.record_frame(ms, now_s) {
            self.stage(config);
        }
        self.stats_line(now_s)
    }

    /// A system sample arrived (the periodic poll). Returns a statistics line when one is due.
    pub fn sys(
        &mut self,
        sample: SysSample,
        now_s: f64,
        config: &HardwareConfig,
    ) -> Option<String> {
        if self.auto && self.controller.record_sys(sample, now_s) {
            self.stage(config);
        }
        self.stats_line(now_s)
    }

    fn stage(&mut self, config: &HardwareConfig) {
        let knobs = self.effective(config);
        self.pending = (knobs != self.active).then_some(knobs);
    }

    /// Takes the knobs waiting to apply, unless a drag, pan or zoom is running: they wait for the
    /// gesture to end so labels and limits do not change under the hand.
    pub fn take_pending(&mut self, gesture: bool) -> Option<Knobs> {
        if gesture {
            return None;
        }
        let knobs = self.pending.take()?;
        self.active = knobs;
        Some(knobs)
    }

    fn stats_line(&mut self, now_s: f64) -> Option<String> {
        if now_s - self.stats_at < STATS_EVERY_S {
            return None;
        }
        let window = std::mem::take(&mut self.window);
        self.stats_at = now_s;
        if !self.stats_on || window.frames == 0 {
            return None;
        }
        Some(format!(
            "frames: {} in last second, mean {:.1} ms, worst {:.1} ms; auto {}",
            window.frames,
            window.sum_ms / window.frames as f32,
            window.worst_ms,
            self.controller.status_line(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::hardware::Preset;
    use crate::state::hardware_auto::{SLOW_FRAME_MS, SLOW_STREAK_FRAMES};

    fn slow_trace(driver: &mut AutoDriver, config: &HardwareConfig, from: f64) -> f64 {
        let mut now = from;
        for _ in 0..SLOW_STREAK_FRAMES {
            now += 0.05;
            driver.note_graph_ms(SLOW_FRAME_MS + 15.0);
            driver.finish_render(2.0, now, config);
        }
        now
    }

    #[test]
    fn a_forced_slow_frame_trace_lowers_the_graph_dial_and_the_knobs_follow() {
        let config = HardwareConfig::default();
        let mut driver = AutoDriver::new(&config, None, false);
        let before = *driver.knobs();
        assert_eq!(driver.controller().preset(Dial::Graph), Preset::High);
        slow_trace(&mut driver, &config, 0.0);
        assert_eq!(driver.controller().preset(Dial::Graph), Preset::Medium);
        let after = driver.take_pending(false).expect("knobs changed");
        assert!(after.graph_max_nodes < before.graph_max_nodes);
        assert_eq!(*driver.knobs(), after);
        assert_eq!(driver.take_pending(false), None);
    }

    #[test]
    fn a_change_waits_for_the_gesture_to_end() {
        let config = HardwareConfig::default();
        let mut driver = AutoDriver::new(&config, None, false);
        slow_trace(&mut driver, &config, 0.0);
        let before = *driver.knobs();
        assert_eq!(driver.take_pending(true), None);
        assert_eq!(*driver.knobs(), before);
        assert!(driver.take_pending(false).is_some());
    }

    #[test]
    fn fast_renders_change_nothing() {
        let config = HardwareConfig::default();
        let mut driver = AutoDriver::new(&config, None, false);
        for i in 0..200 {
            driver.finish_render(3.0, f64::from(i) * 0.05, &config);
        }
        assert_eq!(driver.take_pending(false), None);
    }

    #[test]
    fn a_fixed_level_ignores_slow_frames() {
        let config = HardwareConfig {
            level: HardwareLevel::High,
            ..HardwareConfig::default()
        };
        let mut driver = AutoDriver::new(&config, None, false);
        slow_trace(&mut driver, &config, 0.0);
        assert_eq!(driver.take_pending(false), None);
        assert_eq!(*driver.knobs(), config.knobs);
    }

    #[test]
    fn a_reload_applies_at_once_and_restarts_the_controller() {
        let config = HardwareConfig::default();
        let mut driver = AutoDriver::new(&config, None, false);
        slow_trace(&mut driver, &config, 0.0);
        let mut next = config.clone();
        next.level = HardwareLevel::Light;
        next.knobs = crate::state::hardware::presets()[0].1;
        let knobs = driver.reload(&next).expect("light differs from high");
        assert_eq!(knobs, next.knobs);
        assert_eq!(driver.take_pending(false), None);
    }

    #[test]
    fn an_unrelated_reload_keeps_the_dial_down_and_waits_for_the_gesture() {
        let config = HardwareConfig::default();
        let mut driver = AutoDriver::new(&config, None, false);
        slow_trace(&mut driver, &config, 0.0);
        assert!(driver.take_pending(false).is_some());
        let lowered = *driver.knobs();
        assert_eq!(driver.controller().preset(Dial::Graph), Preset::Medium);
        let mut next = config.clone();
        next.knobs.terminal_scrollback += 1;
        assert_eq!(driver.reload(&next), None);
        assert_eq!(driver.controller().preset(Dial::Graph), Preset::Medium);
        assert_eq!(*driver.knobs(), lowered);
        assert_eq!(driver.take_pending(true), None);
        let applied = driver
            .take_pending(false)
            .expect("the edit applies after the gesture");
        assert!(applied.graph_max_nodes < config.knobs.graph_max_nodes);
        assert_eq!(applied.terminal_scrollback, next.knobs.terminal_scrollback);
    }

    #[test]
    fn a_reload_does_not_probe_again() {
        let config = HardwareConfig::default();
        let mut driver = AutoDriver::new(&config, None, false);
        driver.reload(&config.clone());
        assert_eq!(driver.controller().preset(Dial::Graph), Preset::High);
    }

    #[test]
    fn a_stats_line_comes_about_once_a_second_and_only_when_on() {
        let config = HardwareConfig::default();
        let mut on = AutoDriver::new(&config, None, true);
        let mut off = AutoDriver::new(&config, None, false);
        let mut lines = 0;
        for i in 1..=30 {
            let now = f64::from(i) * 0.1;
            lines += usize::from(on.finish_render(4.0, now, &config).is_some());
            assert_eq!(off.finish_render(4.0, now, &config), None);
        }
        assert_eq!(lines, 3);
        let line = on.finish_render(4.0, 4.0, &config).unwrap();
        assert!(line.contains("worst 4.0 ms"), "{line}");
    }
}
