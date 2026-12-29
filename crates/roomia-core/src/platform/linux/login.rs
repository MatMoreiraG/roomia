use super::*;

// OAuth endpoints in Claude Code 2.1.358 (/v1/oauth/token) and codex-cli
// 0.180.0 (/oauth/token, production and staging). Recheck on CLI upgrades.
pub(crate) const CLAUDE_TOKEN_HOSTS: &[&str] = &["platform.claude.com"];
pub(crate) const CODEX_TOKEN_HOSTS: &[&str] = &["auth.openai.com", "auth.api.openai.org"];

/// A refresh can invalidate the user's login before a read-only CLI fails
/// to save the replacement. Resolve token hosts locally in both families.
/// Call after descriptor cleanup and environment setup, once per command.
pub(crate) fn block_login_refresh(cmd: &mut Command, hosts: &[&str]) -> Result<()> {
    let mut entries = String::from("127.0.0.1 localhost\n::1 localhost\n");
    for host in hosts {
        entries.push_str(&format!("127.0.0.2 {host}\n::1 {host}\n"));
    }
    let mut copies = Copies::default();
    // bwrap cannot mount on a symlink, and Fedora's nsswitch.conf is one.
    let hosts_file = canonical_or_self(Path::new("/etc/hosts"));
    let nsswitch = canonical_or_self(Path::new("/etc/nsswitch.conf"));
    copies.add(cmd, &hosts_file, entries.as_bytes())?;
    copies.add(cmd, &nsswitch, b"hosts: files dns\n")?;
    copies.attach(cmd);
    // Reviews otherwise inherit proxies, which can resolve names remotely.
    for key in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
        "CODEX_REFRESH_TOKEN_URL_OVERRIDE",
    ] {
        cmd.env_remove(key);
    }
    Ok(())
}

/// Discover the CLI's file-backed login without reading any account files.
/// Only empty placeholders exist in the offline status probe. Watch that
/// private directory, so activity from other calls cannot select a file.
pub(super) fn codex_login_file(
    wrapper: &Command,
    copies: &Copies,
    binary: &Path,
    account: &Path,
) -> Result<Option<std::ffi::OsString>> {
    use crate::adapter::{ProcessLimits, spawn_checked_observed};
    use std::{cell::Cell, os::fd::AsRawFd};

    if !account.try_exists()? {
        return Ok(None);
    }
    let Some(files) = LoginProbe::new(account, "Codex", |_| true)? else {
        return Ok(None);
    };
    let mut probe = Command::new(BWRAP);
    roomia_platform::process::close_extra_fds_on_exec(&mut probe);
    copies.attach(&mut probe);
    probe
        .env_clear()
        .args(wrapper.get_args())
        .args([
            "--unshare-net",
            "--chdir",
            REVIEW_HOME,
            "--",
            "/bin/sh",
            "-c",
            REVIEW_START,
            "sh",
        ])
        .arg(binary)
        .args(["login", "status"]);
    let pid = Cell::new(0);
    let mut started = false;
    let output = spawn_checked_observed(
        probe,
        ProcessLimits::from(Duration::from_secs(5)).silent(),
        |child| pid.set(child),
        |line| {
            if !started {
                let home = review_home(pid.get(), line)?;
                let root = PathBuf::from(format!("/proc/self/fd/{}", home.as_raw_fd()));
                let dir = root.join(".codex");
                files.watch(&dir)?;
                fs::File::create_new(root.join(".ready"))?;
                started = true;
            }
            Ok(())
        },
        || Ok(()),
    )?;
    // Empty placeholders normally cause the CLI to report a logged-out account.
    ensure!(
        started && matches!(output.status.code(), Some(0 | 1)),
        "Codex login probe unavailable"
    );
    files.selected()
}

/// The status command sees empty placeholders only. The real account directory
/// is never mounted, and concurrent logins cannot affect the inotify events.
pub(crate) struct LoginProbe {
    service: &'static str,
    candidates: std::collections::BTreeSet<std::ffi::OsString>,
    watch: nix::sys::inotify::Inotify,
}

