use super::*;

pub(super) fn occupied(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("inspecting {}", path.display())),
    }
}

pub(super) fn directory_has_entries(path: &Path) -> Result<bool> {
    match fs::read_dir(path) {
        Ok(mut entries) => Ok(entries.next().transpose()?.is_some()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("reading directory {}", path.display())),
    }
}

pub(super) fn read_marker_value(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(operation) => Ok(Some(operation)),
        Err(error) if error.kind() == io::ErrorKind::NotFound && !occupied(path)? => Ok(None),
        Err(error) => {
            Err(error).with_context(|| format!("reading rename marker {}", path.display()))
        }
    }
}

pub(super) fn open_directory(path: &Path) -> Result<File> {
    roomia_platform::fs::open_dir_nofollow(path)
        .with_context(|| format!("opening directory {}", path.display()))
}

pub(super) fn create_directory(path: &Path) -> Result<()> {
    match fs::create_dir(path) {
        Ok(()) => sync_parent(path),
        Err(error)
            if error.kind() == io::ErrorKind::AlreadyExists
                && fs::symlink_metadata(path)?.is_dir() =>
        {
            sync_parent(path)
        }
        Err(error) => Err(error).with_context(|| format!("creating {}", path.display())),
    }
}

pub(super) fn sync_parent(path: &Path) -> Result<()> {
    let parent = path.parent().context("path has no parent to sync")?;
    roomia_platform::fs::sync_dir(parent)?;
    Ok(())
}

/// Take the lock, waiting a short time before calling it busy. A process forked by another thread
/// holds a copy of every open descriptor until it execs, so a lock that was just released can look
/// taken for a few milliseconds.
fn lock_briefly(file: &File) -> Result<(), TryLockError> {
    const GRACE: Duration = Duration::from_millis(500);
    let deadline = Instant::now() + GRACE;
    loop {
        match file.try_lock_file() {
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10));
            }
            other => return other,
        }
    }
}

pub(super) fn try_lock(path: &Path) -> Result<UnlockOnDrop> {
    let file = open_lock_file(path)?;
    lock_briefly(&file).with_context(|| format!("rename lock is busy at {}", path.display()))?;
    Ok(UnlockOnDrop(file))
}

pub(super) fn open_lock_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

pub(super) fn write_journal(path: &Path, journal: &Journal) -> Result<()> {
    // Provider snapshots can contain private project settings and MCP environment values.
    let parent = path.parent().context("rename journal has no parent")?;
    let staged = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer(staged.as_file(), journal)?;
    staged.as_file().sync_all()?;
    staged.persist(path)?;
    sync_parent(path)
}

pub(super) fn write_synced(path: &Path, data: &[u8]) -> Result<()> {
    room::atomic_write(path, data)?;
    sync_parent(path)
}
