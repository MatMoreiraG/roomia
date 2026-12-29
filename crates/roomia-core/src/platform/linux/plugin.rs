use super::*;

/// Start the plugin host with a private root and only the mounts needed to load the component.
pub fn plugin_sandbox_command(bwrap: &Path, dir: &Path, host: &Path) -> Result<Command> {
    let wrapper = plugin_sandbox_mounts(bwrap, dir, host)?;
    let mut runtime = Command::new(PLUGIN_SANDBOX_HOST);
    runtime.args(["--plugin", PLUGIN_SANDBOX_DIR]);
    Ok(wrap(wrapper, runtime))
}

pub(super) fn plugin_sandbox_mounts(bwrap: &Path, dir: &Path, host: &Path) -> Result<Command> {
    let dir = roomia_platform::fs::canonicalize(dir)?;
    let host = roomia_platform::fs::canonicalize(host)?;
    valid_mount(&dir)?;
    valid_mount(&host)?;
    let mut wrapper = Command::new(bwrap);
    wrapper
        .env_clear()
        .args(["--unshare-all", "--die-with-parent", "--new-session"])
        .args(["--ro-bind", "/usr", "/usr", "--ro-bind", "/lib", "/lib"])
        .args(["--ro-bind-try", "/lib64", "/lib64"])
        .arg("--ro-bind")
        .arg(host)
        .arg(PLUGIN_SANDBOX_HOST)
        .arg("--ro-bind")
        .arg(dir)
        .arg(PLUGIN_SANDBOX_DIR)
        .args([
            "--proc", "/proc", "--dev", "/dev", "--perms", "0700", "--tmpfs", "/tmp",
        ])
        .args(["--clearenv", "--cap-drop", "ALL"]);
    Ok(wrapper)
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_sandbox_isolates_network_home_and_plugin_writes() -> Result<()> {
        let Some(bwrap) = find_bwrap() else {
            eprintln!("skipping plugin sandbox probe: bwrap is missing");
            return Ok(());
        };
        let userns = Command::new(&bwrap)
            .env_clear()
            .args(["--unshare-user", "--ro-bind", "/", "/", "--", "/bin/true"])
            .output()?;
        if !userns.status.success() {
            let error = String::from_utf8_lossy(&userns.stderr);
            if (error.contains("namespace")
                || error.contains("uid map")
                || error.contains("gid map"))
                && [
                    "No permissions",
                    "Operation not permitted",
                    "Permission denied",
                    "Invalid argument",
                    "No space left on device",
                ]
                .iter()
                .any(|&reason| error.contains(reason))
            {
                eprintln!("skipping plugin sandbox probe: user namespaces are unavailable");
                return Ok(());
            }
            anyhow::bail!("bubblewrap user namespace probe failed: {error}");
        }

        let root = tempfile::tempdir()?;
        let plugin = root.path().join("plugin");
        let home = root.path().join("home");
        fs::create_dir(&plugin)?;
        fs::create_dir(&home)?;
        let marker = plugin.join("marker");
        fs::write(&marker, "plugin files are visible\n")?;
        let secret = home.join("secret");
        fs::write(&secret, "home files are hidden")?;

        let wrapper = plugin_sandbox_mounts(&bwrap, &plugin, Path::new("/bin/sh"))?;
        let mut probe = Command::new(PLUGIN_SANDBOX_HOST);
        probe
            .args([
                "-eu",
                "-c",
                r#"
                netns=$(/usr/bin/readlink /proc/self/ns/net)
                test "$netns" != "$1"
                while IFS=: read -r interface counters; do
                    if [ -n "$counters" ]; then
                        (set -- $interface; test "$#" -eq 1 && test "$1" = lo)
                    fi
                done </proc/net/dev
                test -z "${HOME+x}"
                test ! -e /home
                test ! -e "$2"
                IFS= read -r marker </plugin/marker
                test "$marker" = "plugin files are visible"
                if (printf changed >/plugin/marker) 2>/dev/null; then
                    exit 1
                fi
                "#,
                "plugin-sandbox-probe",
            ])
            .arg(fs::read_link("/proc/self/ns/net")?)
            .arg(roomia_platform::fs::canonicalize(&secret)?);
        let output = wrap(wrapper, probe).output()?;
        ensure!(
            output.status.success(),
            "plugin sandbox probe failed ({}): {:?}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(fs::read_to_string(marker)?, "plugin files are visible\n");
        Ok(())
    }
}
