//! Stops a running agent CLI when its account crosses the quota cap.
//!
//! The cap is checked before a call starts,
//! but a long job can cross it while it runs and then die on the provider's 429 with its work
//! left uncommitted. While a call runs, `spawn_checked` asks [`check`] every
//! [`INTERVAL`]; a reading taken after the job started that reaches the cap stops the CLI
//! with [`ShareReached`], and the call reports the files the job left behind.

use std::{
    cell::RefCell,
    collections::HashMap,
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};

use crate::{
    burn::{self, Sample},
    quota::{Limits, Quota},
};

/// How often a running call re-reads its account quota.
pub(crate) const INTERVAL: Duration = Duration::from_secs(30);

/// The most points of use the watch will assume arrive before the next reading. A big job can
/// climb several points between readings, so stopping at the cap itself overshoots it.
const MAX_AHEAD: f32 = 10.0;

/// Last reading per window: points used and when it was taken.
type Last = HashMap<String, Sample>;

type Read = Box<dyn Fn(DateTime<Utc>) -> Quota>;

struct Watch {
    read: Read,
    limits: Limits,
    checked_at: DateTime<Utc>,
    next: Instant,
    last: Last,
}

thread_local! {
    static WATCH: RefCell<Option<Watch>> = const { RefCell::new(None) };
}

/// The account reached the cap while the job ran; roomia stopped the CLI. The flag is true when
/// the watch stopped it before the cap, on the rate it saw (C13 `before_or_after`).
#[derive(Debug)]
pub struct ShareReached(pub String, pub bool);

impl std::fmt::Display for ShareReached {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}. Roomia stopped the job. Check the files it left before continuing after the reset.",
            self.0
        )
    }
}

impl std::error::Error for ShareReached {}

/// Ends the watch when dropped.
pub(crate) struct Guard;

impl Drop for Guard {
    fn drop(&mut self) {
        WATCH.with_borrow_mut(|watch| *watch = None);
    }
}

/// Watches for updates since the initial quota check. The first poll is at `first`.
pub(crate) fn start(
    read: Read,
    limits: Limits,
    baseline: Option<&Quota>,
    checked_at: DateTime<Utc>,
    first: Instant,
) -> Guard {
    let last = baseline
        .into_iter()
        .flat_map(|quota| &quota.windows)
        .filter_map(burn::sample)
        .filter(|sample| {
            sample.at <= checked_at && sample.resets_at.is_none_or(|reset| reset > checked_at)
        })
        .map(|sample| (sample.window.clone(), sample))
        .collect();
    WATCH.with_borrow_mut(|watch| {
        *watch = Some(Watch {
            read,
            limits,
            checked_at,
            next: first,
            last,
        });
    });
    Guard
}

/// Errors once a reading taken since the call's initial quota check reaches the cap. Cheap between
/// readings.
pub(crate) fn check() -> Result<(), ShareReached> {
    WATCH.with_borrow_mut(|watch| {
        let Some(watch) = watch else {
            return Ok(());
        };
        let now = Instant::now();
        if now < watch.next {
            return Ok(());
        }
        watch.next = now + INTERVAL;
        let utc = Utc::now();
        let quota = (watch.read)(utc);
        let caps = |limits: &Limits| {
            let mut caps = [None; 2];
            for (period, limit) in &limits.windows {
                caps[*period as usize] = Some(limit.cap);
            }
            caps
        };
        if caps(&watch.limits) != caps(&quota.limits)
            || watch.limits.error() != quota.limits.error()
        {
            quota
                .check_caps(Default::default(), utc)
                .map_err(|error| ShareReached(error.to_string(), false))?;
        }
        watch.limits = quota.limits.clone();
        reached(&quota, &watch.limits, watch.checked_at, utc)?;
        approaching(
            &quota,
            &watch.limits,
            watch.checked_at,
            utc,
            &mut watch.last,
        )
    })
}

