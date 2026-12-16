//! File activity of a running job: a cheap mtime poll that counts as output for the idle timeout,
//! and the note that tells the leader which files a failed job left behind.

use std::{
    cell::RefCell,
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

use crate::{room::Room, workspace_diff};

/// How often the idle timer looks at the files.
const POLL: Duration = Duration::from_secs(2);
/// Files named in a failure note before the rest is summarized.
const NOTE_FILES: usize = 10;

#[derive(Clone)]
struct Watch {
    workspace: PathBuf,
    roots: Vec<PathBuf>,
    interval: Duration,
}

thread_local! {
    static WATCH: RefCell<Option<Watch>> = const { RefCell::new(None) };
}

/// Stops the watch when the call ends.
pub(crate) struct WatchGuard;

impl Drop for WatchGuard {
    fn drop(&mut self) {
        WATCH.with_borrow_mut(|watch| *watch = None);
    }
}

/// Counts file changes under `roots` as activity for CLIs run on this thread until the guard drops.
pub(crate) fn watch(workspace: &Path, roots: Vec<PathBuf>, interval: Duration) -> WatchGuard {
    WATCH.with_borrow_mut(|watch| {
        *watch = Some(Watch {
            workspace: workspace.to_owned(),
            roots,
            interval,
        });
    });
    WatchGuard
}

/// The directories whose changes show that a job in `room` is working.
pub(crate) fn watch_room(room: &Room) -> WatchGuard {
    let workspace = room.workspace();
    let mut roots = vec![workspace.clone()];
    let deliverables = room.deliverables();
    if !deliverables.starts_with(&workspace) {
        roots.push(deliverables);
    }
    watch(&workspace, roots, POLL)
}

/// Polls the watched directories for changes to the set of paths or their modification times.
pub(crate) struct Poller {
    watch: Watch,
    files: HashMap<PathBuf, SystemTime>,
    next: Instant,
}

impl Poller {
    /// `None` when no watch is set on this thread.
    pub(crate) fn start() -> Option<Self> {
        let watch = WATCH.with_borrow(Clone::clone)?;
        let files = snapshot(&watch.workspace, &watch.roots);
        let next = Instant::now() + watch.interval;
        Some(Self { watch, files, next })
    }

    /// True when the workspace snapshot differs from the last poll.
    pub(crate) fn active(&mut self, now: Instant) -> bool {
        if now < self.next {
            return false;
        }
        self.next = now + self.watch.interval;
        let files = snapshot(&self.watch.workspace, &self.watch.roots);
        let changed = files != self.files;
        self.files = files;
        changed
    }
}

fn snapshot(workspace: &Path, roots: &[PathBuf]) -> HashMap<PathBuf, SystemTime> {
    let mut files = HashMap::new();
    for root in roots {
        workspace_diff::scan(workspace, root, |path, modified| {
            files.insert(path.to_owned(), modified);
        });
    }
    files
}

/// Says which files a job that failed left in the workspace or the deliverables, so a failure by
/// timeout or token cap does not hide a result that is already on disk. `changes` is the
/// workspace tracking report, `since` the time the job started.
pub(crate) fn failure_note(
    room: &Room,
    changes: Option<&str>,
    since: SystemTime,
) -> Option<String> {
    let workspace = room.workspace();
    let mut files: BTreeSet<String> = changes
        .into_iter()
        .flat_map(str::lines)
        .map(str::to_owned)
        .collect();
    collect_recent_files(&workspace, &room.deliverables(), since, &mut files);
    let list = file_list(&files)?;
    Some(format!(
        "The job changed or created these files before it failed, so a usable result may exist: {list}"
    ))
}

/// Compare file snapshots because a new file can have an mtime older than the call's start,
/// for example when copied with its timestamp preserved.
pub(crate) struct DeliverablesBeforeCall {
    workspace: PathBuf,
    dirs: Vec<PathBuf>,
    files: HashMap<PathBuf, SystemTime>,
}

impl DeliverablesBeforeCall {
    pub(crate) fn capture(workspace: PathBuf, dirs: Vec<PathBuf>) -> Self {
        let files = snapshot(&workspace, &dirs);
        Self {
            workspace,
            dirs,
            files,
        }
    }

    pub(crate) fn kept_changes(&self) -> Option<String> {
        let files = snapshot(&self.workspace, &self.dirs)
            .into_iter()
            .filter(|(path, modified)| self.files.get(path) != Some(modified))
            .map(|(path, _)| shown(&self.workspace, &path))
            .collect();
        file_list(&files)
    }
}

fn collect_recent_files(
    workspace: &Path,
    dir: &Path,
    since: SystemTime,
    files: &mut BTreeSet<String>,
) {
    workspace_diff::scan(workspace, dir, |path, modified| {
        if modified >= since {
            files.insert(shown(workspace, path));
        }
    });
}

/// A path inside the workspace as git names it, with `/` on every platform, so it matches the
/// tracking report; any other path in full.
fn shown(workspace: &Path, path: &Path) -> String {
    match path.strip_prefix(workspace) {
        Ok(relative) => relative
            .components()
            .map(|part| part.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/"),
        Err(_) => path.display().to_string(),
    }
}

fn file_list(files: &BTreeSet<String>) -> Option<String> {
    if files.is_empty() {
        return None;
    }
    let extra = files.len().saturating_sub(NOTE_FILES);
    let mut list = files
        .iter()
        .take(NOTE_FILES)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    if extra > 0 {
        list.push_str(&format!(" and {extra} more"));
    }
    Some(list)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use anyhow::Result;

    use super::*;

    fn room(dir: &Path) -> Result<Room> {
        Room::init_with_workspace(dir.join("room"), Some(&dir.join("work")))
    }

    #[test]
    fn failure_note_lists_workspace_changes_and_fresh_deliverables_once() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::create_dir(dir.path().join("work"))?;
        let room = room(dir.path())?;
        let deliverables = room.path().join("deliverables");
        fs::write(deliverables.join("old.md"), "old")?;
        let later = SystemTime::now() + Duration::from_secs(60);
        assert_eq!(failure_note(&room, None, later), None);
        assert_eq!(
            failure_note(&room, Some("src/a.rs"), later).as_deref(),
            Some(
                "The job changed or created these files before it failed, so a usable result may exist: src/a.rs"
            )
        );

        let start = SystemTime::now() - Duration::from_secs(60);
        fs::write(deliverables.join("report.md"), "new")?;
        let note = failure_note(&room, Some("src/a.rs\nsrc/b.rs"), start).unwrap();
        assert!(note.contains("src/a.rs, src/b.rs"), "{note}");
        assert!(note.contains("usable result may exist"), "{note}");
        let report = deliverables.join("report.md").display().to_string();
        assert_eq!(note.matches(&report).count(), 1, "{note}");

        let many = (0..15)
            .map(|n| format!("f{n:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        let note = failure_note(&room, Some(&many), later).unwrap();
        assert!(note.ends_with("and 5 more"), "{note}");
        Ok(())
    }

    #[test]
    fn deliverables_inside_the_workspace_are_named_relative_to_it() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path().join("room"))?;
        fs::write(room.path().join("deliverables/report.md"), "new")?;
        let start = SystemTime::now() - Duration::from_secs(60);
        let note = failure_note(&room, Some("deliverables/report.md"), start).unwrap();
        assert!(note.ends_with(": deliverables/report.md"), "{note}");
        Ok(())
    }

    #[test]
    fn poller_sees_new_modifications_only() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join("before"), "x")?;
        assert!(Poller::start().is_none());
        let _guard = watch(dir.path(), vec![dir.path().to_owned()], Duration::ZERO);
        let mut poller = Poller::start().unwrap();
        assert!(!poller.active(Instant::now()));
        std::thread::sleep(Duration::from_millis(20));
        fs::write(dir.path().join("after"), "x")?;
        assert!(poller.active(Instant::now()));
        assert!(!poller.active(Instant::now()));
        drop(_guard);
        assert!(Poller::start().is_none());
        Ok(())
    }

    #[test]
    fn future_mtime_does_not_mask_writes_or_removals() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let skewed = dir.path().join("skewed");
        fs::File::create(&skewed)?.set_modified(SystemTime::now() + Duration::from_secs(3600))?;
        let report = dir.path().join("report");
        let file = fs::File::create(&report)?;
        let now = SystemTime::now();
        file.set_modified(now - Duration::from_secs(60))?;
        let _guard = watch(dir.path(), vec![dir.path().to_owned()], Duration::ZERO);
        let mut poller = Poller::start().unwrap();
        assert!(!poller.active(Instant::now()));
        fs::write(&report, "new report")?;
        file.set_modified(now - Duration::from_secs(30))?;
        assert!(poller.active(Instant::now()));
        fs::remove_file(skewed)?;
        assert!(poller.active(Instant::now()));
        assert!(!poller.active(Instant::now()));
        Ok(())
    }
}
