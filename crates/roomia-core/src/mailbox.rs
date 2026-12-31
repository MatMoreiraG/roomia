//! One participant's mailbox: a folder of numbered messages.
//!
//! The folder holds `inbox/` (unread, one `<number>.json` each, zero padded to 12 digits so names sort), `log/` (read,
//! pruned by age), `counter` (highest number ever assigned, grows and survives reading/pruning) and `mark` (last
//! message read). Mail is pending when the counter is above the mark.
//! Writers and readers share the file lock. A writer renames a complete message into `inbox/` before publishing its
//! number in the counter. A reader moves its messages to the log and records the highest number taken before unlocking.
//! The counter can also be watched without taking the folder lock.

use roomia_platform::fs::FileLock as _;
use std::{
    fs::{self, File},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::{room::atomic_write, state::UnlockOnDrop};

const INBOX: &str = "inbox";
const LOG: &str = "log";
const COUNTER: &str = "counter";
const MARK: &str = "mark";

/// Monotonic sequence watermarks for one mailbox.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Watermark {
    /// Highest sequence number of unread mail, or `None` when nothing is unread.
    pub unread: Option<u64>,
    /// Highest sequence number already read (acknowledged).
    pub acknowledged: u64,
}

/// Reads a mailbox's watermarks from `dir` without creating files or marking anything read.
pub fn watermark_in(dir: &Path) -> Result<Watermark> {
    // Read the acknowledged mark first so a delivery between the two reads can only
    // report newer unread mail.
    let acknowledged = read_number(&dir.join(MARK))?;
    let counter = read_number(&dir.join(COUNTER))?;
    Ok(Watermark {
        unread: (counter > acknowledged).then_some(counter),
        acknowledged,
    })
}

/// One message: a number, a time, one summary line and optional sections in a fixed order.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    /// Set by [`Mailbox::deliver`]; whatever the caller put here is replaced.
    #[serde(default)]
    pub number: u64,
    pub time: DateTime<Utc>,
    /// One line.
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub jobs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quotas: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notices: Vec<String>,
    /// Provisional results: mail that carries only these does not hold back a tool call.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provisional: Vec<String>,
    /// Meeting questions for the leader, each the whole text.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub meeting: Vec<String>,
}

impl Envelope {
    /// An envelope stamped now, with no number and no sections.
    pub fn new(summary: impl Into<String>) -> Self {
        Self {
            number: 0,
            time: Utc::now(),
            summary: summary.into(),
            jobs: Vec::new(),
            quotas: Vec::new(),
            notices: Vec::new(),
            provisional: Vec::new(),
            meeting: Vec::new(),
        }
    }

    /// The message as the reader sees it: number, time, summary, then the non-empty sections in
    /// the order jobs, quotas, notices, provisional, meeting.
    pub fn text(&self) -> String {
        let mut text = format!(
            "mail {} {}\n{}\n",
            self.number,
            self.time.format("%Y-%m-%d %H:%M:%S UTC"),
            self.summary
        );
        for (title, lines) in [
            ("jobs", &self.jobs),
            ("quotas", &self.quotas),
            ("notices", &self.notices),
            ("provisional", &self.provisional),
            ("meeting", &self.meeting),
        ] {
            if lines.is_empty() {
                continue;
            }
            text.push_str(&format!("\n{title}:\n"));
            for line in lines {
                text.push_str(&format!("- {line}\n"));
            }
        }
        text
    }
}

pub struct Mailbox {
    dir: PathBuf,
}

