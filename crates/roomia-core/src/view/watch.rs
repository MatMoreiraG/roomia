use std::{env, fs, path::PathBuf};

use serde::Serialize;

use crate::{
    instances::{self, Agent},
    merge_queue, quota, registry,
    room::Room,
    route::Settings,
    state,
};

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct WatchSet {
    /// Directories to watch without recursion.
    pub dirs: Vec<PathBuf>,
    /// Files that may be replaced atomically. Watch their parent for replacements.
    pub files: Vec<PathBuf>,
    /// Paths whose state can change without a file event.
    pub poll: Vec<PathBuf>,
}

/// Paths that can change the room view. Missing targets can appear later. Watch the nearest
/// existing ancestor and rebuild the watch set when a target is created or replaced.
pub fn watch_paths(room: &Room) -> WatchSet {
    let path = room.path();
    let jobs = path.join("jobs");
    let backlog = path.join("backlog");
    let mut paths = WatchSet {
        dirs: vec![
            path.to_owned(),
            jobs.clone(),
            path.join("deliverables/handoff"),
            path.join("mail/leader"),
            backlog.clone(),
        ],
        files: [
            "room.toml",
            "routing.toml",
            "sessions.json",
            "profile-custom.toml",
            "board.md",
            "minutes.md",
        ]
        .into_iter()
        .map(|name| path.join(name))
        .collect(),
        poll: vec![jobs, backlog.join(".worker.lock")],
    };
    if let Ok(dir) = merge_queue::snapshot_dir(room) {
        paths.dirs.push(dir);
    }
    if let Ok(state) = state::base_path() {
        paths
            .files
            .extend([state.join("trusted.json"), state.join("copilot.jsonl")]);
    }
    if let Some(config) = quota::config_root() {
        paths.files.extend(
            [
                "accounts.json",
                "names.json",
                "settings.json",
                "budgets.toml",
                "budgets",
            ]
            .into_iter()
            .map(|name| config.join(name)),
        );
        paths.dirs.push(config.join("profiles"));
    }
    if let Some(home) = env::var_os("HOME").map(PathBuf::from) {
        let cache = quota::cache_dir(&home);
        let account_caches = cache.join("accounts");
        paths.dirs.extend(
            fs::read_dir(&account_caches)
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
                .map(|entry| entry.path()),
        );
        paths.dirs.extend([cache, account_caches]);
        paths.poll.push(quota::codex_sessions(&home));
        paths.poll.extend(quota::worker_sessions(&home, None));
    }
    if let Ok(agents) =
        Settings::load(path).and_then(|settings| instances::quota_instances(path, &settings, None))
    {
        let home = roomia_platform::dirs::home().unwrap_or_default();
        paths.poll.extend(
            agents
                .iter()
                .filter(|agent| agent.adapter() == Agent::Codex)
                .filter_map(|agent| agent.dir())
                .flat_map(|dir| {
                    [
                        Some(dir.join("sessions")),
                        quota::worker_sessions(&home, Some(dir)),
                    ]
                })
                .flatten(),
        );
    }
    for list in [&mut paths.dirs, &mut paths.files, &mut paths.poll] {
        list.sort();
        list.dedup();
    }
    paths
}

/// Paths that can change the room index. Poll for runner exits without a file event.
pub fn index_watch_paths() -> WatchSet {
    let dirs: Vec<_> = registry::directory().into_iter().collect();
    WatchSet {
        poll: dirs.clone(),
        dirs,
        files: Vec::new(),
    }
}
