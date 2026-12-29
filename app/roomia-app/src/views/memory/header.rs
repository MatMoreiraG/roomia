use super::*;

impl RoomiaApp {
    pub(super) fn vault_actions(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let open = self.dropdown.open() == Some(TopCard::VaultActions);
        div()
            .relative()
            .flex_none()
            .child(
                button(
                    &self.theme,
                    "memory-vault-actions",
                    words::vault_actions(),
                    open,
                )
                .on_click(cx.listener(|this, _, window, cx| {
                    this.toggle_dropdown(TopCard::VaultActions, true, window, cx);
                })),
            )
            .when(self.memory.note_refresh.card_open(), |el| {
                el.child(deferred(self.note_refresh_card(cx)).with_priority(1))
            })
            .when(self.memory.note_review.card_open(), |el| {
                el.child(deferred(self.note_review_card(cx)).with_priority(1))
            })
            .when(open, |el| {
                // A running refresh or review can still have its card open.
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
        self.note_card("memory-vault-actions-menu")
            .w(px(260.))
            .px_0()
            .py(px(self.theme.sizes.tiny))
            .gap_0()
            .child(obsidian)
            .child(
                self.vault_action_row(
                    "memory-rebuild-pages",
                    rebuild.label(),
                    !rebuild.is_running(),
                )
                .when(!rebuild.is_running(), |el| {
                    el.on_click(cx.listener(|this, _, window, cx| {
                        this.dropdown.close();
                        this.rebuild_or_choose(window, cx);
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
    }

    fn vault_action_row(
        &self,
        id: &'static str,
        label: &'static str,
        enabled: bool,
    ) -> gpui::Stateful<gpui::Div> {
        let s = &self.theme.sizes;
        let c = &self.theme.colors;
        div()
            .id(id)
            .px(px(s.pad))
            .py(px(s.tiny))
            .text_size(px(s.text_label))
            .when(enabled, |el| {
                el.cursor_pointer().hover(|style| style.bg(hsla(c.hover)))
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

    /// A click on the rebuild button: when some section is stale, opens the review card with the
    /// stale section named, the free local rebuild and the agents to redo it; otherwise rebuilds
    /// the pages at once.
    fn rebuild_or_choose(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let stale = self
            .memory
            .snapshot()
            .and_then(|snapshot| snapshot.as_ref().ok())
            .and_then(|snapshot| memory::stale_section(&snapshot.notes));
        if stale.is_none() {
            self.close_dropdown(cx);
            self.rebuild_memory_pages(cx);
            return;
        }
        self.open_note_review(window, cx);
        self.memory.rebuild_choice = self.memory.note_review.card_open();
        cx.notify();
    }

    /// `Vault::rebuild` on a background thread, then reads the notes again.
    pub(super) fn rebuild_memory_pages(&mut self, cx: &mut Context<Self>) {
        let Some(room) = self.shell.selected().map(Path::to_owned) else {
            return;
        };
        if !self.memory.page_rebuild.start() {
            return;
        }
        let rebuild_room = room.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { crate::state::memory_read::rebuild_pages(&rebuild_room) })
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
