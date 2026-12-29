use super::*;

/// The files to mask among the session bus `sockets`: a private /run hides those in it, and a
/// read-only bind does not stop a connection to the others.
pub(super) fn bus_masks(sockets: Vec<PathBuf>) -> std::collections::BTreeMap<PathBuf, bool> {
    sockets
        .into_iter()
        .filter(|socket| !socket.starts_with(RUN) && !socket.starts_with(VAR_RUN))
        .map(|socket| (socket, false))
        .collect()
}

/// Where the sandbox keeps RAM build scratch: the private /var/tmp when the sandbox has one
/// (read-only root, native provider), else /tmp.
pub(super) fn scratch_dir(native: bool, native_workspace: bool) -> &'static str {
    if native && !native_workspace {
        "/var/tmp/roomia-build"
    } else {
        "/tmp/roomia-build"
    }
}

/// `--size` for the next `--tmpfs`, only for the RAM build scratch.
fn size_tmpfs(wrapper: &mut Command, scratch: BuildScratch) {
    if let BuildScratch::Ram(mb) = scratch {
        wrapper
            .arg("--size")
            .arg(mb.saturating_mul(1024 * 1024).to_string());
    }
}

/// Export the build variables of the toolchains the checkout uses, under the RAM scratch
/// folder. With `disk` nothing is exported, so each tool keeps its own default.
pub(super) fn export_build_env(wrapper: &mut Command, dir: &str, workspace: &Path) {
    for (var, sub) in super::build_vars(workspace) {
        wrapper.env(var, Path::new(dir).join(sub));
    }
}

/// A native provider editing the workspace in place keeps its own sandbox over a writable root.
pub(super) fn native_workspace(policy: SandboxPolicy<'_>) -> bool {
    policy.native
        && policy.role.is_some_and(|role| {
            role.protection.isolated.is_none() && role.capabilities.scope() == EditScope::Workspace
        })
}

pub(super) fn sandbox_root(native: bool, native_workspace: bool, scratch: BuildScratch) -> Command {
    let mut wrapper = Command::new(BWRAP);
    wrapper.arg("--unshare-user");
    if !native {
        wrapper.arg("--disable-userns");
    }
    wrapper.args([
        "--unshare-pid",
        "--unshare-ipc",
        "--die-with-parent",
        "--new-session",
    ]);
    if native_workspace {
        // Keep the provider's own workspace sandbox and login/session paths available.
        wrapper.args(["--bind", "/", "/", "--dev-bind", "/dev", "/dev"]);
    } else {
        wrapper.args(["--ro-bind", "/", "/", "--dev", "/dev"]);
    }
    wrapper.args(["--proc", "/proc"]);
    private_run(&mut wrapper);
    if !native {
        wrapper.args(["--perms", "0700"]);
        size_tmpfs(&mut wrapper, scratch);
        wrapper.args(["--tmpfs", "/tmp"]);
    } else if !native_workspace {
        // Codex's own bubblewrap treats /tmp as a writable root and creates /tmp/.git as a
        // protected mount point there. Under the read-only root that fails with
        // "Can't create file /tmp/.git: Read-only file system", so give it a private /tmp.
        wrapper.args(["--perms", "0700", "--tmpfs", "/tmp"]);
        wrapper.args(["--perms", "0700"]);
        size_tmpfs(&mut wrapper, scratch);
        wrapper
            .args(["--tmpfs", "/var/tmp"])
            .env("TMPDIR", "/var/tmp");
    } else if scratch != BuildScratch::Disk {
        // The root is the host's: give the build scratch its own capped RAM folder.
        wrapper.args(["--perms", "0700"]);
        size_tmpfs(&mut wrapper, scratch);
        wrapper
            .arg("--tmpfs")
            .arg(scratch_dir(native, native_workspace));
    }
    wrapper
}

