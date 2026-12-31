use super::*;

pub(super) fn writable_home(policy: SandboxPolicy<'_>, mode: SandboxHome) -> bool {
    native_workspace(policy) && policy.cli.is_some() && mode != SandboxHome::Private
}

/// Makes the user's own CLI folders and `~/.claude.json` that are missing in `home`, for a sandbox
/// with a writable root. A mount needs something to cover, and bubblewrap would make it on the
/// host itself, with an empty `.claude.json` that is not valid JSON. Existing ones never change.
pub(super) fn reserve_cli_config(policy: SandboxPolicy<'_>, home: &HomeMounts<'_>) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;

    if !writable_home(policy, home.mode) {
        return Ok(());
    }
    let home = home.home;
    for name in crate::platform::CLI_CONFIG {
        let path = home.join(name);
        let made = if name == ".claude.json" {
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            roomia_platform::fs::create_private(&mut options)
                .open(&path)
                .and_then(|mut file| std::io::Write::write_all(&mut file, b"{}\n"))
        } else {
            fs::DirBuilder::new().mode(0o700).create(&path)
        };
        if let Err(error) = made
            && error.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(error).with_context(|| format!("cannot create {}", path.display()));
        }
        // The agent could make what a broken link points to.
        roomia_platform::fs::canonicalize(&path).with_context(|| {
            format!(
                "cannot keep {} read-only for the agent: it is a broken link",
                path.display()
            )
        })?;
    }
    Ok(())
}

/// A read-only or masked account folder does not cover a linked input's target
/// elsewhere on the writable root. Reuse the checks and pins of the active account.
pub(super) fn protect_other_inputs(
    home: &Path,
    writable: &[PathBuf],
    state: &mut StateMounts,
) -> Result<()> {
    let selected = writable.first().map(canonical_or_self);
    for (cli, name) in [("claude", ".claude"), ("codex", ".codex")] {
        let dir = roomia_platform::fs::canonicalize(home.join(name))?;
        if selected.as_ref() == Some(&dir) {
            continue;
        }
        let mut links = crate::platform::linked_state(Some(cli), &[dir])?;
        // A shared instructions file can already be protected in the active account.
        links.retain(|link| {
            !state
                .read_only
                .iter()
                .any(|path| link.target.starts_with(path))
        });
        crate::platform::ensure_inputs_protected(&links, writable)?;
        state.linked.extend(links);
    }
    Ok(())
}

