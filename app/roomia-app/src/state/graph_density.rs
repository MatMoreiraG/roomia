//! Graph density presets and automatic frame-time stepping: pure state, no GPUI or I/O.
//!
//! Each preset turns into a [`Budget`] of draw and simulation limits. [`Density::Auto`] starts at
//! [`Density::High`] and steps down or back up via [`AutoDensity`] based on consecutive slow or
//! fast frames (30 slow ones drop a level, 180 fast ones raise it), never rising above [`Density::High`].

/// Thresholds for [`AutoDensity`]: strictly above `SLOW_FRAME_MS` counts as slow, strictly below
/// `FAST_FRAME_MS` counts as fast, and anything in between (inclusive) is "ok".
const SLOW_FRAME_MS: f32 = 20.0;
const FAST_FRAME_MS: f32 = 8.0;
const SLOW_FRAMES_TO_DROP: u32 = 30;
const FAST_FRAMES_TO_RAISE: u32 = 180;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Density {
    #[default]
    Auto,
    Light,
    Medium,
    High,
    Max,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Budget {
    /// Nodes drawn in full detail.
    pub max_nodes: usize,
    pub point_limit: usize,
    pub point_cells: f32,
    pub point_edges: usize,
    pub label_limit: usize,
    pub curved_edge_limit: usize,
    pub shadow_limit: usize,
    pub sim_ticks_per_second: u32,
    /// Above this node count, skip whole-vault physics.
    pub sim_node_cap: usize,
    pub map_dots_per_region: usize,
}

/// Returns the rendering and simulation budget for `d`. [`Density::Auto`] resolves to
/// [`Density::High`].
pub fn budget(d: Density) -> Budget {
    match d {
        Density::Light => Budget {
            max_nodes: 600,
            point_limit: 1000,
            point_cells: 3000.0,
            point_edges: 3000,
            label_limit: 60,
            curved_edge_limit: 0,
            shadow_limit: 0,
            sim_ticks_per_second: 20,
            sim_node_cap: 3000,
            map_dots_per_region: 150,
        },
        Density::Medium => Budget {
            max_nodes: 1500,
            point_limit: 2000,
            point_cells: 6000.0,
            point_edges: 6000,
            label_limit: 150,
            curved_edge_limit: 500,
            shadow_limit: 200,
            sim_ticks_per_second: 30,
            sim_node_cap: 10000,
            map_dots_per_region: 600,
        },
        Density::High | Density::Auto => Budget {
            max_nodes: 4000,
            point_limit: 4000,
            point_cells: 12000.0,
            point_edges: 12000,
            label_limit: 300,
            curved_edge_limit: 1500,
            shadow_limit: 800,
            sim_ticks_per_second: 60,
            sim_node_cap: 30000,
            map_dots_per_region: 2000,
        },
        Density::Max => Budget {
            max_nodes: 10000,
            point_limit: 8000,
            point_cells: 20000.0,
            point_edges: 20000,
            label_limit: 600,
            curved_edge_limit: 4000,
            shadow_limit: 2000,
            sim_ticks_per_second: 60,
            sim_node_cap: 80000,
            map_dots_per_region: 4000,
        },
    }
}

/// Tracks consecutive slow or fast frames to step the effective density level with hysteresis.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutoDensity {
    level: Density,
    slow: u32,
    fast: u32,
}

impl Default for AutoDensity {
    fn default() -> Self {
        Self::new()
    }
}

impl AutoDensity {
    /// Starts at [`Density::High`] with zeroed streak counters.
    pub fn new() -> Self {
        Self {
            level: Density::High,
            slow: 0,
            fast: 0,
        }
    }

    /// The effective density level (never [`Density::Auto`]).
    pub fn level(&self) -> Density {
        self.level
    }

    /// Feeds one frame duration in milliseconds and returns `Some(new_level)` only on frames where
    /// the effective level changes.
    pub fn frame(&mut self, frame_ms: f32) -> Option<Density> {
        if frame_ms > SLOW_FRAME_MS {
            self.fast = 0;
            self.slow = self.slow.saturating_add(1);
            if self.slow >= SLOW_FRAMES_TO_DROP {
                let next = match self.level {
                    Density::Max => Density::High,
                    Density::High | Density::Auto => Density::Medium,
                    Density::Medium | Density::Light => Density::Light,
                };
                if next != self.level {
                    self.level = next;
                    self.slow = 0;
                    self.fast = 0;
                    return Some(next);
                }
            }
        } else if frame_ms < FAST_FRAME_MS {
            self.slow = 0;
            self.fast = self.fast.saturating_add(1);
            if self.fast >= FAST_FRAMES_TO_RAISE {
                let next = match self.level {
                    Density::Light => Density::Medium,
                    Density::Medium | Density::High | Density::Auto => Density::High,
                    Density::Max => Density::Max,
                };
                if next != self.level {
                    self.level = next;
                    self.slow = 0;
                    self.fast = 0;
                    return Some(next);
                }
            }
        } else {
            self.slow = 0;
            self.fast = 0;
        }
        None
    }
}

/// Parses a density preset name, ignoring ASCII case and surrounding whitespace.
#[allow(dead_code)] // the theme reads the name through serde
pub fn parse(s: &str) -> Option<Density> {
    let trimmed = s.trim();
    if trimmed.eq_ignore_ascii_case("auto") {
        Some(Density::Auto)
    } else if trimmed.eq_ignore_ascii_case("light") {
        Some(Density::Light)
    } else if trimmed.eq_ignore_ascii_case("medium") {
        Some(Density::Medium)
    } else if trimmed.eq_ignore_ascii_case("high") {
        Some(Density::High)
    } else if trimmed.eq_ignore_ascii_case("max") {
        Some(Density::Max)
    } else {
        None
    }
}

