use super::*;

/// Probe with identical mounts before handing bwrap any worker arguments. A sandbox that doesn't
/// start with the keyring (a bwrap without `--ro-bind-fd`) is probed again without it: the
/// keyring may cost the CLI its login, never the sandbox. Returns the mounts that work, and the
/// proxy when they hold it.
pub(super) fn probe_mounts(
    mounts: Command,
    keyring: Option<Proxy>,
    mut probe: impl FnMut(Command) -> Result<()>,
) -> Result<(Command, Option<Proxy>)> {
    let mut run = |mounts: &Command, keyring: Option<&Proxy>| {
        let mut cmd = Command::new(BWRAP);
        cmd.args(mounts.get_args()).args(["--", "/bin/true"]);
        roomia_platform::process::close_extra_fds_on_exec(&mut cmd);
        if let Some(proxy) = keyring {
            proxy.attach(&mut cmd);
        }
        probe(cmd)
    };
    let mut keyring_error = None;
    if let Some(proxy) = keyring {
        let mut with_keyring = copy_mounts(&mounts);
        proxy.mount(&mut with_keyring);
        match run(&with_keyring, Some(&proxy)) {
            Ok(()) => return Ok((with_keyring, Some(proxy))),
            Err(error) => keyring_error = Some(error),
        }
    }
    run(&mounts, None)?;
    if let Some(error) = keyring_error {
        eprintln!(
            "roomia: the sandbox failed with the keyring, running it without the keyring: {error:#}"
        );
    }
    Ok((mounts, None))
}

/// A new bwrap command with the options and environment of `mounts`.
pub(super) fn copy_mounts(mounts: &Command) -> Command {
    let mut wrapper = Command::new(BWRAP);
    wrapper.args(mounts.get_args()).envs(
        mounts
            .get_envs()
            .filter_map(|(key, value)| value.map(|value| (key, value))),
    );
    wrapper
}

const APPARMOR_USERNS: &str = "/proc/sys/kernel/apparmor_restrict_unprivileged_userns";

pub(super) fn probe_sandbox(probe: Command) -> Result<()> {
    crate::adapter::spawn(probe, Duration::from_secs(5), |_| Ok(()))
        .and_then(|output| output.ensure_success("bubblewrap"))
        .map_err(
            |err| match apparmor_hint(fs::read_to_string(APPARMOR_USERNS).ok().as_deref()) {
                Some(hint) => anyhow::anyhow!("{err:#}\n{hint}"),
                None => err,
            },
        )
}

/// A hint for a failed bubblewrap probe, given the content of the AppArmor sysctl file (`None`
/// when the file does not exist). Ubuntu 24.04 sets it to 1, which blocks bubblewrap's user
/// namespaces.
fn apparmor_hint(content: Option<&str>) -> Option<&'static str> {
    (content?.trim() == "1").then_some(
        "AppArmor restricts unprivileged user namespaces, which bubblewrap needs. Fix: \
         `sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0` (see INSTALL.md).",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_probe_hints_at_apparmor_only_when_the_sysctl_reads_one() {
        let hint = apparmor_hint(Some("1\n")).unwrap();
        assert!(hint.contains("sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0"));
        assert!(hint.contains("INSTALL.md"));
        assert_eq!(apparmor_hint(Some("0\n")), None);
        assert_eq!(apparmor_hint(Some("")), None);
        assert_eq!(apparmor_hint(None), None);
    }

    #[test]
    fn a_sandbox_that_fails_with_the_keyring_runs_without_it() -> Result<()> {
        let mounts = || {
            let mut mounts = Command::new(BWRAP);
            mounts
                .args(["--ro-bind", "/", "/"])
                .env("PWD", "/workspace");
            mounts
        };
        let has_keyring = |cmd: &Command| {
            let has = |flag: &str| cmd.get_args().any(|arg| arg == flag);
            assert_eq!(has("--ro-bind-fd"), has("--sync-fd"));
            has("--ro-bind-fd")
        };
        let has_env = |cmd: &Command| {
            cmd.get_envs()
                .any(|(key, value)| key == "PWD" && value == Some(OsStr::new("/workspace")))
        };

        // A bwrap that knows `--ro-bind-fd`: one probe, and the call gets the keyring.
        let mut probes = Vec::new();
        let (kept, proxy) = probe_mounts(mounts(), Some(Proxy::fake()?), |cmd| {
            probes.push(has_keyring(&cmd));
            Ok(())
        })?;
        assert_eq!(probes, [true]);
        assert!(proxy.is_some() && has_keyring(&kept) && has_env(&kept));

        // One that doesn't: the same sandbox without the keyring.
        let mut probes = Vec::new();
        let (plain, proxy) = probe_mounts(mounts(), Some(Proxy::fake()?), |cmd| {
            probes.push(has_keyring(&cmd));
            ensure!(!has_keyring(&cmd), "Unknown option --ro-bind-fd");
            Ok(())
        })?;
        assert_eq!(probes, [true, false]);
        assert!(proxy.is_none() && has_env(&plain));
        assert_eq!(plain.get_program(), BWRAP);
        assert!(plain.get_args().eq(mounts().get_args()));

        // A sandbox that fails either way is still an error.
        let failed = probe_mounts(mounts(), Some(Proxy::fake()?), |_| {
            anyhow::bail!("no user namespaces")
        });
        assert!(failed.is_err());
        Ok(())
    }
}
