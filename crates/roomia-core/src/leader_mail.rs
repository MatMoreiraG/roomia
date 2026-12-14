//! The leader's mailbox in `<room state>/mail/leader/`, fed by the room's event log.
//!
//! [`crate::events::append`] calls [`deliver_pending`] after it logs new events, so every job
//! event (finished, blocked, failed, cancelled, handoff, stopped at a limit) and every spend
//! notice reaches the mailbox, merged into the newest unread message when that is younger than
//! [`WINDOW`]. The file `delivered` in the mailbox folder keeps the last event `seq` delivered
//! and the message that carried it, so a restart never delivers an event twice and an event
//! the log holds but the mailbox missed is delivered by the next append.
//!
//! [`listen`] is `roomia mail await`: it holds `listening.lock` and returns when mail is pending.

use std::{
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::{
    events::{Event, Kind},
    mailbox::{Envelope, Mailbox},
    room::atomic_write,
    state::UnlockOnDrop,
};

/// Events this close together share one message.
pub const WINDOW: Duration = Duration::from_secs(20);
/// How often [`listen`] looks at the counter.
pub const POLL: Duration = Duration::from_millis(500);

const DELIVERED: &str = "delivered";
const LOCK: &str = "listening.lock";

#[derive(Debug, Default, Deserialize, Serialize)]
struct Delivered {
    /// The last event `seq` put into the mailbox.
    seq: u64,
    /// The message that carried it.
    mail: u64,
}

pub fn dir(room: &Path) -> PathBuf {
    room.join("mail").join("leader")
}

pub fn open(room: &Path) -> Result<Mailbox> {
    Mailbox::open(dir(room))
}

fn delivered(mailbox: &Mailbox) -> Option<Delivered> {
    serde_json::from_slice(&fs::read(mailbox.dir().join(DELIVERED)).ok()?).ok()
}

fn count(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// Puts the events of `log` after the last delivered `seq` into one message. When nothing was
/// delivered before, only the events from `first_new` on count: the history already in the
/// log was never mail. Returns the message number, or `None` when there was nothing to send.
pub fn deliver_pending(room: &Path, log: &[Event], first_new: u64) -> Result<Option<u64>> {
    let mailbox = open(room)?;
    let floor = delivered(&mailbox).map_or(first_new.saturating_sub(1), |state| state.seq);
    let mut events: Vec<&Event> = log.iter().filter(|event| event.seq > floor).collect();
    events.sort_by_key(|event| event.seq);
    let Some(last) = events.last().map(|event| event.seq) else {
        return Ok(None);
    };
    let mut jobs = Vec::new();
    let mut notices = Vec::new();
    for event in &events {
        if matches!(event.kind, Kind::Spend | Kind::Plan) {
            notices.push(event.line.clone());
        } else {
            jobs.push(event.line.clone());
        }
    }
    let all_finished = events.iter().all(|event| event.kind == Kind::Finished);
    let summary = if all_finished {
        format!("{} finished", count(jobs.len(), "job", "jobs"))
    } else {
        let mut parts = Vec::new();
        if !jobs.is_empty() {
            parts.push(count(jobs.len(), "job", "jobs"));
        }
        if !notices.is_empty() {
            parts.push(count(notices.len(), "notice", "notices"));
        }
        parts.join(", ")
    };
    let mut envelope = Envelope::new(summary);
    envelope.jobs = jobs;
    envelope.notices = notices;
    let mail = mailbox.deliver_or_merge(envelope, WINDOW)?;
    let state = Delivered { seq: last, mail };
    atomic_write(
        &mailbox.dir().join(DELIVERED),
        &serde_json::to_vec_pretty(&state)?,
    )?;
    Ok(Some(mail))
}

/// The number of the unread message that carries the events up to `seq`, for the channel notice.
/// `None` when they are not in the mailbox yet or the leader already read that message.
pub fn mail_for(room: &Path, seq: u64) -> Option<u64> {
    let mailbox = Mailbox::open(dir(room)).ok()?;
    let state = delivered(&mailbox)?;
    (state.seq >= seq && state.mail > mailbox.mark().ok()?).then_some(state.mail)
}

/// `roomia mail read` and the MCP tool `readmail`: the unread messages as text, or `no mail`.
pub fn read_text(room: &Path) -> Result<String> {
    let messages = open(room)?.read()?;
    if messages.is_empty() {
        return Ok("no mail".into());
    }
    Ok(messages
        .iter()
        .map(Envelope::text)
        .collect::<Vec<_>>()
        .join("\n")
        .trim_end()
        .to_owned())
}

#[derive(Debug, PartialEq, Eq)]
pub enum Listen {
    /// Mail is pending; the number is the highest message.
    Mail(u64),
    /// Another `roomia mail await` holds the lock.
    Busy,
}

/// Takes `listening.lock` without blocking, then checks the counter against the mark every
/// `poll` until mail is pending (at once when it already is). It does no other work while it
/// sleeps. The lock is released when this returns or the process dies.
pub fn listen(room: &Path, poll: Duration) -> Result<Listen> {
    let mailbox = open(room)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(mailbox.dir().join(LOCK))?;
    if lock.try_lock().is_err() {
        return Ok(Listen::Busy);
    }
    let _lock = UnlockOnDrop(lock);
    loop {
        if mailbox.pending()? {
            return Ok(Listen::Mail(mailbox.counter()?));
        }
        std::thread::sleep(poll);
    }
}

/// True while some `roomia mail await` holds the lock.
pub fn listening(room: &Path) -> bool {
    let Ok(file) = File::open(dir(room).join(LOCK)) else {
        return false;
    };
    file.try_lock().is_err()
}

#[cfg(test)]
mod tests {
    use chrono::Utc;

    use super::*;
    use crate::events;

    fn event(key: &str, kind: Kind, line: &str) -> Event {
        Event {
            seq: 0,
            at: Utc::now(),
            kind,
            key: key.into(),
            job: Some(key.into()),
            finished: None,
            agent: None,
            chair: None,
            status: None,
            line: line.into(),
            text: None,
        }
    }

    fn room() -> Result<tempfile::TempDir> {
        Ok(tempfile::tempdir()?)
    }

    #[test]
    fn two_events_in_the_window_become_one_message() -> Result<()> {
        let room = room()?;
        events::append(room.path(), [event("a", Kind::Finished, "job a finished")])?;
        events::append(room.path(), [event("b", Kind::Finished, "job b finished")])?;
        assert_eq!(open(room.path())?.counter()?, 1);
        let text = read_text(room.path())?;
        assert!(text.starts_with("mail 1 "), "{text}");
        assert!(text.contains("2 jobs"), "{text}");
        assert!(
            text.contains("- job a finished\n- job b finished"),
            "{text}"
        );
        Ok(())
    }

    #[test]
    fn a_batch_gets_a_finished_summary_and_spend_goes_to_notices() -> Result<()> {
        let room = room()?;
        events::append(
            room.path(),
            [
                event("a", Kind::Finished, "job a finished"),
                event("b", Kind::Finished, "job b finished"),
            ],
        )?;
        assert!(read_text(room.path())?.contains("2 jobs finished"));
        events::append(room.path(), [event("s", Kind::Spend, "spend without job")])?;
        events::append(room.path(), [event("c", Kind::Failed, "job c failed")])?;
        let text = read_text(room.path())?;
        assert!(text.contains("notices:\n- spend without job"), "{text}");
        assert!(text.contains("jobs:\n- job c failed"), "{text}");
        Ok(())
    }

    #[test]
    fn delivery_is_idempotent_per_seq() -> Result<()> {
        let room = room()?;
        let added = events::append(room.path(), [event("a", Kind::Finished, "job a finished")])?;
        let log = events::load(room.path());
        let mailbox = open(room.path())?;
        assert_eq!(mailbox.counter()?, 1);
        // Delivering the same log again, as after a restart, adds nothing.
        assert_eq!(deliver_pending(room.path(), &log, added[0].seq)?, None);
        assert_eq!(deliver_pending(room.path(), &log, 1)?, None);
        assert_eq!(mailbox.counter()?, 1);
        // The same event key is not logged again, so no new mail either.
        events::append(room.path(), [event("a", Kind::Finished, "job a finished")])?;
        assert_eq!(mailbox.counter()?, 1);
        // A new event is delivered once.
        mailbox.read()?;
        events::append(room.path(), [event("b", Kind::Finished, "job b finished")])?;
        assert_eq!(mailbox.counter()?, 2);
        assert_eq!(read_text(room.path())?.matches("job b finished").count(), 1);
        assert_eq!(read_text(room.path())?, "no mail");
        Ok(())
    }

    #[test]
    fn history_in_the_log_is_not_mailed_on_first_use() -> Result<()> {
        let room = room()?;
        let old = Event {
            seq: 1,
            ..event("old", Kind::Finished, "old job")
        };
        fs::write(
            events::log_path(room.path()),
            format!("{}\n", serde_json::to_string(&old)?),
        )?;
        events::append(room.path(), [event("new", Kind::Finished, "new job")])?;
        let text = read_text(room.path())?;
        assert!(
            text.contains("new job") && !text.contains("old job"),
            "{text}"
        );
        Ok(())
    }

    #[test]
    fn a_missed_event_is_delivered_by_the_next_append() -> Result<()> {
        let room = room()?;
        events::append(room.path(), [event("a", Kind::Finished, "job a finished")])?;
        // The log gained an event without the mailbox hearing of it.
        let missed = Event {
            seq: 2,
            ..event("m", Kind::Finished, "job m finished")
        };
        let mut log = fs::read_to_string(events::log_path(room.path()))?;
        log.push_str(&format!("{}\n", serde_json::to_string(&missed)?));
        fs::write(events::log_path(room.path()), log)?;
        events::append(room.path(), [event("b", Kind::Finished, "job b finished")])?;
        let text = read_text(room.path())?;
        assert!(text.contains("job m finished") && text.contains("job b finished"));
        Ok(())
    }

    #[test]
    fn readmail_returns_the_mail_and_then_says_no_mail() -> Result<()> {
        let room = room()?;
        assert_eq!(read_text(room.path())?, "no mail");
        events::append(room.path(), [event("a", Kind::Finished, "job a finished")])?;
        assert!(read_text(room.path())?.contains("job a finished"));
        assert_eq!(read_text(room.path())?, "no mail");
        Ok(())
    }

    #[test]
    fn the_notice_names_the_unread_message_only() -> Result<()> {
        let room = room()?;
        let added = events::append(room.path(), [event("a", Kind::Finished, "job a finished")])?;
        let seq = added[0].seq;
        assert_eq!(mail_for(room.path(), seq), Some(1));
        assert_eq!(mail_for(room.path(), seq + 1), None);
        read_text(room.path())?;
        assert_eq!(mail_for(room.path(), seq), None);
        Ok(())
    }

    #[test]
    fn await_returns_at_once_when_mail_is_pending_and_frees_the_lock() -> Result<()> {
        let room = room()?;
        events::append(room.path(), [event("a", Kind::Finished, "job a finished")])?;
        let sixty = Duration::from_secs(60);
        assert_eq!(listen(room.path(), sixty)?, Listen::Mail(1));
        assert!(!listening(room.path()));
        assert_eq!(listen(room.path(), sixty)?, Listen::Mail(1));
        Ok(())
    }

    #[test]
    fn a_second_await_is_refused_and_a_delivery_ends_the_first() -> Result<()> {
        let room = room()?;
        let path = room.path().to_path_buf();
        let first = std::thread::spawn({
            let path = path.clone();
            move || listen(&path, Duration::from_millis(10))
        });
        let started = std::time::Instant::now();
        while !listening(&path) {
            assert!(started.elapsed() < Duration::from_secs(10), "no lock");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(listen(&path, Duration::from_millis(10))?, Listen::Busy);
        // The refused copy did not end the first; a message does.
        std::thread::sleep(Duration::from_millis(50));
        assert!(!first.is_finished());
        events::append(&path, [event("a", Kind::Finished, "job a finished")])?;
        assert_eq!(first.join().expect("thread panicked")?, Listen::Mail(1));
        assert!(!listening(&path));
        Ok(())
    }
}
