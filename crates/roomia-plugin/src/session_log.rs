//! What the broker writes to a plugin's activity log during one session (design section 7).

use std::{
    collections::BTreeMap,
    fmt,
    fs::TryLockError,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Result, ensure};
use chrono::Utc;
use roomia_core::platform::os::fs::FileLock as _;
use roomia_plugin_host::frames::BrokerWait;
use roomia_plugin_log::{Anchors, Entry, Kind, LogError, Options, Plugin, Writer};

/// Refusal records kept per session before further ones are dropped.
pub(crate) const MAX_REFUSALS: usize = 256;
/// Calls and exports with a record of their own: this many at once...
const CALL_BURST: u32 = 600;
/// ...and one more after each interval. More would let a plugin fill the disk.
const CALL_INTERVAL: Duration = Duration::from_secs(10);
/// Once over that rate, every call of this long goes into one record. It is as long as records
/// may wait for the disk, so a crash loses no more than that.
const MERGE_WINDOW: Duration = Duration::from_secs(1);
/// Time to wait for another plugin's broker to write its anchor.
const ANCHOR_WAIT: Duration = Duration::from_secs(1);
/// Time before the next try after anchors could not be read or written.
const ANCHOR_RETRY: Duration = Duration::from_secs(10 * 60);
/// `call` of the record that stands for several calls.
const MERGED_CALLS: &str = "log.merged";
/// Characters of a plugin's or the runtime's own words kept in a record.
const MAX_REASON_CHARS: usize = 300;

