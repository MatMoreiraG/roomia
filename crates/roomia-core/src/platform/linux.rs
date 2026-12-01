use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use anyhow::Result;
use nix::{
    sys::signal::{Signal, killpg},
    unistd::Pid,
};

use super::Platform;

pub struct Linux;

impl Platform for Linux {
    fn foreground_pid(&self, pty_leader_pid: u32) -> Option<u32> {
        let stat = fs::read_to_string(format!("/proc/{pty_leader_pid}/stat")).ok()?;
        let (_, fields) = stat.rsplit_once(')')?;
        let group: i32 = fields.split_whitespace().nth(5)?.parse().ok()?;
        (group > 0).then_some(group as u32)
    }

    fn freeze(&self, pid: u32) -> Result<()> {
        signal_group(pid, Signal::SIGSTOP)
    }

    fn thaw(&self, pid: u32) -> Result<()> {
        signal_group(pid, Signal::SIGCONT)
    }
}

fn signal_group(pid: u32, signal: Signal) -> Result<()> {
    anyhow::ensure!(pid > 0, "process group must be positive");
    killpg(Pid::from_raw(i32::try_from(pid)?), signal)?;
    Ok(())
}

const BWRAP: &str = "/usr/bin/bwrap";

pub(super) fn prepare_sandbox(
    room: &Path,
    workspace: &Path,
    policy: &Path,
    writable_dirs: impl FnOnce() -> Result<Vec<PathBuf>>,
) -> Result<impl FnOnce(Command) -> Command> {
    // Probe with identical mounts before handing bwrap any worker arguments.
    let mounts = sandbox_command(room, workspace, policy, &writable_dirs()?)?;
    let mut probe = Command::new(BWRAP);
    probe.args(mounts.get_args()).args(["--", "/bin/true"]);
    crate::adapter::spawn(probe, Duration::from_secs(5), |_| Ok(()))?
        .ensure_success("bubblewrap")?;

    Ok(move |cmd| wrap(mounts, cmd))
}

fn sandbox_command(
    room: &Path,
    workspace: &Path,
    policy: &Path,
    writable_dirs: &[PathBuf],
) -> Result<Command> {
    let mut wrapper = Command::new(BWRAP);
    wrapper.args([
        "--unshare-user",
        "--disable-userns",
        "--unshare-pid",
        "--die-with-parent",
        "--ro-bind",
        "/",
        "/",
        "--dev",
        "/dev",
        "--proc",
        "/proc",
        "--tmpfs",
        "/tmp",
    ]);
    let dirs: std::collections::BTreeSet<_> = [room, workspace]
        .into_iter()
        .chain(writable_dirs.iter().map(PathBuf::as_path))
        .collect();
    for dir in dirs {
        anyhow::ensure!(
            dir.is_absolute()
                && dir != Path::new("/")
                && dir != Path::new("/tmp")
                && !dir.starts_with("/dev")
                && !dir.starts_with("/proc")
                && !dir.starts_with("/sys"),
            "invalid writable sandbox directory: {}",
            dir.display()
        );
        wrapper.arg("--bind").arg(dir).arg(dir);
    }
    wrapper.arg("--ro-bind").arg(policy).arg(policy);
    wrapper.arg("--chdir").arg(workspace).env("PWD", workspace);
    Ok(wrapper)
}

fn wrap(mut wrapper: Command, cmd: Command) -> Command {
    for (key, value) in cmd.get_envs() {
        match value {
            Some(value) => wrapper.env(key, value),
            None => wrapper.env_remove(key),
        };
    }
    wrapper
        .arg("--")
        .arg(cmd.get_program())
        .args(cmd.get_args());
    wrapper
}

