//! Devin quota. `devin -p -- "/usage"` does not work (`/usage` exists only in the interactive
//! screen), so the reader starts `devin` on a pseudo-terminal, types `/usage`, reads until the
//! Daily and Weekly lines are on screen and kills the process group:
//!
//! ```text
//! Usage
//! Daily   [bar]  6% used · resets in 3h 48m
//! Weekly  [bar]  7% used · resets in 3h 48m
//! ```
//!
//! `/usage` costs nothing but starting devin takes seconds, so [`refresh_devin`] runs it at most
//! every [`READ_INTERVAL`]; [`refresh_devin_forced`] always. Reading is cache-only.
//!
//! Devin loads project configuration from the folder it starts in (for example MCP server
//! commands in `.devin/mcp_config.json`), so it never starts in a workspace: it starts in
//! `devin-quota-cwd` in roomia's cache folder, private to the user and empty at each start.
//! If the screen mentions trust, nothing is typed and the read fails: roomia never answers a
//! folder trust question.
//!
//! The pty comes from `roomia_platform::pty` (`nix` `openpty` on Linux; Windows reports it
//! unsupported, as it would need ConPTY): a
//! `portable-pty` dependency would be new weight in core for one `openpty`, and `script -qc`
//! cannot set the terminal size a full-screen UI draws for.

