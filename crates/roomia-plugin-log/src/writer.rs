//! The writer the broker holds for one plugin.
//!
//! Records are chained as they are appended and buffered; a flush writes them in one `write`,
//! fsyncs the segment, then replaces `ID.head` atomically. Flushes happen at most once per
//! `flush_interval` from `append` and `tick`, and always on `flush`, `anchor` and `close`.
//! A crash therefore leaves complete lines up to the last fsync, maybe one torn line after
//! them, and a head that is at or behind the file: a valid prefix. The next `open` cuts the
//! torn line and writes a `load` record with result `unclean-exit`.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};

use crate::anchors::{Anchor, Anchors};
use crate::clock::{self, Uptime, Watch};
use crate::files::{
    DEFAULT_MAX_SEGMENT_BYTES, Head, HeadState, LogError, check_id, clock_path, current_path,
    io_err, open_append, open_marker_path, read_head, rotated_numbers, segment_path, split_lines,
    sync_dir, write_atomic, write_head,
};
use crate::record::{Entry, Kind, Record, format_time, genesis};
use crate::verify::Reason;

/// Result of the record written after an unclean exit.
pub const UNCLEAN_EXIT: &str = "unclean-exit";
/// `call` of the record written after an unclean exit.
pub const RECOVER_CALL: &str = "log.recover";
/// Result of the record written when the clock jumped.
pub const UNTRUSTED_TIME: &str = "untrusted-time";
/// `call` of the record written when the clock jumped.
pub const CLOCK_CALL: &str = "log.clock";
/// `call` of the record written after each anchor.
pub const ANCHOR_CALL: &str = "log.anchor";

/// The plugin a writer logs for. `version` and `module` go into every record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plugin {
    pub id: String,
    pub version: String,
    /// Module SHA-256, hex.
    pub module: String,
}

#[derive(Debug, Clone)]
pub struct Options {
    /// Rotate `ID.jsonl` before it would pass this size (16 MiB).
    pub max_segment_bytes: u64,
    /// Minimum time between automatic flushes (1 s).
    pub flush_interval: Duration,
    /// Anchor after this many records (1,000)...
    pub anchor_every: u64,
    /// ...or after this much time with new records (1 h).
    pub anchor_interval: chrono::Duration,
    /// Shows when the clock jumped during a session. Without one, only a time older than the last
    /// record shows.
    pub uptime: Uptime,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            max_segment_bytes: DEFAULT_MAX_SEGMENT_BYTES,
            flush_interval: Duration::from_secs(1),
            anchor_every: 1000,
            anchor_interval: chrono::Duration::hours(1),
            uptime: || None,
        }
    }
}

/// What `open` found after an unclean exit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recovery {
    /// Bytes of a torn last line that were cut off.
    pub torn_bytes: u64,
    /// Seq in `ID.head` when the writer opened.
    pub head_seq: u64,
    /// Last complete record found in the files.
    pub last_seq: u64,
    /// Seq of the `load` record that reports it.
    pub record_seq: u64,
}

struct Pending {
    seq: u64,
    hash: String,
    line: String,
}

pub struct Writer {
    dir: PathBuf,
    plugin: Plugin,
    options: Options,
    installed: String,
    current: PathBuf,
    file: File,
    file_len: u64,
    next_segment: u64,
    last_seq: u64,
    last_hash: String,
    durable: Head,
    /// Half a record may stand after `file_len`.
    dirty: bool,
    /// `current` became a segment, and the new file is not open yet.
    moved: bool,
    /// `ID.head` is older than `durable`.
    head_due: bool,
    pending: Vec<Pending>,
    last_flush: Instant,
    opened_at: DateTime<Utc>,
    watch: Watch,
    /// Seq of the last record of a clock jump in this session, or 0.
    last_jump: u64,
    /// `ID.clock` does not tell of that jump yet.
    flag_due: bool,
    recovery: Option<Recovery>,
    closed: bool,
}

