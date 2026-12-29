use super::*;

/// Build output directories at the workspace root that a job checkout does not get. A job
/// that builds in its checkout fills its own copy from cold.
const BUILD_DIRS: [&str; 6] = ["target", "node_modules", ".venv", "venv", "build", "dist"];
/// Entries walked per build directory before its size counts as a lower bound.
pub(super) const BUILD_SCAN_LIMIT: usize = 500_000;
/// Room file that records the first-checkout notice, so it is shown once per room.
const CHECKOUT_NOTICE: &str = ".worktree-notice";

/// Disk use of one job checkout, estimated from the workspace as it is now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CheckoutEstimate {
    /// Tracked files at HEAD, which every job checkout writes out again.
    pub files: u64,
    /// Their size in bytes. Git objects are shared with the project, so they add nothing.
    pub bytes: u64,
    /// Ignored build directories in the workspace and their disk use in bytes.
    pub build: Vec<(String, u64)>,
    /// A build directory exceeded the scan limit, so its size is a lower bound.
    pub partial: bool,
}

impl CheckoutEstimate {
    pub fn build_bytes(&self) -> u64 {
        self.build.iter().map(|(_, bytes)| bytes).sum()
    }

    /// One line for `roomia worktrees`.
    pub fn summary(&self) -> String {
        let mut line = format!(
            "Each job checkout: about {} in {} tracked files",
            human_bytes(self.bytes),
            self.files
        );
        if !self.build.is_empty() {
            line.push_str(&format!(
                ", plus up to {}{} of build output ({}) if the job builds",
                if self.partial { "at least " } else { "" },
                human_bytes(self.build_bytes()),
                self.build_names()
            ));
        }
        line + "."
    }

    /// Shown before a room's first job checkout.
    pub fn notice(&self) -> String {
        let mut text = format!(
            "Writing jobs get their own Git checkout under ~/.local/state/roomia/worktrees \
             ([workspace] worktrees = true). Each checkout writes out {} tracked files, about {}; \
             Git objects are shared with the project.",
            self.files,
            human_bytes(self.bytes)
        );
        if self.build.is_empty() {
            text.push_str(" Build output is not shared, so a job that builds starts cold.");
        } else {
            text.push_str(&format!(
                " Build output is not shared: {} in the project uses {}{} now, and a job that \
                 builds can add about that much until its checkout is removed. The merge \
                 queue's integration checkout keeps one more build.",
                self.build_names(),
                if self.partial { "at least " } else { "" },
                human_bytes(self.build_bytes())
            ));
        }
        text.push_str(
            " Set worktrees = false under [workspace] in room.toml to share the project \
             checkout under workspace locks instead.",
        );
        text
    }

    fn build_names(&self) -> String {
        let names: Vec<_> = self
            .build
            .iter()
            .map(|(name, _)| format!("{name}/"))
            .collect();
        names.join(", ")
    }
}

pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Estimates one job checkout of the room's workspace: the tracked files at HEAD and the
/// ignored build directories at its root.
pub fn checkout_estimate(room: &Room) -> Result<CheckoutEstimate> {
    let project = roomia_platform::fs::canonicalize(room.workspace())?;
    ensure_checkout_root(&project)?;
    let tree = worktree_git(
        &project,
        ["ls-tree", "-r", "-l", "-z", "--full-tree", "HEAD"],
    )?;
    let mut estimate = CheckoutEstimate::default();
    for entry in tree.stdout.split(|byte| *byte == 0) {
        let Some(tab) = entry.iter().position(|byte| *byte == b'\t') else {
            continue;
        };
        // "<mode> <type> <object> <size>"; submodules have "-" as their size.
        let fields = String::from_utf8_lossy(&entry[..tab]);
        if let Some(size) = fields
            .split_whitespace()
            .nth(3)
            .and_then(|size| size.parse::<u64>().ok())
        {
            estimate.files += 1;
            estimate.bytes += size;
        }
    }
    for name in BUILD_DIRS {
        let path = project.join(name);
        if !fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir()) {
            continue;
        }
        // `check-ignore` exits 1 when the path is not ignored, so it is part of the checkout.
        let ignored = git_command(&project)
            .args(["check-ignore", "--quiet", "--", name])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if !ignored {
            continue;
        }
        let (bytes, complete) = disk_use(&path, BUILD_SCAN_LIMIT);
        estimate.partial |= !complete;
        estimate.build.push((name.to_owned(), bytes));
    }
    Ok(estimate)
}

