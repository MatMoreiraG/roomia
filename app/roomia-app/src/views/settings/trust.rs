use super::*;

impl SettingsWindow {
    /// Removes trust for a folder off the UI thread after confirmation, then reloads the list.
    fn remove_trusted_folder(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.untrust_confirm = None;
        if self.view.busy {
            return;
        }
        let source = self.misc_source();
        let read_id = self.misc_read_id;
        let shown = self.short(&path);
        self.view.busy = true;
        self.view.status = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let wanted = source.clone();
            let (result, read) = cx
                .background_executor()
                .spawn(async move {
                    let result = settings_view::remove_trusted_folder(&path);
                    let read = result.is_ok().then(|| Arc::new(wanted.read()));
                    (result, read)
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.view.busy = false;
                if app.view.page == Page::Misc
                    && app.misc_tab == MiscTab::Trust
                    && app.misc_read_id == read_id
                {
                    match result {
                        Ok(_) => {
                            app.misc_read = read;
                            app.view.status = Some(Status::Done(words::untrust_done(&shown)));
                        }
                        Err(error) => {
                            app.view.status = Some(Status::Problem(words::untrust_failed(
                                &format!("{error:#}"),
                            )));
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Confirmation modal before removing a folder from the trusted list.
    pub(super) fn untrust_modal(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let path = self.untrust_confirm.as_ref()?;
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let confirm_path = path.clone();
        let confirm = button(&theme, "untrust-confirm", words::untrust_confirm(), true).on_click(
            cx.listener(move |this, _, _, cx| {
                this.remove_trusted_folder(confirm_path.clone(), cx);
            }),
        );
        let cancel = button(&theme, "untrust-cancel", words::cancel(), false).on_click(
            cx.listener(|this, _, _, cx| {
                this.untrust_confirm = None;
                cx.notify();
            }),
        );
        let card = div()
            .flex()
            .flex_col()
            .gap(px(s.pad_small))
            .max_w(px(520.0))
            .p(px(s.pad))
            .rounded(px(theme.radii.card))
            .border_1()
            .border_color(hsla(c.accent))
            .bg(hsla(c.raised))
            .child(
                div()
                    .text_size(px(s.text_label))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(words::untrust_title()),
            )
            .child(
                div()
                    .font(self.fonts.mono.clone())
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.text))
                    .child(path.display().to_string()),
            )
            .child(
                div()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.muted))
                    .child(words::untrust_body()),
            )
            .child(
                div()
                    .flex()
                    .gap(px(s.pad_small))
                    .child(confirm)
                    .child(cancel),
            );
        Some(
            div()
                .id("untrust-modal")
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .track_focus(&self.untrust_focus)
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                    if event.keystroke.key == "escape" {
                        this.untrust_confirm = None;
                        cx.notify();
                    }
                }))
                .on_mouse_down(MouseButton::Left, |_, _, _| {})
                .occlude()
                .child(div().absolute().inset_0().bg(hsla(c.base)).opacity(0.7))
                .child(card)
                .into_any_element(),
        )
    }
}
