//! `roomia inbox` and `roomia inbox --clear`: dropping stale events moves the leader cursor.

use std::{fs, process::Command};

use anyhow::{Result, ensure};
use roomia_core::{
    TestStateHome,
    events::{self, Event, Kind},
    leader_mail,
    room::Room,
};
use serde_json::{Value, json};

fn roomia(root: &std::path::Path, room: &Room, args: &[&str]) -> Result<String> {
    let output = Command::new(env!("CARGO_BIN_EXE_roomia"))
        .arg("--room")
        .arg(room.path())
        .args(args)
        .env_clear()
        .env("HOME", root.join("home"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env("PATH", root.join("bin"))
        .output()?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?)
}

fn event(key: &str) -> Event {
    Event {
        seq: 0,
        at: chrono::Utc::now(),
        kind: Kind::Finished,
        key: key.into(),
        job: None,
        finished: None,
        agent: None,
        chair: None,
        status: None,
        line: format!("line {key}"),
        text: None,
    }
}

#[test]
fn inbox_clear_drops_the_unread_events() -> Result<()> {
    let root = tempfile::tempdir()?;
    let _state = TestStateHome::set(root.path().join("state"));
    let project = root.path().join("project");
    fs::create_dir(&project)?;
    let room = Room::init_with_workspace(project.join(".roomia"), Some(&project))?;
    events::append(room.path(), (0..25).map(|n| event(&format!("k{n}"))))?;

    let listing = roomia(root.path(), &room, &["inbox"])?;
    assert!(listing.starts_with("25 unread"), "{listing}");
    assert_eq!(listing.lines().filter(|l| l.contains("line k")).count(), 20);
    // Listing leaves the cursor alone.
    assert_eq!(events::cursor(room.path()), 0);

    let cleared = roomia(root.path(), &room, &["inbox", "--clear"])?;
    assert_eq!(cleared.trim(), "dropped 25 events");
    assert_eq!(events::cursor(room.path()), 25);
    assert!(events::unread(room.path()).is_empty());
    assert!(roomia(root.path(), &room, &["inbox"])?.starts_with("0 unread"));
    Ok(())
}

#[test]
fn mail_status_reports_watermarks_without_marking_read() -> Result<()> {
    let root = tempfile::tempdir()?;
    let _state = TestStateHome::set(root.path().join("state"));
    let project = root.path().join("project");
    fs::create_dir(&project)?;
    let room = Room::init_with_workspace(project.join(".roomia"), Some(&project))?;

    let empty = roomia(root.path(), &room, &["mail", "status"])?;
    assert_eq!(empty, "unread: none\nacknowledged: 0\n");
    let empty_json: Value =
        serde_json::from_str(&roomia(root.path(), &room, &["mail", "status", "--json"])?)?;
    assert_eq!(empty_json, json!({"unread": null, "acknowledged": 0}));
    assert!(!leader_mail::dir(room.path()).exists());

    events::append(room.path(), [event("a")])?;
    events::append(room.path(), [event("b")])?;

    let pending = roomia(root.path(), &room, &["mail", "status"])?;
    assert_eq!(pending, "unread: 2\nacknowledged: 0\n");
    let pending_json: Value =
        serde_json::from_str(&roomia(root.path(), &room, &["mail", "status", "--json"])?)?;
    assert_eq!(pending_json, json!({"unread": 2, "acknowledged": 0}));
    // `mail status` does not mark mail read; `mail await` still sees it.
    assert_eq!(roomia(root.path(), &room, &["mail", "await"])?, "mail 2\n");
    assert_eq!(
        roomia(root.path(), &room, &["mail", "status"])?,
        "unread: 2\nacknowledged: 0\n"
    );

    let read = roomia(root.path(), &room, &["mail", "read"])?;
    assert!(read.contains("line a") && read.contains("line b"), "{read}");
    assert_eq!(
        roomia(root.path(), &room, &["mail", "status"])?,
        "unread: none\nacknowledged: 2\n"
    );
    assert_eq!(roomia(root.path(), &room, &["mail", "read"])?, "no mail\n");
    let after_repeat: Value =
        serde_json::from_str(&roomia(root.path(), &room, &["mail", "status", "--json"])?)?;
    assert_eq!(after_repeat, json!({"unread": null, "acknowledged": 2}));
    Ok(())
}
