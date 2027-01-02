//! Tampering with the log must break `verify` at the right seq; a clean log must pass.

use std::fs;
use std::path::Path;

use chrono::{DateTime, Duration, TimeZone, Utc};
use roomia_plugin_log::{
    Anchors, Decision, Entry, Filter, Kind, Note, Options, Plugin, Reason, Status, Writer,
    anchors_path, current_path, export, head_path, segments, show, untrusted_time, verify,
    verify_all, verify_export,
};

const ID: &str = "hello";

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 12, 10, 0, 0).unwrap()
}

fn plugin() -> Plugin {
    Plugin {
        id: ID.to_string(),
        version: "0.1.0".to_string(),
        module: "ab".repeat(32),
    }
}

fn entry(i: u64) -> Entry {
    Entry::new(Kind::Call, "net.fetch")
        .decision(Decision::Allowed)
        .args(
            format!("GET example.org /item/{i}"),
            format!("GET https://example.org/item/{i}").as_bytes(),
        )
        .bytes(40, 1000 + i)
        .micros(120)
        .fuel(5000)
        .at(t0() + Duration::seconds(i as i64))
}

fn open(dir: &Path, options: Options) -> Writer {
    Writer::open(dir, plugin(), t0(), options).unwrap()
}

/// A closed log with `n` records.
fn build(dir: &Path, n: u64, options: Options) {
    let mut writer = open(dir, options);
    for i in 1..=n {
        writer.append(entry(i)).unwrap();
    }
    writer.close().unwrap();
}

fn lines(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect()
}

fn write_lines(path: &Path, lines: &[String]) {
    let mut text = lines.join("\n");
    if !lines.is_empty() {
        text.push('\n');
    }
    fs::write(path, text).unwrap();
}

fn broken_at(dir: &Path) -> (u64, Reason) {
    let report = verify(dir, ID).unwrap();
    assert_eq!(report.exit_code(), 1, "{}", report.summary());
    match report.status {
        Status::Broken { seq, reason } => (seq, reason),
        other => panic!("expected a broken chain, got {other:?}"),
    }
}

fn assert_intact(dir: &Path) -> roomia_plugin_log::VerifyReport {
    let report = verify(dir, ID).unwrap();
    assert_eq!(report.status, Status::Intact, "{}", report.summary());
    assert_eq!(report.exit_code(), 0);
    report
}

#[test]
fn clean_log_verifies() {
    let tmp = tempfile::tempdir().unwrap();
    build(tmp.path(), 10, Options::default());
    let report = assert_intact(tmp.path());
    assert_eq!(report.records, 10);
    assert_eq!(report.last.as_ref().unwrap().seq, 10);
    assert_eq!(report.head, report.last);
    assert!(report.notes.is_empty(), "{:?}", report.notes);

    let first: serde_json::Value =
        serde_json::from_str(&lines(&current_path(tmp.path(), ID))[0]).unwrap();
    assert_eq!(first["installed"], "2026-12-12T10:00:00.000Z");
    assert_eq!(first["at"], "2026-12-12T10:00:01.000Z");
    let keys: Vec<&str> = first
        .as_object()
        .unwrap()
        .keys()
        .map(|k| k.as_str())
        .collect();
    assert!(keys.contains(&"hash") && keys.contains(&"prev"));
}

#[test]
fn empty_log_verifies_and_missing_log_is_not_found() {
    let tmp = tempfile::tempdir().unwrap();
    assert_eq!(verify(tmp.path(), ID).unwrap_err().exit_code(), 2);
    open(tmp.path(), Options::default()).close().unwrap();
    let report = assert_intact(tmp.path());
    assert_eq!(report.records, 0);
}

#[test]
fn edited_record_names_its_seq() {
    for (target, from, to) in [
        (5usize, "/item/5\"", "/item/6\""),
        (7, "\"bytes_out\":1007", "\"bytes_out\":7"),
        (1, "\"decision\":\"allowed\"", "\"decision\":\"denied\""),
        (10, "\"result\":\"ok\"", "\"result\":\"timeout\""),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        build(tmp.path(), 10, Options::default());
        let path = current_path(tmp.path(), ID);
        let mut all = lines(&path);
        let before = all[target - 1].clone();
        all[target - 1] = before.replacen(from, to, 1);
        assert_ne!(all[target - 1], before, "edit {from} did not apply");
        write_lines(&path, &all);
        assert_eq!(
            broken_at(tmp.path()),
            (target as u64, Reason::HashMismatch),
            "edit {from}"
        );
    }
}

