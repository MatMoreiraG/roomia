#[cfg(unix)]
use std::{
    fs,
    io::Write,
    process::{Command, Stdio},
};

#[cfg(unix)]
use anyhow::{Context, Result};

#[cfg(unix)]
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
    let slave = open_slave(fd, flags)
        .with_context(|| format!("cannot open PTY slave: {}", io::Error::last_os_error()))?;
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
            if libc::setsid() < 0 || libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as _, 0) < 0 {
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
    let drain = std::thread::spawn(move || {
        // The master reports EIO when the shell closes the slave.
        let _ = io::copy(&mut master, &mut io::sink());
    });
    let mut output = launcher.wait_with_output()?;
    drain.join().unwrap();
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

#[cfg(target_os = "linux")]
fn open_slave(master: libc::c_int, flags: libc::c_int) -> std::io::Result<fs::File> {
    use std::os::fd::FromRawFd;

    let slave = unsafe { libc::ioctl(master, libc::TIOCGPTPEER, flags) };
    if slave < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { fs::File::from_raw_fd(slave) })
}

/// macOS has no `TIOCGPTPEER`: ask the master for the slave's name and open it.
#[cfg(all(unix, not(target_os = "linux")))]
fn open_slave(master: libc::c_int, flags: libc::c_int) -> std::io::Result<fs::File> {
    use std::{
        ffi::CStr,
        os::{fd::FromRawFd, unix::ffi::OsStrExt},
    };

    let mut name = [0 as libc::c_char; 128];
    if unsafe { libc::ioctl(master, libc::TIOCPTYGNAME as _, name.as_mut_ptr()) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let path = unsafe { CStr::from_ptr(name.as_ptr()) };
    let path = std::path::Path::new(std::ffi::OsStr::from_bytes(path.to_bytes()));
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let slave = unsafe { libc::open(path.as_ptr(), flags) };
    if slave < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { fs::File::from_raw_fd(slave) })
}
