//! Reverting one commit from the Commits sub-tab: a confirmation over the pane, then
//! [`revert`] off-thread. A conflict or refusal stays on screen with its reason, and the
//! history is read again after every attempt.

use std::path::PathBuf;

use gpui::Stateful;
use roomia_core::{
    project_git::{
        revert::{RevertOutcome, revert},
        write_guard::WriteRequest,
    },
    room::Room,
};

use super::{commits::ProjectCommits, *};
use crate::{
    state::project_commits::short_sha,
    views::widgets::{modal_backdrop, modal_buttons, modal_card, modal_title},
};

/// Height of the list of paths or of the error text before it scrolls.
const REASON_MAX_HEIGHT: f32 = 220.0;

mod labels {
    use roomia_i18n::t;

    pub fn revert() -> &'static str {
        t("commits.revert", "Revert")
    }
    pub fn cancel() -> &'static str {
        t("commits.revert_cancel", "Cancel")
    }
    pub fn checking() -> &'static str {
        t("commits.revert_checking", "Checking the repository…")
    }
    pub fn close() -> &'static str {
        t("commits.revert_close", "Close")
    }
    pub fn confirm() -> &'static str {
        t("commits.revert_confirm", "Revert commit")
    }
    pub fn conflicts() -> &'static str {
        t(
            "commits.revert_conflicts",
            "Not reverted. Later commits changed the same content of these files:",
        )
    }
    pub fn explain() -> &'static str {
        t(
            "commits.revert_explain",
            "A new commit that undoes this one is added to the current branch.",
        )
    }
    pub fn failed() -> &'static str {
        t("commits.revert_failed", "Not reverted.")
    }
    pub fn local_changes() -> &'static str {
        t(
            "commits.revert_local_changes",
            "Not reverted. These local changes are in the way:",
        )
    }
    pub fn parent(number: usize, sha: &str) -> String {
        t("commits.revert_parent", "Parent {number}: {sha}")
            .replace("{number}", &number.to_string())
            .replace("{sha}", sha)
    }
    pub fn parent_choice() -> &'static str {
        t(
            "commits.revert_parent_choice",
            "This is a merge commit. Choose the parent to go back to:",
        )
    }
    pub fn running() -> &'static str {
        t("commits.revert_running", "Reverting…")
    }
    pub fn title(sha: &str, subject: &str) -> String {
        t("commits.revert_title", "Revert {sha} “{subject}”?")
            .replace("{sha}", sha)
            .replace("{subject}", subject)
    }
}

/// The confirmation on screen, for one commit.
pub(super) struct RevertDialog {
    /// Full object ID of the commit.
    sha: String,
    subject: String,
    /// Each parent's object ID, with its subject when that commit is loaded.
    parents: Vec<(String, Option<String>)>,
    /// The parent to go back to, counted from 1; only for a merge commit.
    mainline: Option<usize>,
    phase: Phase,
    /// The read or the revert in flight.
    task: Option<Task<()>>,
}

enum Phase {
    /// The state the revert is reviewed against is being captured.
    Reading,
    Ready(Box<(Room, WriteRequest)>),
    Running,
    Refused(Refusal),
}

enum Refusal {
    Conflicts(Vec<PathBuf>),
    LocalChanges(Vec<PathBuf>),
    Failed(String),
}

/// The button of a commit row and of the detail pane.
pub(super) fn revert_button(
    theme: &Theme,
    id: impl Into<gpui::ElementId>,
    sha: &str,
    cx: &mut Context<ProjectView>,
) -> Stateful<Div> {
    let sha = sha.to_owned();
    button(theme, id, labels::revert(), false).on_click(cx.listener(move |view, _, window, cx| {
        // A row's own click would select it.
        cx.stop_propagation();
        view.focus(window, cx);
        let Some(root) = view.commits.root.clone() else {
            return;
        };
        let room = view.room_dir(&root);
        view.commits.open_revert(&sha, room, cx);
    }))
}

