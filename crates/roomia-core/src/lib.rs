pub mod access;
pub mod accounts;
pub mod action_cost;
mod activity;
pub mod adapter;
pub mod adapters;
pub mod admission;
pub mod admission_costs;
pub mod agent_limits;
pub mod attribution;
pub mod blame;
pub mod burn;
pub mod call_approval;
pub mod call_policy;
pub mod card_reads;
pub mod chat;
pub mod check;
pub mod contract;
pub mod cost_summary;
mod culprit;
pub mod estimates;
pub mod estimates_backtest;
pub mod events;
pub mod expected_shell;
pub mod instances;
pub mod jobs;
pub mod landed_outside;
pub mod languages;
pub mod leader_mail;
pub mod leader_switch;
pub mod leader_usage;
pub mod leaders;
pub mod lessons;
pub mod mailbox;
pub mod merge_queue;
pub mod models;
pub mod names;
pub mod pin;
pub mod plan;
pub mod plans;
pub mod platform;
pub mod posture;
pub mod power;
pub mod profile;
pub mod prompt_checks;
pub mod quota;
pub mod registry;
pub mod roles;
pub mod room;
mod room_identity;
pub mod room_locator;
pub mod route;
pub mod sandbox_ack;
pub mod scaffold;
pub mod settings;
pub mod share_watch;
pub mod spend;
pub mod stage;
mod state;
pub mod statusline;
pub mod test_output;
pub mod test_runner;
pub mod toml_diagnostic;
pub mod trust;
pub mod vault;
pub mod view;
pub mod wake;
pub mod wake_codex;
pub mod wake_opencode;
pub mod worker;
pub mod worker_folders;
pub mod workspace;
mod workspace_diff;

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub use state::test_state::StateHome as TestStateHome;

#[cfg(any(test, feature = "test-support"))]
mod test_program;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use test_program::{link_test_program, make_test_program, test_git_program};

/// Agent sandboxes can mask both system temp directories, including for fixture executables.
#[cfg(any(test, feature = "test-support"))]
fn visible_fixture_base(path: &std::path::Path) -> std::io::Result<std::path::PathBuf> {
    let path = roomia_platform::fs::canonicalize(path)?;
    if path.starts_with("/tmp") || path.starts_with("/var/tmp") {
        return Err(std::io::Error::other(format!(
            "the sandbox masks fixture directory {}",
            path.display()
        )));
    }
    Ok(path)
}

/// A temporary directory that sandboxed test commands can see, wherever the checkout lives.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn test_fixture_dir(
    manifest: &std::path::Path,
    cargo_tmp: Option<&std::path::Path>,
) -> std::io::Result<tempfile::TempDir> {
    use std::{
        collections::BTreeSet,
        fs,
        path::PathBuf,
        sync::{LazyLock, Mutex},
        time::Duration,
    };

    const PREFIX: &str = ".tmp-roomia-fixture-";
    static SWEPT: LazyLock<Mutex<BTreeSet<PathBuf>>> = LazyLock::new(Mutex::default);

    let sweep = |base: &std::path::Path, legacy: bool| {
        let mut swept = SWEPT.lock().unwrap();
        if !swept.insert(base.to_owned()) {
            return;
        }
        let Ok(entries) = fs::read_dir(base) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.as_encoded_bytes();
            let matches = name.starts_with(PREFIX.as_bytes())
                || (legacy
                    && name.strip_prefix(b".tmp").is_some_and(|suffix| {
                        suffix.len() == 6 && suffix.iter().all(u8::is_ascii_alphanumeric)
                    }));
            if matches
                && entry.file_type().is_ok_and(|kind| kind.is_dir())
                && entry
                    .metadata()
                    .and_then(|metadata| metadata.modified())
                    .is_ok_and(|time| {
                        time.elapsed()
                            .is_ok_and(|age| age > Duration::from_secs(24 * 60 * 60))
                    })
            {
                // Another test process may have swept this directory already.
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    };

    if let Ok(manifest) = roomia_platform::fs::canonicalize(manifest) {
        sweep(&manifest, true);
    }
    let cache = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
        .map(|home| platform::test_fixture_cache(&home));
    let mut errors = Vec::new();
    for base in cache
        .iter()
        .map(PathBuf::as_path)
        .chain(cargo_tmp)
        .chain(std::iter::once(manifest))
    {
        let result = fs::create_dir_all(base)
            .and_then(|()| visible_fixture_base(base))
            .and_then(|base| {
                sweep(&base, false);
                tempfile::Builder::new().prefix(PREFIX).tempdir_in(base)
            });
        match result {
            Ok(dir) => return Ok(dir),
            Err(error) => errors.push(format!("{} ({error})", base.display())),
        }
    }
    Err(std::io::Error::other(format!(
        "could not create a sandbox-visible fixture directory: {}",
        errors.join(", ")
    )))
}

/// A temporary directory under the canonical temp folder, so its path matches the canonical
/// paths roomia records (macOS links `/var` to `/private/var`; Windows may name the folder with
/// an 8.3 short name).
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn canonical_tempdir() -> std::io::Result<tempfile::TempDir> {
    tempfile::tempdir_in(roomia_platform::fs::canonicalize(std::env::temp_dir())?)
}

/// Whether a test can start the sandbox: a nested `bwrap` may not start in an agent's own sandbox.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn nested_bwrap_works() -> bool {
    let works = !cfg!(target_os = "linux")
        || std::process::Command::new("bwrap")
            .args(["--unshare-user", "--disable-userns", "--unshare-pid"])
            .args(["--ro-bind", "/", "/", "--", "/bin/true"])
            .output()
            .is_ok_and(|output| output.status.success());
    if !works {
        eprintln!("skipped: a nested bwrap cannot start in this sandbox");
    }
    works
}

#[cfg(test)]
fn sandbox_fixture_dir() -> std::io::Result<tempfile::TempDir> {
    test_fixture_dir(std::path::Path::new(env!("CARGO_MANIFEST_DIR")), None)
}

/// Run real Git against the fixture without user configuration or discovery above its temp root.
#[cfg(test)]
fn test_git(workspace: &std::path::Path) -> std::process::Command {
    let temp = std::env::temp_dir();
    // The Git roomia itself runs, found and set up the same way, without the user's environment.
    let mut git = roomia_platform::programs::git();
    git.env_clear();
    // Git for Windows needs the system folder to start.
    #[cfg(windows)]
    for key in ["PATH", "SystemRoot", "TEMP", "TMP"] {
        if let Some(value) = std::env::var_os(key) {
            git.env(key, value);
        }
    }
    git.env("GIT_CONFIG_GLOBAL", roomia_platform::dirs::null_device())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CEILING_DIRECTORIES",
            roomia_platform::fs::canonicalize(&temp).unwrap_or(temp),
        )
        .current_dir(workspace);
    git
}

#[cfg(test)]
mod tests {
    #[test]
    #[cfg(target_os = "linux")]
    fn sandbox_fixtures_skip_masked_candidates() -> std::io::Result<()> {
        let masked = tempfile::tempdir_in("/tmp")?;
        let visible = super::sandbox_fixture_dir()?;
        assert_eq!(super::visible_fixture_base(visible.path())?, visible.path());
        assert!(super::visible_fixture_base(masked.path()).is_err());
        Ok(())
    }
}
