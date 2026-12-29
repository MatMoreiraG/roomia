use super::*;

impl ProjectView {
    pub(super) fn watch(root: PathBuf, file_cap: usize, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            let root = Arc::new(root);
            let git = cx
                .background_spawn({
                    let root = root.clone();
                    async move { GitFolder::find(&root).map(Arc::new) }
                })
                .await;
            let mut previous = None;
            loop {
                let Ok((dir, image, limits)) = this.read_with(cx, |view, _| {
                    let image = view.image.file().and(view.listing.file());
                    (
                        view.listing.dir().to_owned(),
                        image.map(|file| file.path().to_owned()),
                        view.limits,
                    )
                }) else {
                    break;
                };
                let (stamp, read, image) = cx
                    .background_spawn({
                        let root = root.clone();
                        let git = git.clone();
                        async move {
                            let image = image.map(|path| {
                                let now = project_file::load(&root, &path, limits).ok();
                                (path, now)
                            });
                            let stamp = FolderStamp::read(&root, &dir, git.as_deref());
                            let changed = previous.as_ref().is_none_or(|(old_dir, old_stamp)| {
                                stamp.changed_since(old_stamp, old_dir == &dir)
                            });
                            let read =
                                changed.then(|| ProjectRead::load(&root, git.as_deref(), file_cap));
                            ((dir, stamp), read, image)
                        }
                    })
                    .await;
                previous = (!read.as_ref().is_some_and(Result::is_err)).then_some(stamp);
                let Ok(every) = this.update(cx, |view, cx| {
                    if let Some((path, now)) = image {
                        view.image_checked(&path, now, cx);
                    }
                    if let Some(read) = read
                        && !matches!((&view.read, &read), (Some(Err(old)), Err(new)) if old == new)
                    {
                        if let Ok(read) = &read {
                            view.remember_scroll();
                            let scroll = view.listing.scroll();
                            let moved = view.listing.refresh(&read.index);
                            if moved || scroll != view.listing.scroll() {
                                view.scroll.scroll_to_item_strict(
                                    view.listing.scroll(),
                                    ScrollStrategy::Top,
                                );
                            }
                        }
                        view.read = Some(read);
                        view.select_preview(cx);
                        cx.notify();
                    }
                    view.every
                }) else {
                    break;
                };
                cx.background_executor().timer(every).await;
            }
        })
    }

    /// The poll's look at the open image file (`None`: it is gone). A new version is loaded in
    /// place of the old one; a removed file keeps its place, so it shows again when it is back.
    fn image_checked(&mut self, path: &str, now: Option<Loaded>, cx: &mut Context<Self>) {
        // Another file may have been opened while this one was read.
        if self.listing.file().map(OpenFile::path) != Some(path) || self.image.file().is_none() {
            return;
        }
        match now {
            Some(Loaded {
                open,
                image: Some(image),
                image_size,
                ..
            }) => {
                if self.image.file() == Some(&image) && !self.listing.removed() {
                    return;
                }
                self.image.set(Some(image));
                self.image_size = image_size;
                self.listing.file_changed(open);
            }
            _ => {
                if self.listing.removed() {
                    return;
                }
                self.image.release();
                self.listing.set_file_exists(false);
            }
        }
        cx.notify();
    }
}

// Cheap signals for the listing. An open image is checked on the same tick; refreshing an open
// text file will use the same active tab lifecycle.
struct FolderStamp {
    workspace: [Option<SystemTime>; 2],
    folder: [Option<SystemTime>; 2],
    git: [Option<SystemTime>; 4],
}

impl FolderStamp {
    fn read(root: &Path, dir: &str, git: Option<&GitFolder>) -> Self {
        let mtime = |path: &Path| fs::metadata(path).and_then(|meta| meta.modified()).ok();
        let folder_times = |path: &Path| [mtime(path), mtime(&path.join(".gitignore"))];
        let workspace = folder_times(root);
        let folder = if dir.is_empty() {
            workspace
        } else {
            folder_times(&root.join(dir))
        };
        let git = git.map_or([None; 4], |git| {
            let head = git.dir.join("HEAD");
            let head_time = mtime(&head);
            let ref_time = fs::read_to_string(head).ok().and_then(|head| {
                let reference = head.trim_end().strip_prefix("ref: refs/")?;
                mtime(&git.common.join("refs").join(reference))
            });
            [
                head_time,
                mtime(&git.dir.join("index")),
                mtime(&git.common.join("packed-refs")),
                ref_time,
            ]
        });
        Self {
            workspace,
            folder,
            git,
        }
    }

    fn changed_since(&self, previous: &Self, same_folder: bool) -> bool {
        // Navigation starts a new baseline for the shown folder's timestamps.
        self.workspace != previous.workspace
            || self.git != previous.git
            || (same_folder && self.folder != previous.folder)
    }
}

struct GitFolder {
    dir: PathBuf,
    common: PathBuf,
    prefix: String,
}

impl GitFolder {
    fn find(root: &Path) -> Option<Self> {
        let paths = git(
            root,
            &[
                "rev-parse",
                "--path-format=absolute",
                "--absolute-git-dir",
                "--git-common-dir",
                "--show-prefix",
            ],
        )
        .ok()?;
        let paths = String::from_utf8_lossy(&paths);
        let mut lines = paths.split('\n');
        Some(Self {
            dir: lines.next()?.into(),
            common: lines.next()?.into(),
            prefix: lines.next()?.to_owned(),
        })
    }
}

pub(super) struct ProjectRead {
    pub(super) index: PathIndex,
    pub(super) git_label: Option<String>,
    pub(super) took: Duration,
}

