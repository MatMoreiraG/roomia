use roomia_platform::fs::FileLock as _;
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
        let _ = self.0.unlock_file();
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn exclusive_lock_request() -> nix::libc::flock {
    use nix::libc;

    libc::flock {
        l_type: libc::F_WRLCK as _,
        l_whence: libc::SEEK_SET as _,
        l_start: 0,
        l_len: 0,
        l_pid: 0,
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn ofd_lock_held(file: &fs::File) -> nix::Result<bool> {
    use nix::{
        fcntl::{FcntlArg, fcntl},
        libc,
    };

    let mut request = exclusive_lock_request();
    fcntl(file, FcntlArg::F_OFD_GETLK(&mut request))?;
    Ok(i32::from(request.l_type) != libc::F_UNLCK)
}

pub(crate) fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub(crate) fn directory(name: &str) -> Result<PathBuf> {
    let path = base()?.join(name);
    fs::create_dir_all(&path)?;
    Ok(roomia_platform::fs::canonicalize(&path)?)
}

pub(crate) fn base() -> Result<PathBuf> {
    let path = base_path()?;
    fs::create_dir_all(&path)?;
    Ok(roomia_platform::fs::canonicalize(&path)?)
}

pub(crate) fn base_path() -> Result<PathBuf> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(home) = test_state::home() {
        return Ok(home.join("roomia"));
    }
    root()
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) mod test_state {
    use std::{cell::RefCell, marker::PhantomData, path::PathBuf, rc::Rc};

    thread_local! {
        static HOME: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
    }

    /// Test-only override for in-process calls on the fixture's thread.
    pub struct StateHome {
        previous: Option<PathBuf>,
        same_thread: PhantomData<Rc<()>>,
    }

    impl StateHome {
        pub fn set(path: PathBuf) -> Self {
            assert!(path.is_absolute());
            Self {
                previous: HOME.replace(Some(path)),
                same_thread: PhantomData,
            }
        }
    }

    impl Drop for StateHome {
        fn drop(&mut self) {
            HOME.replace(self.previous.take());
        }
    }

    pub(super) fn home() -> Option<PathBuf> {
        HOME.with_borrow(Clone::clone)
    }
}

pub(crate) fn external(path: &Path, room: &crate::room::Room) -> Result<()> {
    anyhow::ensure!(
        !path.starts_with(room.path())
            && !path.starts_with(roomia_platform::fs::canonicalize(room.workspace())?),
        "roomia approval and trust state must be outside the room and workspace"
    );
    Ok(())
}

pub(crate) fn edit_json<T: serde::Serialize + serde::de::DeserializeOwned + Default, R>(
    path: &Path,
    edit: impl FnOnce(&mut T) -> Result<R>,
) -> Result<R> {
    let parent = parent_or_dot(path);
    fs::create_dir_all(parent)?;
    let lock = roomia_platform::fs::open_dir_lock(parent)?;
    lock.lock_file()?;
    let _guard = UnlockOnDrop(lock);
    let mut value = read_json(path)?;
    let result = edit(&mut value)?;
    crate::room::atomic_write(path, &serde_json::to_vec_pretty(&value)?)?;
    Ok(result)
}

/// The entries of a JSON lines file; a missing file and unreadable lines give none.
pub(crate) fn read_json_lines<T: serde::de::DeserializeOwned>(path: &Path) -> Vec<T> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// The folder holding `path`; `.` for a bare file name.
pub(crate) fn parent_or_dot(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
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

    roomia_platform::dirs::state_root().context("no user state directory")
}

/// The state folder, ending in `roomia`.
#[cfg(test)]
fn root() -> Result<PathBuf> {
    thread_local! {
        static ROOT: std::cell::RefCell<Option<tempfile::TempDir>> = const { std::cell::RefCell::new(None) };
    }
    ROOT.with_borrow_mut(|root| {
        if root.is_none() {
            *root = Some(tempfile::tempdir()?);
        }
        Ok(root.as_ref().unwrap().path().join("roomia"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_state_creates_a_missing_parent() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("missing/parent/state.json");
        edit_json(&file, |value: &mut Vec<u64>| {
            value.push(42);
            Ok(())
        })?;
        assert_eq!(read_json::<Vec<u64>>(&file)?, vec![42]);
        Ok(())
    }

    #[test]
    fn edit_state_accepts_a_bare_filename() -> Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(".")?;
        std::io::Write::write_all(&mut file, b"[]")?;
        let bare = Path::new(file.path().file_name().unwrap());
        edit_json(bare, |value: &mut Vec<u64>| {
            value.push(42);
            Ok(())
        })?;
        assert_eq!(read_json::<Vec<u64>>(file.path())?, vec![42]);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn rejects_state_inside_a_room_opened_through_a_symlink() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = crate::room::Room::init(dir.path().join("room"))?;
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(room.path(), &alias)?;
        let alias = crate::room::Room::open(alias)?;
        assert_eq!(alias.path(), room.path());
        assert!(external(&room.path().join("state"), &alias).is_err());
        Ok(())
    }

    #[test]
    fn explicit_unlock_releases_the_lock_with_an_inherited_descriptor() -> Result<()> {
        let cache = tempfile::tempdir()?;
        let lock = roomia_platform::fs::open_dir_lock(cache.path())?;
        lock.lock_file()?;
        let inherited = lock.try_clone()?;
        let contender = roomia_platform::fs::open_dir_lock(cache.path())?;
        assert!(matches!(
            contender.try_lock_file(),
            Err(fs::TryLockError::WouldBlock)
        ));
        drop(UnlockOnDrop(lock));
        contender.try_lock_file()?;
        drop(inherited);
        Ok(())
    }
}