impl ProjectCommits {
    /// Opens the confirmation and captures the repository state it is reviewed against.
    fn open_revert(&mut self, sha: &str, room: PathBuf, cx: &mut Context<ProjectView>) {
        if self.revert.is_some() {
            return;
        }
        let commits = self.state.commits();
        let Some(row) = commits.iter().find(|row| row.sha() == sha) else {
            return;
        };
        let parents: Vec<_> = row
            .summary
            .parents
            .iter()
            .map(|parent| {
                let subject = commits
                    .iter()
                    .find(|row| row.sha() == parent)
                    .map(|row| row.subject().to_owned());
                (parent.clone(), subject)
            })
            .collect();
        let subject = row.subject().to_owned();
        let task = cx.spawn(async move |this, cx| {
            let captured = cx
                .background_spawn(async move {
                    let captured = Room::open(&room).and_then(|room| {
                        let request = WriteRequest::capture(&room, &[])?;
                        Ok(Box::new((room, request)))
                    });
                    captured.map_err(|error| format!("{error:#}"))
                })
                .await;
            this.update(cx, |view, cx| {
                if let Some(dialog) = &mut view.commits.revert {
                    dialog.phase = match captured {
                        Ok(captured) => Phase::Ready(captured),
                        Err(error) => Phase::Refused(Refusal::Failed(error)),
                    };
                    cx.notify();
                }
            })
            .ok();
        });
        self.revert = Some(RevertDialog {
            sha: sha.to_owned(),
            subject,
            mainline: (parents.len() > 1).then_some(1),
            parents,
            phase: Phase::Reading,
            task: Some(task),
        });
        cx.notify();
    }

    /// Closes the confirmation, unless the revert is running.
    pub(super) fn close_revert(&mut self, cx: &mut Context<ProjectView>) {
        if self
            .revert
            .as_ref()
            .is_some_and(|dialog| !matches!(dialog.phase, Phase::Running))
        {
            self.revert = None;
            cx.notify();
        }
    }

