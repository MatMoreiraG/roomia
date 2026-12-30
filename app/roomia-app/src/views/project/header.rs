use super::*;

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
        .min_h(px(50.))
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(7.))
        .px(px(theme.sizes.page_pad))
        .py(px(10.))
        .border_b_1()
        .border_color(hsla(theme.colors.line))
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
                    .child(self.title.clone()),
            )
            // Branch, sync state and Push stay together at the right, also on a second line.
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
                    .children(self.repo_summary())
                    .children(self.remote_actions(cx)),
            )
    }

    /// The branch picker, Fetch and Push, shown for a readable repository.
    fn remote_actions(&self, cx: &mut Context<Self>) -> Option<Div> {
        let ahead = self.repo.state()?.ahead() > 0;
        let theme = &self.theme;
        let busy = self.remotes.busy();
        let action = |id: &'static str, label: &'static str, primary: bool| {
            button(theme, id, label, primary)
                .h(px(theme.sizes.button))
                .text_size(px(theme.sizes.text_small))
                .when(busy, |el| el.text_color(hsla(theme.colors.faint)))
        };
        Some(
            div()
                .flex()
                .flex_none()
                .gap(px(theme.sizes.icon_gap))
                .child(
                    action("project-branches", words::remotes_branches(), false)
                        .on_click(cx.listener(|view, _, _, cx| view.toggle_branches(cx))),
                )
                .child(
                    action("project-fetch", words::remotes_fetch(), false)
                        .on_click(cx.listener(|view, _, _, cx| view.start_fetch(cx))),
                )
                .child(
                    action("project-push", words::remotes_push(), ahead)
                        .on_click(cx.listener(|view, _, _, cx| view.start_push(cx))),
                ),
        )
    }

    fn repo_summary(&self) -> Option<AnyElement> {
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
                let mut row = div()
                    .flex()
                    .items_center()
                    .gap(px(s.icon_gap))
                    .min_w_0()
                    .max_w_full()
                    .text_size(px(s.text_small));
                if ready.detached {
                    row = row.child(
                        div()
                            .flex_none()
                            .text_color(hsla(c.warn))
                            .child(ready.head_label),
                    );
                } else {
                    row = row.child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(hsla(c.text))
                            .child(ready.head_label),
                    );
                }
                if let Some(sha) = ready.short_oid {
                    row = row.child(sep()).child(
                        div()
                            .flex_none()
                            .font(self.code.font.clone())
                            .text_color(hsla(c.muted))
                            .child(sha),
                    );
                } else if ready.empty {
                    row = row.child(sep()).child(
                        div()
                            .flex_none()
                            .text_color(hsla(c.faint))
                            .child(words::repo_empty()),
                    );
                }
                if ready.upstream_gone {
                    row = row.child(sep()).child(pill(
                        theme,
                        words::repo_upstream_gone(),
                        c.warn,
                        c.raised,
                    ));
                } else if ready.ahead > 0 || ready.behind > 0 {
                    row = row.child(sep());
                    if ready.ahead > 0 {
                        row = row.child(
                            div()
                                .flex_none()
                                .text_color(hsla(c.accent))
                                .child(words::repo_ahead(ready.ahead)),
                        );
                    }
                    if ready.behind > 0 {
                        row = row.child(
                            div()
                                .flex_none()
                                .text_color(hsla(c.warn))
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
