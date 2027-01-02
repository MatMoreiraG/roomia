//! File layout, the head, and the low-level write helpers.
//!
//! In the log folder, for plugin `ID`:
//! - `ID.jsonl`: the segment being written;
//! - `ID.N.jsonl`: rotated segments, `N` from 1, oldest first;
//! - `ID.head`: `{seq, hash}` of the last flushed record, replaced atomically;
//! - `ID.open`: present while a writer has the log open; left behind by a crash;
//! - `ID.clock`: present after a clock jump until the user has seen it;
//! - `anchors.jsonl`: the anchor chain shared by every plugin.

use std::collections::BTreeSet;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::verify::Reason;

/// Rotation size from the design: 16 MiB.
pub const DEFAULT_MAX_SEGMENT_BYTES: u64 = 16 * 1024 * 1024;

/// File name of the shared anchor chain. A plugin cannot use `anchors` as its id.
pub const ANCHORS_FILE: &str = "anchors.jsonl";
const RESERVED_ID: &str = "anchors";

/// `{seq, hash}` of the last flushed record. `seq` 0 means no record yet; `hash` is then the genesis.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Head {
    pub seq: u64,
    pub hash: String,
}

#[derive(Debug)]
pub enum LogError {
    /// A file could not be read or written (`verify` exit 2).
    Io { path: PathBuf, source: io::Error },
    /// Not a valid plugin id for the log.
    BadId(String),
    /// No log, head or anchor exists for this plugin.
    NotFound(String),
    /// The log is not usable as found (`verify` exit 1): seen when opening a writer.
    Broken { seq: u64, reason: Reason },
    /// `anchors.jsonl` is not usable as found: anchor `n` is bad.
    AnchorsBroken { n: u64, reason: Reason },
}

impl LogError {
    /// The `roomia plugin log verify` exit code for this error.
    pub fn exit_code(&self) -> i32 {
        match self {
            LogError::Broken { .. } | LogError::AnchorsBroken { .. } => 1,
            _ => 2,
        }
    }
}

impl fmt::Display for LogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LogError::Io { path, source } => write!(f, "{}: {source}", path.display()),
            LogError::BadId(id) => write!(
                f,
                "'{id}' is not a plugin id for the log (lowercase letters, digits and '-', starting with a letter, not 'anchors')"
            ),
            LogError::NotFound(id) => write!(f, "no activity log for plugin '{id}'"),
            LogError::Broken { seq, reason } => write!(f, "log broken at seq {seq}: {reason}"),
            LogError::AnchorsBroken { n, reason } => {
                write!(f, "anchor chain broken at anchor {n}: {reason}")
            }
        }
    }
}

impl std::error::Error for LogError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            LogError::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

pub(crate) fn io_err(path: &Path) -> impl FnOnce(io::Error) -> LogError + '_ {
    move |source| LogError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// `$XDG_STATE_HOME/roomia/plugins/log`, falling back to `~/.local/state/roomia/plugins/log`.
pub fn default_dir() -> Option<PathBuf> {
    let state = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".local/state"))
        })?;
    Some(state.join("roomia/plugins/log"))
}

/// Manifest id rule (section 6) plus the reserved `anchors`.
pub fn check_id(id: &str) -> Result<(), LogError> {
    let ok = !id.is_empty()
        && id.len() <= 40
        && id.starts_with(|c: char| c.is_ascii_lowercase())
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && id != RESERVED_ID;
    if ok {
        Ok(())
    } else {
        Err(LogError::BadId(id.to_string()))
    }
}

pub fn current_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.jsonl"))
}

pub fn segment_path(dir: &Path, id: &str, n: u64) -> PathBuf {
    dir.join(format!("{id}.{n}.jsonl"))
}

pub fn head_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.head"))
}

pub(crate) fn open_marker_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.open"))
}

pub(crate) fn clock_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.clock"))
}

/// Whether the log holds a clock jump that [`accept_times`] did not cover yet.
pub fn untrusted_time(dir: &Path, id: &str) -> bool {
    check_id(id).is_ok() && clock_path(dir, id).exists()
}

/// Takes note that the user knows of the clock jumps so far. The log keeps its records of them.
/// `false` when there was none to accept.
pub fn accept_times(dir: &Path, id: &str) -> Result<bool, LogError> {
    check_id(id)?;
    let path = clock_path(dir, id);
    match fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(io_err(&path)(e)),
    }
}

pub fn anchors_path(dir: &Path) -> PathBuf {
    dir.join(ANCHORS_FILE)
}

/// Numbers of the rotated segments, ascending.
pub(crate) fn rotated_numbers(dir: &Path, id: &str) -> Result<Vec<u64>, LogError> {
    let prefix = format!("{id}.");
    let mut numbers = Vec::new();
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(numbers),
        Err(e) => return Err(io_err(dir)(e)),
    };
    for entry in entries {
        let entry = entry.map_err(io_err(dir))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(middle) = name
            .strip_prefix(&prefix)
            .and_then(|rest| rest.strip_suffix(".jsonl"))
        else {
            continue;
        };
        if !middle.is_empty()
            && middle.bytes().all(|b| b.is_ascii_digit())
            && let Ok(n) = middle.parse::<u64>()
        {
            numbers.push(n);
        }
    }
    numbers.sort_unstable();
    Ok(numbers)
}

