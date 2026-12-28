//! Build output of job checkouts (#232). A job checkout keeps the build folders its agent made
//! (a Cargo `target/` is often several GiB) only while the job may still return to its session
//! there: queued, working, in the gate, blocked, or failed and waiting for a retry. Once it
//! cannot ([`crate::jobs::Jobs::when_session_ended_or_old`]: landed, done, cancelled with no session,
//! or dismissed after ending), [`release`] deletes them. Sources, commits, saved work and the
//! job record stay. `roomia worktrees --clean` runs [`sweep`] over checkouts left by earlier
//! versions. Only this job's own checkout under the worktrees folder is touched, so the merge
//! queue's integration checkout (`<key>.integration`) keeps its build for later merges, up to
//! [`INTEGRATION_BUILD_CAP`] ([`prune_integration`]).
//! [`sweep`] also frees a job that ended blocked, failed or cancelled more than `[workspace]
//! build_retention_days` days ago (default 7, 0 is off) and is not queued or running; it goes
//! through the same [`release`] checks.
//!
//! Safety: the checkout must be the one derived from the room and the job id, inside the
//! worktrees folder, with no symlink on the way; symlinks are never followed; a folder is build
//! output only when it is named `target`, holds `CACHEDIR.TAG`, `.rustc_info.json` or a `debug`
//! or `release` folder, and Git tracks no file in it; nothing is deleted while a process works in
//! the checkout (Linux: its current folder is there) or holds a Cargo build lock in the folder.
//! The folders are moved under the jobs lock to `<job dir>/build-trash` (beside the checkout,
//! never inside it) and deleted after the lock is released. A failure is logged in the job's
//! merge log and on stderr, and never fails the caller.

use roomia_platform::fs::FileLock as _;
use std::{
    ffi::OsStr,
    fs::{self, File, TryLockError},
    io::{self, Write},
    path::{Path, PathBuf},
};

use anyhow::{Result, bail, ensure};
use chrono::{SecondsFormat, Utc};

use super::{BUILD_SCAN_LIMIT, Layout, OUTBOX, Worktree, disk_use, human_bytes, worktree_git};
use crate::{jobs::Jobs, room::Room, state};

/// Folder in the job's state directory, beside its checkout, where build folders wait to be
/// deleted once they are out of the checkout.
const TRASH: &str = "build-trash";
/// Directory entries the search for build folders walks before it stops.
const WALK_LIMIT: usize = 200_000;

/// What [`release`] did for one job.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Release {
    pub id: String,
    /// Build folders deleted, relative to the checkout, with the bytes they held.
    pub deleted: Vec<(PathBuf, u64)>,
    /// Why build output stayed: the job may still return, a process works there, Git tracks a
    /// file in it.
    pub kept: Option<String>,
    /// A failure; the build output (or part of it) is still on disk.
    pub error: Option<String>,
    /// Build folders were found, so `kept` is worth a log line.
    found: bool,
}

/// Deletes the build folders of job `id`'s checkout when the job can no longer return to its
/// session. Never fails: problems are logged and returned.
pub fn release(room: &Room, id: &str) -> Release {
    release_after(room, id, 0, Utc::now())
}

/// [`release`], which also frees a job that ended more than `retention_days` days before `now`
/// without being queued or running (`build_retention_days`; 0 is off). Same safety checks.
fn release_after(
    room: &Room,
    id: &str,
    retention_days: u32,
    now: chrono::DateTime<Utc>,
) -> Release {
    let mut release = Release {
        id: id.into(),
        ..Release::default()
    };
    if let Err(error) = release_into(room, id, retention_days, now, &mut release) {
        release.error = Some(format!("{error:#}"));
    }
    log(room, &release);
    release
}

/// [`release`] for a hook that has only the room folder. Never fails.
pub(crate) fn release_at(room: &Path, id: &str) {
    if let Ok(room) = Room::open(room) {
        release(&room, id);
    }
}

/// Runs [`release`] for every job checkout of this room in the worktrees folder (the one-time
/// sweep of `roomia worktrees --clean`). Jobs that may still return are left as they are,
/// except those whose record ended more than the room's `[workspace] build_retention_days`
/// ago (default 7, 0 is off) and are not queued or running.
pub fn sweep(room: &Room) -> Result<Vec<Release>> {
    let days = crate::call_policy::RoomPolicy::load(room.path())?.build_retention_days;
    sweep_after(room, days, Utc::now())
}

