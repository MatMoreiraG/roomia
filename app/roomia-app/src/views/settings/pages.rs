use super::*;
use roomia_i18n::t;

impl SettingsWindow {
    /// The rooms hidden from the sidebar (`sidebar.hidden_rooms`, set by the room menu's Hide),
    /// each with Show. The names come from the main window's last registry read.
    fn hidden_rooms_section(&self, cx: &mut Context<Self>) -> gpui::Div {
        let theme = self.theme.clone();
        let c = &theme.colors;
        let hidden = self.hidden_rooms.clone();
        div()
            .flex()
            .flex_col()
            .child(self.settings_section_header(room_text::HIDDEN_ROOMS))
            .when(hidden.is_empty(), |el| {
                // How to hide a room is help, behind the "?".
                el.child(div().py(px(11.0)).child(self.row_text(
                    t("settings_window.no_hidden_rooms", "No hidden rooms").into(),
                    None,
                    false,
                    room_text::HIDDEN_NONE,
                )))
            })
            .children(hidden.into_iter().enumerate().map(|(index, (key, label))| {
                // The same line and spacing as a setting row (`row_frame`).
                div()
                    .flex()
                    .items_center()
                    .gap(px(16.0))
                    .py(px(11.0))
                    .border_b_1()
                    .border_color(hsla(c.line))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(px(13.0))
                            .text_color(hsla(c.text))
                            .child(label),
                    )
                    .child(
                        button(
                            &theme,
                            ElementId::NamedInteger("settings-show-room".into(), index as u64),
                            room_text::SHOW,
                            false,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let key = key.clone();
                            let _ = this
                                .main
                                .update(cx, |app, cx| app.show_hidden_room(key, cx));
                            cx.notify();
                        })),
                    )
            }))
    }

    /// A page for one file: its title and header, then a row per setting.
    pub(super) fn file_page(&self, sub: SubTab, cx: &mut Context<Self>) -> AnyElement {
        let page = sub.page();
        // The index stays the row's place in the whole page, so a split keeps every row's id.
        let rows: Vec<(usize, Row)> = match page {
            Page::General => settings_view::general_rows(),
            _ => settings_view::appearance_rows(),
        }
        .into_iter()
        .enumerate()
        .filter(|(_, row)| match page {
            // The settings.json rows split by key (`settings_key_sub_tab`), so a split
            // keeps every row's id.
            Page::General => settings_view::settings_key_sub_tab(row.key) == sub,
            _ => row.advanced == sub.is_advanced(),
        })
        .collect();
        let mut list = div()
            .id(SharedString::from(format!(
                "settings-rows-{}",
                page.label()
            )))
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px(px(FILE_PAGE_INSET))
            .pb(px(FILE_PAGE_INSET))
            .children(
                rows.into_iter()
                    .map(|(index, row)| self.setting_row(page, index, row, cx)),
            );
        // The rooms hidden from the sidebar used to be the Rooms tab; they live under App and rooms.
        if sub == SubTab::AppAndRooms {
            list = list.child(self.hidden_rooms_section(cx));
        }
        self.file_frame(page, sub.label(), list, cx)
    }

    /// A page backed by a file: its title, the file's header and the scrolling list.
    pub(in super::super) fn file_frame(
        &self,
        page: Page,
        title: impl IntoElement,
        list: impl IntoElement,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(hsla(theme.backdrop(c.base)))
            .child(
                div()
                    .flex_none()
                    .px(px(FILE_PAGE_INSET))
                    .pt(px(20.0))
                    .pb(px(8.0))
                    .text_size(px(s.h2))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(c.ink))
                    .child(title),
            )
            .child(self.file_header(page, cx))
            .child(list)
            .into_any_element()
    }

    /// The Performance page: `level` of hardware.toml, the Graphics card row (a settings.json
    /// key), then the `[custom]` knob pins under a Custom header.
    pub(super) fn performance_page(&self, sub: SubTab, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let c = &theme.colors;
        let mut list = div()
            .id("settings-rows-Performance")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px(px(FILE_PAGE_INSET))
            .pb(px(FILE_PAGE_INSET));
        let mut custom_header_shown = false;
        for (index, row) in settings_view::performance_rows()
            .into_iter()
            .enumerate()
            .filter(|(_, row)| row.advanced == sub.is_advanced())
        {
            if row.key.starts_with("custom.") && !custom_header_shown {
                custom_header_shown = true;
                list = list.child(self.settings_section_header(words::custom_overrides()));
            }
            list = list.child(self.setting_row(Page::Performance, index, row, cx));
        }
        // The Auto mode's status line, under the setting rows: live, read at render.
        let status = self
            .auto_status
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        if !status.is_empty() && !sub.is_advanced() {
            // The mockup's paragraph under the rows.
            list = list.child(
                div()
                    .pt(px(10.0))
                    .text_size(px(14.0))
                    .line_height(gpui::relative(1.6))
                    .text_color(hsla(c.muted))
                    .child(status),
            );
        }
        self.file_frame(Page::Performance, sub.label(), list, cx)
    }
}
