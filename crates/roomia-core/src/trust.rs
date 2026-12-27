use roomia_platform::fs::FileLock as _;
use std::{
    collections::BTreeSet,
    fs::{File, OpenOptions},
    path::{Path, PathBuf},
};

use anyhow::{Result, ensure};

use crate::{room::Room, state};

pub fn path() -> Result<PathBuf> {
    Ok(path_in(&state::base_path()?))
}

pub fn entries() -> Result<BTreeSet<PathBuf>> {
    state::read_json(&path()?)
}

fn path_in(base: &Path) -> PathBuf {
    base.join("trusted.json")
}

#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
pub(crate) fn entries_in(base: &Path) -> Result<BTreeSet<PathBuf>> {
    state::read_json(&path_in(base))
}

#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
pub(crate) fn rename_marker(base: &Path, workspace: &Path) -> PathBuf {
    base.join("renames/by-trust")
        .join(state::path_digest(workspace))
}

fn lock_updates(base: &Path) -> Result<state::UnlockOnDrop> {
    let lock = open_update_lock(base)?;
    lock.lock_file()?;
    Ok(state::UnlockOnDrop(lock))
}

fn open_update_lock(base: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(base.join(".trust-update.lock"))
}

#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
pub(crate) fn try_lock_updates(base: &Path) -> Result<state::UnlockOnDrop> {
    use anyhow::Context;

    let lock = open_update_lock(base)?;
    lock.try_lock_file()
        .context("workspace trust updates are busy")?;
    Ok(state::UnlockOnDrop(lock))
}

#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
pub(crate) fn repair_rename(
    base: &Path,
    source: &Path,
    target: &Path,
    transfer: bool,
    before_move: bool,
) -> Result<()> {
    let entries = entries_in(base)?;
    let old = entries.contains(source);
    let new = entries.contains(target);
    ensure!(
        (!old || (before_move && transfer)) && (!new || (!before_move && transfer)),
        "workspace trust changed after rename intent"
    );
    if old {
        update_locked(base, source, false)?;
    } else if !before_move && transfer && !new {
        update_locked(base, target, true)?;
    }
    roomia_platform::fs::sync_dir(base)?;
    Ok(())
}

fn update_locked(base: &Path, path: &Path, trusted: bool) -> Result<()> {
    state::edit_json(&path_in(base), |paths: &mut BTreeSet<PathBuf>| {
        if trusted {
            paths.insert(path.to_owned());
        } else {
            paths.remove(path);
        }
        Ok(())
    })?;
    roomia_platform::fs::sync_dir(base)?;
    Ok(())
}

pub fn is_trusted(room: &Room) -> Result<bool> {
    #[cfg(any(
        windows,
        target_os = "macos",
        all(target_os = "linux", target_env = "gnu")
    ))]
    room.verify_directory()?;
    let base = match roomia_platform::fs::canonicalize(&state::base_path()?) {
        Ok(base) => base,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    let workspace = roomia_platform::fs::canonicalize(room.workspace())?;
    if base.starts_with(&workspace) || base.starts_with(room.path()) {
        return Ok(false);
    }
    #[cfg(any(
        windows,
        target_os = "macos",
        all(target_os = "linux", target_env = "gnu")
    ))]
    {
        room.verify_workspace(&workspace)?;
        check_rename(&base, &workspace)?;
    }
    let trusted = entries()?.contains(&workspace);
    #[cfg(any(
        windows,
        target_os = "macos",
        all(target_os = "linux", target_env = "gnu")
    ))]
    {
        check_rename(&base, &workspace)?;
        room.verify_workspace(&workspace)?;
    }
    Ok(trusted)
}

pub fn set(path: &Path, trusted: bool) -> Result<PathBuf> {
    let base = state::base()?;
    let _lock = lock_updates(&base)?;
    let path = roomia_platform::fs::canonicalize(path)?;
    ensure!(path.is_dir(), "trust path must be a directory");
    #[cfg(any(
        windows,
        target_os = "macos",
        all(target_os = "linux", target_env = "gnu")
    ))]
    check_rename(&base, &path)?;
    ensure!(
        !base.starts_with(&path),
        "roomia trust state must be outside the workspace"
    );
    update_locked(&base, &path, trusted)?;
    Ok(path)
}

#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
fn check_rename(base: &Path, workspace: &Path) -> Result<()> {
    match std::fs::read_to_string(rename_marker(base, workspace)) {
        Ok(operation) => anyhow::bail!("workspace trust is fenced by rename {operation}"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

pub fn question(path: &Path) -> String {
    format!(
        "Trust {}? roomia will apply its room settings, run backlog verify commands and pass extra CLI args.",
        path.display()
    )
}

pub fn notice(room: &Room) -> String {
    format!(
        "untrusted: ask the user to run `roomia trust {}`",
        shell_quote(&room.workspace().to_string_lossy())
    )
}

pub(crate) fn shell_quote(text: &str) -> String {
    if !text.is_empty()
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-./".contains(&byte))
    {
        text.to_owned()
    } else {
        format!("'{}'", text.replace('\'', "'\"'\"'"))
    }
}
