//! Plain values that tune the terminal. The host fills them from its own settings, so this crate
//! needs no host types.

use std::time::Duration;

/// Most lines of history the grid keeps, whatever the host asks for.
pub const MAX_SCROLLBACK: usize = 50_000;

/// The shape of a cursor the program has not set with DECSCUSR.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CursorShape {
    Block,
    #[default]
    Beam,
    Underline,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TermSettings {
    /// Lines of scrollback; clamped to [`MAX_SCROLLBACK`].
    pub scrollback: usize,
    /// Whether a cursor the program asked to blink does blink.
    pub cursor_blink: bool,
    /// The cursor shape while the program has not asked for one.
    pub cursor_shape: CursorShape,
    /// Most redraws per second caused by PTY output. 0 means no limit.
    pub max_redraws_per_second: u32,
    /// Interval of the housekeeping tick.
    pub housekeeping: Duration,
}

impl Default for TermSettings {
    fn default() -> Self {
        Self {
            scrollback: 10_000,
            cursor_blink: true,
            cursor_shape: CursorShape::Beam,
            max_redraws_per_second: 0,
            housekeeping: Duration::from_millis(50),
        }
    }
}

impl TermSettings {
    /// `scrollback` after the clamp.
    pub fn history(&self) -> usize {
        self.scrollback.min(MAX_SCROLLBACK)
    }

    /// The least time between two redraws caused by output.
    pub fn redraw_gap(&self) -> Duration {
        match self.max_redraws_per_second {
            0 => Duration::ZERO,
            n => Duration::from_secs(1) / n,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrollback_is_clamped() {
        let s = TermSettings {
            scrollback: 10_000_000,
            ..TermSettings::default()
        };
        assert_eq!(s.history(), MAX_SCROLLBACK);
    }

    #[test]
    fn redraw_gap_follows_the_rate() {
        let s = |n| TermSettings {
            max_redraws_per_second: n,
            ..TermSettings::default()
        };
        assert_eq!(s(0).redraw_gap(), Duration::ZERO);
        assert_eq!(s(20).redraw_gap(), Duration::from_millis(50));
    }
}
