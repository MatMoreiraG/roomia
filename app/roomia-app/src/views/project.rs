//! The Project pane owns its navigation and watcher. Only this entity is notified by a read.

use std::{
    collections::HashSet,
    fs,
    ops::Range,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use gpui::{
    AnyElement, App, Context, Div, FocusHandle, IntoElement, ParentElement, Render, ScrollStrategy,
    SharedString, Styled, Task, UniformListScrollHandle, Window, div, prelude::*, px, uniform_list,
};

use super::widgets::{Icon, hsla, icon};
use crate::{
    state::{
        project::{Action, Key, ProjectTab},
        project_tree::{self, Change, PathIndex},
    },
    theme::Theme,
};

#[derive(PartialEq, Eq)]
pub(super) enum ProjectSource {
    NoRoom,
    Loading,
    Unavailable,
    Workspace(PathBuf),
}

pub(super) struct ProjectView {
    source: ProjectSource,
    theme: Arc<Theme>,
    listing: ProjectTab,
    read: Option<Result<ProjectRead, String>>,
    scroll: UniformListScrollHandle,
    focus: FocusHandle,
    every: Duration,
    file_cap: usize,
    watch: Option<Task<()>>,
}

impl ProjectView {
    pub(super) fn new(theme: Arc<Theme>, cx: &mut Context<Self>) -> Self {
        Self {
            source: ProjectSource::NoRoom,
            theme,
            listing: ProjectTab::new(true),
            read: None,
            scroll: UniformListScrollHandle::new(),
            focus: cx.focus_handle(),
            every: Duration::ZERO,
            file_cap: 0,
            watch: None,
        }
    }

    pub(super) fn sync(
        &mut self,
        source: ProjectSource,
        shown: bool,
        every: Duration,
        file_cap: usize,
        theme: &Arc<Theme>,
        cx: &mut Context<Self>,
    ) {
        self.theme = theme.clone();
        self.every = every;
        if self.source != source {
            self.source = source;
            self.listing = ProjectTab::new(true);
            self.read = None;
            self.scroll = UniformListScrollHandle::new();
            self.watch = None;
        }
        if self.file_cap != file_cap {
            self.file_cap = file_cap;
            self.watch = None;
        }
        if !shown {
            // Dropping the task stops its timer and prevents an in-flight read from publishing.
            self.watch = None;
        } else if self.watch.is_none()
            && let ProjectSource::Workspace(root) = &self.source
        {
            self.watch = Some(Self::watch(root.clone(), file_cap, cx));
        }
    }

    pub(super) fn focus(&self, window: &mut Window, cx: &mut App) {
        self.focus.focus(window, cx);
    }

    pub(super) fn summary(&self) -> String {
        match &self.read {
            Some(Ok(read)) => format!(
                "{} paths, last read {} ms",
                read.index.len(),
                read.took.as_millis()
            ),
            Some(Err(error)) => format!("error {error}"),
            None => "not read yet".to_owned(),
        }
    }

    fn watch(root: PathBuf, file_cap: usize, cx: &mut Context<Self>) -> Task<()> {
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
                let Ok(dir) = this.read_with(cx, |view, _| view.listing.dir().to_owned()) else {
                    break;
                };
                let (stamp, read) = cx
                    .background_spawn({
                        let root = root.clone();
                        let git = git.clone();
                        async move {
                            let stamp = FolderStamp::read(&root, &dir, git.as_deref());
                            let changed = previous.as_ref().is_none_or(|(old_dir, old_stamp)| {
                                stamp.changed_since(old_stamp, old_dir == &dir)
                            });
                            let read =
                                changed.then(|| ProjectRead::load(&root, git.as_deref(), file_cap));
                            ((dir, stamp), read)
                        }
                    })
                    .await;
                previous = (!read.as_ref().is_some_and(Result::is_err)).then_some(stamp);
                let Ok(every) = this.update(cx, |view, cx| {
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

    fn remember_scroll(&mut self) {
        let scroll = self.scroll.0.borrow();
        let row = px(self.theme.sizes.row_height);
        let top = -scroll.base_handle.offset().y / row;
        self.listing.set_scroll(top.max(0.) as usize);
        let page = scroll.base_handle.bounds().size.height / row;
        self.listing.set_page(page.floor() as usize);
    }

    fn open_dir(&mut self, dir: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.focus(window, cx);
        if self.listing.dir() == dir {
            return;
        }
        self.remember_scroll();
        if let Some(Ok(read)) = &self.read {
            self.listing.open_dir(dir, &read.index);
            self.scroll.scroll_to_item_strict(0, ScrollStrategy::Top);
            cx.notify();
        }
    }

    fn on_key(&mut self, event: &gpui::KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let stroke = &event.keystroke;
        let alt_only = stroke.modifiers
            == gpui::Modifiers {
                alt: true,
                ..Default::default()
            };
        let key = match (stroke.key.as_str(), alt_only, stroke.modifiers.modified()) {
            ("up", true, true) => Key::AltUp,
            ("left", true, true) => Key::AltLeft,
            ("right", true, true) => Key::AltRight,
            ("up", false, false) => Key::Up,
            ("down", false, false) => Key::Down,
            ("pageup", false, false) => Key::PageUp,
            ("pagedown", false, false) => Key::PageDown,
            ("home", false, false) => Key::Home,
            ("end", false, false) => Key::End,
            ("enter", false, false) => Key::Enter,
            ("backspace", false, false) => Key::Backspace,
            _ => return,
        };
        self.remember_scroll();
        let Some(Ok(read)) = &self.read else { return };
        if self.listing.key(key, &read.index) == Action::Redraw {
            let history = matches!(
                key,
                Key::AltLeft | Key::AltRight | Key::AltUp | Key::Backspace | Key::Enter
            );
            if history {
                self.scroll
                    .scroll_to_item_strict(self.listing.scroll(), ScrollStrategy::Top);
            } else {
                self.scroll
                    .scroll_to_item(self.listing.selected(), ScrollStrategy::Nearest);
            }
            cx.notify();
            cx.stop_propagation();
        }
    }

    fn breadcrumb(&self, root: &Path, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let root_name = root
            .file_name()
            .unwrap_or(root.as_os_str())
            .to_string_lossy();
        let dir = self.listing.dir();
        let crumbs = std::iter::once(("", root_name.as_ref())).chain(
            dir.match_indices('/')
                .map(|(end, _)| &dir[..end])
                .chain((!dir.is_empty()).then_some(dir))
                .map(|path| (path, path.rsplit('/').next().unwrap_or(path))),
        );
        div()
            .flex()
            .items_center()
            .gap(px(s.tiny))
            .min_w_0()
            .overflow_hidden()
            .children(crumbs.enumerate().map(|(ix, (path, label))| {
                let current = path == dir;
                let path = path.to_owned();
                div()
                    .flex()
                    .items_center()
                    .min_w_0()
                    .gap(px(s.tiny))
                    .when(ix > 0, |el| {
                        el.child(div().flex_none().text_color(hsla(c.faint)).child("/"))
                    })
                    .child(
                        div()
                            .id(("project-crumb", ix))
                            .px(px(s.tiny))
                            .rounded(px(theme.radii.row))
                            .truncate()
                            .text_color(hsla(if current { c.text } else { c.accent }))
                            .child(label.to_owned())
                            .when(!current, |el| {
                                el.cursor_pointer()
                                    .hover(|style| style.bg(hsla(c.hover)))
                                    .on_click(cx.listener(move |view, _, window, cx| {
                                        view.open_dir(&path, window, cx);
                                    }))
                            }),
                    )
            }))
    }

    fn rows(&self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(Ok(read)) = &self.read else {
            return Vec::new();
        };
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        range
            .filter_map(|ix| self.listing.rows().get(ix).map(|child| (ix, child)))
            .map(|(ix, child)| {
                let changed = if child.is_dir {
                    read.index.dir_changed(&child.path)
                } else {
                    read.index.change(&child.path).is_some()
                };
                let glyph = if child.is_dir {
                    Icon::Folder
                } else {
                    Icon::File
                };
                div()
                    .id(("project-row", ix))
                    .flex()
                    .items_center()
                    .h(px(s.row_height))
                    .px(px(s.pad_small))
                    .gap(px(s.icon_gap))
                    .rounded(px(theme.radii.row))
                    .when(ix == self.listing.selected(), |el| el.bg(hsla(c.raised)))
                    .child(icon(
                        glyph,
                        s.icon_small,
                        if child.is_dir { c.accent } else { c.faint },
                    ))
                    .child(div().min_w_0().truncate().child(child.name.clone()))
                    .when(changed, |el| {
                        el.child(div().flex_none().text_color(hsla(c.warn)).child("•"))
                    })
                    .when(child.is_dir, |el| {
                        let path = child.path.clone();
                        el.cursor_pointer()
                            .hover(|style| style.bg(hsla(c.hover)))
                            .on_click(cx.listener(move |view, _, window, cx| {
                                view.open_dir(&path, window, cx);
                            }))
                    })
                    .into_any_element()
            })
            .collect()
    }

    fn message(&self, text: impl Into<SharedString>) -> Div {
        div()
            .px(px(self.theme.sizes.pad))
            .py(px(self.theme.sizes.pad_small))
            .text_color(hsla(self.theme.colors.faint))
            .child(text.into())
    }
}

impl Render for ProjectView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let index = self.read.as_ref().and_then(|read| read.as_ref().ok());
        let header = match &self.source {
            ProjectSource::Workspace(root) => Some(
                div()
                    .flex_none()
                    .h(px(s.bar_height))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(s.pad_small))
                    .px(px(s.pad))
                    .border_b_1()
                    .border_color(hsla(c.line))
                    .child(self.breadcrumb(root, cx))
                    .children(index.and_then(|read| read.git_label.as_ref()).map(|label| {
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(hsla(c.faint))
                            .text_size(px(s.text_small))
                            .child(label.clone())
                    })),
            ),
            _ => None,
        };

        let body = match (&self.source, &self.read) {
            (ProjectSource::NoRoom, _) => self
                .message("Select a room to browse its project.")
                .into_any_element(),
            (ProjectSource::Loading, _) => self.message("Reading the room…").into_any_element(),
            (ProjectSource::Unavailable, _) => self
                .message("Could not read the room's workspace.")
                .into_any_element(),
            (_, None) => self.message("Reading project…").into_any_element(),
            (_, Some(Err(error))) => self.message(error.clone()).into_any_element(),
            (_, Some(Ok(_))) if self.listing.rows().is_empty() => {
                self.message("This folder is empty.").into_any_element()
            }
            (_, Some(Ok(_))) => uniform_list(
                "project-rows",
                self.listing.rows().len(),
                cx.processor(|view, range, _, cx| view.rows(range, cx)),
            )
            .track_scroll(&self.scroll)
            .flex_1()
            .min_h_0()
            .px(px(s.pad_small))
            .py(px(s.tiny))
            .into_any_element(),
        };
        div()
            .id("project")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(hsla(theme.backdrop(c.base)))
            .children(header)
            .when(index.is_some_and(|read| read.index.capped), |el| {
                el.child(self.message(format!("Showing up to {} paths.", self.file_cap)))
            })
            .child(body)
    }
}

// Cheap signals for the listing. Watching individual file contents and refreshing an open file
// will use the same active tab lifecycle.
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

struct ProjectRead {
    index: PathIndex,
    git_label: Option<String>,
    took: Duration,
}

impl ProjectRead {
    fn load(root: &Path, repo: Option<&GitFolder>, cap: usize) -> Result<Self, String> {
        let start = Instant::now();
        if !root.is_dir() {
            return Err("The project workspace is unavailable.".into());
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

fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let output = Command::new("git")
        .current_dir(root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["-c", "core.quotePath=false", "-c", "core.fsmonitor=false"])
        .args(args)
        .output()
        .map_err(|error| format!("Could not run git: {error}"))?;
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
    let changed = (changes > 0).then(|| format!("{changes} changed"));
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