static WORKER_STOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn worker_stop_requested() -> bool {
    WORKER_STOP.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn install_worker_shutdown() -> Result<()> {
    use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, sigaction};

    extern "C" fn request_stop(_: i32) {
        WORKER_STOP.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    let action = SigAction::new(
        SigHandler::Handler(request_stop),
        SaFlags::SA_RESTART,
        SigSet::empty(),
    );
    // The handler only stores an atomic flag. Children get the default handlers on exec.
    unsafe {
        sigaction(Signal::SIGINT, &action)?;
        sigaction(Signal::SIGTERM, &action)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::spawn;

    #[test]
    fn builds_bwrap_arguments() -> Result<()> {
        let mut cmd = Command::new("opencode");
        cmd.args(["run", "a prompt"])
            .env("OPENCODE_CONFIG_CONTENT", "{}");
        let cmd = wrap(
            sandbox_command(
                Path::new("/tmp/room"),
                Path::new("/tmp/workspace"),
                Path::new("/tmp/room/routing.toml"),
                &[PathBuf::from("/home/test/.cache/opencode")],
            )?,
            cmd,
        );
        assert_eq!(cmd.get_program(), BWRAP);
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            [
                "--unshare-user",
                "--disable-userns",
                "--unshare-pid",
                "--die-with-parent",
                "--ro-bind",
                "/",
                "/",
                "--dev",
                "/dev",
                "--proc",
                "/proc",
                "--tmpfs",
                "/tmp",
                "--bind",
                "/home/test/.cache/opencode",
                "/home/test/.cache/opencode",
                "--bind",
                "/tmp/room",
                "/tmp/room",
                "--bind",
                "/tmp/workspace",
                "/tmp/workspace",
                "--ro-bind",
                "/tmp/room/routing.toml",
                "/tmp/room/routing.toml",
                "--chdir",
                "/tmp/workspace",
                "--",
                "opencode",
                "run",
                "a prompt",
            ]
        );
        assert!(
            cmd.get_envs()
                .any(|(key, value)| key == "PWD" && value.is_some_and(|v| v == "/tmp/workspace"))
        );
        assert!(cmd.get_envs().any(
            |(key, value)| key == "OPENCODE_CONFIG_CONTENT" && value.is_some_and(|v| v == "{}")
        ));
        Ok(())
    }

    // Exercise the wrapper and the production timeout together.
    #[test]
    fn sandbox_limits_writes_and_kills_descendants_on_timeout() -> Result<()> {
        let mut probe = Command::new(BWRAP);
        probe.args([
            "--unshare-user",
            "--disable-userns",
            "--unshare-pid",
            "--ro-bind",
            "/",
            "/",
            "--",
            "/bin/true",
        ]);
        if let Err(error) = spawn(probe, Duration::from_secs(5), |_| Ok(()))
            .and_then(|output| output.ensure_success("bubblewrap"))
        {
            eprintln!("skipping bubblewrap integration test: {error:#}");
            return Ok(());
        }

        // Keep the fake home outside the private /tmp so its cache is visible read-only.
        let home = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR"))?;
        let cache = home.path().join(".cache");
        let tool_cache = cache.join("opencode");
        fs::create_dir_all(&tool_cache)?;
        let outside = cache.join("roomia-sbx-test.txt");
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        let room = workspace.join(".roomia");
        fs::create_dir_all(&room)?;
        let policy = room.join("routing.toml");
        fs::write(&policy, "trusted policy")?;
        fs::write(temp.path().join("host-only"), "")?;
        let wrap = |cmd| -> Result<_> {
            Ok(prepare_sandbox(&room, &workspace, &policy, || {
                Ok(vec![tool_cache.clone()])
            })?(cmd))
        };
        let mut shell = Command::new("/bin/sh");
        shell
            .args([
                "-c",
                r#"set -e
test "$PWD" = "$1"
test ! -e "$2"
test -d "$HOME/.cache"
if (echo changed > .roomia/routing.toml); then exit 1; fi
echo hi > inside.txt
echo hi > .roomia/deliverable.txt
echo hi > "$HOME/.cache/opencode/state"
echo hi > "$HOME/.cache/roomia-sbx-test.txt""#,
                "sh",
            ])
            .arg(&workspace)
            .arg(temp.path().join("host-only"))
            .env("HOME", home.path());
        let output = spawn(wrap(shell)?, Duration::from_secs(5), |_| Ok(()))?;
        assert!(!output.status.success());
        assert_eq!(fs::read_to_string(workspace.join("inside.txt"))?, "hi\n");
        assert_eq!(fs::read_to_string(room.join("deliverable.txt"))?, "hi\n");
        assert!(!room.join("inside.txt").exists());
        assert_eq!(fs::read_to_string(tool_cache.join("state"))?, "hi\n");
        assert!(!outside.exists());
        assert_eq!(fs::read_to_string(&policy)?, "trusted policy");

        let mut shell = Command::new("/bin/sh");
        shell.args([
            "-c",
            r#"(sleep 2; echo survived > escaped) & echo ready; wait"#,
        ]);
        let mut ready = false;
        let result = spawn(wrap(shell)?, Duration::from_secs(1), |line| {
            ready |= line == b"ready\n";
            Ok(())
        });
        assert!(matches!(result, Err(error) if error.to_string().contains("timed out")));
        assert!(ready);
        std::thread::sleep(Duration::from_secs(2));
        assert!(!workspace.join("escaped").exists());
        Ok(())
    }
}