/// Hide the host's /run: its sockets reach the session bus (and through it systemd, which runs
/// programs outside the sandbox), Docker and the rest of the desktop. Keep what programs only
/// read there: the files /etc links into it (resolv.conf) and NixOS's links and wrappers. The
/// agent gets an empty runtime folder of its own and no session bus.
fn private_run(wrapper: &mut Command) {
    wrapper.args(["--perms", "0700", "--tmpfs", "/run", "--dir", "/run/lock"]);
    for entry in fs::read_dir("/run").into_iter().flatten().flatten() {
        let path = entry.path();
        if let Ok(target) = fs::read_link(&path) {
            wrapper.arg("--symlink").arg(target).arg(&path);
        } else if path == Path::new("/run/wrappers") {
            wrapper.arg("--ro-bind").arg(&path).arg(&path);
        }
    }
    for path in run_files_in_etc() {
        wrapper.arg("--ro-bind").arg(&path).arg(&path);
    }
    hide_own_var_run(wrapper, Path::new(VAR_RUN));
    let runtime = super::keyring::runtime_dir();
    wrapper
        .args(["--perms", "0700", "--dir"])
        .arg(&runtime)
        .args(["--setenv", "XDG_RUNTIME_DIR"])
        .arg(&runtime)
        .args(["--unsetenv", "DBUS_SESSION_BUS_ADDRESS"]);
}

/// Hide `var_run` ([`VAR_RUN`]) too where the private /run does not already cover it.
fn hide_own_var_run(wrapper: &mut Command, var_run: &Path) {
    if is_own_folder(var_run) {
        wrapper.args(["--perms", "0700", "--tmpfs"]).arg(var_run);
    }
}

/// Whether `path` is a folder of its own (or another one mounted again) and not a link: a
/// /var/run linked to /run is hidden with it.
pub(super) fn is_own_folder(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
}

/// The files in /run that links in /etc point to, such as resolv.conf.
pub(super) fn run_files_in_etc() -> std::collections::BTreeSet<PathBuf> {
    fs::read_dir("/etc")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_symlink()))
        .filter_map(|entry| roomia_platform::fs::canonicalize(entry.path()).ok())
        .filter(|target| target.starts_with("/run") && target.is_file())
        .collect()
}

/// Keep fixture scratch space outside a checkout without opening the host cache for writes.
pub(super) fn mount_test_fixture_cache(
    wrapper: &mut Command,
    home: &HomeMounts<'_>,
    checkouts: &[&Path],
) {
    if home.mode == SandboxHome::Private {
        return;
    }
    let Ok(home) = roomia_platform::fs::canonicalize(home.home) else {
        return;
    };
    let cache = super::test_fixture_cache(&home);
    if cache.starts_with("/tmp")
        || cache.starts_with("/var/tmp")
        || valid_mount(&cache).is_err()
        || checkouts
            .iter()
            .any(|path| cache.starts_with(path) || path.starts_with(&cache))
    {
        return;
    }
    // A read-only root needs an existing mount point. Reject symlinks along the way.
    let mut dir = home.clone();
    for name in cache.strip_prefix(&home).expect("fixture cache is in HOME") {
        dir.push(name);
        if fs::create_dir(&dir).is_err()
            && !fs::symlink_metadata(&dir).is_ok_and(|meta| meta.is_dir())
        {
            return;
        }
    }
    wrapper.args(["--perms", "0700", "--tmpfs"]).arg(cache);
}

/// Whether the sandbox may bind `path` from the host. The runtime folders hold the raw session
/// bus, so binding one would undo the private /run, and the call must not run unsandboxed over
/// it either. The rest of /run stays allowed: desktops mount external disks in /run/media.
pub(in crate::platform) fn valid_mount(path: &Path) -> Result<()> {
    valid_mask(path)?;
    let real = canonical_or_self(path);
    let is_runtime = |path: &Path| {
        [RUN, VAR_RUN]
            .into_iter()
            .map(Path::new)
            .any(|run| path == run || path.starts_with(run.join("user")))
    };
    if is_runtime(path) || is_runtime(&real) {
        return Err(super::Refused(format!(
            "the sandbox can't use {}: /run and /run/user hold the desktop's session bus, which \
             runs programs outside the sandbox; move the room, workspace or writable folder \
             somewhere else, such as your home folder (an external disk in /run/media is fine)",
            path.display()
        ))
        .into());
    }
    Ok(())
}