impl Writer {
    /// Opens the log of `plugin.id` in `dir`, creating it when absent. `installed_at` seeds the
    /// chain of a new log and is ignored once record 1 exists.
    ///
    /// Fails with [`LogError::Broken`] when the tail does not match `ID.head` (a cut or edited
    /// tail): the broker should quarantine the plugin rather than write on.
    pub fn open(
        dir: &Path,
        plugin: Plugin,
        installed_at: DateTime<Utc>,
        options: Options,
    ) -> Result<Self, LogError> {
        check_id(&plugin.id)?;
        fs::create_dir_all(dir).map_err(io_err(dir))?;
        let id = plugin.id.as_str();
        let installed = format_time(installed_at);
        let rotated = rotated_numbers(dir, id)?;
        let next_segment = rotated.last().map_or(1, |n| n + 1);
        let current = current_path(dir, id);

        let current_bytes = match fs::read(&current) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(io_err(&current)(e)),
        };
        let head = read_head(dir, id)?;
        let head_seq = match &head {
            HeadState::Present(h) => h.seq,
            _ => 0,
        };
        // The last line of the segments before, read only when it is needed.
        let line_before = || {
            for n in rotated.iter().rev() {
                let path = segment_path(dir, id, *n);
                let bytes = fs::read(&path).map_err(io_err(&path))?;
                if let Some(last) = split_lines(&bytes).0.last() {
                    return Ok(Some(last.to_vec()));
                }
            }
            Ok(None)
        };
        let (mut lines, _) = split_lines(&current_bytes);
        if matches!(head, HeadState::Present(_)) {
            lines.truncate(kept_lines(&lines, id, head_seq, line_before)?);
        }
        let kept_bytes: usize = lines.iter().map(|line| line.len() + 1).sum();
        let torn_bytes = (current_bytes.len() - kept_bytes) as u64;
        let tail_line = match lines.last() {
            Some(line) => Some(line.to_vec()),
            None => line_before()?,
        };

        let tip = match tail_line {
            None => None,
            Some(line) => {
                let record: Record =
                    serde_json::from_slice(&line).map_err(|e| LogError::Broken {
                        seq: head_seq + 1,
                        reason: Reason::Malformed(e.to_string()),
                    })?;
                if record.plugin != id {
                    return Err(LogError::Broken {
                        seq: record.seq,
                        reason: Reason::WrongPlugin {
                            found: record.plugin,
                        },
                    });
                }
                if record.compute_hash().as_deref() != Some(record.hash.as_str()) {
                    return Err(LogError::Broken {
                        seq: record.seq,
                        reason: Reason::HashMismatch,
                    });
                }
                Some(record)
            }
        };
        let tip_seq = tip.as_ref().map_or(0, |r| r.seq);
        match (&head, &tip) {
            (HeadState::Malformed(why), _) => {
                return Err(LogError::Broken {
                    seq: tip_seq + 1,
                    reason: Reason::HeadMalformed(why.clone()),
                });
            }
            // A log gets its head before its first record.
            (HeadState::Missing, tip) if tip.is_some() || torn_bytes > 0 => {
                return Err(LogError::Broken {
                    seq: tip_seq + 1,
                    reason: Reason::HeadMissing,
                });
            }
            (HeadState::Present(h), _) if h.seq > tip_seq => {
                return Err(LogError::Broken {
                    seq: tip_seq + 1,
                    reason: Reason::Truncated { head_seq: h.seq },
                });
            }
            (HeadState::Present(h), Some(t)) if h.seq == t.seq && h.hash != t.hash => {
                return Err(LogError::Broken {
                    seq: t.seq,
                    reason: Reason::HeadMismatch,
                });
            }
            _ => {}
        }

        // The tail is consistent with the head: whatever is torn after it is crash residue.
        if torn_bytes > 0 {
            cut(&current, kept_bytes as u64).map_err(io_err(&current))?;
        }

        let (last_seq, last_hash) = match &tip {
            Some(t) => (t.seq, t.hash.clone()),
            None => (0, genesis(id, &installed)),
        };
        let marker = open_marker_path(dir, id);
        let unclean = marker.exists() || torn_bytes > 0 || head_seq < last_seq;
        if tip.is_none() {
            // A log with no record: the head names the genesis of this install.
            write_head(
                dir,
                id,
                &Head {
                    seq: 0,
                    hash: last_hash.clone(),
                },
            )?;
        }
        write_atomic(&marker, std::process::id().to_string().as_bytes())?;

