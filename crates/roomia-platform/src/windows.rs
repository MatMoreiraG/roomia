//! The Windows implementation: stubs that use only `std`. What `std` cannot do reports
//! `ErrorKind::Unsupported` (or `None`/`false`/empty, as the neutral API documents); the real
//! implementation (`windows-sys`) comes in a later step.

use std::{
    borrow::Cow,
    ffi::{OsStr, OsString},
    fs::{self, File, Metadata, OpenOptions},
    io,
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{Command, ExitStatus},
    thread,
    time::Duration,
};

use crate::process::{ProcInfo, Stop};

fn unsupported<T>(what: &str) -> io::Result<T> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        format!("{what} is not implemented on Windows yet"),
    ))
}

// ---- process ----

pub(crate) fn birth(_pid: u32) -> Option<u64> {
    None
}

pub(crate) fn is_running(_pid: u32, _birth: Option<u64>) -> bool {
    false
}

pub(crate) fn command_line(_pid: u32) -> Option<Vec<OsString>> {
    None
}

pub(crate) fn list() -> Vec<ProcInfo> {
    Vec::new()
}

pub(crate) fn kill_group(_pid: u32, _stop: Stop) -> io::Result<()> {
    unsupported("stopping a process group")
}

pub(crate) fn prepare_group(_cmd: &mut Command) {}

pub(crate) fn detach(_cmd: &mut Command) {}

/// `std` cannot replace the process: run the command and exit with its code.
pub(crate) fn exec_replace(mut cmd: Command) -> io::Error {
    match cmd.status() {
        Ok(status) => std::process::exit(status.code().unwrap_or(1)),
        Err(error) => error,
    }
}

pub(crate) fn on_shutdown(_handler: fn()) -> io::Result<()> {
    unsupported("shutdown handlers")
}

pub(crate) fn install_forwarding() -> io::Result<()> {
    unsupported("signal forwarding")
}

pub(crate) fn forward_stop_to(_child: u32) -> io::Result<()> {
    unsupported("signal forwarding")
}

pub(crate) fn freeze(_pid: u32) -> io::Result<()> {
    unsupported("freezing a process")
}

pub(crate) fn thaw(_pid: u32) -> io::Result<()> {
    unsupported("thawing a process")
}

pub(crate) fn exit_signal(_status: &ExitStatus) -> Option<i32> {
    None
}

// ---- fs ----

pub(crate) fn create_private_dir(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)
}

pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    fs::write(path, bytes)
}

pub(crate) fn is_private(_meta: &Metadata) -> bool {
    true
}

pub(crate) fn is_executable(path: &Path, meta: &Metadata) -> bool {
    const DEFAULT: &str = ".COM;.EXE;.BAT;.CMD";
    if !meta.is_file() {
        return false;
    }
    let Some(extension) = path.extension().and_then(OsStr::to_str) else {
        return false;
    };
    let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| DEFAULT.to_owned());
    pathext
        .split(';')
        .filter_map(|item| item.strip_prefix('.'))
        .any(|item| item.eq_ignore_ascii_case(extension))
}

pub(crate) fn executable_name(stem: &str) -> Cow<'_, str> {
    Cow::Owned(format!("{stem}.exe"))
}

pub(crate) fn set_executable(_path: &Path) -> io::Result<()> {
    Ok(())
}

/// Refuses a symlink at `path` by looking at the entry itself first; not race-free.
pub(crate) fn open_nofollow(path: &Path, options: &mut OpenOptions) -> io::Result<File> {
    if fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to open a symlink",
        ));
    }
    options.open(path)
}

pub(crate) fn file_key(_meta: &Metadata) -> Option<(u64, u64)> {
    None
}

pub(crate) fn link_count(_meta: &Metadata) -> u64 {
    1
}

pub(crate) fn allocated_bytes(meta: &Metadata) -> u64 {
    meta.file_size()
}

/// Windows cannot open a directory like a file with `std`, so lock a file in it.
pub(crate) fn open_lock_target(dir: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(".roomia.lock"))
}

/// Rename over `dest`, retrying a few times while another process holds it open.
pub(crate) fn replace(tmp: &Path, dest: &Path) -> io::Result<()> {
    let mut attempt = 0;
    loop {
        match fs::rename(tmp, dest) {
            Err(error) if attempt < 10 && error.kind() == io::ErrorKind::PermissionDenied => {
                attempt += 1;
                thread::sleep(Duration::from_millis(20));
            }
            result => return result,
        }
    }
}

pub(crate) fn canonicalize(path: &Path) -> io::Result<PathBuf> {
    path.canonicalize()
        .map(|path| crate::fs::strip_verbatim(&path))
}

pub(crate) fn path_from_bytes(bytes: &[u8]) -> Cow<'_, Path> {
    match String::from_utf8_lossy(bytes) {
        Cow::Borrowed(text) => Cow::Borrowed(Path::new(text)),
        Cow::Owned(text) => Cow::Owned(PathBuf::from(text)),
    }
}

// ---- shell ----

pub(crate) fn interactive_shell() -> OsString {
    let paths = std::env::var_os("PATH").unwrap_or_default();
    for name in ["pwsh.exe", "powershell.exe"] {
        if let Some(found) = crate::find_in_paths(name, &paths) {
            return found.into_os_string();
        }
    }
    std::env::var_os("COMSPEC").unwrap_or_else(|| "cmd.exe".into())
}

/// The `sh.exe` that ships with Git for Windows, found next to `git.exe`.
pub(crate) fn posix_shell() -> io::Result<Command> {
    let paths = std::env::var_os("PATH").unwrap_or_default();
    if let Some(git) = crate::find_in_paths("git.exe", &paths)
        && let Some(root) = git.parent().and_then(Path::parent)
    {
        for relative in ["usr/bin/sh.exe", "bin/sh.exe"] {
            let sh = root.join(relative);
            if sh.is_file() {
                return Ok(Command::new(sh));
            }
        }
    }
    if let Some(sh) = crate::find_in_paths("sh.exe", &paths) {
        return Ok(Command::new(sh));
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "no POSIX shell found (install Git for Windows)",
    ))
}

// ---- desktop ----

/// `clip.exe` reads UTF-16 with a byte order mark.
pub(crate) fn copy_text(text: &str) -> bool {
    let mut bytes = vec![0xFF, 0xFE];
    bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
    crate::desktop::pipe_to("clip.exe", &[], &bytes)
}

pub(crate) fn open(_target: &OsStr) -> io::Result<()> {
    unsupported("opening a target (needs ShellExecuteW)")
}
