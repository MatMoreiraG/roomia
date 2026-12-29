use super::*;

impl SettingsWindow {
    /// Top-of-page legend explaining Cap and Ask at on the Budgets page.
    pub(super) fn budgets_legend(&self) -> AnyElement {
        let s = &self.theme.sizes;
        let c = &self.theme.colors;
        div()
            .flex()
            .flex_col()
            .gap(px(3.0))
            .pb(px(s.small))
            .text_size(px(s.text_small))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_baseline()
                    .gap(px(s.small))
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(hsla(c.text))
                            .child(settings_budgets::text::cap_label()),
                    )
                    .child(
                        div()
                            .text_color(hsla(c.muted))
                            .child(settings_budgets::text::cap_help()),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_baseline()
                    .gap(px(s.small))
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(hsla(c.text))
                            .child(settings_budgets::text::ask_label()),
                    )
                    .child(
                        div()
                            .text_color(hsla(c.muted))
                            .child(settings_budgets::text::ask_help()),
                    ),
            )
            .child(
                div()
                    .text_color(hsla(c.faint))
                    .child(settings_budgets::text::empty_help()),
            )
            .into_any_element()
    }
    /// One budget window of an account: cap and ask threshold as a pair with one Save, and the
    /// line that says where the effective value comes from (omitted when unset with the built-in
    /// default).
    pub(super) fn budget_window(
        &self,
        index: usize,
        divider: bool,
        row: &BudgetRow,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let s = &self.theme.sizes;
        let c = &self.theme.colors;
        let (account, period) = (row.account.clone(), row.period);
        let window_key = format!("{account}.{}", period.key());
        let draft = self
            .budget_draft
            .as_ref()
            .filter(|draft| draft.is(&account, period));
        let mut field = |ask: bool| {
            let key = format!("{window_key}_{}", if ask { "ask" } else { "cap" });
            let field = BUDGET_FIELDS.iter().find(|field| {
                field.key == format!("{}_{}", period.key(), if ask { "ask" } else { "cap" })
            });
            let saved = if ask { row.ask } else { row.cap };
            let typed = draft.and_then(|draft| match ask {
                true => draft.ask.clone(),
                false => draft.cap.clone(),
            });
            let value = typed.unwrap_or_else(|| saved.map(|v| v.to_string()).unwrap_or_default());
            let (label, help) = if ask {
                (
                    settings_budgets::text::ask_label(),
                    settings_budgets::text::ask_help(),
                )
            } else {
                (
                    settings_budgets::text::cap_label(),
                    settings_budgets::text::cap_help(),
                )
            };
            let control = field.map(|field| {
                let field = Row {
                    unit: "%",
                    ..*field
                };
                self.control(ControlKey::Misc(key.clone(), index), field, &value, cx)
            });
            div()
                .flex_none()
                .w(px(150.0))
                .flex()
                .flex_col()
                .gap(px(s.tiny))
                .child(
                    div()
                        .id(SharedString::from(format!("budget-label-{key}")))
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.muted))
                        .tooltip(wrapped_tip(
                            help.into(),
                            self.theme.clone(),
                            self.fonts.ui.clone(),
                            320.,
                        ))
                        .child(label),
                )
                .children(control)
        };
        let cap = field(false);
        let ask = field(true);
        let status_line = row.has_status_line().then(|| {
            let effective = match row.effective {
                Some(value) => format!(
                    "{} {}%{}",
                    settings_budgets::text::effective(),
                    value.cap,
                    value.ask.map_or(String::new(), |ask| {
                        words::budget_ask_percent(&ask.to_string())
                    })
                ),
                None => settings_budgets::text::none().to_owned(),
            };
            let provenance = row.provenance.text();
            let ignored = matches!(
                row.provenance,
                settings_budgets::Provenance::IgnoredUntrusted { .. }
            );
            div()
                .id(SharedString::from(format!("budget-source-{window_key}")))
                .text_size(px(s.text_small))
                .text_color(hsla(if ignored { c.warn } else { c.muted }))
                .child(format!("{effective} · {provenance}"))
                .tooltip(wrapped_tip(
                    row.explanation.clone().into(),
                    self.theme.clone(),
                    self.fonts.ui.clone(),
                    360.,
                ))
        });
        let error = self
            .misc_error
            .as_ref()
            .filter(|(key, _)| *key == window_key)
            .map(|(_, error)| error.clone());
        let save = draft.is_some().then(|| {
            let (account, window_key) = (account.clone(), window_key.clone());
            button(
                &self.theme,
                ElementId::NamedInteger("budget-save".into(), index as u64),
                settings_budgets::text::save(),
                false,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.save_budget_pair(&account, period, &window_key, cx)
            }))
        });
        div()
            .flex()
            .flex_col()
            .gap(px(s.tiny))
            .py(px(s.pad_small))
            .when(divider, |el| {
                el.border_t_1().border_color(hsla(c.line_soft))
            })
            .child(
                div()
                    .text_size(px(s.text_label))
                    .text_color(hsla(c.text))
                    .child(format!("{account} · {}", period.label())),
            )
            .child(
                div()
                    .flex()
                    .items_end()
                    .gap(px(s.pad_small))
                    .child(cap)
                    .child(ask)
                    .children(save),
            )
            .children(status_line)
            .children(error.map(|error| {
                div()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.bad))
                    .child(error)
            }))
            .into_any_element()
    }

    /// Keeps a typed cap or ask in the draft of its window; nothing is written until Save.
    pub(super) fn draft_budget_field(&mut self, key: &str, text: String) -> bool {
        let Some((account, field)) = key.split_once('.') else {
            return false;
        };
        let Some((period, ask)) = settings_view::budget_field(field) else {
            return false;
        };
        let draft = self
            .budget_draft
            .take()
            .filter(|draft| draft.is(account, period))
            .unwrap_or(BudgetDraft {
                account: account.to_owned(),
                period,
                cap: None,
                ask: None,
            });
        let mut draft = draft;
        if ask {
            draft.ask = Some(text);
        } else {
            draft.cap = Some(text);
        }
        self.budget_draft = Some(draft);
        self.misc_error = None;
        true
    }

    /// Saves cap and ask of one window together. A pair `validate_pair` refuses is not written;
    /// the message shows under the window.
    fn save_budget_pair(
        &mut self,
        account: &str,
        period: Period,
        window_key: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(draft) = self
            .budget_draft
            .clone()
            .filter(|draft| draft.is(account, period))
        else {
            return;
        };
        let saved = match &self.misc_read.as_ref().map(|read| &read.data) {
            Some(Ok(MiscData::Editable(page))) => page
                .groups
                .iter()
                .filter(|group| group.name == account)
                .flat_map(|group| &group.windows)
                .find(|row| row.period == period)
                .map(|row| (row.cap, row.ask)),
            _ => None,
        };
        let (saved_cap, saved_ask) = saved.unwrap_or_default();
        let text = |typed: Option<String>, saved: Option<u8>| {
            typed.unwrap_or_else(|| saved.map(|v| v.to_string()).unwrap_or_default())
        };
        let pair = settings_budgets::parse_percent(&text(draft.cap, saved_cap))
            .and_then(|cap| {
                settings_budgets::parse_percent(&text(draft.ask, saved_ask)).map(|ask| (cap, ask))
            })
            .and_then(|(cap, ask)| {
                settings_budgets::validate_pair(period, cap, ask)?;
                Ok((cap, ask))
            });
        match pair {
            Ok((cap, ask)) => {
                let action = MiscAction::budget_pair(account, period, cap, ask);
                self.run_misc_action(action, false, cx);
            }
            Err(message) => {
                self.misc_error = Some((window_key.to_owned(), message));
                cx.notify();
            }
        }
    }
}