/// `text` as one bounded line without control characters. The runtime chose part of it.
pub(crate) fn one_line(text: impl fmt::Display) -> String {
    text.to_string()
        .chars()
        .take(MAX_REASON_CHARS)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

pub(crate) struct SessionLog {
    writer: Writer,
    dir: PathBuf,
    /// The anchors as this session last saw them. None while they cannot be read or written.
    anchors: Option<Anchors>,
    anchors_tried: Instant,
    refusals: usize,
    budget: Budget,
    merged: Option<Merged>,
}

/// Records left for single calls.
struct Budget {
    left: u32,
    since: Instant,
}

impl Budget {
    fn take(&mut self, now: Instant) -> bool {
        let earned = now.duration_since(self.since).as_millis() / CALL_INTERVAL.as_millis();
        let earned = u32::try_from(earned).unwrap_or(u32::MAX);
        self.since += CALL_INTERVAL.saturating_mul(earned);
        self.left = self.left.saturating_add(earned).min(CALL_BURST);
        if self.left == 0 {
            return false;
        }
        self.left -= 1;
        true
    }
}

/// Several calls in one record.
struct Merged {
    since: Instant,
    /// How often each function was called, and how often that failed.
    calls: BTreeMap<String, (u64, u64)>,
    bytes_in: u64,
    bytes_out: u64,
    micros: u64,
    fuel: u64,
}

impl Merged {
    fn new(since: Instant) -> Self {
        Self {
            since,
            calls: BTreeMap::new(),
            bytes_in: 0,
            bytes_out: 0,
            micros: 0,
            fuel: 0,
        }
    }

    fn add(&mut self, entry: Entry) {
        let (calls, failed) = self.calls.entry(entry.call).or_default();
        *calls += 1;
        *failed += u64::from(entry.result != "ok");
        // The runtime reports some of these, so they can be any number.
        self.bytes_in = self.bytes_in.saturating_add(entry.bytes_in);
        self.bytes_out = self.bytes_out.saturating_add(entry.bytes_out);
        self.micros = self.micros.saturating_add(entry.micros);
        self.fuel = self.fuel.saturating_add(entry.fuel);
    }

    fn entry(self) -> Entry {
        let mut calls = Vec::new();
        let mut failures = Vec::new();
        for (call, (count, failed)) in &self.calls {
            calls.push(format!("{call}={count}"));
            if *failed > 0 {
                failures.push(format!("{call}={failed}"));
            }
        }
        let calls = calls.join(" ");
        Entry::new(Kind::Call, MERGED_CALLS)
            .args(calls.as_str(), calls.as_bytes())
            .result(if failures.is_empty() {
                "ok".into()
            } else {
                format!("failed: {}", failures.join(" "))
            })
            .bytes(self.bytes_in, self.bytes_out)
            .micros(self.micros)
            .fuel(self.fuel)
    }
}

impl SessionLog {
    pub(crate) fn open(dir: &Path, plugin: Plugin) -> Result<Self> {
        let writer = Writer::open(
            dir,
            plugin,
            Utc::now(),
            Options {
                uptime: roomia_core::platform::os::crash::uptime,
                ..Options::default()
            },
        )?;
        let mut log = Self {
            writer,
            dir: dir.to_owned(),
            anchors: None,
            anchors_tried: Instant::now(),
            refusals: 0,
            budget: Budget {
                left: CALL_BURST,
                since: Instant::now(),
            },
            merged: None,
        };
        log.anchors = log.with_anchors(|_, _| Ok(()));
        Ok(log)
    }

    /// Write one record and have it on disk before going on.
    pub(crate) fn append(&mut self, entry: Entry) -> Result<()> {
        // The plugin does not pay for the time the disk takes.
        let _wait = BrokerWait::start();
        self.writer.append(entry)?;
        self.writer.flush()?;
        Ok(())
    }

    /// Have every record on disk before a wait that can take long.
    pub(crate) fn flush(&mut self) -> Result<()> {
        let _wait = BrokerWait::start();
        self.writer.flush()?;
        Ok(())
    }

    /// Record a call or an export, on its own or, over the rate, together with others.
    pub(crate) fn call(&mut self, entry: Entry) -> Result<()> {
        self.call_at(entry, Instant::now())
    }

    fn call_at(&mut self, entry: Entry, now: Instant) -> Result<()> {
        let _wait = BrokerWait::start();
        // The call already had its effect, so it is recorded also when the one before failed.
        let ended = self.end_merge(now);
        if self.merged.is_none() && self.budget.take(now) {
            self.writer.append(entry)?;
        } else {
            self.merged
                .get_or_insert_with(|| Merged::new(now))
                .add(entry);
        }
        ended
    }

    fn end_merge(&mut self, now: Instant) -> Result<()> {
        if let Some(merged) = self
            .merged
            .take_if(|merged| now.duration_since(merged.since) >= MERGE_WINDOW)
        {
            self.writer.append(merged.entry())?;
        }
        Ok(())
    }

    /// Log a refusal under the per-session cap that every refusal shares. Once the cap is
    /// reached, one final record replaces it and every later refusal is dropped.
    pub(crate) fn refuse(&mut self, entry: Entry) -> Result<()> {
        if self.refusals > MAX_REFUSALS {
            return Ok(());
        }
        let last = self.refusals == MAX_REFUSALS;
        self.refusals += 1;
        self.append(if last {
            entry.result("further refusals dropped")
        } else {
            entry
        })
    }

    /// Call it while nothing happens too: it writes what waits and anchors when it is time.
    pub(crate) fn tick(&mut self) -> Result<()> {
        self.end_merge(Instant::now())?;
        self.writer.tick()?;
        let due = match &self.anchors {
            Some(anchors) => self.writer.anchor_due(anchors, Utc::now()),
            None => self.anchors_tried.elapsed() >= ANCHOR_RETRY,
        };
        if due {
            self.anchor()?;
        }
        Ok(())
    }

    fn anchor(&mut self) -> Result<()> {
        // Only a problem with the anchors may be passed over, not one with the log.
        self.writer.flush()?;
        self.anchors = self.with_anchors(|writer, anchors| {
            writer.anchor(anchors, Utc::now())?;
            Ok(())
        });
        self.writer.flush()?;
        Ok(())
    }

    /// Every plugin's broker adds to the same anchor chain, so read it and write under a lock.
    /// The plugin goes on without anchors when that fails, and `log verify` reports them.
    fn with_anchors(
        &mut self,
        change: impl FnOnce(&mut Writer, &mut Anchors) -> Result<(), LogError>,
    ) -> Option<Anchors> {
        self.anchors_tried = Instant::now();
        let result = (|| {
            let lock = crate::open_lock_file(self.dir.join("anchors.lock"))?;
            while let Err(error) = lock.try_lock_file() {
                ensure!(
                    matches!(error, TryLockError::WouldBlock)
                        && self.anchors_tried.elapsed() < ANCHOR_WAIT,
                    "locking the anchors: {error}"
                );
                thread::sleep(Duration::from_millis(10));
            }
            let mut anchors = Anchors::open(&self.dir)?;
            change(&mut self.writer, &mut anchors)?;
            anyhow::Ok(anchors)
        })();
        result
            .inspect_err(|error| eprintln!("could not anchor the plugin activity log: {error:#}"))
            .ok()
    }

    /// Write what waits, anchor the end of the log and mark the exit clean.
    pub(crate) fn close(mut self) -> Result<()> {
        if let Some(merged) = self.merged.take() {
            self.writer.append(merged.entry())?;
        }
        self.anchor()?;
        self.writer.close()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use roomia_plugin_log::{Filter, Record, anchors_path, show, verify_all};

    fn open(dir: &Path, id: &str) -> SessionLog {
        let plugin = Plugin {
            id: id.into(),
            version: "1.0.0".into(),
            module: "0".repeat(64),
        };
        SessionLog::open(dir, plugin).unwrap()
    }

    fn calls(dir: &Path, name: &str) -> Vec<Record> {
        let filter = Filter {
            call: Some(name.into()),
            ..Filter::default()
        };
        show(dir, "hello", &filter).unwrap().records
    }

    #[test]
    fn calls_over_the_rate_share_one_record_per_second() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = open(dir.path(), "hello");
        let entry = |n: u64| {
            Entry::new(Kind::Call, "storage.set")
                .args("", &n.to_le_bytes())
                .bytes(1, 0)
        };
        let start = Instant::now();
        for n in 0..u64::from(CALL_BURST) + 50 {
            log.call_at(entry(n), start).unwrap();
        }
        let later = start + MERGE_WINDOW / 2;
        log.call_at(entry(0).result("invalid key"), later).unwrap();
        let export = Entry::new(Kind::Export, "guest.on-event").fuel(u64::MAX);
        log.call_at(export, later).unwrap();
        log.call_at(entry(0), start + CALL_INTERVAL).unwrap();
        log.close().unwrap();
        assert_eq!(
            calls(dir.path(), "storage.set").len(),
            CALL_BURST as usize + 1
        );
        let merged = calls(dir.path(), MERGED_CALLS);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].args, "guest.on-event=1 storage.set=51");
        assert_eq!(merged[0].result, "failed: storage.set=1");
        assert_eq!(merged[0].bytes_in, 51);
    }

    #[cfg(unix)]
    #[test]
    fn a_call_is_recorded_also_when_the_one_before_could_not_be() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = open(dir.path(), "hello");
        let start = Instant::now();
        for _ in 0..=CALL_BURST {
            log.call_at(Entry::new(Kind::Call, "timer.set"), start)
                .unwrap();
        }
        log.writer.flush().unwrap();
        // The next head cannot replace a directory. The writer writes by itself after a second.
        let head = roomia_plugin_log::head_path(dir.path(), "hello");
        std::fs::remove_file(&head).unwrap();
        std::fs::create_dir_all(head.join("x")).unwrap();
        thread::sleep(MERGE_WINDOW + Duration::from_millis(100));
        let last = Entry::new(Kind::Call, "timer.clear");
        assert!(log.call_at(last, start + CALL_INTERVAL).is_err());
        std::fs::remove_dir_all(&head).unwrap();
        log.close().unwrap();
        assert_eq!(calls(dir.path(), MERGED_CALLS)[0].args, "timer.set=1");
        assert_eq!(calls(dir.path(), "timer.clear").len(), 1);
    }

    #[test]
    fn a_plugin_that_never_stops_calling_writes_a_bounded_log() {
        let mut budget = Budget {
            left: CALL_BURST,
            since: Instant::now(),
        };
        let start = budget.since;
        let day = 24 * 60 * 60;
        let taken = (0..day * 8)
            .filter(|n| budget.take(start + Duration::from_millis(125 * n)))
            .count();
        assert!(taken <= CALL_BURST as usize + day as usize / 10, "{taken}");
    }

    #[test]
    fn logs_share_one_anchor_chain_and_go_on_without_a_broken_one() {
        let dir = tempfile::tempdir().unwrap();
        let mut hello = open(dir.path(), "hello");
        let mut other = open(dir.path(), "other");
        for log in [&mut hello, &mut other] {
            log.append(Entry::new(Kind::Load, "runtime.load")).unwrap();
            log.anchor().unwrap();
        }
        hello.close().unwrap();
        other.close().unwrap();
        for (id, report) in verify_all(dir.path()).unwrap() {
            let report = report.unwrap();
            assert!(report.is_intact(), "{id}: {}", report.summary());
            assert_eq!(report.anchors, 2);
        }

        std::fs::write(anchors_path(dir.path()), "garbage\n").unwrap();
        let mut hello = open(dir.path(), "hello");
        hello
            .append(Entry::new(Kind::Load, "runtime.load"))
            .unwrap();
        hello.close().unwrap();
        assert_eq!(calls(dir.path(), "runtime.load").len(), 2);
        let (_, report) = verify_all(dir.path()).unwrap().remove(0);
        assert_eq!(report.unwrap().exit_code(), 1);
    }
}
