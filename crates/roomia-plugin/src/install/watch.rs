use super::*;

/// Changes whenever a file or folder entries change: device, inode, and ctime in seconds and
/// nanoseconds, which no program can set.
type Stamp = ((u64, u64), (i64, i64));

/// `None` when there is nothing to stamp, and always on systems without such a change time.
fn stamp(path: &Path) -> Option<Stamp> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let meta = fs::metadata(path).ok()?;
        Some(((meta.dev(), meta.ino()), (meta.ctime(), meta.ctime_nsec())))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// A file changed less than this before being read can change again within the same filesystem
/// clock tick and keep its stamp. Two seconds is the coarsest tick (FAT).
const STAMP_SETTLE_SECS: i64 = 2;

/// The last complete scan of the installed versions of one plugin.
#[derive(Debug)]
struct OriginScan {
    /// The plugin's folder, and the manifest and pin of each version, as they were before the scan.
    stamps: Vec<(PathBuf, Option<Stamp>)>,
    replaced: bool,
}

/// Tells a broker whether its plugin's origin is replaced. Asked on every import and every
/// 100 ms of a fetch, so manifests are reparsed only after a manifest, pin or plugin folder
/// changes.
#[derive(Debug, Default)]
pub(crate) struct OriginWatch {
    last: RefCell<Option<OriginScan>>,
    #[cfg(test)]
    pub(super) scans: std::cell::Cell<usize>,
}

impl OriginWatch {
    /// Whether an installed version has another origin than `manifest` (as after adoption) or
    /// an unfinished adoption moves its state. Always ask with the same plugin. Takes no lock:
    /// the broker asks while holding the grants file, which adoption waits for under the
    /// install lock.
    pub(crate) fn replaced(&self, plugins: &Path, manifest: &Manifest) -> bool {
        self.replaced_at(plugins, manifest, Utc::now().timestamp())
    }

    pub(super) fn replaced_at(&self, plugins: &Path, manifest: &Manifest, now: i64) -> bool {
        // The marker first, and always from disk: an adoption removes it only after the new
        // version is in place, so one that finishes between the two reads is still seen.
        if being_adopted(plugins, manifest) {
            return true;
        }
        if let Some(last) = &*self.last.borrow()
            && last.stamps.iter().all(|(path, old)| stamp(path) == *old)
        {
            return last.replaced;
        }
        #[cfg(test)]
        self.scans.set(self.scans.get() + 1);
        let (replaced, scan) = scan_origins(&plugins.join(&manifest.id), manifest, now);
        self.last.replace(scan);
        replaced
    }
}

/// Compare every version's origin in `dir` with `manifest`. Returns the scan only if it can
/// stand for a later one: everything was readable and nothing changed just before.
fn scan_origins(dir: &Path, manifest: &Manifest, now: i64) -> (bool, Option<OriginScan>) {
    // Each stamp is taken before its file is read, so a change in between shows next time.
    let folder = stamp(dir);
    let mut stamps = vec![(dir.to_owned(), folder)];
    let Ok(versions) = installed_versions(dir) else {
        return (false, None);
    };
    let mut replaced = false;
    let mut reliable = folder.is_some();
    for version in versions {
        let dir = dir.join(version.to_string());
        for name in [manifest::FILE_NAME, PIN] {
            let path = dir.join(name);
            let stamp = stamp(&path);
            stamps.push((path, stamp));
        }
        match read_previous(&dir, &manifest.id, &version) {
            Ok(installed) => replaced |= installed.origin != manifest.origin,
            Err(_) => reliable = false,
        }
    }
    reliable &= stamps
        .iter()
        .filter_map(|(_, stamp)| *stamp)
        .all(|(_, (changed, _))| changed < now - STAMP_SETTLE_SECS);
    (
        replaced,
        reliable.then_some(OriginScan { stamps, replaced }),
    )
}

/// Whether the adoption marker moves the state of `manifest`. One that is there but cannot be
/// read may, so it counts.
fn being_adopted(plugins: &Path, manifest: &Manifest) -> bool {
    match read_adopt_marker(&plugins.join(ADOPT_MARKER)) {
        Ok(marker) => marker.old_key == manifest.state_key(),
        Err(error) => error
            .downcast_ref::<io::Error>()
            .is_none_or(|error| error.kind() != io::ErrorKind::NotFound),
    }
}
