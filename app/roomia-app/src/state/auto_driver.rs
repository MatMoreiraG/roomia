//! The running app's side of Auto mode (H4b): owns the [`AutoController`], knobs in effect, knobs
//! waiting for a gesture to end, and the once-a-second frame statistics line. No GPUI and no
//! clock: the caller passes `now_s` (seconds on any monotonic clock) and says whether a drag,
//! pan or zoom runs. With an [`AutoStore`], Auto starts from last remembered dials
//! (`hardware-auto.toml` in the cache folder) or the first-start probe; `take_pending` (periodic
//! poll, never the render path) writes dials back when changed. Nothing here writes `hardware.toml`.

use super::hardware::{HardwareConfig, HardwareLevel, Knobs};
use super::hardware_auto::{AutoController, Dial};
use super::hardware_auto_store::AutoStore;
use super::sysload::SysSample;

/// Seconds between two statistics lines.
pub const STATS_EVERY_S: f64 = 1.0;

/// An interval between two renders above this many milliseconds is a slow frame: one period at
/// 30 fps plus 1 ms of timer jitter, so a 30 Hz display keeping up is not late.
pub const SLOW_INTERVAL_MS: f32 = 1000.0 / 30.0 + 1.0;

/// Frames seen since the last statistics line.
#[derive(Clone, Debug, Default, PartialEq)]
struct Window {
    frames: u32,
    sum_ms: f32,
    worst_ms: f32,
    /// Wall-clock milliseconds between consecutive renders that were part of a run of requested
    /// frames (see [`AutoDriver::note_continuing`]).
    intervals: Vec<f32>,
}

impl Window {
    /// `(p95, worst, count over SLOW_INTERVAL_MS, total)` of the intervals; `None` with none.
    fn interval_stats(&self) -> Option<(f32, f32, usize, usize)> {
        if self.intervals.is_empty() {
            return None;
        }
        let mut sorted = self.intervals.clone();
        sorted.sort_by(f32::total_cmp);
        let rank = (sorted.len() * 95).div_ceil(100).max(1);
        let slow = sorted.iter().filter(|&&ms| ms > SLOW_INTERVAL_MS).count();
        Some((
            sorted[rank - 1],
            sorted[sorted.len() - 1],
            slow,
            sorted.len(),
        ))
    }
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
    /// When the previous render ended, and whether a frame was asked for after it.
    last_render_at: Option<f64>,
    continuing: bool,
    /// Whether that frame was requested and unthrottled, so a late interval is a slow frame.
    paced: bool,
    stats_at: f64,
    /// Whether to return a statistics line (`ROOMIA_FRAME_STATS`).
    stats_on: bool,
    /// Where the dials are remembered between launches; `None` remembers nothing.
    store: Option<AutoStore>,
    /// The latest `now_s` seen by [`AutoDriver::finish_render`] or [`AutoDriver::sys`].
    now_s: f64,
}

