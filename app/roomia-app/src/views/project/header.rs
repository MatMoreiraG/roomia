use super::*;
use crate::views::{
    sidebar::{Glyph, glyph},
    widgets::{pressable, quiet_button, tip},
};

/// Height of the toolbar, its bottom line included.
const TOOLBAR_HEIGHT: f32 = 53.;
/// Height of the boxed actions at the right, which fill the toolbar's padding.
const ACTION_HEIGHT: f32 = 32.;

/// The git branch symbol on the same 24-unit grid as the shared icons.
fn branch_icon(color: Hsla) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let scale = 15. / 24.;
            let at = |x: f32, y: f32| bounds.origin + point(px(x * scale), px(y * scale));
            let radius = |r: f32| point(px(r * scale), px(r * scale));
            let mut path = gpui::PathBuilder::stroke(px(1.7 * scale));
            path.move_to(at(6., 3.));
            path.line_to(at(6., 15.));
            for (x, y) in [(18., 6.), (6., 18.)] {
                path.move_to(at(x + 3., y));
                path.arc_to(radius(3.), px(0.), false, true, at(x - 3., y));
                path.arc_to(radius(3.), px(0.), false, true, at(x + 3., y));
            }
            path.move_to(at(18., 9.));
            path.arc_to(radius(9.), px(0.), false, true, at(9., 18.));
            if let Ok(path) = path.build() {
                window.paint_path(path, color);
            }
        },
    )
    .size(px(15.))
    .flex_none()
}

fn sub_label(sub: ProjectSub) -> &'static str {
    match sub {
        ProjectSub::Files => words::sub_files(),
        ProjectSub::Changes => words::sub_changes(),
        ProjectSub::Issues => words::sub_issues(),
        ProjectSub::Prs => words::sub_prs(),
        ProjectSub::Ci => words::sub_ci(),
        ProjectSub::Commits => words::sub_commits(),
    }
}

/// The frame of the repository and Changes toolbars. It wraps, so no control is pushed out
/// of a narrow pane.
pub(super) fn toolbar(theme: &Theme) -> Div {
    div()
        .flex_none()
        .min_h(px(TOOLBAR_HEIGHT))
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(7.))
        .px(px(theme.sizes.page_pad))
        .py(px(10.))
        .border_b_1()
        .border_color(hsla(theme.colors.line))
}

/// The compact refresh action of a sub-tab's header slot. The caller adds the click handler.
pub(super) fn refresh_button(
    theme: &Arc<Theme>,
    id: &'static str,
    label: &'static str,
    busy: bool,
    font: &gpui::Font,
) -> gpui::Stateful<Div> {
    let c = &theme.colors;
    pressable(div().id(id), theme, theme.radii.button)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(28.))
        .rounded(px(theme.radii.button))
        .child(glyph(
            Glyph::Refresh,
            15.,
            1.7,
            if busy { c.faint } else { c.muted },
        ))
        .tooltip(tip(label.into(), theme.clone(), font.clone()))
}

impl ProjectView {
    fn set_sub(&mut self, sub: ProjectSub, window: &mut Window, cx: &mut Context<Self>) {
        self.focus(window, cx);
        self.switch_sub(sub, cx);
    }

    pub(super) fn switch_sub(&mut self, sub: ProjectSub, cx: &mut Context<Self>) {
        if self.sub == sub {
            return;
        }
        self.sub = sub;
        let root = match &self.source {
            ProjectSource::Workspace(root) => Some(root.as_path()),
            _ => None,
        };
        self.changes.sync(root, sub == ProjectSub::Changes, cx);
        #[cfg(feature = "snapshots")]
        let skip_remote = self.snapshot_offline;
        #[cfg(not(feature = "snapshots"))]
        let skip_remote = false;
        if skip_remote {
            #[cfg(feature = "snapshots")]
            {
                const OFFLINE: &str = "Offline snapshot: GitHub CLI not queried.";
                self.issues.set_offline_notice(OFFLINE);
                self.prs.set_offline_notice(OFFLINE);
                self.ci.set_offline_notice(OFFLINE);
            }
        } else {
            self.issues
                .sync(root, &self.repo, sub == ProjectSub::Issues, cx);
            self.prs.sync(root, &self.repo, sub == ProjectSub::Prs, cx);
            self.ci.sync(&self.repo, sub == ProjectSub::Ci, cx);
        }
        self.commits.sync(root, sub == ProjectSub::Commits, cx);
        match sub {
            ProjectSub::Files => self.start_watch(cx),
            _ => {
                self.watch = None;
                self.image.release();
            }
        }
        cx.notify();
    }

