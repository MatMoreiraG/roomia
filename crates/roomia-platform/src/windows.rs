//! Windows implementation: stubs using only `std`. What `std` cannot do reports
//! `ErrorKind::Unsupported` (or `None`/`false`/empty, per the neutral API); the real
//! `windows-sys` implementation comes later.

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

mod win32 {
    pub(super) use windows_sys::Win32::{
        Foundation::{
            CloseHandle, ERROR_INVALID_PARAMETER, FILETIME, HANDLE, INVALID_HANDLE_VALUE,
            WAIT_TIMEOUT,
        },
        System::{
            Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT, SetConsoleCtrlHandler},
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
                TH32CS_SNAPPROCESS,
            },
            Threading::{
                CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, GetProcessTimes, OpenProcess,
                PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
                TerminateProcess, WaitForSingleObject,
            },
        },
    };
}

/// An open process handle, closed when dropped.
struct ProcessHandle(win32::HANDLE);

impl Drop for ProcessHandle {
    fn drop(&mut self) {
        // SAFETY: the handle came from OpenProcess and is closed once.
        unsafe { win32::CloseHandle(self.0) };
    }
}

fn open_process(pid: u32, access: u32) -> Option<ProcessHandle> {
    if pid == 0 {
        return None;
    }
    // SAFETY: plain call; a null handle means failure.
    let handle = unsafe { win32::OpenProcess(access, 0, pid) };
    // Lazy, so a failed open drops nothing and its error stays readable.
    (!handle.is_null()).then(|| ProcessHandle(handle))
}

/// The creation time (FILETIME ticks) of a live `pid`. Exited processes whose handles are
/// still open elsewhere are not live.
pub(crate) fn birth(pid: u32) -> Option<u64> {
    let process = open_process(
        pid,
        win32::PROCESS_QUERY_LIMITED_INFORMATION | win32::PROCESS_SYNCHRONIZE,
    )?;
    if !is_live(&process) {
        return None;
    }
    created(&process)
}

/// Whether the process of an open handle (with `PROCESS_SYNCHRONIZE`) has not exited.
fn is_live(process: &ProcessHandle) -> bool {
    // SAFETY: the handle is open; a zero wait only polls whether the process has exited.
    unsafe { win32::WaitForSingleObject(process.0, 0) == win32::WAIT_TIMEOUT }
}

