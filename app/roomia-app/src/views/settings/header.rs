use super::*;

impl SettingsWindow {
    pub(super) fn page_path(&self, page: Page) -> Option<PathBuf> {
        match page {
            Page::General | Page::Models => self.settings_path.clone(),
            Page::Appearance => self.theme_path.clone(),
            Page::Performance => self.hardware_path.clone(),
            Page::Room => match &self.room_page {
                Some(Ok(room)) => Some(room.room.join("room.toml")),
                _ => None,
            },
            Page::Misc => self.misc_read.as_ref()?.path.clone(),
            Page::About => None,
        }
    }

    /// Path, Open in editor, Reload and a status line (saved, changed on disk, or why the file is
    /// not applied).
    pub(in crate::views) fn file_header(
        &self,
        page: Page,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let path = self.page_path(page);
        let exists = path.as_deref().is_some_and(Path::is_file);
        let shown: SharedString = match (&path, &self.room) {
            (Some(path), _) if page == Page::Misc => path.display().to_string().into(),
            (Some(path), _) => self.short(path).into(),
            (None, Some(room)) if page == Page::Room => self.short(room).into(),
            (None, None) if page == Page::Room => words::no_room_selected().into(),
            (None, _) if page == Page::Misc => SharedString::default(),
            (None, _) => words::no_config_folder_env().into(),
        };
        let (status, color): (Option<String>, _) = match self.view.status.clone() {
            Some(Status::Saved(label)) => (Some(words::saved(label)), c.good),
            Some(Status::Done(done)) => (Some(words::saved(&done)), c.good),
            // A file read again that still fails says so, not only that it was read.
            Some(Status::Reloaded) => match self.file_problem(page) {
                Some(problem) => (Some(problem), c.bad),
                None => (Some(words::read_again().into()), c.faint),
            },
            Some(Status::Problem(problem)) => (Some(problem), c.bad),
            Some(Status::Conflict { .. }) => (Some(words::file_changed_on_disk().into()), c.warn),
            Some(Status::RoomConflict(_)) => {
                (Some(words::room_files_changed_on_disk().into()), c.warn)
            }
            Some(Status::MiscConflict(_) | Status::ModelsConflict(_)) => {
                (Some(words::settings_changed_on_disk().into()), c.warn)
            }
            None => (self.file_problem(page), c.bad),
        };
        let conflict = matches!(
            self.view.status,
            Some(
                Status::Conflict { .. }
                    | Status::RoomConflict(_)
                    | Status::MiscConflict(_)
                    | Status::ModelsConflict(_)
            )
        );
        let note = match page {
            Page::General | Page::Models => self
                .settings_file
                .as_ref()
                .filter(|file| !file.unknown().is_empty())
                .map(|file| words::kept_as_written(&file.unknown().join(", "))),
            _ => None,
        }
        .or_else(|| {
            let missing = !exists
                && match page {
                    Page::Room => false,
                    Page::Misc => {
                        path.is_some()
                            && matches!(
                                self.misc_tab,
                                MiscTab::Budgets
                                    | MiscTab::Routing
                                    | MiscTab::Names
                                    | MiscTab::Debug
                            )
                    }
                    _ => true,
                };
            missing.then(|| words::no_file_yet().to_owned())
        });
        let open_path = path.clone();
        let expanded = self.disclosure == shell::Disclosure::File;
        div()
            .flex()
            .flex_col()
            .gap(px(s.small))
            .px(px(FILE_PAGE_INSET))
            .when(expanded, |el| {
                el.child(
                    div()
                        .flex()
                        .items_center()
                        .flex_wrap()
                        .gap(px(s.pad_small))
                        .child(
                            div()
                                .id("settings-file-path")
                                .tooltip(wrapped_tip(
                                    shown.clone(),
                                    theme.clone(),
                                    self.fonts.mono.clone(),
                                    480.,
                                ))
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
                        .when(
                            exists && !(page == Page::Misc && self.misc_tab == MiscTab::Trust),
                            |el| {
                                el.child(
                                    button(
                                        &theme,
                                        "settings-open-file",
                                        words::open_in_editor(),
                                        false,
                                    )
                                    .focusable()
                                    .tab_stop(true)
                                    .text_size(px(13.))
                                    .on_click(cx.listener(
                                        move |_, _, _, cx| {
                                            if let Some(path) = &open_path {
                                                cx.open_with_system(path);
                                            }
                                        },
                                    )),
                                )
                            },
                        )
                        .child(
                            button(&theme, "settings-reload", words::reload(), false)
                                .focusable()
                                .tab_stop(true)
                                .text_size(px(13.))
                                .on_click(
                                    cx.listener(move |this, _, _, cx| this.reload_page(page, cx)),
                                ),
                        ),
                )
            })
            .when_some(status, |el, status| {
                el.child(
                    div()
                        .flex()
                        .items_center()
                        .flex_wrap()
                        .gap(px(s.pad_small))
                        .text_size(px(s.text_small))
                        .text_color(hsla(color))
                        .child(status)
                        .when(conflict, |el| {
                            el.child(
                                button(&theme, "settings-conflict-reload", words::reload(), false)
                                    .focusable()
                                    .tab_stop(true)
                                    .text_size(px(13.))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.reload_page(page, cx)
                                    })),
                            )
                            .child(
                                button(&theme, "settings-conflict-keep", words::keep_mine(), true)
                                    .focusable()
                                    .tab_stop(true)
                                    .text_size(px(13.))
                                    .on_click(cx.listener(|this, _, _, cx| this.keep_mine(cx))),
                            )
                        }),
                )
            })
            .when(
                page == Page::Appearance
                    && !matches!(self.view.status, None | Some(Status::Reloaded)),
                |el| {
                    el.when_some(self.file_problem(page), |el, problem| {
                        el.child(
                            div()
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.bad))
                                .child(problem),
                        )
                    })
                },
            )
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
    pub(super) fn file_problem(&self, page: Page) -> Option<String> {
        match page {
            Page::General | Page::Models => self
                .settings_problem
                .as_ref()
                .map(|problem| words::not_applied(problem)),
            Page::Appearance => self.theme_note.problem().map(Problem::notice),
            Page::Performance => {
                (!self.hardware.warnings.is_empty()).then(|| self.hardware.warnings.join("; "))
            }
            Page::Room => match &self.room_page {
                Some(Err(problem)) => Some(problem.clone()),
                _ => None,
            },
            Page::Misc => self.misc_read.as_ref()?.data.as_ref().err().cloned(),
            Page::About => None,
        }
    }
}