impl ProjectRead {
    fn load(root: &Path, repo: Option<&GitFolder>, cap: usize) -> Result<Self, String> {
        let start = Instant::now();
        if !root.is_dir() {
            return Err(words::workspace_unavailable().into());
        }
        let (index, git_label) = if let Some(repo) = repo {
            let paths = git(
                root,
                &[
                    "ls-files",
                    "-z",
                    "--cached",
                    "--others",
                    "--exclude-standard",
                ],
            )?;
            let status = git(
                root,
                &[
                    "status",
                    "--porcelain=v2",
                    "--branch",
                    "--untracked-files=all",
                    "-z",
                    "--",
                    ".",
                ],
            )?;
            let mut changes = project_tree::parse_status(&status);
            changes.retain_mut(|change| {
                let Some(path) = change.path.strip_prefix(&repo.prefix) else {
                    return false;
                };
                change.path = path.to_owned();
                true
            });
            // ls-files still lists a tracked file deleted in the working directory.
            let removed: HashSet<_> = changes
                .iter()
                .filter(|change| {
                    matches!(
                        change.change,
                        Change::Deleted | Change::Renamed | Change::Conflicted
                    )
                })
                .filter(|change| {
                    fs::symlink_metadata(root.join(&change.path))
                        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
                })
                .map(|change| change.path.as_str())
                .collect();
            let mut paths = project_tree::parse_ls_files(&paths);
            paths.retain(|path| !removed.contains(path.as_str()));
            let mut index = PathIndex::new(paths, cap);
            index.apply_status(&changes);
            (index, Some(git_label(&status, changes.len())))
        } else {
            (project_tree::walk_dir(root, cap), None)
        };
        Ok(Self {
            index,
            git_label,
            took: start.elapsed(),
        })
    }
}

pub(in crate::views) fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let output = roomia_platform::programs::git()
        .current_dir(root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["-c", "core.quotePath=false", "-c", "core.fsmonitor=false"])
        .args(args)
        .output()
        .map_err(|error| words::could_not_run_git(&error.to_string()))?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    }
}

fn git_label(status: &[u8], changes: usize) -> String {
    let mut branch = None;
    let mut oid = None;
    for record in status
        .split(|byte| *byte == 0)
        .take_while(|record| record.starts_with(b"#"))
    {
        if let Some(head) = record.strip_prefix(b"# branch.head ")
            && head != b"(detached)"
        {
            branch = Some(String::from_utf8_lossy(head));
        }
        if let Some(head) = record.strip_prefix(b"# branch.oid ")
            && let Some(short) = head
                .get(..7)
                .filter(|sha| sha.iter().all(u8::is_ascii_hexdigit))
        {
            oid = Some(String::from_utf8_lossy(short));
        }
    }
    let changed = (changes > 0).then(|| words::changed_count(changes));
    branch
        .iter()
        .map(|value| value.as_ref())
        .chain(oid.iter().map(|value| value.as_ref()))
        .chain(changed.as_deref())
        .collect::<Vec<_>>()
        .join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listing_stamp_uses_folder_times_only_for_the_same_folder() {
        let mut previous = FolderStamp {
            workspace: [None; 2],
            folder: [None; 2],
            git: [None; 4],
        };
        let stamp = FolderStamp {
            folder: [Some(SystemTime::UNIX_EPOCH), None],
            ..previous
        };
        assert!(!stamp.changed_since(&previous, false));
        assert!(stamp.changed_since(&previous, true));

        previous.workspace[1] = Some(SystemTime::UNIX_EPOCH);
        assert!(stamp.changed_since(&previous, false));
        previous.workspace = stamp.workspace;
        previous.git[0] = Some(SystemTime::UNIX_EPOCH);
        assert!(stamp.changed_since(&previous, false));
    }

    #[test]
    fn listing_uses_the_working_directory_and_workspace_relative_status() {
        let repo = tempfile::tempdir().unwrap();
        let workspace = repo.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        git(repo.path(), &["init", "--initial-branch=main"]).unwrap();
        for name in ["tracked.txt", "removed.txt", ".gitignore"] {
            fs::write(workspace.join(name), "ignored.txt\n").unwrap();
        }
        git(repo.path(), &["add", "workspace"]).unwrap();
        fs::remove_file(workspace.join("removed.txt")).unwrap();
        fs::write(workspace.join("new.txt"), "").unwrap();
        fs::write(workspace.join("ignored.txt"), "").unwrap();
        fs::write(repo.path().join("outside.txt"), "").unwrap();

        let git = GitFolder::find(&workspace).unwrap();
        let read = ProjectRead::load(&workspace, Some(&git), 10).unwrap();
        let rows = read.index.children("");
        let names: Vec<_> = rows.iter().map(|row| row.name.as_str()).collect();
        assert_eq!(names, [".gitignore", "new.txt", "tracked.txt"]);
        assert_eq!(read.index.change("new.txt"), Some(Change::Untracked));
        assert_eq!(read.index.change("tracked.txt"), Some(Change::Added));
        assert_eq!(read.git_label.as_deref(), Some("main · 4 changed"));

        let untracked = repo.path().join("untracked");
        fs::create_dir(&untracked).unwrap();
        fs::write(untracked.join("new.txt"), "").unwrap();
        let git = GitFolder::find(&untracked).unwrap();
        let read = ProjectRead::load(&untracked, Some(&git), 10).unwrap();
        assert_eq!(read.index.change("new.txt"), Some(Change::Untracked));
    }
}
