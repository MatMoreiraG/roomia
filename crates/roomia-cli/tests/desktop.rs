//! `roomia crash` and `roomia leader stop`, against made-up reports and stand-in leaders.

// Stopping a leader is checked through a pseudo terminal and `/proc`.
#![cfg(target_os = "linux")]

use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Result, ensure};
use roomia_core::{TestStateHome, leaders, room::Room};

mod terminal;
use terminal::terminal_output;

fn roomia(home: &Path, room: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_roomia"));
    command
        .env_clear()
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("PATH", home)
        .current_dir(home)
        .arg("--room")
        .arg(room)
        .args(args);
    command
}

#[test]
fn crash_list_and_show_read_the_apps_reports() -> Result<()> {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let home = dir.path();
    let reports = home.join("state/roomia/crashes");

    let output = roomia(home, home, &["crash", "list"]).output()?;
    ensure!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).starts_with("No crash reports"));

    fs::create_dir_all(&reports)?;
    fs::write(reports.join("20261201-100000-000-panic.md"), "boom\x1b[2J")?;
    let output = roomia(home, home, &["crash", "list"]).output()?;
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("panic  20261201-100000-000-panic.md")
    );
    let output = roomia(home, home, &["crash", "show"]).output()?;
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("boom"), "{text}");
    assert!(!text.contains('\x1b'), "{text}");
    let output = roomia(home, home, &["crash", "show", "../app.log"]).output()?;
    assert!(!output.status.success());
    Ok(())
}

/// Ends and reaps the stand-in leader when the test ends.
struct StandIn(std::process::Child);

impl Drop for StandIn {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn leader_stop_is_the_users_and_ends_the_recorded_leader() -> Result<()> {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let home = dir.path();
    let _state = TestStateHome::set(home.join("state"));
    let room = Room::init(home.join("room"))?;

    let run = leaders::new_run_id();
    let mut child = StandIn(
        Command::new("/bin/sleep")
            .arg("60")
            .env(leaders::RUN_VAR, &run)
            .stdin(Stdio::null())
            .spawn()?,
    );
    let pid = child.0.id();
    ensure!(
        leaders::wait_started(pid, leaders::birth(pid), &run, Duration::from_secs(30)),
        "the stand-in leader did not start"
    );
    let record = leaders::Record {
        room: roomia_core::platform::os::fs::canonicalize(room.path())?,
        account: "claude".into(),
        program: "claude".into(),
        pid,
        birth: leaders::birth(pid),
        wrapper: pid,
        run: run.clone(),
        session: None,
        transcript: None,
        workspace: home.to_owned(),
        started: chrono::Utc::now(),
        resumed: None,
        fork: false,
        picked: false,
        room_id: room.id()?.map(|id| id.to_string()),
    };
    leaders::write(&leaders::directory()?, &record)?;

    // Refused inside an agent job or a leader session, also in a terminal.
    for args in [
        &["leader", "stop"][..],
        &["lead", "claude", "--take-over"][..],
    ] {
        for variable in ["ROOMIA_JOB", leaders::RUN_VAR] {
            let output = terminal_output(roomia(home, room.path(), args).env(variable, "x"))?;
            assert!(!output.status.success(), "{variable} {args:?}");
            let error = String::from_utf8_lossy(&output.stderr);
            assert!(error.contains("only the user"), "{error}");
        }
    }
    assert!(child.0.try_wait()?.is_none(), "it was signalled");

    // Reaps the leader as soon as it is signalled, as its parent would.
    let reaper = thread::spawn(move || {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(30) {
            if !matches!(child.0.try_wait(), Ok(None)) {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        false
    });
    let output = terminal_output(&mut roomia(home, room.path(), &["leader", "stop"]))?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(reaper.join().unwrap(), "the leader still runs");
    Ok(())
}