impl Mailbox {
    /// Opens one participant's folder, creating `inbox/` and `log/` when missing. A missing
    /// `counter` or `mark` reads as 0.
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self> {
        let dir = dir.into();
        for sub in [INBOX, LOG] {
            fs::create_dir_all(dir.join(sub))
                .with_context(|| format!("creating {}", dir.join(sub).display()))?;
        }
        Ok(Self { dir })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The highest number ever assigned.
    pub fn counter(&self) -> Result<u64> {
        read_number(&self.dir.join(COUNTER))
    }

    /// The number of the last message read.
    pub fn mark(&self) -> Result<u64> {
        read_number(&self.dir.join(MARK))
    }

    /// Returns the highest unread sequence number (if any) and the acknowledged watermark,
    /// without marking anything read.
    pub fn watermark(&self) -> Result<Watermark> {
        watermark_in(&self.dir)
    }

    /// True when a message was delivered that has not been read.
    pub fn pending(&self) -> Result<bool> {
        Ok(self.pending_number()?.is_some())
    }

    pub(crate) fn pending_number(&self) -> Result<Option<u64>> {
        Ok(self.watermark()?.unread)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn wait_for_pending(&self, timeout: Duration) -> Result<Option<u64>> {
        use std::{os::fd::AsFd, time::Instant};

        use nix::{
            errno::Errno,
            poll::{PollFd, PollFlags, ppoll},
            sys::inotify::{AddWatchFlags, InitFlags, Inotify},
        };

        let started = Instant::now();
        let watch = Inotify::init(InitFlags::IN_CLOEXEC | InitFlags::IN_NONBLOCK)?;
        // The counter is atomically replaced, so watch its parent and then recheck the
        // counter to cover a delivery that happened before the watch was installed.
        watch.add_watch(
            &self.dir,
            AddWatchFlags::IN_MOVED_TO | AddWatchFlags::IN_MOVE_SELF,
        )?;
        let mut fds = [PollFd::new(watch.as_fd(), PollFlags::POLLIN)];
        loop {
            if let Some(number) = self.pending_number()? {
                return Ok(Some(number));
            }
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Ok(None);
            }
            match ppoll(&mut fds, Some(remaining.into()), None) {
                Ok(0) | Err(Errno::EINTR) => continue,
                Ok(_) => match watch.read_events() {
                    Ok(events) => anyhow::ensure!(
                        !events.iter().any(|event| event
                            .mask
                            .intersects(AddWatchFlags::IN_IGNORED | AddWatchFlags::IN_MOVE_SELF)),
                        "mailbox directory moved or removed while waiting"
                    ),
                    Err(Errno::EINTR | Errno::EAGAIN) => continue,
                    Err(error) => return Err(error.into()),
                },
                Err(error) => return Err(error.into()),
            }
        }
    }

    /// Without inotify the counter is polled; deliveries are rare and the wait is short.
    #[cfg(not(target_os = "linux"))]
    pub(crate) fn wait_for_pending(&self, timeout: Duration) -> Result<Option<u64>> {
        let started = std::time::Instant::now();
        loop {
            if let Some(number) = self.pending_number()? {
                return Ok(Some(number));
            }
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Ok(None);
            }
            anyhow::ensure!(
                self.dir.is_dir(),
                "mailbox directory moved or removed while waiting"
            );
            std::thread::sleep(remaining.min(Duration::from_millis(50)));
        }
    }