        let file = open_append(&current)?;
        let file_len = file.metadata().map_err(io_err(&current))?.len();
        if file_len == 0 {
            sync_dir(dir)?;
        }
        let opened_at = clock::now(options.uptime).at;
        let mut writer = Self {
            dir: dir.to_path_buf(),
            plugin,
            options,
            installed,
            current,
            file,
            file_len,
            next_segment,
            last_seq,
            last_hash: last_hash.clone(),
            durable: Head {
                seq: last_seq,
                hash: last_hash,
            },
            dirty: false,
            moved: false,
            head_due: false,
            pending: Vec::new(),
            last_flush: Instant::now(),
            opened_at,
            watch: Watch::new(tip.and_then(|tip| tip.at.parse().ok())),
            last_jump: 0,
            flag_due: false,
            recovery: None,
            closed: false,
        };
        if unclean && (last_seq > 0 || torn_bytes > 0) {
            let entry = Entry::new(Kind::Load, RECOVER_CALL)
                .args(
                    format!("torn_bytes={torn_bytes} head_seq={head_seq} last_seq={last_seq}"),
                    &[],
                )
                .result(UNCLEAN_EXIT);
            let record = writer.append(entry)?;
            writer.flush()?;
            writer.recovery = Some(Recovery {
                torn_bytes,
                head_seq,
                last_seq,
                record_seq: record.seq,
            });
        }
        Ok(writer)
    }

    pub fn plugin(&self) -> &Plugin {
        &self.plugin
    }

    /// Changes the version and module written from the next record on (after an update).
    pub fn set_version(&mut self, version: impl Into<String>, module: impl Into<String>) {
        self.plugin.version = version.into();
        self.plugin.module = module.into();
    }

    /// Seq of the last appended record, flushed or not.
    pub fn last_seq(&self) -> u64 {
        self.last_seq
    }

    /// What `ID.head` holds: the last flushed record.
    pub fn head(&self) -> &Head {
        &self.durable
    }

    /// Records appended but not yet on disk.
    pub fn pending(&self) -> usize {
        self.pending.len()
    }

    /// Set when `open` found an unclean exit.
    pub fn recovery(&self) -> Option<&Recovery> {
        self.recovery.as_ref()
    }

    /// Chains one record, and before it another one when the clock jumped. They reach the disk at
    /// the next flush.
    pub fn append(&mut self, entry: Entry) -> Result<Record, LogError> {
        let now = clock::now(self.options.uptime);
        if let Some(expected) = self.watch.check(now) {
            let jump = format!(
                "expected={} found={}",
                format_time(expected),
                format_time(now.at)
            );
            let jump = Entry::new(Kind::Load, CLOCK_CALL).args(jump, &[]);
            self.last_jump = self.chain(jump.result(UNTRUSTED_TIME), now.at).seq;
            self.flag_due = true;
        }
        let at = entry.at.unwrap_or(now.at);
        let record = self.chain(entry, at);
        self.tick()?;
        Ok(record)
    }

    fn chain(&mut self, entry: Entry, at: DateTime<Utc>) -> Record {
        let seq = self.last_seq + 1;
        let mut record = Record {
            seq,
            at: format_time(at),
            plugin: self.plugin.id.clone(),
            version: self.plugin.version.clone(),
            module: self.plugin.module.clone(),
            kind: entry.kind,
            call: entry.call,
            decision: entry.decision,
            args: entry.args,
            args_sha256: entry.args_sha256,
            result: entry.result,
            bytes_in: entry.bytes_in,
            bytes_out: entry.bytes_out,
            micros: entry.micros,
            fuel: entry.fuel,
            installed: (seq == 1).then(|| self.installed.clone()),
            prev: self.last_hash.clone(),
            hash: String::new(),
        };
        record.hash = record.compute_hash().expect("prev is a hash");
        self.pending.push(Pending {
            seq,
            hash: record.hash.clone(),
            line: record.to_line(),
        });
        self.last_seq = seq;
        self.last_hash = record.hash.clone();
        record
    }

    /// Flushes when records are waiting and `flush_interval` has passed. Call it from a timer so
    /// a quiet plugin's last records reach the disk.
    pub fn tick(&mut self) -> Result<bool, LogError> {
        if !self.pending.is_empty() && self.last_flush.elapsed() >= self.options.flush_interval {
            self.flush()?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Writes every waiting record, rotating as needed, fsyncs, and replaces `ID.head`.
    pub fn flush(&mut self) -> Result<(), LogError> {
        if self.pending.is_empty() && !self.head_due && !self.flag_due {
            return Ok(());
        }
        if self.moved {
            self.reopen()?;
        }
        // The next record must not stand after half of one.
        if self.dirty {
            cut(&self.current, self.file_len).map_err(io_err(&self.current))?;
            self.dirty = false;
        }
        // Without the flag, the log still goes on and holds the jump. The next flush tries again.
        if self.flag_due && write_atomic(&clock_path(&self.dir, &self.plugin.id), b"").is_ok() {
            self.flag_due = false;
        }
        let max = self.options.max_segment_bytes;
        while !self.pending.is_empty() {
            let mut chunk = Vec::new();
            let mut count = 0;
            for p in &self.pending {
                let size = self.file_len + chunk.len() as u64;
                if size > 0 && size + p.line.len() as u64 > max {
                    break;
                }
                chunk.extend_from_slice(p.line.as_bytes());
                count += 1;
            }
            if count > 0 {
                let written = self.file.write_all(&chunk);
                if let Err(error) = written.and_then(|()| self.file.sync_data()) {
                    // The records still wait.
                    self.dirty = cut(&self.current, self.file_len).is_err();
                    return Err(io_err(&self.current)(error));
                }
                self.file_len += chunk.len() as u64;
                let last = &self.pending[count - 1];
                self.durable = Head {
                    seq: last.seq,
                    hash: last.hash.clone(),
                };
                self.pending.drain(..count);
                self.head_due = true;
            }
            if !self.pending.is_empty() {
                self.rotate()?;
            }
        }
        write_head(&self.dir, &self.plugin.id, &self.durable)?;
        self.head_due = false;
        self.last_flush = Instant::now();
        Ok(())
    }

    /// `ID.jsonl` becomes `ID.N.jsonl` and a new, empty `ID.jsonl` continues the chain.
    fn rotate(&mut self) -> Result<(), LogError> {
        self.file.sync_all().map_err(io_err(&self.current))?;
        let target = segment_path(&self.dir, &self.plugin.id, self.next_segment);
        fs::rename(&self.current, &target).map_err(io_err(&target))?;
        self.next_segment += 1;
        self.moved = true;
        self.reopen()
    }

    fn reopen(&mut self) -> Result<(), LogError> {
        self.file = open_append(&self.current)?;
        self.file_len = 0;
        self.moved = false;
        sync_dir(&self.dir)
    }

    /// True when `anchor_every` records or `anchor_interval` with new records have passed
    /// since this plugin's last anchor.
    pub fn anchor_due(&self, anchors: &Anchors, now: DateTime<Utc>) -> bool {
        let (seq, at) = anchors
            .last_for(&self.plugin.id)
            .unwrap_or((0, self.opened_at));
        let new = self.last_seq.saturating_sub(seq);
        // The anchor record written after an anchor does not make the next one due by itself.
        // After a jump, the time since the last anchor says nothing.
        new > 1
            && (new >= self.options.anchor_every
                || now - at >= self.options.anchor_interval
                || self.last_jump > seq)
    }

    /// Anchors when [`Writer::anchor_due`].
    pub fn maybe_anchor(
        &mut self,
        anchors: &mut Anchors,
        now: DateTime<Utc>,
    ) -> Result<Option<Anchor>, LogError> {
        if self.anchor_due(anchors, now) {
            self.anchor(anchors, now)
        } else {
            Ok(None)
        }
    }

    /// Flushes, appends `{plugin, seq, hash}` of the last record to `anchors.jsonl`, then logs an
    /// `anchor` record. `None` when the log has no record yet.
    pub fn anchor(
        &mut self,
        anchors: &mut Anchors,
        now: DateTime<Utc>,
    ) -> Result<Option<Anchor>, LogError> {
        self.flush()?;
        if self.durable.seq == 0 {
            return Ok(None);
        }
        let anchor = anchors.append(&self.plugin.id, self.durable.seq, &self.durable.hash, now)?;
        self.append(
            Entry::new(Kind::Anchor, ANCHOR_CALL)
                .args(format!("n={} seq={}", anchor.n, anchor.seq), &[]),
        )?;
        Ok(Some(anchor))
    }

    /// Flushes and marks the exit clean.
    pub fn close(mut self) -> Result<(), LogError> {
        self.finish()
    }

    fn finish(&mut self) -> Result<(), LogError> {
        self.closed = true;
        self.flush()?;
        let marker = open_marker_path(&self.dir, &self.plugin.id);
        match fs::remove_file(&marker) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io_err(&marker)(e)),
        }
        sync_dir(&self.dir)
    }
}

