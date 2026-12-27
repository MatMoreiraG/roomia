//! What the Windows check of a user's own terminal asks the system: the console this process
//! reads, who else is attached to it, the desktop shell, and each ancestor's parent, start
//! time, image, arguments and environment. The rules are in `roomia-core`.
//!
//! These are separate from [`crate::process`] on purpose: nothing else on Windows may start to
//! depend on reading another process's memory.

use std::{
    ffi::{OsString, c_void},
    fs::{File, OpenOptions},
    io,
    os::windows::ffi::OsStringExt,
    path::PathBuf,
};

use windows_sys::{
    Wdk::System::Threading::{NtQueryInformationProcess, ProcessBasicInformation},
    Win32::{
        Foundation::{CloseHandle, HANDLE},
        System::{
            Console::{
                GetConsoleMode, GetConsoleProcessList, GetStdHandle, STD_INPUT_HANDLE,
                WriteConsoleW,
            },
            Diagnostics::Debug::ReadProcessMemory,
            SystemInformation::GetSystemWindowsDirectoryW,
            Threading::{
                IsWow64Process, OpenProcess, PROCESS_BASIC_INFORMATION, PROCESS_QUERY_INFORMATION,
                PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_READ, QueryFullProcessImageNameW,
            },
        },
        UI::WindowsAndMessaging::{GetShellWindow, GetWindowThreadProcessId},
    },
};

/// The console this process's standard input reads.
pub struct Console {
    /// `CONIN$`: what is typed at the console.
    pub input: File,
    /// `CONOUT$`: the console's screen, whatever standard output was redirected to.
    pub output: Screen,
}

/// Writes to the console as UTF-16, so the code page cannot garble the text.
pub struct Screen(File);

impl io::Write for Screen {
    /// Takes all of `bytes`, which is expected to hold whole UTF-8 characters, as `write!`
    /// passes them.
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        use std::os::windows::io::AsRawHandle;

        let text: Vec<u16> = String::from_utf8_lossy(bytes).encode_utf16().collect();
        let mut rest = text.as_slice();
        while !rest.is_empty() {
            let mut written = 0;
            // SAFETY: the handle is open and the pointer and length name a live slice.
            let ok = unsafe {
                WriteConsoleW(
                    self.0.as_raw_handle(),
                    rest.as_ptr(),
                    rest.len().min(8192) as u32,
                    &mut written,
                    std::ptr::null(),
                )
            };
            if ok == 0 || written == 0 {
                return Err(io::Error::last_os_error());
            }
            rest = &rest[(written as usize).min(rest.len())..];
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Fails unless standard input is a console: a pipe, a file and `NUL` are not.
pub fn open() -> io::Result<Console> {
    let mut mode = 0;
    // SAFETY: plain queries; a null or invalid handle only makes GetConsoleMode fail.
    if unsafe { GetConsoleMode(GetStdHandle(STD_INPUT_HANDLE), &mut mode) } == 0 {
        return Err(io::Error::other("standard input is not a console"));
    }
    let open = |name: &str| OpenOptions::new().read(true).write(true).open(name);
    Ok(Console {
        input: open("CONIN$")?,
        output: Screen(open("CONOUT$")?),
    })
}

/// The ids of the processes attached to this process's console, itself included.
pub fn attached() -> io::Result<Vec<u32>> {
    let mut ids = vec![0u32; 64];
    loop {
        // SAFETY: the pointer and length name a live buffer.
        let count = unsafe { GetConsoleProcessList(ids.as_mut_ptr(), ids.len() as u32) } as usize;
        if count == 0 {
            return Err(io::Error::last_os_error());
        }
        if count <= ids.len() {
            ids.truncate(count);
            return Ok(ids);
        }
        ids.resize(count, 0);
    }
}

/// The process of the desktop shell: the owner of the shell window, and only when it runs the
/// Explorer in the Windows folder. Fails where there is no desktop, as in a service.
pub fn shell() -> io::Result<u32> {
    let mut pid = 0;
    // SAFETY: plain calls; a null window leaves `pid` at 0.
    unsafe { GetWindowThreadProcessId(GetShellWindow(), &mut pid) };
    if pid == 0 {
        return Err(io::Error::other("there is no desktop shell"));
    }
    let mut folder = [0u16; 260];
    // SAFETY: the pointer and length name a live buffer.
    let length =
        unsafe { GetSystemWindowsDirectoryW(folder.as_mut_ptr(), folder.len() as u32) } as usize;
    if length == 0 || length >= folder.len() {
        return Err(io::Error::last_os_error());
    }
    let explorer = PathBuf::from(OsString::from_wide(&folder[..length])).join("explorer.exe");
    let image = image(&open_process(pid, PROCESS_QUERY_LIMITED_INFORMATION)?)?;
    if !image.as_os_str().eq_ignore_ascii_case(explorer.as_os_str()) {
        return Err(io::Error::other("the desktop shell is not Explorer"));
    }
    Ok(pid)
}

/// One process, as the terminal check reads it.
#[derive(Clone, Debug, Default)]
pub struct Process {
    /// The id it was created under. The process that had it may be gone and the id reused.
    pub parent: u32,
    /// Start time, as [`crate::process::birth`] reports it.
    pub birth: u64,
    pub image: PathBuf,
    pub command_line: OsString,
    /// `NAME=value` entries.
    pub environment: Vec<OsString>,
}

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the handle came from OpenProcess and is closed once.
        unsafe { CloseHandle(self.0) };
    }
}

