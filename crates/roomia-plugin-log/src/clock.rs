//! The time the writer stamps on records.
//!
//! The simulated week of `week.rs` sets it. That is possible only in this crate's own unit tests:
//! `cfg(test)` leaves no setter, option or variable in anything that is built to run.

#[cfg(not(test))]
pub(crate) fn now() -> chrono::DateTime<chrono::Utc> {
    chrono::Utc::now()
}

#[cfg(test)]
pub(crate) use simulated::now;

#[cfg(test)]
pub(crate) mod simulated {
    use std::cell::Cell;

    use chrono::{DateTime, Utc};

    thread_local! {
        static NOW: Cell<Option<DateTime<Utc>>> = const { Cell::new(None) };
    }

    pub fn now() -> DateTime<Utc> {
        NOW.get().unwrap_or_else(Utc::now)
    }

    pub fn set(now: DateTime<Utc>) {
        NOW.set(Some(now));
    }
}
