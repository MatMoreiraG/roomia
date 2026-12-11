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

pub(crate) fn entries_in(base: &Path) -> Result<BTreeSet<PathBuf>> {
    state::read_json(&path_in(base))
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub(crate) fn rename_marker(base: &Path, workspace: &Path) -> PathBuf {
    base.join("renames/by-trust")
        .join(state::path_digest(workspace))
}

pub(crate) fn lock_updates(base: &Path) -> Result<File> {
    let lock = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(base.join(".trust-update.lock"))?;
    lock.lock()?;
    Ok(lock)
}

pub(crate) fn update_locked(base: &Path, path: &Path, trusted: bool) -> Result<()> {
    state::edit_json(&path_in(base), |paths: &mut BTreeSet<PathBuf>| {
        if trusted {
            paths.insert(path.to_owned());
        } else {
            paths.remove(path);
        }
        Ok(())
    })?;
    File::open(base)?.sync_all()?;
    Ok(())
}

pub fn is_trusted(room: &Room) -> Result<bool> {
    let base = match state::base_path()?.canonicalize() {
        Ok(base) => base,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    let workspace = room.workspace().canonicalize()?;
    if base.starts_with(&workspace) || base.starts_with(room.path()) {
        return Ok(false);
    }
    Ok(entries()?.contains(&workspace))
}

pub fn set(path: &Path, trusted: bool) -> Result<PathBuf> {
    let base = state::base()?;
    let _lock = lock_updates(&base)?;
    let path = path.canonicalize()?;
    ensure!(path.is_dir(), "trust path must be a directory");
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    match std::fs::read_to_string(rename_marker(&base, &path)) {
        Ok(operation) => anyhow::bail!("workspace trust is fenced by rename {operation}"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    ensure!(
        !base.starts_with(&path),
        "roomia trust state must be outside the workspace"
    );
    update_locked(&base, &path, trusted)?;
    Ok(path)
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
