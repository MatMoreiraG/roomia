use std::{
    fs,
    io::{BufRead, BufReader, Write},
    process::{Command, Stdio},
};

use anyhow::{Context, Result};

#[cfg(target_os = "linux")]
pub fn terminal_output(command: &mut Command) -> Result<std::process::Output> {
    use std::{
        io,
        os::{
            fd::{AsRawFd, FromRawFd},
            unix::process::{CommandExt, ExitStatusExt},
        },
    };

    // Open both ends close-on-exec so other tests' children cannot inherit the PTY.
    let flags = libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC;
    let master = unsafe { libc::posix_openpt(flags) };
    anyhow::ensure!(master >= 0, "posix_openpt: {}", io::Error::last_os_error());
    let mut master = unsafe { fs::File::from_raw_fd(master) };
    let fd = master.as_raw_fd();
    anyhow::ensure!(
        unsafe { libc::grantpt(fd) == 0 && libc::unlockpt(fd) == 0 },
        "cannot unlock PTY: {}",
        io::Error::last_os_error()
    );
    let slave = unsafe { libc::ioctl(fd, libc::TIOCGPTPEER, flags) };
    anyhow::ensure!(
        slave >= 0,
        "cannot open PTY slave: {}",
        io::Error::last_os_error()
    );
    let slave = unsafe { fs::File::from_raw_fd(slave) };
    let dir = command
        .get_current_dir()
        .context("missing fixture directory")?;
    let status = tempfile::NamedTempFile::new_in(dir)?;
    let mut shell = Command::new("/bin/sh");
    shell
        .env_clear()
        .current_dir(dir)
        .stdin(slave)
        .args([
            "-c",
            r#"
IFS= read -r ready || exit 1
status=$1
shift
(
    unset ROOMIA_ROLE ROOMIA_LEADER CLAUDECODE CODEX_THREAD_ID
    "$@"
)
printf '%s\n' "$?" > "$status"
"#,
            "sh",
        ])
        .arg(status.path())
        .arg(command.get_program())
        .args(command.get_args());
    for (key, value) in command.get_envs() {
        if let Some(value) = value {
            shell.env(key, value);
        }
    }
    // The launcher exits so the fixture shell is reparented before it starts Roomia.
    // Only async-signal-safe operations run between fork and exec.
    unsafe {
        shell.pre_exec(|| {
            match libc::fork() {
                -1 => return Err(io::Error::last_os_error()),
                0 => {}
                _ => libc::_exit(0),
            }
            if libc::setsid() < 0 || libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut launcher = shell
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    drop(shell);
    anyhow::ensure!(launcher.wait()?.success(), "terminal launcher failed");
    // The shell owns the new session and the PTY. Release it after reparenting.
    writeln!(master, "ready")?;
    let answer = std::thread::spawn(move || -> Result<()> {
        let mut reader = BufReader::new(master.try_clone()?);
        let mut line = String::new();
        while reader.read_line(&mut line).is_ok_and(|read| read > 0) {
            if let Some(rest) = line.strip_prefix("Type confirm ") {
                let code = rest
                    .split_whitespace()
                    .next()
                    .context("missing challenge code")?;
                writeln!(master, "confirm {code}")?;
            }
            line.clear();
        }
        Ok(())
    });
    let mut output = launcher.wait_with_output()?;
    answer.join().unwrap()?;
    let code: i32 = fs::read_to_string(status.path())?
        .trim()
        .parse()
        .with_context(|| {
            format!(
                "missing terminal command status: {}",
                String::from_utf8_lossy(&output.stderr)
            )
        })?;
    output.status = std::process::ExitStatus::from_raw(code << 8);
    Ok(output)
}