/// Allocated bytes under `root`, counting hard links once and never following symlinks.
/// Stops after `limit` entries and then reports `false`.
pub(super) fn disk_use(root: &Path, limit: usize) -> (u64, bool) {
    use roomia_platform::fs::{allocated_bytes, file_key, link_count};

    let mut total = 0;
    let mut seen = std::collections::HashSet::new();
    let mut pending = vec![root.to_owned()];
    let mut visited = 0;
    while let Some(path) = pending.pop() {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        visited += 1;
        if visited > limit {
            return (total, false);
        }
        if link_count(&meta) > 1 && !meta.is_dir() && !seen.insert(file_key(&meta)) {
            continue;
        }
        total += allocated_bytes(&meta);
        if meta.is_dir()
            && let Ok(entries) = fs::read_dir(&path)
        {
            pending.extend(entries.filter_map(|entry| Some(entry.ok()?.path())));
        }
    }
    (total, true)
}

/// The disk estimate to show before the room's first job checkout, once per room. Returns
/// `None` after it was shown, or when the workspace is not a Git checkout with a commit (the
/// call then falls back to the shared checkout and says so).
pub fn first_checkout_notice(room: &Room) -> Result<Option<String>> {
    let marker = room.path().join(CHECKOUT_NOTICE);
    if marker.try_exists()? {
        return Ok(None);
    }
    let Ok(estimate) = checkout_estimate(room) else {
        return Ok(None);
    };
    let notice = estimate.notice();
    atomic_write(&marker, notice.as_bytes())?;
    Ok(Some(notice))
}

/// Free space on the worktrees volume below which a call warns before a job starts (#232).
pub const LOW_DISK_BYTES: u64 = 10 * 1024 * 1024 * 1024;

/// `free` when it is low enough to warn about: known and below [`LOW_DISK_BYTES`].
pub fn low_disk(free: Option<u64>) -> Option<u64> {
    free.filter(|free| *free < LOW_DISK_BYTES)
}

/// Whether `ROOMIA_MIN_FREE_DISK=0` turned the low-space warnings off (the CLI test fixtures
/// run on a small tmpfs).
pub fn disk_warning_off() -> bool {
    std::env::var("ROOMIA_MIN_FREE_DISK").is_ok_and(|value| value.trim() == "0")
}

/// The warning for `free` bytes available on the worktrees volume: `None` when unknown or at
/// least [`LOW_DISK_BYTES`].
fn low_disk_warning(free: Option<u64>) -> Option<String> {
    let free = low_disk(free)?;
    Some(format!(
        "free space on the worktrees disk is {}; stopped jobs keep build folders (roomia worktrees --clean frees them)",
        human_bytes(free)
    ))
}

