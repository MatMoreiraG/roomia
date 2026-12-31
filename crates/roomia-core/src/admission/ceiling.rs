//! Keep the runner outside the workload's cgroup so it can report a memory kill.
//! Only a fixed helper sees the session bus. The workload still starts with its
//! original environment, sandbox, pipes and process group.
use super::{Cost, Policy};
use std::{io, process::Command};

const MIB: u64 = 1024 * 1024;

// Allow cold builds to exceed their estimate, but never spend the reserve.
// Even the first command (which admission always lets through) gets a limit.
fn budget(available: u64, reserve: u64, peak: u64) -> u64 {
    available
        .saturating_sub(reserve)
        .min(peak.saturating_mul(2).max(4096))
        .max(1)
}

// Other jobs may not yet be using what admission promised them. Exclude this
// runner's own reservation without charging resident memory a second time.
fn outstanding() -> io::Result<u64> {
    let Some(dir) = super::machine_dir() else {
        return Ok(0);
    };
    let _lock = super::lock_ledger(&dir)?;
    let mut entries = super::live_reservations(&dir, super::birth)?;
    entries.retain(|&(pid, _)| pid != std::process::id());
    Ok(super::unused_mb(
        &entries,
        crate::platform::separate_trees_rss_mb,
    ))
}

pub(crate) struct Ceiling {
    mb: u64,
    #[cfg(target_os = "linux")]
    scope: linux::Scope,
}

impl Ceiling {
    pub(crate) fn prepare(
        cmd: &mut Command,
        kind: &str,
        policy: &Policy,
        cost: &Cost,
    ) -> Option<Self> {
        match Self::new(policy, cost).and_then(|mut limit| {
            limit.attach(cmd)?;
            Ok(limit)
        }) {
            Ok(limit) => Some(limit),
            Err(error) => {
                crate::jobs::record_ceiling(kind, format!("memory ceiling unavailable: {error}"));
                None
            }
        }
    }

    fn new(policy: &Policy, cost: &Cost) -> io::Result<Self> {
        let free = crate::platform::available_memory().ok_or_else(|| {
            io::Error::new(io::ErrorKind::Unsupported, "no available memory reading")
        })?;
        let reserve = policy
            .reserve_desktop_mb
            .saturating_add(outstanding().unwrap_or_default());
        let mb = budget(free / MIB, reserve, cost.peak_mb);
        #[cfg(target_os = "linux")]
        return Ok(Self {
            mb,
            scope: linux::Scope::start(mb * MIB)?,
        });
        #[cfg(not(target_os = "linux"))]
        {
            let _ = mb;
            Err(io::ErrorKind::Unsupported.into())
        }
    }

