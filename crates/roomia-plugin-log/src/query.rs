//! `roomia plugin log show` and `roomia plugin log export`.

use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};

use crate::files::{
    HeadState, LogError, check_id, io_err, read_head, segments, split_lines, write_atomic,
};
use crate::record::Record;
use crate::verify::{VerifyReport, verify};

/// `--since TIME` and `--call NAME`. `call` matches the exact name, or every function of an
/// interface when it names only the interface (`net` matches `net.fetch`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filter {
    pub since: Option<DateTime<Utc>>,
    pub call: Option<String>,
}

impl Filter {
    pub fn matches(&self, record: &Record) -> bool {
        if let Some(since) = self.since {
            let Ok(at) = DateTime::parse_from_rfc3339(&record.at) else {
                return false;
            };
            if at.with_timezone(&Utc) < since {
                return false;
            }
        }
        if let Some(call) = &self.call {
            let interface = record.call.split('.').next().unwrap_or("");
            if record.call != *call && interface != call {
                return false;
            }
        }
        true
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shown {
    /// Matching records, oldest first.
    pub records: Vec<Record>,
    /// Lines that are not records (tampered or torn); `verify` says why.
    pub unreadable_lines: u64,
}

/// Reads every segment of plugin `id` and returns the records the filter keeps. It does not
/// verify: run [`verify`] for that.
pub fn show(dir: &Path, id: &str, filter: &Filter) -> Result<Shown, LogError> {
    check_id(id)?;
    let segs = segments(dir, id)?;
    if segs.is_empty() && read_head(dir, id)? == HeadState::Missing {
        return Err(LogError::NotFound(id.to_string()));
    }
    let mut shown = Shown {
        records: Vec::new(),
        unreadable_lines: 0,
    };
    for seg in &segs {
        let bytes = fs::read(seg).map_err(io_err(seg))?;
        let (lines, torn) = split_lines(&bytes);
        for line in lines {
            match serde_json::from_slice::<Record>(line) {
                Ok(record) if filter.matches(&record) => shown.records.push(record),
                Ok(_) => {}
                Err(_) => shown.unreadable_lines += 1,
            }
        }
        if !torn.is_empty() {
            shown.unreadable_lines += 1;
        }
    }
    Ok(shown)
}

/// One record as a terminal line (the `--json` form is the stored line, [`Record::to_line`]).
pub fn format_record(record: &Record) -> String {
    let kind = serde_json::to_value(record.kind).expect("kind serializes");
    let decision = record
        .decision
        .map(|d| serde_json::to_value(d).expect("decision serializes"));
    let mut line = format!(
        "{:>6} {} {} {}",
        record.seq,
        record.at,
        kind.as_str().unwrap_or(""),
        record.call
    );
    if let Some(d) = decision.as_ref().and_then(|d| d.as_str()) {
        line.push(' ');
        line.push_str(d);
    }
    line.push(' ');
    line.push_str(&record.result);
    if record.bytes_in > 0 || record.bytes_out > 0 {
        line.push_str(&format!(" in={} out={}", record.bytes_in, record.bytes_out));
    }
    if record.micros > 0 {
        line.push_str(&format!(" {}us", record.micros));
    }
    if record.fuel > 0 {
        line.push_str(&format!(" fuel={}", record.fuel));
    }
    if !record.args.is_empty() {
        line.push_str(" | ");
        line.push_str(&record.args);
    }
    line
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exported {
    pub path: PathBuf,
    /// Complete lines copied.
    pub lines: u64,
    pub bytes: u64,
    /// The verification of the log at export time. The export is written either way, so a
    /// broken log can still be handed over as evidence.
    pub report: VerifyReport,
}

/// Writes every complete line of every segment, in chain order, into one JSONL file at `dest`
/// (replaced atomically). [`crate::verify_export`] checks such a file.
pub fn export(dir: &Path, id: &str, dest: &Path) -> Result<Exported, LogError> {
    let report = verify(dir, id)?;
    let mut out = Vec::new();
    let mut lines_copied = 0u64;
    for seg in segments(dir, id)? {
        let bytes = fs::read(&seg).map_err(io_err(&seg))?;
        let (lines, _) = split_lines(&bytes);
        for line in lines {
            out.extend_from_slice(line);
            out.push(b'\n');
            lines_copied += 1;
        }
    }
    write_atomic(dest, &out)?;
    Ok(Exported {
        path: dest.to_path_buf(),
        lines: lines_copied,
        bytes: out.len() as u64,
        report,
    })
}
