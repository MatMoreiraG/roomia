use super::*;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::spawn;
    use crate::platform::linux::test_support::mount_of;

    #[test]
    fn isolated_native_sandbox_lets_codex_create_its_tmp_git_mount_point() -> Result<()> {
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
        let worktree = Worktree::create(&room, "tmp-git")?;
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
        let wrapper = sandbox_command(
            room.path(),
            &worktree.path,
            SandboxPolicy {
                routing: &room.path().join("routing.toml"),
                role: Some(&role),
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
        )?;
        // The job's checkout is the writable workspace and /tmp is not the shared host one.
        let args: Vec<_> = wrapper.get_args().collect();
        let checkout = worktree.path.as_os_str();
        assert!(
            args.windows(3)
                .any(|args| args == [std::ffi::OsStr::new("--bind"), checkout, checkout])
        );
        assert!(args.windows(2).any(|args| args == ["--tmpfs", "/tmp"]));

        if nested_bwrap_works(&wrapper, tmp_git_inner_bwrap) {
            // Codex's workspace-write mode runs its own bubblewrap with /tmp as a writable root
            // and mounts /dev/null on /tmp/.git. That needs a /tmp it may create files in.
            spawn(
                wrap(sandbox_outer(&wrapper), tmp_git_inner_bwrap()),
                Duration::from_secs(5),
                |_| Ok(()),
            )?
            .ensure_success("nested bubblewrap with /tmp/.git")?;
        }
        Ok(())
    }

    /// A fresh outer bwrap command carrying the room sandbox's mounts and environment, so a
    /// `wrapper` built by [`sandbox_command`] can be spawned more than once.
    fn sandbox_outer(wrapper: &Command) -> Command {
        let mut outer = Command::new(BWRAP);
        outer.args(wrapper.get_args()).envs(
            wrapper
                .get_envs()
                .filter_map(|(key, value)| value.map(|value| (key, value))),
        );
        outer
    }

    /// The tests below run the provider's own bubblewrap inside the room sandbox, which some
    /// hosts (CI runners, restricted kernels) refuse even though a single level works. Probe
    /// with the same nested invocation the test needs, inside the same wrapper; when it cannot
    /// run, the environment cannot support the provider's nested sandbox either.
    fn nested_bwrap_works(wrapper: &Command, inner: impl FnOnce() -> Command) -> bool {
        let works = spawn(
            wrap(sandbox_outer(wrapper), inner()),
            Duration::from_secs(5),
            |_| Ok(()),
        )
        .is_ok_and(|out| out.status.success());
        if !works {
            eprintln!("skipping nested bubblewrap checks: this host refuses nesting");
        }
        works
    }

    /// Codex's workspace-write mode runs its own bubblewrap with /tmp as a writable root and
    /// mounts /dev/null on /tmp/.git, which bwrap must first create there.
    fn tmp_git_inner_bwrap() -> Command {
        let mut inner = Command::new(BWRAP);
        inner.args([
            "--unshare-user",
            "--ro-bind",
            "/",
            "/",
            "--dev",
            "/dev",
            "--bind",
            "/tmp",
            "/tmp",
            "--ro-bind",
            "/dev/null",
            "/tmp/.git",
            "--",
            "/bin/true",
        ]);
        inner
    }

    /// What Codex's workspace-write sandbox does with each writable root: bind it writable and
    /// mount over a protected name inside it, which bwrap must first create.
    fn codex_inner_bwrap(root: &Path) -> Command {
        let mut inner = Command::new(BWRAP);
        inner
            .args(["--unshare-user", "--ro-bind", "/", "/", "--dev", "/dev"])
            .arg("--bind")
            .arg(root)
            .arg(root)
            .args(["--ro-bind", "/dev/null"])
            .arg(root.join(".aws"))
            .args(["--", "/bin/true"]);
        inner
    }

    #[test]
    fn isolated_codex_gets_no_room_writable_root_the_sandbox_mounts_read_only() -> Result<()> {
        use crate::{
            adapter::{Config, SessionRun},
            adapters::Codex,
            roles,
            room::Room,
            route::Settings,
            workspace::Worktree,
        };

        let fixture = crate::sandbox_fixture_dir()?;
        let project = fixture.path().join("project");
        fs::create_dir(&project)?;
        fs::write(project.join(".gitignore"), "/.roomia/\n")?;
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["add", ".gitignore"],
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-q",
                "-m",
                "base",
            ],
        ] {
            let output = crate::test_git(&project).args(args).output()?;
            assert!(output.status.success(), "{:?}", output.stderr);
        }
        // A room inside the project with the project as its workspace, as `roomia init` makes.
        let room = Room::init_with_workspace(project.join(".roomia"), Some(&project))?;
        let room_dir = roomia_platform::fs::canonicalize(room.path())?;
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
        let codex = Codex(Config::default());
        let add_dirs = |cmd: &Command| -> Vec<PathBuf> {
            let args: Vec<_> = cmd.get_args().collect();
            args.windows(2)
                .filter(|pair| pair[0] == "--add-dir")
                .map(|pair| PathBuf::from(pair[1]))
                .collect()
        };
        let home = || HomeMounts {
            home: fixture.path(),
            mode: SandboxHome::Real,
            hide: &[],
        };

        // In the room checkout the role writes the room, so Codex may use it as a writable root.
        assert!(role.room_writable());
        let shared = codex.headless_cmd(&room, &SessionRun::default(), "echo ok", Some(&role));
        assert_eq!(
            add_dirs(&shared)
                .iter()
                .map(roomia_platform::fs::canonicalize)
                .collect::<std::io::Result<Vec<_>>>()?,
            std::slice::from_ref(&room_dir)
        );

        // In an isolated checkout the room is read-only, so Codex must not get it (#79).
        let worktree = Worktree::create(&room, "codex-room")?;
        role.protection.use_worktree(&worktree);
        assert!(!role.room_writable());
        let isolated = room.in_worktree(&worktree.path);
        let cmd = codex.headless_cmd(&isolated, &SessionRun::default(), "echo ok", Some(&role));
        assert!(add_dirs(&cmd).is_empty(), "{:?}", cmd.get_args());
        let wrapper = sandbox_command(
            &room_dir,
            &worktree.path,
            SandboxPolicy {
                routing: &room_dir.join("routing.toml"),
                role: Some(&role),
                hooks: None,
                native: true,
                keyring: false,
                cli: None,
            },
            home(),
            &[],
        )?;
        assert_eq!(mount_of(&wrapper, &room_dir), Some("--ro-bind".as_ref()));
        assert_eq!(mount_of(&wrapper, &worktree.path), Some("--bind".as_ref()));

        if nested_bwrap_works(&wrapper, || codex_inner_bwrap(&worktree.path)) {
            let outer = || sandbox_outer(&wrapper);
            // The failure the issue reports: a writable root on the read-only room.
            let error = spawn(
                wrap(outer(), codex_inner_bwrap(&room_dir)),
                Duration::from_secs(5),
                |_| Ok(()),
            )?
            .ensure_success("room as a Codex writable root")
            .expect_err("the room is read-only in an isolated checkout");
            assert!(
                format!("{error:#}").contains("Read-only file system"),
                "{error:#}"
            );
            // The checkout Codex does get stays usable.
            spawn(
                wrap(outer(), codex_inner_bwrap(&worktree.path)),
                Duration::from_secs(5),
                |_| Ok(()),
            )?
            .ensure_success("checkout as a Codex writable root")?;
        }
        Ok(())
    }
}
