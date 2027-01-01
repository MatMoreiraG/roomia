//! `roomia plugin log show` and `roomia plugin log export`.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};

use crate::files::{LogError, check_id, io_err, read_segments, split_lines};
use crate::record::Record;
use crate::verify::{Note, Status, VerifyReport, verify, verify_segments};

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
/// verify: run [`crate::verify`] for that.
pub fn show(dir: &Path, id: &str, filter: &Filter) -> Result<Shown, LogError> {
    check_id(id)?;
    let segs = read_segments(dir, id)?;
    if segs.is_empty()
        && let Status::Broken { seq, reason } = verify(dir, id)?.status
    {
        return Err(LogError::Broken { seq, reason });
    }
    let mut shown = Shown {
        records: Vec::new(),
        unreadable_lines: 0,
    };
    for (_, bytes) in &segs {
        let (lines, torn) = split_lines(bytes);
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

/// Writes every complete line of every segment, in chain order, into the new file `dest`, without
/// a tail that a power cut damaged. Fails when `dest` exists. [`crate::verify_export`] checks such
/// a file.
pub fn export(dir: &Path, id: &str, dest: &Path) -> Result<Exported, LogError> {
    let (report, segs) = verify_segments(dir, id)?;
    let damaged = report.notes.iter().find_map(|note| match note {
        Note::TornTail { bytes, .. } => usize::try_from(*bytes).ok(),
        _ => None,
    });
    let mut out = Vec::new();
    for (i, (_, bytes)) in segs.iter().enumerate() {
        let tail = damaged
            .filter(|_| i + 1 == segs.len())
            .unwrap_or_else(|| split_lines(bytes).1.len());
        out.extend_from_slice(&bytes[..bytes.len() - tail]);
    }
    let lines_copied = split_lines(&out).0.len() as u64;
    let mut file = File::create_new(dest).map_err(io_err(dest))?;
    if let Err(error) = file.write_all(&out).and_then(|()| file.sync_all()) {
        let _ = fs::remove_file(dest);
        return Err(io_err(dest)(error));
    }
    Ok(Exported {
        path: dest.to_path_buf(),
        lines: lines_copied,
        bytes: out.len() as u64,
        report,
    })
}
