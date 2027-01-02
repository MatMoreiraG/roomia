//! `anchors.jsonl`: a hash chain over every plugin's `{plugin, seq, hash}` checkpoints.
//!
//! A line is `{"n","at","plugin","seq","record","prev","hash"}`: `n` counts anchors from 1,
//! `seq` and `record` are the anchored plugin record's seq and hash, and
//! `hash = SHA-256(prev_bytes || canonical(line without hash))`. The first `prev` is
//! `SHA-256("roomia-plugin-log:anchors")`.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::files::{LogError, anchors_path, io_err, read_file, split_lines, sync_dir};
use crate::record::{chain_hash, format_time, sha256_hex};
use crate::verify::Reason;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Anchor {
    pub n: u64,
    pub at: String,
    pub plugin: String,
    pub seq: u64,
    pub record: String,
    pub prev: String,
    pub hash: String,
}

#[derive(Serialize)]
struct AnchorBody<'a> {
    n: u64,
    at: &'a str,
    plugin: &'a str,
    seq: u64,
    record: &'a str,
    prev: &'a str,
}

impl Anchor {
    pub fn compute_hash(&self) -> Option<String> {
        let body = AnchorBody {
            n: self.n,
            at: &self.at,
            plugin: &self.plugin,
            seq: self.seq,
            record: &self.record,
            prev: &self.prev,
        };
        chain_hash(
            &self.prev,
            &serde_json::to_vec(&body).expect("anchor serializes"),
        )
    }
}

pub fn anchors_genesis() -> String {
    sha256_hex(b"roomia-plugin-log:anchors")
}

/// The anchor file as read: parsed lines in order (a line that does not parse is `Err`), and
/// the length of a torn last line.
pub(crate) struct AnchorFile {
    pub lines: Vec<Result<Anchor, String>>,
    pub torn: usize,
}

pub(crate) fn read_anchor_file(dir: &Path) -> Result<Option<AnchorFile>, LogError> {
    let path = anchors_path(dir);
    let bytes = match read_file(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_err(&path)(e)),
    };
    let (lines, torn) = split_lines(&bytes);
    Ok(Some(AnchorFile {
        lines: lines
            .into_iter()
            .map(|line| serde_json::from_slice::<Anchor>(line).map_err(|e| e.to_string()))
            .collect(),
        torn: torn.len(),
    }))
}

/// Checks the whole anchor chain. Returns the anchors that verified and, when the chain
/// breaks, the first bad `n` and why.
pub(crate) fn check_anchor_chain(file: &AnchorFile) -> (Vec<&Anchor>, Option<(u64, Reason)>) {
    let mut prev = anchors_genesis();
    let mut out = Vec::with_capacity(file.lines.len());
    for (i, line) in file.lines.iter().enumerate() {
        let n = i as u64 + 1;
        let anchor = match line {
            Ok(anchor) => anchor,
            Err(e) => return (out, Some((n, Reason::Malformed(e.clone())))),
        };
        let bad = if anchor.n != n {
            Some(Reason::SeqGap { found: anchor.n })
        } else if anchor.prev != prev {
            Some(Reason::PrevMismatch)
        } else if anchor.compute_hash().as_deref() != Some(anchor.hash.as_str()) {
            Some(Reason::HashMismatch)
        } else {
            None
        };
        if let Some(reason) = bad {
            return (out, Some((n, reason)));
        }
        prev = anchor.hash.clone();
        out.push(anchor);
    }
    (out, None)
}

/// The anchor chain open for appending. One per log folder, shared by every plugin writer.
pub struct Anchors {
    path: PathBuf,
    dir: PathBuf,
    file: File,
    last_n: u64,
    last_hash: String,
    last_for: HashMap<String, (u64, DateTime<Utc>)>,
}

impl Anchors {
    /// Opens or creates `anchors.jsonl`. A torn last line (crash residue) is cut off.
    pub fn open(dir: &Path) -> Result<Self, LogError> {
        fs::create_dir_all(dir).map_err(io_err(dir))?;
        let path = anchors_path(dir);
        let mut last_n = 0;
        let mut last_hash = anchors_genesis();
        let mut last_for = HashMap::new();
        if let Some(read) = read_anchor_file(dir)? {
            for (i, line) in read.lines.iter().enumerate() {
                let anchor = line.as_ref().map_err(|e| LogError::AnchorsBroken {
                    n: i as u64 + 1,
                    reason: Reason::Malformed(e.clone()),
                })?;
                last_n = anchor.n;
                last_hash = anchor.hash.clone();
                let at = DateTime::parse_from_rfc3339(&anchor.at)
                    .map(|t| t.with_timezone(&Utc))
                    .unwrap_or(DateTime::<Utc>::MIN_UTC);
                let slot = last_for.entry(anchor.plugin.clone()).or_insert((0, at));
                if anchor.seq >= slot.0 {
                    *slot = (anchor.seq, at);
                }
            }
            if read.torn > 0 {
                let len = fs::metadata(&path).map_err(io_err(&path))?.len();
                let file = OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .map_err(io_err(&path))?;
                file.set_len(len - read.torn as u64)
                    .and_then(|()| file.sync_all())
                    .map_err(io_err(&path))?;
            }
        }
        let file = crate::files::open_append(&path)?;
        Ok(Self {
            path,
            dir: dir.to_path_buf(),
            file,
            last_n,
            last_hash,
            last_for,
        })
    }

    /// The last anchored seq of a plugin and when it was anchored.
    pub fn last_for(&self, plugin: &str) -> Option<(u64, DateTime<Utc>)> {
        self.last_for.get(plugin).copied()
    }

    /// Appends one anchor and fsyncs it.
    pub fn append(
        &mut self,
        plugin: &str,
        seq: u64,
        record_hash: &str,
        at: DateTime<Utc>,
    ) -> Result<Anchor, LogError> {
        let mut anchor = Anchor {
            n: self.last_n + 1,
            at: format_time(at),
            plugin: plugin.to_string(),
            seq,
            record: record_hash.to_string(),
            prev: self.last_hash.clone(),
            hash: String::new(),
        };
        anchor.hash = anchor.compute_hash().expect("anchor prev is a hash");
        let mut line = serde_json::to_string(&anchor).expect("anchor serializes");
        line.push('\n');
        let fresh = self.last_n == 0;
        self.file
            .write_all(line.as_bytes())
            .and_then(|()| self.file.sync_data())
            .map_err(io_err(&self.path))?;
        if fresh {
            sync_dir(&self.dir)?;
        }
        self.last_n = anchor.n;
        self.last_hash = anchor.hash.clone();
        self.last_for.insert(plugin.to_string(), (seq, at));
        Ok(anchor)
    }
}
