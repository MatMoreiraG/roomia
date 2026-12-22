//! Linux-only: `process::refuse_process_creation` refuses process creation
//! with an error (never a kill), keeps threads working, and answers `clone3`
//! with `ENOSYS` so libc falls back to `clone`.

#![cfg(target_os = "linux")]

use std::io;
use std::process::Command;

const CHILD: &str = "ROOMIA_PLATFORM_SECCOMP_CHILD";
const DONE: &str = "seccomp-child-ok";

fn child_checks() {
    roomia_platform::process::refuse_process_creation().unwrap();

    // Thread creation still works: clone with the thread flags is allowed.
    std::thread::spawn(|| {}).join().unwrap();

    // clone3 is answered with ENOSYS so libc can fall back to clone.
    // SAFETY: a plain syscall; the null arguments are never reached because
    // the filter answers first.
    let result =
        unsafe { libc::syscall(libc::SYS_clone3, std::ptr::null::<libc::c_void>(), 0usize) };
    assert_eq!(result, -1);
    assert_eq!(
        io::Error::last_os_error().raw_os_error(),
        Some(libc::ENOSYS)
    );

    // fork is refused with EPERM.
    // SAFETY: fork with no child-side work; the filter refuses it.
    let pid = unsafe { libc::fork() };
    assert_eq!(pid, -1);
    assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::EPERM));

    // Command::spawn (clone/clone3 + execve) fails instead of forking.
    let error = Command::new("true").spawn().unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EPERM));

    // execve itself returns EPERM rather than replacing the process.
    let path = std::ffi::CString::new("/bin/true").unwrap();
    let argv: [*const libc::c_char; 2] = [path.as_ptr(), std::ptr::null()];
    let envp: [*const libc::c_char; 1] = [std::ptr::null()];
    // SAFETY: plain syscall; it returns -1 because the filter refuses it.
    let result = unsafe {
        libc::syscall(
            libc::SYS_execve,
            path.as_ptr(),
            argv.as_ptr(),
            envp.as_ptr(),
        )
    };
    assert_eq!(result, -1);
    assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::EPERM));

    // On x86_64 the x32 ABI sets bit 30 of the syscall number; the audit
    // architecture cannot tell it apart, so the filter refuses the number
    // itself, even for a syscall that is otherwise allowed.
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: a plain syscall; the filter refuses the x32 number.
        let result = unsafe { libc::syscall(libc::SYS_getpid | 0x4000_0000) };
        assert_eq!(result, -1);
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::EPERM));
    }

    eprintln!("{DONE}");
}

#[test]
fn process_creation_is_refused_but_threads_still_work() {
    if std::env::var_os(CHILD).is_some() {
        child_checks();
        return;
    }
    // Re-run only this test in a child process, where the filter can be
    // installed without affecting the rest of the test binary.
    let exe = std::env::current_exe().unwrap();
    let output = Command::new(exe)
        .args([
            "--exact",
            "process_creation_is_refused_but_threads_still_work",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "child failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // The sentinel proves every check ran; a successful execve would have
    // replaced the process before printing it.
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(DONE),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
