use std::{
    rc::Rc,
    time::{Duration, Instant},
};

use gpui::{IntoElement, SharedString, Styled, TextAlign, canvas, point, px};

use super::{MOTION_FRAME, MotionFrame};
use crate::theme::Theme;

#[derive(Clone, Copy)]
struct Marquee {
    pause: Duration,
    speed: f32,
    gap: f32,
}

impl Marquee {
    fn phase(self, text_width: f32, elapsed: Duration) -> f64 {
        let travel = f64::from(text_width + self.gap) / f64::from(self.speed);
        elapsed.as_secs_f64() % (self.pause.as_secs_f64() + travel)
    }

    fn offset(self, text_width: f32, box_width: f32, elapsed: Duration) -> f32 {
        if box_width <= 0.0 || text_width <= box_width {
            return 0.0;
        }
        let moving_for = self.phase(text_width, elapsed) - self.pause.as_secs_f64();
        moving_for.max(0.0) as f32 * self.speed
    }

    fn next_wake(self, text_width: f32, elapsed: Duration) -> Duration {
        let pause_left = self.pause.as_secs_f64() - self.phase(text_width, elapsed);
        if pause_left > 0.0 {
            Duration::from_secs_f64(pause_left)
        } else {
            MOTION_FRAME
        }
    }
}

/// A single line in a clipped parent.
pub(super) fn line(text: SharedString, theme: &Theme, frame: Rc<MotionFrame>) -> impl IntoElement {
    let line_height = px(theme.sizes.chair_line_height());
    let motion = Marquee {
        pause: Duration::from_millis(theme.motion.chair_marquee_pause_ms),
        speed: theme.motion.chair_marquee_pixels_per_sec,
        gap: theme.sizes.chair_marquee_gap,
    };
    canvas(
        move |bounds, window, cx| {
            if bounds.is_empty() || !bounds.intersects(&window.content_mask().bounds) {
                return None;
            }
            let style = window.text_style();
            let run = style.to_run(text.len());
            let line = window.text_system().shape_line(
                text,
                style.font_size.to_pixels(window.rem_size()),
                &[run],
                None,
            );
            let moving = line.width() > bounds.size.width
                && motion.speed > 0.0
                && !cx.reduce_motion()
                && super::motion::moving();
            let (offset, wake) = if moving {
                let start = window.use_keyed_state("marquee-start", cx, |_, _| Instant::now());
                let now = Instant::now();
                let elapsed = now.duration_since(*start.read(cx));
                let width = f32::from(line.width());
                (
                    motion.offset(width, f32::from(bounds.size.width), elapsed),
                    Some(now + motion.next_wake(width, elapsed)),
                )
            } else {
                (0.0, None)
            };
            Some((line, px(offset), wake))
        },
        move |bounds, state, window, cx| {
            let Some((line, offset, wake)) = state else {
                return;
            };
            let origin = bounds.origin - point(offset, px(0.0));
            let _ = line.paint(origin, line_height, TextAlign::Left, None, window, cx);
            let next = line.width() + px(motion.gap) - offset;
            if wake.is_some() && next < bounds.size.width {
                let origin = bounds.origin + point(next, px(0.0));
                let _ = line.paint(origin, line_height, TextAlign::Left, None, window, cx);
            }
            if let Some(wake) = wake
                && window.is_visible()
                && bounds.intersects(&window.content_mask().bounds)
            {
                frame.painted(wake);
            }
        },
    )
    .w_full()
    .h(line_height)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MOTION: Marquee = Marquee {
        pause: Duration::from_millis(500),
        speed: 40.0,
        gap: 20.0,
    };

    #[test]
    fn text_that_fits_does_not_move() {
        let elapsed = Duration::from_secs(2);
        assert_eq!(MOTION.offset(40.0, 80.0, elapsed), 0.0);
        assert_eq!(MOTION.offset(80.0, 80.0, elapsed), 0.0);
        assert_eq!(MOTION.offset(80.0, 0.0, elapsed), 0.0);
    }

    #[test]
    fn starts_with_a_pause_and_loops_after_the_gap() {
        let offset = |ms| MOTION.offset(100.0, 60.0, Duration::from_millis(ms));
        assert_eq!(offset(0), 0.0);
        assert_eq!(offset(500), 0.0);
        assert_eq!(offset(750), 10.0);
        assert_eq!(offset(3250), 110.0);
        assert_eq!(offset(3500), 0.0);
        assert_eq!(offset(3750), 0.0);
        assert_eq!(offset(4250), 10.0);
    }

    #[test]
    fn next_wake_skips_the_rest_of_each_pause() {
        let wake = |ms| MOTION.next_wake(100.0, Duration::from_millis(ms));
        assert_eq!(wake(0), Duration::from_millis(500));
        assert_eq!(wake(200), Duration::from_millis(300));
        assert_eq!(wake(500), Duration::from_millis(50));
        assert_eq!(wake(750), Duration::from_millis(50));
        assert_eq!(wake(3500), Duration::from_millis(500));
        assert_eq!(wake(3750), Duration::from_millis(250));
    }
}