impl AutoDriver {
    /// Starts from the file's config. When Auto is on, the dials start from the ones `store`
    /// remembers (clamped into `[auto]`); only when it remembers none is `probe` called for the
    /// first-start system sample. `[custom]` pins win over either.
    pub fn new(
        config: &HardwareConfig,
        store: Option<AutoStore>,
        probe: impl FnOnce() -> Option<SysSample>,
        stats_on: bool,
    ) -> Self {
        let auto = config.level == HardwareLevel::Auto;
        let mut controller = AutoController::from_config(config);
        if auto {
            match store.as_ref().and_then(AutoStore::stored) {
                Some(dials) => controller.set_dials(dials),
                None => {
                    if let Some(sample) = probe() {
                        controller.first_start_probe(&sample);
                    }
                }
            }
        }
        let mut driver = Self {
            controller,
            auto,
            active: config.knobs,
            pending: None,
            graph_ms: 0.0,
            window: Window::default(),
            last_render_at: None,
            continuing: false,
            paced: false,
            stats_at: 0.0,
            stats_on,
            store,
            now_s: 0.0,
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

    /// The preset Auto's graph dial stands at now (what the graph draws with under Auto).
    pub fn graph_preset(&self) -> super::hardware::Preset {
        self.controller.preset(Dial::Graph)
    }

    /// The Auto controller's status line, for the Settings Performance page.
    pub fn status_line(&self) -> String {
        self.controller.status_line()
    }

    #[cfg(test)]
    pub fn controller(&self) -> &AutoController {
        &self.controller
    }

    /// The file was read again: the controller restarts from new bounds and pins, and new effective
    /// knobs are returned when they differ from those in effect. A file edit is the owner's act, not
    /// a gesture's side effect, so it applies at once and drops anything pending. When Auto was on
    /// and still is, dials keep reached presets (clamped into new bounds), no first-start probe
    /// reruns, and new knobs wait for the gesture hold (`None` returned; [`AutoDriver::take_pending`]
    /// hands them over). When the file turns Auto on, dials start from remembered ones, if any.
    pub fn reload(&mut self, config: &HardwareConfig) -> Option<Knobs> {
        let keep = self.auto && config.level == HardwareLevel::Auto;
        let mut controller = AutoController::from_config(config);
        if keep {
            for dial in Dial::ALL {
                controller.set_preset(dial, self.controller.preset(dial));
            }
        } else if config.level == HardwareLevel::Auto
            && let Some(dials) = self.store.as_ref().and_then(AutoStore::stored)
        {
            controller.set_dials(dials);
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

    /// Says what the render about to finish follows: a paint that `requested` another frame, a
    /// drag (`dragging`), or neither. With either, time since the previous render counts as an
    /// interval; with neither the app went idle and the gap is not a slow frame. Auto only judges
    /// a requested frame's interval (a still pointer mid-drag renders nothing), and not while the
    /// window is `throttled` (GPUI caps an inactive or low-power window at 30 fps, too close to
    /// [`SLOW_INTERVAL_MS`] to tell from a slow one).
    pub fn note_continuing(&mut self, requested: bool, dragging: bool, throttled: bool) {
        self.continuing = requested || dragging;
        self.paced = requested && !throttled;
    }

    /// One render took `root_ms`; the frame cost is the larger of it and the graph's last frame.
    /// Auto gets that cost, or the interval since the previous render when a requested frame came
    /// late (over [`SLOW_INTERVAL_MS`]): presentation can be slow while the CPU work is cheap.
    /// Returns a statistics line when one is due.
    pub fn finish_render(
        &mut self,
        root_ms: f32,
        now_s: f64,
        config: &HardwareConfig,
    ) -> Option<String> {
        self.now_s = now_s;
        let ms = root_ms.max(std::mem::take(&mut self.graph_ms));
        self.window.frames += 1;
        self.window.sum_ms += ms;
        self.window.worst_ms = self.window.worst_ms.max(ms);
        let continuing = std::mem::take(&mut self.continuing);
        let paced = std::mem::take(&mut self.paced);
        let mut judged_ms = ms;
        if let Some(previous) = self.last_render_at.replace(now_s)
            && continuing
        {
            let interval = ((now_s - previous) * 1000.0) as f32;
            self.window.intervals.push(interval);
            // Only late intervals: an on-time one would hide a cheap frame from stepping up.
            if paced && interval > SLOW_INTERVAL_MS {
                judged_ms = ms.max(interval);
            }
        }
        if self.auto && self.controller.record_frame(judged_ms, now_s) {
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
        self.now_s = now_s;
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
    ///
    /// Called from the periodic poll, it also remembers Auto's dials in the store when they
    /// changed (at most once per `MIN_SAVE_GAP_S`, gesture or not).
    pub fn take_pending(&mut self, gesture: bool) -> Option<Knobs> {
        self.persist();
        if gesture {
            return None;
        }
        let knobs = self.pending.take()?;
        self.active = knobs;
        Some(knobs)
    }

    /// Writes the dials to the store when Auto is on and they changed; failures are ignored.
    fn persist(&mut self) {
        if !self.auto {
            return;
        }
        let dials = self.controller.dials();
        if let Some(store) = self.store.as_mut() {
            store.save_if_changed(dials, self.now_s);
        }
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
        let interval = match window.interval_stats() {
            Some((p95, worst, slow, total)) => format!(
                "interval p95 {p95:.1} ms, worst {worst:.1} ms, {slow} over {SLOW_INTERVAL_MS:.1} ms of {total}"
            ),
            None => "interval none".to_owned(),
        };
        Some(format!(
            "frames: {} in last second, mean {:.1} ms, worst {:.1} ms; {interval}; auto {}",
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
    use std::path::Path;

    use crate::state::hardware::{AutoBounds, Preset};
    use crate::state::hardware_auto::{AutoDials, SLOW_FRAME_MS, SLOW_STREAK_FRAMES};
    use crate::state::hardware_auto_store as store;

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
        let mut driver = AutoDriver::new(&config, None, || None, false);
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
        let mut driver = AutoDriver::new(&config, None, || None, false);
        slow_trace(&mut driver, &config, 0.0);
        let before = *driver.knobs();
        assert_eq!(driver.take_pending(true), None);
        assert_eq!(*driver.knobs(), before);
        assert!(driver.take_pending(false).is_some());
    }

    #[test]
    fn fast_renders_change_nothing() {
        let config = HardwareConfig::default();
        let mut driver = AutoDriver::new(&config, None, || None, false);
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
        let mut driver = AutoDriver::new(&config, None, || None, false);
        slow_trace(&mut driver, &config, 0.0);
        assert_eq!(driver.take_pending(false), None);
        assert_eq!(*driver.knobs(), config.knobs);
    }

    #[test]
    fn a_reload_applies_at_once_and_restarts_the_controller() {
        let config = HardwareConfig::default();
        let mut driver = AutoDriver::new(&config, None, || None, false);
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
        let mut driver = AutoDriver::new(&config, None, || None, false);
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
        let mut driver = AutoDriver::new(&config, None, || None, false);
        driver.reload(&config.clone());
        assert_eq!(driver.controller().preset(Dial::Graph), Preset::High);
    }

    fn remembered(graph: Preset, motion: Preset, live: Preset) -> AutoDials {
        AutoDials {
            graph,
            motion,
            live,
        }
    }

    fn weak_machine() -> Option<SysSample> {
        Some(SysSample {
            mem_available_mb: Some(128),
            ..SysSample::default()
        })
    }

    /// A store at `dir/hardware-auto.toml`, holding `dials` when given.
    fn store_in(dir: &Path, dials: Option<AutoDials>) -> AutoStore {
        let path = dir.join(store::FILE_NAME);
        if let Some(dials) = dials {
            store::save(&path, &dials).unwrap();
        }
        AutoStore::open(path)
    }

    #[test]
    fn auto_starts_from_the_remembered_dials_without_probing() {
        let dir = tempfile::tempdir().unwrap();
        let saved = remembered(Preset::Light, Preset::Medium, Preset::Light);
        let config = HardwareConfig::default();
        let driver = AutoDriver::new(
            &config,
            Some(store_in(dir.path(), Some(saved))),
            || panic!("no probe when dials are remembered"),
            false,
        );
        assert_eq!(driver.controller().dials(), saved);
        let mut expected = AutoController::from_config(&config);
        expected.set_dials(saved);
        assert_eq!(*driver.knobs(), expected.effective_knobs(&config));
    }

    #[test]
    fn a_missing_or_corrupt_file_falls_back_to_the_probe() {
        let dir = tempfile::tempdir().unwrap();
        let config = HardwareConfig::default();
        let missing = AutoDriver::new(
            &config,
            Some(store_in(dir.path(), None)),
            weak_machine,
            false,
        );
        assert_eq!(missing.controller().preset(Dial::Graph), Preset::Light);

        std::fs::write(dir.path().join(store::FILE_NAME), "graph = \"warp\"\n[[[").unwrap();
        let corrupt = AutoDriver::new(
            &config,
            Some(store_in(dir.path(), None)),
            weak_machine,
            false,
        );
        assert_eq!(corrupt.controller().preset(Dial::Graph), Preset::Light);
        assert!(corrupt.status_line().contains("first-start probe"));

        // No store at all: the probe as before.
        let none = AutoDriver::new(&config, None, weak_machine, false);
        assert_eq!(none.controller().preset(Dial::Live), Preset::Light);
    }

    #[test]
    fn remembered_dials_outside_the_bounds_are_clamped() {
        let dir = tempfile::tempdir().unwrap();
        let config = HardwareConfig {
            auto: AutoBounds {
                floor: Preset::Medium,
                ceiling: Preset::Max,
            },
            ..HardwareConfig::default()
        };
        let saved = remembered(Preset::Max, Preset::Light, Preset::High);
        let driver = AutoDriver::new(
            &config,
            Some(store_in(dir.path(), Some(saved))),
            || None,
            false,
        );
        assert_eq!(
            driver.controller().dials(),
            remembered(Preset::High, Preset::Medium, Preset::High)
        );
    }

    #[test]
    fn custom_pins_win_over_remembered_dials() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = HardwareConfig::default();
        config.knobs.graph_label_limit = 42;
        config.pinned.insert("graph.label_limit".to_owned());
        let saved = remembered(Preset::Light, Preset::Light, Preset::Light);
        let driver = AutoDriver::new(
            &config,
            Some(store_in(dir.path(), Some(saved))),
            || None,
            false,
        );
        assert_eq!(driver.knobs().graph_label_limit, 42);
        let light = crate::state::hardware::presets()[0].1;
        assert_eq!(driver.knobs().graph_max_nodes, light.graph_max_nodes);
    }

    #[test]
    fn changed_dials_are_written_at_the_poll_not_from_the_render_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(store::FILE_NAME);
        let config = HardwareConfig::default();
        let mut driver = AutoDriver::new(
            &config,
            Some(store_in(
                dir.path(),
                Some(remembered(Preset::High, Preset::High, Preset::High)),
            )),
            || None,
            false,
        );
        let now = slow_trace(&mut driver, &config, 10.0);
        // The render path lowered the dial but wrote nothing.
        assert_eq!(driver.controller().preset(Dial::Graph), Preset::Medium);
        assert_eq!(
            store::load(&path),
            Some(remembered(Preset::High, Preset::High, Preset::High))
        );
        // The poll writes, even while a gesture holds the knobs back.
        driver.sys(SysSample::default(), now, &config);
        assert_eq!(driver.take_pending(true), None);
        assert_eq!(
            store::load(&path),
            Some(remembered(Preset::Medium, Preset::High, Preset::High))
        );
        // The next launch starts there.
        let next = AutoDriver::new(&config, Some(store_in(dir.path(), None)), || None, false);
        assert_eq!(next.controller().preset(Dial::Graph), Preset::Medium);
    }

    #[test]
    fn unchanged_dials_are_not_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(store::FILE_NAME);
        let saved = remembered(Preset::Medium, Preset::High, Preset::Light);
        // A hand-made file with a marker comment that any rewrite would drop.
        std::fs::write(
            &path,
            "# marker\ngraph = \"medium\"\nmotion = \"high\"\nlive = \"light\"\n",
        )
        .unwrap();
        let config = HardwareConfig::default();
        let mut driver =
            AutoDriver::new(&config, Some(AutoStore::open(path.clone())), || None, false);
        assert_eq!(driver.controller().dials(), saved);
        for i in 0..50 {
            let now = f64::from(i);
            driver.finish_render(12.0, now, &config);
            driver.sys(SysSample::default(), now, &config);
            driver.take_pending(false);
        }
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .starts_with("# marker")
        );
    }

    #[test]
    fn auto_never_writes_hardware_toml() {
        let dir = tempfile::tempdir().unwrap();
        let hardware_path = dir.path().join("hardware.toml");
        let text = "level = \"auto\"\n\n[auto]\nfloor = \"light\"\nceiling = \"high\"\n";
        std::fs::write(&hardware_path, text).unwrap();
        let config = crate::state::hardware::load(&hardware_path);
        assert_eq!(config.level, HardwareLevel::Auto);
        let mut driver = AutoDriver::new(
            &config,
            Some(store_in(dir.path(), None)),
            weak_machine,
            false,
        );
        let mut now = 0.0;
        for _ in 0..3 {
            now = slow_trace(&mut driver, &config, now) + store::MIN_SAVE_GAP_S;
            driver.sys(SysSample::default(), now, &config);
            driver.take_pending(false);
        }
        driver.reload(&config);
        driver.take_pending(false);
        assert_eq!(std::fs::read_to_string(&hardware_path).unwrap(), text);
        let mut names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["hardware-auto.toml", "hardware.toml"]);
    }

    #[test]
    fn a_fixed_level_neither_reads_nor_writes_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(store::FILE_NAME);
        let config = HardwareConfig {
            level: HardwareLevel::High,
            ..HardwareConfig::default()
        };
        let mut driver = AutoDriver::new(
            &config,
            Some(store_in(dir.path(), None)),
            || panic!("no probe on a fixed level"),
            false,
        );
        driver.sys(SysSample::default(), 100.0, &config);
        driver.take_pending(false);
        assert!(!path.exists());
        assert_eq!(*driver.knobs(), config.knobs);
    }

    #[test]
    fn turning_auto_on_by_reload_starts_from_the_remembered_dials() {
        let dir = tempfile::tempdir().unwrap();
        let saved = remembered(Preset::Light, Preset::Medium, Preset::Medium);
        let fixed = HardwareConfig {
            level: HardwareLevel::High,
            ..HardwareConfig::default()
        };
        let mut driver = AutoDriver::new(
            &fixed,
            Some(store_in(dir.path(), Some(saved))),
            || None,
            false,
        );
        driver.reload(&HardwareConfig::default());
        assert_eq!(driver.controller().dials(), saved);
    }

    #[test]
    fn a_stats_line_comes_about_once_a_second_and_only_when_on() {
        let config = HardwareConfig::default();
        let mut on = AutoDriver::new(&config, None, || None, true);
        let mut off = AutoDriver::new(&config, None, || None, false);
        let mut lines = 0;
        for i in 1..=30 {
            let now = f64::from(i) * 0.1;
            lines += usize::from(on.finish_render(4.0, now, &config).is_some());
            assert_eq!(off.finish_render(4.0, now, &config), None);
        }
        assert_eq!(lines, 3);
        let line = on.finish_render(4.0, 4.0, &config).unwrap();
        assert!(line.contains("worst 4.0 ms"), "{line}");
        // No frame asked for another, so no interval was counted.
        assert!(line.contains("interval none"), "{line}");
    }

    /// The graph dial after a run of cheap CPU frames 80 ms apart.
    fn graph_after_late_frames(requested: bool, dragging: bool, throttled: bool) -> Preset {
        let config = HardwareConfig::default();
        let mut driver = AutoDriver::new(&config, None, || None, false);
        // One frame more than the streak: the first has no interval.
        for i in 0..=SLOW_STREAK_FRAMES {
            driver.note_continuing(requested, dragging, throttled);
            driver.finish_render(2.0, f64::from(i) * 0.08, &config);
        }
        driver.controller().preset(Dial::Graph)
    }

    #[test]
    fn late_requested_frames_lower_auto_even_when_the_cpu_is_cheap() {
        assert_eq!(graph_after_late_frames(true, false, false), Preset::Medium);
        assert_eq!(graph_after_late_frames(true, true, false), Preset::Medium);
        // Drag only (a still pointer), idle repaints (tickers) and a throttled window.
        assert_eq!(graph_after_late_frames(false, true, false), Preset::High);
        assert_eq!(graph_after_late_frames(false, false, false), Preset::High);
        assert_eq!(graph_after_late_frames(true, false, true), Preset::High);
    }

    #[test]
    fn frames_on_a_30_hz_display_are_not_late() {
        let config = HardwareConfig::default();
        let mut driver = AutoDriver::new(&config, None, || None, true);
        let mut line = None;
        for i in 0..=SLOW_STREAK_FRAMES {
            driver.note_continuing(true, false, false);
            line = driver.finish_render(2.0, f64::from(i) / 30.0, &config);
        }
        assert_eq!(driver.controller().preset(Dial::Graph), Preset::High);
        // The last frame lands on the 1 s mark, so it returns the line.
        let line = line.unwrap();
        assert!(line.contains(" 0 over 34.3 ms of 30"), "{line}");
    }

    #[test]
    fn intervals_count_only_after_a_frame_that_asked_for_another() {
        let config = HardwareConfig::default();
        let mut driver = AutoDriver::new(&config, None, || None, true);
        // Run of requested frames: 16 ms, 16 ms, then one 50 ms hitch.
        driver.finish_render(2.0, 0.100, &config);
        for at in [0.116, 0.132, 0.182] {
            driver.note_continuing(true, false, false);
            driver.finish_render(2.0, at, &config);
        }
        // The app goes idle for 5 s (the last frame asked for nothing), then wakes on an event:
        // that 5 s gap is not an interval.
        let line = driver.finish_render(2.0, 5.2, &config).unwrap();
        assert!(
            line.contains("interval p95 50.0 ms, worst 50.0 ms, 1 over 34.3 ms of 3"),
            "{line}"
        );
        assert!(line.contains("worst 2.0 ms"), "{line}");
    }
}
