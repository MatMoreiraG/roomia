//! `roomia plugin log verify`: walk every segment, recompute every hash, check `seq` has no
//! gaps, check the head and every anchor of the plugin.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use crate::anchors::{AnchorFile, check_anchor_chain, read_anchor_file};
use crate::files::{
    Head, HeadState, LogError, Segment, check_id, io_err, plugin_ids, read_head, read_segments,
    split_lines,
};
use crate::record::{Record, genesis, hex_decode32};
use crate::writer::{CLOCK_CALL, RECOVER_CALL, UNCLEAN_EXIT, UNTRUSTED_TIME};

/// Why a seq (or an anchor) is bad.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
    /// The line is not a record (edited into invalid JSON, unknown field, torn mid-chain).
    Malformed(String),
    /// Another seq stands where this one should: a record was deleted, reordered or renumbered.
    SeqGap { found: u64 },
    /// The record names another plugin.
    WrongPlugin { found: String },
    /// Record 1 has no install time, so the chain has no start.
    MissingInstall,
    /// A record after the first carries an install time.
    UnexpectedInstall,
    /// `prev` is not the hash of the record before.
    PrevMismatch,
    /// The record's content does not hash to its `hash`: it was edited.
    HashMismatch,
    /// The files end before the record `ID.head` names: the tail was cut.
    Truncated { head_seq: u64 },
    /// `ID.head` is gone.
    HeadMissing,
    /// `ID.head` is not `{seq, hash}`.
    HeadMalformed(String),
    /// `ID.head` names this seq with another hash.
    HeadMismatch,
    /// Anchor `n` names a seq past the end of the files: the tail was cut.
    AnchorPastEnd { n: u64, anchored: u64 },
    /// Anchor `n` names this seq with another hash: the chain was rewritten from here or before.
    AnchorMismatch { n: u64 },
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Reason::Malformed(why) => write!(f, "not a valid record: {why}"),
            Reason::SeqGap { found } => {
                write!(f, "missing or out of order (found {found} in its place)")
            }
            Reason::WrongPlugin { found } => write!(f, "record belongs to plugin '{found}'"),
            Reason::MissingInstall => write!(f, "first record has no install time"),
            Reason::UnexpectedInstall => {
                write!(f, "only the first record may hold an install time")
            }
            Reason::PrevMismatch => write!(f, "prev is not the hash of the record before"),
            Reason::HashMismatch => write!(f, "content does not match its hash (edited)"),
            Reason::Truncated { head_seq } => {
                write!(
                    f,
                    "missing: the log ends here but the head names seq {head_seq}"
                )
            }
            Reason::HeadMissing => write!(f, "the head file is missing"),
            Reason::HeadMalformed(why) => write!(f, "the head file is not valid: {why}"),
            Reason::HeadMismatch => write!(f, "the head names this seq with another hash"),
            Reason::AnchorPastEnd { n, anchored } => {
                write!(
                    f,
                    "missing: the log ends here but anchor {n} names seq {anchored}"
                )
            }
            Reason::AnchorMismatch { n } => {
                write!(f, "anchor {n} names this seq with another hash (rewritten)")
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// The chain, the head and the anchors hold.
    Intact,
    /// The plugin's chain is broken at `seq`.
    Broken { seq: u64, reason: Reason },
    /// The plugin's chain holds, but `anchors.jsonl` is broken at anchor `n`.
    AnchorsBroken { n: u64, reason: Reason },
}

/// Facts that are not tampering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Note {
    /// A torn line after the last complete record: lost in a crash, not tampering.
    TornTail { after_seq: u64, bytes: u64 },
    /// A `load` record reports an unclean exit before it; records buffered then were lost.
    UncleanExit { seq: u64 },
    /// The clock jumped just before record `seq`, so times near it may be wrong.
    UntrustedTime { seq: u64, jump: String },
    /// The head is behind the last record (a crash between the write and the head update).
    HeadBehind { head_seq: u64, last_seq: u64 },
    /// A torn line at the end of `anchors.jsonl`.
    AnchorsTornTail { bytes: u64 },
}

