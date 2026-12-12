//! Owner decision Q3: one `export` record per surface per second, with the frame count and a
//! SHA-256 over the concatenated frame digests. Every other call stays one record.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};

use crate::record::{Decision, Entry, Kind, hex};

/// `call` of a merged frame record.
pub const RENDER_CALL: &str = "surface.render";

/// One `render` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// SHA-256 of the frame's output (see [`frame_digest`]).
    pub digest: [u8; 32],
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub micros: u64,
    pub fuel: u64,
    /// The error variant when the call failed.
    pub error: Option<String>,
}

/// SHA-256 of a frame's bytes.
pub fn frame_digest(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

struct Bucket {
    second: i64,
    first_at: DateTime<Utc>,
    frames: u64,
    failed: u64,
    first_error: Option<String>,
    hasher: Sha256,
    bytes_in: u64,
    bytes_out: u64,
    micros: u64,
    fuel: u64,
}

impl Bucket {
    fn new(at: DateTime<Utc>) -> Self {
        Self {
            second: at.timestamp(),
            first_at: at,
            frames: 0,
            failed: 0,
            first_error: None,
            hasher: Sha256::new(),
            bytes_in: 0,
            bytes_out: 0,
            micros: 0,
            fuel: 0,
        }
    }

    fn add(&mut self, frame: Frame) {
        self.frames += 1;
        self.hasher.update(frame.digest);
        self.bytes_in += frame.bytes_in;
        self.bytes_out += frame.bytes_out;
        self.micros += frame.micros;
        self.fuel += frame.fuel;
        if let Some(error) = frame.error {
            self.failed += 1;
            self.first_error.get_or_insert(error);
        }
    }

    fn into_entry(self, surface: &str) -> Entry {
        let mut args = format!("surface={surface} frames={}", self.frames);
        if self.failed > 0 {
            args.push_str(&format!(" failed={}", self.failed));
        }
        let mut entry = Entry::new(Kind::Export, RENDER_CALL)
            .decision(Decision::Allowed)
            .result(self.first_error.unwrap_or_else(|| "ok".to_string()))
            .bytes(self.bytes_in, self.bytes_out)
            .micros(self.micros)
            .fuel(self.fuel)
            .at(self.first_at);
        entry.args = args;
        entry.args_sha256 = hex(&self.hasher.finalize());
        entry
    }
}

/// Collects frames per surface and hands back one [`Entry`] per surface per wall-clock second.
#[derive(Default)]
pub struct FrameMerger {
    open: BTreeMap<String, Bucket>,
}

impl FrameMerger {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a frame. When it starts a new second for its surface, the finished second comes
    /// back as an entry to append. A frame stamped earlier than the open second joins it.
    pub fn push(&mut self, surface: &str, at: DateTime<Utc>, frame: Frame) -> Option<Entry> {
        let mut done = None;
        match self.open.get_mut(surface) {
            Some(bucket) if at.timestamp() <= bucket.second => bucket.add(frame),
            Some(bucket) => {
                let old = std::mem::replace(bucket, Bucket::new(at));
                bucket.add(frame);
                done = Some(old.into_entry(surface));
            }
            None => {
                let mut bucket = Bucket::new(at);
                bucket.add(frame);
                self.open.insert(surface.to_string(), bucket);
            }
        }
        done
    }

    /// Closes every surface whose second ended before `now`'s second, so a surface that
    /// stopped rendering still gets its record. Call it from the writer's tick.
    pub fn due(&mut self, now: DateTime<Utc>) -> Vec<Entry> {
        let second = now.timestamp();
        let ended: Vec<String> = self
            .open
            .iter()
            .filter(|(_, b)| b.second < second)
            .map(|(s, _)| s.clone())
            .collect();
        ended
            .into_iter()
            .filter_map(|s| self.open.remove(&s).map(|b| b.into_entry(&s)))
            .collect()
    }

    /// Closes every open second (surface hidden, plugin unloaded, shutdown).
    pub fn finish(&mut self) -> Vec<Entry> {
        std::mem::take(&mut self.open)
            .into_iter()
            .map(|(s, b)| b.into_entry(&s))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn frame(n: u8) -> Frame {
        Frame {
            digest: frame_digest(&[n]),
            bytes_in: 0,
            bytes_out: 10,
            micros: 5,
            fuel: 7,
            error: None,
        }
    }

    #[test]
    fn sixty_frames_in_a_second_make_one_record() {
        let t0 = Utc.with_ymd_and_hms(2026, 12, 12, 10, 0, 0).unwrap();
        let mut merger = FrameMerger::new();
        let mut expected = Sha256::new();
        for i in 0..60u8 {
            let at = t0 + chrono::Duration::milliseconds(i as i64 * 16);
            assert!(merger.push("main", at, frame(i)).is_none());
            expected.update(frame_digest(&[i]));
        }
        let entry = merger
            .push("main", t0 + chrono::Duration::seconds(1), frame(99))
            .expect("second closed");
        assert_eq!(entry.kind, Kind::Export);
        assert_eq!(entry.call, RENDER_CALL);
        assert_eq!(entry.args, "surface=main frames=60");
        assert_eq!(entry.args_sha256, hex(&expected.finalize()));
        assert_eq!(entry.bytes_out, 600);
        assert_eq!(entry.fuel, 420);
        assert_eq!(entry.at, Some(t0));
        assert!(merger.due(t0 + chrono::Duration::seconds(1)).is_empty());
        let rest = merger.due(t0 + chrono::Duration::seconds(2));
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].args, "surface=main frames=1");
    }

    #[test]
    fn surfaces_are_merged_apart_and_errors_counted() {
        let t0 = Utc.with_ymd_and_hms(2026, 12, 12, 10, 0, 0).unwrap();
        let mut merger = FrameMerger::new();
        merger.push("a", t0, frame(1));
        merger.push("b", t0, frame(2));
        let mut bad = frame(3);
        bad.error = Some("trap".into());
        merger.push("b", t0, bad);
        let entries = merger.finish();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].args, "surface=a frames=1");
        assert_eq!(entries[1].args, "surface=b frames=2 failed=1");
        assert_eq!(entries[1].result, "trap");
        assert!(merger.finish().is_empty());
    }
}
