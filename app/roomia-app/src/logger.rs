//! The app's `log` logger: warnings and errors from libraries, GPU ones above all, go to
//! stderr, which `crash::init` copies to `app.log`. They are rate limited, so an error that
//! repeats every frame neither fills the disk nor rotates everything else out of the log.

use std::{
    io::Write,
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

use log::{Level, LevelFilter, Log, Metadata, Record};

const WINDOW: Duration = Duration::from_secs(60);
const MESSAGES_PER_WINDOW: u32 = 20;
/// Bytes kept of one message.
const MESSAGE_LIMIT: usize = 2 * 1024;

struct Limit {
    start: Option<Instant>,
    written: u32,
    dropped: u64,
}

impl Limit {
    const fn new() -> Self {
        Self {
            start: None,
            written: 0,
            dropped: 0,
        }
    }

    /// `None` drops the message. `Some` writes it, with how many were dropped before it.
    fn admit(&mut self, now: Instant) -> Option<u64> {
        if self
            .start
            .is_none_or(|start| now.duration_since(start) >= WINDOW)
        {
            self.start = Some(now);
            self.written = 0;
        }
        if self.written >= MESSAGES_PER_WINDOW {
            self.dropped += 1;
            return None;
        }
        self.written += 1;
        Some(std::mem::take(&mut self.dropped))
    }
}

struct Logger {
    limit: Mutex<Limit>,
}

static LOGGER: Logger = Logger {
    limit: Mutex::new(Limit::new()),
};

impl Log for Logger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        metadata.level() <= Level::Warn
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let admitted = self
            .limit
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .admit(Instant::now());
        let Some(dropped) = admitted else {
            return;
        };
        let mut message = record.args().to_string();
        truncate(&mut message, MESSAGE_LIMIT);
        // `eprintln!` panics when stderr is gone; a lost log line must not end the app.
        let mut stderr = std::io::stderr().lock();
        if dropped > 0 {
            let _ = writeln!(stderr, "log: {dropped} messages dropped by the rate limit");
        }
        let _ = writeln!(stderr, "{} {}: {message}", record.level(), record.target());
    }

    fn flush(&self) {}
}

/// Cuts `text` to at most `limit` bytes, on a character boundary.
fn truncate(text: &mut String, limit: usize) {
    if text.len() <= limit {
        return;
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
}

/// Makes this the `log` logger. Does nothing when one is already set.
pub fn init() {
    if log::set_logger(&LOGGER).is_ok() {
        log::set_max_level(LevelFilter::Warn);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_repeating_error_is_bounded_per_window_and_counted() {
        let mut limit = Limit::new();
        let start = Instant::now();
        // 60 frames a second for the whole first window.
        let written = (0..3600)
            .filter_map(|frame| limit.admit(start + Duration::from_millis(frame * 16)))
            .count();
        assert_eq!(written, MESSAGES_PER_WINDOW as usize);
        let dropped = 3600 - u64::from(MESSAGES_PER_WINDOW);
        assert_eq!(limit.admit(start + WINDOW), Some(dropped));
        assert_eq!(limit.admit(start + WINDOW), Some(0));
    }

    #[test]
    fn a_long_message_is_cut_on_a_character_boundary() {
        let mut text = "aéé".to_owned();
        truncate(&mut text, 4);
        assert_eq!(text, "aé");
        truncate(&mut text, 4);
        assert_eq!(text, "aé");
    }
}
