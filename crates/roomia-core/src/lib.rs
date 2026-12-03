pub mod action_cost;
mod activity;
pub mod adapter;
pub mod adapters;
pub mod burn;
pub mod call_policy;
pub mod cost_summary;
pub mod estimates;
pub mod jobs;
pub mod lessons;
pub mod names;
pub mod platform;
pub mod posture;
pub mod quota;
pub mod registry;
pub mod roles;
pub mod room;
pub mod route;
pub mod share_watch;
mod state;
pub mod statusline;
pub mod trust;
pub mod worker;
pub mod workspace;
mod workspace_diff;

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
