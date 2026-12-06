//! The Settings view, opened from the gear at the foot of the sidebar. It takes the centre of the
//! window; one page per file. Every save goes through roomia-core, which checks the new content
//! and refuses to overwrite an edit made on disk since the read (`roomia_core::settings`).

use std::path::{Path, PathBuf};

use gpui::{
    AnyElement, BoxShadow, Context, ElementId, FontWeight, InteractiveElement, IntoElement,
    KeyDownEvent, MouseButton, ParentElement, SharedString, Styled, Window, deferred, div,
    prelude::*, px,
};
use roomia_core::settings::{SaveError, SettingsFile, TomlFile};

use super::{
    RoomiaApp,
    widgets::{Icon, button, hsla, toggle},
};
use crate::{
    state::{
        dropdown::TopCard,
        line_input::{LineInput, Outcome},
        settings_view::{
            self, APPEARANCE, Change, Page, Row, RowKind, SettingsView, Status, Value,
        },
    },
    theme::{Loaded, Theme},
};

/// What a background save gives back.
enum Saved {
    General(Result<SettingsFile, SaveError>),
    Appearance(Result<TomlFile, SaveError>),
}

impl RoomiaApp {
    pub(super) fn toggle_settings(&mut self, cx: &mut Context<Self>) {
        if self.settings_view.take().is_none() {
            self.settings_view = Some(SettingsView::new());
        } else {
            self.focus_pending = true;
        }
        self.dropdown.close();
        cx.notify();
    }