#[test]
fn edited_hash_or_prev_names_its_seq() {
    let tmp = tempfile::tempdir().unwrap();
    build(tmp.path(), 10, Options::default());
    let path = current_path(tmp.path(), ID);
    let mut all = lines(&path);
    let mut record: serde_json::Value = serde_json::from_str(&all[3]).unwrap();
    record["hash"] = serde_json::Value::String("0".repeat(64));
    all[3] = serde_json::to_string(&record).unwrap();
    write_lines(&path, &all);
    assert_eq!(broken_at(tmp.path()), (4, Reason::HashMismatch));

    let tmp = tempfile::tempdir().unwrap();
    build(tmp.path(), 10, Options::default());
    let path = current_path(tmp.path(), ID);
    let mut all = lines(&path);
    let mut record: serde_json::Value = serde_json::from_str(&all[5]).unwrap();
    record["prev"] = serde_json::Value::String("1".repeat(64));
    all[5] = serde_json::to_string(&record).unwrap();
    write_lines(&path, &all);
    assert_eq!(broken_at(tmp.path()), (6, Reason::PrevMismatch));

    // Garbage in place of a record.
    let tmp = tempfile::tempdir().unwrap();
    build(tmp.path(), 10, Options::default());
    let path = current_path(tmp.path(), ID);
    let mut all = lines(&path);
    all[2] = "not json".to_string();
    write_lines(&path, &all);
    let (seq, reason) = broken_at(tmp.path());
    assert_eq!(seq, 3);
    assert!(matches!(reason, Reason::Malformed(_)), "{reason:?}");
}

#[test]
fn deleted_record_names_its_seq() {
    for target in [1usize, 5, 9, 10] {
        let tmp = tempfile::tempdir().unwrap();
        build(tmp.path(), 10, Options::default());
        let path = current_path(tmp.path(), ID);
        let mut all = lines(&path);
        all.remove(target - 1);
        write_lines(&path, &all);
        let (seq, reason) = broken_at(tmp.path());
        assert_eq!(seq, target as u64, "delete {target}: {reason}");
        if target < 10 {
            assert_eq!(
                reason,
                Reason::SeqGap {
                    found: target as u64 + 1
                }
            );
        } else {
            assert_eq!(reason, Reason::Truncated { head_seq: 10 });
        }
    }
}

#[test]
fn reordered_records_name_the_first_seq_out_of_place() {
    for (a, b) in [(4usize, 5usize), (1, 2), (3, 8), (9, 10)] {
        let tmp = tempfile::tempdir().unwrap();
        build(tmp.path(), 10, Options::default());
        let path = current_path(tmp.path(), ID);
        let mut all = lines(&path);
        all.swap(a - 1, b - 1);
        write_lines(&path, &all);
        assert_eq!(
            broken_at(tmp.path()),
            (a as u64, Reason::SeqGap { found: b as u64 }),
            "swap {a} and {b}"
        );
    }
}

#[test]
fn truncated_log_names_the_first_missing_seq() {
    // Whole lines cut off: the head still names seq 10.
    let tmp = tempfile::tempdir().unwrap();
    build(tmp.path(), 10, Options::default());
    let path = current_path(tmp.path(), ID);
    let all = lines(&path);
    write_lines(&path, &all[..7]);
    assert_eq!(
        broken_at(tmp.path()),
        (8, Reason::Truncated { head_seq: 10 })
    );

    // Cut in the middle of record 8: not a crash, since the head covers it.
    let tmp = tempfile::tempdir().unwrap();
    build(tmp.path(), 10, Options::default());
    let path = current_path(tmp.path(), ID);
    let bytes = fs::read(&path).unwrap();
    let start_of_8: usize = lines(&path)[..7].iter().map(|l| l.len() + 1).sum();
    fs::write(&path, &bytes[..start_of_8 + 20]).unwrap();
    assert_eq!(
        broken_at(tmp.path()),
        (8, Reason::Truncated { head_seq: 10 })
    );

    // Emptied file.
    let tmp = tempfile::tempdir().unwrap();
    build(tmp.path(), 10, Options::default());
    fs::write(current_path(tmp.path(), ID), b"").unwrap();
    assert_eq!(
        broken_at(tmp.path()),
        (1, Reason::Truncated { head_seq: 10 })
    );

    // Deleted head.
    let tmp = tempfile::tempdir().unwrap();
    build(tmp.path(), 10, Options::default());
    let path = current_path(tmp.path(), ID);
    let all = lines(&path);
    write_lines(&path, &all[..6]);
    fs::remove_file(head_path(tmp.path(), ID)).unwrap();
    assert_eq!(broken_at(tmp.path()), (7, Reason::HeadMissing));
}