impl LoginProbe {
    pub(crate) fn new(
        account: &Path,
        service: &'static str,
        include: impl Fn(&OsStr) -> bool,
    ) -> Result<Option<Self>> {
        use nix::sys::inotify::{InitFlags, Inotify};
        let mut candidates = std::collections::BTreeSet::new();
        for entry in fs::read_dir(account)? {
            let entry = entry?;
            if entry.path().extension() == Some(OsStr::new("json")) && include(&entry.file_name()) {
                candidates.insert(entry.file_name());
                ensure!(candidates.len() <= 128, "too many {service} account files");
            }
        }
        if candidates.is_empty() {
            return Ok(None);
        }
        let watch = Inotify::init(InitFlags::IN_CLOEXEC | InitFlags::IN_NONBLOCK)?;
        Ok(Some(Self {
            service,
            candidates,
            watch,
        }))
    }

    pub(crate) fn watch(&self, dir: &Path) -> Result<()> {
        for name in &self.candidates {
            fs::File::create_new(dir.join(name))?;
        }
        self.watch
            .add_watch(dir, nix::sys::inotify::AddWatchFlags::IN_OPEN)?;
        Ok(())
    }

    pub(crate) fn selected(&self) -> Result<Option<std::ffi::OsString>> {
        use nix::{errno::Errno, sys::inotify::AddWatchFlags};
        use std::collections::BTreeSet;
        let Self {
            service,
            watch,
            candidates,
        } = self;
        let mut opened = BTreeSet::new();
        loop {
            match watch.read_events() {
                Ok(events) => {
                    for event in events {
                        ensure!(
                            !event.mask.contains(AddWatchFlags::IN_Q_OVERFLOW),
                            "{service} login probe overflow"
                        );
                        if let Some(name) = event.name
                            && candidates.contains(&name)
                        {
                            opened.insert(name);
                        }
                    }
                }
                Err(Errno::EAGAIN) => break,
                Err(Errno::EINTR) => continue,
                Err(error) => return Err(error.into()),
            }
        }
        ensure!(opened.len() <= 1, "ambiguous {service} login probe");
        Ok(opened.pop_first())
    }
}

/// Pin the selected file without read access. bwrap consumes the path descriptor
/// while building the namespace, before either the launcher or Codex runs.
pub(super) fn bind_codex_login(wrapper: &mut Command, account: &Path, name: &OsStr) -> Result<()> {
    bind_login(
        wrapper,
        account,
        name,
        &Path::new(REVIEW_HOME).join(".codex"),
    )
}

pub(crate) fn bind_login(
    wrapper: &mut Command,
    account: &Path,
    name: &OsStr,
    dest: &Path,
) -> Result<()> {
    bind_file(wrapper, account, name, dest, name)
}

