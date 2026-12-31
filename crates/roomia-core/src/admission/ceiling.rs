//! Keep the runner outside the workload's cgroup so it can report a memory kill.
//! Only a fixed helper sees the session bus. The workload still starts with its
//! original environment, sandbox, pipes and process group.
use super::{Cost, Policy};
use std::{io, process::Command};

const MIB: u64 = 1024 * 1024;

/// The lowest memory ceiling roomia ever sets.
const FLOOR_MB: u64 = 8192;

/// What the cgroup gets, in MB.
#[derive(Debug, PartialEq)]
struct Limits {
    /// The kernel kills the workload above this.
    max: u64,
    /// The kernel throttles the workload above this.
    high: Option<u64>,
}

// The ceiling only stops runaway builds, so a normal one must fit whatever is
// free now: it is never under the floor, three quarters of the physical memory
// or 1.5 times the learned peak, and free memory can only raise it. Throttling
// follows free memory but stays above the learned peak, or a normal build stalls.
// With neither a learned peak nor the physical memory there is no safe ceiling.
fn budget(available: u64, reserve: u64, physical: Option<u64>, cost: &Cost) -> Option<Limits> {
    let learned = (cost.learned_runs > 0).then_some(cost.peak_mb);
    if learned.is_none() && physical.is_none() {
        return None;
    }
    let spare = available.saturating_sub(reserve);
    let burst = learned.map_or(0, |peak| peak.saturating_add(peak.div_ceil(2)));
    let max = physical
        .map_or(0, |mb| mb / 4 * 3)
        .max(FLOOR_MB)
        .max(burst)
        .max(spare);
    let high = learned.map(|peak| spare.max(peak.saturating_add(peak / 4)).min(max));
    Some(Limits { max, high })
}

// Other jobs may not yet be using what admission promised them. Exclude this
// runner's own reservation without charging resident memory a second time.
fn outstanding() -> io::Result<u64> {
    let Some(dir) = super::machine_dir() else {
        return Ok(0);
    };
    let _lock = super::lock_ledger(&dir)?;
    let mut held = super::live_reservations(&dir, super::birth)?;
    held.retain(|entry| entry.pid != std::process::id());
    Ok(super::unused_mb(
        &super::pid_and_mb(&held),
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
        // Unit tests of gates and jobs must not depend on a systemd user session.
        if cfg!(test) {
            return None;
        }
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
        // Without a reading, free memory raises nothing.
        let free = crate::platform::available_memory().unwrap_or_default();
        let reserve = policy
            .reserve_desktop_mb
            .saturating_add(outstanding().unwrap_or_default());
        let physical = crate::platform::total_memory().map(|bytes| bytes / MIB);
        let limits = budget(free / MIB, reserve, physical, cost).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "no learned peak and no physical memory reading",
            )
        })?;
        #[cfg(target_os = "linux")]
        return Ok(Self {
            mb: limits.max,
            scope: linux::Scope::start(
                limits.max.saturating_mul(MIB),
                limits.high.map(|mb| mb.saturating_mul(MIB)),
            )?,
        });
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (limits.max, limits.high);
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

#[cfg(unix)]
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
        pub(super) fn start(max: u64, high: Option<u64>) -> io::Result<Self> {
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
            if let Some(high) = high {
                fs::write(scope.group.join("memory.high"), high.to_string())?;
            }
            fs::write(scope.group.join("memory.max"), max.to_string())?;
            fs::write(scope.group.join("memory.oom.group"), "1")?;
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
fn a_learned_build_fits_under_both_limits_whatever_is_free() {
    let cost = Cost {
        peak_mb: 8192,
        learned_runs: 3,
    };
    let limits = |available, physical| budget(available, 3072, physical, &cost).unwrap();
    for (available, physical, max, high) in [
        (7168, Some(32768), 24576, 10240),
        (0, Some(8192), 12288, 10240),
        (7168, None, 12288, 10240),
        // Free memory raises both.
        (20480, None, 17408, 17408),
        (16384, Some(16384), 13312, 13312),
    ] {
        assert_eq!(
            limits(available, physical),
            Limits {
                max,
                high: Some(high)
            },
            "{available} {physical:?}"
        );
    }
}

#[test]
fn without_a_learned_peak_the_ceiling_is_generous_or_absent() {
    let cost = super::default_cost("rust");
    let limits = |available, physical| budget(available, 3072, physical, &cost);
    let max = |max| Some(Limits { max, high: None });
    assert_eq!(limits(100, Some(32768)), max(24576));
    assert_eq!(limits(100, Some(4096)), max(8192));
    assert_eq!(limits(40960, Some(32768)), max(37888));
    assert_eq!(limits(40960, None), None);
}