fn sweep_after(room: &Room, days: u32, now: chrono::DateTime<Utc>) -> Result<Vec<Release>> {
    let prefix = format!(
        "{}-",
        crate::registry::storage_key(&crate::registry::directory()?, room)?
    );
    let mut released = Vec::new();
    for dir in super::job_checkout_dirs(room)? {
        let Some(id) = dir
            .file_name()
            .and_then(OsStr::to_str)
            .and_then(|name| name.strip_prefix(&prefix))
        else {
            continue;
        };
        if valid_id(id) {
            released.push(release_after(room, id, days, now));
        }
    }
    Ok(released)
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn release_into(
    room: &Room,
    id: &str,
    retention_days: u32,
    now: chrono::DateTime<Utc>,
    release: &mut Release,
) -> Result<()> {
    ensure!(valid_id(id), "invalid job id {id:?}");
    // A job that kept no checkout (shared workspace, read-only role, already removed) has no
    // build output of its own. This lookup creates nothing and runs no Git.
    if super::job_checkout(room, id).is_none() {
        return Ok(());
    }
    let layout = Layout::new(room, id)?;
    let checkout = layout.path.clone();
    let job_dir = layout.job_dir().to_owned();
    let worktrees = state::directory("worktrees")?;
    ensure!(
        job_dir.parent() == Some(worktrees.as_path()),
        "the job checkout {} is not in the worktrees folder",
        checkout.display()
    );
    match fs::symlink_metadata(&job_dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => bail!("{} is not a directory", job_dir.display()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    }
    let mut failures = Vec::new();
    let moved = match fs::symlink_metadata(&checkout) {
        Ok(meta) if meta.is_dir() => {
            ensure!(
                roomia_platform::fs::canonicalize(&checkout)? == checkout,
                "the job checkout path {} was redirected",
                checkout.display()
            );
            let outcome =
                Jobs::new(room).when_session_ended_or_old(id, retention_days, now, || {
                    move_out(room, id, &checkout, &job_dir, release, &mut failures)
                })?;
            match outcome {
                Ok(moved) => moved,
                Err(reason) => {
                    release.kept = Some(reason);
                    return Ok(());
                }
            }
        }
        Ok(_) => bail!("the job checkout {} is not a directory", checkout.display()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error.into()),
    };
    // Delete outside the jobs lock: a large `target/` takes seconds.
    for (folder, trashed) in moved {
        let (bytes, _) = disk_use(&trashed, BUILD_SCAN_LIMIT);
        match fs::remove_dir_all(&trashed) {
            Ok(()) => release.deleted.push((folder, bytes)),
            Err(error) => failures.push(format!(
                "could not delete {} (moved from {}): {error}",
                trashed.display(),
                folder.display()
            )),
        }
    }
    // Folders a failed earlier attempt left in the trash.
    let trash = job_dir.join(TRASH);
    if fs::symlink_metadata(&trash).is_ok_and(|meta| meta.is_dir()) {
        for entry in fs::read_dir(&trash)?.flatten() {
            let path = entry.path();
            let result = if entry.file_type()?.is_dir() {
                fs::remove_dir_all(&path)
            } else {
                fs::remove_file(&path)
            };
            if let Err(error) = result {
                failures.push(format!("could not delete {}: {error}", path.display()));
            }
        }
        let _ = fs::remove_dir(&trash);
    }
    if !failures.is_empty() {
        bail!("{}", failures.join("; "));
    }
    Ok(())
}

/// Under the jobs lock: finds the checkout's build folders, checks that nothing works in them
/// and that Git tracks none of their files, and moves them to the job's trash folder. Returns
/// each moved folder (relative to the checkout) with its place in the trash; a folder that
/// could not be moved goes into `failures`.
fn move_out(
    room: &Room,
    id: &str,
    checkout: &Path,
    job_dir: &Path,
    release: &mut Release,
    failures: &mut Vec<String>,
) -> Result<Vec<(PathBuf, PathBuf)>> {
    let folders = build_folders(checkout);
    if folders.is_empty() {
        return Ok(Vec::new());
    }
    release.found = true;
    if let Some(reason) = busy(checkout, &folders) {
        release.kept = Some(reason);
        return Ok(Vec::new());
    }
    // Git runs in the checkout only after the same tamper checks as a merge.
    let worktree = Worktree::load(room, id)?;
    ensure!(
        worktree.path == checkout,
        "the worktree record names another checkout"
    );
    worktree.verify_admin()?;
    let trash = job_dir.join(TRASH);
    match fs::symlink_metadata(&trash) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => bail!("{} is not a directory", trash.display()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => fs::create_dir(&trash)?,
        Err(error) => return Err(error.into()),
    }
    let mut moved = Vec::new();
    let mut tracked = Vec::new();
    for (index, folder) in folders.into_iter().enumerate() {
        let files = worktree_git(
            checkout,
            [
                OsStr::new("--literal-pathspecs"),
                OsStr::new("ls-files"),
                OsStr::new("-z"),
                OsStr::new("--"),
                folder.as_os_str(),
            ],
        )?;
        if !files.stdout.is_empty() {
            tracked.push(
                String::from_utf8_lossy(&roomia_platform::fs::git_path_bytes(&folder)).into_owned(),
            );
            continue;
        }
        let name = folder.to_string_lossy().replace(['/', '\\'], "%");
        let stamp = Utc::now().timestamp_nanos_opt().unwrap_or_default();
        let to = trash.join(format!("{stamp}-{index}-{name}"));
        match fs::rename(checkout.join(&folder), &to) {
            Ok(()) => moved.push((folder, to)),
            Err(error) => failures.push(format!(
                "could not move {} out of the checkout: {error}",
                folder.display()
            )),
        }
    }
    if !tracked.is_empty() {
        release.kept = Some(format!(
            "Git tracks files in {}, so they are not build output",
            tracked.join(", ")
        ));
    }
    Ok(moved)
}

/// Build folders in the checkout, relative to it: real folders named `target` that look like
/// Cargo output. Symlinks are never followed, `.git` and the outbox are skipped, and a build
/// folder is not searched further.
fn build_folders(checkout: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![PathBuf::new()];
    let mut walked = 0;
    while let Some(relative) = pending.pop() {
        let Ok(entries) = fs::read_dir(checkout.join(&relative)) else {
            continue;
        };
        for entry in entries.flatten() {
            walked += 1;
            if walked > WALK_LIMIT {
                return found;
            }
            // `DirEntry::file_type` does not follow symlinks, so a link is never a folder here.
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let name = entry.file_name();
            if name == ".git" || name == "node_modules" || name == OUTBOX {
                continue;
            }
            let path = relative.join(&name);
            if name == "target" && is_build_output(&checkout.join(&path)) {
                found.push(path);
            } else {
                pending.push(path);
            }
        }
    }
    found.sort();
    found
}

/// A `target` folder Cargo made: its cache tag, its compiler info file, or a profile folder.
fn is_build_output(folder: &Path) -> bool {
    let is = |name: &str, dir: bool| {
        fs::symlink_metadata(folder.join(name))
            .is_ok_and(|meta| if dir { meta.is_dir() } else { meta.is_file() })
    };
    is("CACHEDIR.TAG", false)
        || is(".rustc_info.json", false)
        || is("debug", true)
        || is("release", true)
}

/// Why the build folders must stay for now: a process works in the checkout, or a build holds
/// a Cargo lock in one of them.
fn busy(checkout: &Path, folders: &[PathBuf]) -> Option<String> {
    if let Some(pid) = process_inside(checkout) {
        return Some(format!(
            "process {pid} still works in {}",
            checkout.display()
        ));
    }
    folders
        .iter()
        .find(|folder| build_lock_held(&checkout.join(folder)))
        .map(|folder| format!("a build still holds a Cargo lock in {}", folder.display()))
}

/// A process whose current folder is inside `checkout`.
#[cfg(target_os = "linux")]
fn process_inside(checkout: &Path) -> Option<u32> {
    fs::read_dir("/proc").ok()?.flatten().find_map(|entry| {
        let pid = entry.file_name().to_str()?.parse::<u32>().ok()?;
        let cwd = fs::read_link(entry.path().join("cwd")).ok()?;
        cwd.starts_with(checkout).then_some(pid)
    })
}

/// Other platforms cannot list processes by folder; the job state and the Cargo locks decide.
#[cfg(not(target_os = "linux"))]
fn process_inside(_checkout: &Path) -> Option<u32> {
    None
}

/// Cargo holds `.cargo-lock` in each profile folder (`target/debug`, `target/<triple>/...`)
/// while it builds.
fn build_lock_held(target: &Path) -> bool {
    let held = |lock: PathBuf| {
        fs::symlink_metadata(&lock).is_ok_and(|meta| meta.is_file())
            && File::open(&lock)
                .is_ok_and(|file| matches!(file.try_lock_file(), Err(TryLockError::WouldBlock)))
    };
    let Ok(entries) = fs::read_dir(target) else {
        return false;
    };
    entries.flatten().any(|entry| {
        entry.file_type().is_ok_and(|kind| kind.is_dir())
            && (held(entry.path().join(".cargo-lock"))
                || fs::read_dir(entry.path())
                    .into_iter()
                    .flatten()
                    .flatten()
                    .any(|inner| {
                        inner.file_type().is_ok_and(|kind| kind.is_dir())
                            && held(inner.path().join(".cargo-lock"))
                    }))
    })
}

/// Most the integration checkout's build folders may hold before [`prune_integration`] frees
/// them (#339).
pub(crate) const INTEGRATION_BUILD_CAP: u64 = 30 * 1024 * 1024 * 1024;

/// Keeps the build folders of the integration checkout under `cap` bytes: over it, their
/// `incremental` folders go first, and the whole folders when that is not enough. The caller
/// holds the checkout's lock, so no gate builds there; a process or Cargo lock left there also
/// keeps everything. `tracked` says whether Git tracks files in a folder, which keeps it.
/// Folders are moved to `trash` before they are deleted, so a build never sees half of one.
/// Returns the lines for the merge log; never fails.
pub(super) fn prune_integration(
    checkout: &Path,
    trash: &Path,
    cap: u64,
    tracked: impl Fn(&Path) -> Result<bool>,
) -> Vec<String> {
    let mut lines = Vec::new();
    // What an earlier attempt could not delete.
    empty_trash(trash, &mut lines);
    let mut folders = build_folders(checkout);
    // A folder Git cannot be asked about stays.
    folders.retain(|folder| matches!(tracked(folder), Ok(false)));
    // A folder too large to measure in full counts as over the cap.
    let size = |folders: &[PathBuf]| {
        folders.iter().fold((0_u64, true), |(total, complete), at| {
            let (bytes, all) = disk_use(&checkout.join(at), BUILD_SCAN_LIMIT);
            (total.saturating_add(bytes), complete && all)
        })
    };
    let over = |(bytes, complete): (u64, bool)| bytes > cap || !complete;
    let before = size(&folders);
    if !over(before) {
        return lines;
    }
    if let Some(reason) = busy(checkout, &folders) {
        lines.push(format!("build cache: kept: {reason}"));
        return lines;
    }
    let incremental: Vec<_> = folders
        .iter()
        .flat_map(|folder| incremental_folders(checkout, folder))
        .collect();
    discard(checkout, &incremental, trash, &mut lines);
    if over(size(&folders)) {
        discard(checkout, &folders, trash, &mut lines);
    }
    lines.push(format!(
        "build cache: pruned the integration checkout from {} to {} (limit {})",
        human_bytes(before.0),
        human_bytes(size(&folders).0),
        human_bytes(cap)
    ));
    lines
}

/// The `incremental` folders of `target`: `<profile>/incremental` and
/// `<triple>/<profile>/incremental`. Symlinks are not followed.
fn incremental_folders(checkout: &Path, target: &Path) -> Vec<PathBuf> {
    let subfolders = |relative: &Path| -> Vec<PathBuf> {
        fs::read_dir(checkout.join(relative))
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .map(|entry| relative.join(entry.file_name()))
            .collect()
    };
    let outer = subfolders(target);
    let inner: Vec<_> = outer.iter().flat_map(|folder| subfolders(folder)).collect();
    outer
        .into_iter()
        .chain(inner)
        .flat_map(|profile| subfolders(&profile))
        .filter(|folder| folder.file_name() == Some(OsStr::new("incremental")))
        .collect()
}

/// Moves `folders` of the checkout into `trash` and deletes them there.
fn discard(checkout: &Path, folders: &[PathBuf], trash: &Path, lines: &mut Vec<String>) {
    if folders.is_empty() {
        return;
    }
    if let Err(error) = fs::create_dir_all(trash) {
        lines.push(format!("build cache: could not delete: {error}"));
        return;
    }
    let stamp = Utc::now().timestamp_nanos_opt().unwrap_or_default();
    for (index, folder) in folders.iter().enumerate() {
        let to = trash.join(format!("{stamp}-{index}"));
        if let Err(error) = fs::rename(checkout.join(folder), to) {
            lines.push(format!(
                "build cache: could not move {} out of the checkout: {error}",
                folder.display()
            ));
        }
    }
    empty_trash(trash, lines);
}

fn empty_trash(trash: &Path, lines: &mut Vec<String>) {
    if fs::symlink_metadata(trash).is_ok_and(|meta| meta.is_dir())
        && let Err(error) = fs::remove_dir_all(trash)
    {
        lines.push(format!(
            "build cache: could not delete {}: {error}",
            trash.display()
        ));
    }
}

/// Appends what happened to the job's merge log, and a failure to stderr too. Quiet when the
/// job simply may still return or had no build output.
fn log(room: &Room, release: &Release) {
    let mut lines = Vec::new();
    for (folder, bytes) in &release.deleted {
        lines.push(format!(
            "build cache: deleted {} ({})",
            folder.display(),
            human_bytes(*bytes)
        ));
    }
    if release.found
        && let Some(reason) = &release.kept
    {
        lines.push(format!("build cache: kept: {reason}"));
    }
    if let Some(error) = &release.error {
        eprintln!(
            "warning: could not delete the build output of job {}: {error}",
            release.id
        );
        lines.push(format!("build cache: could not delete: {error}"));
    }
    if lines.is_empty() || !valid_id(&release.id) {
        return;
    }
    let stamp = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
    let path = room
        .path()
        .join("jobs")
        .join(format!("{}.merge.log", release.id));
    let _ = (|| -> io::Result<()> {
        let mut file = roomia_platform::fs::open_private_append(&path, true)?;
        for line in lines {
            writeln!(file, "{stamp} {line}")?;
        }
        Ok(())
    })();
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::adapter::Config;

    fn project() -> Result<(tempfile::TempDir, Room)> {
        let dir = tempfile::tempdir()?;
        let project = roomia_platform::fs::canonicalize(dir.path())?.join("project");
        fs::create_dir(&project)?;
        worktree_git(&project, ["init", "-q", "-b", "main"])?;
        fs::write(project.join(".gitignore"), "target/\n")?;
        fs::write(project.join("seed"), "seed")?;
        // A tracked folder that looks like build output.
        fs::create_dir_all(project.join("fixtures/target/debug"))?;
        fs::write(project.join("fixtures/target/debug/keep"), "tracked")?;
        worktree_git(&project, ["add", "."])?;
        worktree_git(&project, ["add", "-f", "fixtures/target/debug/keep"])?;
        worktree_git(&project, ["commit", "-q", "-m", "base"])?;
        let room = Room::init(&project)?;
        Ok((dir, room))
    }

    /// A job with a kept checkout; `merge` is the merge state it ends with, if any.
    fn job(room: &Room, merge: Option<&str>) -> Result<Worktree> {
        let jobs = Jobs::new(room);
        jobs.run_sync(
            "codex",
            &Config::default(),
            "edit",
            |id| {
                let worktree = Worktree::create(room, id)?;
                if let Some(state) = merge {
                    jobs.enter_merge(id)?;
                    jobs.record_merge(id, json!({"state": state}))?;
                    jobs.finish_merge(id, state == "accepted", None)?;
                }
                Ok(worktree)
            },
            |_| json!({"text": "reply"}),
        )
    }

    /// Cargo-like output at `folder` (relative to `root`).
    fn build(root: &Path, folder: &str) -> Result<PathBuf> {
        let target = root.join(folder);
        fs::create_dir_all(target.join("debug/deps"))?;
        fs::write(
            target.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55",
        )?;
        fs::write(target.join("debug/deps/libbig.rlib"), vec![7u8; 64 * 1024])?;
        Ok(target)
    }

    fn deleted(release: &Release) -> Vec<String> {
        release
            .deleted
            .iter()
            .map(|(folder, _)| folder.display().to_string().replace('\\', "/"))
            .collect()
    }

    fn merge_log(room: &Room, id: &str) -> String {
        fs::read_to_string(room.path().join("jobs").join(format!("{id}.merge.log")))
            .unwrap_or_default()
    }

    #[test]
    fn a_landed_job_loses_only_its_build_folders() -> Result<()> {
        let (_dir, room) = project()?;
        let job = job(&room, Some("accepted"))?;
        fs::write(job.path.join("work.rs"), "fn work() {}")?;
        build(&job.path, "target")?;
        build(&job.path, "crates/a/target")?;
        // Named `target` but not build output.
        fs::create_dir_all(job.path.join("docs/target"))?;
        fs::write(job.path.join("docs/target/notes.md"), "notes")?;
        // Another build folder name is left alone.
        fs::create_dir_all(job.path.join("node_modules/x/target/debug"))?;

        let release = release(&room, job.id());
        assert_eq!(release.error, None, "{release:?}");
        assert_eq!(deleted(&release), ["crates/a/target", "target"]);
        assert!(release.deleted.iter().all(|(_, bytes)| *bytes >= 64 * 1024));
        assert!(!job.path.join("target").exists());
        assert!(!job.path.join("crates/a/target").exists());
        assert!(job.path.join("crates/a").is_dir());
        assert_eq!(
            fs::read_to_string(job.path.join("work.rs"))?,
            "fn work() {}"
        );
        assert!(job.path.join("docs/target/notes.md").is_file());
        assert!(job.path.join("node_modules/x/target/debug").is_dir());
        // Git tracks a file there, so it is not build output.
        assert_eq!(
            fs::read_to_string(job.path.join("fixtures/target/debug/keep"))?,
            "tracked"
        );
        assert!(
            release
                .kept
                .as_deref()
                .unwrap_or_default()
                .contains("fixtures/target")
        );
        assert!(
            room.path()
                .join("jobs")
                .join(format!("{}.json", job.id()))
                .is_file()
        );
        assert!(Worktree::load(&room, job.id()).is_ok());
        assert!(!job.path.parent().unwrap().join(TRASH).exists());
        assert!(merge_log(&room, job.id()).contains("build cache: deleted target"));
        Ok(())
    }

    #[test]
    fn a_job_that_may_return_keeps_its_build_output_until_dismissed() -> Result<()> {
        let (_dir, room) = project()?;
        let job = job(&room, Some("blocked"))?;
        let target = build(&job.path, "target")?;

        let kept = release(&room, job.id());
        assert!(kept.deleted.is_empty(), "{kept:?}");
        assert!(
            kept.kept.as_deref().unwrap_or_default().contains("blocked"),
            "{kept:?}"
        );
        assert!(target.join("debug/deps/libbig.rlib").is_file());
        // Nothing to report while the job may return.
        assert!(!merge_log(&room, job.id()).contains("build cache"));

        // Dismissing the ended job releases it through the dismiss hook.
        Jobs::new(&room).dismiss(&format!("id {}", job.id()))?;
        assert!(!target.exists());
        assert!(job.path.join("seed").is_file());
        Ok(())
    }

    #[test]
    fn a_blocked_job_ended_long_ago_is_released_after_the_retention_days() -> Result<()> {
        let (_dir, room) = project()?;
        let job = job(&room, Some("blocked"))?;
        let target = build(&job.path, "target")?;
        let now = Utc::now();
        let days = |n: i64| now + chrono::Duration::days(n);

        // Ended 2 days ago: kept. Retention off: kept however old.
        let young = release_after(&room, job.id(), 7, days(2));
        assert!(
            young.deleted.is_empty() && young.error.is_none(),
            "{young:?}"
        );
        let off = release_after(&room, job.id(), 0, days(400));
        assert!(off.deleted.is_empty() && off.error.is_none(), "{off:?}");
        assert!(target.join("debug/deps/libbig.rlib").is_file());

        // Ended 8 days ago with the default: released, sources stay.
        let old = release_after(&room, job.id(), 7, days(8));
        assert_eq!(old.error, None, "{old:?}");
        assert_eq!(deleted(&old), ["target"]);
        assert!(!target.exists());
        assert!(job.path.join("seed").is_file());
        Ok(())
    }

    #[test]
    fn sweep_applies_the_room_retention_and_never_frees_a_running_job() -> Result<()> {
        let (_dir, room) = project()?;
        let job = job(&room, Some("blocked"))?;
        let target = build(&job.path, "target")?;
        let later = Utc::now() + chrono::Duration::days(8);
        sweep_after(&room, 0, later)?;
        assert!(target.exists());
        let released = sweep_after(&room, 7, later)?;
        assert!(
            released
                .iter()
                .any(|r| r.id == job.id() && !r.deleted.is_empty())
        );
        assert!(!target.exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_never_followed() -> Result<()> {
        use std::os::unix::fs::symlink;

        let (dir, room) = project()?;
        let job = job(&room, Some("accepted"))?;
        let outside = dir.path().join("outside");
        let precious = build(&outside, "target")?;
        fs::create_dir_all(outside.join("keep"))?;
        fs::write(outside.join("keep/file"), "keep")?;
        // A link named like a build folder and a link to a folder holding one.
        symlink(&precious, job.path.join("target"))?;
        symlink(&outside, job.path.join("linked"))?;
        // A real build folder holding a link out of the checkout.
        let real = build(&job.path, "crates/b/target")?;
        symlink(outside.join("keep"), real.join("debug/escape"))?;

        let release = release(&room, job.id());
        assert_eq!(release.error, None, "{release:?}");
        assert_eq!(deleted(&release), ["crates/b/target"]);
        assert!(fs::symlink_metadata(job.path.join("target"))?.is_symlink());
        assert!(precious.join("debug/deps/libbig.rlib").is_file());
        assert_eq!(fs::read_to_string(outside.join("keep/file"))?, "keep");
        Ok(())
    }

    #[test]
    fn only_the_jobs_own_checkout_is_touched() -> Result<()> {
        let (_dir, room) = project()?;
        let landed = job(&room, Some("accepted"))?;
        let blocked = job(&room, Some("blocked"))?;
        build(&landed.path, "target")?;
        let other = build(&blocked.path, "target")?;
        let integration = {
            let checkout = super::super::integration_checkout(&room)?;
            build(checkout.path(), "target")?
        };

        assert_eq!(deleted(&release(&room, landed.id())), ["target"]);
        let swept = sweep(&room)?;
        assert!(
            swept.iter().all(|release| release.deleted.is_empty()),
            "{swept:?}"
        );
        assert!(other.join("debug/deps/libbig.rlib").is_file());
        assert!(integration.join("debug/deps/libbig.rlib").is_file());
        // An id that leaves the job's folder is refused.
        assert!(release(&room, "../x").error.is_some());
        Ok(())
    }

    #[test]
    fn the_integration_build_is_pruned_only_over_its_cap_and_never_while_locked() -> Result<()> {
        let (_dir, room) = project()?;
        let head = worktree_git(&room.workspace(), ["rev-parse", "HEAD"])?;
        let checkout = super::super::integration_checkout(&room)?;
        checkout.checkout(String::from_utf8(head.stdout)?.trim())?;
        let target = build(checkout.path(), "target")?;
        let incremental = [
            target.join("debug/incremental"),
            target.join("x86_64-unknown-linux-gnu/release/incremental"),
        ];
        for folder in &incremental {
            fs::create_dir_all(folder)?;
            fs::write(folder.join("state"), vec![7u8; 1024 * 1024])?;
        }
        let library = target.join("debug/deps/libbig.rlib");

        assert!(checkout.prune_build(u64::MAX).is_empty());
        assert!(incremental.iter().all(|folder| folder.is_dir()));

        // Dropping the incremental state is enough.
        let lines = checkout.prune_build(1024 * 1024);
        assert!(
            lines.iter().any(|line| line.contains("pruned")),
            "{lines:?}"
        );
        assert!(incremental.iter().all(|folder| !folder.exists()));
        assert!(library.is_file());

        // Not enough: the whole folder goes. Tracked files stay.
        checkout.prune_build(0);
        assert!(!target.exists());
        assert!(checkout.path().join("fixtures/target/debug/keep").is_file());

        // A build that holds its Cargo lock keeps everything.
        build(checkout.path(), "target")?;
        let lock = File::create(target.join("debug/.cargo-lock"))?;
        lock.lock_file()?;
        let lines = checkout.prune_build(0);
        assert!(
            lines.iter().any(|line| line.contains("Cargo lock")),
            "{lines:?}"
        );
        assert!(library.is_file());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn nothing_is_deleted_while_a_process_of_the_job_is_alive() -> Result<()> {
        let (_dir, room) = project()?;
        let job = job(&room, Some("accepted"))?;
        let target = build(&job.path, "target")?;

        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .current_dir(&job.path)
            .spawn()?;
        let kept = release(&room, job.id());
        child.kill()?;
        child.wait()?;
        assert!(kept.deleted.is_empty(), "{kept:?}");
        assert!(
            kept.kept.as_deref().unwrap_or_default().contains("process"),
            "{kept:?}"
        );
        assert!(merge_log(&room, job.id()).contains("build cache: kept"));

        // A build lock held by a process working elsewhere also keeps it.
        let lock = File::create(target.join("debug/.cargo-lock"))?;
        lock.lock_file()?;
        let kept = release(&room, job.id());
        assert!(
            kept.kept
                .as_deref()
                .unwrap_or_default()
                .contains("Cargo lock"),
            "{kept:?}"
        );
        assert!(target.is_dir());
        drop(lock);

        // Other tests fork this process; a forked child keeps the lock until it exits.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let released = loop {
            let released = release(&room, job.id());
            if !released.deleted.is_empty() || std::time::Instant::now() > deadline {
                break released;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        };
        assert_eq!(deleted(&released), ["target"], "{released:?}");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_failed_deletion_is_logged_and_retried() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let (_dir, room) = project()?;
        let job = job(&room, Some("accepted"))?;
        let target = build(&job.path, "target")?;
        let deps = target.join("debug/deps");
        fs::set_permissions(&deps, fs::Permissions::from_mode(0o555))?;
        if File::create(deps.join("probe")).is_ok() {
            // Permissions do not bind this user (root); nothing would fail.
            return Ok(());
        }

        let failed = release(&room, job.id());
        assert!(failed.error.is_some(), "{failed:?}");
        assert!(merge_log(&room, job.id()).contains("build cache: could not delete"));
        // The folder already left the checkout; it waits in the job's trash.
        assert!(!target.exists());
        let trash = job.path.parent().unwrap().join(TRASH);
        for entry in fs::read_dir(&trash)? {
            let deps = entry?.path().join("debug/deps");
            fs::set_permissions(deps, fs::Permissions::from_mode(0o755))?;
        }

        let retried = release(&room, job.id());
        assert_eq!(retried.error, None, "{retried:?}");
        assert!(!trash.exists());
        Ok(())
    }

    #[test]
    fn the_sweep_releases_finished_jobs_left_by_earlier_versions() -> Result<()> {
        let (_dir, room) = project()?;
        let landed = job(&room, Some("accepted"))?;
        let blocked = job(&room, Some("blocked"))?;
        let cancelled = job(&room, Some("blocked"))?;
        let orphan = Worktree::create(&room, "orphan")?;
        for worktree in [&landed, &blocked, &cancelled, &orphan] {
            build(&worktree.path, "target")?;
        }
        // A cancelled job with no session to resume, as `cancel` leaves it.
        let record = room
            .path()
            .join("jobs")
            .join(format!("{}.json", cancelled.id()));
        let mut value: serde_json::Value = serde_json::from_slice(&fs::read(&record)?)?;
        value["status"] = "failed".into();
        value["error"] = "cancelled".into();
        value["merge"] = serde_json::Value::Null;
        value["session"] = serde_json::Value::Null;
        fs::write(&record, serde_json::to_vec(&value)?)?;

        let mut swept: Vec<_> = sweep(&room)?
            .into_iter()
            .filter(|release| !release.deleted.is_empty())
            .map(|release| release.id)
            .collect();
        swept.sort();
        let mut expected = vec![
            landed.id().to_owned(),
            cancelled.id().to_owned(),
            "orphan".to_owned(),
        ];
        expected.sort();
        assert_eq!(swept, expected);
        assert!(blocked.path.join("target/debug").is_dir());
        Ok(())
    }
}
