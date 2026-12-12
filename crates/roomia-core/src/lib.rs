pub mod accounts;
pub mod action_cost;
mod activity;
pub mod adapter;
pub mod adapters;
pub mod attribution;
pub mod blame;
pub mod burn;
pub mod call_approval;
pub mod call_policy;
pub mod check;
pub mod contract;
pub mod cost_summary;
pub mod estimates;
pub mod estimates_backtest;
pub mod events;
pub mod instances;
pub mod jobs;
pub mod landed_outside;
pub mod languages;
pub mod leader_switch;
pub mod leaders;
pub mod lessons;
pub mod merge_queue;
pub mod models;
pub mod names;
pub mod plan;
pub mod plans;
pub mod platform;
pub mod posture;
pub mod profile;
pub mod prompt_checks;
pub mod quota;
pub mod registry;
pub mod roles;
pub mod room;
mod room_identity;
pub mod room_locator;
pub mod route;
pub mod scaffold;
pub mod settings;
pub mod share_watch;
pub mod spend;
mod state;
pub mod statusline;
pub mod test_output;
pub mod test_runner;
pub mod trust;
pub mod vault;
pub mod view;
pub mod worker;
pub mod workspace;
mod workspace_diff;

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub use state::test_state::StateHome as TestStateHome;

/// The first of `candidates` that the sandbox leaves visible: it masks /tmp, and /var/tmp in
/// native mode.
#[cfg(test)]
fn sandbox_visible(
    candidates: impl IntoIterator<Item = std::path::PathBuf>,
) -> Option<std::path::PathBuf> {
    candidates.into_iter().find_map(|path| {
        let path = path.canonicalize().ok()?;
        (!path.starts_with("/tmp") && !path.starts_with("/var/tmp")).then_some(path)
    })
}

/// A temporary directory that sandboxed test commands can see, wherever the checkout lives.
#[cfg(test)]
fn sandbox_fixture_dir() -> std::io::Result<tempfile::TempDir> {
    let base = sandbox_visible(
        std::iter::once(env!("CARGO_MANIFEST_DIR").into())
            .chain(std::env::var_os("HOME").map(Into::into)),
    )
    .ok_or_else(|| {
        std::io::Error::other(
            "sandbox fixtures need a directory outside /tmp and /var/tmp, which the sandbox \
             masks, but both the checkout and HOME are inside them",
        )
    })?;
    tempfile::tempdir_in(base)
}

/// Run real Git against the fixture without user configuration or discovery above its temp root.
#[cfg(test)]
fn test_git(workspace: &std::path::Path) -> std::process::Command {
    let temp = std::env::temp_dir();
    let mut git = std::process::Command::new("/usr/bin/git");
    git.env_clear()
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CEILING_DIRECTORIES",
            temp.canonicalize().unwrap_or(temp),
        )
        .current_dir(workspace);
    git
}

#[cfg(test)]
mod tests {
    #[test]
    fn sandbox_fixtures_skip_masked_candidates() -> std::io::Result<()> {
        let masked = tempfile::tempdir_in("/tmp")?;
        let visible = super::sandbox_fixture_dir()?;
        let path = visible.path().canonicalize()?;
        assert!(!path.starts_with("/tmp") && !path.starts_with("/var/tmp"));
        assert_eq!(
            super::sandbox_visible([masked.path().into(), "/var/tmp".into(), path.clone()]),
            Some(path)
        );
        assert_eq!(super::sandbox_visible([masked.path().into()]), None);
        Ok(())
    }
}