/// Canonical lowercase name for a density preset.
#[allow(dead_code)] // the theme writes the name through serde
pub fn name(d: Density) -> &'static str {
    match d {
        Density::Auto => "auto",
        Density::Light => "light",
        Density::Medium => "medium",
        Density::High => "high",
        Density::Max => "max",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budgets_grow_monotonically_and_auto_matches_high() {
        let levels = [
            budget(Density::Light),
            budget(Density::Medium),
            budget(Density::High),
            budget(Density::Max),
        ];
        for pair in levels.windows(2) {
            let (lo, hi) = (pair[0], pair[1]);
            assert!(lo.max_nodes < hi.max_nodes);
            assert!(lo.point_limit < hi.point_limit);
            assert!(lo.point_cells < hi.point_cells);
            assert!(lo.point_edges < hi.point_edges);
            assert!(lo.label_limit < hi.label_limit);
            assert!(lo.curved_edge_limit < hi.curved_edge_limit);
            assert!(lo.shadow_limit < hi.shadow_limit);
            assert!(lo.sim_ticks_per_second <= hi.sim_ticks_per_second);
            assert!(lo.sim_node_cap < hi.sim_node_cap);
            assert!(lo.map_dots_per_region < hi.map_dots_per_region);
        }
        assert_eq!(budget(Density::Auto), budget(Density::High));
        assert_eq!(Density::default(), Density::Auto);
    }

    #[test]
    fn drops_one_level_after_more_than_30_slow_frames_and_stops_at_light() {
        let mut auto = AutoDensity::new();
        assert_eq!(auto.level(), Density::High);

        for _ in 0..29 {
            assert_eq!(auto.frame(25.0), None);
        }
        assert_eq!(auto.level(), Density::High);
        assert_eq!(auto.frame(25.0), Some(Density::Medium)); // 30th slow frame
        assert_eq!(auto.level(), Density::Medium);

        for _ in 0..29 {
            assert_eq!(auto.frame(25.0), None);
        }
        assert_eq!(auto.frame(25.0), Some(Density::Light));
        assert_eq!(auto.level(), Density::Light);

        for _ in 0..100 {
            assert_eq!(auto.frame(30.0), None);
        }
        assert_eq!(auto.level(), Density::Light);
    }

    #[test]
    fn raises_one_level_after_more_than_180_fast_frames_never_above_high() {
        let mut auto = AutoDensity::new();
        // From High, fast frames never change the level.
        for _ in 0..300 {
            assert_eq!(auto.frame(4.0), None);
        }
        assert_eq!(auto.level(), Density::High);

        // Step down to Light first.
        for _ in 0..60 {
            auto.frame(25.0);
        }
        assert_eq!(auto.level(), Density::Light);

        for _ in 0..179 {
            assert_eq!(auto.frame(5.0), None);
        }
        assert_eq!(auto.level(), Density::Light);
        assert_eq!(auto.frame(5.0), Some(Density::Medium)); // 180th fast frame
        assert_eq!(auto.level(), Density::Medium);

        for _ in 0..179 {
            assert_eq!(auto.frame(5.0), None);
        }
        assert_eq!(auto.frame(5.0), Some(Density::High));
        assert_eq!(auto.level(), Density::High);

        for _ in 0..300 {
            assert_eq!(auto.frame(2.0), None);
        }
        assert_eq!(auto.level(), Density::High);
    }

    #[test]
    fn ok_frame_resets_slow_and_fast_streaks() {
        let mut auto = AutoDensity::new();
        for _ in 0..25 {
            assert_eq!(auto.frame(25.0), None);
        }
        // Boundary values 8.0 and 20.0 are in the ok band and reset the streak.
        assert_eq!(auto.frame(20.0), None);
        for _ in 0..29 {
            assert_eq!(auto.frame(25.0), None);
        }
        assert_eq!(auto.level(), Density::High);
        assert_eq!(auto.frame(25.0), Some(Density::Medium));

        // Fast streak interrupted by an ok frame resets to zero.
        for _ in 0..150 {
            assert_eq!(auto.frame(4.0), None);
        }
        assert_eq!(auto.frame(8.0), None);
        for _ in 0..179 {
            assert_eq!(auto.frame(4.0), None);
        }
        assert_eq!(auto.level(), Density::Medium);
        assert_eq!(auto.frame(4.0), Some(Density::High));
    }

    #[test]
    fn parse_and_name_round_trip_and_reject_garbage() {
        for d in [
            Density::Auto,
            Density::Light,
            Density::Medium,
            Density::High,
            Density::Max,
        ] {
            let n = name(d);
            assert_eq!(parse(n), Some(d));
            assert_eq!(parse(&n.to_ascii_uppercase()), Some(d));
        }
        assert_eq!(parse("MeDiUm"), Some(Density::Medium));
        assert_eq!(parse(" high "), Some(Density::High));
        assert_eq!(parse(""), None);
        assert_eq!(parse("ultra"), None);
        assert_eq!(parse("low"), None);
    }

    #[test]
    fn frames_oscillating_around_20ms_do_not_flap() {
        let mut auto = AutoDensity::new();
        let mut changes = 0;
        let pattern = [22.0, 19.0, 21.5, 18.5, 20.5, 20.0];
        for i in 0..600 {
            if auto.frame(pattern[i % pattern.len()]).is_some() {
                changes += 1;
            }
        }
        assert_eq!(changes, 0);
        assert_eq!(auto.level(), Density::High);
    }
}
