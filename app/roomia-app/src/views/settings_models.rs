//! GPUI view for the Settings "Models and efforts" page.
//!
//! Thin rendering and async save/load glue on top of `state::settings_models`.

use std::collections::BTreeMap;

use chrono::Utc;
use gpui::{
    AnyElement, Context, ElementId, FontWeight, InteractiveElement, IntoElement, ParentElement,
    SharedString, Styled, div, prelude::*, px,
};
use roomia_core::settings::{ModelPermission, SaveError};

use super::{
    memory::model_picker::{ModelOption, ModelPicker},
    settings::{FILE_PAGE_INSET, SettingsWindow},
    settings_controls::{self, GroupEvent},
    widgets::{button, hsla, wrapped_tip},
};
use crate::state::{
    settings_models::{
        self, AccountCatalog, AccountModelsBlock, LISTED_MODELS, ModelAction, PermissionRow,
        PinAction, PinState, build_page_from_catalogs, text,
    },
    settings_view::{Page, Status, room_folder},
};

mod words {
    use roomia_i18n::t;

    pub fn save_error(action: &str, error: &str) -> String {
        t("settings_models.save_error", "{action}: {error}")
            .replace("{action}", action)
            .replace("{error}", error)
    }

    pub fn pin_error(action: &str, error: &str) -> String {
        t("settings_models.pin_error", "{action}: {error}")
            .replace("{action}", action)
            .replace("{error}", error)
    }
}

impl SettingsWindow {
    /// Applies a freshly completed background catalog refresh from the main window.
    pub(super) fn sync_model_catalogs(
        &mut self,
        catalogs: BTreeMap<String, AccountCatalog>,
        cx: &mut Context<Self>,
    ) {
        self.models_ui.catalogs = Some(catalogs);
        cx.notify();
    }

