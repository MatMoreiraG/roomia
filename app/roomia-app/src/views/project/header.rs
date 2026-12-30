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
}
