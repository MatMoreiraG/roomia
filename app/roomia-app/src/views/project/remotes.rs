//! Branch picker, fetch with explicit fast-forward, and confirmed push under the Project header.
//! All Git work runs on background threads. One operation runs at a time, and dropping it (another
//! workspace or room) keeps its result from being applied.

use gpui::Keystroke;
use roomia_core::{
    project_git::{
        self, PushPreview,
        branches::{self, Branch},
        sync::{self, SyncPreview},
        write_guard::WriteRequest,
    },
    room::Room,
};

use super::*;
use crate::state::line_input::{LineInput, Outcome};

/// Outgoing commits listed before a push; the rest are only counted.
const COMMITS_SHOWN: usize = 20;

/// The local branches and the state they were listed at, which a create or switch is checked
/// against.
struct Listed {
    branches: Result<Vec<Branch>, String>,
    request: Result<WriteRequest, String>,
}

/// A fetched comparison and the state captured before it was read.
struct Fetched {
    preview: SyncPreview,
    request: Result<WriteRequest, String>,
}

/// What the panel under the header shows.
#[derive(Default)]
enum Panel {
    #[default]
    Closed,
    Branches(Option<Listed>),
    Sync(Option<Fetched>),
    Push(Option<PushPreview>),
}

pub(super) struct ProjectRemotes {
    /// The workspace and room the panel's contents belong to.
    owner: Option<(PathBuf, PathBuf)>,
    panel: Panel,
    name: LineInput,
    /// The running operation; dropping it drops its result.
    task: Option<Task<()>>,
    /// The outcome of the last operation, and whether it is a refusal.
    message: Option<(String, bool)>,
    name_focus: FocusHandle,
}

impl ProjectRemotes {
    pub(super) fn new(cx: &mut Context<ProjectView>) -> Self {
        Self {
            owner: None,
            panel: Panel::Closed,
            name: LineInput::default(),
            task: None,
            message: None,
            name_focus: cx.focus_handle(),
        }
    }

    /// Forgets everything when the workspace or the room is another one.
    pub(super) fn sync(&mut self, owner: Option<(PathBuf, PathBuf)>) {
        if self.owner != owner {
            self.owner = owner;
            self.panel = Panel::Closed;
            self.name = LineInput::default();
            self.task = None;
            self.message = None;
        }
    }

    pub(super) fn busy(&self) -> bool {
        self.task.is_some()
    }
}

/// The text shown for a refusal; Git's own words when there is no translation.
fn reason(error: &str) -> String {
    if error.contains("HEAD is detached") || error.contains("push requires a checked out branch") {
        words::remotes_detached().to_owned()
    } else if error.contains("commit or stash worktree changes first") {
        words::remotes_dirty().to_owned()
    } else if error.contains("diverged") {
        words::remotes_diverged().to_owned()
    } else {
        words::remotes_refused(error)
    }
}

/// `url` without the user and password it may carry.
fn shown_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_owned();
    };
    let end = rest.find('/').unwrap_or(rest.len());
    let host = rest[..end].rfind('@').map_or(0, |at| at + 1);
    format!("{scheme}://{}", &rest[host..])
}

fn text(error: anyhow::Error) -> String {
    format!("{error:#}")
}

fn list_branches(root: &Path, room: &Path) -> Listed {
    // Captured first, so a change made while listing refuses the write.
    let request = Room::open(room)
        .and_then(|room| WriteRequest::capture(&room, &[]))
        .map_err(text);
    Listed {
        branches: branches::list(root).map_err(text),
        request,
    }
}

fn fetch_upstream(root: &Path, room: &Path) -> Result<Fetched, String> {
    sync::fetch(root).map_err(text)?;
    let request = Room::open(room)
        .and_then(|room| WriteRequest::capture(&room, &[]))
        .map_err(text);
    Ok(Fetched {
        preview: sync::preview(root).map_err(text)?,
        request,
    })
}

