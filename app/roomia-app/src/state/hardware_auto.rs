#![allow(dead_code)]
//! Pure Auto hardware controller (H3; wired into the app in H4b).
//!
//! Three independent dials ([`Dial::Graph`], [`Dial::Motion`], [`Dial::Live`]) each sit at a
//! [`Preset`] bounded by [`AutoBounds`]: Auto never steps above `ceiling`, so it never reaches
//! `Max` unless `ceiling == Max`. [`AutoController::record_frame`] reacts to sustained slow /
//! fast frames with hysteresis; [`AutoController::record_sys`] reacts to sustained system load.
//! Upward moves are probes, rate-limited by a 600 s cooldown with back-off: a probe that is
//! immediately followed by slow frames freezes frame-driven moves instead of flapping.
//! [`AutoController::effective_knobs`] merges the dials onto a base config while leaving every
//! pinned (`[custom]`) knob untouched.

use std::collections::BTreeSet;

use super::hardware::{AutoBounds, HardwareConfig, Knobs, Preset, presets};
use super::sysload::SysSample;

/// Frame times above this many milliseconds count as slow.
pub const SLOW_FRAME_MS: f32 = 20.0;
/// Frame times below this many milliseconds count as fast.
pub const FAST_FRAME_MS: f32 = 8.0;
/// Consecutive slow frames needed before a dial steps down.
pub const SLOW_STREAK_FRAMES: u32 = 30;
/// Consecutive fast frames needed before a dial probes back up.
pub const FAST_STREAK_FRAMES: u32 = 180;
/// Minimum seconds between upward probe moves.
pub const PROBE_COOLDOWN_S: f64 = 600.0;
/// Cap on the exponential back-off after failed probes.
pub const MAX_PROBE_BACKOFF_S: f64 = 3_600.0;
/// Consecutive bad system samples needed before a dial steps down.
pub const SYS_BAD_STREAK: u32 = 3;
/// Consecutive good system samples needed before a dial steps back up.
pub const SYS_GOOD_STREAK: u32 = 3;
/// Process CPU percent (of one core) that counts as high system load.
pub const SYS_CPU_PCT_HIGH: f32 = 100.0;
/// Load ratio (runnable tasks per core) that counts as high system load.
pub const SYS_LOAD_RATIO_HIGH: f32 = 1.0;
/// Available memory in MiB below which system load counts as high.
pub const SYS_MEM_LOW_MB: u64 = 512;
/// Available memory in MiB below which the first-start probe lowers the start by one step.
pub const PROBE_MEM_LOW_MB: u64 = 1_024;
/// Available memory in MiB below which the first-start probe lowers the start by two steps.
pub const PROBE_MEM_SEVERE_MB: u64 = 512;
/// Load ratio at which the first-start probe lowers the start by one step.
pub const PROBE_LOAD_HIGH: f32 = 1.0;
/// Load ratio at which the first-start probe lowers the start by two steps.
pub const PROBE_LOAD_SEVERE: f32 = 2.0;

/// Which GPU class Auto's first-start hardware probe picks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gpu {
    Integrated,
    Discrete,
}

/// Pure GPU decision for the first-start hardware probe.
///
/// `cards` is a list of `(name, is_discrete)` pairs.
/// - With no discrete card, pick [`Gpu::Integrated`].
/// - On a desktop (`!is_laptop`) with a discrete card, pick [`Gpu::Discrete`].
/// - On a laptop (`is_laptop`) with a discrete card, pick [`Gpu::Discrete`] on mains power
///   (`on_mains`) and [`Gpu::Integrated`] on battery (`!on_mains`).
pub fn choose_gpu(cards: &[(&str, bool)], on_mains: bool, is_laptop: bool) -> Gpu {
    let has_discrete = cards.iter().any(|(_, is_discrete)| *is_discrete);
    if !has_discrete {
        return Gpu::Integrated;
    }
    if !is_laptop || on_mains {
        Gpu::Discrete
    } else {
        Gpu::Integrated
    }
}

/// Runs [`choose_gpu`] only when `setting` is `"auto"` and `already_probed` is `false`.
/// Never overrides an explicit `"integrated"` or `"discrete"` setting.
pub fn probe_gpu(
    setting: &str,
    already_probed: bool,
    cards: &[(&str, bool)],
    on_mains: bool,
    is_laptop: bool,
) -> Option<Gpu> {
    if setting != "auto" || already_probed {
        return None;
    }
    Some(choose_gpu(cards, on_mains, is_laptop))
}

/// One independently adjusted part of the hardware presets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Dial {
    Graph,
    Motion,
    Live,
}

impl Dial {
    /// Every dial, in the order frame-driven moves prefer them.
    pub const ALL: [Dial; 3] = [Dial::Graph, Dial::Motion, Dial::Live];

    /// The dial's name, as used in knob keys (`graph.…`, `motion.…`, `live.…`).
    pub fn name(self) -> &'static str {
        match self {
            Dial::Graph => "graph",
            Dial::Motion => "motion",
            Dial::Live => "live",
        }
    }
}

