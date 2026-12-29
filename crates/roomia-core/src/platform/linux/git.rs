use super::*;

/// Mounts a copy without secrets over each of the user's git config files that shows in the
/// sandbox, after every other mount, so none uncovers the file. One inside a writable `workspace`
/// stays as it is. Every command run with `mounts` needs the copies attached.
pub(super) fn clean_git_config(
    mounts: &mut Command,
    home: &Path,
    workspace: &Path,
    cover: Cover,
) -> Result<Copies> {
    let kept = git_config::writable(mounts.get_args(), workspace);
    let files = git_config::to_cover(home, kept.as_deref(), cover, |path| {
        git_config::shows(mounts.get_args(), path)
    });
    Copies::mount(mounts, &files)
}

/// As [`clean_git_config`] for a role whose git uses the user's config: what git needs to reach a
/// server is added by the gate, which runs while a copy of the returned descriptor is open. Also
/// returns whether the gate serves URLs, which it doesn't without `urls`.
pub(super) fn gate_git_config(
    mounts: &mut Command,
    home: &Path,
    workspace: &Path,
    push: bool,
    urls: bool,
) -> Result<(Copies, Option<Arc<std::os::fd::OwnedFd>>, bool)> {
    let kept = git_config::writable(mounts.get_args(), workspace);
    let gated = git_config::to_gate(home, workspace, kept.as_deref(), push, urls, |path| {
        git_config::shows(mounts.get_args(), path)
    });
    let copies = Copies::mount(mounts, &gated.files)?;
    let alive: Option<std::os::fd::OwnedFd> = gated.alive.map(Into::into);
    Ok((copies, alive.map(Arc::new), gated.urls))
}

/// Cargo's `net.git-fetch-with-cli`. Its built-in libgit2 follows the gate's rewrites but doesn't
/// send the gate's login, so it can't fetch from a host the gate serves; git can.
pub(super) const CARGO_GIT_CLI: &str = "CARGO_NET_GIT_FETCH_WITH_CLI";

/// The value set on `cmd` itself for the variable `name`.
pub(super) fn set_value<'a>(cmd: &'a Command, name: &str) -> Option<&'a OsStr> {
    cmd.get_envs()
        .find(|(key, _)| *key == OsStr::new(name))
        .and_then(|(_, value)| value)
}

/// Whether the user left cargo free to fetch with git: `set` is [`CARGO_GIT_CLI`], which counts
/// before the config files cargo reads above `workspace` and in `home`. If not, the gate must
/// serve no URL. A file inside `workspace` doesn't count: an agent could write one to see the
/// secret, and the variable set in the sandbox overrides it.
pub(super) fn cargo_may_use_git(set: Option<&OsStr>, home: &Path, workspace: &Path) -> bool {
    if let Some(value) = set {
        return value == OsStr::new("true");
    }
    let inside = canonical_or_self(workspace);
    let in_file = |path: PathBuf| -> Option<bool> {
        // By its real path, so a link doesn't lead back in.
        let path = canonical_or_self(path);
        if path.starts_with(&inside) {
            return None;
        }
        // Reading a pipe could hang.
        fs::metadata(&path).ok().filter(fs::Metadata::is_file)?;
        let config: toml::Table = toml::from_str(&fs::read_to_string(&path).ok()?).ok()?;
        config.get("net")?.get("git-fetch-with-cli")?.as_bool()
    };
    workspace
        .ancestors()
        .chain([home])
        .flat_map(|dir| [dir.join(".cargo/config"), dir.join(".cargo/config.toml")])
        .find_map(in_file)
        .unwrap_or(true)
}

/// Makes cargo fetch with git in the sandbox `cmd` starts, unless the agent's command says.
pub(super) fn use_git_in_cargo(cmd: &mut Command) {
    if set_value(cmd, CARGO_GIT_CLI).is_none() {
        cmd.env(CARGO_GIT_CLI, "true");
    }
}

/// Adds `option` with a file that only `cmd`'s child can read: what is written to the returned
/// pipe end. Drop `cmd` once it is spawned.
pub(in crate::platform) fn piped_option(
    cmd: &mut Command,
    option: &str,
) -> io::Result<io::PipeWriter> {
    use std::os::fd::{AsRawFd, OwnedFd};

    let (reader, writer) = io::pipe()?;
    let reader = Arc::new(OwnedFd::from(reader));
    cmd.arg(option)
        .arg(format!("/dev/fd/{}", reader.as_raw_fd()));
    roomia_platform::process::close_extra_fds_on_exec(cmd);
    super::keyring::keep_in_child(cmd, reader);
    Ok(writer)
}

/// Private configuration files in memory have no path an agent could write and are gone
/// with the last process that holds them, however it ends.
#[derive(Default)]
pub(super) struct Copies(Vec<Arc<fs::File>>);