/// How many lines of the current file to keep. The head is written after the lines up to it are on
/// the disk. The ones after it may not have been when the power went, so they end at the first one
/// that does not follow. `line_before` gives the last line of the segments before.
fn kept_lines(
    lines: &[&[u8]],
    id: &str,
    head_seq: u64,
    line_before: impl FnOnce() -> Result<Option<Vec<u8>>, LogError>,
) -> Result<usize, LogError> {
    let record = |line: &[u8]| {
        serde_json::from_slice::<Record>(line)
            .ok()
            .filter(|record| record.compute_hash().as_ref() == Some(&record.hash))
    };
    // The first one: a damaged tail can hold an older line again. Record 1 is the first.
    let mut numbered = lines.iter().zip(1..).filter(|_| head_seq > 0);
    let up_to_head = numbered.find_map(|(line, n)| {
        let record = record(line).filter(|record| record.seq == head_seq)?;
        Some((n, record))
    });
    let (mut kept, mut last) = match up_to_head {
        Some((kept, record)) => (kept, Some(record)),
        None => (0, line_before()?.and_then(|line| record(&line))),
    };
    // The head's own line is damaged. That is no power cut, and `open` reports it.
    if last.as_ref().map_or(0, |last| last.seq) < head_seq {
        return Ok(lines.len());
    }
    while let Some(next) = lines.get(kept).and_then(|line| record(line)) {
        let follows = match &last {
            Some(last) => next.seq == last.seq + 1 && next.prev == last.hash,
            None => next.seq == 1 && next.installed.is_some(),
        };
        if !follows || next.plugin != id {
            break;
        }
        last = Some(next);
        kept += 1;
    }
    Ok(kept)
}