impl ProjectView {
    /// Runs `work` off-thread and applies its result, unless another workspace replaced it.
    fn remote_task<T: Send + 'static>(
        &mut self,
        work: impl FnOnce(&Path, &Path) -> T + Send + 'static,
        apply: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) {
        let Some((root, room)) = self.remotes.owner.clone() else {
            return;
        };
        if self.remotes.busy() {
            return;
        }
        self.remotes.message = None;
        self.remotes.task = Some(cx.spawn(async move |this, cx| {
            let result = cx.background_spawn(async move { work(&root, &room) }).await;
            this.update(cx, |view, cx| {
                view.remotes.task = None;
                apply(view, result, cx);
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// Reads the repository header again at once, instead of on the next poll.
    pub(super) fn reread_repo(&mut self, cx: &mut Context<Self>) {
        if self.repo_watch.is_some() {
            self.repo.cancel_refresh();
            self.repo_watch = Some(Self::watch_repo(cx));
        }
    }

    pub(super) fn toggle_branches(&mut self, cx: &mut Context<Self>) {
        if self.remotes.busy() {
            return;
        }
        if matches!(self.remotes.panel, Panel::Branches(_)) {
            self.close_remotes(cx);
            return;
        }
        self.remotes.panel = Panel::Branches(None);
        self.remote_task(
            list_branches,
            |view, listed, _| view.remotes.panel = Panel::Branches(Some(listed)),
            cx,
        );
    }

    pub(super) fn start_fetch(&mut self, cx: &mut Context<Self>) {
        if self.remotes.busy() {
            return;
        }
        self.remotes.panel = Panel::Sync(None);
        self.remote_task(
            fetch_upstream,
            |view, result, cx| {
                match result {
                    Ok(fetched) => view.remotes.panel = Panel::Sync(Some(fetched)),
                    Err(error) => view.remotes.message = Some((reason(&error), true)),
                }
                view.reread_repo(cx);
            },
            cx,
        );
    }

    fn fast_forward(&mut self, cx: &mut Context<Self>) {
        if self.remotes.busy() {
            return;
        }
        let Panel::Sync(fetched) = &mut self.remotes.panel else {
            return;
        };
        let Some(Fetched { preview, request }) = fetched.take() else {
            return;
        };
        self.remote_task(
            move |_, room| {
                let room = Room::open(room).map_err(text)?;
                sync::fast_forward(&room, &request?, &preview).map_err(text)
            },
            |view, result, cx| {
                view.remotes.panel = Panel::Closed;
                view.remotes.message = Some(match result {
                    Ok(()) => (words::remotes_synced().to_owned(), false),
                    Err(error) => (reason(&error), true),
                });
                view.reread_repo(cx);
            },
            cx,
        );
    }

    pub(super) fn start_push(&mut self, cx: &mut Context<Self>) {
        if self.remotes.busy() {
            return;
        }
        self.remotes.panel = Panel::Push(None);
        self.remote_task(
            |root, _| project_git::preview_push(root).map_err(text),
            |view, result, _| match result {
                Ok(preview) => view.remotes.panel = Panel::Push(Some(preview)),
                Err(error) => view.remotes.message = Some((reason(&error), true)),
            },
            cx,
        );
    }

    fn confirm_push(&mut self, cx: &mut Context<Self>) {
        if self.remotes.busy() {
            return;
        }
        let Panel::Push(preview) = &mut self.remotes.panel else {
            return;
        };
        let Some(approved) = preview.take() else {
            return;
        };
        self.remote_task(
            move |root, _| project_git::push(root, &approved).map_err(text),
            |view, result, cx| {
                view.remotes.panel = Panel::Closed;
                view.remotes.message = Some(match result {
                    Ok(()) => (words::remotes_pushed().to_owned(), false),
                    Err(error) => (reason(&error), true),
                });
                view.reread_repo(cx);
            },
            cx,
        );
    }

    /// Creates `name`, or switches to it, against the state the list was read at.
    fn write_branch(&mut self, name: String, create: bool, cx: &mut Context<Self>) {
        if self.remotes.busy() || name.is_empty() {
            return;
        }
        let Panel::Branches(Some(listed)) = &self.remotes.panel else {
            return;
        };
        let request = listed.request.clone();
        self.remote_task(
            move |root, room| {
                let result = (|| {
                    let room = Room::open(room).map_err(text)?;
                    let write = if create {
                        branches::create
                    } else {
                        branches::switch
                    };
                    write(&room, &request?, &name).map_err(text)
                })();
                // Listed again either way, so the next try is checked against what is there now.
                (result, list_branches(root, room))
            },
            move |view, (result, listed), cx| {
                view.remotes.panel = Panel::Branches(Some(listed));
                match result {
                    Ok(()) if create => view.remotes.name = LineInput::default(),
                    Ok(()) => {}
                    Err(error) => view.remotes.message = Some((reason(&error), true)),
                }
                view.reread_repo(cx);
            },
            cx,
        );
    }

    fn close_remotes(&mut self, cx: &mut Context<Self>) {
        // A running write cannot be called off, so its result is still wanted.
        if !self.remotes.busy() {
            self.remotes.panel = Panel::Closed;
            self.remotes.message = None;
            cx.notify();
        }
    }

    fn type_branch_name(&mut self, stroke: &Keystroke, cx: &mut Context<Self>) {
        let mods = stroke.modifiers;
        let typed = line_input::typed(stroke.key_char.as_deref(), mods.control, mods.platform);
        match self.remotes.name.key(&stroke.key, typed) {
            Outcome::Edited => cx.notify(),
            Outcome::Submit => self.write_branch(self.remotes.name.text(), true, cx),
            Outcome::Cancel => {
                self.remotes.name = LineInput::default();
                self.close_remotes(cx);
            }
        }
        cx.stop_propagation();
    }

    // ---- drawing ----

    /// The panel under the header bar, when there is something to show.
    pub(super) fn remotes_panel(&self, window: &Window, cx: &mut Context<Self>) -> Option<Div> {
        let remotes = &self.remotes;
        if matches!(remotes.panel, Panel::Closed) && remotes.message.is_none() {
            return None;
        }
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let line = |text: String| div().min_w_0().child(text);
        let mut panel = div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(s.tiny))
            .px(px(s.pad))
            .py(px(s.pad_small))
            .border_b_1()
            .border_color(hsla(c.line))
            .text_size(px(s.text_small));
        if self.repo.is_detached() {
            panel =
                panel.child(line(words::remotes_detached().to_owned()).text_color(hsla(c.warn)));
        }
        match &remotes.panel {
            Panel::Closed => {}
            Panel::Branches(listed) => {
                if let Some(listed) = listed {
                    panel = panel.child(self.branch_list(listed, window, cx));
                }
            }
            Panel::Sync(fetched) => {
                if let Some(Fetched { preview, .. }) = fetched {
                    panel = panel.child(line(words::remotes_compare(
                        &preview.branch,
                        preview
                            .upstream
                            .strip_prefix("refs/remotes/")
                            .unwrap_or(&preview.upstream),
                        preview.ahead,
                        preview.behind,
                    )));
                    if preview.diverged() {
                        panel = panel.child(
                            line(words::remotes_diverged().to_owned()).text_color(hsla(c.warn)),
                        );
                    } else if preview.behind == 0 {
                        panel = panel.child(line(words::remotes_up_to_date().to_owned()));
                    }
                }
            }
            Panel::Push(preview) => {
                if let Some(preview) = preview {
                    panel = panel.child(self.push_review(preview));
                }
            }
        }
        if remotes.busy() {
            panel =
                panel.child(line(words::remotes_working().to_owned()).text_color(hsla(c.faint)));
        }
        if let Some((message, refused)) = &remotes.message {
            let color = if *refused { c.warn } else { c.muted };
            panel = panel.child(line(message.clone()).text_color(hsla(color)));
        }
        let mut actions = div().flex().gap(px(s.pad_small));
        match &remotes.panel {
            Panel::Sync(Some(fetched)) if fetched.preview.can_fast_forward() => {
                actions = actions.child(
                    button(theme, "remotes-ff", words::remotes_fast_forward(), true)
                        .on_click(cx.listener(|view, _, _, cx| view.fast_forward(cx))),
                );
            }
            Panel::Push(Some(preview)) => {
                if preview.set_upstream || preview.remote_head.as_ref() != Some(&preview.head) {
                    actions = actions.child(
                        button(
                            theme,
                            "remotes-confirm",
                            words::remotes_confirm_push(),
                            true,
                        )
                        .on_click(cx.listener(|view, _, _, cx| view.confirm_push(cx))),
                    );
                } else {
                    panel = panel.child(line(words::remotes_nothing_to_push().to_owned()));
                }
            }
            _ => {}
        }
        if !remotes.busy() {
            actions = actions.child(
                button(theme, "remotes-close", words::remotes_close(), false)
                    .on_click(cx.listener(|view, _, _, cx| view.close_remotes(cx))),
            );
        }
        Some(panel.child(actions))
    }

    fn branch_list(&self, listed: &Listed, window: &Window, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let mut column = div().flex().flex_col().gap(px(s.tiny));
        if let Err(error) = &listed.request {
            column = column.child(div().text_color(hsla(c.warn)).child(reason(error)));
        }
        match &listed.branches {
            Err(error) => {
                column = column.child(div().text_color(hsla(c.warn)).child(reason(error)))
            }
            Ok(branches) => {
                column = column.child(
                    div()
                        .id("remotes-branches")
                        .max_h(px(s.project_row_height * 8.))
                        .overflow_y_scroll()
                        .children(branches.iter().enumerate().map(|(ix, branch)| {
                            let name = branch.name.clone();
                            let current = branch.current;
                            div()
                                .id(("remotes-branch", ix))
                                .flex()
                                .items_center()
                                .justify_between()
                                .h(px(s.project_row_height))
                                .px(px(s.pad_small))
                                .gap(px(s.pad_small))
                                .child(div().min_w_0().truncate().child(name.clone()))
                                .map(|row| {
                                    if current {
                                        row.text_color(hsla(c.accent)).child(
                                            div().flex_none().child(words::remotes_current()),
                                        )
                                    } else {
                                        row.cursor_pointer()
                                            .hover(|el| el.bg(hsla(c.hover)))
                                            .child(
                                                div()
                                                    .flex_none()
                                                    .text_color(hsla(c.muted))
                                                    .child(words::remotes_switch()),
                                            )
                                            .on_click(cx.listener(move |view, _, _, cx| {
                                                view.write_branch(name.clone(), false, cx)
                                            }))
                                    }
                                })
                        })),
                );
            }
        }
        let focus = self.remotes.name_focus.clone();
        let focused = self.remotes.name_focus.is_focused(window);
        let (before, after) = self.remotes.name.split();
        let empty = before.is_empty() && after.is_empty();
        let shown = match (focused, empty) {
            (true, _) => format!("{before}▏{after}"),
            (false, true) => words::remotes_new_branch().to_owned(),
            (false, false) => format!("{before}{after}"),
        };
        column.child(
            div()
                .flex()
                .items_center()
                .gap(px(s.pad_small))
                .child(
                    div()
                        .id("remotes-name")
                        .track_focus(&focus)
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .px(px(s.pad_small))
                        .py(px(s.tiny))
                        .rounded(px(theme.radii.button))
                        .border_1()
                        .border_color(hsla(if focused { c.accent } else { c.line }))
                        .text_color(hsla(if empty && !focused { c.faint } else { c.text }))
                        .child(shown)
                        .on_click(cx.listener(move |_, _, window, cx| {
                            focus.focus(window, cx);
                            cx.notify();
                        }))
                        .on_key_down(cx.listener(|view, event: &gpui::KeyDownEvent, _, cx| {
                            view.type_branch_name(&event.keystroke, cx)
                        })),
                )
                .child(
                    button(theme, "remotes-create", words::remotes_create(), false).on_click(
                        cx.listener(|view, _, _, cx| {
                            view.write_branch(view.remotes.name.text(), true, cx)
                        }),
                    ),
                ),
        )
    }

    /// What a confirmed push would publish.
    fn push_review(&self, preview: &PushPreview) -> Div {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let destination = preview
            .destination
            .strip_prefix("refs/heads/")
            .unwrap_or(&preview.destination);
        let more = preview.commits.len().saturating_sub(COMMITS_SHOWN);
        div()
            .flex()
            .flex_col()
            .gap(px(s.tiny))
            .child(words::remotes_push_to(
                &preview.branch,
                &preview.remote,
                destination,
            ))
            .child(
                div()
                    .text_color(hsla(c.muted))
                    .child(shown_url(&preview.push_url)),
            )
            .when(preview.remote_head.is_none(), |el| {
                el.child(words::remotes_new_remote_branch())
            })
            .when(preview.set_upstream, |el| {
                el.child(words::remotes_sets_upstream())
            })
            .children(preview.commits.iter().take(COMMITS_SHOWN).map(|commit| {
                div()
                    .flex()
                    .gap(px(s.pad_small))
                    .child(
                        div()
                            .flex_none()
                            .font(self.code.font.clone())
                            .text_color(hsla(c.muted))
                            .child(commit.sha.chars().take(7).collect::<String>()),
                    )
                    .child(div().min_w_0().truncate().child(commit.subject.clone()))
            }))
            .when(more == 1, |el| el.child(words::remotes_more_one()))
            .when(more > 1, |el| el.child(words::remotes_more_many(more)))
    }
}