/// The three dials on their own: what Auto remembers between launches
/// (`hardware_auto_store`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AutoDials {
    pub graph: Preset,
    pub motion: Preset,
    pub live: Preset,
}

/// The Auto controller: current preset per dial plus the hysteresis, probe back-off and
/// system-load streak state. `now_s` arguments are seconds on any monotonic clock the
/// caller chooses; only differences between calls matter.
#[derive(Clone, Debug)]
pub struct AutoController {
    pub graph: Preset,
    pub motion: Preset,
    pub live: Preset,
    pub bounds: AutoBounds,
    /// Canonical pinned knob keys (from `[custom]`), mirrored from the base config by
    /// [`AutoController::from_config`]; `effective_knobs` honours the union with its input.
    pub pinned: BTreeSet<String>,
    /// Why the dials last moved (or were held back by probe back-off).
    pub last_reason: Option<String>,
    slow_streak: u32,
    fast_streak: u32,
    sys_bad_streak: u32,
    sys_good_streak: u32,
    /// When the last upward probe move happened; a sustained slow streak within
    /// [`PROBE_COOLDOWN_S`] of it means the probe failed.
    last_up_at: Option<f64>,
    /// No frame-driven moves before this time (failed-probe freeze).
    freeze_until: f64,
    /// No upward moves before this time (probe cooldown).
    next_up_at: f64,
    failed_probes: u32,
    probe_applied: bool,
}

fn preset_index(preset: Preset) -> usize {
    match preset {
        Preset::Light => 0,
        Preset::Medium => 1,
        Preset::High => 2,
        Preset::Max => 3,
    }
}

fn preset_at(index: usize) -> Preset {
    match index.min(3) {
        0 => Preset::Light,
        1 => Preset::Medium,
        2 => Preset::High,
        _ => Preset::Max,
    }
}

fn preset_name(preset: Preset) -> &'static str {
    match preset {
        Preset::Light => "light",
        Preset::Medium => "medium",
        Preset::High => "high",
        Preset::Max => "max",
    }
}

fn normalized_bounds(bounds: AutoBounds) -> AutoBounds {
    if bounds.floor > bounds.ceiling {
        AutoBounds {
            floor: bounds.ceiling,
            ceiling: bounds.floor,
        }
    } else {
        bounds
    }
}

fn clamped(preset: Preset, bounds: AutoBounds) -> Preset {
    preset.min(bounds.ceiling).max(bounds.floor)
}

/// The built-in knobs for `preset`. `presets()` lists Light..Max in order.
fn knobs_for(preset: Preset) -> Knobs {
    presets()[preset_index(preset)].1
}

impl Default for AutoController {
    fn default() -> Self {
        Self::new(AutoBounds::default())
    }
}

impl AutoController {
    /// Starts every dial at `High` clamped into `bounds`, with no pinned keys.
    pub fn new(bounds: AutoBounds) -> Self {
        let bounds = normalized_bounds(bounds);
        let start = clamped(Preset::High, bounds);
        Self {
            graph: start,
            motion: start,
            live: start,
            bounds,
            pinned: BTreeSet::new(),
            last_reason: None,
            slow_streak: 0,
            fast_streak: 0,
            sys_bad_streak: 0,
            sys_good_streak: 0,
            last_up_at: None,
            freeze_until: f64::NEG_INFINITY,
            next_up_at: f64::NEG_INFINITY,
            failed_probes: 0,
            probe_applied: false,
        }
    }

    /// Starts at the clamped `High` with the given pinned keys already recorded.
    pub fn with_pinned(bounds: AutoBounds, pinned: BTreeSet<String>) -> Self {
        let mut controller = Self::new(bounds);
        controller.pinned = pinned;
        controller
    }

    /// Starts from a parsed config: its `[auto]` bounds and `[custom]` pinned keys.
    pub fn from_config(base: &HardwareConfig) -> Self {
        Self::with_pinned(base.auto, base.pinned.clone())
    }

    /// Starts from a config and applies the first-start probe for `sample`.
    pub fn from_config_with_probe(base: &HardwareConfig, sample: &SysSample) -> Self {
        let mut controller = Self::from_config(base);
        controller.first_start_probe(sample);
        controller
    }

    /// Starts with `bounds` / `pinned` and applies the first-start probe for `sample`.
    pub fn new_with_probe(
        bounds: AutoBounds,
        pinned: BTreeSet<String>,
        sample: &SysSample,
    ) -> Self {
        let mut controller = Self::with_pinned(bounds, pinned);
        controller.first_start_probe(sample);
        controller
    }

