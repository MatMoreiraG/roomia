//! Cursor quota: `agent usage` prints three plain-text lines and makes no model call:
//!
//! ```text
//! Plan: Free
//! Usage: 0%
//! Next reset: December 13, 20:47
//! ```
//!
//! The reset has no year or time zone, so it is read as local time and the next such moment.
//! Reading is cache-only; [`refresh_cursor`] runs the CLI at most every [`READ_INTERVAL`] and
//! [`refresh_cursor_forced`] always.

use std::{path::Path, process::Command, time::Duration};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Datelike, Local, NaiveDate, TimeDelta, TimeZone, Utc};

use super::{
    Quota, cache_dir,
    cli_usage::{self, Spec, Usage, UsageWindow, strip_ansi},
};
use crate::adapter::capture;
use crate::adapters::cursor::{CLI, quota as unknown};

/// How long a reading is used before `roomia quota` reads it again. `agent usage` is free and
/// quick, so this is short.
const READ_INTERVAL: TimeDelta = TimeDelta::minutes(10);
const SPEC: Spec = Spec {
    file: "cursor-quota.json",
    interval: READ_INTERVAL,
    label: "Cursor",
};
const WINDOW: &str = "Usage";

/// Whether `Usage: N%` is the share still LEFT (`true`) or the share used (`false`).
///
/// Confirmed 2026-12-13: on the exhausted free plan (calls refused) roomia showed "Usage
/// 100%", which with this constant means `agent usage` printed `Usage: 0%` — 0% left on an
/// exhausted plan, so the printed percent is what is LEFT. Read as "used" the same line
/// would show 0% used, the opposite of the refused calls. If a later reading shows the
/// other way round, flip this one constant; nothing else depends on it.
const USAGE_IS_REMAINING: bool = true;

/// Percent used, from the percent `agent usage` printed (see [`USAGE_IS_REMAINING`]).
fn used_percent(printed: f32, remaining: bool) -> f32 {
    if remaining {
        100.0 - printed
    } else {
        printed
    }
}

pub fn read_cursor(home: &Path, now: DateTime<Utc>) -> Quota {
    read_cursor_in(&cache_dir(home), now)
}

pub(crate) fn read_cursor_in(cache: &Path, now: DateTime<Utc>) -> Quota {
    cli_usage::status(cache, &SPEC, unknown(), now)
}

/// A call was refused for the usage limit: the quota reads `Limited` until the saved reset (or
/// for ten minutes without one) or until the next reading.
pub(crate) fn record_cursor_limit(home: &Path, now: DateTime<Utc>) -> Result<()> {
    record_cursor_limit_in(&cache_dir(home), now)
}

pub(crate) fn record_cursor_limit_in(cache: &Path, now: DateTime<Utc>) -> Result<()> {
    cli_usage::record_limit(cache, &SPEC, now)
}

/// Read `agent usage` when the cached reading is older than the interval or its window has reset.
/// A failure is kept in the cache and shown by the quota; it also stops further tries for ten
/// minutes.
pub fn refresh_cursor(home: &Path) -> Result<()> {
    cli_usage::refresh(&cache_dir(home), &SPEC, Utc::now(), false, usage)
}

/// A manual refresh: runs the CLI now, whatever the interval or an earlier failure.
pub fn refresh_cursor_forced(home: &Path) -> Result<()> {
    cli_usage::refresh(&cache_dir(home), &SPEC, Utc::now(), true, usage)
}

fn usage() -> Result<Usage> {
    let mut cmd = Command::new(CLI);
    cmd.arg("usage")
        .env("NO_COLOR", "1")
        .env_remove("CURSOR_API_KEY");
    let output = capture(cmd, Duration::from_secs(30))?;
    let text = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        let detail = detail.trim();
        bail!(
            "{CLI} usage failed{}",
            if detail.is_empty() {
                String::new()
            } else {
                format!(": {detail}")
            }
        );
    }
    parse(&text, Utc::now())
}

