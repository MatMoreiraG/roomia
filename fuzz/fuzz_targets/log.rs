#![no_main]

use std::{fs, path::Path};

use libfuzzer_sys::fuzz_target;
use roomia_plugin_log::{
    Entry, Filter, Head, Kind, Note, Options, Plugin, Record, Writer, anchors_path, current_path,
    export, genesis, head_path, show, verify, verify_export,
};

const ID: &str = "hello";

/// Give every line that is a record the hashes it should have. The fuzzer cannot guess them, and
/// without them it would never get past the first line.
fn chained(log: &[u8]) -> (Vec<u8>, Option<Head>) {
    let mut out = Vec::new();
    let mut last: Option<Head> = None;
    for line in log.split_inclusive(|&b| b == b'\n') {
        let Ok(mut record) = serde_json::from_slice::<Record>(line) else {
            out.extend_from_slice(line);
            continue;
        };
        record.prev = match &last {
            Some(head) => head.hash.clone(),
            None => genesis(ID, record.installed.as_deref().unwrap_or("")),
        };
        record.hash = record.compute_hash().unwrap();
        out.extend_from_slice(record.to_line().as_bytes());
        last = Some(Head {
            seq: record.seq,
            hash: record.hash,
        });
    }
    (out, last)
}

fn check(dir: &Path) {
    let _ = show(dir, ID, &Filter::default());
    let Ok(report) = verify(dir, ID) else { return };
    let copy = dir.join("copy");
    let exported = export(dir, ID, &copy).unwrap();
    assert_eq!(exported.report, report);
    if !report.is_intact() {
        return;
    }
    // An intact log shows and exports every record, and a new session can go on with it.
    let shown = show(dir, ID, &Filter::default()).unwrap();
    let damaged = report
        .notes
        .iter()
        .any(|n| matches!(n, Note::TornTail { .. }));
    // `show` does not verify, so it also lists a readable line of a tail damaged by a power cut.
    assert!(damaged || shown.records.len() as u64 == report.records);
    assert!(shown.records.len() as u64 >= report.records);
    if report.records > 0 {
        assert!(verify_export(&copy, ID).unwrap().is_intact());
    }
    let plugin = Plugin {
        id: ID.into(),
        version: "1.0.0".into(),
        module: "0".repeat(64),
    };
    let mut writer = Writer::open(dir, plugin, Default::default(), Options::default()).unwrap();
    writer
        .append(Entry::new(Kind::Load, "runtime.load"))
        .unwrap();
    writer.close().unwrap();
    let after = verify(dir, ID).unwrap();
    assert!(after.is_intact(), "{}", after.summary());
    assert!(after.records > report.records);
}

// The input is the log, the head and the anchors, each after a line with only `=`.
fuzz_target!(|bytes: &[u8]| {
    let mut files = [Vec::new(), Vec::new(), Vec::new()];
    let mut n = 0;
    for line in bytes.split_inclusive(|&b| b == b'\n') {
        if line == b"=\n" && n < 2 {
            n += 1;
        } else {
            files[n].extend_from_slice(line);
        }
    }
    let [log, mut head, anchors] = files;
    let (log, last) = chained(&log);
    if head.is_empty()
        && let Some(last) = last
    {
        head = serde_json::to_vec(&last).unwrap();
    }
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    fs::write(current_path(dir, ID), log).unwrap();
    fs::write(head_path(dir, ID), head).unwrap();
    if !anchors.is_empty() {
        fs::write(anchors_path(dir), anchors).unwrap();
    }
    check(dir);
});
