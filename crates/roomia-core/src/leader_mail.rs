//! The leader's mailbox in `<room state>/mail/leader/`, fed by the room's event log.
//! [`crate::events::append`] calls [`deliver_pending`] after logging new events, so every job event (finished, blocked,
//! failed, cancelled, handoff, stopped at a limit) and every spend notice reaches the mailbox as its own message,
//! delivered at once with no batching window. `delivered` keeps the last event `seq` delivered and its message, so a
//! restart never delivers an event twice and an event the log holds but the mailbox missed is delivered next append.
//! [`listen`] backs `roomia mail await` and MCP `awaitmail`.
//!
//! [`post_meeting`] puts a meeting question into the same mailbox, so that nothing is typed into
//! the leader's terminal. The leader answers it with MCP `meeting_answer`.

use roomia_platform::fs::FileLock as _;
use std::{
    fs::{self, File, OpenOptions, TryLockError},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::{
    events::{Event, Kind},
    instances,
    leader_input::{self, Outcome, Request, Store, Target},
    mailbox::{Envelope, Mailbox},
    names::Names,
    quota::{Budgets, Quota, Reading},
    room::atomic_write,
    route::Settings,
    state::UnlockOnDrop,
    view::Mode,
};

pub use crate::mailbox::Watermark;

/// Maximum idle wait for an `awaitmail` request or `roomia mail await` command.
pub const WAIT_TIMEOUT: Duration = Duration::from_secs(30);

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

/// The account the ended job of `event` ran on, from its record; else the event's agent.
fn job_account(room: &Path, event: &Event) -> Option<String> {
    let id = event.job.as_deref()?;
    let record: Option<serde_json::Value> = fs::read(room.join("jobs").join(format!("{id}.json")))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    record
        .as_ref()
        .and_then(|job| job["account"].as_str().or_else(|| job["agent"].as_str()))
        .map(str::to_owned)
        .or_else(|| event.agent.clone())
}

/// One line per account that the ended jobs among `events` used. Only cached readings: nothing
/// here starts a CLI or goes to the network.
fn quota_lines(room: &Path, events: &[&Event]) -> Vec<String> {
    let mut accounts: Vec<String> = Vec::new();
    for event in events.iter().filter(|event| event.finished.is_some()) {
        if let Some(account) = job_account(room, event)
            && !accounts.contains(&account)
        {
            accounts.push(account);
        }
    }
    if accounts.is_empty() {
        return Vec::new();
    }
    let settings = Settings::load(room).ok();
    let known = settings.as_ref().map_or_else(Vec::new, |settings| {
        instances::quota_instances_or_skip(room, settings, &mut Vec::new())
    });
    let budgets = Budgets::load(Some(room));
    let names = Names::load();
    let now = Utc::now();
    accounts
        .iter()
        .map(|account| {
            let reading = settings.as_ref().and_then(|settings| {
                let instance = known
                    .iter()
                    .find(|instance| instance.account_name() == account)?;
                let quota = instance.quota_in(room, settings, &budgets, Mode::ReadOnly);
                Some((instance.adapter().name(), quota))
            });
            let name = names.show(account);
            match reading {
                Some((adapter, quota)) => quota_line(name, adapter, &quota, now),
                None => format!("{name}: quota unknown"),
            }
        })
        .collect()
}

/// `name: 5 h 42% (3m ago), Weekly unknown`. A window with no reading, or one read before its
/// reset, is unknown.
fn quota_line(name: &str, adapter: &str, quota: &Quota, now: DateTime<Utc>) -> String {
    let windows: Vec<String> = quota
        .windows
        .iter()
        .map(|window| {
            let reset = window.used != Reading::Limited
                && window.resets_at.is_some_and(|reset| reset <= now);
            if window.used == Reading::Unknown || reset {
                return format!("{} unknown", window.name);
            }
            let age = window
                .short_age(now)
                .map_or_else(String::new, |age| format!(" ({age})"));
            format!("{} {}{age}", window.name, window.label(adapter, now))
        })
        .collect();
    if windows.is_empty() {
        return format!("{name}: quota unknown");
    }
    format!("{name}: {}", windows.join(", "))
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
    let mut provisional = Vec::new();
    for event in &events {
        match event.kind {
            Kind::Spend | Kind::Plan => notices.push(event.line.clone()),
            Kind::Provisional => provisional.push(event.line.clone()),
            _ => jobs.push(event.line.clone()),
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
        if !provisional.is_empty() {
            parts.push(count(
                provisional.len(),
                "provisional result",
                "provisional results",
            ));
        }
        parts.join(", ")
    };
    let mut envelope = Envelope::new(summary);
    envelope.jobs = jobs;
    envelope.quotas = quota_lines(room, &events);
    envelope.notices = notices;
    envelope.provisional = provisional;
    let mail = mailbox.deliver(envelope)?;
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

/// Hands the stored [`leader_input`] request `id` of a meeting to the leader session `target` by
/// mail, for a leader whose mail channel notifies it. The request counts as acknowledged once it
/// is in the mailbox: the leader reads it at its next turn, and no other attempt sends it again.
/// A mailbox that cannot be written leaves it unavailable.
pub fn post_meeting(
    room: &Path,
    id: &str,
    target: &Target,
) -> Result<Request, leader_input::Error> {
    let store = Store::new(room);
    let request = store.begin(id, target, Utc::now())?;
    let mut envelope = Envelope::new("1 meeting question");
    envelope.meeting = vec![meeting_text(id, &request.text)];
    let outcome = match open(room).and_then(|mailbox| mailbox.deliver(envelope)) {
        Ok(_) => Outcome::Acknowledged,
        Err(error) => Outcome::Unavailable(format!("{error:#}")),
    };
    store.finish(id, outcome, Utc::now())
}

/// The request as the mail gives it: the same words, answered with the MCP tool `meeting_answer`
/// instead of the shell command they end with.
fn meeting_text(id: &str, text: &str) -> String {
    let parts = text
        .rsplit_once("Answer with this command")
        .and_then(|(question, command)| {
            let (_, example) = command.split_once("<<'JSON'\n")?;
            Some((question.trim_end(), example.strip_suffix("\nJSON")?))
        });
    let (question, example) = match parts {
        Some((question, example)) => (question, Some(example)),
        None => (text, None),
    };
    let mut body = format!(
        "{question}\n\nAnswer with the MCP tool meeting_answer, not with a shell command: set \
         \"request\" to \"{id}\" and \"answer\" to one JSON object. Do not repeat this question \
         or your answer in the chat."
    );
    if let Some(example) = example {
        body.push_str("\nPut your answer in place of this example:\n");
        body.push_str(example);
    }
    body
}

/// The number of the newest unread message with a meeting question, for the channel notice.
pub fn meeting_mail(room: &Path) -> Option<u64> {
    if !has_unread(room) {
        return None;
    }
    open(room).ok()?.newest_meeting().ok()?
}

/// Returns the leader mailbox's highest unread sequence number (if any) and the highest
/// acknowledged sequence number, without marking anything read or creating mailbox files.
pub fn watermark(room: &Path) -> Result<Watermark> {
    crate::mailbox::watermark_in(&dir(room))
}

/// True while the mailbox holds unread messages.
pub fn has_unread(room: &Path) -> bool {
    watermark(room).is_ok_and(|state| state.unread.is_some())
}

/// True while unread mail must hold back the leader's next tool call. Mail that only says a
/// provisional result is ready does not.
pub fn gates_calls(room: &Path) -> bool {
    has_unread(room) && !matches!(peek_provisional(room), Ok(Some(_)))
}

/// Unread mail that only says provisional results are ready, not yet marked read.
#[derive(Debug)]
pub struct Provisional {
    /// The messages as `readmail` would return them.
    pub text: String,
    /// The number of the newest of them.
    last: u64,
}

/// The unread mail when all of it is provisional results, without marking it read: the caller
/// calls [`mark_read`] once the text has reached the leader.
pub fn peek_provisional(room: &Path) -> Result<Option<Provisional>> {
    if !has_unread(room) {
        return Ok(None);
    }
    let messages = open(room)?.peek_provisional()?;
    Ok(messages.last().map(|newest| Provisional {
        text: render(&messages),
        last: newest.number,
    }))
}

/// Marks the mail of a [`peek_provisional`] read. Mail delivered since stays unread.
pub fn mark_read(room: &Path, mail: &Provisional) -> Result<()> {
    open(room)?.read_through(mail.last)
}

fn render(messages: &[Envelope]) -> String {
    messages
        .iter()
        .map(Envelope::text)
        .collect::<Vec<_>>()
        .join("\n")
        .trim_end()
        .to_owned()
}

/// `roomia mail read` and the MCP tool `readmail`: the unread messages as text, or `no mail`.
pub fn read_text(room: &Path) -> Result<String> {
    let messages = open(room)?.read()?;
    if messages.is_empty() {
        return Ok("no mail".into());
    }
    Ok(render(&messages))
}

#[derive(Debug, PartialEq, Eq)]
pub enum Listen {
    /// Mail is pending; the number is the highest message.
    Mail(u64),
    /// Another waiter holds the lock.
    Busy,
    /// The wait elapsed with no unread mail.
    Timeout,
}

/// Returns pending mail immediately. With an empty mailbox, holds `listening.lock` until
/// mail arrives or the timeout elapses. Waiting leaves the read mark alone.
pub fn listen(room: &Path, timeout: Duration) -> Result<Listen> {
    let mailbox = open(room)?;
    if let Some(number) = mailbox.pending_number()? {
        return Ok(Listen::Mail(number));
    }
    if timeout.is_zero() {
        return Ok(Listen::Timeout);
    }
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(mailbox.dir().join(LOCK))?;
    let _lock = match lock.try_lock_file() {
        Ok(()) => UnlockOnDrop(lock),
        Err(TryLockError::WouldBlock) => {
            return Ok(mailbox.pending_number()?.map_or(Listen::Busy, Listen::Mail));
        }
        Err(TryLockError::Error(error)) => return Err(error.into()),
    };
    Ok(mailbox
        .wait_for_pending(timeout)?
        .map_or(Listen::Timeout, Listen::Mail))
}

/// True while a CLI or MCP waiter holds the lock.
pub fn listening(room: &Path) -> bool {
    let Ok(file) = File::open(dir(room).join(LOCK)) else {
        return false;
    };
    matches!(file.try_lock_file(), Err(TryLockError::WouldBlock))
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
    fn the_mail_gives_the_cached_quota_of_the_accounts_of_ended_jobs() -> Result<()> {
        let room = room()?;
        fs::create_dir_all(room.path().join("jobs"))?;
        for id in ["a", "b"] {
            fs::write(
                room.path().join("jobs").join(format!("{id}.json")),
                r#"{"agent": "claude", "account": "no-such-account"}"#,
            )?;
        }
        let ended = |id: &str| Event {
            finished: Some(Utc::now()),
            ..event(id, Kind::Finished, "job finished")
        };
        events::append(room.path(), [ended("a"), ended("b")])?;
        let text = read_text(room.path())?;
        assert_eq!(
            text.matches("quotas:\n- no-such-account: quota unknown")
                .count(),
            1,
            "{text}"
        );
        assert_eq!(text.matches("no-such-account").count(), 1, "{text}");

        let now = Utc::now();
        let window = |name: &str, used, resets_at| crate::quota::Window {
            name: name.into(),
            used,
            resets_at,
            read_at: Some(now - chrono::TimeDelta::minutes(3)),
            credits: None,
        };
        let quota = Quota {
            agent: "work".into(),
            windows: vec![
                window("5 h", Reading::Exact(42.0), None),
                window("Weekly", Reading::Unknown, None),
                window("Old", Reading::Exact(90.0), Some(now)),
            ],
            limits: Default::default(),
            plan: None,
            error: None,
        };
        assert_eq!(
            quota_line("work", "claude", &quota, now),
            "work: 5 h 42% (3m ago), Weekly unknown, Old unknown"
        );
        Ok(())
    }

    #[test]
    fn two_events_in_quick_succession_become_two_messages() -> Result<()> {
        let room = room()?;
        events::append(room.path(), [event("a", Kind::Finished, "job a finished")])?;
        events::append(room.path(), [event("b", Kind::Finished, "job b finished")])?;
        let mailbox = open(room.path())?;
        assert_eq!(mailbox.counter()?, 2);
        let text = read_text(room.path())?;
        assert!(
            text.contains("mail 1 ") && text.contains("mail 2 "),
            "{text}"
        );
        assert_eq!(text.matches("- job a finished").count(), 1, "{text}");
        assert_eq!(text.matches("- job b finished").count(), 1, "{text}");
        // The delivered file points at the last message.
        assert_eq!(delivered(&mailbox).map(|state| state.mail), Some(2));
        Ok(())
    }

    #[test]
    fn a_batch_gets_a_finished_summary_and_each_later_append_its_own_message() -> Result<()> {
        let room = room()?;
        events::append(
            room.path(),
            [
                event("a", Kind::Finished, "job a finished"),
                event("b", Kind::Finished, "job b finished"),
            ],
        )?;
        assert_eq!(open(room.path())?.counter()?, 1);
        assert!(read_text(room.path())?.contains("2 jobs finished"));
        events::append(room.path(), [event("s", Kind::Spend, "spend without job")])?;
        events::append(room.path(), [event("c", Kind::Failed, "job c failed")])?;
        assert_eq!(open(room.path())?.counter()?, 3);
        let text = read_text(room.path())?;
        assert!(
            text.contains("mail 2 ") && text.contains("mail 3 "),
            "{text}"
        );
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
    fn a_meeting_question_goes_to_the_mail_once_and_names_the_tool() -> Result<()> {
        let room = room()?;
        let target = Target {
            program: "claude".into(),
            session_id: "s".into(),
            generation: 1,
        };
        let id = "conduct.m.1.1";
        let text = "You lead meeting m.\n\nAnswer with this command:\n\nroomia --room /r meeting \
                    decide m conduct.m.1.1 <<'JSON'\n{\"message\": \"Go.\"}\nJSON";
        Store::new(room.path()).submit(id, target.clone(), text, Utc::now())?;
        assert_eq!(meeting_mail(room.path()), None);

        let sent = post_meeting(room.path(), id, &target)?;
        assert_eq!(sent.state, leader_input::State::Acknowledged);
        assert_eq!(meeting_mail(room.path()), Some(1));
        assert!(gates_calls(room.path()));
        assert!(post_meeting(room.path(), id, &target).is_err());
        events::append(room.path(), [event("a", Kind::Finished, "job a finished")])?;
        assert_eq!(meeting_mail(room.path()), Some(1));

        let mail = read_text(room.path())?;
        assert!(mail.contains("You lead meeting m."), "{mail}");
        assert!(mail.contains("meeting_answer"), "{mail}");
        assert!(mail.contains(&format!("\"{id}\"")), "{mail}");
        assert!(mail.contains("{\"message\": \"Go.\"}"), "{mail}");
        assert!(!mail.contains("roomia --room"), "{mail}");
        assert_eq!(meeting_mail(room.path()), None);
        Ok(())
    }

    #[test]
    fn await_reports_the_highest_number_without_reading_mail() -> Result<()> {
        let room = room()?;
        let mailbox = open(room.path())?;
        mailbox.deliver(Envelope::new("first"))?;
        mailbox.deliver(Envelope::new("second"))?;
        assert_eq!(listen(room.path(), Duration::ZERO)?, Listen::Mail(2));
        assert!(!listening(room.path()));
        assert_eq!(mailbox.mark()?, 0);
        assert_eq!(mailbox.read()?.len(), 2);
        assert_eq!(listen(room.path(), Duration::ZERO)?, Listen::Timeout);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_empty_wait_times_out_and_releases_the_listener_lock() -> Result<()> {
        let room = room()?;
        let timeout = Duration::from_millis(20);
        let started = std::time::Instant::now();
        assert_eq!(listen(room.path(), timeout)?, Listen::Timeout);
        assert!(started.elapsed() >= timeout);
        assert!(!listening(room.path()));
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_second_await_is_refused_and_a_delivery_ends_the_first() -> Result<()> {
        let room = room()?;
        let path = room.path().to_path_buf();
        let (send, received) = std::sync::mpsc::channel();
        let first_path = path.clone();
        let first = std::thread::spawn(move || {
            send.send(listen(&first_path, Duration::from_secs(15)))
                .expect("test receiver dropped");
        });
        let started = std::time::Instant::now();
        while !listening(&path) {
            assert!(started.elapsed() < Duration::from_secs(10), "no lock");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(listen(&path, WAIT_TIMEOUT)?, Listen::Busy);
        assert!(received.try_recv().is_err());
        events::append(&path, [event("a", Kind::Finished, "job a finished")])?;
        assert_eq!(
            received.recv_timeout(Duration::from_secs(5))??,
            Listen::Mail(1)
        );
        first.join().expect("thread panicked");
        assert!(!listening(&path));
        Ok(())
    }

    #[test]
    fn watermark_tracks_unread_and_acknowledged_across_reloads_and_repeated_reads() -> Result<()> {
        let room = room()?;
        // Inspecting an empty room does not create the mailbox directory.
        assert_eq!(
            watermark(room.path())?,
            Watermark {
                unread: None,
                acknowledged: 0,
            }
        );
        assert!(!dir(room.path()).exists());

        // Two mails arriving before a read collapse into one highest unread watermark.
        events::append(room.path(), [event("a", Kind::Finished, "job a finished")])?;
        events::append(room.path(), [event("b", Kind::Finished, "job b finished")])?;
        let pending = Watermark {
            unread: Some(2),
            acknowledged: 0,
        };
        assert_eq!(watermark(room.path())?, pending);
        assert!(has_unread(room.path()));
        assert_eq!(listen(room.path(), Duration::ZERO)?, Listen::Mail(2));
        // Neither watermark nor listen advances the acknowledged watermark.
        assert_eq!(watermark(room.path())?, pending);

        // readmail advances the acknowledged watermark to the highest sequence returned.
        let text = read_text(room.path())?;
        assert!(text.contains("job a finished") && text.contains("job b finished"));
        let acked = Watermark {
            unread: None,
            acknowledged: 2,
        };
        assert_eq!(watermark(room.path())?, acked);

        // Repeated readmail returns `no mail` and never moves the acknowledged mark backwards.
        assert_eq!(read_text(room.path())?, "no mail");
        assert_eq!(watermark(room.path())?, acked);

        // A later delivery advances only the unread watermark while acknowledged persists.
        events::append(room.path(), [event("c", Kind::Finished, "job c finished")])?;
        assert_eq!(
            watermark(room.path())?,
            Watermark {
                unread: Some(3),
                acknowledged: 2,
            }
        );
        Ok(())
    }
}