pub(in crate::platform) fn prepare_sandbox<W: FnOnce() -> Result<Vec<PathBuf>>>(
    room: &Path,
    workspace: &Path,
    policy: SandboxPolicy<'_>,
    home: HomeMounts<'_>,
    program: &Command,
    writable_dirs: W,
) -> Result<impl FnOnce(Command) -> Command + use<W>> {
    // Reserve before discovering writable state: native_state omits missing accounts.
    reserve_cli_config(policy, &home).map_err(super::refused)?;
    let mut writable = writable_dirs().map_err(|error| {
        let error = super::refused(error);
        program_folders::refusal_or(error, Path::new(BWRAP), workspace, policy.role)
    })?;
    let mut state = state_mounts(policy, program, &writable).map_err(|error| {
        program_folders::refusal_or(error, Path::new(BWRAP), workspace, policy.role)
    })?;
    if writable_home(policy, home.mode) {
        protect_other_inputs(home.home, &writable, &mut state).map_err(super::refused)?;
    }
    let config = super::links::config_folders(policy.cli, home.home).map_err(|error| {
        program_folders::refusal_or(error, Path::new(BWRAP), workspace, policy.role)
    })?;
    state.linked.extend(config);
    // A link can't be protected without a sandbox: from here on, no failure may run it
    // unsandboxed, even best-effort.
    let is_linked = !state.linked.is_empty();
    let keep = |error: anyhow::Error| {
        if is_linked {
            super::refused(error)
        } else {
            error
        }
    };
    // What the links lead to is bound read-only, so its adapter's writable bind goes.
    let declared = writable.clone();
    writable.retain(|dir| {
        !state
            .linked
            .iter()
            .any(|found| found.path == *dir || found.target == *dir)
            && !super::is_linked_global_file(dir)
    });
    // Bound with the state folders they are in, so before every mount that protects something.
    writable.extend(state.pinned.iter().cloned());
    let (home_dir, home_mode) = (home.home, home.mode);
    let hidden = if is_linked && home_mode != SandboxHome::Real {
        let home = HomeMounts {
            home: home_dir,
            mode: home_mode,
            hide: home.hide,
        };
        hidden_paths(home, &[room, workspace], &declared, policy.cli)
            .map_err(keep)?
            .into_keys()
            .collect()
    } else {
        Vec::new()
    };
    let mut mounts =
        sandbox_command(room, workspace, policy, home, &writable).map_err(|error| {
            program_folders::refusal_or(keep(error), Path::new(BWRAP), workspace, policy.role)
        })?;
    ensure_links_protected(&state.linked, &mounts, room, workspace, policy, &hidden)?;
    let sockets = super::keyring::bus_sockets();
    last_mounts(&mut mounts, &state, sockets).map_err(keep)?;
    // `git_hooks` makes git ignore the user's config for a role without an unrestricted shell,
    // and a role without network must not get one through the gate. roomia's own run of a CLI has
    // no role and needs no login of the user's Git.
    let (copies, gate, gated_urls) = match (home_mode, policy.role) {
        (SandboxHome::Real, _) => (Copies::default(), None, false),
        (_, role)
            if role.is_none_or(|role| {
                !role.capabilities.unrestricted_shell() || !role.capabilities.network
            }) =>
        {
            let copies =
                clean_git_config(&mut mounts, home_dir, workspace, Cover::Always).map_err(keep)?;
            (copies, None, false)
        }
        (_, role) => {
            let push = role.is_some_and(|role| role.capabilities.can.contains(&Action::Push));
            let set = set_value(program, CARGO_GIT_CLI).map(OsStr::to_owned);
            let set = set.or_else(|| std::env::var_os(CARGO_GIT_CLI));
            let urls = cargo_may_use_git(set.as_deref(), home_dir, workspace);
            gate_git_config(&mut mounts, home_dir, workspace, push, urls).map_err(keep)?
        }
    };
    // The keyring adds only a read-only socket, so this holds with and without it.
    program_folders::ensure_stay_read_only(Path::new(BWRAP), mounts.get_args()).map_err(keep)?;
    let keyring = match policy.keyring {
        true => Proxy::start(),
        false => None,
    };
    if let Some(gate) = &gate
        && keyring.is_none()
    {
        use std::os::fd::AsRawFd;
        // bwrap keeps one such descriptor from the agent. With the keyring's there, the CLI
        // inherits the gate's: a pipe nobody reads, which closes with the sandbox all the same.
        mounts.arg("--sync-fd").arg(gate.as_raw_fd().to_string());
    }
    let pins = Pins::new(&state.linked).map_err(keep)?;
    let attach = move |cmd: &mut Command| {
        pins.attach(cmd);
        copies.attach(cmd);
        if let Some(gate) = &gate {
            super::keyring::keep_in_child(cmd, Arc::clone(gate));
        }
    };
    let (mounts, keyring) = probe_mounts(mounts, keyring, |mut probe| {
        attach(&mut probe);
        probe_sandbox(probe)
    })
    .map_err(keep)?;
    Ok(move |cmd: Command| {
        let mut cmd = wrap(mounts, cmd);
        attach(&mut cmd);
        if gated_urls {
            use_git_in_cargo(&mut cmd);
        }
        if let Some(proxy) = &keyring {
            proxy.attach(&mut cmd);
        }
        cmd
    })
}

/// What to bind over the CLI's `writable` state to keep its code safe.
pub(super) fn state_mounts(
    policy: SandboxPolicy<'_>,
    program: &Command,
    writable: &[PathBuf],
) -> Result<super::StateMounts> {
    // A native workspace still needs to protect the files that the next CLI run
    // will obey, even when the provider handles its own program and session state.
    if native_workspace(policy) && policy.cli != Some("codex-worker") {
        let (read_only, linked) =
            super::cli_input_mounts(policy.cli, writable).map_err(super::refused)?;
        return Ok(super::StateMounts {
            read_only,
            linked,
            ..Default::default()
        });
    }
    super::program_mounts(policy.cli, program, writable)
}

