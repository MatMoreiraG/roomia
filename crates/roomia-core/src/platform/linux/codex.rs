use super::*;

pub(super) const REVIEW_HOME: &str = "/tmp/roomia-home";
const REVIEW_READY: &[u8] = b"{\"roomia_codex_ready\":true}\n";

/// The only code running before the supervisor pins and seeds the private HOME.
/// Pass the entire provider command as positional arguments, never as shell text.
pub(super) const REVIEW_START: &str = r#"
printf '%s\n' '{"roomia_codex_ready":true}'
while [ ! -f "$HOME/.ready" ]; do /bin/sleep 0.01 || exit 1; done
exec "$@"
"#;

pub(crate) fn codex_review(
    cmd: Command,
    room: &Path,
    workspace: &Path,
    role: &crate::roles::Resolved,
    hooks: &Path,
    home: HomeMounts<'_>,
    account: &Path,
) -> Result<Command> {
    let path = std::env::var_os("PATH").context("missing PATH for Codex")?;
    let binary = std::env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .find_map(|dir| roomia_platform::fs::program_in(&dir, cmd.get_program()))
        .context("codex is not installed on an absolute PATH")?;
    let binary = roomia_platform::fs::canonicalize(binary)?;
    let home_dir = home.home;
    let mut wrapper = codex_review_mounts(room, workspace, role, hooks, home, account, &binary)?;
    let copies = clean_git_config(&mut wrapper, home_dir, workspace, Cover::Always)?;
    // Keep the launcher as bwrap's direct child for the supervisor's /proc lookup.
    wrapper.arg("--as-pid-1");
    program_folders::ensure_stay_read_only(Path::new(BWRAP), wrapper.get_args())?;
    let mut probe = Command::new(BWRAP);
    probe.args(wrapper.get_args()).args(["--", "/bin/true"]);
    roomia_platform::process::close_extra_fds_on_exec(&mut probe);
    copies.attach(&mut probe);
    probe_sandbox(probe)?;

    roomia_platform::process::close_extra_fds_on_exec(&mut wrapper);
    copies.attach(&mut wrapper);
    copy_env(&mut wrapper, &cmd);
    if let Some(name) = codex_login_file(&wrapper, &copies, &binary, account)? {
        bind_codex_login(&mut wrapper, account, &name)?;
        block_login_refresh(&mut wrapper, CODEX_TOKEN_HOSTS)?;
    }
    bind_codex_config(&mut wrapper, account, &[room, workspace])?;
    wrapper
        .arg("--chdir")
        .arg(workspace)
        .env("PWD", workspace)
        .args(["--", "/bin/sh", "-c", REVIEW_START, "sh"])
        .arg(binary)
        .args(cmd.get_args());
    Ok(wrapper)
}

/// Make a child output pipe readable without waiting past a session deadline.
pub(crate) fn set_nonblocking(pipe: &impl std::os::fd::AsFd) -> Result<()> {
    use nix::fcntl::{FcntlArg, OFlag, fcntl};
    fcntl(pipe, FcntlArg::F_SETFL(OFlag::O_NONBLOCK))?;
    Ok(())
}

/// With --unshare-pid --as-pid-1, bubblewrap's only child is the namespace init.
pub(crate) fn sandbox_init(pid: u32) -> Result<u32> {
    let children = fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"))?;
    Ok(children.trim().parse()?)
}

/// The namespace init is still our fixed launcher, blocked until we create .ready.
pub(crate) fn review_home(pid: u32, line: &[u8]) -> Result<fs::File> {
    use std::os::unix::fs::MetadataExt;
    ensure!(line == REVIEW_READY, "unexpected Codex sandbox startup");
    let child = sandbox_init(pid).context("locating Codex sandbox")?;
    let root = PathBuf::from(format!("/proc/{child}/root"));
    let home =
        roomia_platform::fs::open_dir_nofollow(&root.join(REVIEW_HOME.trim_start_matches('/')))?;
    ensure!(
        home.metadata()?.dev() != fs::metadata(root.join("tmp"))?.dev(),
        "missing private Codex HOME"
    );
    Ok(home)
}

fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