/// Errors when the rate seen between the last two readings would carry a window past its cap
/// before the next reading, so the job stops at the cap instead of after it.
fn approaching(
    quota: &Quota,
    limits: &Limits,
    since: DateTime<Utc>,
    now: DateTime<Utc>,
    last: &mut Last,
) -> Result<(), ShareReached> {
    for window in &quota.windows {
        let Some(sample) = burn::sample(window) else {
            continue;
        };
        let read_at = sample.at;
        if read_at < since || window.resets_at.is_some_and(|reset| reset <= now) {
            continue;
        }
        let used = sample.used;
        let before = last.insert(window.name.clone(), sample);
        let (Some(before), Some(limit)) =
            (before, crate::quota::limit_in(&quota.agent, limits, window))
        else {
            continue;
        };
        if read_at <= before.at
            || used <= before.used
            || before.resets_at.is_some_and(|reset| reset <= read_at)
            || !burn::same_period(before.resets_at, window.resets_at)
        {
            continue;
        }
        let rate = (used - before.used) / (read_at - before.at).as_seconds_f32().max(1.0);
        let until_poll = window.resets_at.map_or(INTERVAL.as_secs_f32(), |reset| {
            (reset - now).as_seconds_f32().min(INTERVAL.as_secs_f32())
        });
        let wait = (now - read_at).as_seconds_f32().max(0.0) + until_poll;
        let ahead = (rate * wait).min(MAX_AHEAD);
        if limit.reached_by(window.used, ahead) {
            return Err(ShareReached(
                format!(
                    "{} is rising about {:.1} points a minute and would cross its cap before \
                     the next reading: {}",
                    quota.agent,
                    rate * 60.0,
                    limit.display(window)
                ),
                true,
            ));
        }
    }
    Ok(())
}