    /// Loads the cached account catalogs (and optionally re-reads `settings.json`) off the UI
    /// thread, then triggers or awaits at most one background refresh when the cache is older than
    /// an hour.
    pub(super) fn read_models_page(&mut self, reloaded: bool, cx: &mut Context<Self>) {
        let room = self.room.as_deref().map(room_folder);
        let settings = (*self.settings).clone();
        let settings_path = reloaded.then(|| self.settings_path.clone()).flatten();
        cx.spawn(async move |this, cx| {
            let room_for_cached = room.clone();
            let (reread, catalogs, pin_state, latest_settings) = cx
                .background_executor()
                .spawn(async move {
                    let reread = settings_path
                        .as_deref()
                        .map(settings_models::load_settings_file);
                    let latest = match &reread {
                        Some(Ok(file)) => file.settings().clone(),
                        _ => settings,
                    };
                    let catalogs =
                        settings_models::cached_catalogs(room_for_cached.as_deref(), &latest);
                    let pin_state = settings_models::load_pin_state(room_for_cached.as_deref());
                    (reread, catalogs, pin_state, latest)
                })
                .await;
            let alive = this.update(cx, |app, cx| {
                if let Some(read) = reread {
                    app.apply_settings(read);
                }
                app.models_ui.catalogs = Some(catalogs);
                app.models_ui.pin_state = Some(pin_state);
                if reloaded && app.view.page == Page::Models {
                    app.view.status = Some(Status::Reloaded);
                }
                cx.notify();
            });
            if alive.is_err() {
                return;
            }
            let updated = cx
                .background_executor()
                .spawn(async move {
                    settings_models::wait_or_refresh_catalogs(room.as_deref(), &latest_settings)
                })
                .await;
            if let Some(catalogs) = updated {
                let _ = this.update(cx, |app, cx| {
                    app.models_ui.catalogs = Some(catalogs);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Saves one model or effort mark change to `settings.json` off the UI thread.
    pub(super) fn run_model_action(
        &mut self,
        action: ModelAction,
        keep_mine: bool,
        cx: &mut Context<Self>,
    ) {
        if self.view.busy {
            return;
        }
        let current = self.settings_file.clone();
        let path = self.settings_path.clone();
        self.view.busy = true;
        self.view.status = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let job = action.clone();
            let result = cx
                .background_executor()
                .spawn(async move {
                    settings_models::run_action_on_disk(
                        current.as_ref(),
                        path.as_deref(),
                        &job,
                        keep_mine,
                    )
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.view.busy = false;
                match result {
                    Ok((file, changed)) => {
                        app.apply_settings(Ok(file));
                        if changed && app.view.page == Page::Models {
                            app.view.status = Some(Status::Done(action.label()));
                        }
                    }
                    Err(SaveError::ChangedOnDisk) => {
                        if app.view.page == Page::Models {
                            app.view.status = Some(Status::ModelsConflict(action));
                        }
                    }
                    Err(error) => {
                        if app.view.page == Page::Models {
                            let action_label = action.label();
                            let error = error.to_string();
                            app.view.status =
                                Some(Status::Problem(words::save_error(&action_label, &error)));
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Runs one pin or unpin action off the UI thread, then reloads the pin state.
    pub(super) fn run_pin_action(&mut self, action: PinAction, cx: &mut Context<Self>) {
        if self.view.busy {
            return;
        }
        let Some(room) = self.room.as_deref().map(room_folder) else {
            return;
        };
        self.view.busy = true;
        self.view.status = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let job = action.clone();
            let reload_room = room.clone();
            let result = cx
                .background_executor()
                .spawn(async move { settings_models::run_pin_action(&room, &job) })
                .await;
            let pin_state = cx
                .background_executor()
                .spawn(async move { settings_models::load_pin_state(Some(&reload_room)) })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.view.busy = false;
                app.models_ui.pin_state = Some(pin_state);
                match result {
                    Ok(agent) => {
                        if app.view.page == Page::Models {
                            app.view.status =
                                Some(Status::Done(format!("{agent} → {}", action.label())));
                        }
                    }
                    Err(error) => {
                        if app.view.page == Page::Models {
                            let action_label = action.label();
                            app.view.status =
                                Some(Status::Problem(words::pin_error(&action_label, &error)));
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The "Models and efforts" page: title, file header, and one expandable block per account.
    pub(super) fn models_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;

        let mut list = div()
            .id("settings-rows-Models")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px(px(FILE_PAGE_INSET))
            .py(px(s.pad_small))
            .flex()
            .flex_col()
            .gap(px(s.small))
            .child(
                div()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.muted))
                    .pb(px(s.tiny))
                    .child(text::page_help()),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .pb(px(s.tiny))
                    .children(ModelPermission::ALL.into_iter().map(|mark| {
                        let tint = match mark {
                            ModelPermission::Blocked => c.bad,
                            ModelPermission::Ask => c.warn,
                            ModelPermission::Direct => c.good,
                        };
                        div()
                            .flex()
                            .flex_wrap()
                            .items_baseline()
                            .gap(px(s.small))
                            .text_size(px(s.text_small))
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(hsla(tint))
                                    .child(text::permission_label(mark)),
                            )
                            .child(
                                div()
                                    .text_color(hsla(c.muted))
                                    .child(text::permission_help(mark)),
                            )
                    })),
            );

        match &self.models_ui.catalogs {
            None => {
                list = list.child(
                    div()
                        .text_size(px(s.text_label))
                        .text_color(hsla(c.faint))
                        .child(text::loading()),
                );
            }
            Some(catalogs) => {
                let default_pin = PinState::default();
                let pin_state = self.models_ui.pin_state.as_ref().unwrap_or(&default_pin);
                let page = build_page_from_catalogs(catalogs, &self.settings, pin_state);
                if !page.accounts.is_empty() {
                    let names: Vec<String> = page
                        .accounts
                        .iter()
                        .map(|block| block.account.clone())
                        .collect();
                    let all_open = self
                        .models_ui
                        .all_expanded(names.iter().map(String::as_str));
                    let any_open = self
                        .models_ui
                        .any_expanded(names.iter().map(String::as_str));
                    let expand_btn = button(&theme, "models-expand-all", text::expand_all(), false)
                        .when(all_open, |el| el.opacity(0.5).cursor_default())
                        .when(!all_open, |el| {
                            el.on_click(cx.listener(move |this, _, _, cx| {
                                this.models_ui.expand_all(names.iter().map(String::as_str));
                                cx.notify();
                            }))
                        });
                    let collapse_btn =
                        button(&theme, "models-collapse-all", text::collapse_all(), false)
                            .when(!any_open, |el| el.opacity(0.5).cursor_default())
                            .when(any_open, |el| {
                                el.on_click(cx.listener(|this, _, _, cx| {
                                    this.models_ui.collapse_all();
                                    cx.notify();
                                }))
                            });
                    list = list.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(s.small))
                            .pb(px(s.tiny))
                            .child(expand_btn)
                            .child(collapse_btn),
                    );
                }
                for (index, block) in page.accounts.iter().enumerate() {
                    list = list.child(self.account_block(index, block, cx));
                }
            }
        }

        self.file_frame(Page::Models, text::page_title(), list, cx)
    }

    /// One collapsible account block using `settings_controls::group_header`.
    fn account_block(
        &self,
        index: usize,
        block: &AccountModelsBlock,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let expanded = self.models_ui.is_expanded(&block.account);
        let entity = cx.entity().downgrade();
        let account_name = block.account.clone();
        let header = settings_controls::group_header(
            &theme,
            ElementId::NamedInteger("models-account-header".into(), index as u64),
            &block.account,
            None,
            expanded,
            move |GroupEvent::Toggled, _, cx| {
                let _ = entity.update(cx, |this, cx| {
                    this.models_ui.toggle(&account_name);
                    cx.notify();
                });
            },
        );

        let status_line = block.catalog_status(Utc::now());
        let has_error = block.error.is_some();
        let mut status_el = div()
            .id(ElementId::NamedInteger(
                "models-account-status".into(),
                index as u64,
            ))
            .pl(px(s.pad))
            .pb(px(2.0))
            .text_size(px(s.text_small))
            .text_color(hsla(if has_error { c.warn } else { c.faint }))
            .overflow_hidden()
            .whitespace_nowrap()
            .text_ellipsis()
            .child(status_line.clone());
        if has_error {
            status_el = status_el.tooltip(wrapped_tip(
                status_line.into(),
                theme.clone(),
                self.fonts.ui.clone(),
                320.,
            ));
        }

        // Pin mark or reservation mark, and the pin/unpin button. Pins belong to a room, so with
        // none selected there is nothing to pin to.
        let room_open = self.room.is_some();
        let pin_mark = if !room_open {
            None
        } else if block.pinned {
            Some(
                div()
                    .pl(px(s.pad))
                    .pb(px(2.0))
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.good))
                    .child(text::pinned_mark()),
            )
        } else {
            block.reservation.as_ref().map(|res| {
                div()
                    .pl(px(s.pad))
                    .pb(px(2.0))
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.warn))
                    .child(format!("{} {}", text::reserved_prefix(), res.reason))
            })
        };

        let pin_button = if !room_open {
            None
        } else if block.pinned {
            let agent = block.account.clone();
            let action = PinAction::Unpin {
                agent: agent.clone(),
            };
            Some(
                div()
                    .id(SharedString::from(format!("models-pin-{}", agent)))
                    .pl(px(s.pad))
                    .pb(px(2.0))
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.accent))
                    .cursor_pointer()
                    .hover(|style| style.text_color(hsla(c.accent_2)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.run_pin_action(action.clone(), cx);
                    }))
                    .child(text::unpin_button())
                    .into_any_element(),
            )
        } else if block.reservation.is_none() {
            let agent = block.account.clone();
            let action = PinAction::Pin {
                agent: agent.clone(),
            };
            Some(
                div()
                    .id(SharedString::from(format!("models-pin-{}", agent)))
                    .pl(px(s.pad))
                    .pb(px(2.0))
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.accent))
                    .cursor_pointer()
                    .hover(|style| style.text_color(hsla(c.accent_2)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.run_pin_action(action.clone(), cx);
                    }))
                    .child(text::pin_button())
                    .into_any_element(),
            )
        } else {
            // A reserved agent: show no pin button here (the owner must unpin it).
            None
        };

        let mut container = div()
            .flex()
            .flex_col()
            .px(px(s.pad_small))
            .py(px(s.tiny))
            .rounded(px(theme.radii.card))
            .border_1()
            .border_color(hsla(c.line_soft))
            .bg(hsla(c.raised.alpha(0.35)))
            .child(header)
            .child(status_el)
            .children(pin_mark)
            .children(pin_button);

        if expanded {
            let mut body = div()
                .flex()
                .flex_col()
                .gap(px(s.tiny))
                .pl(px(s.pad))
                .pt(px(s.tiny))
                .pb(px(s.small));

            body = body.child(self.sub_heading(text::models_heading()));
            if block.models.is_empty() {
                body = body.child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.faint))
                        .child(text::no_models()),
                );
            } else {
                let picked = self.models_ui.picked.get(&block.account);
                let picked = picked.map(String::as_str);
                if block.models.len() > LISTED_MODELS {
                    body = body.child(self.model_selector(block, picked, cx));
                }
                let (shown, hidden) = settings_models::shown_models(&block.models, picked);
                for row in shown {
                    body = body.child(self.permission_row(&block.account, false, row, cx));
                }
                if hidden > 0 {
                    body = body.child(
                        div()
                            .text_size(px(s.text_small))
                            .text_color(hsla(c.faint))
                            .child(text::more_marked(hidden)),
                    );
                }
            }

            if !block.efforts.is_empty() {
                body = body.child(
                    div()
                        .pt(px(s.small))
                        .child(self.sub_heading(text::efforts_heading())),
                );
                for row in &block.efforts {
                    body = body.child(self.permission_row(&block.account, true, row, cx));
                }
            }

            container = container.child(body);
        }

        container.into_any_element()
    }

    /// The bounded, filtered selector of one account's models. Every model can be chosen,
    /// unavailable ones too, since their marks stay editable.
    fn model_selector(
        &self,
        block: &AccountModelsBlock,
        picked: Option<&str>,
        cx: &mut Context<Self>,
    ) -> ModelPicker {
        let options = block
            .models
            .iter()
            .map(|row| ModelOption {
                id: row.id.clone(),
                available: true,
            })
            .collect();
        let entity = cx.entity().downgrade();
        let account = block.account.clone();
        ModelPicker::new(
            SharedString::from(format!("models-picker-{account}")),
            self.theme.clone(),
            block.program.clone(),
            options,
            picked,
            text::choose_model(),
            move |model, _, cx| {
                let _ = entity.update(cx, |this, cx| {
                    this.models_ui.pick(&account, model);
                    cx.notify();
                });
            },
        )
    }

    fn sub_heading(&self, label: &'static str) -> gpui::Div {
        let s = &self.theme.sizes;
        let c = &self.theme.colors;
        div()
            .text_size(px(s.text_small))
            .font_weight(FontWeight::MEDIUM)
            .text_color(hsla(c.muted))
            .pb(px(2.0))
            .child(label)
    }

    /// One model or effort row: name (+ Unavailable pill + id) and 3-way control.
    fn permission_row(
        &self,
        account: &str,
        is_effort: bool,
        row: &PermissionRow,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let kind = if is_effort { "effort" } else { "model" };

        let three_way = self.three_way_control(account, is_effort, row, cx);

        let show_id = !is_effort && row.label != row.id;
        let title_line = div()
            .flex()
            .items_center()
            .gap(px(s.small))
            .child(
                div()
                    .text_size(px(s.text_label))
                    .text_color(hsla(if row.unavailable { c.muted } else { c.text }))
                    .child(row.label.clone()),
            )
            .when(row.unavailable, |el| {
                el.child(
                    div()
                        .px(px(s.tiny))
                        .rounded(px(theme.radii.button))
                        .border_1()
                        .border_color(hsla(c.warn.alpha(0.5)))
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.warn))
                        .child(text::unavailable()),
                )
            });

        let name_col = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .child(title_line)
            .when(show_id, |el| {
                el.child(
                    div()
                        .font(self.fonts.mono.clone())
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.faint))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(row.id.clone()),
                )
            });

        div()
            .id(SharedString::from(format!(
                "models-row-{account}-{kind}-{}",
                row.id
            )))
            .flex()
            .items_center()
            .gap(px(s.small))
            .py(px(4.0))
            .border_t_1()
            .border_color(hsla(c.line_soft))
            .child(name_col)
            .child(three_way)
            .into_any_element()
    }

    fn three_way_control(
        &self,
        account: &str,
        is_effort: bool,
        row: &PermissionRow,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let kind = if is_effort { "effort" } else { "model" };

        let mut group = div()
            .flex_none()
            .flex()
            .items_center()
            .rounded(px(theme.radii.button))
            .border_1()
            .border_color(hsla(c.line))
            .overflow_hidden();

        for (seg_idx, mark) in ModelPermission::ALL.into_iter().enumerate() {
            let active = row.effective == mark;
            let explicit = row.explicit == Some(mark);
            let placeholder = active && row.is_placeholder();
            let tint = match mark {
                ModelPermission::Blocked => c.bad,
                ModelPermission::Ask => c.warn,
                ModelPermission::Direct => c.good,
            };
            let action = if is_effort {
                ModelAction::SetEffortMark {
                    account: account.to_owned(),
                    effort: row.id.clone(),
                    mark,
                }
            } else {
                ModelAction::SetModelMark {
                    account: account.to_owned(),
                    model: row.id.clone(),
                    mark,
                }
            };
            let segment = div()
                .id(SharedString::from(format!(
                    "models-mark-{account}-{kind}-{}-{}",
                    row.id,
                    mark.as_str()
                )))
                .px(px(s.pad_small))
                .py(px(s.tiny))
                .cursor_pointer()
                .text_size(px(s.text_small))
                .when(seg_idx > 0, |el| el.border_l_1().border_color(hsla(c.line)))
                .map(|el| {
                    if explicit {
                        el.bg(hsla(tint.alpha(0.22)))
                            .text_color(hsla(tint))
                            .font_weight(FontWeight::SEMIBOLD)
                    } else if placeholder {
                        el.bg(hsla(c.raised))
                            .text_color(hsla(c.muted))
                            .tooltip(wrapped_tip(
                                text::builtin_placeholder_tip().into(),
                                theme.clone(),
                                self.fonts.ui.clone(),
                                260.,
                            ))
                    } else {
                        el.text_color(hsla(c.faint))
                            .hover(|style| style.bg(hsla(c.hover)).text_color(hsla(c.text)))
                    }
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.run_model_action(action.clone(), false, cx);
                }))
                .child(text::permission_label(mark));
            group = group.child(segment);
        }

        group.into_any_element()
    }
}