#[test]
fn truncation_with_a_rewritten_head_is_caught_by_the_anchors() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let mut anchors = Anchors::open(dir).unwrap();
    let mut writer = open(dir, Options::default());
    for i in 1..=10 {
        writer.append(entry(i)).unwrap();
    }
    let anchor = writer
        .anchor(&mut anchors, t0() + Duration::seconds(11))
        .unwrap()
        .unwrap();
    assert_eq!((anchor.n, anchor.seq), (1, 10));
    assert_eq!(writer.last_seq(), 11, "an anchor record follows the anchor");
    writer.close().unwrap();
    let report = assert_intact(dir);
    assert_eq!(report.anchors, 1);

    // Cut to 7 records and forge a matching head: only the anchor still knows seq 10.
    let path = current_path(dir, ID);
    let all = lines(&path);
    write_lines(&path, &all[..7]);
    let seventh: serde_json::Value = serde_json::from_str(&all[6]).unwrap();
    fs::write(
        head_path(dir, ID),
        format!("{{\"seq\":7,\"hash\":{}}}\n", seventh["hash"]),
    )
    .unwrap();
    assert_eq!(
        broken_at(dir),
        (8, Reason::AnchorPastEnd { n: 1, anchored: 10 })
    );
}

#[test]
fn edited_anchor_file_is_reported() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let mut anchors = Anchors::open(dir).unwrap();
    let mut writer = open(dir, Options::default());
    for i in 1..=4 {
        writer.append(entry(i)).unwrap();
    }
    writer.anchor(&mut anchors, t0()).unwrap();
    writer.append(entry(5)).unwrap();
    writer.anchor(&mut anchors, t0()).unwrap();
    writer.close().unwrap();
    assert_intact(dir);

    let path = dir.join("anchors.jsonl");
    let text = fs::read_to_string(&path)
        .unwrap()
        .replacen("\"seq\":4", "\"seq\":3", 1);
    fs::write(&path, text).unwrap();
    let report = verify(dir, ID).unwrap();
    assert_eq!(report.exit_code(), 1);
    assert_eq!(
        report.status,
        Status::AnchorsBroken {
            n: 1,
            reason: Reason::HashMismatch
        }
    );
}

#[test]
fn rotation_keeps_the_chain_verifiable_across_files() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let options = Options {
        max_segment_bytes: 2_000,
        ..Options::default()
    };
    build(dir, 40, options.clone());
    let segs = segments(dir, ID).unwrap();
    assert!(segs.len() >= 3, "{segs:?}");
    for seg in &segs {
        assert!(
            fs::metadata(seg).unwrap().len() <= 2_000,
            "{}",
            seg.display()
        );
    }
    let report = assert_intact(dir);
    assert_eq!(report.records, 40);
    assert_eq!(report.segments, segs);

    // A reopened writer continues the chain in the current segment and rotates again.
    let mut writer = open(dir, options.clone());
    assert!(writer.recovery().is_none());
    for i in 41..=60 {
        writer.append(entry(i)).unwrap();
    }
    writer.close().unwrap();
    let report = assert_intact(dir);
    assert_eq!(report.records, 60);
    let segs = segments(dir, ID).unwrap();

    // Each rotated segment starts where the one before stopped.
    let mut prev_last = None;
    for seg in &segs {
        let seg_lines = lines(seg);
        let first: serde_json::Value = serde_json::from_str(&seg_lines[0]).unwrap();
        if let Some(prev) = prev_last {
            assert_eq!(first["prev"], prev);
        }
        let last: serde_json::Value = serde_json::from_str(seg_lines.last().unwrap()).unwrap();
        prev_last = Some(last["hash"].clone());
    }

    // Deleting the first record of the second segment names that seq.
    let first_of_second = {
        let v: serde_json::Value = serde_json::from_str(&lines(&segs[1])[0]).unwrap();
        v["seq"].as_u64().unwrap()
    };
    let saved = fs::read(&segs[1]).unwrap();
    let mut second = lines(&segs[1]);
    second.remove(0);
    write_lines(&segs[1], &second);
    assert_eq!(
        broken_at(dir),
        (
            first_of_second,
            Reason::SeqGap {
                found: first_of_second + 1
            }
        )
    );
    fs::write(&segs[1], &saved).unwrap();
    assert_intact(dir);

    // Deleting a whole rotated segment names its first seq.
    fs::remove_file(&segs[1]).unwrap();
    let (seq, reason) = broken_at(dir);
    assert_eq!(seq, first_of_second, "{reason}");
    fs::write(&segs[1], &saved).unwrap();

    // Deleting the oldest segment names seq 1.
    fs::remove_file(&segs[0]).unwrap();
    let (seq, _) = broken_at(dir);
    assert_eq!(seq, 1);
}