    /// Lowers the start when the machine looks weak: one step for low available memory
    /// (under [`PROBE_MEM_LOW_MB`]) or a load ratio of [`PROBE_LOAD_HIGH`] or more, two
    /// steps for under [`PROBE_MEM_SEVERE_MB`] or a load ratio of [`PROBE_LOAD_SEVERE`] or
    /// more, never below `floor`. Applied once; later calls change nothing. Returns
    /// whether any dial moved.
    pub fn first_start_probe(&mut self, sample: &SysSample) -> bool {
        if self.probe_applied {
            return false;
        }
        self.probe_applied = true;
        let severe = sample
            .mem_available_mb
            .is_some_and(|mb| mb < PROBE_MEM_SEVERE_MB)
            || sample
                .load_ratio
                .is_some_and(|ratio| ratio >= PROBE_LOAD_SEVERE);
        let mild = !severe
            && (sample
                .mem_available_mb
                .is_some_and(|mb| mb < PROBE_MEM_LOW_MB)
                || sample
                    .load_ratio
                    .is_some_and(|ratio| ratio >= PROBE_LOAD_HIGH));
        let steps = if severe {
            2
        } else if mild {
            1
        } else {
            0
        };
        if steps == 0 {
            return false;
        }
        let mut changed = false;
        for dial in Dial::ALL {
            for _ in 0..steps {
                changed |= self.step_down(dial);
            }
        }
        if changed {
            self.last_reason = Some(format!(
                "first-start probe: low memory or high load, started {steps} step(s) lower"
            ));
        }
        changed
    }

    /// The current preset of `dial`.
    pub fn preset(&self, dial: Dial) -> Preset {
        match dial {
            Dial::Graph => self.graph,
            Dial::Motion => self.motion,
            Dial::Live => self.live,
        }
    }

    /// The three dials as they stand now.
    pub fn dials(&self) -> AutoDials {
        AutoDials {
            graph: self.graph,
            motion: self.motion,
            live: self.live,
        }
    }

    /// Starts from remembered dials instead of the probe: each one is capped at `High` (a start
    /// is never `Max`, as in [`AutoController::new`]) and clamped into `bounds`. The first-start
    /// probe counts as done, so a later [`AutoController::first_start_probe`] changes nothing.
    pub fn set_dials(&mut self, dials: AutoDials) {
        self.set_preset(Dial::Graph, dials.graph.min(Preset::High));
        self.set_preset(Dial::Motion, dials.motion.min(Preset::High));
        self.set_preset(Dial::Live, dials.live.min(Preset::High));
        self.probe_applied = true;
    }

    /// Sets `dial` to `preset`, clamped into `bounds` so the invariant always holds.
    pub fn set_preset(&mut self, dial: Dial, preset: Preset) {
        let preset = clamped(preset, self.bounds);
        match dial {
            Dial::Graph => self.graph = preset,
            Dial::Motion => self.motion = preset,
            Dial::Live => self.live = preset,
        }
    }

    /// Records one frame time. Sustained slow frames (over [`SLOW_FRAME_MS`] for
    /// [`SLOW_STREAK_FRAMES`] in a row) step `graph`, then `motion`, down toward `floor`;
    /// brief spikes never reach the streak and change nothing. Sustained fast frames
    /// (under [`FAST_FRAME_MS`] for [`FAST_STREAK_FRAMES`] in a row) probe one dial back
    /// up toward `ceiling`, at most once per [`PROBE_COOLDOWN_S`]; a probe followed by
    /// sustained slow frames freezes frame-driven moves for a back-off that doubles per
    /// failed probe (capped at [`MAX_PROBE_BACKOFF_S`]), so a borderline machine changes
    /// at most once in any 600 s window. Returns whether any dial changed.
    pub fn record_frame(&mut self, frame_ms: f32, now_s: f64) -> bool {
        if !frame_ms.is_finite() || !now_s.is_finite() {
            return false;
        }
        if frame_ms > SLOW_FRAME_MS {
            self.fast_streak = 0;
            self.slow_streak += 1;
            if self.slow_streak < SLOW_STREAK_FRAMES {
                return false;
            }
            self.slow_streak = 0;
            if let Some(up_at) = self.last_up_at
                && now_s - up_at < PROBE_COOLDOWN_S
            {
                // The probe up did not stick: hold still instead of flapping back
                // down, and back off longer each time this happens.
                self.failed_probes += 1;
                let shift = self.failed_probes.saturating_sub(1).min(3) as i32;
                let backoff = (PROBE_COOLDOWN_S * 2f64.powi(shift)).min(MAX_PROBE_BACKOFF_S);
                self.freeze_until = now_s + backoff;
                self.next_up_at = self.freeze_until;
                self.last_up_at = None;
                self.last_reason = Some(format!(
                    "slow frames right after a probe up: backing off {backoff:.0}s"
                ));
                return false;
            }
            if now_s < self.freeze_until {
                return false;
            }
            let dial = if self.graph > self.bounds.floor {
                Dial::Graph
            } else {
                Dial::Motion
            };
            if !self.step_down(dial) {
                return false;
            }
            self.last_up_at = None;
            self.last_reason = Some(format!(
                "slow frames: {} lowered to {}",
                dial.name(),
                preset_name(self.preset(dial))
            ));
            return true;
        }
        if frame_ms < FAST_FRAME_MS {
            self.slow_streak = 0;
            self.fast_streak += 1;
            if self.fast_streak < FAST_STREAK_FRAMES {
                return false;
            }
            self.fast_streak = 0;
            if now_s < self.freeze_until || now_s < self.next_up_at {
                return false;
            }
            let Some(dial) = Dial::ALL
                .into_iter()
                .find(|dial| self.preset(*dial) < self.bounds.ceiling)
            else {
                return false;
            };
            if !self.step_up(dial) {
                return false;
            }
            self.note_up(now_s);
            self.last_reason = Some(format!(
                "fast frames: {} raised to {}",
                dial.name(),
                preset_name(self.preset(dial))
            ));
            return true;
        }
        // The 8..=20 ms deadband resets both streaks: borderline frames change nothing.
        self.slow_streak = 0;
        self.fast_streak = 0;
        false
    }