    /// The unread messages when each carries provisional results and nothing else; none when
    /// any carries something more. Marks nothing read; a message that cannot be read counts as
    /// something else.
    pub(crate) fn peek_provisional(&self) -> Result<Vec<Envelope>> {
        let _lock = self.lock()?;
        let mut messages = Vec::new();
        for number in self.inbox_numbers()? {
            let Some(mut mail) = fs::read(self.inbox_path(number))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Envelope>(&bytes).ok())
                .filter(|mail| {
                    !mail.provisional.is_empty()
                        && mail.jobs.is_empty()
                        && mail.quotas.is_empty()
                        && mail.notices.is_empty()
                        && mail.meeting.is_empty()
                })
            else {
                return Ok(Vec::new());
            };
            mail.number = number;
            messages.push(mail);
        }
        Ok(messages)
    }

    /// The number of the newest unread message with a meeting question. Marks nothing read.
    pub(crate) fn newest_meeting(&self) -> Result<Option<u64>> {
        let _lock = self.lock()?;
        Ok(self.inbox_numbers()?.into_iter().rev().find(|&number| {
            fs::read(self.inbox_path(number))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Envelope>(&bytes).ok())
                .is_some_and(|mail| !mail.meeting.is_empty())
        }))
    }

    /// Reads the messages up to `last`, which the caller already holds from a peek: moves them
    /// to `log/` and moves the mark there. Newer mail stays unread.
    pub(crate) fn read_through(&self, last: u64) -> Result<()> {
        let _lock = self.lock()?;
        for number in self.inbox_numbers()? {
            if number <= last {
                self.move_to_log(number)?;
            }
        }
        self.set_mark(last)
    }

    /// Stores the message under the next number and returns that number.
    pub fn deliver(&self, mut envelope: Envelope) -> Result<u64> {
        let _lock = self.lock()?;
        // A crash between the rename and the counter write leaves a message above the counter;
        // the next number must not reuse it.
        let last = self
            .counter()?
            .max(self.mark()?)
            .max(self.inbox_numbers()?.last().copied().unwrap_or(0));
        let number = last + 1;
        envelope.number = number;
        atomic_write(
            &self.inbox_path(number),
            &serde_json::to_vec_pretty(&envelope)?,
        )?;
        atomic_write(&self.dir.join(COUNTER), number.to_string().as_bytes())?;
        Ok(number)
    }

    /// Returns the inbox messages in number order, moves each to `log/` and sets the mark to the
    /// highest number returned.
    pub fn read(&self) -> Result<Vec<Envelope>> {
        let _lock = self.lock()?;
        let messages = self.take()?;
        if let Some(last) = messages.last() {
            self.set_mark(last.number)?;
        }
        Ok(messages)
    }

    /// Lists the inbox and moves the files. The caller holds the folder lock.
    /// When the inbox is empty, everything delivered has been read (the lock keeps writers
    /// out), so the mark catches up with the counter; this heals a read that stopped before it
    /// wrote the mark.
    fn take(&self) -> Result<Vec<Envelope>> {
        let numbers = self.inbox_numbers()?;
        if numbers.is_empty() {
            let counter = self.counter()?;
            if counter > self.mark()? {
                self.set_mark(counter)?;
            }
            return Ok(Vec::new());
        }
        let mut messages = Vec::with_capacity(numbers.len());
        for number in numbers {
            let from = self.inbox_path(number);
            let envelope = match fs::read(&from)
                .map_err(anyhow::Error::from)
                .and_then(|bytes| Ok(serde_json::from_slice::<Envelope>(&bytes)?))
            {
                Ok(mut envelope) => {
                    envelope.number = number;
                    envelope
                }
                // A damaged message must not stay in the inbox and block the reader forever.
                Err(error) => {
                    let mut envelope = Envelope::new("unreadable message");
                    envelope.number = number;
                    envelope.notices.push(format!("{error:#}"));
                    envelope
                }
            };
            self.move_to_log(number)?;
            messages.push(envelope);
        }
        Ok(messages)
    }

    /// Moves one inbox message to `log/`. The caller holds the folder lock.
    fn move_to_log(&self, number: u64) -> Result<()> {
        let to = self.dir.join(LOG).join(file_name(number));
        fs::rename(self.inbox_path(number), &to)?;
        // The log is pruned by the time of the reading, not of the writing.
        File::options()
            .write(true)
            .open(&to)?
            .set_modified(SystemTime::now())?;
        Ok(())
    }

    /// Moves the mark forward to `number`; it never goes back.
    fn set_mark(&self, number: u64) -> Result<()> {
        if number > self.mark()? {
            atomic_write(&self.dir.join(MARK), number.to_string().as_bytes())?;
        }
        Ok(())
    }

    /// Removes the log files last read more than `max_age` ago and returns how many.
    pub fn prune(&self, max_age: Duration) -> Result<usize> {
        let Some(limit) = SystemTime::now().checked_sub(max_age) else {
            return Ok(0);
        };
        let mut removed = 0;
        for entry in fs::read_dir(self.dir.join(LOG))? {
            let entry = entry?;
            if parse_name(&entry.file_name().to_string_lossy()).is_none() {
                continue;
            }
            if entry.metadata()?.modified()? < limit {
                match fs::remove_file(entry.path()) {
                    Ok(()) => removed += 1,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
        Ok(removed)
    }

    fn lock(&self) -> Result<UnlockOnDrop> {
        let lock = roomia_platform::fs::open_dir_lock(&self.dir)?;
        lock.lock_file()?;
        Ok(UnlockOnDrop(lock))
    }

    fn inbox_path(&self, number: u64) -> PathBuf {
        self.dir.join(INBOX).join(file_name(number))
    }

    /// The numbers of the inbox messages, ascending. Temporary files are skipped.
    fn inbox_numbers(&self) -> Result<Vec<u64>> {
        let mut numbers = Vec::new();
        for entry in fs::read_dir(self.dir.join(INBOX))? {
            if let Some(number) = parse_name(&entry?.file_name().to_string_lossy()) {
                numbers.push(number);
            }
        }
        numbers.sort_unstable();
        Ok(numbers)
    }
}

fn file_name(number: u64) -> String {
    format!("{number:012}.json")
}

fn parse_name(name: &str) -> Option<u64> {
    let stem = name.strip_suffix(".json")?;
    if stem.is_empty() || !stem.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    stem.parse().ok()
}

fn read_number(path: &Path) -> Result<u64> {
    match fs::read_to_string(path) {
        Ok(text) => text
            .trim()
            .parse()
            .with_context(|| format!("{} does not hold a number", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    fn mailbox() -> Result<(tempfile::TempDir, Mailbox)> {
        let root = tempfile::tempdir()?;
        let mailbox = Mailbox::open(root.path().join("leader"))?;
        Ok((root, mailbox))
    }

    fn job(text: &str) -> Envelope {
        let mut envelope = Envelope::new("one job finished");
        envelope.jobs.push(text.to_string());
        envelope
    }

    fn log_names(mailbox: &Mailbox) -> Result<Vec<String>> {
        let mut names = fs::read_dir(mailbox.dir().join(LOG))?
            .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
            .collect::<Result<Vec<_>>>()?;
        names.sort();
        Ok(names)
    }

    #[test]
    fn numbers_grow_and_survive_a_read_and_a_prune() -> Result<()> {
        let (_root, mailbox) = mailbox()?;
        assert_eq!(mailbox.counter()?, 0);
        assert!(!mailbox.pending()?);
        assert_eq!(mailbox.deliver(job("a"))?, 1);
        assert_eq!(mailbox.deliver(job("b"))?, 2);
        assert!(mailbox.pending()?);
        let read = mailbox.read()?;
        assert_eq!(read.iter().map(|m| m.number).collect::<Vec<_>>(), [1, 2]);
        assert_eq!((mailbox.counter()?, mailbox.mark()?), (2, 2));
        assert!(!mailbox.pending()?);
        // Age the log files, prune them, and the next number still follows the counter.
        for name in log_names(&mailbox)? {
            File::options()
                .write(true)
                .open(mailbox.dir().join(LOG).join(name))?
                .set_modified(SystemTime::now() - Duration::from_secs(3600))?;
        }
        assert_eq!(mailbox.prune(Duration::from_secs(60))?, 2);
        assert!(log_names(&mailbox)?.is_empty());
        assert_eq!(mailbox.deliver(job("c"))?, 3);
        assert_eq!(Mailbox::open(mailbox.dir())?.counter()?, 3);
        Ok(())
    }

    #[test]
    fn prune_keeps_recent_log_files() -> Result<()> {
        let (_root, mailbox) = mailbox()?;
        mailbox.deliver(job("a"))?;
        mailbox.read()?;
        assert_eq!(mailbox.prune(Duration::from_secs(3600))?, 0);
        assert_eq!(log_names(&mailbox)?, ["000000000001.json"]);
        Ok(())
    }

    #[test]
    fn a_message_delivered_between_the_listing_and_the_mark_is_still_pending() -> Result<()> {
        let (_root, mailbox) = mailbox()?;
        mailbox.deliver(job("a"))?;
        assert_eq!(
            mailbox.watermark()?,
            Watermark {
                unread: Some(1),
                acknowledged: 0,
            }
        );
        // Take the first batch, then deliver another mail before recording the read mark.
        let listed = {
            let _lock = mailbox.lock()?;
            mailbox.take()?
        };
        assert_eq!(listed.len(), 1);
        // A newer counter must never be used as the mark for an earlier batch of messages.
        assert_eq!(mailbox.deliver(job("b"))?, 2);
        {
            let _lock = mailbox.lock()?;
            mailbox.set_mark(listed[0].number)?;
        }
        assert_eq!(mailbox.mark()?, 1);
        assert!(mailbox.pending()?);
        let expected = Watermark {
            unread: Some(2),
            acknowledged: 1,
        };
        assert_eq!(mailbox.watermark()?, expected);
        assert_eq!(watermark_in(mailbox.dir())?, expected);
        let next = mailbox.read()?;
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].number, 2);
        assert_eq!(next[0].jobs, ["b"]);
        assert!(!mailbox.pending()?);
        assert_eq!(
            mailbox.watermark()?,
            Watermark {
                unread: None,
                acknowledged: 2,
            }
        );
        Ok(())
    }

    #[test]
    fn an_empty_inbox_catches_the_mark_up_after_an_interrupted_read() -> Result<()> {
        let (_root, mailbox) = mailbox()?;
        mailbox.deliver(job("a"))?;
        // The files were moved but the mark was never written.
        {
            let _lock = mailbox.lock()?;
            mailbox.take()?;
        }
        assert!(mailbox.pending()?);
        assert!(mailbox.read()?.is_empty());
        assert!(!mailbox.pending()?);
        Ok(())
    }

    #[test]
    fn two_threads_delivering_get_distinct_numbers() -> Result<()> {
        let (_root, mailbox) = mailbox()?;
        let dir = mailbox.dir().to_path_buf();
        let handles: Vec<_> = (0..2)
            .map(|thread| {
                let dir = dir.clone();
                std::thread::spawn(move || -> Result<Vec<u64>> {
                    let mailbox = Mailbox::open(dir)?;
                    (0..20)
                        .map(|n| mailbox.deliver(job(&format!("{thread}-{n}"))))
                        .collect()
                })
            })
            .collect();
        let mut numbers = BTreeSet::new();
        for handle in handles {
            for number in handle.join().expect("thread panicked")? {
                assert!(numbers.insert(number), "number {number} assigned twice");
            }
        }
        assert_eq!(numbers.len(), 40);
        assert_eq!(numbers.first(), Some(&1));
        assert_eq!(numbers.last(), Some(&40));
        assert_eq!(mailbox.counter()?, 40);
        assert_eq!(mailbox.read()?.len(), 40);
        Ok(())
    }

    #[test]
    fn reading_moves_files_to_the_log_in_number_order() -> Result<()> {
        let (_root, mailbox) = mailbox()?;
        for text in ["a", "b", "c"] {
            mailbox.deliver(job(text))?;
        }
        let read = mailbox.read()?;
        assert_eq!(
            read.iter().map(|m| m.jobs[0].as_str()).collect::<Vec<_>>(),
            ["a", "b", "c"]
        );
        assert!(mailbox.inbox_numbers()?.is_empty());
        assert_eq!(
            log_names(&mailbox)?,
            [
                "000000000001.json",
                "000000000002.json",
                "000000000003.json"
            ]
        );
        assert!(mailbox.read()?.is_empty());
        Ok(())
    }

    #[test]
    fn a_damaged_message_is_moved_and_reported() -> Result<()> {
        let (_root, mailbox) = mailbox()?;
        mailbox.deliver(job("a"))?;
        fs::write(mailbox.inbox_path(1), b"{ not json")?;
        let read = mailbox.read()?;
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].number, 1);
        assert_eq!(read[0].summary, "unreadable message");
        assert!(!mailbox.pending()?);
        assert_eq!(log_names(&mailbox)?.len(), 1);
        Ok(())
    }

    #[test]
    fn empty_sections_are_omitted() -> Result<()> {
        let mut envelope = Envelope::new("one job finished");
        envelope.number = 7;
        let json = serde_json::to_value(&envelope)?;
        let keys: BTreeSet<_> = json.as_object().expect("object").keys().cloned().collect();
        assert_eq!(
            keys,
            ["number", "summary", "time"]
                .map(String::from)
                .into_iter()
                .collect()
        );
        let text = envelope.text();
        assert!(text.starts_with("mail 7 "));
        assert!(text.contains("one job finished"));
        assert!(!text.contains("jobs:") && !text.contains("quotas:") && !text.contains("notices:"));

        envelope.notices.push("n".to_string());
        envelope.jobs.push("j".to_string());
        let text = envelope.text();
        assert!(!text.contains("quotas:"));
        assert!(text.find("jobs:") < text.find("notices:"));
        assert!(text.contains("- j\n") && text.contains("- n\n"));
        let back: Envelope = serde_json::from_value(serde_json::to_value(&envelope)?)?;
        assert_eq!(back, envelope);
        Ok(())
    }

    #[test]
    fn two_mails_arriving_together_give_one_watermark_and_survive_reload() -> Result<()> {
        let root = tempfile::tempdir()?;
        let dir = root.path().join("leader");
        // Reading watermarks before any mailbox exists leaves disk untouched.
        assert_eq!(
            watermark_in(&dir)?,
            Watermark {
                unread: None,
                acknowledged: 0,
            }
        );
        assert!(!dir.exists());

        let mailbox = Mailbox::open(&dir)?;
        assert_eq!(mailbox.deliver(job("a"))?, 1);
        assert_eq!(mailbox.deliver(job("b"))?, 2);
        let expected = Watermark {
            unread: Some(2),
            acknowledged: 0,
        };
        assert_eq!(mailbox.watermark()?, expected);
        // Inspecting the watermark never marks mail read.
        assert_eq!(mailbox.watermark()?, expected);
        drop(mailbox);

        // Reload from disk before reading.
        assert_eq!(watermark_in(&dir)?, expected);
        let reloaded = Mailbox::open(&dir)?;
        assert_eq!(reloaded.watermark()?, expected);
        assert_eq!(reloaded.read()?.len(), 2);
        let after_read = Watermark {
            unread: None,
            acknowledged: 2,
        };
        assert_eq!(reloaded.watermark()?, after_read);
        drop(reloaded);

        // Reload from disk after reading.
        assert_eq!(watermark_in(&dir)?, after_read);
        assert_eq!(Mailbox::open(&dir)?.watermark()?, after_read);
        Ok(())
    }

    #[test]
    fn repeated_read_does_not_move_acknowledged_mark_backwards() -> Result<()> {
        let (_root, mailbox) = mailbox()?;
        mailbox.deliver(job("a"))?;
        mailbox.deliver(job("b"))?;
        assert_eq!(mailbox.read()?.len(), 2);
        let expected = Watermark {
            unread: None,
            acknowledged: 2,
        };
        assert_eq!(mailbox.watermark()?, expected);
        assert!(mailbox.read()?.is_empty());
        assert_eq!(mailbox.watermark()?, expected);
        // Even an explicit lower mark cannot move the acknowledged watermark backwards.
        {
            let _lock = mailbox.lock()?;
            mailbox.set_mark(1)?;
        }
        assert_eq!(mailbox.watermark()?, expected);
        Ok(())
    }
}