impl Copies {
    /// Mounts a cleaned copy over each of `files`, read-only. Every command started with these
    /// mounts needs [`Copies::attach`].
    fn mount(mounts: &mut Command, files: &[git_config::Found]) -> Result<Self> {
        let mut copies = Self::default();
        for file in files {
            copies.add(mounts, &file.path, &file.text)?;
        }
        Ok(copies)
    }

    pub(super) fn add(&mut self, mounts: &mut Command, path: &Path, data: &[u8]) -> Result<()> {
        use nix::sys::memfd::{MFdFlags, memfd_create};
        use std::{io::Write, os::fd::AsRawFd};
        let mut copy = fs::File::from(memfd_create(c"sandbox-config", MFdFlags::MFD_CLOEXEC)?);
        copy.write_all(data)?;
        mounts
            .arg("--ro-bind-data")
            .arg(copy.as_raw_fd().to_string())
            .arg(path);
        self.0.push(Arc::new(copy));
        Ok(())
    }

    /// Hands the copies to `cmd`'s child, after roomia's own descriptor cleanup. bwrap reads a
    /// descriptor to its end, so each child opens the file again, at its start.
    pub(super) fn attach(&self, cmd: &mut Command) {
        use std::os::{fd::AsRawFd, unix::process::CommandExt};

        for copy in &self.0 {
            let copy = Arc::clone(copy);
            let path = CString::new(format!("/proc/self/fd/{}", copy.as_raw_fd()))
                .expect("a number holds no NUL");
            // SAFETY: only open and dup2 run after fork, on a descriptor the closure keeps open
            // and a string made before.
            unsafe {
                cmd.pre_exec(move || {
                    let own = libc::open(path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC);
                    if own == -1 || libc::dup2(own, copy.as_raw_fd()) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cargo_fetches_with_git_unless_the_user_says_otherwise() -> Result<()> {
        let mut cmd = Command::new("true");
        // Removed is not set: `restrict_env` removes what the sandbox doesn't pass on.
        cmd.env_remove(CARGO_GIT_CLI);
        use_git_in_cargo(&mut cmd);
        assert_eq!(set_value(&cmd, CARGO_GIT_CLI), Some(OsStr::new("true")));
        let mut cmd = Command::new("true");
        cmd.env(CARGO_GIT_CLI, "false");
        use_git_in_cargo(&mut cmd);
        assert_eq!(set_value(&cmd, CARGO_GIT_CLI), Some(OsStr::new("false")));

        let temp = tempfile::tempdir()?;
        let home = temp.path().join("home");
        let workspace = temp.path().join("work/project");
        fs::create_dir_all(home.join(".cargo"))?;
        fs::create_dir_all(workspace.join(".cargo"))?;
        let may = |set: Option<&str>| cargo_may_use_git(set.map(OsStr::new), &home, &workspace);
        assert!(may(None) && may(Some("true")) && !may(Some("false")));
        let off = "[net]\ngit-fetch-with-cli = false\n";
        let on = "[net]\ngit-fetch-with-cli = true\n";
        // An agent can write the workspace's own files, so they don't turn the gate off.
        fs::write(workspace.join(".cargo/config"), off)?;
        fs::write(workspace.join(".cargo/config.toml"), off)?;
        assert!(may(None));
        fs::write(home.join(".cargo/config.toml"), off)?;
        assert!(!may(None) && may(Some("true")));
        // Nor do they hide what the user's own say, of which the nearest counts.
        fs::write(workspace.join(".cargo/config"), on)?;
        assert!(!may(None));
        let above = temp.path().join("work/.cargo");
        fs::create_dir(&above)?;
        fs::write(above.join("config.toml"), on)?;
        assert!(may(None));
        Ok(())
    }

    /// The setting comes with the gate's URLs only, never with a proxy or without the gate.
    #[test]
    fn the_git_config_gate_says_whether_it_serves_urls() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = roomia_platform::fs::canonicalize(temp.path())?;
        let gated = |config: &str, urls: bool| -> Result<bool> {
            fs::write(home.join(".gitconfig"), config)?;
            let mut mounts = Command::new(BWRAP);
            mounts.args(["--ro-bind", "/", "/"]);
            Ok(gate_git_config(&mut mounts, &home, &home, true, urls)?.2)
        };
        let header = "[http \"https://h.invalid\"]\nextraHeader = X: FAKE\n";
        let curl = roomia_platform::programs::command("curl");
        let has_curl = Path::new(curl.get_program()).is_file();
        assert_eq!(gated(header, true)?, has_curl);
        assert!(!gated(header, false)?);
        assert!(!gated(
            "[http]\nproxy = ada:FAKE@proxy.invalid:8080\n",
            true
        )?);
        assert!(!gated("[user]\nname = Ada\n", true)?);
        Ok(())
    }
}