    /// Records one system-load sample. Sustained high CPU / load ratio or low available
    /// memory ([`SYS_BAD_STREAK`] bad samples in a row) steps `live`, then `motion`,
    /// down; [`SYS_GOOD_STREAK`] good samples in a row step back up, subject to the same
    /// probe cooldown as frame-driven ups. A sample with every field `None` is neutral.
    /// Returns whether any dial changed.
    pub fn record_sys(&mut self, sample: SysSample, now_s: f64) -> bool {
        if !now_s.is_finite() {
            return false;
        }
        let present = sample.cpu_pct.is_some()
            || sample.load_ratio.is_some()
            || sample.mem_available_mb.is_some();
        if !present {
            return false;
        }
        let bad = sample.cpu_pct.is_some_and(|pct| pct >= SYS_CPU_PCT_HIGH)
            || sample
                .load_ratio
                .is_some_and(|ratio| ratio >= SYS_LOAD_RATIO_HIGH)
            || sample
                .mem_available_mb
                .is_some_and(|mb| mb < SYS_MEM_LOW_MB);
        if bad {
            self.sys_good_streak = 0;
            self.sys_bad_streak += 1;
            if self.sys_bad_streak < SYS_BAD_STREAK {
                return false;
            }
            self.sys_bad_streak = 0;
            let Some(dial) = [Dial::Live, Dial::Motion]
                .into_iter()
                .find(|dial| self.preset(*dial) > self.bounds.floor)
            else {
                return false;
            };
            if !self.step_down(dial) {
                return false;
            }
            self.last_up_at = None;
            self.next_up_at = self.next_up_at.max(now_s + PROBE_COOLDOWN_S);
            self.last_reason = Some(format!(
                "high system load: {} lowered to {}",
                dial.name(),
                preset_name(self.preset(dial))
            ));
            return true;
        }
        self.sys_bad_streak = 0;
        self.sys_good_streak += 1;
        if self.sys_good_streak < SYS_GOOD_STREAK {
            return false;
        }
        self.sys_good_streak = 0;
        if now_s < self.next_up_at {
            return false;
        }
        let Some(dial) = [Dial::Live, Dial::Motion]
            .into_iter()
            .find(|dial| self.preset(*dial) < self.bounds.ceiling)
        else {
            return false;
        };
        if !self.step_up(dial) {
            return false;
        }
        self.note_up(now_s);
        self.last_reason = Some(format!(
            "system load recovered: {} raised to {}",
            dial.name(),
            preset_name(self.preset(dial))
        ));
        true
    }

    /// The effective knobs: graph fields from the graph dial's preset, motion/effects
    /// fields from the motion dial's, live fields from the live dial's, and terminal /
    /// memory from `base`. Any key pinned in `base.pinned` or in this controller's own
    /// pinned set keeps its `base.knobs` value untouched.
    pub fn effective_knobs(&self, base: &HardwareConfig) -> Knobs {
        let graph = knobs_for(self.graph);
        let motion = knobs_for(self.motion);
        let live = knobs_for(self.live);
        let pinned = |key: &str| self.pinned.contains(key) || base.pinned.contains(key);
        let mut out = base.knobs;
        if !pinned("graph.max_nodes") {
            out.graph_max_nodes = graph.graph_max_nodes;
        }
        if !pinned("graph.label_limit") {
            out.graph_label_limit = graph.graph_label_limit;
        }
        if !pinned("graph.edge_limit") {
            out.graph_edge_limit = graph.graph_edge_limit;
        }
        if !pinned("graph.curved_edge_limit") {
            out.graph_curved_edge_limit = graph.graph_curved_edge_limit;
        }
        if !pinned("graph.shadow_limit") {
            out.graph_shadow_limit = graph.graph_shadow_limit;
        }
        if !pinned("graph.sim_ticks_per_second") {
            out.graph_sim_ticks_per_second = graph.graph_sim_ticks_per_second;
        }
        if !pinned("graph.sim_node_cap") {
            out.graph_sim_node_cap = graph.graph_sim_node_cap;
        }
        if !pinned("graph.map_dots_per_region") {
            out.graph_map_dots_per_region = graph.graph_map_dots_per_region;
        }
        if !pinned("motion.animations") {
            out.animations = motion.animations;
        }
        if !pinned("effects.shadows") {
            out.shadows = motion.shadows;
        }
        if !pinned("effects.transparency") {
            out.transparency = motion.transparency;
        }
        if !pinned("live.poll_scale") {
            out.poll_scale = live.poll_scale;
        }
        if !pinned("live.vault") {
            out.vault_live = live.vault_live;
        }
        out
    }

