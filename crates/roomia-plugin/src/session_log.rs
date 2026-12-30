//! What the broker writes to a plugin's activity log during one session (design section 7).

use std::{
    fmt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::Result;
use chrono::Utc;
use roomia_core::platform::os::fs::FileLock as _;
use roomia_plugin_host::frames::BrokerWait;
use roomia_plugin_log::{Anchors, Decision, Entry, Kind, LogError, Options, Plugin, Writer};
use sha2::{Digest, Sha256};

/// Refusal records kept per session before further ones are dropped.
pub(crate) const MAX_REFUSALS: usize = 256;
/// Calls and exports with a record of their own: this many at once...
const CALL_BURST: u32 = 600;
/// ...and one more after each interval. More would let a plugin fill the disk.
const CALL_INTERVAL: Duration = Duration::from_millis(500);
/// Once over that rate, every call of this long goes into one record.
const MERGE_WINDOW: Duration = Duration::from_secs(60);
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
    /// The anchors as this session last saw them. None once they could not be read or written.
    anchors: Option<Anchors>,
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
        self.since += CALL_INTERVAL * earned.min(CALL_BURST);
        self.left = self.left.saturating_add(earned).min(CALL_BURST);
        if self.left == 0 {
            return false;
        }
        self.left -= 1;
        true
    }
}

/// Several calls in one record, with a digest that pins what each one was.
struct Merged {
    since: Instant,
    calls: u64,
    failed: u64,
    digest: Sha256,
    bytes_in: u64,
    bytes_out: u64,
    micros: u64,
    fuel: u64,
}

impl Merged {
    fn new(since: Instant) -> Self {
        Self {
            since,
            calls: 0,
            failed: 0,
            digest: Sha256::new(),
            bytes_in: 0,
            bytes_out: 0,
            micros: 0,
            fuel: 0,
        }
    }

    fn add(&mut self, entry: &Entry) {
        self.calls += 1;
        self.failed += u64::from(entry.result != "ok");
        for part in [&entry.call, &entry.args_sha256, &entry.result] {
            self.digest.update(part);
            self.digest.update([0]);
        }
        self.bytes_in += entry.bytes_in;
        self.bytes_out += entry.bytes_out;
        self.micros += entry.micros;
        // The runtime reports the fuel, so it can be any number.
        self.fuel = self.fuel.saturating_add(entry.fuel);
    }

    fn entry(self) -> Entry {
        let mut entry = Entry::new(Kind::Call, MERGED_CALLS)
            .decision(Decision::Allowed)
            .bytes(self.bytes_in, self.bytes_out)
            .micros(self.micros)
            .fuel(self.fuel);
        entry.args = format!("calls={} failed={}", self.calls, self.failed);
        entry.args_sha256 = format!("{:x}", self.digest.finalize());
        entry
    }
}

impl SessionLog {
    pub(crate) fn open(dir: &Path, plugin: Plugin) -> Result<Self> {
        let writer = Writer::open(dir, plugin, Utc::now(), Options::default())?;
        let mut log = Self {
            writer,
            dir: dir.to_owned(),
            anchors: None,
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

    /// Record a call or an export, on its own or, over the rate, together with others.
    pub(crate) fn call(&mut self, entry: Entry) -> Result<()> {
        self.call_at(entry, Instant::now())
    }

    fn call_at(&mut self, entry: Entry, now: Instant) -> Result<()> {
        let _wait = BrokerWait::start();
        self.end_merge(now)?;
        if self.merged.is_none() && self.budget.take(now) {
            self.writer.append(entry)?;
        } else {
            self.merged
                .get_or_insert_with(|| Merged::new(now))
                .add(&entry);
        }
        Ok(())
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
        let due = self
            .anchors
            .as_ref()
            .is_some_and(|anchors| self.writer.anchor_due(anchors, Utc::now()));
        if due {
            self.anchor();
        }
        Ok(())
    }

    fn anchor(&mut self) {
        self.anchors = self.with_anchors(|writer, anchors| {
            writer.anchor(anchors, Utc::now())?;
            Ok(())
        });
    }

    /// Every plugin's broker adds to the same anchor chain, so read it and write under a lock.
    /// The plugin goes on without anchors when that fails, and `log verify` reports them.
    fn with_anchors(
        &mut self,
        change: impl FnOnce(&mut Writer, &mut Anchors) -> Result<(), LogError>,
    ) -> Option<Anchors> {
        let result = (|| {
            let lock = crate::open_lock_file(self.dir.join("anchors.lock"))?;
            lock.lock_file()?;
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
        if self.anchors.is_some() {
            self.anchor();
        }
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
    fn calls_over_the_rate_share_one_record_per_minute() {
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
        // Still in the window, although the rate allows single records again.
        let later = start + MERGE_WINDOW / 2;
        log.call_at(entry(0).result("invalid key"), later).unwrap();
        log.call_at(entry(0), start + MERGE_WINDOW).unwrap();
        log.close().unwrap();
        assert_eq!(
            calls(dir.path(), "storage.set").len(),
            CALL_BURST as usize + 1
        );
        let merged = calls(dir.path(), MERGED_CALLS);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].args, "calls=51 failed=1");
        assert_eq!(merged[0].bytes_in, 51);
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
        assert!(taken <= CALL_BURST as usize + day as usize * 2, "{taken}");
    }

    #[test]
    fn logs_share_one_anchor_chain_and_go_on_without_a_broken_one() {
        let dir = tempfile::tempdir().unwrap();
        let mut hello = open(dir.path(), "hello");
        let mut other = open(dir.path(), "other");
        for log in [&mut hello, &mut other] {
            log.append(Entry::new(Kind::Load, "runtime.load")).unwrap();
            log.anchor();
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