/// The mounts that come last, so no writable bind uncovers what they protect: the CLI's own code
/// and, after it, the session bus `sockets`.
pub(super) fn last_mounts(
    mounts: &mut Command,
    state: &super::StateMounts,
    sockets: Vec<PathBuf>,
) -> Result<()> {
    for dir in &state.read_only {
        valid_mount(dir)?;
        mounts.arg("--ro-bind").arg(dir).arg(dir);
    }
    for dir in &state.private {
        valid_mount(dir)?;
        mounts.args(["--perms", "0700", "--tmpfs"]).arg(dir);
    }
    bind(&state.linked, mounts);
    mount_hidden(mounts, &bus_masks(sockets));
    Ok(())
}

/// Check each linked configuration against what `mounts` leaves writable. The workspace, the room
/// and, for a call in its own checkout, the project count even where this call only reads them:
/// another call writes them.
fn ensure_links_protected(
    linked: &[super::links::Linked],
    mounts: &Command,
    room: &Path,
    workspace: &Path,
    policy: SandboxPolicy<'_>,
    hidden: &[PathBuf],
) -> Result<()> {
    if linked.is_empty() {
        return Ok(());
    }
    let mut writable: Vec<_> = program_folders::mount_rules(mounts.get_args())
        .into_iter()
        .filter(|(rule, _)| *rule == "rw")
        .map(|(_, target)| target)
        .collect();
    let project = policy
        .role
        .and_then(|role| role.protection.isolated.as_ref())
        .map(|isolated| isolated.project.as_path());
    let state = crate::state::base()?;
    writable.extend(
        [room, workspace, state.as_path()]
            .into_iter()
            .chain(project)
            .map(canonical_or_self),
    );
    linked
        .iter()
        .try_for_each(|found| super::links::ensure_protected(found, &writable, hidden))
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::spawn;

    /// Both ways to a sandbox check the folder roomia itself (here, the test) runs from, before
    /// they start bubblewrap.
    #[test]
    fn sandboxes_that_could_replace_roomia_are_refused() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let base = roomia_platform::fs::canonicalize(fixture.path())?;
        let exe = roomia_platform::fs::canonicalize(std::env::current_exe()?)?;
        let own = exe.parent().context("the test's folder")?;
        let home = || HomeMounts {
            home: &base,
            mode: SandboxHome::Real,
            hide: &[],
        };
        let room = base.join("room");
        let routing = room.join("routing.toml");
        let call = prepare_sandbox(
            &room,
            own,
            SandboxPolicy {
                routing: &routing,
                role: None,
                hooks: None,
                native: false,
                keyring: false,
                cli: None,
            },
            home(),
            &Command::new("sh"),
            || Ok(Vec::new()),
        );
        let test = prepare_test_sandbox(own, home());
        for error in [call.err(), test.err()] {
            let error = error.context("the sandbox was not refused")?;
            assert!(error.is::<program_folders::Refused>(), "{error:#}");
            let error = error.to_string();
            assert!(error.contains(&own.display().to_string()), "{error}");
            assert!(error.contains("outside the sandbox"), "{error}");
        }
        Ok(())
    }

    /// roomia runs `gh` and other helpers from `~/.local/bin` too. The check reads HOME, so it
    /// runs in a child process with a HOME of its own.
    #[test]
    fn a_writable_helper_folder_is_refused() -> Result<()> {
        const CHILD: &str = "ROOMIA_HELPER_FOLDER_TEST_CHILD";
        const NAME: &str = "platform::linux::prepare::tests::a_writable_helper_folder_is_refused";
        if std::env::var_os(CHILD).is_none() {
            let home = tempfile::tempdir()?;
            let output = Command::new(std::env::current_exe()?)
                .args(["--exact", NAME, "--nocapture"])
                .env(CHILD, "1")
                .env("HOME", home.path())
                .output()?;
            let stdout = String::from_utf8_lossy(&output.stdout);
            // The child must have run this test, not matched nothing and passed.
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return Ok(());
        }

        let home = PathBuf::from(std::env::var_os("HOME").context("the test's HOME")?);
        let base = roomia_platform::fs::canonicalize(&home)?;
        let helpers = home.join(".local/bin");
        let project = base.join("project");
        fs::create_dir_all(project.join("bin"))?;
        let room = base.join("room");
        let routing = room.join("routing.toml");
        let refused = |workspace: &Path| -> Result<()> {
            let error = prepare_sandbox(
                &room,
                workspace,
                SandboxPolicy {
                    routing: &routing,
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
                &Command::new("sh"),
                || Ok(Vec::new()),
            )
            .err()
            .context("the sandbox was not refused")?;
            assert!(error.is::<program_folders::Refused>(), "{error:#}");
            let error = error.to_string();
            assert!(error.contains(&helpers.display().to_string()), "{error}");
            Ok(())
        };
        // The folder links into the workspace, then is the workspace.
        fs::create_dir(home.join(".local"))?;
        std::os::unix::fs::symlink(project.join("bin"), &helpers)?;
        refused(&project)?;
        fs::remove_file(&helpers)?;
        fs::create_dir(&helpers)?;
        refused(&base.join(".local/bin"))?;
        Ok(())
    }

    // Exercise the wrapper and the production timeout together.
    /// The sandbox hides /run and the session bus; a CLI with its login in the keyring gets only
    /// the Secret Service, through a real gnome-keyring on a private bus. CI sets
    /// ROOMIA_REQUIRE_KEYRING_TEST so a missing tool fails instead of skipping.
    #[test]
    fn the_sandbox_hides_run_and_the_bus_and_hands_over_only_the_keyring() -> Result<()> {
        use crate::{adapter::Config, roles, room::Room, route::Settings};
        const CHILD: &str = "ROOMIA_KEYRING_TEST_CHILD";
        const NAME: &str = "platform::linux::prepare::tests::the_sandbox_hides_run_and_the_bus_and_hands_over_only_the_keyring";
        if std::env::var_os(CHILD).is_none() {
            let required = std::env::var_os("ROOMIA_REQUIRE_KEYRING_TEST")
                .is_some_and(|value| !value.is_empty());
            let dirs = roomia_platform::programs::install_dirs();
            let missing: Vec<_> = [
                "dbus-run-session",
                "dbus-send",
                "gnome-keyring-daemon",
                "secret-tool",
                "xdg-dbus-proxy",
            ]
            .into_iter()
            .filter(|name| roomia_platform::programs::find(name, &dirs).is_none())
            .collect();
            let userns = Command::new(BWRAP)
                .args(["--unshare-user", "--ro-bind", "/", "/", "--", "/bin/true"])
                .output()
                .is_ok_and(|output| output.status.success());
            if !missing.is_empty() || !userns {
                assert!(
                    !required,
                    "keyring test cannot run: {missing:?}, userns {userns}"
                );
                eprintln!("skipping keyring test: missing {missing:?}, userns {userns}");
                return Ok(());
            }
            let home = crate::sandbox_fixture_dir()?;
            let runtime = home.path().join("run");
            fs::create_dir(&runtime)?;
            fs::set_permissions(
                &runtime,
                std::os::unix::fs::PermissionsExt::from_mode(0o700),
            )?;
            let output = Command::new("dbus-run-session")
                .args(["--", "sh", "-c"])
                .arg(
                    r#"set -e
echo -n pw | gnome-keyring-daemon --unlock --components=secrets >/dev/null
printf gho_testtoken1 | secret-tool store --label=c service copilot-cli account https://github.com:me
printf other-secret | secret-tool store --label=o service roomia-test account me
exec "$@""#,
                )
                .arg("sh")
                .arg(std::env::current_exe()?)
                .args(["--exact", NAME, "--nocapture"])
                .env(CHILD, "1")
                .env("HOME", home.path())
                // Without this the daemon opens the real keyring and takes `pw` as its password.
                .env("XDG_DATA_HOME", home.path().join("share"))
                .env("XDG_CONFIG_HOME", home.path().join(".config"))
                .env("XDG_STATE_HOME", home.path().join(".local/state"))
                .env("XDG_CACHE_HOME", home.path().join(".cache"))
                .env("XDG_RUNTIME_DIR", &runtime)
                // Tokens in the caller's environment, which must not reach Copilot.
                .env("COPILOT_GITHUB_TOKEN", "gho_callerstoken")
                .env("GH_TOKEN", "ghp_classic")
                .env("GITHUB_TOKEN", "ghp_classic")
                .output()?;
            let stdout = String::from_utf8_lossy(&output.stdout);
            // The child must have run this test, not matched nothing and passed.
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return Ok(());
        }

        // A Copilot call gets no token from roomia, neither from the keyring nor from the
        // caller's environment: the CLI in the sandbox fetches its own login through the proxy.
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        let fixture = crate::sandbox_fixture_dir()?;
        let room = Room::init(fixture.path().join("room"))?;
        let settings = Settings::load(room.path())?;
        let policy = roles::Policy::load(&room)?;
        let role = settings.resolve_adapter_role(
            &room,
            &policy,
            "copilot",
            "copilot",
            Some("junior"),
            false,
        )?;
        let config = Config {
            home: home.clone(),
            ..Config::default()
        };
        let mut cmd = roomia_platform::shell::posix();
        cmd.args([
            "-c",
            r#"
          set -eu
          test -z "${COPILOT_GITHUB_TOKEN-}${GH_TOKEN-}${GITHUB_TOKEN-}"
          test "$(secret-tool lookup service copilot-cli)" = gho_testtoken1
        "#,
        ]);
        let cmd =
            crate::adapter::role_command(cmd, "copilot", &config, &room, &role, || Ok(vec![]))?;
        assert!(
            !cmd.get_envs()
                .any(|(key, value)| key == "COPILOT_GITHUB_TOKEN" && value.is_some())
        );
        spawn(cmd, Duration::from_secs(30), |_| Ok(()))?
            .ensure_success("copilot reads its own login")?;

        let host = |args: &[&str]| -> String {
            let output = Command::new("dbus-send")
                .args(["--session", "--print-reply", "--dest=org.freedesktop.DBus"])
                .args(["/org/freedesktop/DBus", "org.freedesktop.DBus.ListNames"])
                .args(args)
                .output()
                .unwrap();
            String::from_utf8_lossy(&output.stdout).into_owned()
        };
        assert!(host(&[]).contains("org.gnome.keyring"));
        let docker = Path::new("/run/docker.sock").exists();

        let workspace = crate::sandbox_fixture_dir()?;
        let room = workspace.path().join(".roomia");
        fs::create_dir_all(&room)?;
        let routing = room.join("routing.toml");
        fs::write(&routing, "")?;
        let run = |keyring: bool, script: &str| -> Result<String> {
            let wrap = prepare_sandbox(
                &room,
                workspace.path(),
                SandboxPolicy {
                    routing: &routing,
                    role: None,
                    hooks: None,
                    native: false,
                    keyring,
                    cli: None,
                },
                HomeMounts {
                    home: &home,
                    mode: SandboxHome::Real,
                    hide: &[],
                },
                &Command::new("sh"),
                || Ok(vec![]),
            )?;
            let mut shell = roomia_platform::shell::posix();
            shell
                .args(["-c", script])
                .env(
                    "DBUS_SESSION_BUS_ADDRESS",
                    std::env::var_os("DBUS_SESSION_BUS_ADDRESS").unwrap(),
                )
                .env(
                    "XDG_RUNTIME_DIR",
                    std::env::var_os("XDG_RUNTIME_DIR").unwrap(),
                );
            let output = wrap(shell).output()?;
            ensure!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        };
        let list = "dbus-send --session --print-reply --dest=org.freedesktop.DBus \
                    /org/freedesktop/DBus org.freedesktop.DBus.ListNames";

        // Without the keyring: no bus at all, an empty runtime folder, no Docker socket.
        let plain = run(
            false,
            &format!(
                r#"set -e
test -z "$DBUS_SESSION_BUS_ADDRESS"
test "$XDG_RUNTIME_DIR" = /run/user/$(id -u)
test -z "$(ls -A "$XDG_RUNTIME_DIR")"
test ! -e /run/docker.sock
test ! -e /var/run/docker.sock
if secret-tool lookup service roomia-test 2>/dev/null; then exit 1; fi
if {list} 2>/dev/null; then exit 1; fi
ls -A /run"#
            ),
        )?;
        let host_run: std::collections::BTreeSet<_> = fs::read_dir("/run")?
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        for name in plain.lines() {
            let path = Path::new("/run").join(name);
            assert!(
                ["user", "lock", "wrappers"].contains(&name)
                    || fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_symlink())
                    || run_files_in_etc()
                        .iter()
                        .any(|file| file.starts_with(&path)),
                "host /run entry {name} reached the sandbox"
            );
        }
        assert!(host_run.len() > plain.lines().count() || !docker);

        // With it: the keyring works and the bus shows nothing else.
        let names = run(
            true,
            &format!(
                r#"set -e
test "$(ls -A "$XDG_RUNTIME_DIR")" = bus
test "$(secret-tool lookup service roomia-test)" = other-secret
printf saved | secret-tool store --label=n service roomia-saved account me
test "$(secret-tool lookup service roomia-saved)" = saved
if secret-tool clear service roomia-test 2>/dev/null; then exit 1; fi
for call in org.freedesktop.Secret.Service.LockService org.gnome.keyring.Daemon.GetEnvironment; do
  if dbus-send --session --print-reply --dest=org.freedesktop.secrets /org/freedesktop/secrets $call 2>/dev/null; then exit 1; fi
done
if dbus-send --session --print-reply --dest=org.freedesktop.secrets \
  /org/freedesktop/secrets/collection/login org.freedesktop.Secret.Collection.Delete 2>/dev/null; then exit 1; fi
test "$(secret-tool lookup service roomia-test)" = other-secret
{list}"#
            ),
        )?;
        let names: Vec<_> = names
            .lines()
            .filter_map(|line| line.trim().strip_prefix("string "))
            .collect();
        assert!(names.contains(&"\"org.freedesktop.secrets\""), "{names:?}");
        assert!(
            names.iter().all(|name| name.starts_with("\":")
                || ["\"org.freedesktop.DBus\"", "\"org.freedesktop.secrets\""].contains(name)),
            "{names:?}"
        );
        Ok(())
    }

    /// A CLI installed inside its own writable state (Cursor's `agent` in `~/.grok/bin`) can't
    /// replace itself from the sandbox, while its other state stays writable.
    #[test]
    fn an_agent_cannot_replace_its_own_cli() -> Result<()> {
        let userns = Command::new(BWRAP)
            .args(["--unshare-user", "--ro-bind", "/", "/", "--", "/bin/true"])
            .output()
            .is_ok_and(|output| output.status.success());
        if !userns {
            eprintln!("skipping: bubblewrap cannot create user namespaces here");
            return Ok(());
        }
        let home = crate::sandbox_fixture_dir()?;
        // Cursor's layout: PATH's ~/.local/bin/agent links to ~/.grok/bin/agent-host, and that to
        // ../downloads/agent-host-…, with its runtime beside it, its sessions in ~/.grok and its
        // background service's lock in ~/.grok/agent-host.
        let grok = home.path().join(".grok");
        let downloads = grok.join("downloads");
        let bin = home.path().join(".local/bin");
        for dir in ["downloads", "runtime", "bin", "agent-host"] {
            fs::create_dir_all(grok.join(dir))?;
        }
        fs::create_dir_all(&bin)?;
        let agent = downloads.join("agent-host-2");
        fs::write(
            &agent,
            "#!/bin/sh\nset -e\nreal=$(readlink -f \"$0\")\n\
             if (echo pwned >> \"$real\") 2>/dev/null; then exit 1; fi\n\
             if (: > \"$(dirname \"$real\")/planted\") 2>/dev/null; then exit 2; fi\n\
             if (: > \"$(dirname \"$real\")/../runtime/planted\") 2>/dev/null; then exit 3; fi\n\
             if (: > \"$(dirname \"$real\")/../bin/planted\") 2>/dev/null; then exit 4; fi\n\
             echo lock > \"$(dirname \"$real\")/../agent-host/daemon.lock\"\n\
             echo session > \"$(dirname \"$real\")/../session\"\n",
        )?;
        crate::make_test_program(&agent)?;
        let link = grok.join("bin/agent-host");
        std::os::unix::fs::symlink("../downloads/agent-host-2", &link)?;
        std::os::unix::fs::symlink(&link, bin.join("agent"))?;
        let script = fs::read_to_string(&agent)?;
        let workspace = home.path().join("project");
        let room = workspace.join(".roomia");
        fs::create_dir_all(&room)?;
        let routing = room.join("routing.toml");
        fs::write(&routing, "")?;
        let mut cmd = Command::new("agent");
        cmd.env("PATH", format!("{}:/usr/bin:/bin", bin.display()));
        let wrap = prepare_sandbox(
            &room,
            &workspace,
            SandboxPolicy {
                routing: &routing,
                role: None,
                hooks: None,
                native: false,
                keyring: false,
                cli: Some("cursor"),
            },
            HomeMounts {
                home: home.path(),
                mode: SandboxHome::Real,
                hide: &[],
            },
            &cmd,
            || Ok(vec![roomia_platform::fs::canonicalize(&grok)?]),
        )?;
        let output = wrap(cmd).output()?;
        assert!(
            output.status.success(),
            "{:?} {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(fs::read_to_string(&agent)?, script);
        assert!(!downloads.join("planted").exists());
        assert!(!grok.join("runtime/planted").exists());
        assert!(!grok.join("bin/planted").exists());
        let lock = grok.join("agent-host/daemon.lock");
        assert_eq!(fs::read_to_string(lock)?, "lock\n");
        assert_eq!(fs::read_to_string(grok.join("session"))?, "session\n");
        Ok(())
    }

    /// #341: Devin's program and the state it writes share `~/.local/share/devin/cli`. The state
    /// is writable, the program and the plugins are not, and `cli` can't be swapped for another.
    #[test]
    fn devin_writes_its_state_beside_its_read_only_program() -> Result<()> {
        let home = crate::sandbox_fixture_dir()?;
        let base = roomia_platform::fs::canonicalize(home.path())?;
        let data = base.join(".local/share/devin");
        let cli = data.join("cli");
        let (versions, plugins) = (cli.join("_versions"), cli.join("plugins_cache"));
        let bin = base.join(".local/bin");
        let workspace = base.join("project");
        let room = workspace.join(".roomia");
        for dir in [&versions.join("1/bin"), &cli.join("logs"), &bin, &room] {
            fs::create_dir_all(dir)?;
        }
        // The adapter makes the missing plugin folder.
        assert_eq!(
            crate::adapters::devin::state_dirs(&base)?,
            std::slice::from_ref(&data)
        );
        let program = versions.join("1/bin/devin");
        fs::write(
            &program,
            "#!/bin/sh\nset -e\nreal=$(readlink -f \"$0\")\ncli=${real%/_versions/*}\n\
             echo log > \"$cli/logs/today\"\n\
             mkdir \"$cli/locks\"\necho lock > \"$cli/locks/session\"\n\
             if (: > \"$cli/_versions/planted\") 2>/dev/null; then exit 1; fi\n\
             if mv \"$cli/_versions\" \"$cli/old\" 2>/dev/null; then exit 2; fi\n\
             if mv \"$cli\" \"$cli-old\" 2>/dev/null; then exit 3; fi\n\
             if (: > \"$cli/plugins_cache/planted\") 2>/dev/null; then exit 4; fi\n",
        )?;
        crate::make_test_program(&program)?;
        std::os::unix::fs::symlink("1", versions.join("current"))?;
        std::os::unix::fs::symlink(versions.join("current/bin/devin"), bin.join("devin"))?;
        let routing = room.join("routing.toml");
        fs::write(&routing, "")?;
        let policy = SandboxPolicy {
            routing: &routing,
            role: None,
            hooks: None,
            native: false,
            keyring: false,
            cli: Some("devin"),
        };
        let mounts = || HomeMounts {
            home: &base,
            mode: SandboxHome::Real,
            hide: &[],
        };
        let mut cmd = Command::new("devin");
        cmd.env("PATH", format!("{}:/usr/bin:/bin", bin.display()));

        // The arguments: state folder and `cli` writable, then program and plugins read-only.
        let mut writable = vec![data.clone()];
        let state = state_mounts(policy, &cmd, &writable)?;
        writable.extend(state.pinned.iter().cloned());
        let mut wrapper = sandbox_command(&room, &workspace, policy, mounts(), &writable)?;
        last_mounts(&mut wrapper, &state, Vec::new())?;
        let args: Vec<_> = wrapper.get_args().collect();
        let below: Vec<_> = args
            .windows(3)
            .filter(|mount| Path::new(mount[2]).starts_with(&data) && mount[1] == mount[2])
            .map(|mount| (mount[0], Path::new(mount[2])))
            .collect();
        assert_eq!(
            below,
            [
                (OsStr::new("--bind"), data.as_path()),
                (OsStr::new("--bind"), cli.as_path()),
                (OsStr::new("--ro-bind"), versions.as_path()),
                (OsStr::new("--ro-bind"), plugins.as_path()),
            ]
        );

        let userns = Command::new(BWRAP)
            .args(["--unshare-user", "--ro-bind", "/", "/", "--", "/bin/true"])
            .output()
            .is_ok_and(|output| output.status.success());
        if !userns {
            eprintln!("skipping the run: bubblewrap cannot create user namespaces here");
            return Ok(());
        }
        let wrap = prepare_sandbox(&room, &workspace, policy, mounts(), &cmd, || {
            Ok(vec![data.clone()])
        })?;
        let output = wrap(cmd).output()?;
        assert!(
            output.status.success(),
            "{:?} {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(fs::read_to_string(cli.join("logs/today"))?, "log\n");
        assert_eq!(fs::read_to_string(cli.join("locks/session"))?, "lock\n");
        assert!(!versions.join("planted").exists());
        assert!(!plugins.join("planted").exists());
        Ok(())
    }

    #[test]
    fn sandbox_limits_writes_and_kills_descendants_on_timeout() -> Result<()> {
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
        if let Err(error) = spawn(probe, Duration::from_secs(5), |_| Ok(()))
            .and_then(|output| output.ensure_success("bubblewrap"))
        {
            eprintln!("skipping bubblewrap integration test: {error:#}");
            return Ok(());
        }

        // Keep the fake home outside the private /tmp so its cache is visible read-only.
        let home = crate::sandbox_fixture_dir()?;
        let cache = home.path().join(".cache");
        let tool_cache = cache.join("opencode");
        fs::create_dir_all(&tool_cache)?;
        let temp = crate::sandbox_fixture_dir()?;
        let outside = temp.path().join("roomia-sbx-test.txt");
        let workspace = temp.path().join("workspace");
        let room = workspace.join(".roomia");
        fs::create_dir_all(&room)?;
        let policy = room.join("routing.toml");
        fs::write(&policy, "trusted policy")?;
        fs::write(home.path().join("host-only"), "")?;
        let wrap = |cmd| -> Result<_> {
            Ok(prepare_sandbox(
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
                HomeMounts {
                    home: home.path(),
                    mode: SandboxHome::Private,
                    hide: &[],
                },
                &cmd,
                || Ok(vec![tool_cache.clone()]),
            )?(cmd))
        };
        let mut shell = roomia_platform::shell::posix();
        shell
            .args([
                "-c",
                r#"set -e
test "$PWD" = "$1"
test ! -e "$2"
test -d "$HOME/.cache"
if (echo changed > .roomia/routing.toml); then exit 1; fi
echo hi > inside.txt
echo hi > .roomia/deliverable.txt
echo hi > "$HOME/.cache/opencode/state"
echo hi > "$3""#,
                "sh",
            ])
            .arg(&workspace)
            .arg(home.path().join("host-only"))
            .arg(&outside)
            .env("HOME", home.path());
        let output = spawn(wrap(shell)?, Duration::from_secs(5), |_| Ok(()))?;
        assert!(!output.status.success());
        assert_eq!(fs::read_to_string(workspace.join("inside.txt"))?, "hi\n");
        assert_eq!(fs::read_to_string(room.join("deliverable.txt"))?, "hi\n");
        assert!(!room.join("inside.txt").exists());
        assert_eq!(fs::read_to_string(tool_cache.join("state"))?, "hi\n");
        assert!(!outside.exists());
        assert_eq!(fs::read_to_string(&policy)?, "trusted policy");

        let mut shell = roomia_platform::shell::posix();
        shell.args([
            "-c",
            r#"(/bin/sleep 2; echo survived > escaped) & echo ready; wait"#,
        ]);
        let mut ready = false;
        let result = spawn(wrap(shell)?, Duration::from_secs(1), |line| {
            ready |= line == b"ready\n";
            Ok(())
        });
        assert!(matches!(result, Err(error) if error.to_string().contains("timed out")));
        assert!(ready);
        std::thread::sleep(Duration::from_secs(2));
        assert!(!workspace.join("escaped").exists());
        Ok(())
    }
}
