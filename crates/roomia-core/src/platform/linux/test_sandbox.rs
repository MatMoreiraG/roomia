use super::*;

pub(in crate::platform) fn prepare_test_sandbox(
    checkout: &Path,
    home: HomeMounts<'_>,
) -> Result<impl Fn(Command) -> Command + use<>> {
    let (home_dir, home_mode) = (home.home, home.mode);
    let mut mounts = test_sandbox_command(checkout, home)?;
    // Its private network stops only abstract sockets, not one with a path.
    mount_hidden(&mut mounts, &bus_masks(super::keyring::bus_sockets()));
    let copies = match home_mode {
        SandboxHome::Real => Copies::default(),
        _ => clean_git_config(&mut mounts, home_dir, checkout, Cover::Always)?,
    };
    program_folders::ensure_stay_read_only(Path::new(BWRAP), mounts.get_args())?;
    let sandbox = move |cmd| {
        let mut cmd = wrap_test(&mounts, cmd);
        copies.attach(&mut cmd);
        cmd
    };
    let mut probe = Command::new("/bin/true");
    probe.current_dir(checkout);
    probe_sandbox(sandbox(probe))?;
    Ok(sandbox)
}

pub(in crate::platform) fn test_sandbox_command(
    checkout: &Path,
    home: HomeMounts<'_>,
) -> Result<Command> {
    valid_mount(checkout)?;
    let mut wrapper = sandbox_root(false, false, BuildScratch::Disk);
    wrapper.arg("--unshare-net");
    let private = if home.mode == SandboxHome::Private {
        let home = roomia_platform::fs::canonicalize(home.home)?;
        valid_mount(&home)?;
        ensure!(
            !home.starts_with(checkout),
            "private home cannot be inside the integration checkout"
        );
        wrapper
            .args(["--perms", "0700", "--tmpfs"])
            .arg(&home)
            .env("HOME", &home);
        Some(home)
    } else {
        None
    };
    wrapper.arg("--bind").arg(checkout).arg(checkout);
    mount_test_fixture_cache(&mut wrapper, &home, &[checkout]);
    if home.mode != SandboxHome::Real {
        let hidden = hidden_paths(home, &[checkout], &[], None)?;
        let masks: Vec<_> = hidden
            .iter()
            .filter(|(path, _)| needs_mask(private.as_deref(), &wrapper, path))
            .collect();
        mount_hidden(&mut wrapper, masks);
    }
    Ok(wrapper)
}

/// Whether the role or test sandbox has to mount `mask`. The empty private HOME already hides
/// what is in it, and a mount there would recreate the host path, so there only a mask that a
/// bind shows again, whole or in part, is needed.
pub(super) fn needs_mask(private: Option<&Path>, mounts: &Command, mask: &Path) -> bool {
    private.is_none_or(|home| {
        !mask.starts_with(home)
            || git_config::shows(mounts.get_args(), mask)
            || program_folders::mount_rules(mounts.get_args())
                .iter()
                .any(|(rule, target)| *rule != "hidden" && target.starts_with(mask))
    })
}

fn wrap_test(mounts: &Command, cmd: Command) -> Command {
    let mut wrapper = copy_mounts(mounts);
    if let Some(dir) = cmd.get_current_dir() {
        wrapper.arg("--chdir").arg(dir).env("PWD", dir);
    }
    wrap(wrapper, cmd)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::spawn;

    #[test]
    fn test_sandbox_wraps_each_command_with_the_candidate_and_private_scratch() -> Result<()> {
        let fixture = crate::sandbox_fixture_dir()?;
        let home = roomia_platform::fs::canonicalize(fixture.path())?;
        let secret = home.join(".ssh");
        fs::create_dir(&secret)?;
        let checkout = home.join("checkout");
        let folder = checkout.join("checks");
        let mounts = test_sandbox_command(
            &checkout,
            HomeMounts {
                home: &home,
                mode: SandboxHome::HideSecrets,
                hide: &[],
            },
        )?;
        let mut shell = roomia_platform::shell::posix();
        shell
            .args(["-c", "make test"])
            .current_dir(&folder)
            .env("CI", "1");

        let command = wrap_test(&mounts, shell);
        let args: Vec<_> = command.get_args().collect();
        let os = std::ffi::OsStr::new;
        assert_eq!(command.get_program(), BWRAP);
        assert_eq!(
            args.windows(3)
                .filter(|entry| entry[0] == "--bind")
                .collect::<Vec<_>>(),
            [&[os("--bind"), checkout.as_os_str(), checkout.as_os_str()]]
        );
        assert!(args.windows(3).any(|args| args == ["--ro-bind", "/", "/"]));
        assert!(args.contains(&os("--unshare-net")));
        let fixture_cache = super::super::test_fixture_cache(&home);
        assert!(
            args.windows(2)
                .any(|args| args == [os("--tmpfs"), fixture_cache.as_os_str(),])
        );
        assert!(
            args.windows(2)
                .any(|args| args == [os("--tmpfs"), secret.as_os_str()])
        );
        assert!(args.ends_with(&[
            os("--chdir"),
            folder.as_os_str(),
            os("--"),
            os("/bin/sh"),
            os("-c"),
            os("make test")
        ]));
        assert!(
            command
                .get_envs()
                .any(|(key, value)| key == "CI" && value == Some(os("1")))
        );
        Ok(())
    }

    #[test]
    fn a_test_sandbox_shows_the_git_config_without_its_secrets() -> Result<()> {
        let mut probe = Command::new(BWRAP);
        probe
            .args(["--unshare-user", "--unshare-pid", "--ro-bind", "/", "/"])
            .args(["--", "/bin/true"]);
        if !spawn(probe, Duration::from_secs(5), |_| Ok(())).is_ok_and(|out| out.status.success()) {
            eprintln!("skipping: bubblewrap can't start here");
            return Ok(());
        }
        let fixture = crate::sandbox_fixture_dir()?;
        let home = roomia_platform::fs::canonicalize(fixture.path())?;
        let checkout = home.join("checkout");
        fs::create_dir(&checkout)?;
        let real = home.join("dotfile");
        let secret = "[http]\n\textraHeader = \"Authorization: Basic FAKE\"\n";
        fs::write(&real, format!("[user]\n\tname = Ada\n{secret}"))?;
        std::os::unix::fs::symlink(&real, home.join(".gitconfig"))?;
        let sandbox = prepare_test_sandbox(
            &checkout,
            HomeMounts {
                home: &home,
                mode: SandboxHome::HideSecrets,
                hide: &[],
            },
        )?;
        // Each command gets the whole copy, not what the one before left of it.
        for _ in 0..2 {
            for name in [".gitconfig", "dotfile"] {
                let mut cat = Command::new("/bin/cat");
                cat.arg(home.join(name)).current_dir(&checkout);
                let output = sandbox(cat).output()?;
                assert!(output.status.success(), "{output:?}");
                assert_eq!(
                    String::from_utf8(output.stdout)?,
                    "[user]\n\tname = \"Ada\"\n"
                );
            }
        }
        assert!(fs::read_to_string(&real)?.contains("FAKE"));
        Ok(())
    }
}
