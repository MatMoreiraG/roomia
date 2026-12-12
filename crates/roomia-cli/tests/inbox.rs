//! `roomia inbox` and `roomia inbox --clear`: dropping stale events moves the leader cursor.

use std::{fs, process::Command};

use anyhow::{Result, ensure};
use roomia_core::{
    events::{self, Event, Kind},
    room::Room,
};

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
