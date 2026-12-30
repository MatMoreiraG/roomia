use super::*;
use roomia_core::attribution::{self, Ancestry, CommitFacts, FactsSource};
use std::{
    io::{BufRead, BufReader},
    process::Stdio,
};

impl ProjectView {
    /// Polls live repository metadata independently of the active Project sub-tab, tagging every
    /// read with `ProjectRepoState`'s request generation so stale results are dropped.
    pub(super) fn watch_repo(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                let Ok(request) = this.update(cx, |view, _| view.repo.begin_refresh()) else {
                    break;
                };
                let Some(request) = request else {
                    break;
                };
                let workspace = request.workspace().to_path_buf();
                let result = cx
                    .background_spawn(async move {
                        if !workspace.is_dir() {
                            return Err(words::workspace_unavailable().to_owned());
                        }
                        roomia_core::project_git::repo_state(&workspace)
                            .map_err(|error| error.to_string())
                    })
                    .await;
                let Ok(every) = this.update(cx, |view, cx| {
                    let outcome = view.repo.apply_result(&request, result);
                    if outcome.changed() {
                        view.ci.sync(&view.repo, view.sub == ProjectSub::Ci, cx);
                        let root = match &view.source {
                            ProjectSource::Workspace(root) => Some(root.as_path()),
                            _ => None,
                        };
                        view.issues
                            .sync(root, &view.repo, view.sub == ProjectSub::Issues, cx);
                        view.prs
                            .sync(root, &view.repo, view.sub == ProjectSub::Prs, cx);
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
                let Ok((dirs, image, limits)) = this.read_with(cx, |view, _| {
                    let image = view.image.file().and(view.listing.file());
                    (
                        view.listing
                            .open_dirs()
                            .map(str::to_owned)
                            .collect::<Vec<_>>(),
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
                            let stamp = FolderStamp::read(&root, &dirs, git.as_deref());
                            let changed = previous
                                .as_ref()
                                .is_none_or(|previous| stamp.changed_since(previous));
                            let read =
                                changed.then(|| ProjectRead::load(&root, git.as_deref(), file_cap));
                            (stamp, read, image)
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
                            view.listing.refresh(&read.index);
                            if scroll != view.listing.scroll() {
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
    /// The folders shown open.
    folders: HashMap<String, [Option<SystemTime>; 2]>,
    git: [Option<SystemTime>; 4],
}

impl FolderStamp {
    fn read(root: &Path, dirs: &[String], git: Option<&GitFolder>) -> Self {
        let mtime = |path: &Path| fs::metadata(path).and_then(|meta| meta.modified()).ok();
        let folder_times = |path: &Path| [mtime(path), mtime(&path.join(".gitignore"))];
        let workspace = folder_times(root);
        let folders = dirs
            .iter()
            .map(|dir| (dir.clone(), folder_times(&root.join(dir))))
            .collect();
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
            folders,
            git,
        }
    }

    fn changed_since(&self, previous: &Self) -> bool {
        // Opening a folder starts a new baseline for its timestamps.
        self.workspace != previous.workspace
            || self.git != previous.git
            || self.folders.iter().any(|(dir, times)| {
                previous
                    .folders
                    .get(dir)
                    .is_some_and(|previous| previous != times)
            })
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
    pub(super) index: Arc<PathIndex>,
    head: Option<String>,
    pub(super) took: Duration,
}

impl ProjectRead {
    fn load(root: &Path, repo: Option<&GitFolder>, cap: usize) -> Result<Self, String> {
        let start = Instant::now();
        if !root.is_dir() {
            return Err(words::workspace_unavailable().into());
        }
        let mut head = None;
        let index = if let Some(repo) = repo {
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
            head = status
                .split(|b| *b == 0)
                .take_while(|line| line.starts_with(b"#"))
                .find_map(|line| line.strip_prefix(b"# branch.oid "))
                .filter(|oid| !oid.is_empty() && oid.iter().all(u8::is_ascii_hexdigit))
                .map(|oid| String::from_utf8_lossy(oid).into_owned());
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
            index
        } else {
            project_tree::walk_dir(root, cap)
        };
        Ok(Self {
            index: Arc::new(index),
            head,
            took: start.elapsed(),
        })
    }
}

pub(in crate::views) fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let output = git_command(root)
        .args(args)
        .output()
        .map_err(|error| words::could_not_run_git(&error.to_string()))?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    }
}

fn git_command(root: &Path) -> std::process::Command {
    let mut command = roomia_platform::programs::git();
    command
        .current_dir(root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["-c", "core.quotePath=false", "-c", "core.fsmonitor=false"]);
    command
}

// Owned by one workspace and room. Replacing the cache also cancels publication
// from the previous HEAD. Only one folder walk runs at a time.
#[derive(Default)]
pub(super) struct History {
    head: String,
    folders: HashMap<String, FolderHistory>,
    loading: Option<Task<()>>,
}

type FolderHistory = HashMap<String, Arc<LastCommit>>;

pub(super) struct LastCommit {
    pub subject: String,
    #[allow(dead_code)]
    // Preserved alongside the resolved task title for detail/tooltip views (F32).
    pub original_subject: String,
    pub author: String,
    pub agent: Option<String>,
    pub time: DateTime<Utc>,
}

impl History {
    pub(super) fn get(&self, dir: &str, name: &str) -> Option<&LastCommit> {
        self.folders.get(dir)?.get(name).map(Arc::as_ref)
    }
}

impl ProjectView {
    pub(super) fn load_history(&mut self, cx: &mut Context<Self>) {
        let (ProjectSource::Workspace(root), Some(Ok(read))) = (&self.source, &self.read) else {
            return;
        };
        let Some(head) = &read.head else {
            self.history = History::default();
            return;
        };
        if self.history.head != *head {
            self.history = History {
                head: head.clone(),
                ..Default::default()
            };
        }
        if self.history.loading.is_some() {
            return;
        }
        // Only the folders of the rows on screen, one walk at a time.
        let (top, page) = {
            let scroll = self.scroll.0.borrow();
            let row = px(self.list_row_height());
            let top = -scroll.base_handle.offset().y / row;
            let page = scroll.base_handle.bounds().size.height / row;
            (top.max(0.) as usize, page.max(0.) as usize)
        };
        let Some(dir) = self
            .listing
            .rows()
            .iter()
            .skip(top)
            .take(page + 2)
            .map(|row| parent_dir(&row.child.path))
            .find(|dir| !self.history.folders.contains_key(*dir))
        else {
            return;
        };
        let dir = dir.to_owned();
        let room = self.room_dir(root);
        let root = root.clone();
        let head = head.clone();
        let index = read.index.clone();
        self.history.loading = Some(cx.spawn(async move |this, cx| {
            let (dir, commits) = cx
                .background_spawn(async move {
                    let names = index
                        .children(&dir)
                        .into_iter()
                        .filter(|child| index.has_history(child))
                        .map(|child| child.name)
                        .collect();
                    let commits = folder_history(&root, &room, &dir, &head, names);
                    (dir, commits)
                })
                .await;
            this.update(cx, |view, cx| {
                view.history.folders.insert(dir, commits);
                view.history.loading = None;
                cx.notify();
            })
            .ok();
        }));
    }
}

/// The folder a `/`-separated path is in; `""` at the root.
pub(super) fn parent_dir(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

fn folder_history(
    root: &Path,
    room: &Path,
    dir: &str,
    head: &str,
    mut names: HashSet<String>,
) -> FolderHistory {
    if names.is_empty() {
        return HashMap::new();
    }
    let path = if dir.is_empty() { "." } else { dir };
    let Ok(mut child) = git_command(root)
        .args([
            "--literal-pathspecs",
            "log",
            "--no-show-signature",
            "--no-notes",
            "--no-renames",
            "--diff-merges=combined",
            "--relative",
            "--name-only",
            "-z",
            "--format=%x00%ct%x00%P%x00%an%x00%s%x00%(trailers:only,unfold)",
            head,
            "--",
            path,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return HashMap::new();
    };
    let stdout = child.stdout.take().expect("piped stdout");
    let commits = read_history(BufReader::new(stdout), room, dir, &mut names);
    if names.is_empty() {
        let _ = child.kill();
    }
    let status = child.wait();
    if names.is_empty() || status.is_ok_and(|status| status.success()) {
        commits
    } else {
        HashMap::new()
    }
}

// Git separates names with NUL and prefixes each header with an extra NUL.
// A merge may have no paths. Strip only Git's first newline, never path whitespace.
fn read_history(
    input: impl BufRead,
    room: &Path,
    dir: &str,
    names: &mut HashSet<String>,
) -> FolderHistory {
    let mut fields = input.split(0).map_while(Result::ok);
    let mut jobs = JobFactsCache::new(room);
    let mut commits = HashMap::new();
    let prefix = if dir.is_empty() {
        String::new()
    } else {
        format!("{dir}/")
    };
    let ancestry = Ancestry::default();
    while !names.is_empty() {
        let Some(seconds) = fields.find(|field| !field.is_empty()) else {
            break;
        };
        let Some(time) = std::str::from_utf8(&seconds)
            .ok()
            .and_then(|s| s.parse().ok())
            .and_then(|t| DateTime::from_timestamp(t, 0))
        else {
            break;
        };
        let (Some(parents), Some(author), Some(subject), Some(trailers)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            break;
        };
        // Combined merge diffs use an extra NUL where ordinary diffs use a newline.
        let merge = parents.contains(&b' ');
        if merge && !fields.next().is_some_and(|field| field.is_empty()) {
            break;
        }
        let mut commit = None;
        for (i, raw) in fields
            .by_ref()
            .take_while(|field| !field.is_empty())
            .enumerate()
        {
            let raw = if !merge && i == 0 {
                raw.strip_prefix(b"\n").unwrap_or(&raw)
            } else {
                &raw
            };
            let path = String::from_utf8_lossy(raw);
            let Some(name) = path.strip_prefix(&prefix).and_then(|p| p.split('/').next()) else {
                continue;
            };
            if !names.remove(name) {
                continue;
            }
            let last = commit.get_or_insert_with(|| {
                let facts = CommitFacts {
                    subject: String::from_utf8_lossy(&subject).into_owned(),
                    author: String::from_utf8_lossy(&author).into_owned(),
                    trailers: String::from_utf8_lossy(&trailers)
                        .lines()
                        .filter_map(|line| line.split_once(':'))
                        .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
                        .collect(),
                    parents: String::from_utf8_lossy(&parents)
                        .split_whitespace()
                        .map(str::to_owned)
                        .collect(),
                    ..Default::default()
                };
                // Only direct evidence here. Building merge ancestry would issue additional git logs.
                let origin = attribution::resolve(&facts, &ancestry);
                let job_facts = origin.job_id().map(|id| jobs.get(id));
                let agent = match &origin {
                    Origin::Job { agent, .. } => job_facts
                        .as_ref()
                        .filter(|job| job.source != FactsSource::Missing)
                        .and_then(|job| job.agent.clone().or_else(|| job.account.clone()))
                        .or_else(|| agent.clone()),
                    Origin::Leader { account } => Some(account.clone()),
                    Origin::OutsideAi { tool } => Some(tool.clone()),
                    Origin::Unmarked { .. } | Origin::NotCommitted => None,
                };
                let display_subject =
                    attribution::resolved_task_title(&facts.subject, &origin, job_facts.as_ref())
                        .unwrap_or_else(|| facts.subject.clone());
                Arc::new(LastCommit {
                    subject: display_subject,
                    original_subject: facts.subject,
                    author: facts.author,
                    agent,
                    time,
                })
            });
            commits.insert(name.to_owned(), Arc::clone(last));
            if names.is_empty() {
                break;
            }
        }
    }
    commits
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latest_touch_per_child_including_combined_merges_and_literal_names() {
        let room = tempfile::tempdir().unwrap();
        let log = b"\x00100\0a b\0Owner\0Merge\0\0\0src/lib/a\0\
                    \x0099\0a b\0Owner\0Empty merge\0\0\0\
                    \x0098\0a\0Owner\0Fix\0Roomia-Job: abc12\nRoomia-Agent: codex2\n\0\nsrc/lib/b\0src/a b\0\
                    \x0097\0\0Claude Martin\0Start\0\0\nsrc/a b\0src/new\nline\0";
        let mut names = ["lib", "a b", "new\nline"]
            .map(str::to_owned)
            .into_iter()
            .collect();
        let commits = read_history(&log[..], room.path(), "src", &mut names);
        assert!(names.is_empty());
        assert_eq!(commits["lib"].subject, "Merge");
        assert_eq!(commits["a b"].subject, "Fix");
        assert_eq!(commits["a b"].agent.as_deref(), Some("codex2"));
        assert_eq!(commits["new\nline"].author, "Claude Martin");
        assert!(commits["new\nline"].agent.is_none());
    }

    #[test]
    fn chair_and_merge_queue_subjects_resolve_to_recorded_task_titles_in_folder_history() {
        let room = tempfile::tempdir().unwrap();
        fs::create_dir_all(room.path().join("jobs")).unwrap();
        fs::write(
            room.path().join("jobs/ab12c.json"),
            r#"{"agent":"claude2","task":"Fix the parser.\nDetails on line two."}"#,
        )
        .unwrap();
        let sessions = room.path().join("vault/sessions/2026-12");
        fs::create_dir_all(&sessions).unwrap();
        fs::write(
            sessions.join("Job cd34e (2026-12-30).md"),
            "---\ntype: session\njob: cd34e\nagent: codex1\nsummary: \"Asked: Add retry backoff.\"\n---\n",
        )
        .unwrap();

        let log = b"\x00105\0a b\0Roomia\0Merge roomia chair job cd34e\0\0\0src/merged.rs\0\
                    \x00104\0a\0Roomia\0Roomia chair job ab12c\0\0\nsrc/chair.rs\0\
                    \x00103\0a\0Roomia\0Roomia chair job ab12c (staged changes)\0\0\nsrc/staged.rs\0\
                    \x00102\0a\0Owner\0Genuine subject\0Roomia-Job: ab12c\n\0\nsrc/genuine.rs\0\
                    \x00101\0a\0Roomia\0Roomia chair job xy98z\0\0\nsrc/missing.rs\0\
                    \x00100\0a\0Roomia\0Roomia chair job ab12c\0Roomia-Job: cd34e\n\0\nsrc/mismatch.rs\0";
        let mut names = [
            "merged.rs",
            "chair.rs",
            "staged.rs",
            "genuine.rs",
            "missing.rs",
            "mismatch.rs",
        ]
        .map(str::to_owned)
        .into_iter()
        .collect();
        let commits = read_history(&log[..], room.path(), "src", &mut names);
        assert!(names.is_empty());

        assert_eq!(commits["merged.rs"].subject, "Add retry backoff.");
        assert_eq!(
            commits["merged.rs"].original_subject,
            "Merge roomia chair job cd34e"
        );
        assert_eq!(commits["merged.rs"].agent.as_deref(), Some("codex1"));

        assert_eq!(commits["chair.rs"].subject, "Fix the parser.");
        assert_eq!(
            commits["chair.rs"].original_subject,
            "Roomia chair job ab12c"
        );
        assert_eq!(commits["chair.rs"].agent.as_deref(), Some("claude2"));

        assert_eq!(commits["staged.rs"].subject, "Fix the parser.");
        assert_eq!(
            commits["staged.rs"].original_subject,
            "Roomia chair job ab12c (staged changes)"
        );

        assert_eq!(commits["genuine.rs"].subject, "Genuine subject");
        assert_eq!(commits["genuine.rs"].original_subject, "Genuine subject");
        assert_eq!(commits["genuine.rs"].agent.as_deref(), Some("claude2"));

        assert_eq!(commits["missing.rs"].subject, "Roomia chair job xy98z");
        assert_eq!(
            commits["missing.rs"].original_subject,
            "Roomia chair job xy98z"
        );
        assert!(commits["missing.rs"].agent.is_none());

        assert_eq!(commits["mismatch.rs"].subject, "Roomia chair job ab12c");
        assert_eq!(
            commits["mismatch.rs"].original_subject,
            "Roomia chair job ab12c"
        );
        assert_eq!(commits["mismatch.rs"].agent.as_deref(), Some("codex1"));
    }

    #[test]
    fn listing_stamp_compares_the_folders_open_both_times() {
        let mut previous = FolderStamp {
            workspace: [None; 2],
            folders: HashMap::new(),
            git: [None; 4],
        };
        let stamp = FolderStamp {
            workspace: [None; 2],
            folders: [("src".to_owned(), [Some(SystemTime::UNIX_EPOCH), None])].into(),
            git: [None; 4],
        };
        assert!(!stamp.changed_since(&previous));
        previous.folders.insert("src".to_owned(), [None; 2]);
        assert!(stamp.changed_since(&previous));

        previous.folders = stamp.folders.clone();
        previous.workspace[1] = Some(SystemTime::UNIX_EPOCH);
        assert!(stamp.changed_since(&previous));
        previous.workspace = stamp.workspace;
        previous.git[0] = Some(SystemTime::UNIX_EPOCH);
        assert!(stamp.changed_since(&previous));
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

        let untracked = repo.path().join("untracked");
        fs::create_dir(&untracked).unwrap();
        fs::write(untracked.join("new.txt"), "").unwrap();
        let git = GitFolder::find(&untracked).unwrap();
        let read = ProjectRead::load(&untracked, Some(&git), 10).unwrap();
        assert_eq!(read.index.change("new.txt"), Some(Change::Untracked));
    }
}
