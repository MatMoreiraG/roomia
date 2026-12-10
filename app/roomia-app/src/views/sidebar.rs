//! The retractable sidebar: rooms, account quotas and a shortcut to the vault.

use std::{ops::Range, time::Duration};

use gpui::{
    Animation, AnimationExt, AnyElement, Context, ElementId, FontWeight, IntoElement,
    ParentElement, SharedString, Styled, Window, div, ease_in_out, prelude::*, px, uniform_list,
};

use super::{
    RoomiaApp,
    widgets::{Icon, card, card_head, hsla, icon, tip},
};
use crate::{state::memory::VaultPreview, theme::Side};

impl RoomiaApp {
    pub(super) fn sidebar(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let width = s.sidebar_width;

        let head = div()
            .h(px(s.bar_height))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(s.pad_small))
            .pl(px(s.pad + s.tiny))
            .pr(px(s.pad_small))
            .child(
                div()
                    .size(px(s.icon + s.tiny))
                    .rounded(px(theme.radii.logo))
                    .bg(hsla(c.accent))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .size(px(s.status_dot))
                            .rounded(px(theme.radii.logo * 0.4))
                            .bg(hsla(c.accent_3)),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("roomia"),
            )
            .child(
                self.icon_button("close-sidebar", Icon::Side, cx)
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_sidebar(cx))),
            );

        let list = &self.shell.list;
        let missing = list.missing;
        let show_missing = self.shell.show_missing;
        let missing_action = |label| {
            div()
                .id("toggle-missing")
                .cursor_pointer()
                .text_color(hsla(c.accent_2))
                .hover(|style| style.text_color(hsla(c.text)))
                .child(label)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.shell.toggle_missing();
                    cx.notify();
                }))
        };
        let summary: SharedString = if self.shell.index_loaded() {
            list.summary().into()
        } else {
            "reading...".into()
        };
        let label = div()
            .flex()
            .flex_none()
            .justify_between()
            .px(px(s.pad + s.small))
            .pt(px(s.pad_small + s.tiny))
            .pb(px(s.small))
            .text_size(px(s.text_small))
            .text_color(hsla(c.faint))
            .child("Rooms")
            .child(
                div()
                    .flex()
                    .gap(px(s.small))
                    .child(summary)
                    .when(missing > 0 && show_missing, |el| {
                        el.child(missing_action("Hide"))
                    }),
            );

        let footer = (missing > 0 && !show_missing).then(|| {
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap_x(px(s.small))
                .px(px(s.pad + s.small))
                .py(px(s.pad_small))
                .border_t_1()
                .border_color(hsla(c.line))
                .text_size(px(s.text_small))
                .text_color(hsla(c.faint))
                // One line at any width: the text gives way (ellipsis), "Show" keeps its size.
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(format!("{missing} rooms with missing folders hidden.")),
                )
                .child(missing_action("Show").flex_none().whitespace_nowrap())
        });

        let count = list.rows.len();
        // Reserve two room rows so a short window shrinks Quota first.
        let min_rows_height = px(2.0 * (s.row_height + s.tiny));
        let rows: AnyElement = if let Some(error) = self.shell.index_error() {
            div()
                .flex_1()
                .min_h(min_rows_height)
                .overflow_hidden()
                .px(px(s.pad + s.small))
                .text_size(px(s.text_small))
                .text_color(hsla(c.bad))
                .child(error.to_owned())
                .into_any_element()
        } else if self.shell.index_loaded() && count == 0 {
            div()
                .flex_1()
                .min_h(min_rows_height)
                .overflow_hidden()
                .px(px(s.pad + s.small))
                .text_size(px(s.text_label))
                .text_color(hsla(c.faint))
                .child("No rooms yet. Rooms appear here once they have run a job.")
                .into_any_element()
        } else {
            uniform_list(
                "rooms",
                count,
                cx.processor(|this, range: Range<usize>, _window: &mut Window, cx| {
                    this.room_rows(range, cx)
                }),
            )
            .track_scroll(&self.list_scroll)
            .flex_1()
            .min_h(min_rows_height)
            .px(px(s.pad_small))
            .py(px(s.tiny))
            .into_any_element()
        };

        let mode = self.memory.preview;
        let arrow = div()
            .id("sidebar-memory-mode")
            .flex_none()
            .size(px(s.button))
            .rounded(px(theme.radii.button))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .text_color(hsla(c.faint))
            .hover(|style| style.bg(hsla(c.hover)).text_color(hsla(c.text)))
            .child("›")
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            // The arrow switches the mode; it must not also open the Memory tab.
            .on_click(cx.listener(|this, _, _, cx| {
                this.memory.cycle_preview();
                cx.stop_propagation();
                cx.notify();
            }));
        let preview = match mode {
            VaultPreview::Graph => self.vault_preview_graph(),
            VaultPreview::LastNote => self.vault_preview_last_note(cx),
        };
        let memory = card(
            &theme,
            c.neutral,
            card_head(&theme, "Room vault", mode.label()).child(arrow),
            div()
                .size_full()
                .rounded(px(theme.radii.button))
                .overflow_hidden()
                .child(preview),
        )
        .id("sidebar-memory")
        .flex_none()
        .h(px(s.memory_card_height))
        .m(px(s.pad_small))
        .cursor_pointer()
        .on_click(cx.listener(|this, _, _, cx| {
            this.tab = super::Tab::Memory;
            this.read_memory(cx);
            cx.notify();
        }));

        let quota = theme.layout.quota_card.then(|| {
            self.quota_card(cx)
                .flex_initial()
                .h(px(s.quota_card_height))
                .min_h(px(s.quota_card_min_height.min(s.quota_card_height)))
                .max_h(gpui::relative(s.quota_max_height_fraction))
                .mx(px(s.pad_small))
                .mt(px(s.pad_small))
        });
        let inner = div()
            .w(px(width))
            .h_full()
            .flex()
            .flex_col()
            .child(head)
            .child(label)
            .child(rows)
            .children(footer)
            .children(quota)
            .child(memory)
            .child(self.settings_entry(cx));

        let open = self.sidebar_open;
        let right = theme.layout.sidebar_side == Side::Right;
        let border = move |el: gpui::Div| {
            if right {
                el.border_l_1()
            } else {
                el.border_r_1()
            }
        };
        let shell = div()
            .h_full()
            .flex_none()
            .overflow_hidden()
            .bg(hsla(theme.backdrop(c.sidebar)))
            .border_color(hsla(c.line))
            .child(inner);
        let young = self
            .sidebar_toggled_at
            .map(|at| at.elapsed().as_millis() as u64);
        if !slide_plays(young, theme.motion.sidebar_ms, super::motion::moving()) {
            return shell
                .w(px(if open { width } else { 0. }))
                .when(open, border)
                .into_any_element();
        }
        shell
            .with_animation(
                ElementId::NamedInteger("sidebar".into(), self.sidebar_moves),
                Animation::new(Duration::from_millis(theme.motion.sidebar_ms))
                    .with_easing(ease_in_out),
                move |el, t| {
                    let shown = if open { t } else { 1. - t };
                    el.w(px(width * shown)).when(shown > 0., border)
                },
            )
            .into_any_element()
    }

    /// The sidebar foot: the gear that opens the Settings window.
    fn settings_entry(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        // A closed window's handle fails to update; the gear then opens a fresh one.
        let open = match self.settings_window {
            Some(window) => window.update(cx, |_, _, _| ()).is_ok(),
            None => false,
        };
        div()
            .id("open-settings")
            .flex_none()
            .h(px(s.row_height))
            .mx(px(s.pad_small))
            .mb(px(s.pad_small))
            .px(px(s.pad_small))
            .flex()
            .items_center()
            .gap(px(s.icon_gap))
            .rounded(px(theme.radii.row))
            .cursor_pointer()
            .text_size(px(s.text_label))
            .text_color(hsla(if open { c.text } else { c.faint }))
            .when(open, |el| el.bg(hsla(c.raised)))
            .when(!open, |el| {
                el.hover(|style| style.bg(hsla(c.hover)).text_color(hsla(c.text)))
            })
            .child(icon(
                Icon::Gear,
                s.icon,
                if open { c.text } else { c.faint },
            ))
            .child("Settings")
            .on_click(cx.listener(|this, _, _, cx| this.toggle_settings(cx)))
    }

    fn room_rows(&mut self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let selected = self.shell.selected().map(ToOwned::to_owned);
        let selection = self.shell.selection;
        range
            .filter_map(|ix| self.shell.list.rows.get(ix).cloned().map(|row| (ix, row)))
            .map(|(ix, row)| {
                let is_selected = selected.as_deref() == Some(row.path.as_path());
                // A leader running in this window counts as running too.
                let lead = self.leader_state(&row.path);
                let running = row.running || lead == Some(true);
                let text = if running { c.text } else { c.faint };
                let title: SharedString = row.path.display().to_string().into();
                let path = row.path.clone();
                let dot = div()
                    .size(px(s.status_dot))
                    .rounded_full()
                    .flex_none()
                    .when(running, |el| {
                        el.bg(hsla(c.good)).shadow(vec![
                            gpui::BoxShadow::new(
                                px(0.),
                                px(0.),
                                hsla(c.good.alpha(theme.opacity.dot_glow)),
                            )
                            .blur_radius(px(s.status_dot)),
                        ])
                    })
                    .when(!running, |el| el.border_1().border_color(hsla(c.faint)));
                let name = div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_baseline()
                    .gap(px(s.icon_gap))
                    .overflow_hidden()
                    .child(
                        div()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .when(running, |el| el.font_weight(FontWeight::SEMIBOLD))
                            .when(!running, |el| el.opacity(theme.opacity.stopped))
                            .child(row.name.clone()),
                    )
                    .when_some(row.hint.clone(), |el, hint| {
                        el.child(
                            div()
                                .flex_none()
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.faint))
                                .child(hint),
                        )
                    });
                let count = row.note(lead);
                let mark_height = s.row_height * 0.43;
                let element = div()
                    .id(ElementId::NamedInteger("room".into(), ix as u64))
                    .relative()
                    .h(px(s.row_height))
                    .flex()
                    .items_center()
                    .gap(px(s.pad_small))
                    .pl(px(s.pad))
                    .pr(px(s.pad_small))
                    .rounded(px(theme.radii.row))
                    .cursor_pointer()
                    .text_color(hsla(text))
                    .when(!row.exists, |el| el.opacity(theme.opacity.missing))
                    .when(!is_selected, |el| el.hover(|style| style.bg(hsla(c.hover))))
                    .tooltip(tip(title, theme.clone(), self.fonts.mono.clone()))
                    .child(dot)
                    .child(name)
                    .when_some(count, |el, count| {
                        el.child(
                            div()
                                .flex_none()
                                .font(self.fonts.mono.clone())
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.faint))
                                .child(count),
                        )
                    })
                    .on_click(cx.listener(move |this, _, _, cx| this.select(path.clone(), cx)));
                if !is_selected {
                    return element.into_any_element();
                }
                // The selected row: raised background and the accent marker grow in.
                let raised = c.raised;
                let accent = c.accent_2;
                let top = (s.row_height - mark_height) / 2.;
                if !super::motion::moving() {
                    return element
                        .bg(hsla(raised))
                        .child(
                            div()
                                .absolute()
                                .left(px(s.marker))
                                .top(px(top))
                                .w(px(s.marker))
                                .h(px(mark_height))
                                .rounded(px(s.tiny))
                                .bg(hsla(accent)),
                        )
                        .into_any_element();
                }
                element
                    .child(
                        div()
                            .absolute()
                            .left(px(s.marker))
                            .top(px(top))
                            .w(px(s.marker))
                            .h(px(mark_height))
                            .rounded(px(s.tiny))
                            .bg(hsla(accent))
                            .with_animation(
                                ElementId::NamedInteger("mark".into(), selection),
                                Animation::new(Duration::from_millis(theme.motion.select_ms))
                                    .with_easing(ease_in_out),
                                move |el, t| {
                                    el.h(px(mark_height * t))
                                        .top(px(top + mark_height * (1. - t) / 2.))
                                },
                            ),
                    )
                    .with_animation(
                        ElementId::NamedInteger("selected".into(), selection),
                        Animation::new(Duration::from_millis(theme.motion.select_ms))
                            .with_easing(ease_in_out),
                        move |el, t| el.bg(hsla(raised.alpha(raised.a * t))),
                    )
                    .into_any_element()
            })
            .collect()
    }
}

/// Whether the sidebar slide plays this frame: motion is on and the sidebar really opened or
/// closed `young_ms` ago, within the slide's own length. When motion turns back on long after
/// the last toggle, the slide must not replay, so it stays off.
fn slide_plays(young_ms: Option<u64>, slide_ms: u64, moving: bool) -> bool {
    moving && young_ms.is_some_and(|ms| ms <= slide_ms)
}

#[cfg(test)]
mod slide_tests {
    use super::slide_plays;

    #[test]
    fn the_slide_plays_only_just_after_a_real_toggle() {
        assert!(slide_plays(Some(0), 180, true));
        assert!(slide_plays(Some(180), 180, true));
        assert!(!slide_plays(None, 180, true));
        assert!(!slide_plays(Some(5_000), 180, true));
        assert!(!slide_plays(Some(0), 180, false));
    }
}
