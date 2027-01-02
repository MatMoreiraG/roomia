use super::*;

pub(crate) fn sandbox_command(
    room: &Path,
    workspace: &Path,
    policy: SandboxPolicy<'_>,
    home: HomeMounts<'_>,
    writable_dirs: &[PathBuf],
) -> Result<Command> {
    let isolated = policy
        .role
        .and_then(|role| role.protection.isolated.as_ref());
    let native_workspace = native_workspace(policy);
    let scratch = BuildScratch::load(home.home);
    let mut wrapper = sandbox_root(policy.native, native_workspace, scratch);
    let dirs = [room, workspace]
        .into_iter()
        .collect::<std::collections::BTreeSet<_>>();
    let mount = |dir: &Path| {
        if policy.role.is_none_or(|role| {
            (dir == workspace && role.capabilities.scope() == EditScope::Workspace)
                || role.room_writable()
        }) {
            "--bind"
        } else {
            "--ro-bind"
        }
    };
    if policy.role.is_some_and(|role| !role.capabilities.network) {
        wrapper.arg("--unshare-net");
    }
    if scratch != BuildScratch::Disk {
        export_build_env(
            &mut wrapper,
            scratch_dir(policy.native, native_workspace),
            workspace,
        );
    }
    let private = if home.mode == SandboxHome::Private {
        let canonical = roomia_platform::fs::canonicalize(home.home)?;
        valid_mount(&canonical)?;
        anyhow::ensure!(
            !dirs.contains(canonical.as_path()),
            "private home cannot also be the room or workspace"
        );
        Some(canonical)
    } else {
        None
    };
    if let Some(home) = &private {
        // Mount a parent workspace first so it cannot uncover HOME afterward.
        for &dir in dirs.iter().filter(|dir| home.starts_with(dir)) {
            valid_mount(dir)?;
            wrapper.arg(mount(dir)).arg(dir).arg(dir);
        }
        wrapper
            .args(["--perms", "0700", "--tmpfs"])
            .arg(home)
            .env("HOME", home);
    }
    if isolated.is_some() {
        mount_test_fixture_cache(&mut wrapper, &home, &[room, workspace]);
    }

    if isolated.is_some() {
        let state = crate::state::base()?;
        valid_mount(&state)?;
        wrapper.arg("--ro-bind").arg(&state).arg(&state);
    }
    for dir in dirs {
        if private.as_ref().is_some_and(|home| home.starts_with(dir)) {
            continue;
        }
        valid_mount(dir)?;
        wrapper.arg(mount(dir)).arg(dir).arg(dir);
    }
    let role_config = if policy.role.is_some() {
        let mut paths = vec![home.home.join(".config/roomia")];
        paths.extend(crate::quota::config_root());
        let mut config = std::collections::BTreeSet::new();
        let mut budgets = std::collections::BTreeSet::new();
        for path in paths {
            if !private.as_ref().is_some_and(|home| path.starts_with(home)) {
                fs::create_dir_all(&path)?;
            }
            let Ok(root) = roomia_platform::fs::canonicalize(&path) else {
                continue;
            };
            if private.as_ref().is_some_and(|home| root.starts_with(home)) {
                continue;
            }
            valid_mount(&root)?;
            ensure!(
                writable_dirs.iter().all(|dir| !root.starts_with(dir)),
                "provider state overlaps Roomia configuration: {}",
                root.display()
            );
            for name in ["budgets.toml", "budgets"] {
                match roomia_platform::fs::canonicalize(root.join(name)) {
                    Ok(path) => {
                        budgets.insert(path);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
            config.insert(root);
        }
        for path in config {
            wrapper.arg("--ro-bind").arg(&path).arg(&path);
        }
        budgets
    } else {
        Default::default()
    };
    if let Some(isolated) = isolated {
        // A room bind at the checkout root can hide earlier mounts beneath it.
        for dir in [
            &isolated.shared_git,
            &isolated.shared_objects,
            &isolated.common_git,
        ] {
            valid_mount(dir)?;
            wrapper.arg("--ro-bind").arg(dir).arg(dir);
        }
        if policy
            .role
            .is_some_and(|role| role.capabilities.can.contains(&Action::Commit))
        {
            for dir in &isolated.writable_git {
                valid_mount(dir)?;
                wrapper.arg("--bind").arg(dir).arg(dir);
            }
            valid_mount(&isolated.objects_info)?;
            wrapper
                .arg("--ro-bind")
                .arg(&isolated.objects_info)
                .arg(&isolated.objects_info);
        }
    }
    // The shared checkout has a writable root even without a worker login (#330).
    // Protect the other CLI and shared skills before masking secrets and binding
    // the selected account back writable. Its own inputs are locked in last_mounts.
    if super::prepare::writable_home(policy, home.mode) {
        for name in crate::platform::CLI_CONFIG {
            let path = roomia_platform::fs::canonicalize(home.home.join(name))
                .map_err(|error| super::refused(error.into()))?;
            if !super::is_device(&path) {
                valid_mount(&path).map_err(super::refused)?;
                wrapper.arg("--ro-bind").arg(&path).arg(&path);
            }
        }
    }
    // Finding (#248): `hidden_paths` excludes paths at or under `writable_dirs` on purpose, and
    // a mask on an ancestor of a provider `writable_dir` (such as `~/.gemini` or
    // `~/.config/roomia/accounts`) must run before `--bind` so only that deliberate exception is
    // bound inside the empty tmpfs. Later non-provider `--bind` mounts (`active_draft` and
    // `EditScope::Deliverables` `delivery_dirs`) and `--ro-bind` mounts would re-expose earlier
    // masks beneath them, so masks that do not contain a `writable_dir` are emitted last.
    let mut hidden = std::collections::BTreeMap::new();
    let canonical_writable: Vec<_> = if home.mode != SandboxHome::Real {
        writable_dirs.iter().map(canonical_or_self).collect()
    } else {
        Vec::new()
    };
    let contains_writable =
        |mask: &Path| canonical_writable.iter().any(|dir| dir.starts_with(mask));
    if home.mode != SandboxHome::Real {
        hidden = hidden_paths(home, &[room, workspace], writable_dirs, policy.cli)?;
        let masks: Vec<_> = hidden
            .iter()
            .filter(|(path, _)| {
                contains_writable(path) && needs_mask(private.as_deref(), &wrapper, path)
            })
            .collect();
        mount_hidden(&mut wrapper, masks);
    }
    for dir in writable_dirs {
        valid_mount(dir)?;
        if policy.role.is_some() {
            let state = crate::state::base()?;
            anyhow::ensure!(
                !state.starts_with(dir)
                    && !dir.starts_with(&state)
                    && !room.starts_with(dir)
                    && !workspace.starts_with(dir)
                    && !dir.starts_with(room)
                    && !dir.starts_with(workspace)
                    && isolated.is_none_or(|isolated| {
                        [
                            &isolated.project,
                            &isolated.shared_git,
                            &isolated.shared_objects,
                        ]
                        .into_iter()
                        .all(|path| !dir.starts_with(path) && !path.starts_with(dir))
                    }),
                "provider state overlaps roomia state or the project: {}",
                dir.display()
            );
        }
        wrapper.arg("--bind").arg(dir).arg(dir);
    }
    if let Some(role) = policy.role {
        if let Some(draft) = crate::vault::active_draft(room, role)
            && let Some(dir) = draft.parent()
        {
            valid_mount(dir)?;
            wrapper.arg("--bind").arg(dir).arg(dir);
        }
        if role.capabilities.scope() == EditScope::Deliverables {
            for path in role.protection.delivery_dirs() {
                if !path.try_exists()? {
                    fs::create_dir(&path)?;
                }
                anyhow::ensure!(
                    fs::symlink_metadata(&path)?.is_dir(),
                    "deliverables must be a real directory"
                );
                wrapper.arg("--bind").arg(&path).arg(&path);
            }
        }
        for path in role.protection.mounts(
            role.capabilities.can.contains(&Action::Commit),
            role.capabilities.scope() == EditScope::Workspace,
        )? {
            valid_mount(&path)?;
            let canonical_path = canonical_or_self(&path);
            if !hidden.keys().any(|mask| canonical_path.starts_with(mask)) {
                wrapper.arg("--ro-bind").arg(&path).arg(&path);
            }
        }
    }
    if let Some(path) = policy.hooks {
        valid_mount(path)?;
        if isolated.is_none() {
            let state = crate::state::base()?;
            valid_mount(&state)?;
            let canonical_state = canonical_or_self(&state);
            if !hidden.keys().any(|mask| canonical_state.starts_with(mask)) {
                wrapper.arg("--ro-bind").arg(&state).arg(&state);
            }
        }
        wrapper.arg("--ro-bind").arg(path).arg(path);
    }
    for path in role_config {
        valid_mount(&path)?;
        if !hidden.keys().any(|mask| path.starts_with(mask))
            && !private.as_ref().is_some_and(|home| path.starts_with(home))
        {
            // Also protect a symlink target or a file beneath a later writable mount.
            wrapper.arg("--ro-bind").arg(&path).arg(&path);
        }
    }
    wrapper
        .arg("--ro-bind")
        .arg(policy.routing)
        .arg(policy.routing);
    let masks: Vec<_> = hidden
        .iter()
        .filter(|(path, _)| {
            !contains_writable(path) && needs_mask(private.as_deref(), &wrapper, path)
        })
        .collect();
    mount_hidden(&mut wrapper, masks);
    wrapper.arg("--chdir").arg(workspace).env("PWD", workspace);
    Ok(wrapper)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::spawn;
    use crate::platform::linux::test_support::mount_of;

    #[test]
    fn checkout_root_room_keeps_the_private_git_mounts() -> Result<()> {
        use crate::{roles, room::Room, route::Settings, workspace::Worktree};

        let fixture = crate::sandbox_fixture_dir()?;
        let project = fixture.path().join("project");
        let room = Room::init(&project)?;
        for args in [
            &["init", "-q", "-b", "main"][..],
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--allow-empty",
                "-m",
                "base",
            ],
        ] {
            let output = crate::test_git(room.path()).args(args).output()?;
            assert!(output.status.success(), "{:?}", output.stderr);
        }
        let worktree = Worktree::create(&room, "mounts")?;
        let settings = Settings::load(room.path())?;
        let policy = roles::Policy::load(&room)?;
        let mut role = settings.resolve_adapter_role(
            &room,
            &policy,
            "codex",
            "codex",
            Some("senior"),
            // Senior is above the built-in junior ceiling: the user approved it.
            true,
        )?;
        role.protection.use_worktree(&worktree);
        let sandboxed = |role: &roles::Resolved| {
            sandbox_command(
                room.path(),
                &worktree.path,
                SandboxPolicy {
                    routing: &room.path().join("routing.toml"),
                    role: Some(role),
                    hooks: None,
                    native: true,
                    keyring: false,
                    cli: None,
                },
                HomeMounts {
                    home: fixture.path(),
                    mode: SandboxHome::Real,
                    hide: &[],
                },
                &[],
            )
        };
        let mounts = worktree.mounts();
        // No called role commits since #98: a senior sees the checkout's Git data read-only,
        // and roomia commits the job's diff itself.
        assert!(!role.capabilities.can.contains(&Action::Commit));
        let senior = sandboxed(&role)?;
        let senior: Vec<_> = senior.get_args().collect();
        for dir in &mounts.writable_git {
            assert!(
                !senior
                    .windows(3)
                    .any(|entry| entry[0] == "--bind" && entry[1] == dir.as_os_str()),
                "{} is writable",
                dir.display()
            );
        }
        // The sandbox still handles a role that may commit.
        role.capabilities.can.insert(Action::Commit);
        let wrapper = sandboxed(&role)?;
        let args: Vec<_> = wrapper.get_args().collect();
        let mount_position = |kind, path: &Path| {
            args.windows(3)
                .position(|entry| {
                    entry
                        == [
                            std::ffi::OsStr::new(kind),
                            path.as_os_str(),
                            path.as_os_str(),
                        ]
                })
                .unwrap_or_else(|| panic!("missing {kind} {}", path.display()))
        };
        let room_bind = mount_position("--ro-bind", room.path());
        let shared = mount_position("--ro-bind", &mounts.shared_objects);
        let private = mount_position("--ro-bind", &mounts.common_git);
        assert!(room_bind < shared && room_bind < private);
        for dir in &mounts.writable_git {
            assert!(private < mount_position("--bind", dir));
            assert!(!dir.starts_with(&mounts.shared_git));
        }
        assert!(
            mount_position("--bind", &mounts.common_git.join("objects"))
                < mount_position("--ro-bind", &mounts.objects_info)
        );

        let mut probe = Command::new(BWRAP);
        probe.args([
            "--unshare-user",
            "--unshare-pid",
            "--ro-bind",
            "/",
            "/",
            "--",
            "/bin/true",
        ]);
        if spawn(probe, Duration::from_secs(5), |_| Ok(())).is_ok_and(|out| out.status.success()) {
            let mut shell = roomia_platform::shell::posix();
            shell
                .args([
                    "-eu",
                    "-c",
                    r#"
                test -w "$(/usr/bin/git rev-parse --absolute-git-dir)"
                test -w "$2/objects"
                test ! -w "$2/objects/info/alternates"
                test ! -w "$1"
                /usr/bin/git -c user.name=Fixture -c user.email=fixture@example.invalid \
                    commit --allow-empty -m 'sandbox commit'
            "#,
                    "sh",
                ])
                .arg(&mounts.shared_objects)
                .arg(&mounts.common_git)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null");
            spawn(wrap(wrapper, shell), Duration::from_secs(5), |_| Ok(()))?
                .ensure_success("checkout-root room Git mounts")?;
        }
        Ok(())
    }

    #[test]
    fn a_session_bus_outside_run_is_masked_after_every_other_mount() -> Result<()> {
        let fixture = crate::sandbox_fixture_dir()?;
        let base = roomia_platform::fs::canonicalize(fixture.path())?;
        let workspace = base.join("project");
        let state = base.join("state");
        let bin = state.join("bin");
        for dir in [&workspace, &bin] {
            fs::create_dir_all(dir)?;
        }
        let program = bin.join("agent");
        fs::write(&program, "")?;
        let routing = workspace.join("routing.toml");
        let policy = SandboxPolicy {
            routing: &routing,
            role: None,
            hooks: None,
            native: false,
            keyring: false,
            cli: None,
        };
        let home = HomeMounts {
            home: &base,
            mode: SandboxHome::Real,
            hide: &[],
        };
        let writable = [state];
        let mut wrapper = sandbox_command(&workspace, &workspace, policy, home, &writable)?;
        let bus = workspace.join("bus");
        let in_run = [RUN, VAR_RUN].map(|run| Path::new(run).join("user/1000/bus"));
        let sockets = in_run.iter().chain([&bus]).cloned().collect();
        let state = state_mounts(policy, &Command::new(&program), &writable)?;
        last_mounts(&mut wrapper, &state, sockets)?;

        assert_eq!(mount_of(&wrapper, &bin), Some(OsStr::new("--ro-bind")));
        let args: Vec<_> = wrapper.get_args().collect();
        assert!(
            args.ends_with(&[
                OsStr::new("--ro-bind"),
                OsStr::new("/dev/null"),
                bus.as_os_str()
            ]),
            "{args:?}"
        );
        for socket in &in_run {
            assert!(!args.contains(&socket.as_os_str()), "{args:?}");
        }
        Ok(())
    }

    #[test]
    fn builds_bwrap_arguments() -> Result<()> {
        let mut cmd = Command::new("opencode");
        cmd.args(["run", "a prompt"])
            .env("OPENCODE_CONFIG_CONTENT", "{}");
        let cmd = wrap(
            sandbox_command(
                Path::new("/tmp/room"),
                Path::new("/tmp/workspace"),
                SandboxPolicy {
                    routing: Path::new("/tmp/room/routing.toml"),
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
                &[PathBuf::from("/home/test/.cache/opencode")],
            )?,
            cmd,
        );
        assert_eq!(cmd.get_program(), BWRAP);
        // The private /run keeps what the host links there; see `private_run`.
        let mut args: Vec<_> = cmd.get_args().collect();
        let run = args.iter().position(|arg| *arg == "/run").unwrap() - 3;
        let end = args
            .windows(2)
            .position(|pair| pair == ["--unsetenv", "DBUS_SESSION_BUS_ADDRESS"])
            .unwrap();
        args.drain(run..end + 2);
        assert_eq!(
            args,
            [
                "--unshare-user",
                "--disable-userns",
                "--unshare-pid",
                "--unshare-ipc",
                "--die-with-parent",
                "--new-session",
                "--ro-bind",
                "/",
                "/",
                "--dev",
                "/dev",
                "--proc",
                "/proc",
                "--perms",
                "0700",
                "--tmpfs",
                "/tmp",
                "--bind",
                "/tmp/room",
                "/tmp/room",
                "--bind",
                "/tmp/workspace",
                "/tmp/workspace",
                "--bind",
                "/home/test/.cache/opencode",
                "/home/test/.cache/opencode",
                "--ro-bind",
                "/tmp/room/routing.toml",
                "/tmp/room/routing.toml",
                "--chdir",
                "/tmp/workspace",
                "--",
                "opencode",
                "run",
                "a prompt",
            ]
        );
        assert!(
            cmd.get_envs()
                .any(|(key, value)| key == "PWD" && value.is_some_and(|v| v == "/tmp/workspace"))
        );
        assert!(cmd.get_envs().any(
            |(key, value)| key == "OPENCODE_CONFIG_CONTENT" && value.is_some_and(|v| v == "{}")
        ));
        Ok(())
    }

    /// Issue #307: a program folder the sandbox could write is refused, as roomwrap does. The
    /// tests put `bwrap` in the folder they check; the real program folders are checked too.
    #[test]
    fn a_writable_program_folder_is_refused() -> Result<()> {
        use std::os::unix::fs::symlink;

        let fixture = crate::sandbox_fixture_dir()?;
        let base = roomia_platform::fs::canonicalize(fixture.path())?;
        let home = base.join("home");
        let tools = home.join(".local/bin");
        let inside = tools.join("project");
        let sibling = home.join(".local/bin-old");
        let project = home.join("project");
        let outside = base.join("outside");
        for dir in [&inside, &sibling, &project, &outside] {
            fs::create_dir_all(dir)?;
        }
        let home_link = base.join("home-link");
        symlink(&home, &home_link)?;
        let tools_link = base.join("tools-link");
        symlink(&tools, &tools_link)?;
        let profile = home.join("profile");
        symlink(&outside, &profile)?;

        let room = base.join("room");
        let check = |tools: &Path, workspace: &Path, writable: &[PathBuf]| {
            let mounts = sandbox_command(
                &room,
                workspace,
                SandboxPolicy {
                    routing: &room.join("routing.toml"),
                    role: None,
                    hooks: None,
                    native: false,
                    keyring: false,
                    cli: None,
                },
                HomeMounts {
                    home: &base,
                    mode: SandboxHome::Real,
                    hide: &[],
                },
                writable,
            )?;
            program_folders::ensure_stay_read_only(&tools.join("bwrap"), mounts.get_args())
        };

        for (tools, workspace) in [
            // The workspace holds the folder, is the folder, or is in it.
            (&tools, &home),
            (&tools, &tools),
            (&tools, &inside),
            // The folder doesn't exist yet and could be made.
            (&home.join("later/bin"), &home),
            // Either one is named by a link.
            (&tools, &home_link),
            (&tools_link, &home),
            // The folder is elsewhere, but the link to it could be replaced.
            (&profile, &home),
        ] {
            let error = check(tools, workspace, &[])
                .expect_err("a writable program folder")
                .to_string();
            assert!(error.contains(&tools.display().to_string()), "{error}");
            assert!(error.contains("outside the sandbox"), "{error}");
        }
        // A provider's own writable folder counts like the workspace.
        assert!(check(&tools, &project, std::slice::from_ref(&home)).is_err());

        for workspace in [&project, &sibling] {
            check(&tools, workspace, &[])?;
            check(&tools_link, workspace, &[])?;
        }
        Ok(())
    }

    #[test]
    fn the_last_mount_over_a_program_folder_decides() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let base = roomia_platform::fs::canonicalize(fixture.path())?;
        let tools = base.join("bin");
        fs::create_dir(&tools)?;
        let check = |mounts: &[(&str, &Path)]| {
            // The provider's own sandbox: its writable root alone refuses nothing.
            let mut wrapper = sandbox_root(true, true, BuildScratch::Disk);
            for (flag, path) in mounts {
                wrapper.arg(flag).arg(path);
                if *flag != "--tmpfs" {
                    wrapper.arg(path);
                }
            }
            program_folders::ensure_stay_read_only(&tools.join("bwrap"), wrapper.get_args())
        };
        check(&[])?;
        check(&[("--bind", &base), ("--ro-bind", &tools)])?;
        check(&[("--bind", &base), ("--tmpfs", &tools)])?;
        assert!(check(&[("--ro-bind", &tools), ("--bind", &base)]).is_err());
        Ok(())
    }

    #[test]
    fn home_policies_mask_fixture_paths_and_keep_agent_state() -> Result<()> {
        // The sandbox mounts its own /tmp, so put this mock HOME elsewhere.
        let home = crate::sandbox_fixture_dir()?;
        let workspace = home.path().join("project");
        let room = home.path().join("room");
        let config = home.path().join(".config/opencode");
        for path in [&workspace, &room, &config, &home.path().join(".ssh")] {
            fs::create_dir_all(path)?;
        }
        let policy = room.join("routing.toml");
        fs::write(&policy, "")?;
        fs::write(home.path().join(".ssh/fixture"), "test fixture")?;
        fs::write(home.path().join(".netrc"), "test fixture")?;
        fs::write(home.path().join("extra"), "test fixture")?;
        fs::write(home.path().join("visible"), "test fixture")?;
        fs::write(config.join("settings"), "test fixture")?;
        let hide = ["extra".into(), ".config/opencode".into()];

        let mount = |mode| HomeMounts {
            home: home.path(),
            mode,
            hide: &hide,
        };
        let masked = sandbox_command(
            &room,
            &workspace,
            SandboxPolicy {
                routing: &policy,
                role: None,
                hooks: None,
                native: false,
                keyring: false,
                cli: None,
            },
            mount(SandboxHome::HideSecrets),
            std::slice::from_ref(&config),
        )?;
        let args = masked.get_args().collect::<Vec<_>>();
        assert!(
            args.windows(2)
                .any(|args| args == ["--tmpfs", home.path().join(".ssh").to_str().unwrap()])
        );
        for file in [".netrc", "extra"] {
            assert!(args.windows(3).any(|args| args
                == [
                    "--ro-bind",
                    "/dev/null",
                    home.path().join(file).to_str().unwrap()
                ]));
        }
        assert!(
            args.windows(3)
                .any(|args| args == ["--bind", config.to_str().unwrap(), config.to_str().unwrap()])
        );
        assert!(
            !args
                .windows(2)
                .any(|args| args == ["--tmpfs", config.to_str().unwrap()])
        );
        assert!(!args.contains(&std::ffi::OsStr::new("--unshare-net")));

        for (mode, checks) in [
            (
                SandboxHome::HideSecrets,
                r#"test -d "$HOME/.ssh" && test ! -e "$HOME/.ssh/fixture" && test ! -s "$HOME/.netrc" && test ! -s "$HOME/extra" && test -f "$HOME/visible""#,
            ),
            (
                SandboxHome::Private,
                r#"test ! -e "$HOME/.ssh" && test ! -e "$HOME/.netrc" && test ! -e "$HOME/visible""#,
            ),
            (
                SandboxHome::Real,
                r#"test -f "$HOME/.ssh/fixture" && test -s "$HOME/.netrc" && test -s "$HOME/extra""#,
            ),
        ] {
            let wrapper = sandbox_command(
                &room,
                &workspace,
                SandboxPolicy {
                    routing: &policy,
                    role: None,
                    hooks: None,
                    native: false,
                    keyring: false,
                    cli: None,
                },
                mount(mode),
                std::slice::from_ref(&config),
            )?;
            let mut shell = roomia_platform::shell::posix();
            let verify = format!(
                r#"{checks} && test -f "$HOME/.config/opencode/settings" && test -w . && test -w "$1""#
            );
            shell
                .args(["-c", &verify, "sh"])
                .arg(&room)
                .env("HOME", home.path());
            let mut probe = Command::new(BWRAP);
            probe.args([
                "--unshare-user",
                "--disable-userns",
                "--unshare-pid",
                "--ro-bind",
                "/",
                "/",
                "--",
                "/bin/true",
            ]);
            if spawn(probe, Duration::from_secs(5), |_| Ok(()))
                .is_ok_and(|output| output.status.success())
            {
                spawn(wrap(wrapper, shell), Duration::from_secs(5), |_| Ok(()))?
                    .ensure_success(&format!("{mode:?} sandbox home policy fixture"))?;
            }
        }
        Ok(())
    }

    #[test]
    fn cursor_sandbox_binds_grok_writable_and_hides_other_credentials() -> Result<()> {
        let home = crate::sandbox_fixture_dir()?;
        let workspace = home.path().join("project");
        let room = home.path().join("room");
        for path in [
            &workspace,
            &room,
            &home.path().join(".ssh"),
            &home.path().join(".claude"),
            &home.path().join(".grok/bin"),
        ] {
            fs::create_dir_all(path)?;
        }
        let policy = room.join("routing.toml");
        fs::write(&policy, "")?;
        let base = roomia_platform::fs::canonicalize(home.path())?;
        let mounts = || HomeMounts {
            home: home.path(),
            mode: SandboxHome::HideSecrets,
            hide: &[],
        };
        let plan = |dirs: &[PathBuf]| {
            sandbox_command(
                &room,
                &workspace,
                SandboxPolicy {
                    routing: &policy,
                    role: None,
                    hooks: None,
                    native: false,
                    keyring: false,
                    cli: None,
                },
                mounts(),
                dirs,
            )
        };

        let cursor = plan(&crate::adapters::cursor::state_dirs(home.path())?)?;
        let args = cursor.get_args().collect::<Vec<_>>();
        let grok = base.join(".grok");
        assert!(
            args.windows(3)
                .any(|args| args == ["--bind", grok.to_str().unwrap(), grok.to_str().unwrap()])
        );
        // Nothing wider than the agent's own folders is writable, and no other login is exposed.
        assert!(!args.iter().any(|arg| *arg == base.as_os_str()));
        assert!(
            !args
                .windows(2)
                .any(|args| args == ["--tmpfs", grok.to_str().unwrap()])
        );
        for hidden in [".ssh", ".claude"] {
            assert!(
                args.windows(2)
                    .any(|args| args == ["--tmpfs", base.join(hidden).to_str().unwrap()])
            );
        }

        // Every other agent's sandbox hides ~/.grok.
        let other = plan(&[])?;
        let args = other.get_args().collect::<Vec<_>>();
        assert!(
            args.windows(2)
                .any(|args| args == ["--tmpfs", grok.to_str().unwrap()])
        );
        assert!(
            !args
                .windows(3)
                .any(|args| args == ["--bind", grok.to_str().unwrap(), grok.to_str().unwrap()])
        );
        Ok(())
    }

    #[test]
    fn hides_instance_config_dirs_and_binds_only_the_selected_login() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let home = fixture.path().join("home");
        let room = fixture.path().join("room");
        let workspace = fixture.path().join("project");
        let selected = fixture.path().join("selected");
        let sibling = fixture.path().join("sibling");
        let default = home.join(".claude");
        for dir in [&room, &workspace, &selected, &sibling, &default] {
            fs::create_dir_all(dir)?;
        }
        let routing = room.join("routing.toml");
        fs::write(
            &routing,
            format!(
                "[claude2]\nadapter = 'claude'\nconfig_dir = '{}'\n[claude3]\nadapter = 'claude'\nconfig_dir = '{}'\n",
                selected.display(),
                sibling.display()
            ),
        )?;
        let settings = crate::route::Settings::load(&room)?;
        let hide: Vec<_> = settings
            .agents()
            .filter_map(|name| settings.config_dir(name).map(Path::to_owned))
            .collect();
        let command = sandbox_command(
            &room,
            &workspace,
            SandboxPolicy {
                routing: &routing,
                role: None,
                hooks: None,
                native: true,
                keyring: false,
                cli: None,
            },
            HomeMounts {
                home: &home,
                mode: SandboxHome::HideSecrets,
                hide: &hide,
            },
            std::slice::from_ref(&selected),
        )?;
        let args: Vec<_> = command.get_args().collect();
        for masked in [&default, &sibling] {
            assert!(
                args.windows(2)
                    .any(|args| args == ["--tmpfs", masked.to_str().unwrap()])
            );
        }
        let selected = selected.to_str().unwrap();
        assert!(!args.windows(2).any(|args| args == ["--tmpfs", selected]));
        assert!(
            args.windows(3)
                .any(|args| args == ["--bind", selected, selected])
        );
        Ok(())
    }

    /// Issue #135: a job for one account must not see another configured account's folder.
    /// The test above hand-builds the mask list; this drives the real `adapter::role_command`
    /// path, so a regression that drops a `config_dir` from the job's mask is caught.
    #[test]
    fn job_sandbox_masks_other_accounts_config_folders() -> Result<()> {
        use crate::{adapter::Config, room::Room, route::Settings};

        let mut probe = Command::new(BWRAP);
        probe.args([
            "--unshare-user",
            "--disable-userns",
            "--ro-bind",
            "/",
            "/",
            "--",
            "/bin/true",
        ]);
        if !spawn(probe, Duration::from_secs(5), |_| Ok(()))
            .is_ok_and(|output| output.status.success())
        {
            return Ok(());
        }

        // The sandbox gives itself a private /tmp, so keep the fixture dirs elsewhere.
        let fixture = crate::sandbox_fixture_dir()?;
        let home = fixture.path().join("home");
        fs::create_dir_all(&home)?;
        let room = Room::init(fixture.path().join("room"))?;
        let root = room.path();
        let selected = fixture.path().join("accounts/selected");
        let sibling = fixture.path().join("accounts/sibling");
        fs::create_dir_all(&selected)?;
        fs::create_dir_all(&sibling)?;
        let selected = roomia_platform::fs::canonicalize(&selected)?;
        let sibling = roomia_platform::fs::canonicalize(&sibling)?;
        fs::write(
            root.join("routing.toml"),
            format!(
                "[claude2]\nadapter = 'claude'\nconfig_dir = '{}'\n\
                 [claude3]\nadapter = 'claude'\nconfig_dir = '{}'\n",
                selected.display(),
                sibling.display()
            ),
        )?;
        let settings = Settings::load(root)?;
        let policy = crate::roles::Policy::load(&room)?;
        let role = settings.resolve_adapter_role(
            &room,
            &policy,
            "claude2",
            "claude",
            Some("intern"),
            false,
        )?;
        let config = Config {
            home,
            config_dir: Some(selected.clone()),
            ..Config::default()
        };
        let command = crate::adapter::role_command(
            Command::new("/bin/true"),
            "claude",
            &config,
            &room,
            &role,
            || Ok(Vec::new()),
        )?;
        let args: Vec<_> = command.get_args().collect();
        let sibling = sibling.to_str().unwrap();
        let selected = selected.to_str().unwrap();
        assert!(
            args.windows(2).any(|args| args == ["--tmpfs", sibling]),
            "another account's config folder was not masked: {args:?}"
        );
        assert!(
            args.windows(3)
                .any(|args| args == ["--bind", selected, selected]),
            "the selected account's config folder was not bound: {args:?}"
        );
        assert!(!args.windows(2).any(|args| args == ["--tmpfs", selected]));
        Ok(())
    }

    /// #330: the root is writable for a call that edits the shared checkout, so the user's own CLI
    /// configuration needs mounts of its own, also where it does not exist yet. The CLI
    /// still needs to write its login and sessions, with or without a worker login.
    #[test]
    fn a_shared_checkout_call_cannot_write_the_users_cli_config() -> Result<()> {
        use crate::{
            adapter::{Config, worker_read_only},
            roles::Policy,
            room::Room,
            route::Settings,
            worker_folders::WorkerCall,
        };

        let fixture = crate::sandbox_fixture_dir()?;
        let base = roomia_platform::fs::canonicalize(fixture.path())?;
        let _state = crate::state::test_state::StateHome::set(base.join("state"));
        let room = Room::init(base.join("room"))?;
        let workspace = roomia_platform::fs::canonicalize(room.workspace())?;
        let mut role = Settings::load(room.path())?.resolve_adapter_role(
            &room,
            &Policy::load(&room)?,
            "codex",
            "codex",
            Some("junior"),
            false,
        )?;
        role.trusted = true;
        let set_home = |value: &str| {
            let text = format!("[sandbox]\nhome = '{value}'\n");
            fs::write(room.path().join("room.toml"), text)
        };
        let routing = room.path().join("routing.toml");
        for (value, mode) in [
            ("hide-secrets", SandboxHome::HideSecrets),
            ("real", SandboxHome::Real),
        ] {
            set_home(value)?;
            for (case, (cli, selected)) in [
                ("codex-worker", "login"),
                ("claude", ".claude"),
                ("codex", ".codex"),
                ("codex", ".codex/second"),
                ("agy", ".gemini/antigravity-cli"),
            ]
            .into_iter()
            .enumerate()
            {
                let home = base.join(value).join(case.to_string());
                fs::create_dir_all(&home)?;
                let login = home.join(selected);
                let worker = cli == "codex-worker";
                let adapter = if worker { "codex" } else { cli };
                let mut role = role.clone();
                let config = Config {
                    home: home.clone(),
                    worker: worker.then(|| WorkerCall::login_only(login.clone())),
                    ..Config::default()
                };
                let read_only = worker_read_only(adapter, &room, &config, &role)?;
                role.protection.keep_read_only(read_only);
                let policy = SandboxPolicy {
                    routing: &routing,
                    role: Some(&role),
                    hooks: None,
                    native: true,
                    keyring: false,
                    cli: Some(cli),
                };
                assert!(native_workspace(policy));
                let hide = [PathBuf::from(".agents/skills")];
                let mounts = HomeMounts {
                    home: &home,
                    mode,
                    hide: if worker { &hide } else { &[] },
                };
                reserve_cli_config(policy, &mounts)?;
                assert_eq!(fs::read_to_string(home.join(".claude.json"))?, "{}\n");
                fs::create_dir_all(&login)?;
                let mut writable = vec![login.clone()];
                if cli == "claude" {
                    writable.push(home.join(".claude.json"));
                }
                let mut state = state_mounts(policy, &Command::new(adapter), &writable)?;
                let instructions = home.join("shared.md");
                let other = if cli == "claude" {
                    ".codex/AGENTS.md"
                } else {
                    ".claude/CLAUDE.md"
                };
                fs::write(&instructions, "original")?;
                std::os::unix::fs::symlink(&instructions, home.join(other))?;
                protect_other_inputs(&home, &writable, &mut state)?;
                assert!(state.linked.iter().any(|link| link.target == instructions));
                let mut wrapper =
                    sandbox_command(room.path(), &workspace, policy, mounts, &writable)?;
                last_mounts(&mut wrapper, &state, Vec::new())?;

                // The last matching mount wins. None means the writable root.
                let rules = program_folders::mount_rules(wrapper.get_args());
                let rule = |path: PathBuf| {
                    rules
                        .iter()
                        .rfind(|(_, target)| path.starts_with(target))
                        .map(|(rule, _)| *rule)
                };
                for name in [
                    ".claude/settings.json",
                    ".claude/CLAUDE.md",
                    ".claude/hooks/new",
                    ".claude/.mcp.json",
                    ".claude.json",
                    ".codex/config.toml",
                    ".codex/AGENTS.md",
                    ".codex/hooks.json",
                    ".agents/skills/new",
                ] {
                    let found = rule(home.join(name));
                    assert!(
                        matches!(found, Some("ro" | "hidden")),
                        "{selected}: {name}: {found:?}"
                    );
                }
                for dir in [".claude", ".codex"] {
                    if home.join(dir) != login {
                        let found = rule(home.join(dir).join("new"));
                        assert!(
                            matches!(found, Some("ro" | "hidden")),
                            "{selected}: {dir}: {found:?}"
                        );
                    }
                }
                if adapter == "codex" {
                    for name in [
                        ".env",
                        "AGENTS.md",
                        "AGENTS.override.md",
                        "config.toml",
                        "hooks.json",
                        "hooks/new",
                        "rules/new",
                        "skills/new",
                    ] {
                        assert_eq!(rule(login.join(name)), Some("ro"), "{name}");
                    }
                }
                let session_files = if cli == "claude" {
                    ["projects/new", ".credentials.json"]
                } else {
                    ["sessions/new", "auth.json"]
                };
                for name in session_files {
                    assert_eq!(rule(login.join(name)), Some("rw"), "{selected}: {name}");
                }

                // Never turn the login itself into a read-only link target.
                if cli == "codex" {
                    std::os::unix::fs::symlink(&login, home.join(".claude/hooks"))?;
                    assert!(protect_other_inputs(&home, &writable, &mut state).is_err());
                }
            }
        }

        // Nothing is made in the home of a call that can't write there or doesn't see it.
        let home = base.join("untouched");
        fs::create_dir(&home)?;
        let reserve = |role, mode| {
            reserve_cli_config(
                SandboxPolicy {
                    routing: &room.path().join("routing.toml"),
                    role: Some(role),
                    hooks: None,
                    native: true,
                    keyring: false,
                    cli: Some("codex"),
                },
                &HomeMounts {
                    home: &home,
                    mode,
                    hide: &[],
                },
            )
        };
        reserve(&role, SandboxHome::Private)?;
        let mut reader = role.clone();
        reader.capabilities.restrict_to_read_only();
        reserve(&reader, SandboxHome::Real)?;
        assert_eq!(fs::read_dir(&home)?.count(), 0);
        Ok(())
    }

    #[test]
    fn orders_hide_mounts_around_provider_exceptions_and_after_role_binds() -> Result<()> {
        use crate::{roles::Policy, room::Room, route::Settings};

        let fixture = crate::sandbox_fixture_dir()?;
        let base = roomia_platform::fs::canonicalize(fixture.path())?;
        let _state = crate::state::test_state::StateHome::set(base.join("state"));
        let home = base.join("home");
        let workspace = home.join("project");
        let git = workspace.join(".git");
        let parent_secret = home.join(".config");
        let provider = parent_secret.join("opencode");
        let provider_inner = provider.join("nested");
        let deliverables = workspace.join("deliverables");
        let hidden_dir = deliverables.join("hidden-dir");
        for dir in [&workspace, &git, &provider_inner, &hidden_dir] {
            fs::create_dir_all(dir)?;
        }
        let room = Room::init_with_workspace(workspace.join(".roomia"), Some(&workspace))?;
        let hidden_file = deliverables.join("secret.txt");
        fs::write(&hidden_file, "secret")?;
        fs::write(provider_inner.join("state.json"), "{}")?;

        let settings = Settings::load(room.path())?;
        let policy = Policy::load(&room)?;
        let role = settings.resolve_adapter_role(
            &room,
            &policy,
            "opencode",
            "opencode",
            Some("intern"),
            false,
        )?;
        assert_eq!(role.capabilities.scope(), EditScope::Deliverables);

        let hide = [
            parent_secret.clone(),
            provider_inner.clone(),
            hidden_dir.clone(),
            hidden_file.clone(),
        ];
        let wrapper = sandbox_command(
            room.path(),
            &workspace,
            SandboxPolicy {
                routing: &room.path().join("routing.toml"),
                role: Some(&role),
                hooks: None,
                native: false,
                keyring: false,
                cli: None,
            },
            HomeMounts {
                home: &home,
                mode: SandboxHome::HideSecrets,
                hide: &hide,
            },
            std::slice::from_ref(&provider),
        )?;
        let args: Vec<_> = wrapper.get_args().collect();
        let bind_pos = |kind: &str, src: &Path, dst: &Path| {
            args.windows(3)
                .position(|entry| entry == [OsStr::new(kind), src.as_os_str(), dst.as_os_str()])
        };
        let tmpfs_pos = |path: &Path| {
            args.windows(2)
                .position(|entry| entry == [OsStr::new("--tmpfs"), path.as_os_str()])
        };

        // Ancestor mask comes before the deliberate provider-writable exception beneath it,
        // and paths inside that provider directory are omitted rather than masked over it.
        let mask_parent = tmpfs_pos(&parent_secret).expect("missing parent --tmpfs");
        let bind_provider =
            bind_pos("--bind", &provider, &provider).expect("missing provider --bind");
        assert!(mask_parent < bind_provider, "{args:?}");
        assert_eq!(tmpfs_pos(&provider), None, "{args:?}");
        assert_eq!(tmpfs_pos(&provider_inner), None, "{args:?}");

        // Non-exception writable binds (such as intern deliverables) come before their masks,
        // so later role binds cannot re-expose hidden files or directories inside them.
        let bind_deliverables =
            bind_pos("--bind", &deliverables, &deliverables).expect("missing deliverables --bind");
        let mask_deliverables_dir =
            tmpfs_pos(&hidden_dir).expect("missing deliverables dir --tmpfs");
        let mask_deliverables_file = bind_pos("--ro-bind", Path::new("/dev/null"), &hidden_file)
            .expect("missing deliverables file mask");
        assert!(bind_deliverables < mask_deliverables_dir, "{args:?}");
        assert!(bind_deliverables < mask_deliverables_file, "{args:?}");
        Ok(())
    }

    #[test]
    fn sandbox_prevents_changes_to_role_mounts() -> Result<()> {
        use crate::{adapter::Config, roles, room::Room, route::Settings};
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path().join("room"))?;
        let root = room.path();
        fs::create_dir(root.join(".git"))?;
        fs::create_dir(root.join("deploy"))?;
        fs::write(root.join("deploy/settings"), "protected")?;
        fs::write(root.join("room.toml"), "[protect]\npaths = ['deploy/**']\n")?;
        let mut probe = Command::new(BWRAP);
        probe.args([
            "--unshare-user",
            "--disable-userns",
            "--ro-bind",
            "/",
            "/",
            "--",
            "/bin/true",
        ]);
        if !spawn(probe, Duration::from_secs(5), |_| Ok(()))
            .is_ok_and(|output| output.status.success())
        {
            return Ok(());
        }

        let settings = Settings::load(root)?;
        let policy = roles::Policy::load(&room)?;
        let role = settings.resolve_adapter_role(
            &room,
            &policy,
            "opencode",
            "opencode",
            Some("intern"),
            false,
        )?;
        let config = Config {
            home: temp.path().to_owned(),
            ..Config::default()
        };
        let mut cmd = roomia_platform::shell::posix();
        cmd.args([
            "-c",
            r#"
          set -eu
          test "$(/bin/cat deploy/settings)" = protected
          ! (printf x > deploy/settings)
          ! (printf x > .git/illegal)
          ! (printf x > room.toml)
          ! (printf x > routing.toml)
          ! (printf x > board.md)
          ! (printf x > not-a-deliverable)
          printf 'allowed' > deliverables/result
        "#,
        ]);
        let cmd =
            crate::adapter::role_command(cmd, "opencode", &config, &room, &role, || Ok(vec![]))?;
        spawn(cmd, Duration::from_secs(5), |_| Ok(()))?.ensure_success("intern role mounts")?;
        assert_eq!(
            fs::read_to_string(root.join("deliverables/result"))?,
            "allowed"
        );
        assert!(!root.join(".git/illegal").exists());
        Ok(())
    }

    /// A folder that is not a Git repository gets an empty read-only `.git` from the sandbox:
    /// a writing agent cannot make a repository whose configuration host Git would use.
    #[test]
    fn a_workspace_without_git_keeps_an_empty_read_only_git_folder() -> Result<()> {
        use crate::{adapter::Config, roles, room::Room, route::Settings};
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path().join("room"))?;
        let root = room.path();
        let mut probe = Command::new(BWRAP);
        probe.args(["--unshare-user", "--ro-bind", "/", "/", "--", "/bin/true"]);
        if !spawn(probe, Duration::from_secs(5), |_| Ok(()))
            .is_ok_and(|output| output.status.success())
        {
            return Ok(());
        }
        let settings = Settings::load(root)?;
        let policy = roles::Policy::load(&room)?;
        let role = settings.resolve_adapter_role(
            &room,
            &policy,
            "codex",
            "codex",
            Some("junior"),
            false,
        )?;
        let config = Config {
            home: temp.path().to_owned(),
            ..Config::default()
        };
        let mut cmd = roomia_platform::shell::posix();
        cmd.args([
            "-c",
            r#"
          set -eu
          ! (printf x > .git/config)
          ! mkdir -p .git/info
          ! rmdir .git
          ! mv .git moved
          printf done > work.txt
          # The folder itself made into a repository without .git (bare).
          mkdir objects refs
          printf 'ref: refs/heads/main\n' > HEAD
          printf '[core]\n\tworktree = %s\n\tbare = false\n' "$PWD" > config
        "#,
        ]);
        let cmd = crate::adapter::role_command(cmd, "codex", &config, &room, &role, || Ok(vec![]))?;
        spawn(cmd, Duration::from_secs(5), |_| Ok(()))?
            .ensure_success("junior in a plain folder")?;
        assert_eq!(fs::read_to_string(root.join("work.txt"))?, "done");
        assert_eq!(fs::read_dir(root.join(".git"))?.count(), 0);
        // Host Git does not take the folder for a repository.
        let found = roomia_platform::programs::git()
            .current_dir(root)
            .args(["rev-parse", "--git-dir"])
            .output()?;
        assert!(!found.status.success(), "{found:?}");
        Ok(())
    }
}