#[test]
fn crash_leaves_a_valid_prefix_and_is_reported_as_lost() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let mut writer = open(dir, Options::default());
    for i in 1..=5 {
        writer.append(entry(i)).unwrap();
    }
    writer.flush().unwrap();
    // Buffered and never flushed: lost in the crash.
    writer.append(entry(6)).unwrap();
    std::mem::forget(writer);
    // A write torn by the crash.
    let path = current_path(dir, ID);
    let mut bytes = fs::read(&path).unwrap();
    bytes.extend_from_slice(b"{\"seq\":6,\"at\":\"2026-12");
    fs::write(&path, &bytes).unwrap();

    let report = assert_intact(dir);
    assert_eq!(report.records, 5);
    assert!(
        matches!(report.notes[0], Note::TornTail { after_seq: 5, .. }),
        "{:?}",
        report.notes
    );

    let mut writer = open(dir, Options::default());
    let recovery = writer.recovery().cloned().expect("unclean exit seen");
    assert_eq!(recovery.last_seq, 5);
    assert_eq!(recovery.record_seq, 6);
    assert!(recovery.torn_bytes > 0);
    writer.append(entry(7)).unwrap();
    writer.close().unwrap();
    let report = assert_intact(dir);
    assert_eq!(report.records, 7);
    assert!(report.notes.contains(&Note::UncleanExit { seq: 6 }));

    // A clean close leaves no recovery for the next open.
    let writer = open(dir, Options::default());
    assert!(writer.recovery().is_none());
    writer.close().unwrap();
}

#[test]
fn writer_refuses_a_cut_log() {
    let tmp = tempfile::tempdir().unwrap();
    build(tmp.path(), 10, Options::default());
    let path = current_path(tmp.path(), ID);
    let all = lines(&path);
    write_lines(&path, &all[..4]);
    let err = Writer::open(tmp.path(), plugin(), t0(), Options::default())
        .err()
        .expect("cut log refused");
    assert_eq!(err.exit_code(), 1);
    assert!(err.to_string().contains("seq 5"), "{err}");
}

#[test]
fn export_round_trips_and_detects_tampering() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("log");
    let options = Options {
        max_segment_bytes: 1_500,
        ..Options::default()
    };
    build(&dir, 20, options);
    let dest = tmp.path().join("out.jsonl");
    let exported = export(&dir, ID, &dest).unwrap();
    assert_eq!(exported.lines, 20);
    assert!(exported.report.is_intact());
    let report = verify_export(&dest, ID).unwrap();
    assert!(report.is_intact(), "{}", report.summary());
    assert_eq!(report.records, 20);

    let mut all = lines(&dest);
    all.swap(11, 12);
    write_lines(&dest, &all);
    let report = verify_export(&dest, ID).unwrap();
    assert_eq!(report.first_bad_seq(), Some(12));
}