    fn attach(&mut self, _cmd: &mut Command) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        self.scope.attach(_cmd)?;
        Ok(())
    }

    pub(crate) fn stopped(self, kind: &str) -> Option<String> {
        #[cfg(target_os = "linux")]
        {
            if self.scope.join_failed() {
                crate::jobs::record_ceiling(
                    kind,
                    "memory ceiling unavailable: could not join cgroup".into(),
                );
            } else if self.scope.killed() {
                let reason = format!(
                    "{kind} stopped after exceeding the {} MiB memory ceiling",
                    self.mb
                );
                crate::jobs::record_ceiling(kind, reason.clone());
                return Some(reason);
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (kind, self.mb);
        None
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use nix::poll::{PollFd, PollFlags, poll};
    use std::{
        fs,
        io::{BufRead, BufReader},
        os::{
            fd::{AsFd, AsRawFd},
            unix::{net::UnixDatagram, process::CommandExt},
        },
        path::PathBuf,
        process::{Child, Stdio},
    };

    pub(super) struct Scope {
        helper: Child,
        errors: Option<UnixDatagram>,
        group: PathBuf,
    }

    impl Drop for Scope {
        fn drop(&mut self) {
            if !self.group.as_os_str().is_empty() {
                let _ = fs::write(self.group.join("cgroup.kill"), "1");
            }
            let _ = self.helper.kill();
            let _ = self.helper.wait();
        }
    }

    impl Scope {
        pub(super) fn start(bytes: u64) -> io::Result<Self> {
            // A delegated scope lets us keep a sibling alive to read memory.events
            // even after the kernel kills every process in the workload. EOF on
            // stdin releases the helper if the runner itself disappears.
            let helper = Command::new("/usr/bin/systemd-run")
                .args([
                    "--user",
                    "--scope",
                    "--quiet",
                    "--property=Delegate=memory",
                    "--property=MemoryAccounting=yes",
                    "/bin/sh",
                    "-ec",
                    r#"
                    read -r line < /proc/self/cgroup
                    root=/sys/fs/cgroup${line#0::}
                    cd "$root"
                    /bin/mkdir keeper workload
                    echo 0 > keeper/cgroup.procs
                    echo +memory > cgroup.subtree_control
                    echo "$root/workload"
                    read -r done
                    "#,
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()?;
            let mut scope = Self {
                helper,
                errors: None,
                group: PathBuf::new(),
            };
            let pipe = scope.helper.stdout.take().unwrap();
            let mut fds = [PollFd::new(pipe.as_fd(), PollFlags::POLLIN)];
            if poll(&mut fds, 2000u16)? == 0 {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let mut path = String::new();
            BufReader::new(pipe).read_line(&mut path)?;
            if !path.starts_with("/sys/fs/cgroup/") || !path.ends_with(".scope/workload\n") {
                return Err(io::Error::other(
                    "no delegated systemd user scope with cgroup v2 memory control",
                ));
            }
            scope.group = PathBuf::from(path.trim_end());
            fs::write(scope.group.join("memory.high"), (bytes / 8 * 7).to_string())?;
            fs::write(scope.group.join("memory.max"), bytes.to_string())?;
            fs::write(scope.group.join("memory.oom.group"), "1")?;
            // Swapping out the whole build would still stall the desktop.
            let _ = fs::write(scope.group.join("memory.swap.max"), "0");
            Ok(scope)
        }

        pub(super) fn attach(&mut self, cmd: &mut Command) -> io::Result<()> {
            let procs = fs::OpenOptions::new()
                .write(true)
                .open(self.group.join("cgroup.procs"))?;
            let (report, receiver) = UnixDatagram::pair()?;
            receiver.set_nonblocking(true)?;
            self.errors = Some(receiver);
            // SAFETY: write is async-signal-safe. No allocation or locking after fork.
            // Zero means the writer itself, before it can fork any descendants.
            unsafe {
                cmd.pre_exec(move || {
                    if nix::libc::write(procs.as_raw_fd(), b"0".as_ptr().cast(), 1) != 1 {
                        nix::libc::write(report.as_raw_fd(), b"!".as_ptr().cast(), 1);
                    }
                    Ok(())
                });
            }
            Ok(())
        }

        pub(super) fn join_failed(&self) -> bool {
            self.errors
                .as_ref()
                .is_some_and(|socket| socket.recv(&mut [0]).is_ok())
        }

        pub(super) fn killed(&self) -> bool {
            fs::read_to_string(self.group.join("memory.events"))
                .is_ok_and(|events| exceeded(&events))
        }
    }

    fn exceeded(events: &str) -> bool {
        let positive = |key: &str| {
            events.lines().any(|line| {
                line.strip_prefix(key)
                    .and_then(|value| value.parse::<u64>().ok())
                    .is_some_and(|n| n > 0)
            })
        };
        positive("oom ") && positive("oom_kill ")
    }

    #[test]
    fn a_refused_move_still_runs_the_command_and_reports_the_failure() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        std::os::unix::fs::symlink("/dev/full", dir.path().join("cgroup.procs"))?;
        let mut scope = Scope {
            helper: Command::new("/bin/true").spawn()?,
            errors: None,
            group: dir.path().into(),
        };
        let mut command = Command::new("/bin/true");
        scope.attach(&mut command)?;
        assert!(command.status()?.success());
        assert!(scope.join_failed());
        assert!(!scope.killed());
        Ok(())
    }

    #[test]
    fn pressure_and_unrelated_kills_are_not_ceiling_failures() {
        assert!(!exceeded("high 1\nmax 42\noom 0\noom_kill 1"));
        assert!(!exceeded("oom 1\noom_kill 0"));
        assert!(exceeded("oom 2\noom_kill 4\noom_group_kill 1"));
    }
}

#[test]
fn ceilings_allow_bursts_and_preserve_the_desktop_reserve() {
    assert_eq!(budget(32000, 3072, 4096), 8192);
    assert_eq!(budget(5120, 3072, 4096), 2048);
    assert_eq!(budget(2000, 3072, 4096), 1);
}
