//! Read and page a snapshot of one plugin's activity log.

use std::path::Path;

use chrono::{DateTime, Local};
use roomia_plugin::activity_log::{self, Decision, Filter, LogError, Record, Status};

const PAGE_SIZE: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Allowed,
    Denied,
    Error,
}

pub struct Row {
    pub at: String,
    pub call: String,
    pub outcome: Outcome,
    pub host: Option<String>,
}

impl From<Record> for Row {
    fn from(record: Record) -> Self {
        let net = record.call.starts_with("net.");
        let host = if net {
            record
                .args
                .split_whitespace()
                .find_map(|field| field.strip_prefix("host="))
                .filter(|host| !host.is_empty() && *host != "<invalid>")
                .map(str::to_owned)
        } else {
            None
        };
        // The network broker stores the HTTP status when it successfully returns a response.
        let ok = record.result == "ok"
            || (net
                && record
                    .result
                    .parse::<u16>()
                    .is_ok_and(|status| (100..=599).contains(&status)));
        let outcome = match record.decision {
            Some(Decision::Denied | Decision::AskedNo) => Outcome::Denied,
            Some(Decision::Unavailable) => Outcome::Error,
            _ if ok => Outcome::Allowed,
            _ => Outcome::Error,
        };
        Self {
            at: local_time(record.at),
            call: record.call,
            outcome,
            host,
        }
    }
}

/// The log's UTC time in the user's zone; a time that does not parse is shown as stored.
fn local_time(at: String) -> String {
    match DateTime::parse_from_rfc3339(&at) {
        Ok(time) => time
            .with_timezone(&Local)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string(),
        Err(_) => at,
    }
}

#[derive(Default)]
pub struct ActivityLog {
    rows: Vec<Row>,
    offset: usize,
    pub unreadable_lines: u64,
}

impl ActivityLog {
    pub fn page(&self) -> &[Row] {
        &self.rows[self.offset..(self.offset + PAGE_SIZE).min(self.rows.len())]
    }

    pub fn page_index(&self) -> usize {
        self.offset / PAGE_SIZE
    }

    pub fn has_newer(&self) -> bool {
        self.offset > 0
    }

    pub fn has_older(&self) -> bool {
        self.offset + PAGE_SIZE < self.rows.len()
    }

    pub fn load_newer(&mut self) {
        self.offset = self.offset.saturating_sub(PAGE_SIZE);
    }

    pub fn load_older(&mut self) {
        if self.has_older() {
            self.offset += PAGE_SIZE;
        }
    }
}

pub fn read(dir: &Path, id: &str) -> Result<ActivityLog, LogError> {
    match activity_log::show(dir, id, &Filter::default()) {
        Ok(shown) => Ok(ActivityLog {
            rows: shown.records.into_iter().rev().map(Row::from).collect(),
            unreadable_lines: shown.unreadable_lines,
            ..ActivityLog::default()
        }),
        Err(LogError::NotFound(_)) => Ok(ActivityLog::default()),
        Err(error) => Err(error),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Verification {
    Ok,
    BadSeq(u64),
    BadAnchor(u64),
}

pub fn verify(dir: &Path, id: &str) -> Result<Verification, LogError> {
    Ok(match activity_log::verify(dir, id)?.status {
        Status::Intact => Verification::Ok,
        Status::Broken { seq, .. } => Verification::BadSeq(seq),
        Status::AnchorsBroken { n, .. } => Verification::BadAnchor(n),
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use chrono::{TimeZone, Utc};
    use roomia_plugin::activity_log::{Entry, Kind, Options, Plugin, Writer, current_path};

    use super::*;

    const ID: &str = "test-plugin";

    fn writer(dir: &Path) -> Writer {
        Writer::open(
            dir,
            Plugin {
                id: ID.into(),
                version: "1.0.0".into(),
                module: "ab".repeat(32),
            },
            Utc.with_ymd_and_hms(2026, 12, 13, 10, 0, 0).unwrap(),
            Options::default(),
        )
        .unwrap()
    }

    #[test]
    fn maps_call_time_outcome_and_network_host() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = writer(dir.path());
        let entry = Entry::new(Kind::Call, "net.fetch")
            .decision(Decision::Allowed)
            .result("204")
            .args("method=GET host=example.org redirect_host=other.org", b"")
            .at(Utc.with_ymd_and_hms(2026, 12, 13, 10, 0, 1).unwrap());
        let row = Row::from(writer.append(entry).unwrap());
        let local = Utc
            .with_ymd_and_hms(2026, 12, 13, 10, 0, 1)
            .unwrap()
            .with_timezone(&Local);
        assert_eq!(row.at, local.format("%Y-%m-%d %H:%M:%S").to_string());
        assert_eq!(row.call, "net.fetch");
        assert_eq!(row.outcome, Outcome::Allowed);
        assert_eq!(row.host.as_deref(), Some("example.org"));

        let entry = Entry::new(Kind::Refuse, "storage.get")
            .decision(Decision::AskedNo)
            .result("denied")
            .args("host=example.org", b"");
        let row = Row::from(writer.append(entry).unwrap());
        assert_eq!(row.outcome, Outcome::Denied);
        assert_eq!(row.host, None);

        let entry = Entry::new(Kind::Call, "settings.get")
            .decision(Decision::Allowed)
            .result("invalid");
        assert_eq!(
            Row::from(writer.append(entry).unwrap()).outcome,
            Outcome::Error
        );
        writer.close().unwrap();
    }

    #[test]
    fn pages_newest_first_in_batches_of_200() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = writer(dir.path());
        let at = Utc.with_ymd_and_hms(2026, 12, 13, 10, 0, 0).unwrap();
        for seq in 1..=405 {
            writer
                .append(Entry::new(Kind::Export, format!("call.{seq}")).at(at))
                .unwrap();
        }
        writer.close().unwrap();

        let mut log = read(dir.path(), ID).unwrap();
        assert!(!log.has_newer());
        for (page, oldest, newest) in [(0, 206, 405), (1, 6, 205), (2, 1, 5)] {
            assert_eq!(log.page_index(), page);
            let calls: Vec<_> = log.page().iter().map(|row| row.call.as_str()).collect();
            let expected: Vec<_> = (oldest..=newest)
                .rev()
                .map(|seq| format!("call.{seq}"))
                .collect();
            assert_eq!(calls, expected);
            assert_eq!(log.has_older(), page < 2);
            log.load_older();
        }
        assert_eq!(log.page_index(), 2);
        assert!(log.has_newer());
        log.load_newer();
        assert_eq!(log.page_index(), 1);
    }

    #[test]
    fn maps_verification_for_clean_and_tampered_records() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = writer(dir.path());
        writer
            .append(Entry::new(Kind::Grant, "grant.settings"))
            .unwrap();
        writer
            .append(Entry::new(Kind::Call, "settings.get"))
            .unwrap();
        writer.close().unwrap();
        assert_eq!(verify(dir.path(), ID).unwrap(), Verification::Ok);

        let path = current_path(dir.path(), ID);
        let contents = fs::read_to_string(&path).unwrap();
        fs::write(&path, contents.replacen("settings.get", "storage.get", 1)).unwrap();
        assert_eq!(verify(dir.path(), ID).unwrap(), Verification::BadSeq(2));
    }
}
