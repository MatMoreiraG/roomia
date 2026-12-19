//! Headless PTY tests: real programs on a real PTY, read back through the grid. No GUI.
//! The programs are POSIX shell lines, so these run on Unix.
#![cfg(unix)]

use roomia_term::{
    GridSize, Program, Session, SpawnOptions, alacritty_terminal::grid::Dimensions,
    pty::RESIZE_DEBOUNCE,
};
use std::{
    thread,
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(10);

fn spawn(line: &str) -> Session {
    spawn_with(line, SpawnOptions::default())
}

fn spawn_with(line: &str, options: SpawnOptions) -> Session {
    // The update channel is dropped: these tests poll.
    Session::spawn(&Program::Command(line.into()), &options)
        .expect("spawn")
        .0
}

/// Poll until `done` holds, failing with the screen after `TIMEOUT`.
fn wait(session: &mut Session, what: &str, mut done: impl FnMut(&mut Session) -> bool) {
    let start = Instant::now();
    while !done(session) {
        assert!(
            start.elapsed() < TIMEOUT,
            "timed out waiting for {what}; screen:\n{}",
            session.screen_text()
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn wait_for_text(session: &mut Session, text: &str) {
    wait(session, text, |s| s.screen_text().contains(text));
}

/// Run to completion: PTY closed and exit status collected.
fn run(line: &str) -> Session {
    let mut session = spawn(line);
    wait(&mut session, "exit", |s| {
        s.is_eof() && s.exit_status().is_some()
    });
    session
}

fn grid_dims(session: &Session) -> (usize, usize) {
    let term = session.lock();
    (term.columns(), term.screen_lines())
}

/// Ending a session ends its whole tree: a child that ignores `SIGHUP`, one that started its
/// own session, and the shell itself. Nothing is left running.
#[test]
fn ending_a_session_leaves_no_processes() {
    // macOS has no `setsid` command; Perl's POSIX module starts the new session there.
    let own_session = if cfg!(target_os = "macos") {
        "perl -MPOSIX -e 'POSIX::setsid(); exec \"sleep\", 302'"
    } else {
        "setsid sleep 302"
    };
    let mut session = spawn(&format!(
        "(trap '' HUP; exec sleep 301) & {own_session} & sleep 303 & echo started; wait"
    ));
    wait_for_text(&mut session, "started");
    let leader = session.pid().expect("pid");
    // The three sleeps start in the background; wait until all are listed.
    let start = Instant::now();
    let mut tree = roomia_term::reap::tree(&[leader]);
    while tree.len() < 4 && start.elapsed() < TIMEOUT {
        thread::sleep(Duration::from_millis(10));
        tree = roomia_term::reap::tree(&[leader]);
    }
    assert!(
        tree.len() >= 4,
        "expected the shell and three sleeps: {tree:?}"
    );

    let left = roomia_term::reap::end(&[leader], Duration::from_millis(300));
    assert!(left.is_empty(), "still running: {left:?}");
    for pid in &tree {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        let zombie = roomia_term::reap::parse_stat(&stat).map(|p| p.zombie);
        assert!(
            zombie.is_none_or(|zombie| zombie),
            "{pid} still runs: {stat}"
        );
    }
    wait(&mut session, "exit", |s| {
        s.is_eof() && s.exit_status().is_some()
    });
}

/// Phase 1's headless test: spawn `printf`, read the grid, resize, then check rows and columns
/// on both sides (the grid and the program's PTY).
#[test]
fn printf_grid_and_debounced_resize() {
    let mut session = spawn(
        "printf 'roomia\\tterm\\n'; stty -echo -icanon min 1; head -c 1 >/dev/null; stty size",
    );
    wait_for_text(&mut session, "roomia  term");
    assert_eq!(grid_dims(&session), (80, 24));
    assert_eq!(session.pty_size().unwrap(), GridSize::new(80, 24));

    let now = Instant::now();
    session.request_resize(GridSize::new(100, 30), now);
    // The grid reflows at once; the program is told after the debounce.
    assert_eq!(grid_dims(&session), (100, 30));
    assert_eq!(session.size(), GridSize::new(100, 30));
    assert_eq!(session.pty_size().unwrap(), GridSize::new(80, 24));
    assert!(!session.apply_resize(now));
    assert!(session.apply_resize(now + RESIZE_DEBOUNCE));
    assert_eq!(session.pty_size().unwrap(), GridSize::new(100, 30));

    // Give `stty -icanon` time to run, then let the program print its size.
    thread::sleep(Duration::from_millis(200));
    session.send(b"x");
    wait_for_text(&mut session, "30 100");
    assert!(session.screen_text().starts_with("roomia  term"));
}

#[test]
fn replies_reach_the_program_through_the_pty() {
    let session = run("stty -echo -icanon min 1; printf '\\033[c'; head -c 5 | od -An -tx1");
    // macOS' `od` pads with two spaces.
    let bytes = session
        .screen_text()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        bytes.contains("1b 5b 3f 36 63"),
        "{}",
        session.screen_text()
    );
}

#[test]
fn osc52_copy_reaches_the_session_clipboard_queue() {
    let session = run("printf '\\033]52;c;aGk=\\007'");
    assert_eq!(session.take_clipboard().as_deref(), Some("hi"));
    assert_eq!(session.take_clipboard(), None);
}

/// Reads `/proc/self/stat`, which only Linux has.
#[cfg(target_os = "linux")]
#[test]
fn command_runs_under_a_session_leader_shell_with_a_foreground_tty() {
    let session = run("awk '{print \"STAT\", $1, $4, $5, $6, $7, $8}' /proc/self/stat");
    let text = session.screen_text();
    let line = text
        .lines()
        .find(|l| l.starts_with("STAT"))
        .unwrap_or_else(|| panic!("{text}"));
    let f: Vec<i64> = line
        .split(' ')
        .skip(1)
        .map(|v| v.parse().unwrap())
        .collect();
    let [pid, parent, group, session_id, tty, foreground] = f[..] else {
        panic!("{line}")
    };
    assert_ne!(session_id, pid, "command must not lead the session");
    assert_eq!(
        session_id, parent,
        "parent must be the session-leading shell"
    );
    assert_ne!(tty, 0, "controlling terminal");
    assert_eq!(group, foreground, "foreground process group");
    let tty = run(": </dev/tty && echo TTY_OK");
    assert!(
        tty.screen_text().contains("TTY_OK"),
        "{}",
        tty.screen_text()
    );
}

#[test]
fn environment_names_this_terminal_and_keeps_explicit_variables() {
    let options = SpawnOptions {
        env: vec![("ROOMIA_TERM_TEST".into(), "kept".into())],
        ..SpawnOptions::default()
    };
    let mut session = spawn_with(
        "printf '%s|%s|%s\\n' \"$TERM\" \"$COLORTERM\" \"$ROOMIA_TERM_TEST\"",
        options,
    );
    wait_for_text(&mut session, "xterm-256color|truecolor|kept");
}

#[test]
fn exit_status_and_ctrl_c() {
    let mut session = run("exit 3");
    assert_eq!(session.exit_status().unwrap().to_string(), "code 3");
    let mut session = spawn("sleep 30");
    thread::sleep(Duration::from_millis(300));
    session.send(b"\x03");
    wait(&mut session, "Ctrl+C to stop sleep", |s| {
        s.exit_status().is_some()
    });
    // The shell survives the SIGINT it shares with its child and reports 128 + SIGINT.
    assert_eq!(session.exit_status().unwrap().to_string(), "code 130");
}

#[test]
fn title_and_bell_reach_the_owner() {
    let mut session = spawn("printf '\\033]2;leader\\007\\007'; sleep 5");
    wait(&mut session, "bell", |s| s.take_bell());
    assert_eq!(session.take_title(), Some(Some("leader".to_owned())));
}

/// Key write to parsed echo, without the GUI frame: the floor under keypress-to-glyph.
#[test]
fn pty_echo_round_trip() {
    let session = spawn("cat");
    thread::sleep(Duration::from_millis(200));
    let mut samples = Vec::new();
    for i in 0..200 {
        let before = session.reads();
        let sent = Instant::now();
        session.send(if i % 2 == 0 { b"x" } else { b"\x7f" });
        while session.reads() == before {
            assert!(sent.elapsed() < Duration::from_secs(2), "no echo");
            thread::yield_now();
        }
        samples.push(sent.elapsed().as_micros());
    }
    samples.sort_unstable();
    println!("PTY_ECHO_P50_US={}", samples[99]);
    println!("PTY_ECHO_P99_US={}", samples[197]);
}

/// Runs roomia's own `user_terminal()` check inside the PTY. Build the probe from
/// `spikes/gpui-term/tty-probe`, set `TTY_PROBE` to its path, and run with
/// `--ignored --nocapture` from a user shell (not from an agent session).
#[test]
#[ignore]
fn roomia_user_terminal_probe() {
    let probe = std::env::var("TTY_PROBE").expect("TTY_PROBE");
    let session = run(&probe);
    println!("{}", session.screen_text().trim_end());
}
