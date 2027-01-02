use super::{Execution, Stop};
use crate::{Limits, Runtime, digest};
use anyhow::{Context, Result, bail, ensure};
// The parent selects the Linux backend. The workspace checks Unix APIs
// in each source file independently, so guard those items locally too.
#[cfg(unix)]
use std::os::{
    fd::AsRawFd,
    unix::{
        fs::{FileExt, MetadataExt},
        process::CommandExt,
    },
};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read, Seek, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

const BWRAP: &str = "/usr/bin/bwrap";

// Only the installed system interpreter is inspected. Never run ldd or any
// interpreter outside isolation against a path from the submission.
pub(crate) struct Sandbox {
    binary: &'static str,
    libs: BTreeMap<String, PathBuf>,
    stdlib: Option<PathBuf>,
    pub version: String,
    pub environment: BTreeMap<String, String>,
}

fn system_output(path: &str, args: &[&str]) -> Result<String> {
    let output = Command::new(path)
        .env_clear()
        .current_dir("/")
        .args(args)
        .output()?;
    ensure!(
        output.status.success(),
        "cannot inspect {path}: {} {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

/// Node and its libraries are over 100 MB, so hash each installed file once
/// per process. Any write to a file changes its ctime and so its key.
#[cfg(unix)]
fn system_digest(path: &Path) -> Result<String> {
    type Key = (u64, u64, u64, i64, i64);
    static SEEN: Mutex<BTreeMap<Key, String>> = Mutex::new(BTreeMap::new());
    let mut file = File::open(path)?;
    let m = file.metadata()?;
    let key = (m.dev(), m.ino(), m.len(), m.ctime(), m.ctime_nsec());
    let mut seen = SEEN.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(hash) = seen.get(&key) {
        return Ok(hash.clone());
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let hash = digest(&bytes);
    seen.insert(key, hash.clone());
    Ok(hash)
}

fn version(s: &str) -> Result<[u32; 3]> {
    let mut parts = [0; 3];
    for (i, item) in s.split('.').enumerate() {
        ensure!(i < 3, "invalid runtime version");
        parts[i] = item.parse()?;
    }
    Ok(parts)
}

#[cfg(unix)]
impl Sandbox {
    pub fn new(rt: &Runtime) -> Result<Self> {
        let (binary, actual, stdlib) = match rt.name.as_str() {
            "python3" => {
                let binary = "/usr/bin/python3";
                let actual = system_output(
                    binary,
                    &[
                        "-I",
                        "-B",
                        "-S",
                        "-c",
                        "import sys; print('.'.join(map(str,sys.version_info[:3])))",
                    ],
                )?;
                ensure!(
                    version(&actual)? >= version(&rt.min)?,
                    "Python below {}",
                    rt.min
                );
                let root = system_output(
                    binary,
                    &["-I", "-B", "-S", "-c", "import sys; print(sys._stdlib_dir)"],
                )?;
                let stdlib = PathBuf::from(root);
                ensure!(
                    stdlib.is_dir()
                        && stdlib.starts_with("/usr")
                        && stdlib
                            .file_name()
                            .is_some_and(|p| p.to_string_lossy().starts_with("python3.")),
                    "unsupported Python layout"
                );
                (binary, actual, Some(stdlib))
            }
            "node" => {
                let binary = "/usr/bin/node";
                let actual = system_output(binary, &["--version"])?;
                let actual = actual.trim_start_matches('v').to_owned();
                ensure!(
                    version(&actual)? >= version(&rt.min)?,
                    "Node below {}",
                    rt.min
                );
                (binary, actual, None)
            }
            "sh" if rt.min == "0" => ("/usr/bin/sh", digest(&fs::read("/usr/bin/sh")?), None),
            _ => bail!("unsupported runtime {}", rt.name),
        };
        let mut libs = BTreeMap::new();
        for line in system_output("/usr/bin/ldd", &[binary])?.lines() {
            let mut fields = line.split_whitespace();
            let Some(first) = fields.next() else { continue };
            let resolved = if fields.next() == Some("=>") {
                fields.next().unwrap_or("")
            } else {
                first
            };
            if !resolved.starts_with('/') {
                continue;
            }
            let source = PathBuf::from(resolved);
            libs.insert(resolved.to_owned(), source.clone());
            // The ELF interpreter is requested by its original, possibly
            // symlinked name even on a merged /usr filesystem.
            if first.starts_with('/') {
                libs.insert(first.to_owned(), source);
            }
        }
        ensure!(!libs.is_empty(), "no runtime libraries found");
        let mut environment = BTreeMap::from([
            ("sandbox".into(), "bwrap-single-process@1".into()),
            (
                "kernel".into(),
                fs::read_to_string("/proc/sys/kernel/osrelease")?,
            ),
            ("bwrap".into(), system_digest(Path::new(BWRAP))?),
            (binary.into(), system_digest(Path::new(binary))?),
        ]);
        for (dest, source) in &libs {
            environment.insert(dest.clone(), system_digest(source)?);
        }
        Ok(Self {
            binary,
            libs,
            stdlib,
            version: actual,
            environment,
        })
    }

    pub fn run(
        &self,
        submission: &Path,
        scratch: &Path,
        entry: Option<&str>,
        input: &[u8],
        limits: &Limits,
    ) -> Result<Execution> {
        let mut cmd = Command::new(BWRAP);
        cmd.env_clear().current_dir("/").process_group(0).args([
            "--unshare-all",
            "--unshare-user",
            "--disable-userns",
            "--die-with-parent",
            "--as-pid-1",
            "--cap-drop",
            "ALL",
            "--clearenv",
            "--setenv",
            "LC_ALL",
            "C",
            "--setenv",
            "TZ",
            "UTC",
            "--ro-bind",
            self.binary,
            self.binary,
        ]);
        for (target, source) in &self.libs {
            cmd.arg("--ro-bind").arg(source).arg(target);
        }
        if let Some(root) = &self.stdlib {
            cmd.arg("--ro-bind").arg(root).arg(root);
            for name in ["site-packages", "dist-packages"] {
                let packages = root.join(name);
                if packages.is_dir() {
                    cmd.arg("--tmpfs")
                        .arg(&packages)
                        .arg("--remount-ro")
                        .arg(packages);
                }
            }
        }
        cmd.arg("--ro-bind")
            .arg(submission)
            .arg("/submission")
            .arg("--bind")
            .arg(scratch)
            .arg("/scratch")
            .args(["--chdir", "/scratch", "--remount-ro", "/"]);
        let node = self.binary == "/usr/bin/node";
        let filter = filter(node)?;
        let info = tempfile::tempfile()?;
        let fds = [filter.as_raw_fd(), info.as_raw_fd()];
        cmd.arg("--seccomp")
            .arg(fds[0].to_string())
            .arg("--json-status-fd")
            .arg(fds[1].to_string())
            .arg("--")
            .arg(self.binary);
        if self.stdlib.is_some() {
            cmd.args(["-I", "-S", "-B"]);
        }
        match entry {
            Some(path) => {
                cmd.arg(format!("/submission/{path}"));
            }
            None if node => {
                cmd.args(["-e", ""]);
            }
            None => {
                cmd.args(["-c", if self.stdlib.is_some() { "pass" } else { ":" }]);
            }
        }
        let mut stdin = tempfile::NamedTempFile::new()?;
        stdin.write_all(input)?;
        cmd.stdin(File::open(stdin.path())?)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        roomia_platform::process::close_extra_fds_on_exec(&mut cmd);
        let caps = [
            (libc::RLIMIT_AS, limits.memory_mib * 1024 * 1024),
            (libc::RLIMIT_CORE, 0),
            (libc::RLIMIT_CPU, limits.cpu_ms.div_ceil(1000)),
            (libc::RLIMIT_FSIZE, limits.output_bytes.max(4096)),
        ];
        // SAFETY: only async-signal-safe calls in the child. The filter and
        // status files remain open in the parent through spawn.
        unsafe {
            cmd.pre_exec(move || {
                for fd in fds {
                    if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                }
                for (resource, cap) in caps {
                    let r = libc::rlimit {
                        rlim_cur: cap,
                        rlim_max: cap,
                    };
                    if libc::setrlimit(resource, &r) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        supervise(cmd.spawn()?, info, limits)
    }
}

// Classic BPF, installed by bubblewrap immediately before exec. Permit one
// process even if the manifest allows more. RLIMIT_NPROC counts the host UID
// and would make the outcome depend on unrelated desktop processes. Node
// cannot start without threads, so `threads` admits clone for those alone.
#[cfg(unix)]
fn filter(threads: bool) -> Result<File> {
    #[cfg(target_arch = "x86_64")]
    const ARCH: u32 = 0xc000003e;
    #[cfg(target_arch = "aarch64")]
    const ARCH: u32 = 0xc00000b7;
    const KILL: u32 = 0x80000000;
    let mut file = tempfile::tempfile()?;
    let mut push = |op: u16, yes: u8, no: u8, k: u32| -> io::Result<()> {
        file.write_all(&op.to_ne_bytes())?;
        file.write_all(&[yes, no])?;
        file.write_all(&k.to_ne_bytes())
    };
    push(0x20, 0, 0, 4)?; // seccomp_data.arch
    push(0x15, 1, 0, ARCH)?;
    push(0x06, 0, 0, KILL)?;
    push(0x20, 0, 0, 0)?; // seccomp_data.nr
    push(0x35, 0, 1, 0x40000000)?; // reject x32 ABI
    push(0x06, 0, 0, KILL)?;
    // libc can probe the name-service cache during interpreter startup.
    // Refuse sockets with EPERM so the probe can fall back to local files.
    for nr in [libc::SYS_socket, libc::SYS_socketpair] {
        push(0x15, 0, 1, nr as u32)?;
        push(0x06, 0, 0, 0x00050000 | libc::EPERM as u32)?;
    }
    if threads {
        // Refuse these with ENOSYS. The flags of clone3 are behind a pointer
        // the filter cannot read, and libc falls back to clone. Node probes
        // io_uring at startup and falls back to epoll.
        for nr in [libc::SYS_clone3, libc::SYS_io_uring_setup] {
            push(0x15, 0, 1, nr as u32)?;
            push(0x06, 0, 0, 0x00050000 | libc::ENOSYS as u32)?;
        }
        push(0x15, 0, 4, libc::SYS_clone as u32)?;
        push(0x20, 0, 0, 16)?; // low half of the clone flags
        push(0x45, 0, 1, libc::CLONE_THREAD as u32)?;
        push(0x06, 0, 0, 0x7fff0000)?;
        push(0x06, 0, 0, KILL)?;
    }
    for nr in [
        #[cfg(target_arch = "x86_64")]
        libc::SYS_fork,
        #[cfg(target_arch = "x86_64")]
        libc::SYS_vfork,
        libc::SYS_clone,
        libc::SYS_clone3,
        libc::SYS_unshare,
        libc::SYS_setns,
        libc::SYS_setsid,
        libc::SYS_setpgid,
        libc::SYS_io_uring_setup,
        libc::SYS_ptrace,
        libc::SYS_mount,
        libc::SYS_bpf,
        libc::SYS_fallocate,
        libc::SYS_keyctl,
        libc::SYS_add_key,
        libc::SYS_request_key,
    ] {
        push(0x15, 0, 1, nr as u32)?;
        push(0x06, 0, 0, KILL)?;
    }
    push(0x06, 0, 0, 0x7fff0000)?; // SECCOMP_RET_ALLOW
    file.rewind()?;
    Ok(file)
}

struct Guard(Child);
#[cfg(unix)]
impl Drop for Guard {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            // SAFETY: the unreaped supervisor leads this private process
            // group. The seccomp policy forbids the payload leaving it.
            unsafe {
                libc::kill(-(self.0.id() as i32), libc::SIGKILL);
            }
            let _ = self.0.wait();
        }
    }
}

#[cfg(unix)]
fn nonblocking(pipe: &impl AsRawFd) -> io::Result<()> {
    // SAFETY: the pipe is live and owned by this invocation.
    if unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn drain(pipe: &mut impl Read, out: &mut Vec<u8>, remaining: &mut u64) -> io::Result<()> {
    let before = out.len();
    match pipe.take(*remaining).read_to_end(out) {
        Err(e) if e.kind() != io::ErrorKind::WouldBlock => return Err(e),
        _ => {}
    }
    *remaining -= (out.len() - before) as u64;
    Ok(())
}

// Only the supervisor can write this file. The sandbox cannot supply a PID.
#[cfg(unix)]
fn status(file: &File) -> Result<(Option<i32>, Option<i32>)> {
    let mut data = [0; 4096];
    let n = file.read_at(&mut data, 0)?;
    let (mut pid, mut code) = (None, None);
    for line in data[..n].split_inclusive(|&c| c == b'\n') {
        if !line.ends_with(b"\n") {
            continue;
        }
        let value: serde_json::Value = serde_json::from_slice(line)?;
        let field = |key: &str| value[key].as_i64().and_then(|v| i32::try_from(v).ok());
        pid = pid.or_else(|| field("child-pid"));
        code = code.or_else(|| field("exit-code"));
    }
    Ok((pid, code))
}

#[cfg(unix)]
fn exhausted(pid: i32, ms: u64) -> bool {
    let mut id = 0;
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: both pointers point to writable values of the required type.
    unsafe {
        libc::clock_getcpuclockid(pid, &mut id) == 0
            && libc::clock_gettime(id, &mut time) == 0
            && Duration::new(time.tv_sec as u64, time.tv_nsec as u32) >= Duration::from_millis(ms)
    }
}

fn supervise(child: Child, info: File, limits: &Limits) -> Result<Execution> {
    let mut guard = Guard(child);
    let child = &mut guard.0;
    let start = Instant::now();
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    nonblocking(&stdout)?;
    nonblocking(&stderr)?;
    let mut out = Execution::default();
    let mut remaining = limits.output_bytes + 1;
    loop {
        let done = child.try_wait()?;
        drain(&mut stdout, &mut out.stdout, &mut remaining)?;
        drain(&mut stderr, &mut out.stderr, &mut remaining)?;
        let (pid, code) = status(&info)?;
        out.pid = pid;
        if remaining == 0 {
            out.stop = Stop::Output;
            if out.stderr.pop().is_none() {
                out.stdout.pop();
            }
        } else if let Some(exit) = done {
            out.code = Some(code.with_context(|| {
                format!(
                    "isolation unavailable: bwrap ended with {exit}: {}",
                    String::from_utf8_lossy(&out.stderr)
                )
            })?);
            break;
        } else if start.elapsed() >= Duration::from_millis(limits.wall_ms) {
            out.stop = Stop::Wall;
        } else if pid.is_some_and(|n| exhausted(n, limits.cpu_ms)) {
            out.stop = Stop::Cpu;
        } else {
            std::thread::sleep(Duration::from_millis(2));
            continue;
        }
        // Leave the monitor alive to reap PID 1. Verify parentage after
        // obtaining a stable handle so PID reuse cannot target another job.
        if done.is_none()
            && let Some(pid) = pid
        {
            kill_payload(pid, child.id());
            // The monitor reports the signal and reaps its child before
            // exiting. Fall back to group termination on setup failure.
            let deadline = Instant::now() + Duration::from_millis(250);
            while child.try_wait()?.is_none() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        break;
    }
    Ok(out)
}

#[cfg(unix)]
fn kill_payload(pid: i32, parent: u32) {
    use std::os::fd::{FromRawFd, OwnedFd};
    // SAFETY: pidfd_open returns either a new owned fd or -1.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd < 0 {
        return;
    }
    // SAFETY: acquired above, owned exactly once.
    let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    if fs::read_to_string(format!("/proc/{parent}/task/{parent}/children"))
        .is_ok_and(|s| s.split_whitespace().any(|p| p.parse::<i32>() == Ok(pid)))
    {
        // SAFETY: sending SIGKILL through the verified handle needs no siginfo.
        unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                fd.as_raw_fd(),
                libc::SIGKILL,
                0usize,
                0,
            );
        }
    }
}
