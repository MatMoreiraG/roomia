use super::*;

impl RoomiaApp {
    pub(super) fn switching_control(
        &self,
        room: &Path,
        current: &str,
        phase: SwitchPhase,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = &self.theme;
        let text = match phase {
            SwitchPhase::TimedOut => words::handoff_timed_out().to_owned(),
            SwitchPhase::Ending => words::switching_leader().to_owned(),
            SwitchPhase::Failed => words::switch_leader_failed().to_owned(),
            _ => words::waiting_handoff(current),
        };
        let cancel_room = room.to_owned();
        let switch_room = room.to_owned();
        div()
            .flex()
            .items_center()
            .gap(px(theme.sizes.pad_small))
            .text_color(hsla(theme.colors.muted))
            .child(text)
            .when(phase != SwitchPhase::Ending, |el| {
                el.child(
                    button(theme, "handoff-cancel", words::cancel(), false).on_click(cx.listener(
                        move |this, _, window, cx| {
                            this.advance_switch(&cancel_room, SwitchEvent::Cancel, window, cx);
                        },
                    )),
                )
                .child(
                    button(theme, "handoff-switch-now", words::switch_now(), false).on_click(
                        cx.listener(move |this, _, window, cx| {
                            this.advance_switch(&switch_room, SwitchEvent::SwitchNow, window, cx);
                        }),
                    ),
                )
            })
    }

    pub(super) fn leader_switch_control(
        &self,
        details: &RoomDetails,
        current: &str,
        focused: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let current = current.to_owned();
        let open = focused && self.dropdown.open() == Some(TopCard::SwitchLeader);
        let mut control = div()
            .relative()
            .flex()
            .items_center()
            .gap(px(s.tiny))
            .child(
                div()
                    .id("switch-leader-trigger")
                    .flex()
                    .items_center()
                    .gap(px(s.tiny))
                    .cursor_pointer()
                    .text_color(hsla(theme.colors.muted))
                    .child(div().font_weight(FontWeight::MEDIUM).child(current.clone()))
                    .child(
                        div()
                            .text_size(px(s.text_small))
                            .text_color(hsla(theme.colors.faint))
                            .child(if open { "▴" } else { "▾" }),
                    )
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_dropdown(TopCard::SwitchLeader, true, window, cx)
                    })),
            );
        if open {
            control = control
                .child(deferred(self.switch_leader_menu(details, &current, cx)).with_priority(1));
        }
        control
    }

    fn switch_leader_menu(
        &self,
        details: &RoomDetails,
        current: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        let c = &theme.colors;
        let s = &theme.sizes;
        let style = &theme.card;
        let mut menu = div()
            .id("switch-leader-menu")
            .absolute()
            .top(gpui::relative(1.))
            .left_0()
            .mt(px(s.tiny))
            .min_w(px(s.top_menu_who_width * 2.0))
            .max_h(px(s.top_menu_max_height))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .py(px(s.tiny))
            .rounded(px(theme.radii.card))
            .border(px(s.card_border_width))
            .border_color(hsla(c.line))
            .bg(hsla(c.card_base))
            .when(super::motion::shadow(), |el| {
                el.shadow(vec![
                    BoxShadow::new(px(0.), px(style.shadow_offset), hsla(c.shadow))
                        .blur_radius(px(style.shadow_blur)),
                ])
            })
            .occlude()
            .child(
                div()
                    .px(px(s.pad))
                    .py(px(s.tiny))
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(words::switch_leader_of(&details.name)),
            );
        for (index, choice) in details.lead_choices.iter().enumerate() {
            let is_current = choice.account == current;
            let detail = choice
                .model
                .as_deref()
                .map_or_else(|| words::provider_default().to_owned(), display_name);
            let mut row = div()
                .id(gpui::ElementId::NamedInteger(
                    "switch-leader-choice".into(),
                    index as u64,
                ))
                .flex()
                .flex_col()
                .px(px(s.pad))
                .py(px(s.tiny))
                .text_size(px(s.text_label))
                .when(index > 0, |el| {
                    el.border_t_1().border_color(hsla(c.line_soft))
                })
                .when(is_current, |el| el.opacity(theme.opacity.free_chair))
                .when(!is_current, |el| {
                    el.cursor_pointer().hover(|style| style.bg(hsla(c.hover)))
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(s.pad_small))
                        .child(draw_agent_icon(
                            icon_style::icon(&theme, &choice.account, &choice.program),
                            s.icon_small,
                            theme.tint(&choice.program),
                        ))
                        .child(
                            div()
                                .flex_1()
                                .flex()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .child(choice.account.clone())
                                .when_some(
                                    plan_label::plan_label(&choice.account, Some(&choice.program)),
                                    |el, plan| {
                                        el.child(
                                            div()
                                                .ml(px(s.tiny))
                                                .flex_none()
                                                .text_color(hsla(c.faint))
                                                .child(format!("· {plan}")),
                                        )
                                    },
                                ),
                        )
                        .when(is_current, |el| {
                            el.child(
                                div()
                                    .text_size(px(s.text_small))
                                    .text_color(hsla(c.faint))
                                    .child(words::current_leader()),
                            )
                        }),
                )
                .child(
                    div()
                        .pl(px(s.icon_small + s.pad_small))
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.faint))
                        .child(detail.to_owned()),
                );
            if !is_current {
                let choice = choice.clone();
                let details = details.clone();
                row = row.on_click(cx.listener(move |this, _, _, cx| {
                    this.switch_leader(&details, &choice, cx);
                }));
            }
            menu = menu.child(row);
        }
        menu = menu.child(
            div()
                .px(px(s.pad))
                .pt(px(s.pad_small))
                .text_size(px(s.text_small))
                .text_color(hsla(c.faint))
                .border_t_1()
                .border_color(hsla(c.line_soft))
                .child(words::switch_leader_help()),
        );
        menu.into_any_element()
    }
}
