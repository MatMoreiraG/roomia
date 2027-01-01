//! `roomia plugin log` on logs written by the library.
#![cfg(unix)]

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

use chrono::Utc;
use roomia_plugin::activity_log::{Entry, Kind, Options, Plugin, Writer, accept_times};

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
    roomia(root, &[&["log"], args].concat())
}

fn roomia(root: &Path, args: &[&str]) -> Output {
    command(root, args).output().unwrap()
}

fn command(root: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_roomia"));
    command
        .current_dir(root)
        .env_clear()
        .env("HOME", root)
        .env("XDG_STATE_HOME", root.join("state"))
        .arg("plugin")
        .args(args);
    command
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

    // A pipe is not read, which could wait forever, and does not hide the broken log.
    fs::remove_file(root.join(LOG).join("second.jsonl")).unwrap();
    let pipe = root.join(LOG).join("second.jsonl");
    assert!(
        Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .unwrap()
            .success()
    );
    let both = log(root, &["verify", "--all"]);
    assert_eq!(both.status.code(), Some(1));
    assert!(text(&both).starts_with("first: Broken at seq 1: "));
    assert!(String::from_utf8_lossy(&both.stderr).starts_with("second: "));
    assert_eq!(log(root, &["verify", "second"]).status.code(), Some(2));
}

fn redraws(text: &str) -> bool {
    text.trim_end()
        .chars()
        .any(|c| c.is_control() || c == '\u{202e}')
}

#[test]
fn text_from_the_log_never_drives_the_terminal() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    write(root, "hello", &["\u{1b}]0;x\u{7} \u{9b}31m \u{7f}\u{202e}"]);
    for args in [&["show", "hello"][..], &["show", "hello", "--json"]] {
        let shown = text(&log(root, args));
        assert!(shown.contains("net.fetch"));
        assert!(!redraws(&shown), "{shown:?}");
    }
    let json = text(&log(root, &["show", "hello", "--json"]));
    let record: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(record["result"], "\u{1b}]0;x\u{7} \u{9b}31m \u{7f}\u{202e}");

    let path = root.join(LOG).join("hello.jsonl");
    fs::write(&path, "{\"\u{9b}31m\":1}\n").unwrap();
    let broken = log(root, &["verify", "hello"]);
    assert_eq!(broken.status.code(), Some(1));
    assert!(!redraws(&text(&broken)));
}

#[test]
fn a_clock_jump_warns_until_a_person_accepts_it() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let data = if cfg!(target_os = "macos") {
        "Library/Application Support"
    } else {
        ".local/share"
    };
    let version = root.join(data).join("roomia/plugins/hello/0.1.0");
    fs::create_dir_all(&version).unwrap();
    let hello = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/plugins/hello");
    fs::copy(hello.join("manifest.toml"), version.join("manifest.toml")).unwrap();
    let list = || {
        let listed = roomia(root, &["list"]);
        assert_eq!(text(&listed), "hello\t0.1.0\t\"Hello\"\n", "{listed:?}");
        String::from_utf8(listed.stderr).unwrap()
    };
    let plugin = || Plugin {
        id: "hello".into(),
        version: "0.1.0".into(),
        module: "0".repeat(64),
    };
    let dir = root.join(LOG);
    let open = || Writer::open(&dir, plugin(), Utc::now(), Options::default()).unwrap();
    let mut writer = open();
    let tomorrow = Utc::now() + chrono::Duration::days(1);
    let call = Entry::new(Kind::Call, "net.fetch");
    writer.append(call.clone().at(tomorrow)).unwrap();
    writer.close().unwrap();
    assert_eq!(list(), "");

    let mut writer = open();
    writer.append(call).unwrap();
    writer.close().unwrap();
    assert!(list().starts_with("plugin hello: the computer's clock jumped"));
    // The mark is part of an unbroken chain.
    let checked = log(root, &["verify", "hello"]);
    assert!(checked.status.success());
    assert!(
        text(&checked).starts_with("Note: untrusted time: the clock jumped at seq 2 (expected=")
    );
    assert!(text(&checked).ends_with("OK: 3 records.\n"));

    for args in [
        &["log", "accept-time", "hello"][..],
        &["grant", "hello", "timer"],
        &["revoke", "hello", "--all"],
        &["install", "hello"],
    ] {
        let refused = roomia(root, args);
        let error = String::from_utf8(refused.stderr).unwrap();
        assert!(
            error.contains("a person at their own terminal"),
            "{args:?}: {error}"
        );
        assert_eq!(refused.status.code(), Some(1));
    }
    let refused = Command::new(env!("CARGO_BIN_EXE_roomia"))
        .current_dir(root)
        .env_clear()
        .env("HOME", root)
        .env("ROOMIA_LEADER", "x")
        .args(["plugin", "remove", "hello", "--yes"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&refused.stderr).starts_with("Only the user can do this."));
    assert!(!list().is_empty());
    assert!(accept_times(&dir, "hello").unwrap());
    assert_eq!(list(), "");
    assert!(text(&log(root, &["verify", "hello"])).contains("untrusted time"));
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
    // An existing file or link stays as it is.
    std::os::unix::fs::symlink("target", root.join("link.jsonl")).unwrap();
    for file in ["copy.jsonl", "link.jsonl"] {
        let refused = log(root, &["export", "hello", file]);
        assert_eq!(refused.status.code(), Some(2));
    }
    assert!(!root.join("target").exists());

    // A broken log is still exported, as evidence.
    let path = root.join(LOG).join("hello.jsonl");
    let edited = fs::read_to_string(&path)
        .unwrap()
        .replacen("\"ok\"", "\"no\"", 1);
    fs::write(&path, &edited).unwrap();
    let broken = log(root, &["export", "hello", "evidence.jsonl"]);
    assert_eq!(broken.status.code(), Some(1));
    assert_eq!(
        fs::read_to_string(root.join("evidence.jsonl")).unwrap(),
        edited
    );
}

#[test]
fn a_log_whose_records_are_gone_is_not_shown_as_an_empty_one() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    write(root, "hello", &["ok"]);
    fs::remove_file(root.join(LOG).join("hello.jsonl")).unwrap();
    let shown = log(root, &["show", "hello"]);
    assert_eq!(shown.status.code(), Some(1));
    let error = String::from_utf8(shown.stderr).unwrap();
    assert!(error.contains("log broken at seq 1"), "{error}");
}

/// 1 says that a log is broken. A result that could not be printed is not that, nor a success.
#[cfg(target_os = "linux")]
#[test]
fn a_result_that_cannot_be_printed_is_an_error_of_its_own() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    write(root, "hello", &["ok"]);
    for args in [
        &["log", "verify", "hello"][..],
        &["log", "verify", "--all"],
        &["log", "export", "hello", "copy.jsonl"],
    ] {
        let full = fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .unwrap();
        let output = command(root, args).stdout(full).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(error.starts_with("could not print the result"), "{error}");
    }
}
