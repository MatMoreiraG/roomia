//! Draw-performance numbers for the debug FPS overlay: pure state, no GPUI, no clock of its own.
//!
//! The app renders on demand, so an idle app records nothing and reads 0 renders per second. That
//! is correct, not a bug. Times are seconds since an arbitrary start (the caller's `Instant`), so
//! tests need no clock.

use std::collections::VecDeque;

/// Frames kept.
pub const RING: usize = 120;
/// The window every per-second figure looks at.
pub const WINDOW_S: f64 = 1.0;

/// What the graph's last paint drew, written by the paint closure and read by the overlay.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Drawn {
    pub nodes: u32,
    pub labels: u32,
    /// Build plus paint of that frame in milliseconds.
    pub ms: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Frame {
    at: f64,
    ms: f32,
}

#[derive(Clone, Debug, Default)]
pub struct FrameStats {
    frames: VecDeque<Frame>,
    /// `(time, total steps)` samples of the physics' step counter.
    steps: VecDeque<(f64, u64)>,
}

impl FrameStats {
    pub fn new() -> Self {
        Self::default()
    }

    /// One render at `at` seconds that took `ms` milliseconds.
    pub fn record(&mut self, at: f64, ms: f32) {
        if self.frames.len() == RING {
            self.frames.pop_front();
        }
        self.frames.push_back(Frame { at, ms });
    }

    /// The physics' running step total, seen at `at`.
    pub fn record_steps(&mut self, at: f64, total: u64) {
        if self.steps.len() == RING {
            self.steps.pop_front();
        }
        self.steps.push_back((at, total));
    }

    fn window(&self, now: f64) -> impl Iterator<Item = &Frame> {
        self.frames
            .iter()
            .filter(move |frame| frame.at > now - WINDOW_S && frame.at <= now)
    }

    /// Renders in the last second.
    pub fn fps(&self, now: f64) -> f64 {
        self.window(now).count() as f64 / WINDOW_S
    }

    /// The last frame's time, whatever its age; `None` before any.
    pub fn last_ms(&self) -> Option<f32> {
        self.frames.back().map(|frame| frame.ms)
    }

    /// Mean frame time over the last second; `None` with no frame in it. Not drawn yet: kept for
    /// the `ROOMIA_FRAME_STATS` log (H0/H4b), which reuses this type.
    #[allow(dead_code)]
    pub fn avg_ms(&self, now: f64) -> Option<f32> {
        let (sum, count) = self
            .window(now)
            .fold((0.0_f32, 0_u32), |(sum, count), frame| {
                (sum + frame.ms, count + 1)
            });
        (count > 0).then_some(sum / count as f32)
    }

    /// The slowest frame of the last second; `None` with no frame in it.
    pub fn worst_ms(&self, now: f64) -> Option<f32> {
        self.window(now).map(|frame| frame.ms).reduce(f32::max)
    }

    /// Physics steps per second over the samples of the last second: 0 with fewer than two (the
    /// app did not render, so the physics was asleep or the overlay just came on).
    pub fn steps_per_second(&self, now: f64) -> f64 {
        let mut inside = self
            .steps
            .iter()
            .filter(|(at, _)| *at > now - WINDOW_S && *at <= now);
        let (Some(first), Some(last)) = (inside.next(), inside.next_back()) else {
            return 0.0;
        };
        let seconds = last.0 - first.0;
        if seconds <= 0.0 {
            return 0.0;
        }
        last.1.saturating_sub(first.1) as f64 / seconds
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_stats_read_zero_and_nothing() {
        let stats = FrameStats::new();
        assert_eq!(stats.fps(5.0), 0.0);
        assert_eq!(stats.last_ms(), None);
        assert_eq!(stats.avg_ms(5.0), None);
        assert_eq!(stats.worst_ms(5.0), None);
        assert_eq!(stats.steps_per_second(5.0), 0.0);
    }

    #[test]
    fn one_frame_is_its_own_average_and_worst() {
        let mut stats = FrameStats::new();
        stats.record(1.0, 4.0);
        assert_eq!(stats.fps(1.0), 1.0);
        assert_eq!(stats.last_ms(), Some(4.0));
        assert_eq!(stats.avg_ms(1.0), Some(4.0));
        assert_eq!(stats.worst_ms(1.0), Some(4.0));
    }

    #[test]
    fn a_full_window_counts_the_renders_of_the_last_second() {
        let mut stats = FrameStats::new();
        for i in 0..60 {
            stats.record(f64::from(i) / 60.0, 2.0);
        }
        // 60 renders spread over one second.
        assert_eq!(stats.fps(59.0 / 60.0), 60.0);
        assert_eq!(stats.avg_ms(59.0 / 60.0), Some(2.0));
        // Half a second later only the later half is left.
        assert_eq!(stats.fps(1.5), 29.0);
    }

    #[test]
    fn the_ring_keeps_only_the_last_120_frames() {
        let mut stats = FrameStats::new();
        for i in 0..300 {
            stats.record(f64::from(i) * 0.001, 1.0);
        }
        assert_eq!(stats.frames.len(), RING);
        assert_eq!(stats.fps(0.3), RING as f64);
    }

    #[test]
    fn the_worst_frame_ignores_frames_older_than_a_second() {
        let mut stats = FrameStats::new();
        stats.record(0.0, 90.0);
        stats.record(2.0, 3.0);
        stats.record(2.2, 7.5);
        stats.record(2.4, 5.0);
        assert_eq!(stats.worst_ms(2.4), Some(7.5));
        assert_eq!(
            stats.avg_ms(2.4).map(|ms| (ms * 100.0).round()),
            Some(517.0)
        );
        // The last frame is still known when the window is empty.
        assert_eq!(stats.worst_ms(10.0), None);
        assert_eq!(stats.last_ms(), Some(5.0));
        assert_eq!(stats.fps(10.0), 0.0);
    }

    #[test]
    fn physics_steps_per_second_need_two_samples_in_the_window() {
        let mut stats = FrameStats::new();
        stats.record_steps(1.0, 100);
        assert_eq!(stats.steps_per_second(1.0), 0.0);
        stats.record_steps(1.5, 130);
        assert_eq!(stats.steps_per_second(1.5), 60.0);
        // Asleep: the counter stopped and the app stopped rendering.
        assert_eq!(stats.steps_per_second(4.0), 0.0);
        stats.record_steps(4.0, 130);
        stats.record_steps(4.5, 130);
        assert_eq!(stats.steps_per_second(4.5), 0.0);
    }
}
