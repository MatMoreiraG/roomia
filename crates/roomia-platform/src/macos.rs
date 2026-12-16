//! macOS process queries through libproc and `sysctl`, the counterparts of `/proc` on Linux.

use std::{
    ffi::OsString,
    io,
    mem::{MaybeUninit, size_of},
    os::unix::ffi::OsStringExt,
};

use crate::process::{ProcInfo, Terminal};

fn bsd_info(pid: u32) -> Option<libc::proc_bsdinfo> {
    let pid = i32::try_from(pid).ok().filter(|pid| *pid > 0)?;
    let mut info = MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = size_of::<libc::proc_bsdinfo>() as i32;
    // SAFETY: the buffer is a live proc_bsdinfo of `size` bytes.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    // SAFETY: proc_pidinfo filled the whole struct when it reports its full size.
    (written == size).then(|| unsafe { info.assume_init() })
}

/// The start time in microseconds, `None` for a missing or zombie process.
pub(crate) fn birth(pid: u32) -> Option<u64> {
    let info = bsd_info(pid)?;
    (info.pbi_status != libc::SZOMB)
        .then(|| info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
}

/// Whether `pid` exists and has not exited: a zombie counts as gone.
pub(crate) fn alive(pid: u32) -> bool {
    if let Some(info) = bsd_info(pid) {
        return info.pbi_status != libc::SZOMB;
    }
    if let Some(info) = short_bsd_info(pid) {
        return info.pbsi_status != libc::SZOMB;
    }
    let Ok(raw) = i32::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 only checks that the process exists.
    if unsafe { libc::kill(raw, 0) } != 0
        && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    {
        return false;
    }
    // libproc may refuse to describe a zombie that kill still finds; ps shows its state.
    std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .output()
        .map_or(true, |out| {
            out.status.success()
                && !String::from_utf8_lossy(&out.stdout)
                    .trim_start()
                    .starts_with('Z')
        })
}

/// The short BSD record, which libproc also gives for some processes the full one omits.
fn short_bsd_info(pid: u32) -> Option<libc::proc_bsdshortinfo> {
    let pid = i32::try_from(pid).ok().filter(|pid| *pid > 0)?;
    let mut info = MaybeUninit::<libc::proc_bsdshortinfo>::zeroed();
    let size = size_of::<libc::proc_bsdshortinfo>() as i32;
    // SAFETY: the buffer is a live proc_bsdshortinfo of `size` bytes.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDT_SHORTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    // SAFETY: proc_pidinfo filled the whole struct when it reports its full size.
    (written == size).then(|| unsafe { info.assume_init() })
}

/// The raw `KERN_PROCARGS2` block: argc, the executable path, then arguments and environment.
fn process_arguments(pid: u32) -> io::Result<Vec<u8>> {
    let pid = i32::try_from(pid).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX, 0];
    let mut argmax: libc::c_int = 0;
    let mut size = size_of::<libc::c_int>();
    // SAFETY: `mib` names KERN_ARGMAX and the output is a live c_int of `size` bytes.
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            2,
            (&raw mut argmax).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    let mut buffer = vec![0u8; usize::try_from(argmax).unwrap_or(0).max(4096)];
    mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut size = buffer.len();
    // SAFETY: the output buffer holds `size` bytes.
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buffer.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        let error = io::Error::last_os_error();
        // The kernel answers EINVAL for another user's process.
        return Err(if error.raw_os_error() == Some(libc::EINVAL) {
            io::Error::new(io::ErrorKind::PermissionDenied, error)
        } else {
            error
        });
    }
    buffer.truncate(size);
    Ok(buffer)
}

/// Splits a `KERN_PROCARGS2` block into the arguments and the environment.
fn split_arguments(block: &[u8]) -> Option<(Vec<Vec<u8>>, Vec<Vec<u8>>)> {
    let argc = usize::try_from(i32::from_ne_bytes(block.get(..4)?.try_into().ok()?)).ok()?;
    let rest = block.get(4..)?;
    // Skip the executable path and the NUL padding after it.
    let path_end = rest.iter().position(|byte| *byte == 0)?;
    let mut rest = &rest[path_end..];
    while let [0, tail @ ..] = rest {
        rest = tail;
    }
    let mut strings = rest.split(|byte| *byte == 0);
    let args: Vec<Vec<u8>> = strings.by_ref().take(argc).map(<[u8]>::to_vec).collect();
    if args.len() != argc {
        return None;
    }
    let env = strings
        .take_while(|entry| !entry.is_empty())
        .map(<[u8]>::to_vec)
        .collect();
    Some((args, env))
}

pub(crate) fn command_line(pid: u32) -> Option<Vec<OsString>> {
    let block = process_arguments(pid).ok()?;
    let (args, _) = split_arguments(&block)?;
    Some(args.into_iter().map(OsString::from_vec).collect())
}

/// The environment of `pid`; `PermissionDenied` for another user's process.
pub(crate) fn environment(pid: u32) -> io::Result<Vec<OsString>> {
    let block = process_arguments(pid)?;
    let (_, env) = split_arguments(&block).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "unreadable process arguments")
    })?;
    Ok(env.into_iter().map(OsString::from_vec).collect())
}

pub(crate) fn terminal(pid: u32) -> io::Result<Terminal> {
    let info = bsd_info(pid).ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
    // SAFETY: getsid has no preconditions.
    let session = unsafe { libc::getsid(pid as libc::pid_t) };
    if session < 0 {
        return Err(io::Error::last_os_error());
    }
    // NODEV (all bits set) means no controlling terminal.
    let tty = if info.e_tdev == u32::MAX {
        0
    } else {
        info.e_tdev as i32
    };
    Ok(Terminal {
        parent: info.pbi_ppid,
        group: info.pbi_pgid as i32,
        session,
        tty,
        foreground: if tty == 0 { -1 } else { info.e_tpgid as i32 },
    })
}

pub(crate) fn list() -> Vec<ProcInfo> {
    // SAFETY: a null buffer asks for the count.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    let Ok(count) = usize::try_from(count) else {
        return Vec::new();
    };
    // Room for processes started since the count.
    let mut pids = vec![0 as libc::pid_t; count + 64];
    let bytes = i32::try_from(pids.len() * size_of::<libc::pid_t>()).unwrap_or(i32::MAX);
    // SAFETY: the buffer holds `bytes` bytes of pid_t.
    let found = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
    let found = usize::try_from(found).unwrap_or(0).min(pids.len());
    pids[..found]
        .iter()
        .filter_map(|&pid| {
            let pid = u32::try_from(pid).ok()?;
            let info = bsd_info(pid)?;
            Some(ProcInfo {
                pid,
                parent: info.pbi_ppid,
                group: Some(info.pbi_pgid),
                exited: info.pbi_status == libc::SZOMB,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_this_process() {
        let pid = std::process::id();
        assert!(birth(pid).is_some());
        assert!(!command_line(pid).unwrap().is_empty());
        let env = environment(pid).unwrap();
        assert!(
            env.iter()
                .any(|entry| entry.to_string_lossy().starts_with("PATH="))
        );
        assert!(list().iter().any(|process| process.pid == pid));
        assert_eq!(
            terminal(pid).unwrap().parent,
            std::os::unix::process::parent_id()
        );
    }
}