/// The creation time of the process of an open handle.
fn created(process: &ProcessHandle) -> Option<u64> {
    let zero = win32::FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
    // SAFETY: the handle is open and every out pointer is a live FILETIME.
    let ok = unsafe {
        win32::GetProcessTimes(process.0, &mut created, &mut exited, &mut kernel, &mut user)
    };
    (ok != 0).then(|| (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

pub(crate) fn is_running(pid: u32, birth_time: Option<u64>) -> bool {
    birth(pid).is_some_and(|current| birth_time.is_none_or(|birth| birth == current))
}

pub(crate) fn command_line(_pid: u32) -> Option<Vec<OsString>> {
    None
}

pub(crate) fn environment(_pid: u32) -> io::Result<Vec<OsString>> {
    Err(io::ErrorKind::Unsupported.into())
}

pub(crate) fn terminal(_pid: u32) -> io::Result<crate::process::Terminal> {
    Err(io::ErrorKind::Unsupported.into())
}

pub(crate) fn list() -> Vec<ProcInfo> {
    // SAFETY: plain call; INVALID_HANDLE_VALUE means failure.
    let snapshot = unsafe { win32::CreateToolhelp32Snapshot(win32::TH32CS_SNAPPROCESS, 0) };
    if snapshot == win32::INVALID_HANDLE_VALUE {
        return Vec::new();
    }
    let snapshot = ProcessHandle(snapshot);
    // SAFETY: an all-zero PROCESSENTRY32W is valid plain data; dwSize is set before use.
    let mut entry: win32::PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<win32::PROCESSENTRY32W>() as u32;
    let mut found = Vec::new();
    // SAFETY: the snapshot is open and `entry` is a live, sized PROCESSENTRY32W.
    let mut more = unsafe { win32::Process32FirstW(snapshot.0, &mut entry) } != 0;
    while more {
        found.push(ProcInfo {
            pid: entry.th32ProcessID,
            parent: entry.th32ParentProcessID,
            group: None,
            exited: false,
        });
        // SAFETY: as above.
        more = unsafe { win32::Process32NextW(snapshot.0, &mut entry) } != 0;
    }
    found
}

/// `pid` and its descendants. A parent id can outlive its process and be reused, so a child
/// counts only when it started after the parent it names.
fn tree(pid: u32) -> Vec<u32> {
    let processes = list();
    let mut tree = vec![pid];
    let mut index = 0;
    while let Some(&parent) = tree.get(index) {
        let parent_birth = birth(parent);
        for process in &processes {
            if process.parent == parent
                && process.pid != parent
                && !tree.contains(&process.pid)
                && birth(process.pid)
                    .zip(parent_birth)
                    .is_some_and(|(child, parent)| child >= parent)
            {
                tree.push(process.pid);
            }
        }
        index += 1;
    }
    tree
}

fn terminate(pid: u32) -> bool {
    let Some(process) = open_process(pid, win32::PROCESS_TERMINATE) else {
        return false;
    };
    // SAFETY: the handle is open with PROCESS_TERMINATE. 1 is the exit code it gets.
    unsafe { win32::TerminateProcess(process.0, 1) != 0 }
}

/// Open `pid` with `access`; `Ok(None)` when no such id exists, an error when the system
/// refuses to open it.
fn open_existing(pid: u32, access: u32) -> io::Result<Option<ProcessHandle>> {
    if pid == 0 {
        return Ok(None);
    }
    if let Some(process) = open_process(pid, access) {
        return Ok(Some(process));
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(win32::ERROR_INVALID_PARAMETER as i32) {
        Ok(None)
    } else {
        Err(error)
    }
}

/// Whether the process exited or (given `birth`) is a different process now. An error when
/// that cannot be told.
pub fn exited(pid: u32, birth: Option<u64>) -> io::Result<bool> {
    let access = win32::PROCESS_QUERY_LIMITED_INFORMATION | win32::PROCESS_SYNCHRONIZE;
    let Some(process) = open_existing(pid, access)? else {
        return Ok(true);
    };
    if !is_live(&process) {
        return Ok(true);
    }
    let current = created(&process).ok_or_else(io::Error::last_os_error)?;
    Ok(birth.is_some_and(|birth| birth != current))
}

/// A process held open, so its id cannot be given to another one.
struct Held {
    pid: u32,
    birth: u64,
    process: ProcessHandle,
}

impl Held {
    /// Ask the process to end; `false` when it still runs and the system refused.
    fn terminate(&self) -> bool {
        // SAFETY: the handle is open with PROCESS_TERMINATE. 1 is the exit code it gets.
        !is_live(&self.process) || unsafe { win32::TerminateProcess(self.process.0, 1) != 0 }
    }
}

/// Add to `held` every process started under one already in it, apart from `spare` and what
/// is under those.
fn hold_children(held: &mut Vec<Held>, spare: &[u32], access: u32) {
    loop {
        let opened: Vec<(u32, ProcessHandle)> = list()
            .into_iter()
            .filter(|entry| entry.pid != entry.parent && !spare.contains(&entry.pid))
            .filter(|entry| held.iter().any(|item| item.pid == entry.parent))
            .filter(|entry| held.iter().all(|item| item.pid != entry.pid))
            .filter_map(|entry| Some((entry.pid, open_process(entry.pid, access)?)))
            .collect();
        // An id can be reused between the listing and the open. The handles now pin the ids,
        // so a second listing gives the parents of the processes actually held.
        let confirmed = list();
        let before = held.len();
        for (pid, process) in opened {
            let parent = confirmed
                .iter()
                .find(|entry| entry.pid == pid)
                .and_then(|entry| held.iter().find(|item| item.pid == entry.parent))
                .map(|item| item.birth);
            // A parent id can name an earlier process: a child is never older than its parent.
            if let Some((parent, birth)) = parent.zip(created(&process))
                && birth >= parent
            {
                held.push(Held {
                    pid,
                    birth,
                    process,
                });
            }
        }
        if held.len() == before {
            break;
        }
    }
}

/// End the process `pid` that was created at `birth`, and everything started under it, apart
/// from this process, the processes in `spare` and what is under those. Every process is
/// checked and ended through the same open handle, so a reused id is never reached.
/// `Ok(false)` when that process is gone.
pub fn end_tree(pid: u32, birth: u64, spare: &[u32]) -> io::Result<bool> {
    if pid == std::process::id() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to end this process",
        ));
    }
    let access = win32::PROCESS_TERMINATE
        | win32::PROCESS_QUERY_LIMITED_INFORMATION
        | win32::PROCESS_SYNCHRONIZE;
    let Some(process) = open_existing(pid, access)? else {
        return Ok(false);
    };
    if !is_live(&process) {
        return Ok(false);
    }
    if created(&process).ok_or_else(io::Error::last_os_error)? != birth {
        return Ok(false);
    }
    let mut spare = spare.to_vec();
    spare.push(std::process::id());
    let mut held = vec![Held {
        pid,
        birth,
        process,
    }];
    // Collected before anything ends, while the processes in between still run.
    hold_children(&mut held, &spare, access);
    if !held[0].terminate() {
        return Err(io::Error::last_os_error());
    }
    // Again after ending them, for what was started meanwhile. Bounded, in case something
    // that could not be ended keeps starting processes.
    for _ in 0..8 {
        for item in &held {
            item.terminate();
        }
        let before = held.len();
        hold_children(&mut held, &spare, access);
        if held.len() == before {
            break;
        }
    }
    let left: Vec<String> = held
        .iter()
        // SAFETY: the handle is open; this waits up to two seconds for the exit.
        .filter(|item| unsafe {
            win32::WaitForSingleObject(item.process.0, 2000) == win32::WAIT_TIMEOUT
        })
        .map(|item| item.pid.to_string())
        .collect();
    if left.is_empty() {
        Ok(true)
    } else {
        Err(io::Error::other(format!(
            "could not end process {}",
            left.join(", ")
        )))
    }
}

/// Windows has no signals: every kind of stop terminates the process and all it started.
pub(crate) fn kill_group(pid: u32, _stop: Stop) -> io::Result<()> {
    if birth(pid).is_none() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no such process group",
        ));
    }
    let tree = tree(pid);
    let mut stopped = false;
    for member in tree {
        stopped |= terminate(member);
    }
    if stopped {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub(crate) fn stop_process(pid: u32, _stop: Stop) -> bool {
    terminate(pid)
}

pub(crate) fn pid_is_running(pid: u32) -> bool {
    birth(pid).is_some()
}

pub(crate) fn prepare_group(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(win32::CREATE_NEW_PROCESS_GROUP);
}

/// A new process group with its own hidden console, so closing the caller's console window
/// does not end it and its console children open no window.
pub(crate) fn detach(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    keep_std_handles_from_children();
    cmd.creation_flags(win32::CREATE_NEW_PROCESS_GROUP | win32::CREATE_NO_WINDOW);
}

/// [`detach`] below normal priority. What the child starts inherits that class unless it asks
/// for another. Windows has no creation flag for IO priority, so that stays as it is.
pub(crate) fn detach_background(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    detach(cmd);
    // This replaces the flags `detach` set, so they are given again.
    cmd.creation_flags(
        win32::CREATE_NEW_PROCESS_GROUP
            | win32::CREATE_NO_WINDOW
            | windows_sys::Win32::System::Threading::BELOW_NORMAL_PRIORITY_CLASS,
    );
}

/// Stop this process's own standard handles from leaking into every child it starts.
///
/// `CreateProcess` hands a child every inheritable handle of its parent, not only the stdio it
/// asked for, and handles a process inherited stay inheritable. So a detached runner started
/// by a process whose output is a pipe would hold that pipe open for its whole life, and
/// whoever reads the pipe to its end would wait for the runner as well. Children that ask for
/// inherited stdio still get it: std duplicates the handle for them.
fn keep_std_handles_from_children() {
    use windows_sys::Win32::{
        Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation},
        System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE},
    };
    for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: plain calls on this process's own standard handles; a null or invalid
        // handle only makes SetHandleInformation fail, which is ignored.
        unsafe {
            let handle = GetStdHandle(which);
            if !handle.is_null() && handle != win32::INVALID_HANDLE_VALUE {
                SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

/// `std` cannot replace the process: run the command and exit with its code.
pub(crate) fn exec_replace(mut cmd: Command) -> io::Error {
    match cmd.status() {
        Ok(status) => std::process::exit(status.code().unwrap_or(1)),
        Err(error) => error,
    }
}

static SHUTDOWN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

unsafe extern "system" fn console_stop(kind: u32) -> windows_sys::core::BOOL {
    let handler = SHUTDOWN.load(std::sync::atomic::Ordering::Relaxed);
    if handler != 0 {
        // SAFETY: only `on_shutdown` stores here, and it stores a valid `fn()`.
        let handler: fn() = unsafe { std::mem::transmute(handler) };
        handler();
    }
    // Ctrl+C and Ctrl+Break are handled; closing the console still ends the process.
    i32::from(kind == win32::CTRL_C_EVENT || kind == win32::CTRL_BREAK_EVENT)
}

/// Ctrl+C and Ctrl+Break (and closing the console) stand in for SIGINT and SIGTERM.
pub(crate) fn on_shutdown(handler: fn()) -> io::Result<()> {
    SHUTDOWN.store(handler as usize, std::sync::atomic::Ordering::Relaxed);
    // SAFETY: the routine is a static function that stays valid for the whole process.
    if unsafe { win32::SetConsoleCtrlHandler(Some(console_stop), 1) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

unsafe extern "system" fn ignore_interrupt(kind: u32) -> windows_sys::core::BOOL {
    i32::from(kind == win32::CTRL_C_EVENT || kind == win32::CTRL_BREAK_EVENT)
}

/// Ctrl+C reaches every process on the console, the child included, so the caller only has
/// to stay alive: it ignores Ctrl+C and Ctrl+Break, as Unix ignores SIGINT and SIGQUIT.
pub(crate) fn install_forwarding() -> io::Result<()> {
    // SAFETY: the routine is a static function that stays valid for the whole process.
    if unsafe { win32::SetConsoleCtrlHandler(Some(ignore_interrupt), 1) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(crate) fn record_fatal_signals(_file: &Path) -> io::Result<()> {
    unsupported("recording signals")
}

/// The child shares the console and gets its events directly: nothing to forward.
pub(crate) fn forward_stop_to(_child: u32) -> io::Result<()> {
    Ok(())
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

pub(crate) fn uptime() -> Option<std::time::Duration> {
    // SAFETY: the call takes nothing and cannot fail. It counts sleep and hibernation.
    let millis = unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() };
    Some(std::time::Duration::from_millis(millis))
}

/// The boot identifier: the System process's creation time as 16 hex digits. The kernel
/// stores it once per boot, so setting the clock does not move it, unlike a boot time worked
/// out from the uptime.
pub(crate) fn boot_id() -> Option<String> {
    static CREATED: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let created = match CREATED.get() {
        Some(&created) => created,
        None => {
            let created = system_process_created()?;
            *CREATED.get_or_init(|| created)
        }
    };
    Some(format!("{created:016x}"))
}

// Declared here: windows-sys has it only behind a feature this crate does not enable.
#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQuerySystemInformation(
        class: i32,
        information: *mut std::ffi::c_void,
        length: u32,
        returned: *mut u32,
    ) -> i32;
}

/// The start of a `SYSTEM_PROCESS_INFORMATION` entry, up to the process id.
#[repr(C)]
struct ProcessEntry {
    next_entry_offset: u32,
    number_of_threads: u32,
    reserved: [i64; 3],
    create_time: i64,
    user_time: i64,
    kernel_time: i64,
    image_name_lengths: [u16; 2],
    image_name_buffer: *const u16,
    base_priority: i32,
    unique_process_id: usize,
}

/// The creation time (FILETIME ticks) of the System process, pid 4. Any user may list it,
/// though only privileged ones may open it.
fn system_process_created() -> Option<u64> {
    const SYSTEM_PROCESS_INFORMATION: i32 = 5;
    const INFO_LENGTH_MISMATCH: i32 = 0xC000_0004_u32 as i32;
    const SYSTEM_PID: usize = 4;
    // u64 elements keep the entries aligned.
    let mut buffer = vec![0u64; 64 * 1024];
    let mut attempts = 0;
    loop {
        let length = u32::try_from(buffer.len() * 8).ok()?;
        let mut needed = 0;
        // SAFETY: the buffer holds `length` writable bytes and `needed` is a live u32.
        let status = unsafe {
            NtQuerySystemInformation(
                SYSTEM_PROCESS_INFORMATION,
                buffer.as_mut_ptr().cast(),
                length,
                &mut needed,
            )
        };
        if status >= 0 {
            break;
        }
        attempts += 1;
        if status != INFO_LENGTH_MISMATCH || attempts > 8 {
            return None;
        }
        // Room for processes started before the next call.
        buffer.resize((needed as usize).max(buffer.len() * 8) / 8 + 8 * 1024, 0);
    }
    let mut offset = 0;
    loop {
        if offset + std::mem::size_of::<ProcessEntry>() > buffer.len() * 8 {
            return None;
        }
        // SAFETY: the range was just checked to lie in the buffer, and every field is plain
        // data for which any bit pattern is valid.
        let entry = unsafe {
            buffer
                .as_ptr()
                .byte_add(offset)
                .cast::<ProcessEntry>()
                .read_unaligned()
        };
        if entry.unique_process_id == SYSTEM_PID {
            return u64::try_from(entry.create_time)
                .ok()
                .filter(|&time| time > 0);
        }
        if entry.next_entry_offset == 0 {
            return None;
        }
        offset += entry.next_entry_offset as usize;
    }
}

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

pub(crate) fn open_private_append(path: &Path, create: bool) -> io::Result<File> {
    OpenOptions::new().append(true).create(create).open(path)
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
const FILE_WRITE_ATTRIBUTES: u32 = 0x100;

pub(crate) fn set_dir_modified(dir: &Path, time: std::time::SystemTime) -> io::Result<()> {
    OpenOptions::new()
        .access_mode(FILE_WRITE_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(dir)?
        .set_modified(time)
}

pub(crate) fn sync_dir(_dir: &Path) -> io::Result<()> {
    Ok(())
}

pub(crate) fn rename_noreplace(parent: &File, source: &Path, target: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;

    fn wide(path: &Path) -> io::Result<Vec<u16>> {
        let mut name: Vec<_> = path.as_os_str().encode_wide().collect();
        if name.contains(&0) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        name.push(0);
        Ok(name)
    }

    // MoveFileExW takes paths. Check that the parent still names the directory we opened.
    let current = open_dir_nofollow(source.parent().unwrap())?;
    if handle_key(parent)? != handle_key(&current)? {
        return Err(io::Error::other("rename parent changed"));
    }
    let old = wide(source)?;
    let new = wide(target)?;
    // SAFETY: both buffers are NUL-terminated UTF-16 and live through the call.
    // Zero flags forbid both replacement and copy/delete across volumes.
    if unsafe { MoveFileExW(old.as_ptr(), new.as_ptr(), 0) } == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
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

/// Bytes this user can still write on the volume holding the folder `path`; `None` when
/// unknown.
pub(crate) fn available_space(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let mut name: Vec<u16> = path.as_os_str().encode_wide().collect();
    if name.contains(&0) {
        return None;
    }
    name.push(0);
    let mut free = 0u64;
    // SAFETY: `name` is NUL-terminated UTF-16 and `free` is a valid out pointer, both live
    // through the call; the two totals are optional and not asked for.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            name.as_ptr(),
            &mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(free)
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

/// The `sh.exe` that ships with Git for Windows, beside the `git.exe` that
/// [`crate::programs::git_path`] picked. Never one from `PATH`.
pub(crate) fn posix_shell() -> io::Result<Command> {
    if let Some(git) = crate::programs::git_path() {
        if let Some(sh) = git
            .ancestors()
            .skip(2)
            .take(1)
            .flat_map(|root| ["usr/bin/sh.exe", "bin/sh.exe"].map(|sh| root.join(sh)))
            .find(|sh| sh.is_file())
        {
            return Ok(Command::new(sh));
        }
        // A `git.exe` that is a shim has no shell beside it: ask Git where it lives,
        // `<root>\mingw64\libexec\git-core`.
        if let Ok(output) = crate::programs::git().arg("--exec-path").output()
            && output.status.success()
        {
            // Only Git's own root, never a folder further up such as `C:\`.
            let exec = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
            if let Some(sh) = exec
                .ancestors()
                .nth(3)
                .map(|root| root.join("usr/bin/sh.exe"))
                .filter(|sh| sh.is_file())
            {
                return Ok(Command::new(sh));
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "no POSIX shell found (install Git for Windows)",
    ))
}

// ---- desktop ----

/// `clip.exe` reads UTF-16 with a byte order mark.
pub(crate) fn host_name() -> Option<String> {
    std::env::var("COMPUTERNAME").ok()
}

pub(crate) fn copy_text(text: &str) -> bool {
    crate::desktop::pipe_to("clip", &[], &crate::desktop::utf16_with_bom(text))
}

// ---- load ----

/// CPU time and working set of this process, and the free physical memory.
pub(crate) fn load() -> crate::load::Load {
    use windows_sys::Win32::{
        Foundation::FILETIME,
        System::{
            ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
            SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX},
            Threading::{GetCurrentProcess, GetProcessTimes},
        },
    };

    // SAFETY: the call has no preconditions; the pseudo handle needs no closing.
    let process = unsafe { GetCurrentProcess() };
    // SAFETY: all-zero FILETIMEs are valid.
    let mut times: [FILETIME; 4] = unsafe { std::mem::zeroed() };
    let [created, exited, kernel, user] = &mut times;
    // SAFETY: the handle is this process and every out pointer is a live FILETIME.
    let timed = unsafe { GetProcessTimes(process, created, exited, kernel, user) } != 0;
    // A FILETIME span counts 100 ns steps.
    let ticks =
        |time: &FILETIME| (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
    let cpu_time = timed.then(|| Duration::from_nanos((ticks(kernel) + ticks(user)) * 100));

    // SAFETY: all-zero counters are valid.
    let mut counters: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
    counters.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    // SAFETY: `counters` is live and `cb` is its size.
    let counted = unsafe { K32GetProcessMemoryInfo(process, &mut counters, counters.cb) } != 0;

    // SAFETY: an all-zero status is valid.
    let mut memory: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    memory.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: `memory` is live and `dwLength` is its size.
    let known = unsafe { GlobalMemoryStatusEx(&mut memory) } != 0;

    crate::load::Load {
        cpu_time,
        rss_bytes: counted.then_some(counters.WorkingSetSize as u64),
        available_bytes: known.then_some(memory.ullAvailPhys),
        load_average: None,
    }
}

pub(crate) fn open(_target: &OsStr) -> io::Result<()> {
    unsupported("opening a target (needs ShellExecuteW)")
}

// ---- advisory locks ----

/// The byte that stands for the whole file. Windows locks are mandatory for the bytes they
/// cover, so the lock sits far past any data a file will hold.
const LOCK_OFFSET: u64 = 1 << 62;

fn lock_overlapped() -> windows_sys::Win32::System::IO::OVERLAPPED {
    // SAFETY: an all-zero OVERLAPPED is valid; the offset is set below.
    let mut overlapped: windows_sys::Win32::System::IO::OVERLAPPED = unsafe { std::mem::zeroed() };
    overlapped.Anonymous.Anonymous.Offset = LOCK_OFFSET as u32;
    overlapped.Anonymous.Anonymous.OffsetHigh = (LOCK_OFFSET >> 32) as u32;
    overlapped
}

pub(crate) fn lock_byte(
    file: &File,
    exclusive: bool,
    wait: bool,
) -> Result<(), std::fs::TryLockError> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::{
        Foundation::{ERROR_IO_PENDING, ERROR_LOCK_VIOLATION},
        Storage::FileSystem::{LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx},
    };
    // `flock` keeps one lock per open file: locking again replaces the lock the handle holds.
    // Windows stacks locks per handle instead, so a second lock would outlive one unlock (and
    // turning a shared lock exclusive would wait for itself). Drop the handle's lock first,
    // which is what `flock` does when it converts one.
    let _ = unlock_byte(file);
    let mut flags = 0;
    if exclusive {
        flags |= LOCKFILE_EXCLUSIVE_LOCK;
    }
    if !wait {
        flags |= LOCKFILE_FAIL_IMMEDIATELY;
    }
    let mut overlapped = lock_overlapped();
    // SAFETY: the handle is open for the life of `file`, which is synchronous, so the call
    // completes before `overlapped` goes out of scope.
    let ok = unsafe { LockFileEx(file.as_raw_handle() as _, flags, 0, 1, 0, &mut overlapped) };
    if ok != 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(code) if code == ERROR_LOCK_VIOLATION as i32 || code == ERROR_IO_PENDING as i32 => {
            Err(std::fs::TryLockError::WouldBlock)
        }
        _ => Err(std::fs::TryLockError::Error(error)),
    }
}

pub(crate) fn unlock_byte(file: &File) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::{Foundation::ERROR_NOT_LOCKED, Storage::FileSystem::UnlockFileEx};
    let mut overlapped = lock_overlapped();
    // SAFETY: as in `lock_byte`.
    if unsafe { UnlockFileEx(file.as_raw_handle() as _, 0, 1, 0, &mut overlapped) } != 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    // Unlocking an unlocked file is not an error on Unix either.
    if error.raw_os_error() == Some(ERROR_NOT_LOCKED as i32) {
        Ok(())
    } else {
        Err(error)
    }
}

#[cfg(test)]
mod boot_tests {
    #[test]
    fn detach_background_starts_the_child_below_normal() {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::Threading::{
            BELOW_NORMAL_PRIORITY_CLASS, GetPriorityClass,
        };
        let mut cmd = std::process::Command::new("cmd");
        cmd.args(["/c", "ping -n 30 127.0.0.1"])
            .stdout(std::process::Stdio::null());
        super::detach_background(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        // SAFETY: the child's handle stays open while `child` lives.
        let class = unsafe { GetPriorityClass(child.as_raw_handle()) };
        super::terminate(child.id());
        child.wait().unwrap();
        assert_eq!(class, BELOW_NORMAL_PRIORITY_CLASS);
    }

    #[test]
    fn available_space_reads_an_existing_folder_only() {
        let temp = tempfile::tempdir().unwrap();
        assert!(super::available_space(temp.path()).is_some());
        assert_eq!(super::available_space(&temp.path().join("missing")), None);
    }

    #[test]
    fn the_system_process_keeps_its_creation_time() {
        // Read twice from the system, not through the cache of `boot_id`.
        let first = super::system_process_created().expect("the System process has a time");
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert_eq!(super::system_process_created(), Some(first));
    }
}