#[test]
fn show_filters_by_time_and_call() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let mut writer = open(dir, Options::default());
    for i in 1..=6 {
        writer.append(entry(i)).unwrap();
    }
    writer
        .append(Entry::new(Kind::Grant, "grant.net").at(t0() + Duration::seconds(7)))
        .unwrap();
    writer.close().unwrap();

    let all = show(dir, ID, &Filter::default()).unwrap();
    assert_eq!(all.records.len(), 7);
    let since = Filter {
        since: Some(t0() + Duration::seconds(5)),
        call: None,
    };
    assert_eq!(show(dir, ID, &since).unwrap().records.len(), 3);
    let net = Filter {
        since: None,
        call: Some("net".to_string()),
    };
    assert_eq!(show(dir, ID, &net).unwrap().records.len(), 6);
    let exact = Filter {
        since: None,
        call: Some("net.fetch".to_string()),
    };
    assert_eq!(show(dir, ID, &exact).unwrap().records.len(), 6);
    let line = roomia_plugin_log::format_record(&all.records[0]);
    assert!(line.contains("call net.fetch allowed ok"), "{line}");
}

#[test]
fn verify_all_reports_every_plugin_and_one_whose_files_are_gone() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    for id in ["edited", "erased", "fine"] {
        let plugin = Plugin {
            id: id.into(),
            ..plugin()
        };
        let mut writer = Writer::open(dir, plugin, t0(), Options::default()).unwrap();
        for i in 1..=3 {
            writer.append(entry(i)).unwrap();
        }
        let mut anchors = Anchors::open(dir).unwrap();
        writer.anchor(&mut anchors, t0()).unwrap();
        writer.close().unwrap();
    }
    let path = current_path(dir, "edited");
    let mut all = lines(&path);
    all[1] = all[1].replace("ok", "no");
    write_lines(&path, &all);
    fs::remove_file(current_path(dir, "erased")).unwrap();
    fs::remove_file(head_path(dir, "erased")).unwrap();

    let bad: Vec<_> = verify_all(dir)
        .unwrap()
        .into_iter()
        .map(|(id, report)| (id, report.unwrap().first_bad_seq()))
        .collect();
    assert_eq!(
        bad,
        [
            ("edited".to_string(), Some(2)),
            ("erased".to_string(), Some(1)),
            ("fine".to_string(), None),
        ]
    );
}

#[test]
fn anchor_is_due_after_the_count() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let mut anchors = Anchors::open(dir).unwrap();
    let mut writer = open(
        dir,
        Options {
            anchor_every: 5,
            ..Options::default()
        },
    );
    let mut made = 0;
    for i in 1..=12 {
        writer.append(entry(i)).unwrap();
        if writer
            .maybe_anchor(&mut anchors, Utc::now())
            .unwrap()
            .is_some()
        {
            made += 1;
        }
    }
    writer.close().unwrap();
    assert_eq!(made, 2);
    let report = assert_intact(dir);
    assert_eq!(report.anchors, 2);

    // A new Anchors instance picks the chain up where it stopped.
    let mut anchors = Anchors::open(dir).unwrap();
    assert!(anchors.last_for(ID).is_some());
    let mut writer = open(dir, Options::default());
    writer.append(entry(13)).unwrap();
    let anchor = writer.anchor(&mut anchors, t0()).unwrap().unwrap();
    assert_eq!(anchor.n, 3);
    writer.close().unwrap();
    assert_eq!(assert_intact(dir).anchors, 3);
}

#[test]
fn a_log_that_rotates_while_it_is_read_verifies_and_exports_whole() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("log");
    let options = Options {
        max_segment_bytes: 1_500,
        flush_interval: std::time::Duration::ZERO,
        ..Options::default()
    };
    let mut writer = open(&dir, options);
    writer.append(entry(1)).unwrap();
    let running = std::thread::spawn(move || {
        for i in 2..=150 {
            writer.append(entry(i)).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        writer.close().unwrap();
    });
    let mut n = 0;
    while !running.is_finished() {
        n += 1;
        assert_intact(&dir);
        let dest = tmp.path().join(format!("{n}.jsonl"));
        let exported = export(&dir, ID, &dest).unwrap();
        assert_eq!(exported.lines, exported.report.records);
        assert!(verify_export(&dest, ID).unwrap().is_intact());
    }
    running.join().unwrap();
    assert_eq!(assert_intact(&dir).records, 150);
}

