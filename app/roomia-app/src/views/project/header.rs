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
        self.issues.sync(root, sub == ProjectSub::Issues, cx);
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
        let s = &theme.sizes;
        let c = &theme.colors;
        div()
            .flex()
            .flex_none()
            .h(px(s.button))
            .rounded(px(theme.radii.button))
            .overflow_hidden()
            .border_1()
            .border_color(hsla(c.line))
            .text_size(px(s.text_small))
            .children(ProjectSub::ALL.into_iter().enumerate().map(|(ix, sub)| {
                let active = self.sub == sub;
                div()
                    .id(("project-sub-tab", ix))
                    .flex()
                    .items_center()
                    .px(px(s.pad_small))
                    .cursor_pointer()
                    .text_color(hsla(if active { c.text } else { c.muted }))
                    .bg(hsla(if active { c.raised } else { c.bar }))
                    .when(ix > 0, |el| el.border_l_1().border_color(hsla(c.line)))
                    .hover(|el| el.bg(hsla(c.hover)))
                    .child(sub_label(sub))
                    .on_click(cx.listener(move |view, _, window, cx| view.set_sub(sub, window, cx)))
            }))
    }

    /// The message shown by a sub-tab that has no content yet.
    pub(super) fn sub_empty(&self, text: &'static str) -> Div {
        div()
            .flex_none()
            .px(px(self.theme.sizes.pad))
            .py(px(self.theme.sizes.pad_small))
            .text_color(hsla(self.theme.colors.faint))
            .child(text)
    }

    /// The bar over both sub-tabs.
    pub(super) fn header_bar(&self) -> Div {
        let s = &self.theme.sizes;
        div()
            .flex_none()
            .h(px(s.bar_height))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(s.pad_small))
            .px(px(s.pad))
            .border_b_1()
            .border_color(hsla(self.theme.colors.line))
    }

    pub(super) fn breadcrumb(&self, root: &Path, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let root_name = root
            .file_name()
            .unwrap_or(root.as_os_str())
            .to_string_lossy();
        let dir = self.listing.dir();
        let open = self.listing.file().is_some();
        // The crumbs follow the listing; the file ends them only when it is in the folder shown.
        let file =
            self.listing
                .file()
                .map(OpenFile::path)
                .and_then(|path| match path.rsplit_once('/') {
                    Some((parent, name)) => (parent == dir).then_some(name),
                    None => dir.is_empty().then_some(path),
                });
        let crumbs = std::iter::once(("", root_name.as_ref()))
            .chain(
                dir.match_indices('/')
                    .map(|(end, _)| &dir[..end])
                    .chain((!dir.is_empty()).then_some(dir))
                    .map(|path| (path, path.rsplit('/').next().unwrap_or(path))),
            )
            .map(|(path, label)| (path, label, false))
            .chain(file.map(|name| ("", name, true)));
        div()
            .flex()
            .items_center()
            .gap(px(s.tiny))
            .min_w_0()
            .overflow_hidden()
            .children(crumbs.enumerate().map(|(ix, (path, label, is_file))| {
                let current = is_file || (path == dir && !open);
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
}
