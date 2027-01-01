use super::*;

impl SettingsWindow {
    pub(super) fn icon_button(
        &self,
        id: &'static str,
        glyph: Icon,
        _cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let theme = &self.theme;
        div()
            .id(id)
            .focusable()
            .tab_stop(true)
            .focus_visible(|style| style.bg(hsla(theme.colors.hover)))
            .size(px(theme.sizes.button))
            .rounded(px(theme.radii.button))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(|style| style.bg(hsla(theme.colors.hover)))
            .child(icon(glyph, theme.sizes.icon, theme.colors.muted))
    }

    pub(super) fn short(&self, path: &Path) -> String {
        crate::state::room::short_path(path, self.home.as_deref())
    }

    pub(super) fn settings_section_header(&self, label: impl Into<SharedString>) -> gpui::Div {
        let s = &self.theme.sizes;
        let c = &self.theme.colors;
        div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .py(px(11.0))
            .text_size(px(s.text_small))
            .text_color(hsla(c.muted))
            .child(label.into())
            .child(div().h(px(1.0)).bg(hsla(c.line_soft)))
    }

    /// The value in use and whether the file sets it.
    pub(super) fn row_value(&self, page: Page, key: &str) -> (String, bool) {
        match page {
            Page::Appearance if key == THEME_FILE_KEY => {
                let choice = if self.theme_overridden {
                    &self.settings.theme_file
                } else {
                    &self.theme_choice
                };
                (choice.clone(), false)
            }
            Page::General => (
                settings_view::general_value(&self.settings, key),
                self.settings_file
                    .as_ref()
                    .is_some_and(|file| file.explicit(key).is_some()),
            ),
            Page::Performance if key == settings_view::GPU_KEY => (
                settings_view::gpu_value(&self.settings),
                self.settings_file
                    .as_ref()
                    .is_some_and(|file| file.explicit(key).is_some()),
            ),
            Page::Performance => (
                performance_value(&self.hardware, key),
                self.hardware_file
                    .as_ref()
                    .is_some_and(|file| file.get(key).is_some()),
            ),
            _ => (
                settings_view::appearance_value(&self.theme, key),
                self.appearance_file.as_ref().is_some_and(|file| {
                    if key == ICONS_KEY {
                        settings_view::icons_explicit(file)
                    } else {
                        file.get(key).is_some()
                    }
                }),
            ),
        }
    }

    pub(super) fn setting_row(
        &self,
        page: Page,
        index: usize,
        row: Row,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (value, explicit) = self.row_value(page, row.key);
        let key = row.key;
        // An override is state the control depends on, so it stays in view; the rest is help.
        let overridden = key == THEME_FILE_KEY && self.theme_overridden;
        let help = if overridden { "" } else { row.help };
        let text = self
            .row_text(row.label.into(), None, row.restart, help)
            .when(overridden, |el| {
                el.child(
                    div()
                        .text_size(px(self.theme.sizes.text_small))
                        .text_color(hsla(self.theme.colors.muted))
                        .child(words::theme_overridden()),
                )
            });
        let tip = wrapped_tip(key.into(), self.theme.clone(), self.fonts.ui.clone(), 360.);
        let text = div()
            .id(ElementId::Name(format!("settings-key-{key}").into()))
            .flex_1()
            .min_w_0()
            .tooltip(tip)
            .child(text);
        let control = self.row_control(page, row, &value, cx);
        let reset = explicit.then(|| {
            let id = ElementId::NamedInteger("settings-reset".into(), index as u64);
            let on_click = cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                this.save_setting(page, key, Change::Reset, false, cx)
            });
            self.reset_link(id).on_click(on_click)
        });
        self.row_frame(text, reset, control)
    }

    /// A row's left side: the label, a "?" that shows the help on hover, and a marker if any. The
    /// setting's key stays out of the row; callers put it in the row's hover tooltip.
    pub(super) fn row_text(
        &self,
        label: SharedString,
        marker: Option<gpui::Div>,
        restart: bool,
        help: &'static str,
    ) -> gpui::Div {
        let s = &self.theme.sizes;
        let c = &self.theme.colors;
        let help_mark = (!help.is_empty()).then(|| {
            let tip = wrapped_tip(help.into(), self.theme.clone(), self.fonts.ui.clone(), 360.);
            div()
                .id(SharedString::from(format!("settings-help-{label}")))
                .flex_none()
                .size(px(14.))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(self.theme.radii.pill))
                .border_1()
                .border_color(hsla(c.line))
                .text_size(px(s.text_small))
                .text_color(hsla(c.faint))
                .hover(|style| style.bg(hsla(c.hover)).text_color(hsla(c.ink)))
                .tooltip(tip)
                .child("?")
        });
        div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(s.icon_gap))
                    .child(
                        div()
                            .text_size(px(13.))
                            .text_color(hsla(c.text))
                            .child(label),
                    )
                    .children(help_mark)
                    .children(marker)
                    .when(restart, |el| {
                        el.child(
                            div()
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.faint))
                                .child(words::applies_after_restart()),
                        )
                    }),
            )
    }

    /// The Reset link of a row that has something to reset.
    pub(super) fn reset_link(&self, id: ElementId) -> gpui::Stateful<gpui::Div> {
        let s = &self.theme.sizes;
        let c = &self.theme.colors;
        div()
            .id(id)
            .focusable()
            .tab_stop(true)
            .focus_visible(|style| style.underline())
            .flex_none()
            .cursor_pointer()
            .text_size(px(s.text_small))
            .text_color(hsla(c.accent_2))
            .hover(|style| style.text_color(hsla(c.text)))
            .child(words::reset())
    }

    /// A setting row: its text, the Reset link when there is one, and its control.
    pub(super) fn row_frame(
        &self,
        text: impl IntoElement,
        reset: Option<impl IntoElement>,
        control: AnyElement,
    ) -> AnyElement {
        let c = &self.theme.colors;
        div()
            .flex()
            .items_center()
            .gap(px(16.0))
            .py(px(11.0))
            .border_b_1()
            .border_color(hsla(c.line_soft))
            .child(text)
            .children(reset)
            .child(
                div()
                    .flex_none()
                    .w(px(240.0))
                    .max_w(gpui::relative(0.55))
                    .child(control),
            )
            .into_any_element()
    }
}