/// The host folders a Codex review gets empty ones for. `var_run` is [`VAR_RUN`].
pub(super) fn review_scratch(var_run: &str) -> Vec<&str> {
    let mut dirs = vec!["/tmp", "/var/tmp", "/dev/shm", RUN];
    if is_own_folder(Path::new(var_run)) {
        dirs.push(var_run);
    }
    dirs
}

/// Deliberately separate from the writable role mounts. Even an account with its
/// own config_dir, or a room with sandbox = "off", gets no writable host bind.
pub(super) fn codex_review_mounts(
    room: &Path,
    workspace: &Path,
    role: &crate::roles::Resolved,
    hooks: &Path,
    home: HomeMounts<'_>,
    account: &Path,
    binary: &Path,
) -> Result<Command> {
    ensure!(
        crate::adapters::Codex::private_review(role),
        "expected a read-only Codex role"
    );
    let real_home = roomia_platform::fs::canonicalize(home.home)?;
    valid_mount(&real_home)?;
    let account = match roomia_platform::fs::canonicalize(account) {
        Ok(dir) => dir,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let parent = account.parent().context("invalid Codex account")?;
            roomia_platform::fs::canonicalize(parent)?
                .join(account.file_name().context("invalid Codex account")?)
        }
        Err(e) => return Err(e.into()),
    };
    valid_mount(&account)?;
    ensure!(
        !overlaps(&account, &crate::state::base()?) && !real_home.starts_with(&account),
        "Codex account overlaps HOME or Roomia state"
    );
    for root in [
        Some(real_home.join(".config/roomia")),
        crate::quota::config_root(),
    ]
    .into_iter()
    .flatten()
    {
        let root = roomia_platform::fs::canonicalize(&root).unwrap_or(root);
        ensure!(
            !root.starts_with(&account),
            "Codex account contains Roomia configuration"
        );
    }
    let mut mounts = std::collections::BTreeSet::from([
        room.to_owned(),
        workspace.to_owned(),
        hooks.to_owned(),
        binary.to_owned(),
        room.join("routing.toml"),
    ]);
    let mut hidden = hidden_paths(home, &[room, workspace, hooks, binary], &[], None)?;
    // Masked below only where the review could see it, such as in the workspace.
    for (socket, directory) in bus_masks(super::keyring::bus_sockets()) {
        if !hidden.keys().any(|mask| socket.starts_with(mask)) {
            hidden.insert(socket, directory);
        }
    }
    // A hidden path needs no read-only bind. Keep checking account overlaps.
    for path in role.protection.mounts(false, false)? {
        if overlaps(&path, &account) || !hidden.keys().any(|mask| path.starts_with(mask)) {
            mounts.insert(path);
        }
    }
    if let Some(git) = &role.protection.isolated {
        ensure!(
            !overlaps(&account, &git.project),
            "Codex account overlaps project"
        );
        mounts.extend([
            git.shared_git.clone(),
            git.shared_objects.clone(),
            git.common_git.clone(),
        ]);
    }
    if account.try_exists()? {
        ensure!(account.is_dir(), "invalid Codex account folder");
        if !hidden.keys().any(|mask| account.starts_with(mask)) {
            hidden.retain(|mask, _| !mask.starts_with(&account));
            hidden.insert(account.clone(), true);
        }
    }

    let mut wrapper = Command::new(BWRAP);
    wrapper.args([
        "--unshare-user",
        "--unshare-pid",
        "--unshare-ipc",
        "--die-with-parent",
        "--new-session",
        "--cap-drop",
        "ALL",
        "--ro-bind",
        "/",
        "/",
        "--dev",
        "/dev",
        "--proc",
        "/proc",
    ]);
    if !role.capabilities.network {
        wrapper.arg("--unshare-net");
    }
    let private = Path::new(REVIEW_HOME);
    let scratch = review_scratch(VAR_RUN);
    for &dir in &scratch {
        wrapper.args(["--perms", "0700", "--size", "67108864", "--tmpfs", dir]);
    }
    if let Ok(dns) = roomia_platform::fs::canonicalize("/etc/resolv.conf")
        && (dns.starts_with(RUN) || dns.starts_with(VAR_RUN))
    {
        mounts.insert(dns);
    }
    ensure!(
        !overlaps(&real_home, private)
            && !overlaps(&account, private)
            && !scratch
                .iter()
                .any(|dir| Path::new(dir).starts_with(&real_home)
                    || Path::new(dir).starts_with(&account)),
        "overlapping private HOME or scratch mount"
    );
    wrapper.args([
        "--perms",
        "0700",
        "--size",
        "134217728",
        "--tmpfs",
        REVIEW_HOME,
    ]);
    let mask_home = !scratch.iter().any(|dir| real_home.starts_with(dir));
    if mask_home {
        wrapper
            .args(["--perms", "0700", "--size", "1048576", "--tmpfs"])
            .arg(&real_home);
    }
    for dir in &mounts {
        valid_mount(dir)?;
        ensure!(
            roomia_platform::fs::canonicalize(dir)? == *dir
                && !overlaps(dir, private)
                && !real_home.starts_with(dir)
                && !overlaps(dir, &account)
                && !scratch.iter().any(|path| Path::new(path).starts_with(dir))
                && !hidden.keys().any(|mask| dir.starts_with(mask)),
            "overlapping or noncanonical Codex review mount: {}",
            dir.display()
        );
        wrapper.arg("--ro-bind").arg(dir).arg(dir);
    }
    if mask_home {
        wrapper.arg("--remount-ro").arg(&real_home);
    }
    // Mask secrets inside re-exposed trees last. Elsewhere the empty filesystems
    // already hide them, so do not recreate their host paths there.
    for (path, directory) in hidden {
        if (path.starts_with(&real_home) || scratch.iter().any(|dir| path.starts_with(dir)))
            && !mounts.iter().any(|dir| path.starts_with(dir))
        {
            continue;
        }
        if directory {
            wrapper
                .args(["--perms", "0700", "--size", "4096", "--tmpfs"])
                .arg(&path)
                .arg("--remount-ro")
                .arg(&path);
        } else {
            wrapper.args(["--ro-bind", "/dev/null"]).arg(&path);
        }
    }
    wrapper.args([
        "--setenv",
        "HOME",
        REVIEW_HOME,
        "--unsetenv",
        "DBUS_SESSION_BUS_ADDRESS",
    ]);
    for (key, folder) in [
        ("CODEX_HOME", ".codex"),
        ("XDG_CACHE_HOME", ".cache"),
        ("XDG_CONFIG_HOME", ".config"),
        ("XDG_DATA_HOME", ".local/share"),
        ("XDG_STATE_HOME", ".local/state"),
        ("XDG_RUNTIME_DIR", ".runtime"),
    ] {
        let dir = private.join(folder);
        wrapper
            .args(["--perms", "0700", "--dir"])
            .arg(&dir)
            .args(["--setenv", key])
            .arg(dir);
    }
    for key in ["TMPDIR", "TMP", "TEMP"] {
        wrapper.args(["--setenv", key, "/var/tmp"]);
    }
    wrapper.args(["--setenv", "PATH", "/usr/local/bin:/usr/bin:/bin"]);
    Ok(wrapper)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::linux::test_support::mount_of;

    #[test]
    fn codex_review_keeps_private_scratch_and_read_only_binds_without_granting_a_shell()
    -> Result<()> {
        use crate::{
            adapter::SessionRun, adapters::Codex, roles::Policy, room::Room, route::Settings,
        };
        let fixture = tempfile::tempdir()?;
        let base = roomia_platform::fs::canonicalize(fixture.path())?;
        let _state = crate::state::test_state::StateHome::set(base.join("state"));
        let home = base.join("home");
        let workspace = home.join("project");
        fs::create_dir_all(&workspace)?;
        let room = Room::init_with_workspace(workspace.join(".roomia"), Some(&workspace))?;
        let git = workspace.join(".git");
        let hooks = base.join("hooks");
        let account = base.join("selected");
        let sibling = base.join("other");
        // The default protect glob also matches this hidden file.
        let secret = workspace.join(".env");
        fs::write(&secret, "")?;
        let binary = home.join("codex");
        for path in [&git, &hooks, &account, &sibling] {
            fs::create_dir_all(path)?;
        }
        fs::write(&binary, "")?;
        fs::write(account.join("auth.json"), "fixture")?;
        fs::write(
            room.path().join("routing.toml"),
            "[codex]\nrole='intern'\nsandbox='off'\n",
        )?;
        let settings = Settings::load(room.path())?;
        let policy = Policy::load(&room)?;
        let resolve = |role, approved| {
            settings.resolve_adapter_role(&room, &policy, "codex", "codex", Some(role), approved)
        };
        assert!(resolve("junior", false).is_err());
        for name in ["intern", "junior"] {
            let mut role = resolve(name, true)?;
            let private = |role: &crate::roles::Resolved, selected: &Path| {
                codex_review_mounts(
                    room.path(),
                    &workspace,
                    role,
                    &hooks,
                    HomeMounts {
                        home: &home,
                        mode: SandboxHome::Real,
                        hide: &[sibling.clone(), secret.clone()],
                    },
                    selected,
                    &binary,
                )
            };
            let headless = |role: &crate::roles::Resolved| {
                Codex::default().headless_cmd(&room, &SessionRun::default(), "review", Some(role))
            };
            assert!(
                headless(&role)
                    .get_args()
                    .any(|a| a == "features.shell_tool=false")
            );
            assert!(private(&role, &account).is_err());
            role.capabilities.restrict_to_read_only();
            assert!(!role.capabilities.unrestricted_shell());
            let cmd = headless(&role);
            assert!(cmd.get_args().any(|a| a == "features.shell_tool=false"));
            assert!(!cmd.get_args().any(|a| a == "features.shell_tool=true"));
            assert!(cmd.get_args().any(|a| a == "read-only"));
            let wrapper = private(&role, &account)?;
            let args: Vec<_> = wrapper.get_args().collect();
            assert!(!args.windows(3).any(|a| a
                == [
                    OsStr::new("--ro-bind"),
                    secret.as_os_str(),
                    secret.as_os_str()
                ]));
            for flag in [
                "--bind",
                "--bind-try",
                "--bind-fd",
                "--dev-bind",
                "--dev-bind-try",
            ] {
                assert!(!args.contains(&OsStr::new(flag)));
            }
            for path in [
                Path::new("/"),
                room.path(),
                &workspace,
                &git,
                &binary,
                &hooks,
            ] {
                assert_eq!(mount_of(&wrapper, path), Some(OsStr::new("--ro-bind")));
            }
            for path in review_scratch(VAR_RUN).into_iter().chain([REVIEW_HOME]) {
                assert!(
                    args.windows(4)
                        .any(|a| a[0] == "--size" && a[2] == "--tmpfs" && a[3] == path)
                );
            }
            assert!(
                args.windows(3)
                    .any(|a| a == ["--setenv", "HOME", REVIEW_HOME])
            );
            assert!(args.windows(3).any(|a| a
                == [
                    OsStr::new("--ro-bind"),
                    OsStr::new("/dev/null"),
                    secret.as_os_str()
                ]));
            for key in [
                "CODEX_HOME",
                "XDG_CACHE_HOME",
                "XDG_CONFIG_HOME",
                "XDG_DATA_HOME",
                "XDG_STATE_HOME",
                "XDG_RUNTIME_DIR",
            ] {
                assert!(args.windows(3).any(|a| a[0] == "--setenv"
                    && a[1] == key
                    && Path::new(a[2]).starts_with(REVIEW_HOME)));
            }
            for path in [&account, &sibling] {
                assert_eq!(mount_of(&wrapper, path), None);
            }
            // The meeting exception enables the tool without granting a writable bind.
            crate::meeting::permissions::restrict(
                "codex",
                crate::instances::Agent::Codex,
                role.role,
                true,
                &mut role.capabilities,
            )?;
            assert!(
                headless(&role)
                    .get_args()
                    .any(|arg| arg == "features.shell_tool=true")
            );
            let guest = private(&role, &account)?;
            // Like a normal private review, the CLI must still reach its API.
            assert!(!guest.get_args().any(|arg| arg == "--unshare-net"));
            for path in [room.path(), workspace.as_path()] {
                assert_eq!(mount_of(&guest, path), Some(OsStr::new("--ro-bind")));
            }
            assert!(private(&role, &git).is_err());
            assert!(private(&role, &workspace).is_err());
            assert!(private(&role, &home).is_err());
        }
        Ok(())
    }
}
