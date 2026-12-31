use super::*;

impl SettingsWindow {
    /// Asks GitHub for the newest release on a background thread; the button stays disabled until
    /// the answer is in.
    fn check_updates(&mut self, cx: &mut Context<Self>) {
        if self.checking_updates {
            return;
        }
        self.checking_updates = true;
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move { updates::check(&Curl, &updates::BUILD) })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.checking_updates = false;
                app.update_check = Some(outcome);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// The build line, Check for updates and a disabled Update, and the check's result line.
    pub(super) fn about_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let checking = self.checking_updates;
        let check = button(&theme, "check-updates", words::check_for_updates(), false)
            .when(checking, |el| el.opacity(0.5).cursor_default())
            .when(!checking, |el| {
                el.on_click(cx.listener(|this, _, _, cx| this.check_updates(cx)))
            });
        let update = button(&theme, "update-app", words::update(), false)
            .opacity(0.5)
            .cursor_default()
            .tooltip(wrapped_tip(
                updates::update_button_tooltip(updates::PACKAGE_MANAGER).into(),
                theme.clone(),
                self.fonts.ui.clone(),
                360.,
            ));
        let download = div()
            .id("download-page")
            .cursor_pointer()
            .text_size(px(s.text_small))
            .text_color(hsla(c.accent_2))
            .hover(|style| style.underline())
            .child(updates::download_page_label())
            .on_click(cx.listener(|_, _, _, cx| cx.open_url(updates::DOWNLOAD_PAGE_URL)));
        let result = if checking {
            Some((words::checking().to_owned(), c.muted))
        } else {
            self.update_check.as_ref().map(|outcome| {
                let color = match outcome {
                    UpdateOutcome::UpToDate => c.good,
                    UpdateOutcome::Newer(_) => c.accent,
                    UpdateOutcome::NoReleases | UpdateOutcome::Failed(_) => c.muted,
                };
                (outcome.text(), color)
            })
        };
        div()
            .id("settings-about")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(s.pad_small))
            .px(px(FILE_PAGE_INSET))
            .pt(px(20.0))
            .bg(hsla(theme.backdrop(c.base)))
            .child(
                div()
                    .text_size(px(s.h2))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(c.ink))
                    .child(settings_view::text::about()),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(s.small))
                    .child(
                        div()
                            .text_size(px(16.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(hsla(c.text))
                            .child(settings_view::text::about_version(updates::BUILD.version)),
                    )
                    .child(
                        div()
                            .flex_none()
                            .px(px(s.small))
                            .py(px(1.0))
                            .rounded(px(theme.radii.button))
                            .border_1()
                            .border_color(hsla(c.line))
                            .text_size(px(s.text_small))
                            .text_color(hsla(c.muted))
                            .child(settings_view::text::stage_label(
                                roomia_core::stage::CURRENT,
                            )),
                    ),
            )
            .child(
                div()
                    .font(self.fonts.mono.clone())
                    .text_color(hsla(c.text))
                    .child(updates::BUILD.line()),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.muted))
                    .child(settings_view::text::about_version_meaning(
                        updates::BUILD.version,
                    ))
                    .when(updates::BUILD.tag != updates::UNKNOWN, |el| {
                        el.child(settings_view::text::about_build_release_tag(
                            updates::BUILD.tag,
                        ))
                    })
                    .child(settings_view::text::about_release_tag_meaning()),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(s.pad_small))
                    .child(check)
                    .child(update)
                    .child(download),
            )
            .when_some(result, |el, (text, color)| {
                el.child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(color))
                        .child(text),
                )
            })
            .into_any_element()
    }
}