    /// One line for the Settings Performance page, e.g.
    /// `graph: high, motion: medium, live: high; last: slow frames: motion lowered to medium`.
    pub fn status_line(&self) -> String {
        let mut line = format!(
            "graph: {}, motion: {}, live: {}",
            preset_name(self.graph),
            preset_name(self.motion),
            preset_name(self.live)
        );
        if let Some(reason) = &self.last_reason {
            line.push_str(&format!("; last: {reason}"));
        }
        line
    }

    fn step_down(&mut self, dial: Dial) -> bool {
        let current = self.preset(dial);
        if current <= self.bounds.floor {
            return false;
        }
        let next = preset_at(preset_index(current) - 1);
        self.set_preset(dial, next);
        true
    }

    fn step_up(&mut self, dial: Dial) -> bool {
        let current = self.preset(dial);
        if current >= self.bounds.ceiling {
            return false;
        }
        let next = preset_at(preset_index(current) + 1);
        self.set_preset(dial, next);
        true
    }

    /// Records an upward probe move at `now_s`. A previous probe that survived a whole
    /// cooldown clears the failed-probe count, so the back-off starts over at 600 s.
    fn note_up(&mut self, now_s: f64) {
        if self
            .last_up_at
            .is_some_and(|at| now_s - at >= PROBE_COOLDOWN_S)
        {
            self.failed_probes = 0;
        }
        self.last_up_at = Some(now_s);
        self.next_up_at = now_s + PROBE_COOLDOWN_S;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::hardware::{ShadowStyle, VaultLive};

    fn feed_frames(
        controller: &mut AutoController,
        frame_ms: f32,
        frames: u32,
        t: &mut f64,
        dt: f64,
    ) -> usize {
        let mut changes = 0;
        for _ in 0..frames {
            *t += dt;
            if controller.record_frame(frame_ms, *t) {
                changes += 1;
            }
        }
        changes
    }

    fn bad_sample() -> SysSample {
        SysSample {
            cpu_pct: Some(250.0),
            load_ratio: Some(1.5),
            mem_available_mb: Some(4_096),
            rss_mb: Some(512),
        }
    }

    fn good_sample() -> SysSample {
        SysSample {
            cpu_pct: Some(10.0),
            load_ratio: Some(0.2),
            mem_available_mb: Some(8_192),
            rss_mb: Some(256),
        }
    }

    fn sample(mem_available_mb: Option<u64>, load_ratio: Option<f32>) -> SysSample {
        SysSample {
            cpu_pct: None,
            load_ratio,
            mem_available_mb,
            rss_mb: None,
        }
    }

    #[test]
    fn starts_at_high_clamped_into_the_bounds() {
        let controller = AutoController::new(AutoBounds::default());
        assert_eq!(controller.graph, Preset::High);
        assert_eq!(controller.motion, Preset::High);
        assert_eq!(controller.live, Preset::High);
        assert!(controller.last_reason.is_none());

        let flat = AutoController::new(AutoBounds {
            floor: Preset::Medium,
            ceiling: Preset::Medium,
        });
        assert_eq!(flat.preset(Dial::Graph), Preset::Medium);

        let low = AutoController::new(AutoBounds {
            floor: Preset::Light,
            ceiling: Preset::Light,
        });
        assert_eq!(low.preset(Dial::Live), Preset::Light);

        // Even with the ceiling at Max the start is High, never Max.
        let tall = AutoController::new(AutoBounds {
            floor: Preset::Light,
            ceiling: Preset::Max,
        });
        assert_eq!(tall.preset(Dial::Motion), Preset::High);

        // A reversed range is swapped, and set_preset clamps into the bounds.
        let mut swapped = AutoController::new(AutoBounds {
            floor: Preset::High,
            ceiling: Preset::Light,
        });
        assert_eq!(swapped.bounds.floor, Preset::Light);
        assert_eq!(swapped.bounds.ceiling, Preset::High);
        swapped.set_preset(Dial::Graph, Preset::Max);
        assert_eq!(swapped.graph, Preset::High);
        swapped.set_preset(Dial::Graph, Preset::Light);
        assert_eq!(swapped.graph, Preset::Light);
    }

    #[test]
    fn remembered_dials_are_clamped_into_the_bounds_and_never_start_at_max() {
        let bounds = AutoBounds {
            floor: Preset::Medium,
            ceiling: Preset::Max,
        };
        let mut controller = AutoController::new(bounds);
        controller.set_dials(AutoDials {
            graph: Preset::Max,
            motion: Preset::Light,
            live: Preset::Medium,
        });
        assert_eq!(
            controller.dials(),
            AutoDials {
                graph: Preset::High,
                motion: Preset::Medium,
                live: Preset::Medium,
            }
        );
        // Remembered dials replace the probe: a weak-machine sample changes nothing after.
        assert!(!controller.first_start_probe(&sample(Some(64), Some(9.0))));
        assert_eq!(controller.graph, Preset::High);

        let mut low = AutoController::new(AutoBounds {
            floor: Preset::Light,
            ceiling: Preset::Medium,
        });
        low.set_dials(AutoDials {
            graph: Preset::High,
            motion: Preset::Max,
            live: Preset::Light,
        });
        assert_eq!(low.graph, Preset::Medium);
        assert_eq!(low.motion, Preset::Medium);
        assert_eq!(low.live, Preset::Light);
    }

    #[test]
    fn steady_slow_frames_step_down_to_the_floor_in_bounded_time() {
        let mut controller = AutoController::new(AutoBounds::default());
        let mut t = 0.0;
        // 30 slow frames per step: graph High -> Medium -> Light, then motion likewise.
        // No probe was ever raised, so no cooldown delays the shedding.
        let changes = feed_frames(&mut controller, 25.0, 120, &mut t, 0.025);
        assert_eq!(changes, 4, "one change per 30 slow frames");
        assert_eq!(controller.graph, Preset::Light);
        assert_eq!(controller.motion, Preset::Light);
        // Frame pressure alone never touches the live dial.
        assert_eq!(controller.live, Preset::High);
        // At the floor, more slow frames change nothing.
        assert_eq!(feed_frames(&mut controller, 25.0, 90, &mut t, 0.025), 0);
        assert_eq!(controller.graph, Preset::Light);
        assert!(
            controller
                .last_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("slow frames"))
        );
    }