/// [`bind_login`] for a file that shows as `shown` in `dest`.
fn bind_file(
    wrapper: &mut Command,
    account: &Path,
    name: &OsStr,
    dest: &Path,
    shown: &OsStr,
) -> Result<()> {
    use nix::fcntl::{OFlag, openat};
    use std::os::{
        fd::AsRawFd,
        unix::{fs::MetadataExt, process::CommandExt},
    };
    let dir = roomia_platform::fs::open_dir_nofollow(&roomia_platform::fs::canonicalize(account)?)?;
    let file = fs::File::from(openat(
        &dir,
        name,
        OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        nix::sys::stat::Mode::empty(),
    )?);
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.nlink() == 1 && meta.len() <= 1024 * 1024,
        "unsafe or oversized {} account file",
        if dest.ends_with(".codex") {
            "Codex"
        } else {
            "Claude"
        }
    );
    wrapper
        .arg("--ro-bind-fd")
        .arg(file.as_raw_fd().to_string())
        .arg(dest.join(shown));
    // SAFETY: only fcntl runs after fork. Keep the descriptor owned by the
    // command and clear CLOEXEC only in the bwrap child, after close_extra_fds.
    unsafe {
        wrapper.pre_exec(move || {
            if libc::fcntl(file.as_raw_fd(), libc::F_SETFD, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(())
}

/// The CLI's settings are pinned read-only the same way, when present, and never read or copied
/// by roomia: the file can hold the user's own keys. A hard-linked file is refused, and so is a
/// link into the account or a `writable` folder.
pub(super) fn bind_codex_config(
    wrapper: &mut Command,
    account: &Path,
    writable: &[&Path],
) -> Result<()> {
    let config = OsStr::new("config.toml");
    match roomia_platform::fs::canonicalize(account)
        .and_then(|dir| Ok((fs::symlink_metadata(dir.join(config))?, dir)))
    {
        Ok((meta, dir)) if meta.is_symlink() => {
            let Some(linked) = super::links::follow(&dir.join(config), super::links::Kind::File)?
            else {
                return Ok(());
            };
            let folders: Vec<_> = writable
                .iter()
                .copied()
                .chain([dir.as_path()])
                .map(canonical_or_self)
                .collect();
            super::links::ensure_protected(&linked, &folders, &[])?;
            let (parent, name) = linked
                .target
                .parent()
                .zip(linked.target.file_name())
                .context("invalid Codex config")?;
            let shown = Path::new(REVIEW_HOME).join(".codex");
            bind_file(wrapper, parent, name, &shown, config)
        }
        Ok(_) => bind_codex_login(wrapper, account, config),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_config_is_pinned_read_only_or_refused() -> Result<()> {
        let account = tempfile::tempdir()?;
        let mut wrapper = Command::new(BWRAP);
        bind_codex_config(&mut wrapper, account.path(), &[])?;
        assert_eq!(wrapper.get_args().count(), 0, "no file, no mount");
        let outside = account.path().join("elsewhere.toml");
        fs::write(&outside, "fixture")?;
        std::os::unix::fs::symlink(&outside, account.path().join("config.toml"))?;
        assert!(bind_codex_config(&mut wrapper, account.path(), &[]).is_err());
        fs::remove_file(account.path().join("config.toml"))?;
        fs::rename(&outside, account.path().join("config.toml"))?;
        bind_codex_config(&mut wrapper, account.path(), &[])?;
        let args: Vec<_> = wrapper.get_args().collect();
        assert_eq!(args[0], "--ro-bind-fd");
        assert_eq!(
            args[2],
            Path::new(REVIEW_HOME)
                .join(".codex/config.toml")
                .as_os_str()
        );
        Ok(())
    }

    #[test]
    fn codex_login_mount_pins_a_regular_file_without_read_access() -> Result<()> {
        use std::os::unix::fs::symlink;
        let account = tempfile::tempdir()?;
        let name = OsStr::new("auth.json");
        let login = account.path().join(name);
        fs::write(&login, "fixture")?;
        let mut wrapper = Command::new(BWRAP);
        bind_codex_login(&mut wrapper, account.path(), name)?;
        let args: Vec<_> = wrapper.get_args().collect();
        assert_eq!(args.len(), 3);
        assert_eq!(args[0], "--ro-bind-fd");
        assert_eq!(
            args[2],
            Path::new(REVIEW_HOME).join(".codex").join(name).as_os_str()
        );
        let fd = args[1].to_str().unwrap().parse::<i32>()?;
        // SAFETY: F_GETFL only queries the descriptor owned by wrapper.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        assert!(flags >= 0 && flags & libc::O_PATH != 0);
        let alias = OsStr::new("linked.json");
        symlink(&login, account.path().join(alias))?;
        assert!(bind_codex_login(&mut wrapper, account.path(), alias).is_err());
        fs::hard_link(&login, account.path().join("another.json"))?;
        assert!(bind_codex_login(&mut wrapper, account.path(), name).is_err());
        Ok(())
    }
}
