use roomia_core::vault::RebuildSelection;

use super::*;
use crate::state::memory::PageRebuild;
use crate::views::room_menu::check_box;
use crate::views::widgets::{modal_backdrop, modal_buttons, modal_card, modal_title};

/// The width of the "Update summaries" dialog, matching `dialog.wide` (`900px`) in the mockup.
const VAULT_DIALOG_WIDTH: f32 = 900.;

impl RoomiaApp {
    pub(super) fn vault_actions(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let open = self.dropdown.open() == Some(TopCard::VaultActions);
        div()
            .relative()
            .flex_none()
            .child(
                self.memory_button("memory-vault-actions", open)
                    .child(words::vault_actions())
                    .child(
                        gpui::canvas(
                            |_, _, _| (),
                            |bounds, _, window, _| {
                                let mut path = gpui::PathBuilder::stroke(px(1.));
                                let at = |x, y| bounds.origin + gpui::point(px(x), px(y));
                                path.move_to(at(3.25, 5.));
                                path.line_to(at(6.5, 8.25));
                                path.line_to(at(9.75, 5.));
                                if let Ok(path) = path.build() {
                                    window.paint_path(path, window.text_style().color);
                                }
                            },
                        )
                        .size(px(13.)),
                    )
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_dropdown(TopCard::VaultActions, true, window, cx);
                    })),
            )
            .when(
                self.memory.page_rebuild.is_running()
                    && !self.memory.note_refresh.is_running()
                    && !self.memory.note_review.is_running(),
                |el| el.child(deferred(self.summaries_progress_card()).with_priority(1)),
            )
            .when(self.memory.note_refresh.is_running(), |el| {
                el.child(deferred(self.note_refresh_card(cx)).with_priority(1))
            })
            .when(self.memory.note_review.is_running(), |el| {
                el.child(deferred(self.note_review_card(cx)).with_priority(1))
            })
            .when(open, |el| {
                // A running vault action still shows its progress card.
                el.child(deferred(self.vault_actions_menu(cx)).with_priority(1))
            })
    }

    fn vault_actions_menu(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let installed = self.memory.obsidian_installed();
        let obsidian = self.vault_action_row("memory-obsidian", words::open_obsidian(), installed);
        let obsidian = if installed {
            obsidian.on_click(cx.listener(|this, _, _, cx| {
                this.close_dropdown(cx);
                this.open_obsidian(cx);
            }))
        } else {
            obsidian.tooltip(tip(
                words::obsidian_not_installed().into(),
                self.theme.clone(),
                self.fonts.ui.clone(),
            ))
        };

        let rebuild = &self.memory.page_rebuild;
        let refresh = &self.memory.note_refresh;
        let review = &self.memory.note_review;
        crate::views::widgets::menu_surface(&self.theme)
            .id("memory-vault-actions-menu")
            .absolute()
            .top(gpui::relative(1.))
            .right_0()
            .mt(px(4.))
            .occlude()
            .w(px(260.))
            .gap_0()
            .child(
                self.vault_action_row(
                    "memory-rebuild-pages",
                    rebuild.label(),
                    !rebuild.is_running(),
                )
                .when(!rebuild.is_running(), |el| {
                    el.on_click(cx.listener(|this, _, window, cx| {
                        this.dropdown.close();
                        this.open_summaries(window, cx);
                        cx.notify();
                    }))
                }),
            )
            .child(
                self.vault_action_row(
                    "memory-refresh-notes",
                    refresh.label(),
                    !refresh.is_running(),
                )
                .when(!refresh.is_running(), |el| {
                    el.on_click(cx.listener(|this, _, window, cx| {
                        this.dropdown.close();
                        this.open_note_refresh(window, cx);
                        cx.notify();
                    }))
                }),
            )
            .child(
                self.vault_action_row("memory-review-notes", review.label(), !review.is_running())
                    .when(!review.is_running(), |el| {
                        el.on_click(cx.listener(|this, _, window, cx| {
                            this.dropdown.close();
                            this.open_note_review(window, cx);
                            cx.notify();
                        }))
                    }),
            )
            .child(
                obsidian
                    .border_t_1()
                    .border_color(hsla(self.theme.colors.line)),
            )
    }

    fn vault_action_row(
        &self,
        id: &'static str,
        label: &'static str,
        enabled: bool,
    ) -> gpui::Stateful<gpui::Div> {
        let c = &self.theme.colors;
        div()
            .id(id)
            .px(px(9.))
            .py(px(6.))
            .rounded(px(self.theme.radii.button))
            .text_color(hsla(c.muted))
            .text_size(px(13.))
            .when(enabled, |el| {
                pressable(el, &self.theme, self.theme.radii.button)
            })
            .when(!enabled, |el| el.text_color(hsla(c.faint)))
            .child(label)
    }

    fn open_obsidian(&mut self, cx: &mut Context<Self>) {
        let Some(vault) = self.memory.vault_root().map(Path::to_path_buf) else {
            return;
        };
        // Open the link only if Obsidian already knows the vault, to avoid "Vault not found".
        if obsidian::status(&vault) == ObsidianVault::Known {
            self.memory.obsidian_help = None;
            cx.open_url(&obsidian::open_link(&vault));
        } else {
            self.memory.obsidian_help = Some(vault);
        }
        cx.notify();
    }

    /// The dialog of the open vault action over the window, closed by Cancel, Escape or a click
    /// outside it. `None` when no dialog is open.
    pub(in crate::views) fn vault_dialog(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let card = if self.memory.page_rebuild.dialog_open() {
            self.summaries_card(cx)
        } else if self.memory.note_refresh.card_open() && !self.memory.note_refresh.is_running() {
            self.note_refresh_card(cx)
        } else if self.memory.note_review.card_open() && !self.memory.note_review.is_running() {
            self.note_review_card(cx)
        } else {
            return None;
        };
        Some(
            modal_backdrop(&self.theme, "memory-vault-backdrop")
                .track_focus(&self.vault_dialog_focus)
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                    if event.keystroke.key == "escape" {
                        this.close_vault_dialog(cx);
                    }
                }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.close_vault_dialog(cx)),
                )
                .occlude()
                .child(card)
                .into_any_element(),
        )
    }

    fn close_vault_dialog(&mut self, cx: &mut Context<Self>) {
        self.memory.page_rebuild.close();
        self.memory.note_refresh.close();
        self.memory.note_review.close();
        cx.notify();
    }

    /// A vault action's dialog card: its title with a close button, and what it does, in plain
    /// words.
    pub(super) fn vault_dialog_card(
        &self,
        id: &'static str,
        title: &'static str,
        about: &'static str,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let theme = &self.theme;
        let c = &theme.colors;
        let close = pressable(
            div()
                .id("memory-vault-close")
                .flex_none()
                .p(px(theme.sizes.tiny))
                .rounded(px(theme.radii.button))
                .child(icon(Icon::Close, theme.sizes.icon, c.muted)),
            theme,
            theme.radii.button,
        )
        .tooltip(tip(
            words::close().into(),
            theme.clone(),
            self.fonts.ui.clone(),
        ))
        .on_click(cx.listener(|this, _, _, cx| this.close_vault_dialog(cx)));
        modal_card(theme, VAULT_DIALOG_WIDTH)
            .max_w(gpui::relative(0.92))
            .id(id)
            .max_h(gpui::relative(0.9))
            .overflow_y_scroll()
            .occlude()
            // A click inside the card must not reach the backdrop.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(modal_title(
                theme,
                div()
                    .flex()
                    .items_center()
                    .child(div().flex_1().child(title))
                    .child(close),
            ))
            .child(
                div()
                    .mt(px(10.))
                    .mb(px(14.))
                    .text_size(px(14.))
                    .line_height(px(22.4))
                    .text_color(hsla(c.muted))
                    .child(about),
            )
    }

    /// One selectable category row of a dialog: a checkbox, its label, and its formatted count.
    pub(super) fn vault_category(
        &self,
        id: &'static str,
        name: &'static str,
        count: String,
        checked: bool,
    ) -> gpui::Stateful<gpui::Div> {
        let c = &self.theme.colors;
        div()
            .id(id)
            .flex()
            .items_center()
            .gap(px(8.))
            .py(px(11.))
            .text_size(px(13.))
            .border_b_1()
            .border_color(hsla(c.line))
            .cursor_pointer()
            .hover(|style| style.bg(hsla(c.hover)))
            .child(check_box(&self.theme, Some(checked)))
            .child(div().flex_1().child(name))
            .child(
                div()
                    .text_size(px(self.theme.sizes.text_small))
                    .text_color(hsla(c.muted))
                    .child(count),
            )
    }

    pub(super) fn vault_cost(&self, cost: String) -> gpui::Div {
        div()
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(hsla(self.theme.colors.text))
            .child(cost)
    }

    /// Cancel, then the start button when the action has something to start.
    pub(super) fn vault_buttons(
        &self,
        start: Option<gpui::Stateful<gpui::Div>>,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        modal_buttons(&self.theme)
            .child(
                button(&self.theme, "memory-vault-cancel", words::cancel(), false)
                    .on_click(cx.listener(|this, _, _, cx| this.close_vault_dialog(cx))),
            )
            .children(start)
    }

    /// The floating progress card shown under "Vault actions" while a rebuild runs.
    fn summaries_progress_card(&self) -> AnyElement {
        let s = &self.theme.sizes;
        let c = &self.theme.colors;
        self.note_card("memory-rebuild-card")
            .child(
                div()
                    .text_size(px(s.text_small))
                    .child(words::rebuilding_summaries()),
            )
            .child(
                div()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(words::free()),
            )
            .into_any_element()
    }

    fn summaries_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let c = &theme.colors;
        let s = &theme.sizes;
        let line = |text: String| div().text_size(px(s.text_small)).child(text);
        let faint = |text: String| line(text).text_color(hsla(c.faint));
        let card = self.vault_dialog_card(
            "memory-summaries-dialog",
            words::update_summaries(),
            words::about_summaries(),
            cx,
        );
        let PageRebuild::Planned {
            days,
            agents,
            selection,
        } = self.memory.page_rebuild
        else {
            return card
                .child(faint(words::computing_plan().into()))
                .child(self.vault_buttons(None, cx))
                .into_any_element();
        };
        let card = card
            .child(
                self.vault_category(
                    "memory-summaries-days",
                    words::day_pages(),
                    words::page_count(days),
                    selection.days,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.memory.page_rebuild.select(RebuildSelection {
                        days: !selection.days,
                        ..selection
                    });
                    cx.notify();
                })),
            )
            .child(
                self.vault_category(
                    "memory-summaries-agents",
                    words::agent_pages(),
                    words::page_count(agents),
                    selection.agents,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.memory.page_rebuild.select(RebuildSelection {
                        agents: !selection.agents,
                        ..selection
                    });
                    cx.notify();
                })),
            );
        let empty_selection = !selection.days && !selection.agents;
        if empty_selection {
            let start = button(
                &theme,
                "memory-summaries-run",
                words::start_rebuild(),
                false,
            )
            .cursor_default()
            .text_color(hsla(c.faint));
            return card
                .child(faint(words::select_category().into()))
                .child(self.vault_buttons(Some(start), cx))
                .into_any_element();
        }
        let selected_pages =
            (if selection.days { days } else { 0 }) + (if selection.agents { agents } else { 0 });
        if selected_pages == 0 {
            let start = button(
                &theme,
                "memory-summaries-run",
                words::start_rebuild(),
                false,
            )
            .cursor_default()
            .text_color(hsla(c.faint));
            return card
                .child(line(words::nothing_to_rebuild().into()))
                .child(self.vault_buttons(Some(start), cx))
                .into_any_element();
        }
        let start = button(&theme, "memory-summaries-run", words::start_rebuild(), true)
            .on_click(cx.listener(|this, _, _, cx| this.rebuild_memory_pages(cx)));
        card.child(self.vault_cost(words::free().to_owned()))
            .child(self.vault_buttons(Some(start), cx))
            .into_any_element()
    }

    /// A click on "Update summaries": opens the dialog and counts the pages on a background
    /// thread. Nothing is written.
    fn open_summaries(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(room) = self.shell.selected().map(Path::to_owned) else {
            return;
        };
        if !self.memory.page_rebuild.open() {
            return;
        }
        self.vault_dialog_focus.focus(window, cx);
        cx.spawn(async move |this, cx| {
            let count_room = room.clone();
            let result = cx
                .background_executor()
                .spawn(async move { crate::state::memory_read::summary_counts(&count_room) })
                .await;
            let _ = this.update(cx, |app, cx| {
                if app.shell.selected() == Some(room.as_path())
                    && matches!(app.memory.page_rebuild, PageRebuild::Planning)
                {
                    app.memory.page_rebuild.planned(result);
                    app.memory.record_vault_result(VaultResultKind::Rebuild);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// `Vault::rebuild_selected` for the pages chosen in the dialog, on a background thread, then
    /// reads the notes again.
    pub(super) fn rebuild_memory_pages(&mut self, cx: &mut Context<Self>) {
        let Some(room) = self.shell.selected().map(Path::to_owned) else {
            return;
        };
        let Some(selection) = self.memory.page_rebuild.run_selection() else {
            return;
        };
        let (days, agents) = self.memory.page_rebuild.counts().unwrap_or_default();
        if days + agents == 0 {
            return;
        }
        if !self.memory.page_rebuild.start() {
            return;
        }
        let rebuild_room = room.clone();
        cx.spawn(async move |this, cx| {
            let result =
                cx.background_executor()
                    .spawn(async move {
                        crate::state::memory_read::rebuild_pages(&rebuild_room, selection)
                    })
                    .await;
            let _ = this.update(cx, |app, cx| {
                app.memory.page_rebuild.finish(result);
                if app.shell.selected() == Some(room.as_path()) {
                    app.memory.record_vault_result(VaultResultKind::Rebuild);
                    app.read_memory(cx);
                } else {
                    // The result belongs to a room no longer shown.
                    app.memory.page_rebuild.clear();
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}