/// Every segment in chain order: rotated ones by number, then `ID.jsonl` when it exists.
pub fn segments(dir: &Path, id: &str) -> Result<Vec<PathBuf>, LogError> {
    let mut paths: Vec<PathBuf> = rotated_numbers(dir, id)?
        .into_iter()
        .map(|n| segment_path(dir, id, n))
        .collect();
    let current = current_path(dir, id);
    if current.exists() {
        paths.push(current);
    }
    Ok(paths)
}

/// One segment's path and bytes.
pub(crate) type Segment = (PathBuf, Vec<u8>);

/// Every segment in chain order. A running plugin may rotate its log during the read, which would
/// skip a segment, so the read starts again when the list changed meanwhile, up to ten times.
pub(crate) fn read_segments(dir: &Path, id: &str) -> Result<Vec<Segment>, LogError> {
    let mut paths = segments(dir, id)?;
    let mut tries = 0;
    loop {
        let read = paths
            .iter()
            .map(|path| Ok((path.clone(), read_file(path).map_err(io_err(path))?)))
            .collect();
        let now = segments(dir, id)?;
        tries += 1;
        if now == paths || tries == 10 {
            return read;
        }
        paths = now;
    }
}

/// Reading a pipe or a device could wait or go on forever.
pub(crate) fn read_file(path: &Path) -> io::Result<Vec<u8>> {
    if !fs::metadata(path)?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    fs::read(path)
}

/// Plugin ids that have a segment or a head in `dir`.
pub(crate) fn plugin_ids(dir: &Path) -> Result<BTreeSet<String>, LogError> {
    let mut ids = BTreeSet::new();
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(ids),
        Err(e) => return Err(io_err(dir)(e)),
    };
    for entry in entries {
        let entry = entry.map_err(io_err(dir))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let stem = name
            .strip_suffix(".jsonl")
            .or_else(|| name.strip_suffix(".head"));
        let Some(stem) = stem else { continue };
        // Ids hold no dot, so the id is everything before the first one.
        let id = stem.split('.').next().unwrap_or(stem);
        if check_id(id).is_ok() {
            ids.insert(id.to_string());
        }
    }
    Ok(ids)
}

/// Complete lines (without `\n`) and the bytes after the last newline, if any.
pub(crate) fn split_lines(bytes: &[u8]) -> (Vec<&[u8]>, &[u8]) {
    let end = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    let lines = if end == 0 {
        Vec::new()
    } else {
        bytes[..end - 1].split(|&b| b == b'\n').collect()
    };
    (lines, &bytes[end..])
}

pub(crate) fn sync_dir(dir: &Path) -> Result<(), LogError> {
    #[cfg(unix)]
    {
        File::open(dir)
            .and_then(|d| d.sync_all())
            .map_err(io_err(dir))?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// Write to a temporary file next to `path`, fsync it, rename it over `path`, fsync the folder.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), LogError> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(".tmp");
    let tmp = dir.join(tmp_name);
    {
        let mut file = File::create(&tmp).map_err(io_err(&tmp))?;
        file.write_all(bytes).map_err(io_err(&tmp))?;
        file.sync_all().map_err(io_err(&tmp))?;
    }
    fs::rename(&tmp, path).map_err(io_err(path))?;
    sync_dir(dir)
}

pub(crate) fn write_head(dir: &Path, id: &str, head: &Head) -> Result<(), LogError> {
    let mut text = serde_json::to_string(head).expect("head serializes");
    text.push('\n');
    write_atomic(&head_path(dir, id), text.as_bytes())
}

/// What `ID.head` holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeadState {
    Missing,
    Malformed(String),
    Present(Head),
}

pub fn read_head(dir: &Path, id: &str) -> Result<HeadState, LogError> {
    let path = head_path(dir, id);
    let bytes = match read_file(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(HeadState::Missing),
        Err(e) => return Err(io_err(&path)(e)),
    };
    Ok(match serde_json::from_slice::<Head>(&bytes) {
        Ok(head) => HeadState::Present(head),
        Err(e) => HeadState::Malformed(e.to_string()),
    })
}

pub(crate) fn open_append(path: &Path) -> Result<File, LogError> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(io_err(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_follow_the_manifest_rule() {
        assert!(check_id("solar-system").is_ok());
        assert!(check_id("a1").is_ok());
        for bad in ["", "Solar", "1a", "a.b", "a_b", "anchors", &"a".repeat(41)] {
            assert!(check_id(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn split_keeps_the_torn_tail_apart() {
        let (lines, tail) = split_lines(b"a\nb\nc");
        assert_eq!(lines, vec![&b"a"[..], &b"b"[..]]);
        assert_eq!(tail, b"c");
        let (lines, tail) = split_lines(b"a\n");
        assert_eq!(lines, vec![&b"a"[..]]);
        assert!(tail.is_empty());
        let (lines, tail) = split_lines(b"");
        assert!(lines.is_empty() && tail.is_empty());
    }
}
