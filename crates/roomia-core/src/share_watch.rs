//! Stops a running agent CLI when its account crosses the user's quota share.
//!
//! The share (`limits` in `routing.toml` or the account budgets) is checked before a call starts,
//! but a long job can cross it while it runs and then die on the provider's 429 with its work
//! left uncommitted. While a call runs, `spawn_checked` asks [`check`] every
//! [`INTERVAL`]; a reading taken after the job started that reaches the share stops the CLI
//! with [`ShareReached`], and the call reports the files the job left behind.

use std::{
    cell::RefCell,
    time::{Duration, Instant},
};

use chrono::{DateTime, Local, Utc};

use crate::quota::{Limits, Quota};

/// How often a running call re-reads its account quota.
pub(crate) const INTERVAL: Duration = Duration::from_secs(30);

type Read = Box<dyn Fn(DateTime<Utc>) -> Quota>;

struct Watch {
    read: Read,
    limits: Limits,
    started: DateTime<Utc>,
    next: Instant,
}

thread_local! {
    static WATCH: RefCell<Option<Watch>> = const { RefCell::new(None) };
}

/// The account reached the user's share while the job ran; roomia stopped the CLI.
#[derive(Debug)]
pub struct ShareReached(pub String);

impl std::fmt::Display for ShareReached {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}. Roomia stopped the job at the share instead of letting it run into the \
             account limit; check the files it left before continuing the job after the reset",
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

/// Watches the account behind `read` against `limits` until the guard drops. The first reading
/// is taken at `first`.
pub(crate) fn start(read: Read, limits: Limits, first: Instant) -> Guard {
    WATCH.with_borrow_mut(|watch| {
        *watch = Some(Watch {
            read,
            limits,
            started: Utc::now(),
            next: first,
        });
    });
    Guard
}

/// Errors once a reading taken since the watch started reaches the share. Cheap between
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
        reached(&(watch.read)(utc), &watch.limits, watch.started, utc)
    })
}

fn reached(
    quota: &Quota,
    limits: &Limits,
    since: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<(), ShareReached> {
    for window in &quota.windows {
        // A reading from before the job is what the start check already passed.
        if window.read_at.is_none_or(|read| read < since)
            || window.resets_at.is_some_and(|reset| reset <= now)
        {
            continue;
        }
        if let Some(limit) = limits.for_window(window)
            && limit.reached(window.used)
        {
            let resets = window.resets_at.map_or_else(String::new, |reset| {
                format!(", resets {}", reset.with_timezone(&Local).format("%H:%M"))
            });
            return Err(ShareReached(format!(
                "{} crossed its share during the job: {}{resets}",
                quota.agent,
                limit.display(window)
            )));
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

    fn share(percent: u8) -> Limits {
        Limits(vec![(
            Period::FiveHour,
            Limit::routing(Path::new("/r"), "claude3", Period::FiveHour, percent),
        )])
    }

    #[test]
    fn stops_only_on_a_fresh_reading_at_or_over_the_share() {
        let now = Utc::now();
        let since = now - TimeDelta::minutes(10);
        let reset = now + TimeDelta::hours(2);
        let fresh = now - TimeDelta::minutes(1);
        let error = reached(&quota(81.0, fresh, reset), &share(80), since, now).unwrap_err();
        assert!(
            error.to_string().contains("claude3 crossed its share"),
            "{error}"
        );
        assert!(reached(&quota(79.0, fresh, reset), &share(80), since, now).is_ok());
        // A reading from before the job, or for a window that has reset since, does not count.
        let old = since - TimeDelta::minutes(1);
        assert!(reached(&quota(95.0, old, reset), &share(80), since, now).is_ok());
        let gone = now - TimeDelta::seconds(1);
        assert!(reached(&quota(95.0, fresh, gone), &share(80), since, now).is_ok());
        // No share set: the provider's own limit applies.
        assert!(reached(&quota(99.0, fresh, reset), &share(100), since, now).is_ok());
    }

    #[test]
    fn a_running_cli_stops_when_the_share_is_crossed() {
        let reset = Utc::now() + TimeDelta::hours(2);
        let _guard = start(
            Box::new(move |now| quota(85.0, now, reset)),
            share(80),
            Instant::now(),
        );
        let mut cmd = Command::new("sleep");
        cmd.arg("20");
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
    fn checks_wait_for_the_interval_and_end_with_the_guard() {
        let reset = Utc::now() + TimeDelta::hours(2);
        let guard = start(
            Box::new(move |now| quota(85.0, now, reset)),
            share(80),
            Instant::now() + INTERVAL,
        );
        assert!(check().is_ok());
        drop(guard);
        assert!(check().is_ok());
        assert!(WATCH.with_borrow(Option::is_none));
    }
}