/// Shorten a file. Windows allows it only on a handle that was not opened to append.
fn cut(path: &Path, len: u64) -> io::Result<()> {
    let file = OpenOptions::new().write(true).open(path)?;
    file.set_len(len)?;
    file.sync_all()
}

impl Drop for Writer {
    fn drop(&mut self) {
        if !self.closed {
            let _ = self.finish();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Note, current_path, head_path, verify};

    fn open(dir: &Path) -> Writer {
        try_open(dir, Options::default().max_segment_bytes).unwrap()
    }

    fn try_open(dir: &Path, max_segment_bytes: u64) -> Result<Writer, LogError> {
        let plugin = Plugin {
            id: "hello".into(),
            version: "1.0.0".into(),
            module: "0".repeat(64),
        };
        let options = Options {
            flush_interval: Duration::MAX,
            max_segment_bytes,
            ..Options::default()
        };
        Writer::open(dir, plugin, Utc::now(), options)
    }

    fn write(writer: &mut Writer, count: usize) {
        for _ in 0..count {
            writer
                .append(Entry::new(Kind::Call, "timer.clear"))
                .unwrap();
        }
    }

    #[test]
    fn a_failed_write_leaves_nothing_behind_and_loses_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut writer = open(dir);
        write(&mut writer, 2);
        writer.flush().unwrap();
        // This handle cannot write, and there is no file to clean up at that path.
        let current = std::mem::replace(&mut writer.current, dir.join("missing"));
        let file = std::mem::replace(&mut writer.file, File::open(&current).unwrap());
        write(&mut writer, 2);
        assert!(writer.flush().is_err());
        // What a disk that ran full in the middle of a record leaves.
        let mut half = open_append(&current).unwrap();
        half.write_all(b"{\"seq\":3,").unwrap();
        writer.file = file;
        assert!(writer.flush().is_err(), "it wrote after half a record");
        writer.current = current;
        writer.close().unwrap();
        let report = verify(dir, "hello").unwrap();
        assert!(report.is_intact(), "{}", report.summary());
        assert_eq!((report.records, report.notes.len()), (4, 0));
    }