    pub(super) fn settings_page_view(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(view) = &self.settings_view else {
            return div().into_any_element();
        };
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
            .when(!self.sidebar_open, |el| {
                el.child(
                    self.icon_button("open-sidebar-settings", Icon::Side, cx)
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_sidebar(cx))),
                )
            })
            .children(Page::ALL.into_iter().map(|page| {
                let active = page == view.page;
                div()
                    .id(SharedString::from(format!(
                        "settings-page-{}",
                        page.label()
                    )))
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
                    .child(page.label())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(view) = &mut this.settings_view {
                            view.show(page);
                        }
                        this.dropdown.close();
                        cx.notify();
                    }))
            }))
            .child(div().flex_1())
            .child(
                self.icon_button("close-settings", Icon::Close, cx)
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_settings(cx))),
            );
        let body = match view.page {
            Page::General => self.file_page(Page::General, window, cx),
            Page::Appearance => self.file_page(Page::Appearance, window, cx),
            Page::Room => later(
                &theme,
                "The room's settings, compared with its profile, come with the profile redesign \
                 (plan slices 5 and 6). Until then use room.toml or `roomia profile set`.",
            ),
            Page::Misc => later(
                &theme,
                "Budgets, routing, accounts and trust come in plan slice 7. Until then use \
                 `roomia limits`, routing.toml, `roomia account` and `roomia trust`.",
            ),
        };
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(bar)
            .child(body)
            .into_any_element()
    }

    /// A page for one file: its header, then a row per setting.
    fn file_page(&self, page: Page, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let rows: Vec<Row> = match page {
            Page::General => settings_view::general_rows(),
            _ => APPEARANCE.to_vec(),
        };
        let list = div()
            .id(SharedString::from(format!(
                "settings-rows-{}",
                page.label()
            )))
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px(px(s.pad + s.small))
            .pb(px(s.pad))
            .children(
                rows.into_iter()
                    .enumerate()
                    .map(|(index, row)| self.setting_row(page, index, row, cx)),
            );
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(hsla(theme.backdrop(c.base)))
            .child(self.file_header(page, cx))
            .child(list)
            .into_any_element()
    }

    fn page_path(&self, page: Page) -> Option<PathBuf> {
        match page {
            Page::General => self.settings_path.clone(),
            Page::Appearance => self.theme_path.clone(),
            Page::Room | Page::Misc => None,
        }
    }

    /// Path, Open in editor, Reload and a status line (saved, changed on disk, or why the file is
    /// not applied).
    fn file_header(&self, page: Page, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let path = self.page_path(page);
        let exists = path.as_deref().is_some_and(Path::is_file);
        let shown: SharedString = match &path {
            Some(path) => self.short(path).into(),
            None => "no config folder (HOME or XDG_CONFIG_HOME is not set)".into(),
        };
        let view = self.settings_view.as_ref();
        let (status, color): (Option<String>, _) = match view.and_then(|view| view.status.clone()) {
            Some(Status::Saved(label)) => (Some(format!("Saved: {label}.")), c.good),
            Some(Status::Reloaded) => (Some("Read again from disk.".into()), c.faint),
            Some(Status::Problem(problem)) => (Some(problem), c.bad),
            Some(Status::Conflict { .. }) => (
                Some("The file changed on disk since it was read.".into()),
                c.warn,
            ),
            None => (self.file_problem(page), c.bad),
        };
        let conflict = matches!(
            view.and_then(|view| view.status.as_ref()),
            Some(Status::Conflict { .. })
        );
        let note = match page {
            Page::General => self
                .settings_file
                .as_ref()
                .filter(|file| !file.unknown().is_empty())
                .map(|file| format!("Kept as written, not read: {}.", file.unknown().join(", "))),
            _ => None,
        }
        .or_else(|| (!exists).then(|| "No file yet: the first save creates it.".to_owned()));
        let open_path = path.clone();
        div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(s.small))
            .px(px(s.pad + s.small))
            .py(px(s.pad_small + s.tiny))
            .border_b_1()
            .border_color(hsla(c.line_soft))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(s.pad_small))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .font(self.fonts.mono.clone())
                            .text_size(px(s.text_small))
                            .text_color(hsla(c.muted))
                            .child(shown),
                    )
                    .when(exists, |el| {
                        el.child(
                            button(&theme, "settings-open-file", "Open in editor", false).on_click(
                                cx.listener(move |_, _, _, cx| {
                                    if let Some(path) = &open_path {
                                        cx.open_with_system(path);
                                    }
                                }),
                            ),
                        )
                    })
                    .child(
                        button(&theme, "settings-reload", "Reload", false).on_click(
                            cx.listener(move |this, _, _, cx| this.reload_page(page, cx)),
                        ),
                    ),
            )
            .when_some(status, |el, status| {
                el.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(s.pad_small))
                        .text_size(px(s.text_small))
                        .text_color(hsla(color))
                        .child(status)
                        .when(conflict, |el| {
                            el.child(
                                button(&theme, "settings-conflict-reload", "Reload", false)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.reload_page(page, cx)
                                    })),
                            )
                            .child(
                                button(&theme, "settings-conflict-keep", "Keep mine", true)
                                    .on_click(cx.listener(|this, _, _, cx| this.keep_mine(cx))),
                            )
                        }),
                )
            })
            .when_some(note, |el, note| {
                el.child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.faint))
                        .child(note),
                )
            })
    }

    /// Why the page's file is not in use, when it is not.
    fn file_problem(&self, page: Page) -> Option<String> {
        match page {
            Page::General => self
                .settings_problem
                .as_ref()
                .map(|problem| format!("Not applied, the last good settings stay: {problem}")),
            Page::Appearance => match &self.theme_note {
                super::ThemeNote::Error(problem) => {
                    Some(format!("Not applied, the last good theme stays: {problem}"))
                }
                _ => None,
            },
            Page::Room | Page::Misc => None,
        }
    }

    /// The value in use and whether the file sets it.
    fn row_value(&self, page: Page, key: &str) -> (String, bool) {
        match page {
            Page::General => (
                settings_view::general_value(&self.settings, key),
                self.settings_file
                    .as_ref()
                    .is_some_and(|file| file.explicit(key).is_some()),
            ),
            _ => (
                settings_view::appearance_value(&self.theme, key),
                self.appearance_file
                    .as_ref()
                    .is_some_and(|file| file.get(key).is_some()),
            ),
        }
    }

    fn setting_row(
        &self,
        page: Page,
        index: usize,
        row: Row,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let (value, explicit) = self.row_value(page, row.key);
        let key = row.key;
        let label = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .items_baseline()
                    .gap(px(s.icon_gap))
                    .child(
                        div()
                            .text_size(px(s.text_label))
                            .text_color(hsla(c.text))
                            .child(row.label),
                    )
                    .when(row.restart, |el| {
                        el.child(
                            div()
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.faint))
                                .child("applies after restart"),
                        )
                    }),
            )
            .child(
                div()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .font(self.fonts.mono.clone())
                    .child(row.key),
            )
            .when(!row.help.is_empty(), |el| {
                el.child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.muted))
                        .child(row.help),
                )
            });
        let control = self.row_control(page, row, &value, cx);
        let reset = explicit.then(|| {
            div()
                .id(ElementId::NamedInteger(
                    "settings-reset".into(),
                    index as u64,
                ))
                .flex_none()
                .cursor_pointer()
                .text_size(px(s.text_small))
                .text_color(hsla(c.accent_2))
                .hover(|style| style.text_color(hsla(c.text)))
                .child("Reset")
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.save_setting(page, key, Change::Reset, false, cx)
                }))
        });
        div()
            .flex()
            .items_center()
            .gap(px(s.pad))
            .py(px(s.pad_small))
            .when(index > 0, |el| {
                el.border_t_1().border_color(hsla(c.line_soft))
            })
            .child(label)
            .children(reset)
            .child(
                div()
                    .flex_none()
                    .w(px(s.top_menu_who_width * 1.6))
                    .child(control),
            )
            .into_any_element()
    }

    fn row_control(&self, page: Page, row: Row, value: &str, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let key = row.key;
        match row.kind {
            RowKind::Toggle => {
                let on = value == "true";
                toggle(&theme, SharedString::from(format!("toggle-{key}")), on)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.save_setting(page, key, Change::Set(Value::Bool(!on)), false, cx)
                    }))
                    .into_any_element()
            }
            RowKind::Choice(words) => {
                let open = self.dropdown.open() == Some(TopCard::Setting(key));
                let trigger = div()
                    .id(SharedString::from(format!("choice-{key}")))
                    .h(px(s.button + s.small))
                    .px(px(s.pad_small))
                    .flex()
                    .items_center()
                    .gap(px(s.tiny))
                    .rounded(px(theme.radii.button))
                    .border_1()
                    .border_color(hsla(if open { c.accent } else { c.line }))
                    .cursor_pointer()
                    .hover(|style| style.bg(hsla(c.hover)))
                    .text_size(px(s.text_label))
                    // An unset icon style shows the icon job's default.
                    .child(div().flex_1().map(|el| {
                        if value.is_empty() {
                            el.text_color(hsla(c.faint)).child("default")
                        } else {
                            el.child(value.to_owned())
                        }
                    }))
                    .child(
                        div()
                            .text_size(px(s.text_small))
                            .text_color(hsla(c.faint))
                            .child(if open { "▴" } else { "▾" }),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.toggle_dropdown(TopCard::Setting(key), true, window, cx)
                    }));
                let mut control = div().relative().child(trigger);
                if open {
                    control = control.child(
                        deferred(self.choice_menu(page, key, words, value, cx)).with_priority(1),
                    );
                }
                control.into_any_element()
            }
            RowKind::Whole | RowKind::Decimal | RowKind::Text | RowKind::List => {
                let editing = self
                    .settings_view
                    .as_ref()
                    .and_then(|view| view.editing.as_ref())
                    .filter(|(editing, _)| *editing == key)
                    .map(|(_, input)| input.split());
                let unit = row.unit;
                let shown = value.to_owned();
                div()
                    .id(SharedString::from(format!("input-{key}")))
                    .h(px(s.button + s.small))
                    .px(px(s.pad_small))
                    .flex()
                    .items_center()
                    .gap(px(s.tiny))
                    .rounded(px(theme.radii.button))
                    .border_1()
                    .border_color(hsla(if editing.is_some() { c.accent } else { c.line }))
                    .cursor_text()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_size(px(s.text_label))
                    .font(self.fonts.mono.clone())
                    .map(|el| match &editing {
                        Some((before, after)) => el
                            .child(before.clone())
                            .child(div().w(px(1.)).h(px(s.text_label)).bg(hsla(c.accent_2)))
                            .child(after.clone())
                            .child(div().flex_1()),
                        None => el.child(
                            div()
                                .flex_1()
                                .overflow_hidden()
                                .text_ellipsis()
                                .text_color(hsla(if shown.is_empty() { c.faint } else { c.text }))
                                .child(if shown.is_empty() {
                                    "(empty)".to_owned()
                                } else {
                                    shown.clone()
                                }),
                        ),
                    })
                    .when(!unit.is_empty(), |el| {
                        el.child(
                            div()
                                .flex_none()
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.faint))
                                .child(unit),
                        )
                    })
                    .when(editing.is_some(), |el| {
                        el.track_focus(&self.settings_input_focus)
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            if let Some(view) = &mut this.settings_view
                                && view
                                    .editing
                                    .as_ref()
                                    .is_none_or(|(editing, _)| *editing != key)
                            {
                                view.editing = Some((key, LineInput::new(&shown)));
                            }
                            this.settings_input_focus.focus(window, cx);
                            cx.notify();
                        }),
                    )
                    .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                        this.settings_input_key(page, row, event, cx)
                    }))
                    .into_any_element()
            }
        }
    }

    fn choice_menu(
        &self,
        page: Page,
        key: &'static str,
        words: &'static [&'static str],
        current: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let style = &theme.card;
        div()
            .id(SharedString::from(format!("choice-menu-{key}")))
            .absolute()
            .top(gpui::relative(1.))
            .left_0()
            .right_0()
            .mt(px(s.tiny))
            .max_h(px(s.top_menu_max_height))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .py(px(s.tiny))
            .rounded(px(theme.radii.card))
            .border(px(s.card_border_width))
            .border_color(hsla(c.line))
            .bg(hsla(c.card_base))
            .shadow(vec![
                BoxShadow::new(px(0.), px(style.shadow_offset), hsla(c.shadow))
                    .blur_radius(px(style.shadow_blur)),
            ])
            .occlude()
            .children(words.iter().enumerate().map(|(index, word)| {
                let chosen = *word == current;
                div()
                    .id(ElementId::NamedInteger(
                        SharedString::from(format!("choice-{key}")),
                        index as u64,
                    ))
                    .px(px(s.pad))
                    .py(px(s.tiny))
                    .text_size(px(s.text_label))
                    .cursor_pointer()
                    .when(chosen, |el| el.font_weight(FontWeight::SEMIBOLD))
                    .hover(|style| style.bg(hsla(c.hover)))
                    .child(*word)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.close_dropdown(cx);
                        if !chosen {
                            let value = Value::Text((*word).to_owned());
                            this.save_setting(page, key, Change::Set(value), false, cx);
                        }
                    }))
            }))
            .into_any_element()
    }

    fn settings_input_key(
        &mut self,
        page: Page,
        row: Row,
        event: &KeyDownEvent,
        cx: &mut Context<Self>,
    ) {
        let Some(view) = &mut self.settings_view else {
            return;
        };
        let Some((key, input)) = &mut view.editing else {
            return;
        };
        if *key != row.key {
            return;
        }
        let key = *key;
        match input.key(&event.keystroke.key, event.keystroke.key_char.as_deref()) {
            Outcome::Edited => {}
            Outcome::Cancel => view.editing = None,
            Outcome::Submit => {
                let text = input.text();
                view.editing = None;
                match Value::parse(row.kind, &text) {
                    Ok(value) => self.save_setting(page, key, Change::Set(value), false, cx),
                    Err(problem) => {
                        if let Some(view) = &mut self.settings_view {
                            view.status = Some(Status::Problem(format!("{key}: {problem}")));
                        }
                    }
                }
            }
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// Saves one change off the UI thread. `keep_mine` reads the file again first, so the change
    /// lands on top of an edit made on disk.
    fn save_setting(
        &mut self,
        page: Page,
        key: &'static str,
        change: Change,
        keep_mine: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(view) = &mut self.settings_view else {
            return;
        };
        if view.busy {
            return;
        }
        let label = settings_view::find_row(page, key).map_or(key, |row| row.label);
        let task = match page {
            Page::General => {
                let file = match (&self.settings_file, &self.settings_path) {
                    (Some(file), _) if !keep_mine => Ok(file.clone()),
                    (_, Some(path)) => Err(path.clone()),
                    _ => {
                        view.status = Some(Status::Problem(
                            "No config folder to save settings in.".into(),
                        ));
                        cx.notify();
                        return;
                    }
                };
                let change = change.clone();
                cx.background_executor().spawn(async move {
                    let file = match file {
                        Ok(file) => Ok(file),
                        Err(path) => SettingsFile::load(&path)
                            .map_err(|error| SaveError::Invalid(format!("{error:#}"))),
                    };
                    Saved::General(file.and_then(|mut file| {
                        match change {
                            Change::Set(value) => file.set(key, value.to_json()),
                            Change::Reset => file.unset(key),
                        }
                        .map(|()| file)
                    }))
                })
            }
            Page::Appearance => {
                let Some(path) = self.theme_path.clone() else {
                    view.status = Some(Status::Problem(
                        "No config folder to save the theme in.".into(),
                    ));
                    cx.notify();
                    return;
                };
                let file = self.appearance_file.clone().filter(|_| !keep_mine);
                let change = change.clone();
                cx.background_executor().spawn(async move {
                    let file = match file {
                        Some(file) => Ok(file),
                        None => TomlFile::load(&path)
                            .map_err(|error| SaveError::Invalid(format!("{error:#}"))),
                    };
                    let check = |text: &str| Theme::parse(text).map(drop);
                    Saved::Appearance(file.and_then(|mut file| {
                        match change {
                            Change::Set(value) => file.set(key, value.to_toml(), check),
                            Change::Reset => file.unset(key, check),
                        }
                        .map(|()| file)
                    }))
                })
            }
            Page::Room | Page::Misc => return,
        };
        view.busy = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let saved = task.await;
            let _ = this.update(cx, |app, cx| {
                let result = match saved {
                    Saved::General(Ok(file)) => {
                        app.apply_settings(Ok(file), cx);
                        Ok(())
                    }
                    Saved::Appearance(Ok(file)) => {
                        // The watcher would pick it up too; apply now so the change shows at once.
                        if let Ok(theme) = Theme::parse(file.text()) {
                            let path = app.theme_path.clone();
                            app.apply_theme(Loaded::File(Box::new(theme)), path, cx);
                        }
                        app.appearance_file = Some(file);
                        Ok(())
                    }
                    Saved::General(Err(error)) | Saved::Appearance(Err(error)) => Err(error),
                };
                if let Some(view) = &mut app.settings_view {
                    view.busy = false;
                    view.status = Some(match result {
                        Ok(()) => Status::Saved(label),
                        Err(SaveError::ChangedOnDisk) => Status::Conflict { page, key, change },
                        Err(error) => Status::Problem(format!("{label}: {error}")),
                    });
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// "Keep mine" after a conflict: read the file again and save the waiting change on top.
    fn keep_mine(&mut self, cx: &mut Context<Self>) {
        let Some(Status::Conflict { page, key, change }) = self
            .settings_view
            .as_ref()
            .and_then(|view| view.status.clone())
        else {
            return;
        };
        self.save_setting(page, key, change, true, cx);
    }

    /// Reads the page's file again now, dropping a waiting change.
    fn reload_page(&mut self, page: Page, cx: &mut Context<Self>) {
        let Some(path) = self.page_path(page) else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let read = cx
                .background_executor()
                .spawn(async move {
                    match page {
                        Page::General => Reread::General(
                            SettingsFile::load(&path).map_err(|error| format!("{error:#}")),
                        ),
                        _ => {
                            let loaded = match std::fs::read_to_string(&path) {
                                Err(_) => Loaded::Default,
                                Ok(text) => match Theme::parse(&text) {
                                    Ok(theme) => Loaded::File(Box::new(theme)),
                                    Err(error) => {
                                        Loaded::Error(format!("{}: {error}", path.display()))
                                    }
                                },
                            };
                            Reread::Appearance(TomlFile::load(&path).ok(), loaded)
                        }
                    }
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                match read {
                    Reread::General(settings) => app.apply_settings(settings, cx),
                    Reread::Appearance(file, loaded) => {
                        app.appearance_file = file;
                        let path = app.theme_path.clone();
                        app.apply_theme(loaded, path, cx);
                    }
                }
                if let Some(view) = &mut app.settings_view {
                    view.status = Some(Status::Reloaded);
                }
                cx.notify();
            });
        })
        .detach();
    }
}

/// A file read again on Reload.
enum Reread {
    General(Result<SettingsFile, String>),
    Appearance(Option<TomlFile>, Loaded),
}

/// A page that comes with a later step.
fn later(theme: &Theme, text: &'static str) -> AnyElement {
    div()
        .flex_1()
        .px(px(theme.sizes.pad + theme.sizes.small))
        .py(px(theme.sizes.pad))
        .bg(hsla(theme.backdrop(theme.colors.base)))
        .text_size(px(theme.sizes.text_label))
        .text_color(hsla(theme.colors.faint))
        .child(text)
        .into_any_element()
}
