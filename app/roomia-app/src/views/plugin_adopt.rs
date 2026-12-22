//! Confirmation dialog for an origin adoption (#153 point 3, slice 3). It is built like the
//! install review in `plugin_install.rs`: the same facts as the CLI, and dangerous permissions
//! unchecked until the user ticks them again, as the core requires.

use gpui::{Context, Div, FocusHandle, FontWeight, KeyDownEvent, Stateful, div, prelude::*, px};

use super::{
    plugins::PluginsWindow,
    widgets::{button, hsla, toggle},
};
use crate::{
    state::plugins::{AdoptionPermission, AdoptionReview},
    theme::Theme,
};

pub(super) fn dialog(
    review: &AdoptionReview,
    focus: &FocusHandle,
    busy: bool,
    theme: &Theme,
    cx: &mut Context<PluginsWindow>,
) -> Stateful<Div> {
    let s = &theme.sizes;
    let c = &theme.colors;
    let can_confirm = review.can_confirm() && !busy;
    let (dangerous, common) = review
        .permissions
        .split_at(review.permissions.partition_point(|item| item.row.dangerous));
    let facts = div()
        .flex()
        .flex_col()
        .gap(px(s.small))
        .text_size(px(s.text_small))
        .text_color(hsla(c.muted))
        .children(review.facts.iter().map(|fact| div().child(fact.clone())));
    let body = div()
        .id("plugin-adopt-details")
        .min_h_0()
        .overflow_y_scroll()
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(s.pad_small))
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(px(s.text_title))
                        .child(review.name.clone()),
                )
                .child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.muted))
                        .child(format!("{} · {}", review.id, review.version)),
                )
                .child(div().text_color(hsla(c.warn)).child(text::title()))
                .child(facts)
                .child(div().text_color(hsla(c.warn)).child(text::unverified()))
                .when(!dangerous.is_empty(), |el| {
                    el.child(
                        div()
                            .flex()
                            .flex_col()
                            .p(px(s.pad_small))
                            .rounded(px(theme.radii.row))
                            .bg(hsla(c.warn.fade(theme.opacity.pill_soft)))
                            .child(
                                div()
                                    .text_color(hsla(c.warn))
                                    .child(text::dangerous_permissions()),
                            )
                            .child(
                                div()
                                    .text_size(px(s.text_small))
                                    .text_color(hsla(c.muted))
                                    .child(text::dangerous_note()),
                            )
                            .children(dangerous.iter().enumerate().map(|(index, item)| {
                                permission(item, index, can_confirm, theme, cx)
                            })),
                    )
                })
                .when(!common.is_empty(), |el| {
                    el.child(div().child(text::common_permissions())).children(
                        common.iter().enumerate().map(|(index, item)| {
                            permission(
                                item,
                                index + dangerous.len(),
                                can_confirm,
                                theme,
                                cx,
                            )
                        }),
                    )
                })
                .when(review.permissions.is_empty(), |el| {
                    el.child(
                        div()
                            .text_color(hsla(c.muted))
                            .child(text::no_permissions()),
                    )
                }),
        );
    let footer = div()
        .flex()
        .flex_none()
        .justify_end()
        .gap(px(s.pad_small));
    let footer = if review.error.is_some() {
        // The adoption is spent after a failed Confirm, so the only step left is to close.
        footer.child(
            button(theme, "close-plugin-adopt", text::close(), false).on_click(cx.listener(
                |this, _, window, cx| this.cancel_adoption(window, cx),
            )),
        )
    } else {
        footer
            .child(
                button(theme, "cancel-plugin-adopt", text::cancel(), false)
                    .when(busy, |el| el.cursor_default().opacity(theme.opacity.stopped))
                    .when(!busy, |el| {
                        el.on_click(cx.listener(|this, _, window, cx| {
                            this.cancel_adoption(window, cx)
                        }))
                    }),
            )
            .child(
                button(theme, "confirm-plugin-adopt", text::confirm(), true)
                    .when(!can_confirm, |el| {
                        el.cursor_default().opacity(theme.opacity.stopped)
                    })
                    .when(can_confirm, |el| {
                        el.on_click(cx.listener(|this, _, window, cx| {
                            this.confirm_adoption(window, cx)
                        }))
                    }),
            )
    };
    let card = div()
        .w(px(s.dialog_width))
        .max_w_full()
        .max_h_full()
        .overflow_hidden()
        .flex()
        .flex_col()
        .gap(px(s.pad_small))
        .p(px(s.pad))
        .rounded(px(theme.radii.card))
        .border_1()
        .border_color(hsla(c.line))
        .bg(hsla(c.card_base))
        .child(body)
        .children(
            review
                .error
                .as_ref()
                .map(|error| div().text_color(hsla(c.bad)).child(error.clone())),
        )
        .child(footer);
    div()
        .id("plugin-adopt-dialog")
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .p(px(s.pad))
        .bg(hsla(c.shadow))
        .occlude()
        .track_focus(focus)
        .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
            cx.stop_propagation();
            if event.keystroke.key == "escape" {
                this.cancel_adoption(window, cx);
            }
        }))
        .child(card)
}

fn permission(
    item: &AdoptionPermission,
    index: usize,
    active: bool,
    theme: &Theme,
    cx: &mut Context<PluginsWindow>,
) -> Div {
    let s = &theme.sizes;
    let c = &theme.colors;
    let row = &item.row;
    let switchable = active && row.unavailable.is_none();
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(s.pad_small))
        .py(px(s.small))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_color(hsla(if row.dangerous { c.warn } else { c.text }))
                .child(row.name.clone())
                .children(
                    item.scope
                        .clone()
                        .into_iter()
                        .chain(row.unavailable.map(str::to_owned))
                        .map(|detail| {
                            div()
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.muted))
                                .child(detail)
                        }),
                ),
        )
        .child(
            toggle(theme, ("adopt-permission", index), row.granted)
                .when(!switchable, |el| {
                    el.cursor_default()
                        .opacity(theme.opacity.stopped)
                        .hover(|style| style.border_color(hsla(c.line)))
                })
                .when(switchable, |el| {
                    el.on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_adoption_permission(index, cx)
                    }))
                }),
        )
}

mod text {
    use roomia_i18n::t;

    pub fn title() -> &'static str {
        t("plugin_adopt.title", "Origin adoption required")
    }

    pub fn unverified() -> &'static str {
        t("plugin_install.unverified", "Unverified plugin")
    }

    pub fn dangerous_permissions() -> &'static str {
        t(
            "plugin_install.dangerous_permissions",
            "Dangerous permissions",
        )
    }

    pub fn dangerous_note() -> &'static str {
        t(
            "plugin_adopt.dangerous_note",
            "Adoption clears dangerous permissions. Tick each one again to grant it.",
        )
    }

    pub fn common_permissions() -> &'static str {
        t("plugin_install.common_permissions", "Common permissions")
    }

    pub fn no_permissions() -> &'static str {
        t("plugin_install.no_permissions", "No permissions requested")
    }

    pub fn cancel() -> &'static str {
        t("plugin_install.cancel", "Cancel")
    }

    pub fn close() -> &'static str {
        t("plugins.close", "Close")
    }

    pub fn confirm() -> &'static str {
        t("plugin_adopt.confirm", "Adopt and install")
    }
}