/// The window from `agent usage` output. An error when the usage line is missing or the reset
/// does not read, so a changed format shows up instead of a guessed number.
fn parse(text: &str, now: DateTime<Utc>) -> Result<Usage> {
    let text = strip_ansi(text);
    let (mut plan, mut printed, mut reset) = (None, None, None);
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match key.trim().to_ascii_lowercase().as_str() {
            "plan" if !value.is_empty() => plan = Some(value.to_owned()),
            "usage" => {
                printed = value
                    .strip_suffix('%')
                    .and_then(|number| number.trim().parse::<f32>().ok())
                    .filter(|number| (0.0..=100.0).contains(number));
                if printed.is_none() {
                    bail!("{CLI} usage: cannot read the usage line {line:?}");
                }
            }
            "next reset" => {
                reset =
                    Some(parse_reset(value, now).with_context(|| {
                        format!("{CLI} usage: cannot read the reset {value:?}")
                    })?);
            }
            _ => {}
        }
    }
    let printed = printed.with_context(|| format!("{CLI} usage printed no usage line"))?;
    Ok(Usage {
        plan,
        windows: vec![UsageWindow {
            name: WINDOW.into(),
            used: used_percent(printed, USAGE_IS_REMAINING),
            resets_at: reset,
        }],
        read_at: now,
    })
}

/// `December 13, 20:47` (local time, no year): the next such moment after `now`.
fn parse_reset(text: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    const MONTHS: [&str; 12] = [
        "january",
        "february",
        "march",
        "april",
        "may",
        "june",
        "july",
        "august",
        "september",
        "october",
        "november",
        "december",
    ];
    let mut words = text
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|word| !word.is_empty());
    let month = words.next()?.to_ascii_lowercase();
    let month = MONTHS
        .iter()
        .position(|name| month.len() >= 3 && name.starts_with(&month))? as u32
        + 1;
    let day: u32 = words.next()?.parse().ok()?;
    let (hour, minute) = words.next()?.split_once(':')?;
    let (hour, minute): (u32, u32) = (hour.parse().ok()?, minute.parse().ok()?);
    if words.next().is_some() {
        return None;
    }
    let year = now.with_timezone(&Local).year();
    // A few years ahead cover 29 February.
    (year..year + 8).find_map(|year| {
        let local = NaiveDate::from_ymd_opt(year, month, day)?.and_hms_opt(hour, minute, 0)?;
        let moment = Local.from_local_datetime(&local).earliest()?.to_utc();
        (moment > now).then_some(moment)
    })
}

#[cfg(test)]
mod tests {
    use chrono::Timelike;

    use super::*;
    use crate::quota::Reading;

    const FIXTURE: &str = include_str!("../../tests/fixtures/cursor-usage.txt");

