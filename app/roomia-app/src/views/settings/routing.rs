use super::*;

impl SettingsWindow {
    /// Column headings for the Agent routing summary table.
    pub(super) fn routing_table_header(&self) -> AnyElement {
        let s = &self.theme.sizes;
        let c = &self.theme.colors;
        div()
            .flex()
            .items_center()
            .gap(px(s.small))
            .px(px(s.pad_small))
            .pt(px(2.0))
            .text_size(px(s.text_small))
            .font_weight(FontWeight::MEDIUM)
            .text_color(hsla(c.faint))
            .child(
                div()
                    .flex_none()
                    .w(px(160.0))
                    .child(words::routing_col_agent()),
            )
            .child(
                div()
                    .flex_none()
                    .w(px(76.0))
                    .child(words::routing_col_status()),
            )
            .child(
                div()
                    .flex_none()
                    .w(px(136.0))
                    .child(words::routing_col_role()),
            )
            .child(
                div()
                    .flex_none()
                    .w(px(96.0))
                    .child(words::routing_col_sandbox()),
            )
            .child(div().flex_1().min_w_0().child(words::routing_col_details()))
            .into_any_element()
    }

    /// One collapsible agent card for Room > Agent routing and Agents > Advanced. Even while
    /// collapsed, the header shows status, role, sandbox and overrides so the whole room is
    /// readable without clicking through every agent.
    pub(super) fn routing_group_card(
        &self,
        group_index: usize,
        base_index: usize,
        group: &MiscGroup,
        advanced: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let expanded = self.routing_expanded.contains(&group.name);
        let summary = RoutingSummary::from_group(group, advanced);
        let agent_name = group.name.clone();

        let mut extra_parts = summary.details.clone();
        if !advanced && let Some(mark) = &group.pin_mark {
            match mark {
                PinMark::Pinned => {
                    extra_parts.insert(0, settings_models::text::pinned_mark().to_owned())
                }
                PinMark::Reserved(res) => extra_parts.insert(
                    0,
                    format!(
                        "{} {}",
                        settings_models::text::reserved_prefix(),
                        res.reason
                    ),
                ),
            }
        }
        let extra_text = extra_parts.join(" · ");

        let header = if !advanced {
            let status_el = match summary.enabled {
                Some(true) => div()
                    .flex_none()
                    .w(px(76.0))
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.good))
                    .child(words::routing_enabled()),
                Some(false) => div()
                    .flex_none()
                    .w(px(76.0))
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(words::routing_disabled()),
                None => div()
                    .flex_none()
                    .w(px(76.0))
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child("—"),
            };
            let mut details_el = div()
                .id(ElementId::NamedInteger(
                    "routing-agent-details".into(),
                    group_index as u64,
                ))
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(s.text_small))
                .text_color(hsla(c.muted))
                .child(extra_text.clone());
            if !extra_text.is_empty() {
                details_el = details_el.tooltip(wrapped_tip(
                    extra_text.into(),
                    theme.clone(),
                    self.fonts.ui.clone(),
                    360.,
                ));
            }
            div()
                .id(ElementId::NamedInteger(
                    "routing-agent-header".into(),
                    group_index as u64,
                ))
                .flex()
                .items_center()
                .gap(px(s.small))
                .py(px(s.tiny))
                .cursor_pointer()
                .hover(|style| style.text_color(hsla(c.accent_2)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if !this.routing_expanded.remove(&agent_name) {
                        this.routing_expanded.insert(agent_name.clone());
                    }
                    cx.notify();
                }))
                .child(
                    div()
                        .flex_none()
                        .w(px(160.0))
                        .flex()
                        .items_center()
                        .gap(px(s.icon_gap))
                        .overflow_hidden()
                        .child(
                            div()
                                .flex_none()
                                .text_color(hsla(c.muted))
                                .child(if expanded { "▾" } else { "▸" }),
                        )
                        .child(
                            div()
                                .font_weight(FontWeight::MEDIUM)
                                .text_size(px(s.text_label))
                                .text_color(hsla(c.text))
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .child(group.name.clone()),
                        )
                        .when(summary.custom_count > 0, |el| {
                            el.child(
                                div()
                                    .flex_none()
                                    .text_size(px(s.text_small))
                                    .text_color(hsla(c.warn))
                                    .child(words::routing_custom_count(summary.custom_count)),
                            )
                        }),
                )
                .child(status_el)
                .child(
                    div()
                        .flex_none()
                        .w(px(136.0))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.text))
                        .child(summary.role.unwrap_or_else(|| "—".to_owned())),
                )
                .child(
                    div()
                        .flex_none()
                        .w(px(96.0))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.muted))
                        .child(summary.sandbox.unwrap_or_else(|| "—".to_owned())),
                )
                .child(details_el)
        } else {
            let mut details_el = div()
                .id(ElementId::NamedInteger(
                    "routing-adv-details".into(),
                    group_index as u64,
                ))
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(s.text_small))
                .text_color(hsla(c.muted))
                .child(extra_text.clone());
            if !extra_text.is_empty() {
                details_el = details_el.tooltip(wrapped_tip(
                    extra_text.into(),
                    theme.clone(),
                    self.fonts.ui.clone(),
                    360.,
                ));
            }
            div()
                .id(ElementId::NamedInteger(
                    "routing-agent-header".into(),
                    group_index as u64,
                ))
                .flex()
                .items_center()
                .gap(px(s.small))
                .py(px(s.tiny))
                .cursor_pointer()
                .hover(|style| style.text_color(hsla(c.accent_2)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if !this.routing_expanded.remove(&agent_name) {
                        this.routing_expanded.insert(agent_name.clone());
                    }
                    cx.notify();
                }))
                .child(
                    div()
                        .flex_none()
                        .w(px(160.0))
                        .flex()
                        .items_center()
                        .gap(px(s.icon_gap))
                        .overflow_hidden()
                        .child(
                            div()
                                .flex_none()
                                .text_color(hsla(c.muted))
                                .child(if expanded { "▾" } else { "▸" }),
                        )
                        .child(
                            div()
                                .font_weight(FontWeight::MEDIUM)
                                .text_size(px(s.text_label))
                                .text_color(hsla(c.text))
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .child(group.name.clone()),
                        )
                        .when(summary.custom_count > 0, |el| {
                            el.child(
                                div()
                                    .flex_none()
                                    .text_size(px(s.text_small))
                                    .text_color(hsla(c.warn))
                                    .child(words::routing_custom_count(summary.custom_count)),
                            )
                        }),
                )
                .child(details_el)
        };

        let mut card = div()
            .flex()
            .flex_col()
            .px(px(s.pad_small))
            .py(px(s.tiny))
            .rounded(px(theme.radii.card))
            .border_1()
            .border_color(hsla(c.line_soft))
            .bg(hsla(c.raised.alpha(0.35)))
            .child(header);

        if expanded {
            let mut body = div()
                .flex()
                .flex_col()
                .pl(px(s.pad))
                .pt(px(s.tiny))
                .border_t_1()
                .border_color(hsla(c.line_soft));
            if !advanced && let Some(mark) = &group.pin_mark {
                body = body.child(self.pin_mark_row(&group.name, mark));
            }
            if let Some(note) = &group.note {
                body = body.child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.warn))
                        .child(note.clone()),
                );
            }
            let mut visible = 0usize;
            for (offset, row) in group.rows.iter().enumerate() {
                if row.field.advanced == advanced {
                    body = body.child(self.misc_row(base_index + offset, visible > 0, row, cx));
                    visible += 1;
                }
            }
            if !advanced
                && let Some((roles, reason)) = roomia_core::agent_limits::locked_roles(&group.name)
            {
                body = body.child(self.locked_role_row(&group.name, &roles, reason));
            }
            if !advanced && let Some(limit) = roomia_core::agent_limits::sandbox_lock(&group.name) {
                body = body.child(self.sandbox_required_row(&group.name, limit.reason));
            }
            card = card.child(body);
        }

        card.into_any_element()
    }

    /// The Routing tab's small mark for one agent: "pinned to this room" when this room holds
    /// the pin, or "reserved: <reason>" when another room reserved the agent (#178). The agent
    /// stays listed either way; a reservation also repeats its reason on hover.
    fn pin_mark_row(&self, agent: &str, mark: &PinMark) -> AnyElement {
        let s = &self.theme.sizes;
        let c = &self.theme.colors;
        let (label, color) = match mark {
            PinMark::Pinned => (settings_models::text::pinned_mark().to_owned(), c.good),
            PinMark::Reserved(reservation) => (
                format!(
                    "{} {}",
                    settings_models::text::reserved_prefix(),
                    reservation.reason
                ),
                c.warn,
            ),
        };
        let row = div()
            .id(SharedString::from(format!("routing-pin-{agent}")))
            .text_size(px(s.text_small))
            .text_color(hsla(color))
            .child(label);
        match mark {
            PinMark::Reserved(reservation) => row
                .tooltip(wrapped_tip(
                    reservation.reason.clone().into(),
                    self.theme.clone(),
                    self.fonts.ui.clone(),
                    360.,
                ))
                .into_any_element(),
            PinMark::Pinned => row.into_any_element(),
        }
    }

    /// The roles a CLI cannot run, read-only, with the reason from `agent_limits` on hover.
    fn locked_role_row(
        &self,
        agent: &str,
        roles: &[roomia_core::roles::Role],
        reason: &str,
    ) -> AnyElement {
        let s = &self.theme.sizes;
        let c = &self.theme.colors;
        let names: Vec<_> = roles.iter().map(|role| role.name()).collect();
        div()
            .id(SharedString::from(format!("{agent}-role-locked")))
            .px(px(s.pad))
            .py(px(s.tiny))
            .flex()
            .gap(px(s.pad_small))
            .items_center()
            .text_size(px(s.text_label))
            .text_color(hsla(c.faint))
            .child(icon(Icon::Lock, s.text_small, c.faint))
            .child(div().child(words::locked_roles(&names.join(", "))))
            .tooltip(wrapped_tip(
                reason.to_owned().into(),
                self.theme.clone(),
                self.fonts.ui.clone(),
                360.,
            ))
            .into_any_element()
    }

    /// "Sandbox: required", read-only, with the reason from `agent_limits` on hover.
    fn sandbox_required_row(&self, agent: &str, reason: &str) -> AnyElement {
        let s = &self.theme.sizes;
        let c = &self.theme.colors;
        div()
            .id(SharedString::from(format!("{agent}-sandbox-locked")))
            .px(px(s.pad))
            .py(px(s.tiny))
            .flex()
            .gap(px(s.pad_small))
            .items_center()
            .text_size(px(s.text_label))
            .text_color(hsla(c.faint))
            .child(icon(Icon::Lock, s.text_small, c.faint))
            .child(div().child(words::sandbox_required()))
            .tooltip(wrapped_tip(
                reason.to_owned().into(),
                self.theme.clone(),
                self.fonts.ui.clone(),
                360.,
            ))
            .into_any_element()
    }

    /// The three fixed role descriptions (Intern, Junior, Senior) under an agent's role dropdown.
    pub(super) fn role_summaries_card(&self, agent: &str) -> AnyElement {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        div()
            .id(SharedString::from(format!("role-summaries-{agent}")))
            .flex()
            .flex_col()
            .gap(px(s.tiny))
            .mb(px(12.0))
            .p(px(s.pad_small))
            .rounded(px(theme.radii.card))
            .border_1()
            .border_color(hsla(c.line_soft))
            .bg(hsla(c.raised))
            .child(
                div()
                    .text_size(px(s.text_small))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(c.muted))
                    .child(settings_roles::text::role_descriptions_heading()),
            )
            .children(RoleSummary::all().into_iter().map(|summary| {
                div()
                    .flex()
                    .flex_wrap()
                    .items_baseline()
                    .gap(px(s.small))
                    .text_size(px(s.text_small))
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(hsla(c.text))
                            .child(settings_roles::text::role_name(summary.role)),
                    )
                    .child(div().text_color(hsla(c.muted)).child(summary.description()))
            }))
            .into_any_element()
    }
}