    fn confirm_revert(&mut self, cx: &mut Context<ProjectView>) {
        let Some(dialog) = &mut self.revert else {
            return;
        };
        let (room, request) = match std::mem::replace(&mut dialog.phase, Phase::Running) {
            Phase::Ready(captured) => *captured,
            other => {
                dialog.phase = other;
                return;
            }
        };
        let sha = dialog.sha.clone();
        let mainline = dialog.mainline;
        dialog.task = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    revert(&room, &request, &sha, mainline).map_err(|error| format!("{error:#}"))
                })
                .await;
            this.update(cx, |view, cx| {
                view.commits.revert_done(result, cx);
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn revert_done(
        &mut self,
        result: Result<RevertOutcome, String>,
        cx: &mut Context<ProjectView>,
    ) {
        let refusal = match result {
            Ok(RevertOutcome::Reverted { .. }) => None,
            Ok(RevertOutcome::Conflicts { paths }) => Some(Refusal::Conflicts(paths)),
            Ok(RevertOutcome::LocalChanges { paths }) => Some(Refusal::LocalChanges(paths)),
            Err(error) => Some(Refusal::Failed(error)),
        };
        match (refusal, &mut self.revert) {
            (Some(refusal), Some(dialog)) => dialog.phase = Phase::Refused(refusal),
            _ => self.revert = None,
        }
        // A read started before the revert would show the history without it.
        if self.shown {
            self.list_task = None;
            self.refresh(cx);
        }
    }

    /// The confirmation drawn over the pane, while one is open.
    pub(super) fn render_revert(
        &self,
        theme: &Theme,
        cx: &mut Context<ProjectView>,
    ) -> Option<Stateful<Div>> {
        let dialog = self.revert.as_ref()?;
        let s = &theme.sizes;
        let c = &theme.colors;
        let mut card = modal_card(theme, s.dialog_width)
            .max_w_full()
            .max_h_full()
            .overflow_hidden()
            .child(modal_title(
                theme,
                labels::title(short_sha(&dialog.sha), &dialog.subject),
            ));
        if let Phase::Refused(refusal) = &dialog.phase {
            let (heading, lines) = match refusal {
                Refusal::Conflicts(paths) => (labels::conflicts(), path_lines(paths)),
                Refusal::LocalChanges(paths) => (labels::local_changes(), path_lines(paths)),
                Refusal::Failed(error) => (labels::failed(), vec![error.clone()]),
            };
            card = card
                .child(div().text_color(hsla(c.warn)).child(heading))
                .child(
                    div()
                        .id("commit-revert-reason")
                        .max_h(px(REASON_MAX_HEIGHT))
                        .overflow_y_scroll()
                        .text_color(hsla(c.text))
                        .children(lines.into_iter().map(|line| div().child(line))),
                );
        } else {
            card = card.child(div().child(labels::explain()));
            if dialog.mainline.is_some() {
                let locked = matches!(dialog.phase, Phase::Running);
                card = card.child(div().child(labels::parent_choice())).children(
                    dialog.parents.iter().enumerate().map(|(ix, parent)| {
                        parent_row(theme, ix + 1, parent, dialog.mainline, locked, cx)
                    }),
                );
            }
            card = match dialog.phase {
                Phase::Reading => card.child(div().child(labels::checking())),
                Phase::Running => card.child(div().child(labels::running())),
                _ => card,
            };
        }
        let dismiss = |label: &'static str, cx: &mut Context<ProjectView>| {
            button(theme, "commit-revert-cancel", label, false).on_click(cx.listener(
                |view, _, window, cx| {
                    view.focus(window, cx);
                    view.commits.close_revert(cx);
                },
            ))
        };
        let buttons = match dialog.phase {
            Phase::Refused(_) => modal_buttons(theme).child(dismiss(labels::close(), cx)),
            Phase::Running => modal_buttons(theme),
            Phase::Reading | Phase::Ready(_) => {
                let ready = matches!(dialog.phase, Phase::Ready(_));
                modal_buttons(theme)
                    .child(dismiss(labels::cancel(), cx))
                    .child(
                        button(theme, "commit-revert-confirm", labels::confirm(), true)
                            .when(!ready, |el| {
                                el.cursor_default().opacity(theme.opacity.stopped)
                            })
                            .when(ready, |el| {
                                el.on_click(cx.listener(|view, _, window, cx| {
                                    view.focus(window, cx);
                                    view.commits.confirm_revert(cx);
                                }))
                            }),
                    )
            }
        };
        Some(
            modal_backdrop(theme, "commit-revert")
                .occlude()
                .p(px(s.pad))
                .child(card.child(buttons)),
        )
    }
}

fn path_lines(paths: &[PathBuf]) -> Vec<String> {
    paths
        .iter()
        .map(|path| path.display().to_string())
        .collect()
}

/// One choice of the parent a merge commit's revert goes back to.
fn parent_row(
    theme: &Theme,
    number: usize,
    (sha, subject): &(String, Option<String>),
    chosen: Option<usize>,
    locked: bool,
    cx: &mut Context<ProjectView>,
) -> Stateful<Div> {
    let s = &theme.sizes;
    let c = &theme.colors;
    let selected = chosen == Some(number);
    div()
        .id(("commit-revert-parent", number))
        .flex()
        .items_center()
        .gap(px(s.icon_gap))
        .px(px(s.pad_small))
        .py(px(s.tiny))
        .rounded(px(theme.radii.row))
        .text_color(hsla(c.text))
        .when(selected, |el| {
            el.bg(hsla(c.raised)).font_weight(FontWeight::SEMIBOLD)
        })
        .child(div().flex_none().child(if selected { "●" } else { "○" }))
        .child(
            div()
                .flex_none()
                .child(labels::parent(number, short_sha(sha))),
        )
        .children(
            subject
                .clone()
                .map(|subject| div().min_w_0().truncate().child(subject)),
        )
        .when(!locked, |el| {
            el.cursor_pointer()
                .hover(|style| style.bg(hsla(c.hover)))
                .on_click(cx.listener(move |view, _, _, cx| {
                    if let Some(dialog) = &mut view.commits.revert {
                        dialog.mainline = Some(number);
                        cx.notify();
                    }
                }))
        })
}