#[test]
fn an_export_leaves_out_what_a_power_cut_damaged() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("log");
    let mut writer = open(&dir, Options::default());
    writer.append(entry(1)).unwrap();
    writer.flush().unwrap();
    let head = fs::read(head_path(&dir, ID)).unwrap();
    writer.append(entry(2)).unwrap();
    writer.close().unwrap();
    // The head is written last. The line after the one it names is whole but not what was written.
    fs::write(head_path(&dir, ID), head).unwrap();
    let path = current_path(&dir, ID);
    let mut log = fs::read(&path).unwrap();
    let whole = log.len();
    log[whole - 40..whole - 20].fill(0);
    for torn in [&b""[..], b"{\"seq\":3"] {
        fs::write(&path, [&log[..], torn].concat()).unwrap();
        let dest = tmp.path().join(format!("{}.jsonl", torn.len()));
        let exported = export(&dir, ID, &dest).unwrap();
        assert!(exported.report.is_intact());
        assert_eq!((exported.lines, exported.report.records), (1, 1));
        assert!(verify_export(&dest, ID).unwrap().is_intact());
    }
}

#[test]
fn verify_all_reports_broken_anchors_that_name_no_plugin() {
    let tmp = tempfile::tempdir().unwrap();
    assert!(verify_all(tmp.path()).unwrap().is_empty());
    fs::write(anchors_path(tmp.path()), "garbage\n").unwrap();
    let checked = verify_all(tmp.path()).unwrap();
    assert_eq!(checked[0].0, "anchors");
    assert_eq!(checked[0].1.as_ref().unwrap().exit_code(), 1);
}

#[test]
fn a_rewritten_chain_shows_against_the_old_head_and_the_old_anchors() {
    let tmp = tempfile::tempdir().unwrap();
    let write = |name: &str, first: u64| {
        let dir = tmp.path().join(name);
        let mut writer = open(&dir, Options::default());
        for i in [first, 2, 3] {
            writer.append(entry(i)).unwrap();
        }
        let mut anchors = Anchors::open(&dir).unwrap();
        writer.anchor(&mut anchors, t0()).unwrap();
        writer.close().unwrap();
        dir
    };
    let dir = write("log", 1);
    // The same number of records, each with a correct hash, but another first one.
    let forged = write("forged", 9);
    assert_intact(&forged);
    fs::copy(current_path(&forged, ID), current_path(&dir, ID)).unwrap();
    // The anchor stands before the head, and names the first seq that does not fit.
    assert_eq!(broken_at(&dir), (3, Reason::AnchorMismatch { n: 1 }));
    fs::remove_file(anchors_path(&dir)).unwrap();
    assert_eq!(broken_at(&dir), (4, Reason::HeadMismatch));
    fs::copy(head_path(&forged, ID), head_path(&dir, ID)).unwrap();
    assert_intact(&dir);
}

#[test]
fn a_writer_that_never_closed_is_reported_even_with_nothing_lost() {
    let tmp = tempfile::tempdir().unwrap();
    let mut writer = open(tmp.path(), Options::default());
    writer.append(entry(1)).unwrap();
    writer.flush().unwrap();
    std::mem::forget(writer);
    let writer = open(tmp.path(), Options::default());
    let recovery = writer.recovery().cloned().expect("unclean exit seen");
    assert_eq!((recovery.torn_bytes, recovery.last_seq), (0, 1));
}

#[test]
fn a_clock_jump_is_logged_also_when_its_flag_cannot_be_written() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let mut writer = open(dir, Options::default());
    let tomorrow = Utc::now() + Duration::days(1);
    writer.append(entry(1).at(tomorrow)).unwrap();
    writer.close().unwrap();
    let flag = dir.join(format!("{ID}.clock"));
    fs::create_dir(&flag).unwrap();
    let mut writer = open(dir, Options::default());
    writer.append(Entry::new(Kind::Call, "net.fetch")).unwrap();
    writer.flush().unwrap();
    fs::remove_dir(&flag).unwrap();
    assert!(!untrusted_time(dir, ID));
    writer.flush().unwrap();
    assert!(untrusted_time(dir, ID));
    writer.close().unwrap();
    let report = verify(dir, ID).unwrap();
    assert!(report.is_intact());
    assert!(matches!(
        report.notes[..],
        [Note::UntrustedTime { seq: 2, .. }]
    ));
}
