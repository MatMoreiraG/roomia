//! The Windows implementation: stubs that use only `std`. What `std` cannot do reports
//! `ErrorKind::Unsupported` (or `None`/`false`/empty, as the neutral API documents); the real
//! implementation (`windows-sys`) comes in a later step.

use std::{
    borrow::Cow,
    ffi::{OsStr, OsString},
    fs::{self, File, Metadata, OpenOptions},
    io,
    os::windows::fs::{MetadataExt, OpenOptionsExt},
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

pub(crate) fn stop_process(_pid: u32, _stop: Stop) -> bool {
    false
}

pub(crate) fn pid_is_running(_pid: u32) -> bool {
    false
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

/// Windows has no controlling terminals or sessions; nothing to set up.
pub(crate) fn take_terminal(_cmd: &mut Command) {}

// ---- pty ----

pub(crate) fn open_pty(_rows: u16, _cols: u16) -> io::Result<crate::pty::Pty> {
    unsupported("a pseudo-terminal (needs ConPTY)")
}

// ---- crash ----

pub(crate) fn page_bytes() -> io::Result<u64> {
    unsupported("process page size")
}

pub(crate) fn redirect_stderr(_copy: impl FnOnce(File, File) + Send + 'static) -> io::Result<()> {
    unsupported("stderr redirection")
}

pub(crate) fn register_exit(_callback: extern "C" fn()) -> io::Result<()> {
    unsupported("the exit hook")
}

// ---- fs ----

pub(crate) fn create_private_dir(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)
}

pub(crate) fn private_dir_permissions() -> Option<fs::Permissions> {
    None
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

const FILE_ATTRIBUTE_READONLY: u32 = 0x1;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

/// Opens the directory entry itself (`FILE_FLAG_OPEN_REPARSE_POINT`), so a symlink or
/// junction is seen as one and refused rather than followed.
pub(crate) fn open_dir_nofollow(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let attributes = file.metadata()?.file_attributes();
    if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to open a symlink or junction",
        ));
    }
    if attributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            "not a directory",
        ));
    }
    Ok(file)
}

/// The new file inherits its folder's ACL, which is private under the user's profile.
pub(crate) fn create_private(options: &mut OpenOptions) -> &mut OpenOptions {
    options
}

pub(crate) fn file_mode(meta: &Metadata) -> u32 {
    let attributes = meta.file_attributes();
    let readonly = attributes & FILE_ATTRIBUTE_READONLY != 0;
    if meta.file_type().is_symlink() {
        0o120_777
    } else if meta.is_dir() {
        0o040_000 | if readonly { 0o555 } else { 0o777 }
    } else {
        0o100_000 | if readonly { 0o444 } else { 0o666 }
    }
}

/// Only the owner write bit maps to Windows: the read-only attribute.
pub(crate) fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    let mut permissions = fs::metadata(path)?.permissions();
    permissions.set_readonly(mode & 0o200 == 0);
    fs::set_permissions(path, permissions)
}

/// A FILETIME (100 ns since 1601) as seconds and nanoseconds since the Unix epoch.
fn unix_time(filetime: u64) -> (i64, i64) {
    const TICKS: i64 = 10_000_000;
    const EPOCH_DIFFERENCE: i64 = 11_644_473_600;
    let ticks = filetime as i64;
    (
        ticks.div_euclid(TICKS) - EPOCH_DIFFERENCE,
        ticks.rem_euclid(TICKS) * 100,
    )
}

/// `std` exposes no change time on Windows; the last write time stands in.
pub(crate) fn change_time(meta: &Metadata) -> (i64, i64) {
    unix_time(meta.last_write_time())
}

pub(crate) fn modified_time(meta: &Metadata) -> (i64, i64) {
    unix_time(meta.last_write_time())
}

pub(crate) fn os_str_to_bytes(text: &OsStr) -> Cow<'_, [u8]> {
    match text.to_string_lossy() {
        Cow::Borrowed(text) => Cow::Borrowed(text.as_bytes()),
        Cow::Owned(text) => Cow::Owned(text.into_bytes()),
    }
}

pub(crate) fn file_key(_meta: &Metadata) -> Option<(u64, u64)> {
    None
}

pub(crate) fn random_fill(bytes: &mut [u8]) -> io::Result<()> {
    use windows_sys::Win32::Security::Cryptography::{
        BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
    };

    for chunk in bytes.chunks_mut(u32::MAX as usize) {
        // SAFETY: the buffer and its length come from one live slice.
        let status = unsafe {
            BCryptGenRandom(
                std::ptr::null_mut(),
                chunk.as_mut_ptr(),
                chunk.len() as u32,
                BCRYPT_USE_SYSTEM_PREFERRED_RNG,
            )
        };
        if status != 0 {
            return Err(io::Error::other(format!(
                "BCryptGenRandom failed with status {status:#x}"
            )));
        }
    }
    Ok(())
}

pub(crate) fn handle_key(file: &File) -> io::Result<(u64, u64)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };

    // SAFETY: the handle is open for the life of `file`; the call only fills `info`.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    Ok((u64::from(info.dwVolumeSerialNumber), index))
}

const FILE_READ_ATTRIBUTES: u32 = 0x80;

pub(crate) fn path_key(path: &Path, follow: bool) -> io::Result<(u64, u64)> {
    let mut flags = FILE_FLAG_BACKUP_SEMANTICS;
    if !follow {
        flags |= FILE_FLAG_OPEN_REPARSE_POINT;
    }
    let file = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(flags)
        .open(path)?;
    handle_key(&file)
}

pub(crate) fn link_count(_meta: &Metadata) -> u64 {
    1
}

pub(crate) fn allocated_bytes(meta: &Metadata) -> u64 {
    meta.file_size()
}

/// Windows cannot lock a directory, so lock a named stream of it, which listings (and git)
/// never show. File systems without named streams (FAT, some network shares) get a
/// `.roomia.lock` file in the directory instead.
pub(crate) fn open_lock_target(dir: &Path) -> io::Result<File> {
    let open = |path: &Path| {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
    };
    if !fs::metadata(dir)?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            "not a directory",
        ));
    }
    let mut stream = dir.as_os_str().to_owned();
    stream.push(":roomia.lock");
    match open(Path::new(&stream)) {
        Ok(file) => Ok(file),
        Err(_) => open(&dir.join(".roomia.lock")),
    }
}

/// `std` cannot open a directory to flush it on Windows, and NTFS commits renames itself.
pub(crate) fn sync_dir(_dir: &Path) -> io::Result<()> {
    Ok(())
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
