//! Linux-only: `process::refuse_process_creation` refuses process creation
//! with an error (never a kill), keeps threads working, and answers `clone3`
//! with `ENOSYS` so libc falls back to `clone`.

#![cfg(target_os = "linux")]

use std::io;
use std::process::Command;

const CHILD: &str = "ROOMIA_PLATFORM_SECCOMP_CHILD";
const DONE: &str = "seccomp-child-ok";

/// The body of a child that `clone` should never have created.
extern "C" fn exit_at_once(_: *mut libc::c_void) -> libc::c_int {
    0
}

/// `clone` with `flags` is refused. The child would run on its own stack, so a
/// filter that let it through fails the assertion without corrupting this one.
fn assert_clone_refused(flags: libc::c_int) {
    // u128 keeps the top of the stack 16-byte aligned.
    let mut stack = vec![0u128; 4096];
    // SAFETY: the stack grows down from its end and outlives the child, which
    // returns at once; with CLONE_VFORK the parent also waits for it.
    let pid = unsafe {
        libc::clone(
            exit_at_once,
            stack.as_mut_ptr().add(stack.len()).cast(),
            flags,
            std::ptr::null_mut(),
        )
    };
    let error = io::Error::last_os_error();
    assert_eq!(pid, -1, "clone with flags {flags:#x} created a process");
    assert_eq!(error.raw_os_error(), Some(libc::EPERM), "flags {flags:#x}");
}

/// The `fork` and `vfork` syscalls themselves: libc's `fork` uses `clone`, so
/// it does not reach them.
#[cfg(any(target_arch = "x86_64", target_arch = "x86", target_arch = "arm"))]
fn assert_fork_syscalls_refused() {
    for nr in [libc::SYS_fork, libc::SYS_vfork] {
        // SAFETY: the filter refuses the syscall. Should it not, the child
        // exits at once; a `vfork` child would then crash this test process,
        // which also fails the test.
        let pid = unsafe { libc::syscall(nr) };
        if pid == 0 {
            // SAFETY: ends the child without running any of the test.
            unsafe { libc::_exit(0) };
        }
        let error = io::Error::last_os_error();
        assert_eq!(pid, -1, "syscall {nr} created a process");
        assert_eq!(error.raw_os_error(), Some(libc::EPERM), "syscall {nr}");
    }
}

fn child_checks() {
    roomia_platform::process::refuse_process_creation().unwrap();

    // Thread creation still works: clone with the thread flags is allowed, also
    // from a thread that inherited the filter. Such a thread cannot fork.
    let thread = std::thread::spawn(|| {
        // SAFETY: fork with no child-side work; the filter refuses it.
        let pid = unsafe { libc::fork() };
        let error = io::Error::last_os_error().raw_os_error();
        assert_eq!((pid, error), (-1, Some(libc::EPERM)));
        std::thread::spawn(|| 42).join().unwrap()
    });
    assert_eq!(thread.join().unwrap(), 42);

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

    #[cfg(any(target_arch = "x86_64", target_arch = "x86", target_arch = "arm"))]
    assert_fork_syscalls_refused();

    // clone without all three thread flags is refused: as fork, as vfork and
    // posix_spawn use it, and with two of the three flags.
    assert_clone_refused(libc::SIGCHLD);
    assert_clone_refused(libc::CLONE_VM | libc::CLONE_VFORK | libc::SIGCHLD);
    assert_clone_refused(
        libc::CLONE_VM | libc::CLONE_SIGHAND | libc::CLONE_VFORK | libc::SIGCHLD,
    );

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

    // So does execveat.
    // SAFETY: as for execve above.
    let result = unsafe {
        libc::syscall(
            libc::SYS_execveat,
            libc::AT_FDCWD,
            path.as_ptr(),
            argv.as_ptr(),
            envp.as_ptr(),
            0,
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