fn open_process(pid: u32, access: u32) -> io::Result<Handle> {
    // SAFETY: plain call; a null handle means failure.
    let handle = unsafe { OpenProcess(access, 0, pid) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    Ok(Handle(handle))
}

fn image(process: &Handle) -> io::Result<PathBuf> {
    let mut name = vec![0u16; 32768];
    let mut length = name.len() as u32;
    // SAFETY: the handle is open and `length` holds the size of the live buffer.
    if unsafe { QueryFullProcessImageNameW(process.0, 0, name.as_mut_ptr(), &mut length) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(OsString::from_wide(&name[..length as usize]).into())
}

/// Reads live process `pid`. Fails for an exited one, one this user may not read, and a 32-bit
/// one, whose memory is laid out otherwise.
///
/// The arguments and environment come from the process's own memory, at the offsets of the
/// 64-bit `PEB` and `RTL_USER_PROCESS_PARAMETERS`, which Windows does not document as stable.
/// The process can rewrite them.
pub fn inspect(pid: u32) -> io::Result<Process> {
    if cfg!(not(target_pointer_width = "64")) {
        return Err(io::ErrorKind::Unsupported.into());
    }
    let process = open_process(pid, PROCESS_QUERY_INFORMATION | PROCESS_VM_READ)?;
    let birth = crate::process::birth(pid).ok_or_else(|| io::Error::other("the process exited"))?;
    let mut wow64 = 0;
    // SAFETY: the handle is open and the out pointer is live.
    if unsafe { IsWow64Process(process.0, &mut wow64) } == 0 || wow64 != 0 {
        return Err(io::Error::other("a 32-bit process cannot be read"));
    }
    // SAFETY: an all-zero PROCESS_BASIC_INFORMATION is valid plain data.
    let mut basic: PROCESS_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: the handle is open and the pointer and size name the live struct.
    let status = unsafe {
        NtQueryInformationProcess(
            process.0,
            ProcessBasicInformation,
            (&raw mut basic).cast::<c_void>(),
            size_of::<PROCESS_BASIC_INFORMATION>() as u32,
            std::ptr::null_mut(),
        )
    };
    if status < 0 {
        return Err(io::Error::other(format!(
            "NtQueryInformationProcess failed with status {status:#x}"
        )));
    }

    // PEB.ProcessParameters, then its CommandLine, Environment and EnvironmentSize.
    let parameters = read_u64(&process, basic.PebBaseAddress as u64 + 0x20)?;
    let command_length = read(&process, parameters + 0x70, 2)?;
    let command_length = u16::from_le_bytes([command_length[0], command_length[1]]);
    let command_line = read(
        &process,
        read_u64(&process, parameters + 0x78)?,
        command_length.into(),
    )?;
    let size = read_u64(&process, parameters + 0x3f0)?;
    if size > 1 << 20 {
        return Err(io::Error::other("the environment block is too large"));
    }
    let block = read(
        &process,
        read_u64(&process, parameters + 0x80)?,
        size as usize,
    )?;

    Ok(Process {
        parent: basic.InheritedFromUniqueProcessId as u32,
        birth,
        image: image(&process)?,
        command_line: OsString::from_wide(&utf16(&command_line)),
        environment: utf16(&block)
            .split(|&unit| unit == 0)
            .take_while(|entry| !entry.is_empty())
            .map(OsString::from_wide)
            .collect(),
    })
}

fn utf16(bytes: &[u8]) -> Vec<u16> {
    let pairs = bytes.as_chunks::<2>().0;
    pairs.iter().map(|&pair| u16::from_le_bytes(pair)).collect()
}

fn read(process: &Handle, address: u64, length: usize) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0; length];
    if length == 0 {
        return Ok(bytes);
    }
    let mut read = 0;
    // SAFETY: the handle is open with PROCESS_VM_READ and the buffer holds `length` bytes. An
    // address that is not mapped in the other process only makes the call fail.
    let ok = unsafe {
        ReadProcessMemory(
            process.0,
            address as *const c_void,
            bytes.as_mut_ptr().cast(),
            length,
            &mut read,
        )
    };
    if ok == 0 || read != length {
        return Err(io::Error::last_os_error());
    }
    Ok(bytes)
}

fn read_u64(process: &Handle, address: u64) -> io::Result<u64> {
    let bytes = read(process, address, 8)?;
    Ok(u64::from_le_bytes(bytes.try_into().expect("eight bytes")))
}

#[cfg(test)]
mod tests {
    use std::process::{Command, Stdio};

    use super::*;

    /// Proves the memory offsets on the Windows that runs the tests.
    #[test]
    fn inspect_reads_a_child() {
        let mut child = Command::new("cmd")
            .args(["/d", "/c", "set /p wait="])
            .env("ROOMIA_CONSOLE_TEST", "marker")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let read = inspect(child.id());
        child.kill().unwrap();
        child.wait().unwrap();

        let read = read.unwrap();
        assert_eq!(read.parent, std::process::id());
        assert!(read.birth >= inspect(std::process::id()).unwrap().birth);
        assert!(
            read.image
                .file_name()
                .unwrap()
                .eq_ignore_ascii_case("cmd.exe")
        );
        assert!(read.command_line.to_string_lossy().contains("set /p wait="));
        assert!(
            read.environment
                .contains(&"ROOMIA_CONSOLE_TEST=marker".into())
        );
    }

    #[test]
    fn a_missing_process_cannot_be_read() {
        assert!(inspect(u32::MAX).is_err());
    }
}