    #[test]
    fn brief_spikes_and_deadband_frames_change_nothing() {
        let mut controller = AutoController::new(AutoBounds::default());
        let mut t = 0.0;
        // 29 slow frames: one short of the streak.
        assert_eq!(feed_frames(&mut controller, 40.0, 29, &mut t, 0.04), 0);
        // A normal frame resets the streak, so another 29 still do nothing.
        assert_eq!(feed_frames(&mut controller, 16.0, 1, &mut t, 0.016), 0);
        assert_eq!(feed_frames(&mut controller, 40.0, 29, &mut t, 0.04), 0);
        // A single huge spike between normal frames is ignored.
        assert_eq!(feed_frames(&mut controller, 16.0, 10, &mut t, 0.016), 0);
        // One huge frame on its own completes no streak and moves nothing.
        assert!(!controller.record_frame(200.0, t));
        assert_eq!(controller.graph, Preset::High);
        assert_eq!(controller.motion, Preset::High);
        // Borderline frames in the deadband never accumulate either streak.
        assert_eq!(feed_frames(&mut controller, 12.0, 500, &mut t, 0.012), 0);
        assert_eq!(controller.graph, Preset::High);
    }

    #[test]
    fn borderline_oscillation_changes_at_most_once_in_600_seconds() {
        let mut controller = AutoController::new(AutoBounds::default());
        for dial in Dial::ALL {
            controller.set_preset(dial, Preset::Light);
        }
        let mut t = 0.0;
        let mut changes = 0;
        // Alternating fast blocks (probe up) and slow blocks (would revert) for a
        // full 600 s of simulated time at real frame durations.
        while t < 600.0 {
            changes += feed_frames(&mut controller, 4.0, FAST_STREAK_FRAMES, &mut t, 0.016);
            changes += feed_frames(&mut controller, 30.0, SLOW_STREAK_FRAMES, &mut t, 0.016);
        }
        assert_eq!(changes, 1, "the probe up, then back-off holds everything");
        // The failed probe is held (not reverted) for the whole window.
        assert_eq!(controller.graph, Preset::Medium);
        assert_eq!(controller.motion, Preset::Light);

        // Alternating single slow/fast frames never build a streak at all.
        let mut jittery = AutoController::new(AutoBounds::default());
        let mut t = 0.0;
        for _ in 0..2_000 {
            t += 0.016;
            assert!(!jittery.record_frame(25.0, t));
            t += 0.016;
            assert!(!jittery.record_frame(5.0, t));
        }
        assert_eq!(jittery.graph, Preset::High);
    }

    #[test]
    fn sustained_fast_frames_recover_upward_never_past_the_ceiling() {
        let mut controller = AutoController::new(AutoBounds::default());
        for dial in Dial::ALL {
            controller.set_preset(dial, Preset::Light);
        }
        let mut t = 0.0;
        // First probe up is immediate once 180 fast frames land.
        assert_eq!(
            feed_frames(&mut controller, 4.0, FAST_STREAK_FRAMES, &mut t, 0.01),
            1
        );
        assert_eq!(controller.graph, Preset::Medium);
        // A second fast block right away is inside the 600 s probe cooldown.
        assert_eq!(
            feed_frames(&mut controller, 4.0, FAST_STREAK_FRAMES, &mut t, 0.01),
            0
        );
        assert_eq!(controller.graph, Preset::Medium);
        // With time advanced past the cooldown each block probes one more step:
        // graph, then motion, then live, up to the ceiling.
        for _ in 0..5 {
            assert_eq!(
                feed_frames(&mut controller, 4.0, FAST_STREAK_FRAMES, &mut t, 4.0),
                1
            );
        }
        assert_eq!(controller.graph, Preset::High);
        assert_eq!(controller.motion, Preset::High);
        assert_eq!(controller.live, Preset::High);
        // Default bounds never reach Max, however fast the frames stay.
        assert_eq!(
            feed_frames(&mut controller, 4.0, FAST_STREAK_FRAMES, &mut t, 4.0),
            0
        );
        for dial in Dial::ALL {
            assert_ne!(controller.preset(dial), Preset::Max);
            assert!(controller.preset(dial) <= controller.bounds.ceiling);
        }
    }