/// Whether the sandbox may hide `path` with an empty mount.
fn valid_mask(path: &Path) -> Result<()> {
    anyhow::ensure!(
        path.is_absolute()
            && path != Path::new("/")
            && path != Path::new("/tmp")
            && !path.starts_with("/dev")
            && !path.starts_with("/proc")
            && !path.starts_with("/sys"),
        "invalid sandbox mount: {}",
        path.display()
    );
    Ok(())
}

pub(super) fn canonical_or_self(path: impl AsRef<Path>) -> PathBuf {
    let path = path.as_ref();
    roomia_platform::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

pub(in crate::platform) fn hidden_paths(
    home: HomeMounts<'_>,
    required: &[&Path],
    agent_dirs: &[PathBuf],
    cli: Option<&str>,
) -> Result<std::collections::BTreeMap<PathBuf, bool>> {
    let base = roomia_platform::fs::canonicalize(home.home)?;
    let required: Vec<_> = required.iter().map(canonical_or_self).collect();
    let agent_dirs: Vec<_> = agent_dirs.iter().map(canonical_or_self).collect();
    let mut paths = std::collections::BTreeMap::new();
    for path in super::SECRET_PATHS
        .iter()
        .map(|path| base.join(path))
        .chain(super::extra_secret_paths(cli))
        .chain(home.hide.iter().map(|path| {
            if let Ok(relative) = path.strip_prefix("~") {
                base.join(relative)
            } else {
                base.join(path)
            }
        }))
    {
        let resolved = match roomia_platform::fs::canonicalize(&path) {
            Ok(path) => path,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if super::is_device(&resolved) {
            continue;
        }
        valid_mask(&resolved)?;
        if agent_dirs.iter().any(|dir| resolved.starts_with(dir)) {
            continue;
        }
        anyhow::ensure!(
            !required.iter().any(|dir| dir.starts_with(&resolved)),
            "sandbox hide path contains the room or workspace: {}; agents cannot work there, so \
             move the project out of that folder",
            resolved.display()
        );
        paths.insert(resolved.clone(), fs::metadata(resolved)?.is_dir());
    }
    // Mounting an ancestor also hides its children.
    let mut hidden = std::collections::BTreeMap::new();
    for (path, is_dir) in paths {
        if !hidden.keys().any(|parent| path.starts_with(parent)) {
            hidden.insert(path, is_dir);
        }
    }
    Ok(hidden)
}

pub(super) fn mount_hidden<'a>(
    wrapper: &mut Command,
    hidden: impl IntoIterator<Item = (&'a PathBuf, &'a bool)>,
) {
    for (path, directory) in hidden {
        if *directory {
            wrapper.args(["--perms", "0700", "--tmpfs"]).arg(path);
        } else {
            wrapper.args(["--ro-bind", "/dev/null"]).arg(path);
        }
    }
}

pub(super) fn copy_env(wrapper: &mut Command, cmd: &Command) {
    // bwrap would hand its whole environment to the agent; only what the agent's command sets
    // explicitly (see `Config::env_args`) and the base allow list go through.
    for (key, value) in cmd.get_envs() {
        match value {
            Some(value) => wrapper.env(key, value),
            None => wrapper.env_remove(key),
        };
    }
    // Last, so what was set on the command loses a proxy login too.
    crate::adapter::restrict_env(wrapper, &[], &[]);
}

pub(super) fn wrap(mut wrapper: Command, cmd: Command) -> Command {
    roomia_platform::process::close_extra_fds_on_exec(&mut wrapper);
    copy_env(&mut wrapper, &cmd);
    wrapper
        .arg("--")
        .arg(cmd.get_program())
        .args(cmd.get_args());
    wrapper
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::spawn;

    #[test]
    fn ram_build_scratch_caps_the_sandbox_tmpfs_and_disk_does_not() {
        let args = |native, workspace, scratch| {
            sandbox_root(native, workspace, scratch)
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        let cap = BuildScratch::Ram(2);
        let bytes = (2u64 * 1024 * 1024).to_string();
        let has = |args: &[String], size: &str, tmpfs: &str| {
            args.windows(3)
                .any(|w| w[0] == "--size" && w[1] == size && w[2] == "--tmpfs")
                && args.iter().any(|arg| arg == tmpfs)
        };
        let args_ram = args(false, false, cap);
        assert!(has(&args_ram, &bytes, "/tmp"));
        for disk in [(false, false), (true, false), (true, true)] {
            assert!(!args(disk.0, disk.1, BuildScratch::Disk).contains(&"--size".to_owned()));
        }
        let native = args(true, false, cap);
        let tmpfs = native.iter().position(|arg| arg == "/var/tmp").unwrap();
        assert_eq!(
            native[tmpfs - 3..tmpfs],
            ["--size", bytes.as_str(), "--tmpfs"]
        );
        assert_eq!(native.iter().filter(|arg| *arg == "--size").count(), 1);
        let workspace = args(true, true, cap);
        assert!(has(&workspace, &bytes, "/tmp/roomia-build"));
    }

    #[test]
    fn sandbox_root_isolates_ipc_and_session() {
        for (native, native_workspace) in [(false, false), (true, false), (true, true)] {
            let wrapper = sandbox_root(native, native_workspace, BuildScratch::Disk);
            assert!(wrapper.get_args().any(|arg| arg == "--unshare-ipc"));
            assert!(wrapper.get_args().any(|arg| arg == "--new-session"));
        }
    }

    #[test]
    fn a_private_run_covers_the_root_and_comes_before_binds_beneath_it() -> Result<()> {
        let position = |wrapper: &Command, mount: &[&OsStr]| {
            let args: Vec<_> = wrapper.get_args().collect();
            args.windows(mount.len())
                .position(|entry| entry == mount)
                .unwrap_or_else(|| panic!("missing {mount:?} in {args:?}"))
        };
        let tmpfs = [OsStr::new("--tmpfs"), OsStr::new(RUN)];
        for (native, native_workspace) in [(false, false), (true, false), (true, true)] {
            let wrapper = sandbox_root(native, native_workspace, BuildScratch::Disk);
            let root = [OsStr::new("/"), OsStr::new("/")];
            assert!(position(&wrapper, &root) < position(&wrapper, &tmpfs));
        }

        // A project on an external disk: desktops mount those under /run/media.
        let disk = Path::new("/run/media/disk");
        let [room, workspace, state] = ["room", "workspace", "state"].map(|name| disk.join(name));
        let wrapper = sandbox_command(
            &room,
            &workspace,
            SandboxPolicy {
                routing: &room.join("routing.toml"),
                role: None,
                hooks: None,
                native: false,
                keyring: false,
                cli: None,
            },
            HomeMounts {
                home: Path::new("/home/test"),
                mode: SandboxHome::Real,
                hide: &[],
            },
            std::slice::from_ref(&state),
        )?;
        for dir in [&room, &workspace, &state] {
            let bind = [OsStr::new("--bind"), dir.as_os_str(), dir.as_os_str()];
            assert!(position(&wrapper, &tmpfs) < position(&wrapper, &bind));
        }
        Ok(())
    }

    #[test]
    fn runtime_folders_are_refused_and_external_disks_are_not() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(RUN, &link)?;
        for path in [
            Path::new("/run"),
            Path::new("/run/"),
            Path::new("/run/user"),
            Path::new("/run/user/1000"),
            Path::new("/run/user/1000/project"),
            Path::new("/var/run"),
            Path::new("/var/run/user/1000"),
            &link,
        ] {
            let error = valid_mount(path).expect_err("a runtime folder");
            // A best-effort call stops on it too, instead of running without the sandbox.
            assert!(error.is::<super::super::Refused>(), "{error:#}");
            let error = error.to_string();
            assert!(error.contains(&path.display().to_string()), "{error}");
            assert!(error.contains("move the room, workspace"), "{error}");
        }
        for path in [
            "/run/media/x/disk",
            "/var/run/media/x/disk",
            "/run/username",
            "/run/systemd/resolve/stub-resolv.conf",
        ] {
            valid_mount(Path::new(path))?;
        }
        Ok(())
    }

    #[test]
    fn a_var_run_that_is_no_link_is_hidden_with_0700() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let own = temp.path().join("own");
        fs::create_dir(&own)?;
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(&own, &link)?;
        let missing = temp.path().join("missing");

        let hide = |var_run: &Path| {
            let mut wrapper = Command::new(BWRAP);
            hide_own_var_run(&mut wrapper, var_run);
            wrapper
        };
        assert!(hide(&own).get_args().eq([
            OsStr::new("--perms"),
            OsStr::new("0700"),
            OsStr::new("--tmpfs"),
            own.as_os_str(),
        ]));
        let own = own.to_str().context("a UTF-8 temp folder")?;
        assert_eq!(
            review_scratch(own),
            ["/tmp", "/var/tmp", "/dev/shm", RUN, own]
        );
        for path in [&link, &missing] {
            assert_eq!(hide(path).get_args().count(), 0);
            let path = path.to_str().context("a UTF-8 temp folder")?;
            assert!(!review_scratch(path).contains(&path));
        }
        Ok(())
    }

    #[test]
    fn repeats_0700_perms_before_every_private_tmpfs() -> Result<()> {
        use crate::{roles::Policy, room::Room, route::Settings};

        let assert_private_tmpfs = |cmd: &Command| {
            let args: Vec<_> = cmd.get_args().collect();
            let mut count = 0usize;
            for (index, &arg) in args.iter().enumerate() {
                if arg != "--tmpfs" {
                    continue;
                }
                count += 1;
                let unsized_ok =
                    index >= 2 && args[index - 2] == "--perms" && args[index - 1] == "0700";
                let sized_ok = index >= 4
                    && args[index - 4] == "--perms"
                    && args[index - 3] == "0700"
                    && args[index - 2] == "--size";
                assert!(
                    unsized_ok || sized_ok,
                    "--tmpfs at {index} lacks its own --perms 0700: {args:?}"
                );
            }
            assert!(count > 0, "expected at least one --tmpfs in {args:?}");
            count
        };

        for (native, native_workspace, scratch, expected) in [
            (false, false, BuildScratch::Disk, 2),
            (false, false, BuildScratch::Ram(2), 2),
            (true, false, BuildScratch::Disk, 3),
            (true, false, BuildScratch::Ram(2), 3),
            (true, true, BuildScratch::Disk, 1),
            (true, true, BuildScratch::Ram(2), 2),
        ] {
            let root = sandbox_root(native, native_workspace, scratch);
            // One more on a host whose /var/run is not a link to /run.
            let expected = expected + usize::from(is_own_folder(Path::new(VAR_RUN)));
            assert_eq!(assert_private_tmpfs(&root), expected);
        }

        let fixture = crate::sandbox_fixture_dir()?;
        let base = roomia_platform::fs::canonicalize(fixture.path())?;
        let _state = crate::state::test_state::StateHome::set(base.join("state"));
        let plugin = base.join("plugin");
        let host = base.join("host");
        let home = base.join("home");
        let workspace = home.join("project");
        let git = workspace.join(".git");
        let checkout = base.join("checkout");
        let hooks = base.join("hooks");
        let account = base.join("account");
        let binary = home.join("codex");
        let secret_dir = workspace.join("secrets");
        for dir in [
            &plugin,
            &home,
            &workspace,
            &git,
            &checkout,
            &hooks,
            &account,
            &secret_dir,
            &home.join(".ssh"),
            &home.join(".gnupg"),
        ] {
            fs::create_dir_all(dir)?;
        }
        for file in [&host, &binary] {
            fs::write(file, "")?;
        }
        let room = Room::init_with_workspace(workspace.join(".roomia"), Some(&workspace))?;

        let plugin_cmd = plugin_sandbox_mounts(Path::new(BWRAP), &plugin, &host)?;
        assert_eq!(assert_private_tmpfs(&plugin_cmd), 1);

        for mode in [SandboxHome::Private, SandboxHome::HideSecrets] {
            let general = sandbox_command(
                room.path(),
                &workspace,
                SandboxPolicy {
                    routing: &room.path().join("routing.toml"),
                    role: None,
                    hooks: None,
                    native: false,
                    keyring: false,
                    cli: None,
                },
                HomeMounts {
                    home: &home,
                    mode,
                    hide: &[],
                },
                &[],
            )?;
            assert!(assert_private_tmpfs(&general) >= 2);

            let test_cmd = test_sandbox_command(
                &checkout,
                HomeMounts {
                    home: &home,
                    mode,
                    hide: &[],
                },
            )?;
            assert!(assert_private_tmpfs(&test_cmd) >= 2);
        }

        let settings = Settings::load(room.path())?;
        let policy = Policy::load(&room)?;
        let mut role = settings.resolve_adapter_role(
            &room,
            &policy,
            "codex",
            "codex",
            Some("intern"),
            true,
        )?;
        role.capabilities.restrict_to_read_only();
        let review = codex_review_mounts(
            room.path(),
            &workspace,
            &role,
            &hooks,
            HomeMounts {
                home: &home,
                mode: SandboxHome::HideSecrets,
                hide: std::slice::from_ref(&secret_dir),
            },
            &account,
            &binary,
        )?;
        assert!(assert_private_tmpfs(&review) >= 7);
        Ok(())
    }

    #[test]
    fn closes_inherited_fds_on_exec_without_launching_bwrap() -> Result<()> {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

        let null = fs::File::open("/dev/null")?;
        // SAFETY: F_DUPFD duplicates an open descriptor to >= 64 with FD_CLOEXEC cleared.
        let raw = unsafe { libc::fcntl(null.as_raw_fd(), libc::F_DUPFD, 64) };
        ensure!(raw >= 64, "expected duplicate descriptor >= 64, got {raw}");
        // SAFETY: `raw` is a fresh descriptor owned solely by `leaked`.
        let leaked = unsafe { OwnedFd::from_raw_fd(raw) };
        let fd_arg = leaked.as_raw_fd().to_string();
        let cloexec_set = || {
            // SAFETY: F_GETFD only reads the descriptor flags of `leaked`.
            unsafe { libc::fcntl(leaked.as_raw_fd(), libc::F_GETFD) & libc::FD_CLOEXEC != 0 }
        };
        assert!(!cloexec_set());

        // Without the sandbox wrapper, a child process inherits the non-CLOEXEC descriptor.
        let mut unsanitized = roomia_platform::shell::posix();
        unsanitized
            .args(["-eu", "-c", r#"test -L "/proc/self/fd/$1""#, "sh"])
            .arg(&fd_arg);
        spawn(unsanitized, Duration::from_secs(5), |_| Ok(()))?
            .ensure_success("unsanitized child inherits descriptor")?;

        // `wrap` marks descriptors >= 3 close-on-exec in the child without altering the parent.
        let mut fake_wrapper = roomia_platform::shell::posix();
        fake_wrapper.args([
            "-eu",
            "-c",
            r#"test "$1" = "--" && shift && exec "$@""#,
            "sh",
        ]);
        let mut check = roomia_platform::shell::posix();
        check
            .args([
                "-eu",
                "-c",
                r#"test -e /proc/self/fd/0 && test -e /proc/self/fd/1 && test -e /proc/self/fd/2 && test ! -L "/proc/self/fd/$1""#,
                "sh",
            ])
            .arg(&fd_arg);
        spawn(
            wrap(fake_wrapper, check),
            Duration::from_secs(5),
            |_| Ok(()),
        )?
        .ensure_success("wrapped child closes extra descriptors on exec")?;
        assert!(!cloexec_set());

        // `bind_codex_login` after `close_extra_fds_on_exec` keeps only its intentional --ro-bind-fd.
        let account = tempfile::tempdir()?;
        fs::write(account.path().join("auth.json"), "fixture")?;
        let mut review_like = roomia_platform::shell::posix();
        review_like
            .args([
                "-eu",
                "-c",
                r#"test ! -L "/proc/self/fd/$1" && test "$2" = "--ro-bind-fd" && test -L "/proc/self/fd/$3""#,
                "sh",
            ])
            .arg(&fd_arg);
        roomia_platform::process::close_extra_fds_on_exec(&mut review_like);
        bind_codex_login(&mut review_like, account.path(), OsStr::new("auth.json"))?;
        spawn(review_like, Duration::from_secs(5), |_| Ok(()))?
            .ensure_success("codex login fd stays open across exec while leaked fds close")?;
        assert!(!cloexec_set());
        Ok(())
    }
}
