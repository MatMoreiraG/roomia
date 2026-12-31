//! What roomia does at start about an inherited realtime CPU time limit (`RLIMIT_RTTIME`,
//! issue 430), and what it says about it. The limit itself is read and raised by
//! `roomia_platform::realtime`.

use std::sync::OnceLock;

use roomia_i18n::t;
use roomia_platform::realtime::{self, Protection, UNLIMITED};

/// What [`protect`] found, so later reports still know the inherited limit.
static STARTED: OnceLock<Option<Protection>> = OnceLock::new();

/// Call at the start of the app and of every process that spawns agents: raises a limit that
/// is too small, and returns the warning to show when it stays too small.
pub fn protect() -> Option<String> {
    (*STARTED.get_or_init(|| realtime::protect().ok())).and_then(warning)
}

/// What [`protect`] did in this process, or the limit as it is when it never ran. `None` where
/// there is no such limit.
pub fn status() -> Option<Protection> {
    match STARTED.get() {
        Some(found) => *found,
        None => realtime::limit().ok().map(|limit| Protection {
            inherited: limit,
            current: limit,
        }),
    }
}

/// The warning for a limit that stays too small; `None` for any other.
pub fn warning(found: Protection) -> Option<String> {
    found.too_low().then(|| {
        t(
            "realtime.warning",
            "The realtime CPU time limit (RLIMIT_RTTIME) is {soft} and roomia cannot raise it: the kernel kills a process when one of its threads runs with realtime scheduling. Install rtkit, then log out and in again.",
        )
        .replace("{soft}", &amount(found.current.soft))
    })
}

/// The limit for a crash report, which is written in English.
pub fn describe(found: Option<Protection>) -> String {
    let Some(found) = found else {
        return "unknown".to_owned();
    };
    let mut text = format!(
        "soft {}, hard {}",
        amount(found.current.soft),
        amount(found.current.hard)
    );
    if found.raised() {
        text.push_str(&format!(
            " (inherited soft {}, raised at start)",
            amount(found.inherited.soft)
        ));
    }
    text
}

/// The line of `roomia doctor`, in the form of its other checks.
pub fn doctor_line(found: Protection) -> String {
    if let Some(warning) = warning(found) {
        return format!("  FAIL  realtime_limit: {warning}");
    }
    let mut line = format!("  ok    realtime_limit: {}", describe(Some(found)));
    if found.raised() {
        line.push_str("; ");
        line.push_str(t(
            "realtime.raised_hint",
            "other programs still inherit the small limit: install rtkit, then log out and in again",
        ));
    }
    line
}

fn amount(microseconds: u64) -> String {
    if microseconds == UNLIMITED {
        "unlimited".to_owned()
    } else {
        format!("{microseconds} us")
    }
}

#[cfg(test)]
mod tests {
    use roomia_platform::realtime::Limit;

    use super::*;

    fn found(inherited: u64, current: u64, hard: u64) -> Protection {
        Protection {
            inherited: Limit {
                soft: inherited,
                hard,
            },
            current: Limit {
                soft: current,
                hard,
            },
        }
    }

    #[test]
    fn a_limit_that_stays_small_warns_and_names_rtkit() {
        let low = found(0, 0, 0);
        let text = warning(low).unwrap();
        assert!(text.contains("is 0 us"), "{text}");
        assert!(text.contains("Install rtkit"), "{text}");
        assert_eq!(doctor_line(low), format!("  FAIL  realtime_limit: {text}"));
        assert_eq!(describe(Some(low)), "soft 0 us, hard 0 us");
    }

    #[test]
    fn a_raised_limit_is_recorded_with_the_inherited_one() {
        let raised = found(0, UNLIMITED, UNLIMITED);
        assert_eq!(warning(raised), None);
        assert_eq!(
            describe(Some(raised)),
            "soft unlimited, hard unlimited (inherited soft 0 us, raised at start)"
        );
        let line = doctor_line(raised);
        assert!(line.starts_with("  ok    realtime_limit: "), "{line}");
        assert!(line.contains("install rtkit"), "{line}");
    }

    #[test]
    fn a_normal_limit_says_only_its_value() {
        let fine = found(200_000, 200_000, 200_000);
        assert_eq!(warning(fine), None);
        assert_eq!(
            doctor_line(fine),
            "  ok    realtime_limit: soft 200000 us, hard 200000 us"
        );
        assert_eq!(describe(None), "unknown");
    }
}