fn reached(
    quota: &Quota,
    limits: &Limits,
    since: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<(), ShareReached> {
    for window in &quota.windows {
        // The preflight check already considered readings from before it ran.
        if window.read_at.is_none_or(|read| read < since)
            || window.resets_at.is_some_and(|reset| reset <= now)
        {
            continue;
        }
        if let Some(limit) = crate::quota::limit_in(&quota.agent, limits, window)
            && limit.reached(window.used)
        {
            let resets = window.resets_at.map_or_else(String::new, |reset| {
                format!(", resets {}", crate::posture::reset_time(reset, now))
            });
            return Err(ShareReached(
                format!(
                    "{} crossed its cap during the job: {}{resets}",
                    quota.agent,
                    limit.display(window)
                ),
                false,
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{path::Path, process::Command};

    use chrono::TimeDelta;

    use super::*;
    use crate::quota::{
        Reading, Window,
        limits::{Limit, Period},
    };

    fn quota(used: f32, read_at: DateTime<Utc>, reset: DateTime<Utc>) -> Quota {
        Quota {
            agent: "claude3".into(),
            windows: vec![Window {
                name: "5 h".into(),
                used: Reading::Exact(used),
                resets_at: Some(reset),
                read_at: Some(read_at),
                credits: None,
            }],
            limits: Limits::default(),
            plan: None,
            error: None,
        }
    }

    fn cap(percent: u8) -> Limits {
        Limits {
            windows: vec![(
                Period::FiveHour,
                Limit::routing(Path::new("/r"), "claude3", Period::FiveHour, percent),
            )],
            ..Limits::default()
        }
    }

    #[test]
    fn stops_only_on_a_fresh_reading_at_or_over_the_cap() {
        let now: DateTime<Utc> = "2026-12-02T12:00:00Z".parse().unwrap();
        let since = now - TimeDelta::minutes(10);
        let reset = now + TimeDelta::hours(2);
        let fresh = now - TimeDelta::minutes(1);
        let limits = cap(80);
        assert!(reached(&quota(50.0, fresh, reset), &limits, since, now).is_ok());
        assert!(reached(&quota(79.0, fresh, reset), &limits, since, now).is_ok());
        let error = reached(&quota(80.0, fresh, reset), &limits, since, now).unwrap_err();
        assert!(
            error.to_string().contains("claude3 crossed its cap"),
            "{error}"
        );
        // A reading from before the job, or for a window that has reset since, does not count.
        let old = since - TimeDelta::minutes(1);
        assert!(reached(&quota(95.0, old, reset), &cap(80), since, now).is_ok());
        let gone = now - TimeDelta::seconds(1);
        assert!(reached(&quota(95.0, fresh, gone), &cap(80), since, now).is_ok());
        // A cap at 100 allows a reading of 99.
        assert!(reached(&quota(99.0, fresh, reset), &cap(100), since, now).is_ok());
    }

    #[test]
    fn stops_before_the_cap_when_the_rate_would_cross_it() {
        let now: DateTime<Utc> = "2026-12-02T12:00:00Z".parse().unwrap();
        let since = now - TimeDelta::minutes(10);
        let reset = now + TimeDelta::hours(2);
        let mut last = Last::new();
        let limit = cap(90);
        // First reading only sets the baseline.
        let first = now - TimeDelta::seconds(60);
        assert!(approaching(&quota(80.0, first, reset), &limit, since, first, &mut last).is_ok());
        // 80 -> 84 in a minute: 4 points a minute, 30 s to the next reading is 2 more, still short
        // of 90; the stop comes once the next reading would carry it past.
        assert!(approaching(&quota(84.0, now, reset), &limit, since, now, &mut last).is_ok());
        let later = now + TimeDelta::seconds(60);
        let error =
            approaching(&quota(88.0, later, reset), &limit, since, later, &mut last).unwrap_err();
        assert!(
            error.to_string().contains("rising about 4.0 points"),
            "{error}"
        );
        // A flat window never trips it.
        let mut flat = Last::new();
        assert!(approaching(&quota(88.0, first, reset), &limit, since, first, &mut flat).is_ok());
        assert!(approaching(&quota(88.0, now, reset), &limit, since, now, &mut flat).is_ok());
    }

    #[test]
    fn a_running_cli_stops_when_the_cap_is_crossed() {
        let reset = Utc::now() + TimeDelta::hours(2);
        let _guard = start(
            Box::new(move |now| quota(85.0, now, reset).with_limits(cap(80))),
            cap(80),
            None,
            Utc::now(),
            Instant::now(),
        );
        // A CLI that runs for about 20 seconds; Windows has no sleep program, so it pings.
        let cmd = if cfg!(windows) {
            let mut ping = Command::new("ping");
            ping.args(["-n", "21", "127.0.0.1"]);
            ping
        } else {
            let mut sleep = Command::new("/bin/sleep");
            sleep.arg("20");
            sleep
        };
        let started = Instant::now();
        let Err(error) = crate::adapter::spawn(
            cmd,
            crate::adapter::ProcessLimits::from(Duration::from_secs(60)).for_cli(),
            |_| Ok(()),
        ) else {
            panic!("the CLI ran to the end");
        };
        assert!(error.is::<ShareReached>(), "{error}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn an_exited_cli_can_finish_draining_output_after_crossing_the_cap() {
        let reset = Utc::now() + TimeDelta::hours(2);
        let _guard = start(
            Box::new(move |now| quota(85.0, now, reset).with_limits(cap(80))),
            cap(80),
            None,
            Utc::now(),
            Instant::now() + Duration::from_millis(250),
        );
        let mut cmd = roomia_platform::shell::posix();
        cmd.args(["-c", "(/bin/sleep 1; printf late-output) & exit 0"]);
        let output = crate::adapter::spawn(
            cmd,
            crate::adapter::ProcessLimits::from(Duration::from_secs(5)).for_cli(),
            |_| Ok(()),
        )
        .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"late-output");
    }

    #[test]
    fn considers_quota_updates_between_preflight_and_watch_start() {
        let read = Utc::now() - TimeDelta::seconds(1);
        let reset = read + TimeDelta::hours(2);
        let _guard = start(
            Box::new(move |_| quota(85.0, read, reset).with_limits(cap(80))),
            cap(80),
            None,
            read - TimeDelta::seconds(1),
            Instant::now(),
        );
        assert!(check().is_err());
    }

    #[test]
    fn a_lower_cap_applies_to_a_running_call_after_an_override_expires() {
        let checked = Utc::now();
        let initial_read = checked - TimeDelta::seconds(1);
        let reset = checked + TimeDelta::hours(2);
        let _guard = start(
            Box::new(move |_| quota(75.0, initial_read, reset).with_limits(cap(70))),
            cap(80),
            None,
            checked,
            Instant::now(),
        );
        let error = check().unwrap_err();
        assert!(error.to_string().contains("cap reached"), "{error}");
    }

    #[test]
    fn checks_wait_for_the_interval_and_end_with_the_guard() {
        let reset = Utc::now() + TimeDelta::hours(2);
        let guard = start(
            Box::new(move |now| quota(85.0, now, reset).with_limits(cap(80))),
            cap(80),
            None,
            Utc::now(),
            Instant::now() + INTERVAL,
        );
        assert!(check().is_ok());
        drop(guard);
        assert!(check().is_ok());
        assert!(WATCH.with_borrow(Option::is_none));
    }

    #[test]
    fn projects_from_preflight_on_the_first_fresh_poll() {
        let checked_at = Utc::now() - TimeDelta::seconds(15);
        let read = checked_at - TimeDelta::seconds(15);
        let reset = checked_at + TimeDelta::hours(2);
        let baseline = quota(84.0, read, reset);
        for (next_reset, should_stop) in [(reset, true), (reset + TimeDelta::hours(5), false)] {
            let _guard = start(
                Box::new(move |now| quota(88.0, now, next_reset).with_limits(cap(90))),
                cap(90),
                Some(&baseline),
                checked_at,
                Instant::now(),
            );
            assert_eq!(check().is_err(), should_stop);
        }
    }
}
