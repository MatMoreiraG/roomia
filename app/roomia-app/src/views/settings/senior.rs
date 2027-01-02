use super::*;

impl SettingsWindow {
    /// Holds `edit` and asks the user how to go on: some agent would run senior without a sandbox.
    /// Nothing is saved until the answer.
    pub(super) fn ask_senior(
        &mut self,
        edit: PendingEdit,
        agents: Vec<String>,
        seen: Option<Seen>,
        cx: &mut Context<Self>,
    ) {
        self.dropdown.close();
        self.view.editing = None;
        self.view.status = None;
        self.view.senior = Some(SeniorPrompt::new(edit, agents, seen));
        self.focus_senior = true;
        cx.notify();
    }

    fn senior_choice(&mut self, choice: SeniorWithoutSandbox, cx: &mut Context<Self>) {
        if let Some(prompt) = self.view.senior.as_mut() {
            prompt.dialog.choose(choice);
        }
        self.senior_step(cx);
    }

    fn senior_second(&mut self, yes: bool, cx: &mut Context<Self>) {
        if let Some(prompt) = self.view.senior.as_mut() {
            prompt.dialog.confirm_second(yes);
        }
        self.senior_step(cx);
    }

    /// Escape: Cancel, or No on the second card.
    fn senior_escape(&mut self, cx: &mut Context<Self>) {
        let second = self
            .view
            .senior
            .as_ref()
            .is_some_and(|prompt| prompt.dialog.needs_second_confirmation());
        if second {
            self.senior_second(false, cx);
        } else {
            self.senior_choice(SeniorWithoutSandbox::Cancel, cx);
        }
    }

    /// Acts on the dialog once it has decided.
    fn senior_step(&mut self, cx: &mut Context<Self>) {
        let Some(Step::Done(outcome)) = self.view.senior.as_ref().map(|prompt| prompt.dialog.step)
        else {
            cx.notify();
            return;
        };
        let Some(prompt) = self.view.senior.take() else {
            return;
        };
        if outcome == SeniorOutcome::Cancelled {
            // Nothing was saved, so every row still shows its old value.
            cx.notify();
            return;
        }
        let Some(room) = self.room.clone() else {
            cx.notify();
            return;
        };
        if self.view.busy {
            return;
        }
        self.view.busy = true;
        cx.notify();
        let label = match &prompt.edit {
            PendingEdit::Routing(action) => action.key.clone(),
            PendingEdit::Room(action) => action.label(),
            PendingEdit::Disk => words::sandbox_for_senior_agents().to_owned(),
        };
        cx.spawn(async move |this, cx| {
            let folder = room_folder(&room);
            let ran = cx
                .background_executor()
                .spawn(async move {
                    let ran = run_senior(&folder, prompt.seen.clone(), &prompt, outcome);
                    let page = RoomPage::read(&folder, ran.is_ok());
                    (ran, page)
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.view.busy = false;
                let (ran, page) = ran;
                if app.room.as_ref() == Some(&room) {
                    app.room_page = Some(page);
                    if app.view.page == Page::Misc {
                        app.read_misc(false, cx);
                    }
                    app.view.status = Some(match ran {
                        Ok(()) => Status::Done(label),
                        Err(error) => Status::Problem(words::not_saved(&format!("{error:#}"))),
                    });
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Looks at the selected room's files for a senior agent without a sandbox and without a
    /// confirmation (an edit made outside the app), once per change of the files.
    pub(super) fn watch_senior(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                let Ok((room, asked, every, presence)) = this.update(cx, |app, _| {
                    let idle = app.view.senior.is_none() && !app.view.busy;
                    (
                        app.room.clone().filter(|_| idle),
                        app.view.senior_asked.clone(),
                        ms(app.settings.poll.files_ms),
                        app.presence.clone(),
                    )
                }) else {
                    break;
                };
                if let Some(room) = room {
                    let wanted = room.clone();
                    let found = cx
                        .background_executor()
                        .spawn(async move {
                            let folder = room_folder(&room);
                            let stamp = senior_stamp(&folder).ok()?;
                            if asked.as_deref() == Some(stamp.as_str()) {
                                return None;
                            }
                            let agents = Seen::read(&folder)
                                .and_then(|seen| senior_gate(&folder, &seen, &PendingEdit::Disk))
                                .unwrap_or_default();
                            Some((stamp, agents))
                        })
                        .await;
                    if let Some((stamp, agents)) = found {
                        let _ = this.update(cx, |app, cx| {
                            if app.room.as_ref() != Some(&wanted)
                                || app.view.senior.is_some()
                                || app.view.busy
                            {
                                return;
                            }
                            app.view.senior_asked = Some(stamp);
                            if !agents.is_empty() {
                                app.ask_senior(PendingEdit::Disk, agents, None, cx);
                            }
                        });
                    }
                }
                presence.beat(every, cx.background_executor()).await;
            }
        })
    }

    /// The modal over the window: the question, then for "Continue without sandbox" a second
    /// card. Escape cancels; Enter takes the highlighted default on the first card.
    pub(super) fn senior_modal(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let prompt = self.view.senior.as_ref()?;
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let agents = prompt.agents.join(", ");
        let second = prompt.dialog.needs_second_confirmation();
        let mut card = div()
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
                    .child(SeniorWithoutSandbox::confirmation_text()),
            );
        if second {
            let no = button(&theme, "senior-no", words::no_cancel(), false)
                .on_click(cx.listener(|this, _, _, cx| this.senior_second(false, cx)));
            let yes = button(
                &theme,
                "senior-yes",
                words::yes_continue_without_sandbox(),
                false,
            )
            .on_click(cx.listener(|this, _, _, cx| this.senior_second(true, cx)));
            card = card
                .child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.muted))
                        .child(words::senior_confirm_body(&agents)),
                )
                .child(div().flex().gap(px(s.pad_small)).child(no).child(yes));
        } else {
            let on = button(&theme, "senior-sandbox", words::turn_sandbox_on(), true).on_click(
                cx.listener(|this, _, _, cx| {
                    this.senior_choice(SeniorWithoutSandbox::TurnSandboxOnAndContinue, cx)
                }),
            );
            let without = button(
                &theme,
                "senior-without",
                words::continue_without_sandbox(),
                false,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.senior_choice(SeniorWithoutSandbox::ContinueWithoutSandbox, cx)
            }));
            let cancel = button(&theme, "senior-cancel", words::cancel(), false).on_click(
                cx.listener(|this, _, _, cx| this.senior_choice(SeniorWithoutSandbox::Cancel, cx)),
            );
            card = card
                .child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.muted))
                        .child(words::agents_list(&agents)),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap(px(s.pad_small))
                        .child(on)
                        .child(without)
                        .child(cancel),
                );
        }
        Some(
            div()
                .id("senior-modal")
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .track_focus(&self.senior_focus)
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                    match event.keystroke.key.as_str() {
                        "escape" => this.senior_escape(cx),
                        "enter"
                            if this.view.senior.as_ref().is_some_and(|prompt| {
                                !prompt.dialog.needs_second_confirmation()
                            }) =>
                        {
                            this.senior_choice(SeniorWithoutSandbox::TurnSandboxOnAndContinue, cx)
                        }
                        _ => {}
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