use std::{
    fs::File,
    io::{Read, Write},
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

#[cfg(unix)]
use anyhow::ensure;
use anyhow::{Context, Result, bail};
use chrono::{DateTime, TimeDelta, Utc};
#[cfg(unix)]
use nix::{
    dir::Dir,
    errno::Errno,
    fcntl::{OFlag, openat, renameat},
    sys::stat::{Mode, mkdirat},
};
use roomia_platform::process::{Identity, Stop, stop_group};
#[cfg(unix)]
use std::{ffi::OsStr, os::unix::process::CommandExt, path::Component};

use super::{
    Quota, cache_dir,
    cli_usage::{self, Spec, Usage, UsageWindow, strip_ansi},
};
use crate::adapters::devin::{CLI, quota as unknown};
#[cfg(unix)]
use crate::leaders::new_run_id;

/// How long a reading is used before `roomia quota` reads it again: starting devin takes a few
/// seconds, so this is minutes, not seconds.
const READ_INTERVAL: TimeDelta = TimeDelta::minutes(5);
const SPEC: Spec = Spec {
    file: "devin-quota.json",
    interval: READ_INTERVAL,
    label: "Devin",
};
/// The whole read, from spawn to both lines on screen.
const TIMEOUT: Duration = Duration::from_secs(20);
/// `/usage` is typed at the latest this long after the start, prompt or not.
const READY_AFTER: Duration = Duration::from_secs(8);
const WINDOWS: [&str; 2] = ["Daily", "Weekly"];
/// The folder devin starts in, under roomia's cache folder.
const FOLDER: &str = "devin-quota-cwd";

pub fn read_devin(home: &Path, now: DateTime<Utc>) -> Quota {
    cli_usage::status(&cache_dir(home), &SPEC, unknown(), now)
}

/// Read the usage screen when the cached reading is older than the interval or a window has
/// reset. A failure is kept in the cache and shown by the quota; it also stops further tries for
/// ten minutes. Devin never starts in the workspace (see the module text), so it is not used.
pub fn refresh_devin(home: &Path, _workspace: &Path) -> Result<()> {
    let cache = cache_dir(home);
    cli_usage::refresh(&cache, &SPEC, Utc::now(), false, || usage(&cache))
}

/// A manual refresh: starts devin now, whatever the interval or an earlier failure.
pub fn refresh_devin_forced(home: &Path, _workspace: &Path) -> Result<()> {
    let cache = cache_dir(home);
    cli_usage::refresh(&cache, &SPEC, Utc::now(), true, || usage(&cache))
}

fn usage(cache: &Path) -> Result<Usage> {
    let mut cmd = roomia_platform::cli::command(CLI);
    // In-process keeps the agent loop in this process, so killing it leaves no daemon behind.
    cmd.args(["--process-model", "in-process"])
        .env("TERM", "xterm-256color")
        .env_remove("DEVIN_SANDBOX");
    crate::adapter::restrict_for(&mut cmd, "devin");
    usage_from(cache, cmd)
}

/// Start `cmd` in the empty folder under `cache` and read its usage screen.
fn usage_from(cache: &Path, mut cmd: Command) -> Result<Usage> {
    prepare_command(cache, &mut cmd)?;
    let text = read_screen(cmd, "/usage", TIMEOUT, |text| {
        parse(text, Utc::now()).is_ok()
    })?;
    parse(&text, Utc::now())
}

#[cfg(windows)]
fn prepare_command(_cache: &Path, _cmd: &mut Command) -> Result<()> {
    bail!("Devin quota requires a Unix pseudo-terminal")
}

#[cfg(unix)]
fn prepare_command(cache: &Path, cmd: &mut Command) -> Result<()> {
    let folder = empty_folder(cache)?;
    // PWD is for the child and the trust prompt. Only the open directory selects the cwd.
    cmd.env("PWD", cache.join(FOLDER)).env_remove("OLDPWD");
    // SAFETY: the closure owns the directory until spawn and only calls fchdir after fork.
    unsafe {
        cmd.pre_exec(move || nix::unistd::fchdir(&folder).map_err(Into::into));
    }
    Ok(())
}

/// Walk one component at a time, creating missing directories relative to their open parents.
#[cfg(unix)]
fn open_child(parent: &File, name: &OsStr) -> Result<File> {
    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let open = || openat(parent, name, flags, Mode::empty());
    match open() {
        Err(Errno::ENOENT) => {
            mkdirat(parent, name, Mode::from_bits_truncate(0o700))?;
            Ok(open()?.into())
        }
        result => Ok(result?.into()),
    }
}

#[cfg(unix)]
fn is_empty(folder: &File) -> Result<bool> {
    let mut entries = Dir::from_fd(folder.try_clone()?.into())?;
    for entry in entries.iter() {
        if !matches!(entry?.file_name().to_bytes(), b"." | b"..") {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Keep the trusted name and preserve any files by moving a nonempty folder aside.
#[cfg(unix)]
fn empty_folder(cache: &Path) -> Result<File> {
    let path = cache.join(FOLDER);
    let context = || {
        format!(
            "could not prepare {}: expected folders, not a link",
            path.display()
        )
    };
    let root = if cache.is_absolute() { "/" } else { "." };
    let mut parent =
        roomia_platform::fs::open_dir_nofollow(Path::new(root)).with_context(context)?;
    for component in cache.components() {
        match component {
            Component::RootDir | Component::CurDir => continue,
            Component::Normal(name) => parent = open_child(&parent, name).with_context(context)?,
            _ => bail!("invalid Devin cache path {}", cache.display()),
        }
    }

    let name = OsStr::new(FOLDER);
    let mut folder = open_child(&parent, name).with_context(context)?;
    if !is_empty(&folder).with_context(context)? {
        let aside = format!("{FOLDER}-old-{}", new_run_id());
        renameat(&parent, name, &parent, aside.as_str()).with_context(context)?;
        mkdirat(&parent, name, Mode::from_bits_truncate(0o700)).with_context(context)?;
        folder = open_child(&parent, name).with_context(context)?;
        ensure!(
            is_empty(&folder).with_context(context)?,
            "{} is not empty",
            path.display()
        );
    }
    if let Some(private) = roomia_platform::fs::private_dir_permissions() {
        folder.set_permissions(private).with_context(context)?;
    }
    Ok(folder)
}

/// Whether the screen may be a folder trust question. Broad on purpose: a false match only loses
/// a reading, a miss could answer the question.
fn asks_trust(text: &str) -> bool {
    text.to_lowercase().contains("trust")
}

/// Run `cmd` on a pseudo-terminal, type `input` once its prompt is up and return the screen text
/// (escapes stripped) as soon as `done` accepts it, the process ends or `timeout` passes. A screen
/// that mentions trust is an error and gets no input. The process group is always killed and
/// reaped before this returns.
fn read_screen(
    mut cmd: Command,
    input: &str,
    timeout: Duration,
    done: impl Fn(&str) -> bool,
) -> Result<String> {
    let pty = roomia_platform::pty::open(40, 120).context("could not open a pseudo-terminal")?;
    let slave = pty.slave;
    cmd.stdin(Stdio::from(slave.try_clone()?))
        .stdout(Stdio::from(slave.try_clone()?))
        .stderr(Stdio::from(slave));
    roomia_platform::process::take_terminal(&mut cmd);
    let program = cmd.get_program().to_string_lossy().into_owned();
    let folder = cmd
        .get_envs()
        .find(|(key, _)| *key == "PWD")
        .and_then(|(_, value)| value)
        .map(std::path::PathBuf::from);
    let child = cmd
        .spawn()
        .with_context(|| format!("could not start {program}"))?;
    // The parent's copies of the slave go with `cmd`, so the master sees the end of the child.
    drop(cmd);
    let session = Session(child);
    let mut writer = pty.master;
    let mut reader = writer.try_clone()?;
    let (sender, chunks) = mpsc::channel();
    thread::spawn(move || {
        let mut buffer = [0_u8; 4096];
        while let Ok(read @ 1..) = reader.read(&mut buffer) {
            if sender.send(buffer[..read].to_vec()).is_err() {
                break;
            }
        }
    });

    let start = Instant::now();
    let mut last_data = start;
    let mut bytes: Vec<u8> = Vec::new();
    let mut typed = false;
    let mut trust_question = false;
    let mut text = String::new();
    while start.elapsed() < timeout {
        let wait = (timeout - start.elapsed()).min(Duration::from_millis(100));
        match chunks.recv_timeout(wait) {
            Ok(chunk) => {
                last_data = Instant::now();
                answer_queries(&chunk, &mut writer);
                bytes.extend(chunk);
                text = strip_ansi(&String::from_utf8_lossy(&bytes));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        let idle = last_data.elapsed();
        if typed {
            if done(&text) {
                break;
            }
        } else if asks_trust(&text) {
            trust_question = true;
            break;
        } else if (text.contains('❯') && idle >= Duration::from_millis(400))
            // Never blind: keys typed before anything shows could answer a later question.
            || (!text.trim().is_empty()
                && (idle >= Duration::from_secs(2) || start.elapsed() >= READY_AFTER))
        {
            // Text and Enter apart: a full-screen UI takes one write with a newline as a paste.
            writer.write_all(input.as_bytes())?;
            thread::sleep(Duration::from_millis(300));
            // A question drawn meanwhile must not get the Enter.
            while let Ok(chunk) = chunks.try_recv() {
                answer_queries(&chunk, &mut writer);
                bytes.extend(chunk);
            }
            text = strip_ansi(&String::from_utf8_lossy(&bytes));
            if asks_trust(&text) {
                trust_question = true;
                break;
            }
            writer.write_all(b"\r")?;
            typed = true;
        }
    }
    drop(session);
    if trust_question {
        let folder = folder.unwrap_or_default();
        bail!(
            "{CLI} asks about folder trust in {}; roomia did not answer. Run `{CLI}` in that \
             folder yourself to decide",
            folder.display()
        );
    }
    if text.trim().is_empty() {
        bail!(
            "{CLI} printed nothing on a terminal within {} s",
            timeout.as_secs()
        );
    }
    Ok(text)
}

/// A full-screen UI may ask where the cursor is or what terminal it is talking to and wait.
fn answer_queries(chunk: &[u8], writer: &mut File) {
    let has = |query: &[u8]| chunk.windows(query.len()).any(|window| window == query);
    if has(b"\x1b[6n") {
        let _ = writer.write_all(b"\x1b[1;1R");
    }
    if has(b"\x1b[c") || has(b"\x1b[0c") {
        let _ = writer.write_all(b"\x1b[?62;c");
    }
}

/// The child in its own session and process group; dropping it kills the group.
struct Session(Child);

impl Drop for Session {
    fn drop(&mut self) {
        let group = Identity {
            pid: self.0.id(),
            birth: None,
        };
        let _ = stop_group(group, Stop::Terminate);
        let grace = Instant::now();
        while grace.elapsed() < Duration::from_secs(1) {
            if matches!(self.0.try_wait(), Ok(Some(_))) {
                // The leader is gone; anything it left behind in the group goes too.
                let _ = stop_group(group, Stop::Kill);
                return;
            }
            thread::sleep(Duration::from_millis(25));
        }
        let _ = stop_group(group, Stop::Kill);
        let _ = self.0.wait();
    }
}

/// The Daily and Weekly windows from the screen text. An error when either line is missing, so
/// an unknown screen is never turned into a number. A redrawn screen can show a line twice; the
/// last complete one wins.
fn parse(text: &str, read_at: DateTime<Utc>) -> Result<Usage> {
    let mut windows = Vec::new();
    for name in WINDOWS {
        let window = text
            .split(['\n', '\r'])
            .rev()
            .find_map(|line| window_line(line, name, read_at))
            .with_context(|| format!("{CLI} /usage screen not recognised: no {name} line"))?;
        windows.push(window);
    }
    Ok(Usage {
        plan: None,
        windows,
        read_at,
    })
}

/// `Daily   ████░░  6% used · resets in 3h 48m` (box characters and colours around it).
fn window_line(line: &str, name: &str, read_at: DateTime<Utc>) -> Option<UsageWindow> {
    let line = line.trim_start_matches(|c: char| !c.is_alphanumeric());
    let line = line.strip_prefix(name)?;
    let (before, after) = line.split_once("% used")?;
    let digits = before
        .trim_end()
        .rsplit(|c: char| !(c.is_ascii_digit() || c == '.'))
        .next()?;
    let used: f32 = digits
        .parse()
        .ok()
        .filter(|used| (0.0..=100.0).contains(used))?;
    let resets_at = after
        .split_once("resets in")
        .and_then(|(_, rest)| duration(rest))
        .map(|wait| read_at + wait);
    Some(UsageWindow {
        name: name.into(),
        used,
        resets_at,
    })
}

/// `3h 48m`, `48m`, `1d 2h`, `30s`: the leading run of number-and-unit words.
fn duration(text: &str) -> Option<TimeDelta> {
    let mut total = TimeDelta::zero();
    let mut any = false;
    for word in text.split_whitespace() {
        let Some(unit) = word.chars().last() else {
            break;
        };
        let Ok(number) = word[..word.len() - unit.len_utf8()].parse::<i64>() else {
            break;
        };
        total += match unit {
            'd' => TimeDelta::try_days(number)?,
            'h' => TimeDelta::try_hours(number)?,
            'm' => TimeDelta::try_minutes(number)?,
            's' => TimeDelta::try_seconds(number)?,
            _ => break,
        };
        any = true;
    }
    any.then_some(total)
}

#[cfg(test)]
mod tests {
    use std::fs;
    #[cfg(unix)]
    use std::path::PathBuf;

    use super::*;
    use crate::quota::Reading;

    const FIXTURE: &str = include_str!("../../tests/fixtures/devin-usage.txt");

    fn time(text: &str) -> DateTime<Utc> {
        text.parse().unwrap()
    }

    #[test]
    fn parses_the_real_screen_through_its_noise() {
        let read = time("2026-12-06T12:00:00Z");
        let usage = parse(&strip_ansi(FIXTURE), read).unwrap();
        assert_eq!(usage.read_at, read);
        assert_eq!(
            usage.windows,
            vec![
                UsageWindow {
                    name: "Daily".into(),
                    used: 6.0,
                    resets_at: Some(time("2026-12-06T15:48:00Z")),
                },
                UsageWindow {
                    name: "Weekly".into(),
                    used: 7.0,
                    resets_at: Some(time("2026-12-06T15:48:00Z")),
                },
            ]
        );
        // The header's "93% remaining" is not a window.
        assert!(usage.windows.iter().all(|window| window.used < 50.0));
    }

    #[test]
    fn reset_times_are_counted_from_the_read_time() {
        let read = time("2026-12-06T12:00:00Z");
        let at = |line: &str| window_line(line, "Daily", read).unwrap().resets_at;
        assert_eq!(
            at("Daily  [##]  6% used · resets in 3h 48m"),
            Some(time("2026-12-06T15:48:00Z"))
        );
        assert_eq!(
            at("Daily 6% used · resets in 48m"),
            Some(time("2026-12-06T12:48:00Z"))
        );
        assert_eq!(
            at("Daily 6% used · resets in 2d 1h"),
            Some(time("2026-12-08T13:00:00Z"))
        );
        // No reset on the line: a reading without a reset time, not a made-up one.
        assert_eq!(at("Daily 6% used"), None);
        assert_eq!(at("Daily 6% used · resets in soon"), None);
    }

    #[test]
    fn the_last_complete_line_wins_on_a_redrawn_screen() {
        let read = time("2026-12-06T12:00:00Z");
        let screen = "Daily  [#]  5% used · resets in 3h 50m\nWeekly  [#]  7% used · resets in 3h 50m\n\
                      Daily  [#]  6% used · resets in 3h 4\nDaily  [#]  6% used · resets in 3h 48m\n";
        let usage = parse(screen, read).unwrap();
        assert_eq!(usage.windows[0].used, 6.0);
        assert_eq!(usage.windows[1].used, 7.0);
    }

    #[test]
    fn a_screen_that_is_not_the_usage_screen_is_an_error() {
        let read = time("2026-12-06T12:00:00Z");
        for text in [
            "",
            "Unknown command: /usage",
            "Free plan, use /upgrade to access better models · 93% remaining",
            "Daily  [#]  6% used · resets in 3h 48m\n",
            "Weekly  [#]  7% used · resets in 3h 48m\n",
            "Daily  [#]  lots used\nWeekly  [#]  7% used\n",
            "Daily  [#]  600% used\nWeekly  [#]  7% used\n",
        ] {
            assert!(parse(text, read).is_err(), "{text:?}");
        }
    }

    #[test]
    fn an_unrecognised_screen_leaves_the_quota_unknown_with_the_error() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        cli_usage::refresh(dir.path(), &SPEC, now, true, || {
            parse("Unknown command: /usage", now)
        })
        .unwrap_err();
        let quota = cli_usage::status(dir.path(), &SPEC, unknown(), now);
        assert_eq!(quota.windows.len(), 1);
        assert_eq!(quota.windows[0].used, Reading::Unknown);
        assert!(
            quota
                .error
                .unwrap()
                .starts_with("Devin quota unknown: devin /usage screen not recognised")
        );
    }

    #[test]
    fn a_parsed_screen_is_read_back_as_daily_and_weekly_windows() {
        let dir = tempfile::tempdir().unwrap();
        let now = time("2026-12-06T12:00:00Z");
        cli_usage::refresh(dir.path(), &SPEC, now, false, || {
            parse(&strip_ansi(FIXTURE), now)
        })
        .unwrap();
        let quota = cli_usage::status(dir.path(), &SPEC, unknown(), now);
        assert_eq!(quota.agent, "devin");
        let names: Vec<_> = quota.windows.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(names, ["Daily", "Weekly"]);
        assert_eq!(quota.windows[1].used, Reading::Exact(7.0));
        assert!(quota.windows[1].is_weekly());
        assert_eq!(quota.windows[0].read_at, Some(now));
    }

    /// A stand-in for devin: prints a prompt, waits for a line, prints the screen, then idles.
    fn fake_devin(dir: &Path) -> Command {
        let script = dir.join("fake-devin.sh");
        std::fs::write(
            &script,
            "printf 'Free plan \\302\\267 93%% remaining\\n\\342\\235\\257 '\n\
             read line\n\
             printf '\\033[1mUsage\\033[0m\\r\\n'\n\
             printf 'Daily   [##]  6%% used \\302\\267 resets in 3h 48m\\r\\n'\n\
             printf 'Weekly  [##]  7%% used \\302\\267 resets in 3h 48m\\r\\n'\n\
             sleep 60\n",
        )
        .unwrap();
        let mut cmd = Command::new("sh");
        cmd.arg(script);
        cmd
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "pseudo-terminals need ConPTY, not ported to Windows yet"
    )]
    fn the_terminal_session_types_the_command_reads_the_screen_and_stops_the_child() {
        let dir = tempfile::tempdir().unwrap();
        let started = Instant::now();
        let text = read_screen(
            fake_devin(dir.path()),
            "/usage",
            Duration::from_secs(20),
            |t| parse(t, Utc::now()).is_ok(),
        )
        .unwrap();
        // It returned on the two lines, not on the timeout or the 60 s sleep.
        assert!(started.elapsed() < Duration::from_secs(10));
        let usage = parse(&text, time("2026-12-06T12:00:00Z")).unwrap();
        assert_eq!(usage.windows[0].used, 6.0);
        assert_eq!(usage.windows[1].used, 7.0);
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "pseudo-terminals need ConPTY, not ported to Windows yet"
    )]
    fn devin_starts_in_an_empty_private_folder() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let folder = cache.join(FOLDER);
        fs::create_dir_all(folder.join(".devin")).unwrap();
        fs::write(folder.join(".devin/mcp_config.json"), "{}").unwrap();
        let script = dir.path().join("where.sh");
        fs::write(
            &script,
            "pwd -P > \"$SEEN\"\n\
             ls -A | wc -l >> \"$SEEN\"\n\
             . \"$FAKE\"\n",
        )
        .unwrap();
        let seen = dir.path().join("seen");
        fake_devin(dir.path());
        let mut cmd = Command::new("sh");
        cmd.arg(script)
            .env("SEEN", &seen)
            .env("FAKE", dir.path().join("fake-devin.sh"));
        let usage = usage_from(&cache, cmd).unwrap();
        assert_eq!(usage.windows[0].used, 6.0);
        let seen = fs::read_to_string(seen).unwrap();
        let mut lines = seen.lines();
        assert_eq!(
            Path::new(lines.next().unwrap()),
            fs::canonicalize(&folder).unwrap()
        );
        assert_eq!(lines.next().unwrap().trim(), "0");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&folder).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_link_in_place_of_the_folder_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("workspace");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("keep"), "").unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join(FOLDER)).unwrap();
        let error = empty_folder(dir.path()).unwrap_err().to_string();
        assert!(error.contains("not a link"), "{error}");
        assert!(target.join("keep").exists());
    }

    /// The folders in `cache` that `empty_folder` moved aside.
    #[cfg(unix)]
    fn moved_aside(cache: &Path) -> Vec<PathBuf> {
        fs::read_dir(cache)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.to_string_lossy().contains("devin-quota-cwd-old-"))
            .collect()
    }

    #[cfg(unix)]
    #[test]
    fn linked_ancestors_are_refused_before_creating_or_moving_anything() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("elsewhere");
        let folder = target.join(FOLDER);
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("keep"), "data").unwrap();
        let cache = dir.path().join("cache");
        std::os::unix::fs::symlink(&target, &cache).unwrap();

        assert!(empty_folder(&cache).is_err());
        assert!(empty_folder(&cache.join("missing")).is_err());
        assert!(!target.join("missing").exists());
        assert_eq!(fs::read_to_string(folder.join("keep")).unwrap(), "data");
        assert!(moved_aside(&target).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_nonempty_folder_is_preserved_beside_the_empty_one() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join(FOLDER);
        fs::create_dir_all(folder.join("sub")).unwrap();
        fs::write(folder.join("sub/keep"), "data").unwrap();
        empty_folder(dir.path()).unwrap();
        assert_eq!(fs::read_dir(folder).unwrap().count(), 0);
        let aside = moved_aside(dir.path());
        assert_eq!(aside.len(), 1);
        assert_eq!(
            fs::read_to_string(aside[0].join("sub/keep")).unwrap(),
            "data"
        );
    }

    #[cfg(unix)]
    #[test]
    fn replacing_the_folder_before_spawn_cannot_redirect_devin() {
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg("touch started");
        prepare_command(dir.path(), &mut cmd).unwrap();

        let folder = dir.path().join(FOLDER);
        let original = dir.path().join("original");
        fs::rename(&folder, &original).unwrap();
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("keep"), "data").unwrap();

        assert!(cmd.status().unwrap().success());
        assert!(original.join("started").exists());
        assert!(!folder.join("started").exists());
    }

    #[cfg(unix)]
    #[test]
    fn an_empty_folder_is_reused_and_made_private() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join(FOLDER);
        fs::create_dir(&folder).unwrap();
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
        let before = fs::metadata(&folder).unwrap().ino();
        let handle = empty_folder(dir.path()).unwrap();
        let after = handle.metadata().unwrap();
        assert_eq!(after.ino(), before);
        assert_eq!(after.mode() & 0o777, 0o700);
        assert!(moved_aside(dir.path()).is_empty());
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "pseudo-terminals need ConPTY, not ported to Windows yet"
    )]
    fn a_trust_question_gets_no_answer() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("trust.sh");
        fs::write(
            &script,
            "printf 'Do you trust this folder?\\r\\n\\342\\235\\257 Yes '\n\
             read line\n\
             : > \"$ANSWERED\"\n",
        )
        .unwrap();
        let answered = dir.path().join("answered");
        let mut cmd = Command::new("sh");
        cmd.arg(script).env("ANSWERED", &answered);
        let error = usage_from(dir.path(), cmd).unwrap_err().to_string();
        assert!(error.contains("folder trust"), "{error}");
        assert!(!answered.exists());
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "pseudo-terminals need ConPTY, not ported to Windows yet"
    )]
    fn a_silent_process_times_out_and_is_killed() {
        let mut cmd = Command::new("sleep");
        cmd.arg("60");
        let started = Instant::now();
        let error = read_screen(cmd, "/usage", Duration::from_millis(600), |_| false)
            .unwrap_err()
            .to_string();
        assert!(error.contains("printed nothing"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "pseudo-terminals need ConPTY, not ported to Windows yet"
    )]
    fn a_missing_program_is_an_error() {
        let cmd = Command::new("roomia-no-such-devin");
        let error = read_screen(cmd, "/usage", Duration::from_secs(1), |_| false)
            .unwrap_err()
            .to_string();
        assert!(error.contains("could not start"), "{error}");
    }
}