impl fmt::Display for Note {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Note::TornTail { after_seq, bytes } => {
                write!(
                    f,
                    "lost in crash: {bytes} bytes of a torn line after seq {after_seq}"
                )
            }
            Note::UncleanExit { seq } => {
                write!(
                    f,
                    "lost in crash: seq {seq} reports an unclean exit before it"
                )
            }
            Note::UntrustedTime { seq, jump } => {
                write!(
                    f,
                    "untrusted time: the clock jumped at seq {seq} ({jump}); a corrected clock or \
                     a flat clock battery can cause this"
                )
            }
            Note::HeadBehind { head_seq, last_seq } => {
                write!(
                    f,
                    "head at seq {head_seq}, log at seq {last_seq} (crash before the head update)"
                )
            }
            Note::AnchorsTornTail { bytes } => {
                write!(f, "lost in crash: {bytes} bytes of a torn anchor line")
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyReport {
    pub plugin: String,
    /// Files read, in chain order.
    pub segments: Vec<PathBuf>,
    /// Records that verified before the walk stopped.
    pub records: u64,
    /// The last record that verified.
    pub last: Option<Head>,
    /// What `ID.head` held, when readable.
    pub head: Option<Head>,
    /// Anchors of this plugin that were checked.
    pub anchors: u64,
    pub notes: Vec<Note>,
    pub status: Status,
}

impl VerifyReport {
    pub fn is_intact(&self) -> bool {
        self.status == Status::Intact
    }

    /// 0 when the chain holds, 1 when it is broken. (A file that cannot be read is a
    /// [`LogError`], exit 2.)
    pub fn exit_code(&self) -> i32 {
        if self.is_intact() { 0 } else { 1 }
    }

    /// The first bad seq, when the plugin's chain is broken.
    pub fn first_bad_seq(&self) -> Option<u64> {
        match self.status {
            Status::Broken { seq, .. } => Some(seq),
            _ => None,
        }
    }

    /// One line for the terminal.
    pub fn summary(&self) -> String {
        match &self.status {
            Status::Intact => format!(
                "{}: ok, {} records in {} segment(s), {} anchor(s)",
                self.plugin,
                self.records,
                self.segments.len(),
                self.anchors
            ),
            Status::Broken { seq, reason } => {
                format!("{}: broken at seq {seq}: {reason}", self.plugin)
            }
            Status::AnchorsBroken { n, reason } => {
                format!(
                    "{}: anchors.jsonl broken at anchor {n}: {reason}",
                    self.plugin
                )
            }
        }
    }
}

/// Checks record after record. Keeps every hash for the head and anchor lookups.
struct Walker<'a> {
    id: &'a str,
    genesis: Option<String>,
    prev: String,
    hashes: Vec<[u8; 32]>,
    notes: Vec<Note>,
}

impl<'a> Walker<'a> {
    fn new(id: &'a str) -> Self {
        Self {
            id,
            genesis: None,
            prev: String::new(),
            hashes: Vec::new(),
            notes: Vec::new(),
        }
    }

    fn expected(&self) -> u64 {
        self.hashes.len() as u64 + 1
    }

    fn last(&self) -> Option<Head> {
        (!self.hashes.is_empty()).then(|| Head {
            seq: self.hashes.len() as u64,
            hash: self.prev.clone(),
        })
    }

    fn hash_at(&self, seq: u64) -> Option<String> {
        let i = usize::try_from(seq.checked_sub(1)?).ok()?;
        self.hashes.get(i).map(|h| crate::record::hex(h))
    }