/// A warning when the worktrees volume is low on space; `None` when it is fine or unknown.
/// [`disk_warning_off`] turns it off.
pub fn disk_warning() -> Option<String> {
    if disk_warning_off() {
        return None;
    }
    // Creates nothing: a call that ends up on the shared checkout leaves no worktrees folder.
    // The volume is the one of the nearest folder that exists.
    let worktrees = state::base_path().ok()?.join("worktrees");
    let existing = worktrees.ancestors().find(|path| path.is_dir())?;
    low_disk_warning(roomia_platform::fs::available_space(existing))
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;

    #[cfg(unix)]
    #[test]
    fn checkout_estimate_counts_tracked_files_and_ignored_build_output() -> Result<()> {
        use std::os::unix::fs::MetadataExt;

        let (_dir, project) = worktree_project()?;
        fs::create_dir(project.join("src"))?;
        fs::write(project.join("src/lib.rs"), vec![b'x'; 5000])?;
        fs::write(project.join(".gitignore"), "/target/\n")?;
        worktree_git(&project, ["add", "."])?;
        worktree_git(&project, ["commit", "-qm", "files"])?;
        fs::create_dir_all(project.join("target/debug"))?;
        fs::write(project.join("target/debug/big"), vec![1u8; 300 * 1024])?;
        // Cargo hard-links outputs; a second name for the same file adds nothing.
        fs::hard_link(
            project.join("target/debug/big"),
            project.join("target/debug/link"),
        )?;
        // A tracked `build/` directory is part of the checkout, not build output.
        fs::create_dir(project.join("build"))?;
        fs::write(project.join("build/keep"), "tracked")?;
        worktree_git(&project, ["add", "build"])?;
        worktree_git(&project, ["commit", "-qm", "build dir"])?;
        // Untracked edits are not in a job checkout.
        fs::write(project.join("untracked"), vec![0u8; 10_000])?;
        let room = Room::init(&project)?;

        let estimate = checkout_estimate(&room)?;
        // seed (13 bytes), src/lib.rs, .gitignore and build/keep.
        assert_eq!(estimate.files, 4);
        assert_eq!(estimate.bytes, 13 + 5000 + 9 + 7);
        assert_eq!(estimate.build.len(), 1);
        let (name, bytes) = &estimate.build[0];
        assert_eq!(name, "target");
        let file = fs::metadata(project.join("target/debug/big"))?.blocks() * 512;
        assert!(*bytes >= file && *bytes < 2 * file, "{bytes} vs {file}");
        assert!(!estimate.partial);
        assert!(estimate.summary().contains("(target/) if the job builds"));
        let notice = estimate.notice();
        assert!(
            notice.contains("4 tracked files, about 4.9 KiB"),
            "{notice}"
        );
        assert!(notice.contains("worktrees = false"), "{notice}");

        // A walk over the limit reports a lower bound.
        let (_, complete) = disk_use(&project.join("target"), 2);
        assert!(!complete);
        Ok(())
    }

    #[test]
    fn low_disk_warning_shows_below_the_threshold_only() {
        let gib = 1024 * 1024 * 1024;
        let warning = low_disk_warning(Some(6 * gib + gib / 5)).unwrap();
        assert!(warning.starts_with("free space on the worktrees disk is 6.2 GiB;"));
        assert!(warning.contains("roomia worktrees --clean"));
        assert!(low_disk_warning(Some(LOW_DISK_BYTES - 1)).is_some());
        assert_eq!(low_disk_warning(Some(LOW_DISK_BYTES)), None);
        assert_eq!(low_disk_warning(Some(50 * gib)), None);
        assert_eq!(low_disk_warning(None), None);
    }

    #[test]
    fn first_checkout_notice_is_shown_once_and_only_for_git_checkouts() -> Result<()> {
        let (dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let notice = first_checkout_notice(&room)?.context("missing notice")?;
        assert!(notice.contains("1 tracked files"), "{notice}");
        assert!(notice.contains("a job that builds starts cold"), "{notice}");
        assert_eq!(
            fs::read_to_string(room.path().join(CHECKOUT_NOTICE))?,
            notice
        );
        assert_eq!(first_checkout_notice(&room)?, None);

        let plain = dir.path().join("plain");
        fs::create_dir(&plain)?;
        let room = Room::init(&plain)?;
        assert_eq!(first_checkout_notice(&room)?, None);
        assert!(!room.path().join(CHECKOUT_NOTICE).exists());
        Ok(())
    }

    #[test]
    fn human_bytes_uses_binary_units() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(1023), "1023 B");
        assert_eq!(human_bytes(1536), "1.5 KiB");
        assert_eq!(human_bytes(3_879_731), "3.7 MiB");
        assert_eq!(human_bytes(1_505_419_264), "1.4 GiB");
    }
}