    /// The sub-tab switch at the left of the header bar, in the mockup's order.
    pub(super) fn sub_switch(&self, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let c = &theme.colors;
        div()
            .flex()
            .flex_wrap()
            .min_w_0()
            .max_w_full()
            .gap(px(3.))
            .text_size(px(13.))
            .children(ProjectSub::ALL.into_iter().enumerate().map(|(ix, sub)| {
                let active = self.sub == sub;
                div()
                    .id(("project-sub-tab", ix))
                    .flex()
                    .items_center()
                    .px(px(9.))
                    .py(px(6.))
                    .rounded(px(theme.radii.button))
                    .whitespace_nowrap()
                    .cursor_pointer()
                    .map(|el| {
                        if active {
                            el.text_color(hsla(c.ink)).bg(hsla(c.hover))
                        } else {
                            el.text_color(hsla(c.muted))
                                .hover(|el| el.text_color(hsla(c.ink)).bg(hsla(c.quiet)))
                        }
                    })
                    .child(sub_label(sub))
                    .on_click(cx.listener(move |view, _, window, cx| view.set_sub(sub, window, cx)))
            }))
    }

    /// The Project tab header bar, shared across all sub-tabs.
    pub(super) fn header(&self, cx: &mut Context<Self>) -> Div {
        toolbar(&self.theme)
            .child(self.sub_switch(cx))
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(px(self.theme.sizes.text_small))
                    .text_color(hsla(self.theme.colors.muted))
                    .id("project-title")
                    .map(|el| {
                        let repository = match self.sub {
                            ProjectSub::Prs => self.prs.repository(),
                            ProjectSub::Ci => self.ci.repository.as_deref(),
                            _ => None,
                        };
                        if let Some(repository) = repository {
                            el.max_w(px(115.)).child(repository.to_owned()).tooltip(tip(
                                repository.to_owned().into(),
                                self.theme.clone(),
                                self.code.font.clone(),
                            ))
                        } else {
                            el.child(self.title.clone())
                        }
                    }),
            )
            // Branch, sync state and actions stay together at the right, also on a second line.
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_end()
                    .gap(px(7.))
                    .min_w_0()
                    .max_w_full()
                    .ml_auto()
                    .children(self.repo_summary(cx))
                    .children(self.sub_actions(cx))
                    .children(self.remote_actions(cx)),
            )
    }

    /// The header's slot for the shown sub-tab's own actions, placed before Push. A sub-tab
    /// that moves an action to the header returns it from its arm.
    fn sub_actions(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        match self.sub {
            ProjectSub::Files
            | ProjectSub::Changes
            | ProjectSub::Issues
            | ProjectSub::Commits => None,
            ProjectSub::Prs => Some(self.prs.render_toolbar(self, cx).into_any_element()),
            ProjectSub::Ci => (matches!(self.source, ProjectSource::Workspace(_))
                && matches!(self.repo.status(), RepoStatus::Ready(_)))
            .then(|| self.ci.render_toolbar(self, cx)),
        }
    }

    /// Fetch and Push, shown for a readable repository. The branch picker opens from the
    /// branch name in [`Self::repo_summary`].
    fn remote_actions(&self, cx: &mut Context<Self>) -> Option<Div> {
        let ahead = self.repo.state()?.ahead() > 0;
        let theme = &self.theme;
        let busy = self.remotes.busy();
        let faint = hsla(theme.colors.faint);
        Some(
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(px(7.))
                .child(
                    quiet_button(theme, "project-fetch", words::remotes_fetch())
                        .text_size(px(theme.sizes.text_small))
                        .when(busy, |el| el.text_color(faint))
                        .on_click(cx.listener(|view, _, _, cx| view.start_fetch(cx))),
                )
                .child(
                    button(theme, "project-push", words::remotes_push(), ahead)
                        .h(px(ACTION_HEIGHT))
                        .text_size(px(13.))
                        .when(busy, |el| el.text_color(faint))
                        .on_click(cx.listener(|view, _, _, cx| view.start_push(cx))),
                ),
        )
    }

    fn repo_summary(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        match repo_header(&self.source, &self.repo)? {
            RepoHeader::Loading => Some(
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(hsla(c.faint))
                    .text_size(px(s.text_small))
                    .child(words::repo_loading())
                    .into_any_element(),
            ),
            RepoHeader::Unavailable(label) => Some(
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(hsla(c.warn))
                    .text_size(px(s.text_small))
                    .child(label)
                    .into_any_element(),
            ),
            RepoHeader::Ready(ready) => {
                let sep = || div().flex_none().text_color(hsla(c.faint)).child("·");
                // The branch name and commit are one control, which opens the branch picker.
                let color = if self.remotes.busy() { c.faint } else { c.text };
                let mut head = pressable(div().id("project-branches"), theme, theme.radii.button)
                    .flex()
                    .items_center()
                    .gap(px(s.icon_gap))
                    .min_w_0()
                    .px(px(6.))
                    .py(px(6.))
                    .rounded(px(theme.radii.button))
                    .text_size(px(13.))
                    .text_color(hsla(color))
                    .child(branch_icon(hsla(c.muted)))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .when(ready.detached, |el| el.text_color(hsla(c.warn)))
                            .child(ready.head_label),
                    )
                    .tooltip(tip(
                        words::remotes_branches().into(),
                        theme.clone(),
                        self.code.font.clone(),
                    ))
                    .on_click(cx.listener(|view, _, _, cx| view.toggle_branches(cx)));
                if let Some(sha) = ready.short_oid {
                    head = head.child(sep()).child(div().flex_none().child(sha));
                } else if ready.empty {
                    head = head.child(sep()).child(
                        div()
                            .flex_none()
                            .text_color(hsla(c.faint))
                            .child(words::repo_empty()),
                    );
                }
                let mut row = div()
                    .flex()
                    .items_center()
                    .gap(px(7.))
                    .min_w_0()
                    .max_w_full()
                    .text_size(px(s.text_small))
                    .child(head);
                if ready.upstream_gone {
                    row = row.child(pill(theme, words::repo_upstream_gone(), c.warn, c.raised));
                } else {
                    if ready.ahead > 0 {
                        row = row.child(
                            div()
                                .flex_none()
                                .text_color(hsla(c.muted))
                                .child(words::repo_ahead(ready.ahead)),
                        );
                    }
                    if ready.behind > 0 {
                        row = row.child(
                            div()
                                .flex_none()
                                .text_color(hsla(c.muted))
                                .child(words::repo_behind(ready.behind)),
                        );
                    }
                }
                Some(row.into_any_element())
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ReadyHeader {
    head_label: String,
    detached: bool,
    short_oid: Option<String>,
    empty: bool,
    ahead: u64,
    behind: u64,
    upstream_gone: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum RepoHeader {
    Loading,
    Unavailable(&'static str),
    Ready(ReadyHeader),
}

fn unavailable_label(reason: &str) -> &'static str {
    let lower = reason.to_ascii_lowercase();
    if lower.contains("not a git repository") || lower.contains("not inside a git working tree") {
        words::repo_not_git()
    } else {
        words::repo_unavailable()
    }
}

fn repo_header(source: &ProjectSource, repo: &ProjectRepoState) -> Option<RepoHeader> {
    match source {
        ProjectSource::NoRoom | ProjectSource::Loading => return None,
        ProjectSource::Unavailable => {
            return Some(RepoHeader::Unavailable(words::repo_unavailable()));
        }
        ProjectSource::Workspace(_) => {}
    }
    match repo.status() {
        RepoStatus::Idle => None,
        RepoStatus::Loading => Some(RepoHeader::Loading),
        RepoStatus::Unavailable(reason) => Some(RepoHeader::Unavailable(unavailable_label(reason))),
        RepoStatus::Ready(state) => {
            let (head_label, detached) = match state.branch() {
                Some(branch) => (branch.to_owned(), false),
                None => (words::repo_detached().to_owned(), true),
            };
            Some(RepoHeader::Ready(ReadyHeader {
                head_label,
                detached,
                short_oid: state.short_oid().map(str::to_owned),
                empty: state.empty,
                ahead: state.ahead(),
                behind: state.behind(),
                upstream_gone: state.upstream.as_ref().is_some_and(|u| u.gone),
            }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use roomia_core::project_git::{HeadState, RepoState, Upstream};

    fn ready_repo(state: RepoState) -> ProjectRepoState {
        let mut repo = ProjectRepoState::new();
        repo.set_workspace(Some(PathBuf::from("/work")));
        let req = repo.begin_refresh().unwrap();
        repo.apply_result(&req, Ok(state));
        repo
    }

    #[test]
    fn header_reflects_branch_sha_ahead_behind_and_unavailable_states() {
        let ws = ProjectSource::Workspace(PathBuf::from("/work"));
        let empty_repo_state = ProjectRepoState::new();

        assert_eq!(repo_header(&ProjectSource::NoRoom, &empty_repo_state), None);
        assert_eq!(
            repo_header(&ProjectSource::Loading, &empty_repo_state),
            None
        );
        assert_eq!(
            repo_header(&ProjectSource::Unavailable, &empty_repo_state),
            Some(RepoHeader::Unavailable(words::repo_unavailable()))
        );

        let mut loading = ProjectRepoState::new();
        loading.set_workspace(Some(PathBuf::from("/work")));
        assert_eq!(repo_header(&ws, &loading), Some(RepoHeader::Loading));

        let repo = ready_repo(RepoState {
            root: PathBuf::from("/work"),
            head: HeadState::Branch {
                name: "main".to_owned(),
            },
            head_oid: Some("0123456789abcdef".to_owned()),
            upstream: Some(Upstream {
                name: "origin/main".to_owned(),
                ahead: 3,
                behind: 2,
                gone: false,
            }),
            empty: false,
        });
        assert_eq!(
            repo_header(&ws, &repo),
            Some(RepoHeader::Ready(ReadyHeader {
                head_label: "main".to_owned(),
                detached: false,
                short_oid: Some("0123456".to_owned()),
                empty: false,
                ahead: 3,
                behind: 2,
                upstream_gone: false,
            }))
        );

        let detached = ready_repo(RepoState {
            root: PathBuf::from("/work"),
            head: HeadState::Detached,
            head_oid: Some("fedcba9876543210".to_owned()),
            upstream: Some(Upstream {
                name: "origin/old".to_owned(),
                ahead: 0,
                behind: 0,
                gone: true,
            }),
            empty: false,
        });
        assert_eq!(
            repo_header(&ws, &detached),
            Some(RepoHeader::Ready(ReadyHeader {
                head_label: words::repo_detached().to_owned(),
                detached: true,
                short_oid: Some("fedcba9".to_owned()),
                empty: false,
                ahead: 0,
                behind: 0,
                upstream_gone: true,
            }))
        );

        let unborn = ready_repo(RepoState {
            root: PathBuf::from("/work"),
            head: HeadState::Branch {
                name: "main".to_owned(),
            },
            head_oid: None,
            upstream: None,
            empty: true,
        });
        assert_eq!(
            repo_header(&ws, &unborn),
            Some(RepoHeader::Ready(ReadyHeader {
                head_label: "main".to_owned(),
                detached: false,
                short_oid: None,
                empty: true,
                ahead: 0,
                behind: 0,
                upstream_gone: false,
            }))
        );

        let mut not_git = ProjectRepoState::new();
        not_git.set_workspace(Some(PathBuf::from("/work")));
        let req = not_git.begin_refresh().unwrap();
        not_git.apply_result(
            &req,
            Err("git failed (exit status: 128): fatal: not a git repository".into()),
        );
        assert_eq!(
            repo_header(&ws, &not_git),
            Some(RepoHeader::Unavailable(words::repo_not_git()))
        );

        let req2 = not_git.begin_refresh().unwrap();
        not_git.apply_result(&req2, Err("could not run git".into()));
        assert_eq!(
            repo_header(&ws, &not_git),
            Some(RepoHeader::Unavailable(words::repo_unavailable()))
        );
    }
}