    #[test]
    fn an_older_line_in_a_damaged_tail_is_cut_off() {
        for records in [0, 2] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let mut writer = open(dir);
            write(&mut writer, records);
            writer.close().unwrap();
            let current = current_path(dir, "hello");
            let mut log = fs::read_to_string(&current).unwrap();
            let mut stale: Record = match log.lines().last() {
                Some(line) => serde_json::from_str(line).unwrap(),
                // Not one that any writer makes, but its hash is right.
                None => {
                    let other = tempfile::tempdir().unwrap();
                    let mut writer = open(other.path());
                    write(&mut writer, 1);
                    writer.close().unwrap();
                    let line = fs::read(current_path(other.path(), "hello")).unwrap();
                    serde_json::from_slice(&line).unwrap()
                }
            };
            if records == 0 {
                stale.seq = 0;
                stale.hash = stale.compute_hash().unwrap();
            }
            log.push_str(&stale.to_line());
            fs::write(&current, log).unwrap();
            assert!(verify(dir, "hello").unwrap().is_intact());
            let mut writer = open(dir);
            write(&mut writer, 1);
            writer.close().unwrap();
            let report = verify(dir, "hello").unwrap();
            assert!(report.is_intact(), "{}", report.summary());
        }
    }

    #[test]
    fn a_head_that_was_not_written_is_written_by_the_next_flush() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut writer = open(dir);
        write(&mut writer, 1);
        // The next head cannot replace a directory.
        let head = head_path(dir, "hello");
        fs::remove_file(&head).unwrap();
        fs::create_dir_all(head.join("x")).unwrap();
        assert!(writer.flush().is_err());
        assert_eq!(writer.pending(), 0);
        fs::remove_dir_all(&head).unwrap();
        writer.flush().unwrap();
        assert!(head.is_file());
        writer.close().unwrap();
        assert_eq!(verify(dir, "hello").unwrap().notes, []);
    }

    #[test]
    fn records_that_a_power_cut_damaged_after_the_head_are_cut_off() {
        for last_too in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let mut writer = open(dir);
            write(&mut writer, 5);
            writer.flush().unwrap();
            let head = fs::read(head_path(dir, "hello")).unwrap();
            write(&mut writer, 5);
            drop(writer);
            fs::write(head_path(dir, "hello"), head).unwrap();
            let path = current_path(dir, "hello");
            let mut bytes = fs::read(&path).unwrap();
            let start = split_lines(&bytes).0[..7]
                .iter()
                .map(|line| line.len() + 1)
                .sum::<usize>();
            let end = if last_too {
                bytes.len() - 1
            } else {
                start + 100
            };
            bytes[start + 10..end].fill(0);
            fs::write(&path, bytes).unwrap();

            let mut writer = open(dir);
            let recovery = writer.recovery().unwrap();
            assert_eq!((recovery.head_seq, recovery.last_seq), (5, 7));
            write(&mut writer, 1);
            writer.close().unwrap();
            let report = verify(dir, "hello").unwrap();
            assert!(report.is_intact(), "{}", report.summary());
            assert_eq!(report.notes, [Note::UncleanExit { seq: 8 }]);
        }
    }

    /// Damage at any place after the head is a power cut, in one file or right after a rotation.
    #[test]
    fn a_power_cut_anywhere_after_the_head_never_locks_the_log() {
        for (max_segment_bytes, before) in
            [(1 << 20, 3), (1500, 0), (1500, 3), (1500, 4), (1500, 5)]
        {
            let tmp = tempfile::tempdir().unwrap();
            let mut writer = try_open(&tmp.path().join("log"), max_segment_bytes).unwrap();
            write(&mut writer, before);
            writer.flush().unwrap();
            let dir = tmp.path().join("log");
            let head = fs::read(head_path(&dir, "hello")).unwrap();
            // Whole segments are on the disk before the next one starts.
            let path = current_path(&dir, "hello");
            let (from, after) = if before == 4 || max_segment_bytes > 1500 {
                (fs::read(&path).unwrap().len(), 2)
            } else {
                (0, 6)
            };
            write(&mut writer, after);
            writer.flush().unwrap();
            drop(writer);
            fs::write(head_path(&dir, "hello"), head).unwrap();
            let bytes = fs::read(&path).unwrap();
            for at in (from.min(bytes.len())..bytes.len()).step_by(37) {
                let copy = tmp.path().join(format!("{at}"));
                fs::create_dir(&copy).unwrap();
                for file in fs::read_dir(&dir).unwrap() {
                    let file = file.unwrap();
                    fs::copy(file.path(), copy.join(file.file_name())).unwrap();
                }
                let mut damaged = bytes.clone();
                damaged[at] ^= 1;
                fs::write(current_path(&copy, "hello"), damaged).unwrap();
                let report = verify(&copy, "hello").unwrap();
                assert!(report.is_intact(), "{at}: {}", report.summary());
                let mut writer = try_open(&copy, max_segment_bytes).unwrap();
                assert!(writer.recovery().is_some());
                write(&mut writer, 3);
                writer.close().unwrap();
                let report = verify(&copy, "hello").unwrap();
                assert!(report.is_intact(), "{at}: {}", report.summary());
            }
        }
    }

    #[test]
    fn a_log_without_its_head_is_never_cut_off() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut writer = open(dir);
        write(&mut writer, 5);
        writer.close().unwrap();
        fs::remove_file(head_path(dir, "hello")).unwrap();
        let path = current_path(dir, "hello");
        let whole = fs::read(&path).unwrap();
        for damaged_until in [0, 10, whole.len() - 1, whole.len()] {
            let mut bytes = whole.clone();
            bytes[..damaged_until].fill(0);
            fs::write(&path, &bytes).unwrap();
            let opened = try_open(dir, 1 << 20);
            assert!(
                matches!(opened, Err(LogError::Broken { .. })),
                "{damaged_until}"
            );
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
    }

    #[test]
    fn a_rotation_that_stopped_halfway_goes_on_with_the_next_flush() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut writer = open(dir);
        write(&mut writer, 3);
        writer.flush().unwrap();
        // What `rotate` leaves when the new file cannot be opened.
        fs::rename(
            &writer.current,
            segment_path(dir, "hello", writer.next_segment),
        )
        .unwrap();
        writer.next_segment += 1;
        writer.moved = true;
        write(&mut writer, 3);
        writer.close().unwrap();
        let report = verify(dir, "hello").unwrap();
        assert!(report.is_intact(), "{}", report.summary());
        assert_eq!((report.records, report.segments.len()), (6, 2));
    }

    #[test]
    fn a_damaged_record_up_to_the_head_is_never_cut_off() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut writer = open(dir);
        write(&mut writer, 5);
        writer.close().unwrap();
        let path = current_path(dir, "hello");
        let mut bytes = fs::read(&path).unwrap();
        let len = bytes.len();
        bytes[len - 50..len - 1].fill(0);
        fs::write(&path, &bytes).unwrap();
        let plugin = Plugin {
            id: "hello".into(),
            version: "1.0.0".into(),
            module: "0".repeat(64),
        };
        let opened = Writer::open(dir, plugin, Utc::now(), Options::default());
        assert!(matches!(opened, Err(LogError::Broken { .. })));
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
}
