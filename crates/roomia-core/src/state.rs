use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::Result;
use sha2::{Digest, Sha256};

pub(crate) struct UnlockOnDrop(pub(crate) fs::File);

impl Drop for UnlockOnDrop {
    fn drop(&mut self) {
        // A concurrently forked child may still hold a copy of the descriptor.
        let _ = self.0.unlock();
    }
}

pub(crate) fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub(crate) fn directory(name: &str) -> Result<PathBuf> {
    let path = base()?.join(name);
    fs::create_dir_all(&path)?;
    Ok(path.canonicalize()?)
}

pub(crate) fn base() -> Result<PathBuf> {
    let path = base_path()?;
    fs::create_dir_all(&path)?;
    Ok(path.canonicalize()?)
}

pub(crate) fn base_path() -> Result<PathBuf> {
    Ok(root()?.join("roomia"))
}

pub(crate) fn external(path: &Path, room: &crate::room::Room) -> Result<()> {
    anyhow::ensure!(
        !path.starts_with(room.path()) && !path.starts_with(room.workspace().canonicalize()?),
        "roomia approval and trust state must be outside the room and workspace"
    );
    Ok(())
}

pub(crate) fn edit_json<T: serde::Serialize + serde::de::DeserializeOwned + Default, R>(
    path: &Path,
    edit: impl FnOnce(&mut T) -> Result<R>,
) -> Result<R> {
    let lock = fs::File::open(path.parent().expect("state file parent"))?;
    lock.lock()?;
    let _guard = UnlockOnDrop(lock);
    let mut value = read_json(path)?;
    let result = edit(&mut value)?;
    crate::room::atomic_write(path, &serde_json::to_vec_pretty(&value)?)?;
    Ok(result)
}

pub(crate) fn read_json<T: serde::de::DeserializeOwned + Default>(path: &Path) -> Result<T> {
    match fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn path_digest(path: &Path) -> String {
    digest(path.as_os_str().as_encoded_bytes())
}

#[cfg(not(test))]
fn root() -> Result<PathBuf> {
    use anyhow::Context;

    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state")))
        .context("no user state directory")
}

#[cfg(test)]
fn root() -> Result<PathBuf> {
    thread_local! {
        static ROOT: std::cell::RefCell<Option<tempfile::TempDir>> = const { std::cell::RefCell::new(None) };
    }
    ROOT.with_borrow_mut(|root| {
        if root.is_none() {
            *root = Some(tempfile::tempdir()?);
        }
        Ok(root.as_ref().unwrap().path().to_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_unlock_releases_the_lock_with_an_inherited_descriptor() -> Result<()> {
        let cache = tempfile::tempdir()?;
        let lock = fs::File::open(cache.path())?;
        lock.lock()?;
        let inherited = lock.try_clone()?;
        let contender = fs::File::open(cache.path())?;
        assert!(matches!(
            contender.try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));
        drop(UnlockOnDrop(lock));
        contender.try_lock()?;
        drop(inherited);
        Ok(())
    }
}
