//! `roomia plugin log` on logs written by the library.
#![cfg(unix)]

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

use chrono::Utc;
use roomia_plugin::activity_log::{Entry, Kind, Options, Plugin, Writer};

const LOG: &str = "state/roomia/plugins/log";

fn write(root: &Path, id: &str, results: &[&str]) {
    let plugin = Plugin {
        id: id.into(),
        version: "0.1.0".into(),
        module: "0".repeat(64),
    };
    let mut writer = Writer::open(&root.join(LOG), plugin, Utc::now(), Options::default()).unwrap();
    for result in results {
        writer
            .append(Entry::new(Kind::Call, "net.fetch").result(*result))
            .unwrap();
    }
    writer.close().unwrap();
}

fn log(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_roomia"))
        .current_dir(root)
        .env_clear()
        .env("HOME", root)
        .env("XDG_STATE_HOME", root.join("state"))
        .args(["plugin", "log"])
        .args(args)
        .output()
        .unwrap()
}

fn text(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

#[test]
fn verify_all_names_each_plugin_and_fails_when_one_log_is_broken() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let none = log(root, &["verify", "--all"]);
    assert!(none.status.success());
    assert_eq!(text(&none), "No activity logs.\n");

    write(root, "first", &["ok", "ok"]);
    write(root, "second", &["ok"]);
    let clean = log(root, &["verify", "--all"]);
    assert!(clean.status.success());
    assert_eq!(
        text(&clean),
        "first: OK: 2 records.\nsecond: OK: 1 records.\n"
    );

    let path = root.join(LOG).join("first.jsonl");
    let edited = fs::read_to_string(&path)
        .unwrap()
        .replacen("\"ok\"", "\"no\"", 1);
    fs::write(&path, edited).unwrap();
    let broken = log(root, &["verify", "--all"]);
    assert_eq!(broken.status.code(), Some(1));
    assert!(text(&broken).starts_with("first: Broken at seq 1: "));
    assert!(text(&broken).ends_with("second: OK: 1 records.\n"));
}

#[test]
fn text_from_the_log_never_drives_the_terminal() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    write(root, "hello", &["\u{1b}]0;x\u{7} \u{9b}31m \u{7f}"]);
    for args in [&["show", "hello"][..], &["show", "hello", "--json"]] {
        let shown = text(&log(root, args));
        assert!(!shown.trim_end().chars().any(char::is_control), "{shown:?}");
    }
    let json = text(&log(root, &["show", "hello", "--json"]));
    let record: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(record["result"], "\u{1b}]0;x\u{7} \u{9b}31m \u{7f}");

    let path = root.join(LOG).join("hello.jsonl");
    fs::write(&path, "{\"\u{9b}31m\":1}\n").unwrap();
    let broken = log(root, &["verify", "hello"]);
    assert_eq!(broken.status.code(), Some(1));
    assert!(!text(&broken).trim_end().chars().any(char::is_control));
}

#[test]
fn export_copies_the_log_once_and_reports_its_check() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    write(root, "hello", &["ok", "ok"]);
    let exported = log(root, &["export", "hello", "copy.jsonl"]);
    assert!(exported.status.success());
    assert_eq!(text(&exported), "copy.jsonl: 2 records.\nOK: 2 records.\n");
    assert_eq!(
        fs::read(root.join("copy.jsonl")).unwrap(),
        fs::read(root.join(LOG).join("hello.jsonl")).unwrap()
    );
    let again = log(root, &["export", "hello", "copy.jsonl"]);
    assert_eq!(again.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&again.stderr).contains("already exists"));
}