    fn line(&mut self, line: &[u8]) -> Result<(), (u64, Reason)> {
        let seq = self.expected();
        let record: Record =
            serde_json::from_slice(line).map_err(|e| (seq, Reason::Malformed(e.to_string())))?;
        if record.seq != seq {
            return Err((seq, Reason::SeqGap { found: record.seq }));
        }
        if record.plugin != self.id {
            return Err((
                seq,
                Reason::WrongPlugin {
                    found: record.plugin,
                },
            ));
        }
        if seq == 1 {
            let installed = record
                .installed
                .as_deref()
                .ok_or((seq, Reason::MissingInstall))?;
            let start = genesis(self.id, installed);
            self.prev = start.clone();
            self.genesis = Some(start);
        } else if record.installed.is_some() {
            return Err((seq, Reason::UnexpectedInstall));
        }
        if record.prev != self.prev {
            return Err((seq, Reason::PrevMismatch));
        }
        let hash = record.compute_hash().ok_or((seq, Reason::PrevMismatch))?;
        let decoded = hex_decode32(&record.hash);
        match decoded {
            Some(bytes) if hash == record.hash => self.hashes.push(bytes),
            _ => return Err((seq, Reason::HashMismatch)),
        }
        if record.call == RECOVER_CALL && record.result == UNCLEAN_EXIT {
            self.notes.push(Note::UncleanExit { seq });
        }
        if record.call == CLOCK_CALL && record.result == UNTRUSTED_TIME {
            let jump = record.args;
            self.notes.push(Note::UntrustedTime { seq, jump });
        }
        self.prev = record.hash;
        Ok(())
    }
}

fn report(id: &str, segments: Vec<PathBuf>, walker: &Walker, status: Status) -> VerifyReport {
    VerifyReport {
        plugin: id.to_string(),
        segments,
        records: walker.hashes.len() as u64,
        last: walker.last(),
        head: None,
        anchors: 0,
        notes: walker.notes.clone(),
        status,
    }
}

/// Verifies the log of plugin `id` in `dir`. `Err` only when a file cannot be read or no log
/// exists (exit 2); a broken chain is an `Ok` report with [`Status::Broken`] (exit 1).
pub fn verify(dir: &Path, id: &str) -> Result<VerifyReport, LogError> {
    Ok(verify_segments(dir, id)?.0)
}

/// [`verify`], with the bytes it checked.
pub(crate) fn verify_segments(
    dir: &Path,
    id: &str,
) -> Result<(VerifyReport, Vec<Segment>), LogError> {
    check_id(id)?;
    // Before the segments: a running plugin writes those first, so they are never behind.
    let head = read_head(dir, id)?;
    let anchor_file = read_anchor_file(dir)?;
    let anchored = anchor_file.as_ref().is_some_and(|file| {
        file.lines
            .iter()
            .any(|a| a.as_ref().is_ok_and(|a| a.plugin == id))
    });
    let segs = read_segments(dir, id)?;
    if segs.is_empty() && head == HeadState::Missing && !anchored {
        return Err(LogError::NotFound(id.to_string()));
    }
    let report = check(id, &segs, head, anchor_file);
    Ok((report, segs))
}

fn check(
    id: &str,
    segs: &[Segment],
    head: HeadState,
    anchor_file: Option<AnchorFile>,
) -> VerifyReport {
    let paths = || segs.iter().map(|(path, _)| path.clone()).collect();
    let mut walker = Walker::new(id);
    let mut torn_tail = 0u64;
    for (i, (seg, bytes)) in segs.iter().enumerate() {
        let (lines, torn) = split_lines(bytes);
        let mut good = 0;
        for line in lines {
            if let Err((seq, reason)) = walker.line(line) {
                // The head is written last, so a power cut can damage what comes after it. The
                // writer takes it for that too.
                let after_head = matches!(&head, HeadState::Present(head) if head.seq < seq);
                if after_head && i + 1 == segs.len() {
                    torn_tail = (bytes.len() - good) as u64;
                    break;
                }
                return report(id, paths(), &walker, Status::Broken { seq, reason });
            }
            good += line.len() + 1;
        }
        if torn_tail > 0 {
            break;
        }
        if !torn.is_empty() {
            if i + 1 == segs.len() {
                torn_tail = torn.len() as u64;
            } else {
                let seq = walker.expected();
                let reason =
                    Reason::Malformed(format!("incomplete line at the end of {}", seg.display()));
                return report(id, paths(), &walker, Status::Broken { seq, reason });
            }
        }
    }
    let last_seq = walker.hashes.len() as u64;
    let mut problems: Vec<(u64, Reason)> = Vec::new();
    let mut notes = Vec::new();

    let head = match head {
        HeadState::Missing => {
            problems.push((last_seq + 1, Reason::HeadMissing));
            None
        }
        HeadState::Malformed(why) => {
            problems.push((last_seq + 1, Reason::HeadMalformed(why)));
            None
        }
        HeadState::Present(h) => {
            if h.seq > last_seq {
                problems.push((last_seq + 1, Reason::Truncated { head_seq: h.seq }));
            } else if h.seq == 0 {
                if walker.genesis.as_ref().is_some_and(|g| *g != h.hash) {
                    problems.push((1, Reason::HeadMismatch));
                }
            } else if walker.hash_at(h.seq).as_deref() != Some(h.hash.as_str()) {
                problems.push((h.seq, Reason::HeadMismatch));
            }
            if h.seq < last_seq {
                notes.push(Note::HeadBehind {
                    head_seq: h.seq,
                    last_seq,
                });
            }
            Some(h)
        }
    };

    let mut anchors_checked = 0;
    let mut anchors_broken = None;
    if let Some(file) = &anchor_file {
        let (valid, broken) = check_anchor_chain(file);
        anchors_broken = broken;
        for anchor in valid.into_iter().filter(|a| a.plugin == id) {
            anchors_checked += 1;
            if anchor.seq > last_seq {
                problems.push((
                    last_seq + 1,
                    Reason::AnchorPastEnd {
                        n: anchor.n,
                        anchored: anchor.seq,
                    },
                ));
            } else if walker.hash_at(anchor.seq).as_deref() != Some(anchor.record.as_str()) {
                problems.push((anchor.seq.max(1), Reason::AnchorMismatch { n: anchor.n }));
            }
        }
        anchor_torn_note(file, &mut notes);
    }

    let status = match problems.into_iter().min_by_key(|(seq, _)| *seq) {
        Some((seq, reason)) => Status::Broken { seq, reason },
        None => match anchors_broken {
            Some((n, reason)) => Status::AnchorsBroken { n, reason },
            None => Status::Intact,
        },
    };
    if torn_tail > 0 && !matches!(status, Status::Broken { .. }) {
        notes.insert(
            0,
            Note::TornTail {
                after_seq: last_seq,
                bytes: torn_tail,
            },
        );
    }
    let mut out = report(id, paths(), &walker, status);
    out.notes.extend(notes);
    out.head = head;
    out.anchors = anchors_checked;
    out
}

fn anchor_torn_note(file: &AnchorFile, notes: &mut Vec<Note>) {
    if file.torn > 0 {
        notes.push(Note::AnchorsTornTail {
            bytes: file.torn as u64,
        });
    }
}

/// A plugin id and what [`verify`] says of its log.
pub type Checked = (String, Result<VerifyReport, LogError>);

/// `verify --all`: every plugin with a log in `dir`, or with an anchor that says it had one.
/// Broken anchors that name no plugin are reported under `anchors`.
pub fn verify_all(dir: &Path) -> Result<Vec<Checked>, LogError> {
    let mut ids = plugin_ids(dir)?;
    let anchor_file = match read_anchor_file(dir) {
        // Each plugin's own check reports it.
        Err(_) if !ids.is_empty() => None,
        file => file?,
    };
    if let Some(file) = &anchor_file {
        ids.extend(file.lines.iter().flatten().map(|a| a.plugin.clone()));
        if ids.is_empty()
            && let (_, Some((n, reason))) = check_anchor_chain(file)
        {
            let status = Status::AnchorsBroken { n, reason };
            let id = "anchors".to_string();
            let report = report(&id, Vec::new(), &Walker::new(&id), status);
            return Ok(vec![(id, Ok(report))]);
        }
    }
    Ok(ids
        .into_iter()
        .map(|id| {
            let report = verify(dir, &id);
            (id, report)
        })
        .collect())
}

/// Verifies a file written by [`crate::export`]: the chain only, as there is no head or anchor
/// beside it.
pub fn verify_export(path: &Path, id: &str) -> Result<VerifyReport, LogError> {
    check_id(id)?;
    let bytes = fs::read(path).map_err(io_err(path))?;
    let (lines, torn) = split_lines(&bytes);
    let mut walker = Walker::new(id);
    let segs = vec![path.to_path_buf()];
    for line in lines {
        if let Err((seq, reason)) = walker.line(line) {
            return Ok(report(id, segs, &walker, Status::Broken { seq, reason }));
        }
    }
    let status = if torn.is_empty() {
        Status::Intact
    } else {
        Status::Broken {
            seq: walker.expected(),
            reason: Reason::Malformed("incomplete last line".to_string()),
        }
    };
    let mut out = report(id, segs, &walker, status);
    out.head = out.last.clone();
    Ok(out)
}
