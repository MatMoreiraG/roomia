use super::*;

impl SettingsWindow {
    pub(super) fn toggle_dropdown(
        &mut self,
        which: TopCard,
        has_items: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dropdown.toggle(which, has_items);
        if self.dropdown.open().is_some() {
            // Escape reaches the dropdown, not the row under it.
            self.menu_focus.focus(window, cx);
        }
        cx.notify();
    }

    pub(super) fn close_dropdown(&mut self, cx: &mut Context<Self>) {
        if self.dropdown.close() {
            cx.notify();
        }
    }

    /// While a dropdown is open: an invisible layer over the window that closes it on a click
    /// outside the list or on Escape. The list itself is drawn above it.
    pub(super) fn menu_backdrop(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        self.dropdown.open()?;
        Some(
            div()
                .id("top-menu-backdrop")
                .absolute()
                .inset_0()
                .track_focus(&self.menu_focus)
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                    if event.keystroke.key == "escape" {
                        this.close_dropdown(cx);
                    }
                }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.close_dropdown(cx)),
                )
                .occlude()
                .into_any_element(),
        )
    }

    /// Opens a sub-tab, reading what its file needs the way the old page tabs did.
    fn open_sub(&mut self, sub: SubTab, cx: &mut Context<Self>) {
        let old_page = self.view.page;
        let old_misc = self.misc_tab;
        self.view.show_sub(sub);
        self.dropdown.close();
        self.untrust_confirm = None;
        let page = sub.page();
        if let Some(misc) = sub.misc_tab() {
            self.misc_tab = misc;
        }
        if matches!(page, Page::General | Page::Room) && old_page != page {
            self.read_known(cx);
        }
        if page == Page::Room {
            self.read_room_page(false, cx);
        } else if page == Page::Models && (old_page != page || self.models_ui.catalogs.is_none()) {
            self.read_models_page(false, cx);
        } else if page == Page::Appearance {
            self.refresh_theme_files(cx);
        } else if page == Page::Misc && (old_page != page || old_misc != self.misc_tab) {
            self.read_misc(false, cx);
        }
        cx.notify();
    }

    /// The window's content: the tabs and a close button over the open sub-tab.
    pub(super) fn page_view(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let bar = div()
            .h(px(s.bar_height))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(s.tiny))
            .px(px(s.pad_small))
            .bg(hsla(theme.backdrop(c.bar)))
            .border_b_1()
            .border_color(hsla(c.line))
            .children(Tab::ALL.into_iter().map(|tab| {
                let active = tab == self.view.tab;
                div()
                    .id(SharedString::from(format!("settings-page-{}", tab.label())))
                    .h(px(s.row_height))
                    .px(px(s.pad_small + s.tiny))
                    .rounded(px(theme.radii.row))
                    .flex()
                    .items_center()
                    .text_size(px(s.text_label))
                    .cursor_pointer()
                    .text_color(hsla(if active { c.text } else { c.faint }))
                    .when(active, |el| el.bg(hsla(c.raised)))
                    .when(!active, |el| {
                        el.hover(|style| style.bg(hsla(c.hover)).text_color(hsla(c.text)))
                    })
                    .child(tab.label())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let sub = this.view.remembered_sub(tab);
                        this.open_sub(sub, cx);
                    }))
            }))
            .child(div().flex_1())
            .child(
                button(&theme, "settings-accounts", words::accounts(), false).on_click(
                    cx.listener(|this, _, window, cx| {
                        // Sign in lives in the main window; closing Settings brings it back.
                        if this.main.update(cx, |app, cx| app.open_login(cx)).is_ok() {
                            window.remove_window();
                        }
                    }),
                ),
            )
            .child(
                self.icon_button("close-settings", Icon::Close, cx)
                    .on_click(cx.listener(|_, _, window, _| window.remove_window())),
            );
        let strip = self.view.tab.has_strip().then(|| {
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(s.tiny))
                .px(px(s.pad_small))
                .h(px(s.bar_height))
                .bg(hsla(theme.backdrop(c.bar)))
                .border_b_1()
                .border_color(hsla(c.line_soft))
                .children(self.view.tab.subs().iter().copied().map(|sub| {
                    let active = sub == self.view.sub;
                    div()
                        .id(SharedString::from(format!("settings-sub-{:?}", sub)))
                        .h(px(s.row_height))
                        .px(px(s.pad_small + s.tiny))
                        .rounded(px(theme.radii.row))
                        .flex()
                        .items_center()
                        .text_size(px(s.text_label))
                        .cursor_pointer()
                        .text_color(hsla(if active { c.text } else { c.faint }))
                        .when(active, |el| el.bg(hsla(c.raised)))
                        .when(!active, |el| {
                            el.hover(|style| style.bg(hsla(c.hover)).text_color(hsla(c.text)))
                        })
                        .child(sub.label())
                        .on_click(cx.listener(move |this, _, _, cx| this.open_sub(sub, cx)))
                }))
        });
        let body = match self.view.sub.page() {
            Page::General | Page::Appearance => self.file_page(self.view.sub, cx),
            Page::Models => self.models_page(cx),
            Page::Performance => self.performance_page(self.view.sub, cx),
            Page::Room => self.room_page_view(self.view.sub, window, cx),
            Page::Misc => self.misc_page(cx),
            Page::About => self.about_page(cx),
        };
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(bar)
            .children(strip)
            .child(body)
            .into_any_element()
    }
}

impl RoomiaApp {
    /// The gear in the sidebar: opens Settings in its own window, or focuses that window when
    /// it is already open. A closed window's handle fails to update, so a stale one is replaced.
    /// Either way the Room page shows the room selected now.
    pub(in crate::views) fn toggle_settings(&mut self, cx: &mut Context<Self>) {
        self.dropdown.close();
        let room = self.shell.selected().map(Path::to_owned);
        if let Some(handle) = self.settings_window
            && handle
                .update(cx, |settings, window, cx| {
                    settings.show_room(room.clone(), cx);
                    window.activate_window();
                })
                .is_ok()
        {
            return;
        }
        self.settings_window = None;
        let start = SettingsWindowStart {
            room,
            theme: self.theme.clone(),
            theme_note: self.theme_note.clone(),
            fonts: self.fonts.clone(),
            settings: self.settings.clone(),
            settings_file: self.settings_file.clone(),
            settings_problem: self.settings_problem.clone(),
            hardware: self.hardware.clone(),
            hardware_path: self.hardware_path.clone(),
            auto_status: self.auto_status.clone(),
            theme_path: self.theme_path.clone(),
            theme_overridden: self.theme_overridden,
            file_poll_wake: self.file_poll_wake.clone(),
            settings_source: SettingsSource::new(self.settings_path.clone()),
            main: cx.entity().downgrade(),
        };
        let bounds = Bounds::centered(None, size(px(1024.), px(700.)), cx);
        let opened = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(520.), px(440.))),
                is_resizable: true,
                titlebar: Some(TitlebarOptions {
                    title: Some(SharedString::from(words::window_title())),
                    ..Default::default()
                }),
                // Floating makes GPUI parent the window to the focused one on Wayland, which is
                // what makes Hyprland float it. The own app id allows a windowrule as well.
                kind: WindowKind::Floating,
                app_id: Some("roomia-settings".into()),
                ..Default::default()
            },
            move |_, cx| cx.new(|cx| SettingsWindow::new(start, cx)),
        );
        match opened {
            Ok(window) => self.settings_window = Some(window),
            Err(error) => eprintln!("could not open the settings window: {error:#}"),
        }
    }
}