    /// A local time as a UTC moment, so the tests hold in any time zone.
    fn local(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> DateTime<Utc> {
        Local
            .with_ymd_and_hms(year, month, day, hour, minute, 0)
            .earliest()
            .unwrap()
            .to_utc()
    }

    #[test]
    fn parses_the_real_output_as_remaining() {
        let now = local(2026, 12, 6, 12, 0);
        let usage = parse(FIXTURE, now).unwrap();
        assert_eq!(usage.plan.as_deref(), Some("Free"));
        assert_eq!(usage.read_at, now);
        assert_eq!(usage.windows.len(), 1);
        let window = &usage.windows[0];
        assert_eq!(window.name, "Usage");
        // "Usage: 0%" is read as 0% left, so 100% used (see USAGE_IS_REMAINING).
        assert_eq!(window.used, 100.0);
        assert_eq!(window.resets_at, Some(local(2026, 12, 13, 20, 47)));
    }

    #[test]
    fn the_constant_alone_decides_what_the_percent_means() {
        assert_eq!(
            used_percent(0.0, USAGE_IS_REMAINING),
            if USAGE_IS_REMAINING { 100.0 } else { 0.0 }
        );
        assert_eq!(
            used_percent(30.0, USAGE_IS_REMAINING),
            if USAGE_IS_REMAINING { 70.0 } else { 30.0 }
        );
    }

    #[test]
    fn the_exhausted_plan_output_reads_as_fully_used() {
        // The real output on the exhausted free plan (2026-12-13, calls refused): "Usage: 0%"
        // is 0% left, so 100% used. The rejected "used" reading would say 0% used.
        let now = local(2026, 12, 13, 12, 0);
        let text = "Plan: Free\nUsage: 0%\nNext reset: December 20, 09:00\n";
        let usage = parse(text, now).unwrap();
        assert_eq!(usage.windows[0].used, 100.0);
        assert_eq!(used_percent(0.0, false), 0.0);
    }

    #[test]
    fn the_fresh_plan_output_reads_as_unused() {
        // A fresh plan prints the whole allowance left; the rejected "used" reading of the
        // same line would claim 100% used on a plan that has barely been touched.
        let now = local(2026, 12, 13, 12, 0);
        let text = "Plan: Free\nUsage: 100%\nNext reset: December 20, 09:00\n";
        let usage = parse(text, now).unwrap();
        assert_eq!(usage.windows[0].used, 0.0);
        assert_eq!(used_percent(100.0, false), 100.0);
    }

    #[test]
    fn the_reset_is_the_next_occurrence_in_local_time() {
        let now = local(2026, 12, 6, 12, 0);
        let reset = |text| parse_reset(text, now);
        assert_eq!(
            reset("December 13, 20:47"),
            Some(local(2026, 12, 13, 20, 47))
        );
        // Already past this year: next year.
        assert_eq!(reset("December 6, 11:59"), Some(local(2027, 12, 6, 11, 59)));
        assert_eq!(reset("Dec 6, 12:01"), Some(local(2026, 12, 6, 12, 1)));
        assert_eq!(reset("January 2, 03:05"), Some(local(2027, 1, 2, 3, 5)));
        // The same minute is not "next".
        assert_eq!(reset("December 6, 12:00"), Some(local(2027, 12, 6, 12, 0)));
        // 29 February waits for a leap year.
        assert_eq!(reset("February 29, 09:00"), Some(local(2028, 2, 29, 9, 0)));
        let converted = reset("December 13, 20:47").unwrap().with_timezone(&Local);
        assert_eq!((converted.hour(), converted.minute()), (20, 47));
    }

    #[test]
    fn ansi_noise_and_other_lines_are_ignored() {
        let now = local(2026, 12, 6, 12, 0);
        let text = "\u{1b}[1mPlan:\u{1b}[0m Pro\n\u{1b}[32mUsage: 40%\u{1b}[0m\nNext reset: January 1, 00:00\nNote: something else\n";
        let usage = parse(text, now).unwrap();
        assert_eq!(usage.plan.as_deref(), Some("Pro"));
        assert_eq!(usage.windows[0].used, 60.0);
        assert_eq!(usage.windows[0].resets_at, Some(local(2027, 1, 1, 0, 0)));
    }

    #[test]
    fn output_that_does_not_parse_is_an_error_not_a_number() {
        let now = local(2026, 12, 6, 12, 0);
        for text in [
            "",
            "Not logged in. Run agent login.",
            "Plan: Free\nNext reset: December 13, 20:47\n",
            "Plan: Free\nUsage: lots\nNext reset: December 13, 20:47\n",
            "Plan: Free\nUsage: 140%\n",
            "Plan: Free\nUsage: 0%\nNext reset: sometime soon\n",
            "Plan: Free\nUsage: 0%\nNext reset: December 32, 20:47\n",
        ] {
            assert!(parse(text, now).is_err(), "{text:?}");
        }
    }

    #[test]
    fn an_unparsed_screen_leaves_the_quota_unknown_with_the_error() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let error =
            cli_usage::refresh(dir.path(), &SPEC, now, true, || parse("garbage", now)).unwrap_err();
        assert!(error.to_string().contains("no usage line"));
        let quota = cli_usage::status(dir.path(), &SPEC, unknown(), now);
        assert_eq!(quota.windows[0].used, Reading::Unknown);
        assert!(quota.error.unwrap().starts_with("Cursor quota unknown:"));
    }

    #[test]
    fn a_parsed_screen_is_read_back_as_a_window() {
        let dir = tempfile::tempdir().unwrap();
        let now = local(2026, 12, 6, 12, 0);
        cli_usage::refresh(dir.path(), &SPEC, now, false, || parse(FIXTURE, now)).unwrap();
        let quota = cli_usage::status(dir.path(), &SPEC, unknown(), now);
        assert_eq!(quota.agent, "cursor");
        assert_eq!(quota.plan.as_deref(), Some("Free"));
        assert_eq!(quota.windows[0].name, "Usage");
        assert_eq!(quota.windows[0].used, Reading::Exact(100.0));
        assert_eq!(quota.error, None);
    }
}