    #[test]
    fn max_is_reachable_only_when_the_ceiling_is_max() {
        let mut controller = AutoController::new(AutoBounds {
            floor: Preset::Light,
            ceiling: Preset::Max,
        });
        for dial in Dial::ALL {
            controller.set_preset(dial, Preset::High);
        }
        let mut t = 0.0;
        assert_eq!(
            feed_frames(&mut controller, 4.0, FAST_STREAK_FRAMES, &mut t, 4.0),
            1
        );
        assert_eq!(controller.graph, Preset::Max);
    }

    #[test]
    fn first_start_probe_lowers_the_start_on_a_weak_machine() {
        // Healthy sample: nothing moves.
        let mut healthy = AutoController::new(AutoBounds::default());
        assert!(!healthy.first_start_probe(&sample(Some(8_192), Some(0.3))));
        assert_eq!(healthy.graph, Preset::High);

        // Mild pressure (low-ish RAM or load ratio 1.0): one step down.
        let mut mild_mem = AutoController::new(AutoBounds::default());
        assert!(mild_mem.first_start_probe(&sample(Some(768), None)));
        assert_eq!(mild_mem.graph, Preset::Medium);
        assert_eq!(mild_mem.live, Preset::Medium);
        let mut mild_load = AutoController::new(AutoBounds::default());
        assert!(mild_load.first_start_probe(&sample(None, Some(1.5))));
        assert_eq!(mild_load.motion, Preset::Medium);

        // Severe pressure: two steps down, clamped at the floor.
        let mut severe_mem = AutoController::new(AutoBounds::default());
        assert!(severe_mem.first_start_probe(&sample(Some(256), None)));
        assert_eq!(severe_mem.graph, Preset::Light);
        let mut severe_load = AutoController::new(AutoBounds::default());
        assert!(severe_load.first_start_probe(&sample(None, Some(2.5))));
        assert_eq!(severe_load.graph, Preset::Light);

        // Applied once only: a later worse sample does not lower it again.
        assert!(!mild_mem.first_start_probe(&sample(Some(64), Some(9.0))));
        assert_eq!(mild_mem.graph, Preset::Medium);

        // The constructor form applies it up front.
        let probed = AutoController::new_with_probe(
            AutoBounds::default(),
            BTreeSet::new(),
            &sample(Some(128), None),
        );
        assert_eq!(probed.graph, Preset::Light);
        assert!(
            probed
                .last_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("first-start probe"))
        );
    }

    #[test]
    fn record_sys_steps_live_then_motion_down_and_recovers_with_cooldown() {
        let mut controller = AutoController::new(AutoBounds::default());
        let mut t = 0.0;
        // Two bad samples are not yet sustained.
        for _ in 0..2 {
            t += 1.0;
            assert!(!controller.record_sys(bad_sample(), t));
        }
        t += 1.0;
        assert!(controller.record_sys(bad_sample(), t));
        assert_eq!(controller.live, Preset::Medium);
        // An all-None sample is neutral and does not break a streak.
        assert!(!controller.record_sys(SysSample::default(), t));
        // Three more bad samples shed live again, then three more shed motion.
        for _ in 0..2 {
            t += 1.0;
            assert!(!controller.record_sys(bad_sample(), t));
        }
        t += 1.0;
        assert!(controller.record_sys(bad_sample(), t));
        assert_eq!(controller.live, Preset::Light);
        for _ in 0..2 {
            t += 1.0;
            assert!(!controller.record_sys(bad_sample(), t));
        }
        t += 1.0;
        assert!(controller.record_sys(bad_sample(), t));
        assert_eq!(controller.motion, Preset::Medium);

        // Recovery inside the cooldown does nothing yet...
        for _ in 0..SYS_GOOD_STREAK {
            t += 1.0;
            assert!(!controller.record_sys(good_sample(), t));
        }
        assert_eq!(controller.live, Preset::Light);
        // ...and past it, good samples step live back up.
        t += PROBE_COOLDOWN_S;
        for _ in 0..SYS_GOOD_STREAK - 1 {
            t += 1.0;
            assert!(!controller.record_sys(good_sample(), t));
        }
        t += 1.0;
        assert!(controller.record_sys(good_sample(), t));
        assert_eq!(controller.live, Preset::Medium);
        assert!(
            controller
                .last_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("recovered"))
        );
    }

    #[test]
    fn effective_knobs_combines_each_dial_independently() {
        let base = HardwareConfig::default();
        let mut controller = AutoController::new(AutoBounds::default());
        controller.set_preset(Dial::Graph, Preset::Light);
        controller.set_preset(Dial::Motion, Preset::Medium);
        controller.set_preset(Dial::Live, Preset::Light);
        let knobs = controller.effective_knobs(&base);
        // Graph from Light, motion/effects from Medium, live from Light.
        assert_eq!(knobs.graph_max_nodes, 600);
        assert_eq!(knobs.graph_label_limit, 60);
        assert!(knobs.animations);
        assert_eq!(knobs.shadows, ShadowStyle::Soft);
        assert!(!knobs.transparency);
        assert_eq!(knobs.poll_scale, 2.0);
        assert_eq!(knobs.vault_live, VaultLive::Poll);
        // Terminal and memory are no dial's business: they stay with the base config.
        assert_eq!(knobs.terminal_scrollback, base.knobs.terminal_scrollback);
        assert_eq!(knobs.memory_body_cache, base.knobs.memory_body_cache);
    }

    #[test]
    fn pinned_keys_stay_untouched_across_dial_changes() {
        let mut base = HardwareConfig::default();
        base.knobs.graph_label_limit = 42;
        base.knobs.poll_scale = 3.25;
        base.pinned.insert("graph.label_limit".to_owned());
        base.pinned.insert("live.poll_scale".to_owned());

        // from_config mirrors the pinned set onto the controller.
        let mut controller = AutoController::from_config(&base);
        assert!(controller.pinned.contains("graph.label_limit"));

        for dial in Dial::ALL {
            controller.set_preset(dial, Preset::Light);
        }
        let knobs = controller.effective_knobs(&base);
        assert_eq!(knobs.graph_label_limit, 42, "pinned graph knob untouched");
        assert_eq!(knobs.poll_scale, 3.25, "pinned live knob untouched");
        assert_eq!(
            knobs.graph_max_nodes, 600,
            "unpinned graph knob follows the dial"
        );
        assert_eq!(knobs.vault_live, VaultLive::Poll);

        // And back up again: pins still win, unpinned knobs move with the dials.
        for dial in Dial::ALL {
            controller.set_preset(dial, Preset::High);
        }
        let knobs = controller.effective_knobs(&base);
        assert_eq!(knobs.graph_label_limit, 42);
        assert_eq!(knobs.poll_scale, 3.25);
        assert_eq!(knobs.graph_max_nodes, 4_000);

        // Base pins are honoured even by a controller that knows none itself.
        let bare = AutoController::new(AutoBounds::default());
        assert!(bare.pinned.is_empty());
        assert_eq!(bare.effective_knobs(&base).graph_label_limit, 42);
    }

    #[test]
    fn status_line_summarizes_dials_and_last_move_reason() {
        let mut controller = AutoController::new(AutoBounds::default());
        assert_eq!(
            controller.status_line(),
            "graph: high, motion: high, live: high"
        );
        let mut t = 0.0;
        assert_eq!(
            feed_frames(&mut controller, 25.0, SLOW_STREAK_FRAMES, &mut t, 0.025),
            1
        );
        let line = controller.status_line();
        assert!(line.contains("graph: medium"), "{line}");
        assert!(line.contains("motion: high"), "{line}");
        assert!(line.contains("live: high"), "{line}");
        assert!(line.contains("slow frames"), "{line}");
    }

    #[test]
    fn choose_gpu_picks_discrete_on_laptop_mains_with_discrete_card() {
        let cards = [("Intel", false), ("NVIDIA", true)];
        assert_eq!(choose_gpu(&cards, true, true), Gpu::Discrete);
    }

    #[test]
    fn choose_gpu_picks_integrated_on_laptop_battery() {
        let cards = [("Intel", false), ("NVIDIA", true)];
        assert_eq!(choose_gpu(&cards, false, true), Gpu::Integrated);
    }

    #[test]
    fn choose_gpu_picks_integrated_when_no_discrete_card() {
        let cards = [("Intel", false)];
        assert_eq!(choose_gpu(&cards, true, true), Gpu::Integrated);
        assert_eq!(choose_gpu(&[], true, true), Gpu::Integrated);
    }

    #[test]
    fn choose_gpu_picks_discrete_on_desktop_with_discrete_card() {
        let cards = [("Intel", false), ("NVIDIA", true)];
        assert_eq!(choose_gpu(&cards, true, false), Gpu::Discrete);
        assert_eq!(choose_gpu(&cards, false, false), Gpu::Discrete);
    }

    #[test]
    fn choose_gpu_picks_integrated_on_desktop_without_discrete_card() {
        let cards = [("Intel", false)];
        assert_eq!(choose_gpu(&cards, true, false), Gpu::Integrated);
    }

    #[test]
    fn probe_gpu_never_overrides_explicit_setting_or_already_probed() {
        let cards = [("Intel", false), ("NVIDIA", true)];
        assert_eq!(
            probe_gpu("auto", false, &cards, true, true),
            Some(Gpu::Discrete)
        );
        assert_eq!(probe_gpu("integrated", false, &cards, true, true), None);
        assert_eq!(probe_gpu("discrete", false, &cards, false, true), None);
        assert_eq!(probe_gpu("auto", true, &cards, true, true), None);
    }
}
