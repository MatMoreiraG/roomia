//! The time the writer stamps on records, and whether it can be right.
//!
//! The simulated week of `week.rs` sets the time. That is possible only in this crate's own unit
//! tests: `cfg(test)` leaves no setter, option or variable in anything that is built to run.

use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};

/// A record may be this much older than the newest one. A PC reads its clock to the second when it
/// starts or wakes, and the network time then puts it right.
const BACK: TimeDelta = TimeDelta::seconds(2);
/// The clock and the uptime may differ by this much, plus one second in each `DRIFT_RATE`: the
/// two run at slightly different speeds, and network time corrects only one of them.
const DRIFT: TimeDelta = TimeDelta::seconds(60);
const DRIFT_RATE: i32 = 2000;

/// The time since the PC booted, sleep included, where the system has it.
pub type Uptime = fn() -> Option<Duration>;

/// The clock and the uptime at one moment.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Reading {
    pub at: DateTime<Utc>,
    pub uptime: Option<Duration>,
}

/// Finds the moments at which someone or something set the clock.
pub(crate) struct Watch {
    newest: Option<DateTime<Utc>>,
    /// Where the two clocks stood at the start of the session or at the last jump. It stays, so
    /// that many small steps add up.
    base: Option<Reading>,
}

impl Watch {
    /// `newest` is the time of the last record in the files.
    pub fn new(newest: Option<DateTime<Utc>>) -> Self {
        Self { newest, base: None }
    }

    /// The time it should be, when `now` is far from it. The next check starts from `now`, so
    /// that one jump shows once.
    pub fn check(&mut self, now: Reading) -> Option<DateTime<Utc>> {
        let base = *self.base.get_or_insert(now);
        let expected = drifted(base, now).or_else(|| {
            self.newest
                .filter(|newest| newest.signed_duration_since(now.at) > BACK)
        });
        if expected.is_some() {
            *self = Self::new(None);
            self.base = Some(now);
        }
        self.newest = self.newest.max(Some(now.at));
        expected
    }
}

fn drifted(base: Reading, now: Reading) -> Option<DateTime<Utc>> {
    let passed = now.uptime?.checked_sub(base.uptime?)?;
    let passed = TimeDelta::from_std(passed).ok()?;
    let expected = base.at.checked_add_signed(passed)?;
    let apart = now.at.signed_duration_since(expected).abs();
    (apart > DRIFT + passed / DRIFT_RATE).then_some(expected)
}

#[cfg(not(test))]
pub(crate) fn now(uptime: Uptime) -> Reading {
    loop {
        let (before, at, after) = (uptime(), Utc::now(), uptime());
        // The PC can sleep between the two.
        match (before, after) {
            (Some(before), Some(after)) if after.saturating_sub(before).as_secs() > 0 => {}
            _ => return Reading { at, uptime: after },
        }
    }
}

#[cfg(test)]
pub(crate) use simulated::now;

#[cfg(test)]
pub(crate) mod simulated {
    use std::cell::Cell;

    use chrono::Utc;

    use super::{Reading, Uptime};

    thread_local! {
        static NOW: Cell<Option<Reading>> = const { Cell::new(None) };
    }

    pub fn now(_: Uptime) -> Reading {
        NOW.get().unwrap_or_else(|| Reading {
            at: Utc::now(),
            uptime: None,
        })
    }

    pub fn set(now: Reading) {
        NOW.set(Some(now));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: i64 = 3600;

    /// Seconds on the clock and on the uptime, and whether that is a jump.
    fn check(newest: i64, readings: &[(f64, Option<i64>, bool)]) {
        let time = |seconds: f64| {
            DateTime::from_timestamp_millis(1_800_000_000_000 + (seconds * 1000.0) as i64).unwrap()
        };
        let mut watch = Watch::new(Some(time(newest as f64)));
        for (n, (at, uptime, jump)) in readings.iter().enumerate() {
            let now = Reading {
                at: time(*at),
                uptime: uptime.map(|seconds| Duration::from_secs(seconds as u64)),
            };
            assert_eq!(watch.check(now).is_some(), *jump, "reading {n}");
        }
    }

    #[test]
    fn a_jump_shows_once_in_either_direction() {
        let hour = HOUR as f64;
        check(
            0,
            &[
                (1.0, Some(100), false),
                (hour, Some(110), true),
                (hour + 5.0, Some(115), false),
                (5.0, Some(120), true),
                (6.0, Some(121), false),
            ],
        );
        // Without an uptime, and at the start of a session, only the way back shows.
        check(
            0,
            &[(1.0, None, false), (hour, None, false), (5.0, None, true)],
        );
        check(HOUR, &[(5.0, Some(1), true), (6.0, Some(2), false)]);
        check(0, &[(hour, Some(1), false)]);
    }

    #[test]
    fn sleep_and_small_corrections_are_no_jump() {
        let day = 24 * HOUR;
        check(
            0,
            &[
                (0.0, Some(0), false),
                // Asleep for ten days, with a clock that is 40 seconds a day too fast.
                (10.0 * (day as f64 + 40.0), Some(10 * day), false),
                (10.0 * (day as f64 + 40.0) - 1.5, Some(10 * day), false),
            ],
        );
    }

    #[test]
    fn small_steps_add_up() {
        let back: Vec<_> = (0..9)
            .map(|n| (-n as f64, Some(0), n % 3 == 0 && n > 0))
            .collect();
        check(0, &back);
        let ahead: Vec<_> = (0..62).map(|n| (n as f64, Some(0), n == 61)).collect();
        check(0, &ahead);
    }
}
