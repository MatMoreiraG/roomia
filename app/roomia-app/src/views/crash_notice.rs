//! The first-screen notice about the previous run's crash (`crash.rs`, `state::last_crash`).
//! It appears once at start after a run that did not exit cleanly, in plain words, with a button
//! for the report folder and a Dismiss button. A clean start draws nothing.
//!
//! It also draws the warnings at the bottom. Low disk space: with a full disk no report can be
//! written; the reading comes from the heartbeat thread (`crash::low_disk`). A realtime CPU
//! limit that could not be raised at start (`roomia_core::realtime`).

use gpui::{AnyElement, Context, FontWeight, ParentElement, Styled, div, prelude::*, px};

use super::{
    RoomiaApp,
    widgets::{button, card_shadow, hsla},
};
use crate::crash;

mod words {
    use roomia_i18n::t;

    pub fn open_report_folder() -> &'static str {
        t("crash_notice.open_report_folder", "Open report folder")
    }
    pub fn dismiss() -> &'static str {
        t("crash_notice.dismiss", "Dismiss")
    }
    pub fn title() -> &'static str {
        t("crash_notice.title", "The app stopped last time")
    }
    pub fn kind_on_when(kind: &str, when: &str) -> String {
        t("crash_notice.kind_on_when", "{kind} on {when}.")
            .replace("{kind}", kind)
            .replace("{when}", when)
    }
    pub fn realtime_title() -> &'static str {
        t("realtime_notice.title", "Realtime limit is too low")
    }
    pub fn low_disk_title() -> &'static str {
        t("disk_notice.title", "Free disk space is low")
    }
    pub fn low_disk_text(free: &str) -> String {
        t(
            "disk_notice.text",
            "{free} left on the disk with the crash reports. When it is full, the app can stop without writing a report.",
        )
        .replace("{free}", free)
    }
}

impl RoomiaApp {
    /// Hides the notice for this session.
    pub(super) fn dismiss_crash_notice(&mut self, cx: &mut Context<Self>) {
        if self.crash_notice.take().is_some() {
            cx.notify();
        }
    }

    /// The warnings at the bottom (low disk space, realtime limit), or `None` without any.
    pub(super) fn bottom_notices_overlay(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let sizes = &self.theme.sizes;
        let cards: Vec<AnyElement> = [self.realtime_card(cx), self.low_disk_card(cx)]
            .into_iter()
            .flatten()
            .collect();
        if cards.is_empty() {
            return None;
        }
        Some(
            div()
                .id("bottom-notices")
                .absolute()
                .bottom(px(sizes.gap))
                .left_0()
                .right_0()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(sizes.gap))
                .children(cards)
                .into_any_element(),
        )
    }

    /// The low disk space warning, or `None` while space is fine or after a dismissal.
    fn low_disk_card(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let free = self.low_disk.shown()?;
        let dismiss = button(&self.theme, "disk-dismiss", words::dismiss(), false).on_click(
            cx.listener(|this, _, _, cx| {
                this.low_disk.dismiss();
                cx.notify();
            }),
        );
        Some(self.warning_card(
            "low-disk",
            words::low_disk_title(),
            words::low_disk_text(&free),
            dismiss,
        ))
    }

    /// The warning for a realtime CPU limit that could not be raised at start (issue 430).
    fn realtime_card(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.realtime_dismissed {
            return None;
        }
        let text = roomia_core::realtime::status().and_then(roomia_core::realtime::warning)?;
        let dismiss = button(&self.theme, "realtime-dismiss", words::dismiss(), false).on_click(
            cx.listener(|this, _, _, cx| {
                this.realtime_dismissed = true;
                cx.notify();
            }),
        );
        Some(self.warning_card("realtime-limit", words::realtime_title(), text, dismiss))
    }

    fn warning_card(
        &self,
        id: &'static str,
        title: &'static str,
        text: String,
        dismiss: impl IntoElement,
    ) -> AnyElement {
        let theme = &self.theme;
        let colors = &theme.colors;
        let sizes = &theme.sizes;
        div()
            .id(id)
            .w(px(sizes.crash_notice_width))
            .p(px(sizes.pad + sizes.small))
            .flex()
            .flex_col()
            .gap(px(sizes.pad_small))
            .rounded(px(theme.radii.card))
            .border_1()
            .border_color(hsla(colors.crash))
            .bg(hsla(colors.card_base))
            .text_size(px(sizes.text_label))
            .text_color(hsla(colors.text))
            .child(
                div()
                    .text_size(px(sizes.text_title))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(colors.crash))
                    .child(title),
            )
            .child(text)
            .child(div().flex().justify_end().child(dismiss))
            .into_any_element()
    }

    /// The notice over the first screen, or `None` after a clean start or a dismissal.
    pub(super) fn crash_notice_overlay(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let notice = self.crash_notice.as_ref()?;
        let theme = &self.theme;
        let colors = &theme.colors;
        let sizes = &theme.sizes;
        let reports = crash::reports_dir();
        let when = notice.when_text();
        let label = notice.kind.label();
        let cause = notice.cause.clone();
        let events = notice.events.clone();
        let mut buttons: Vec<AnyElement> = Vec::new();
        if let Some(dir) = reports {
            buttons.push(
                button(
                    theme,
                    "crash-report-folder",
                    words::open_report_folder(),
                    true,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.open_with_system(&dir);
                    this.dismiss_crash_notice(cx);
                }))
                .into_any_element(),
            );
        }
        buttons.push(
            button(theme, "crash-dismiss", words::dismiss(), false)
                .on_click(cx.listener(|this, _, _, cx| this.dismiss_crash_notice(cx)))
                .into_any_element(),
        );
        let card = div()
            .id("last-crash")
            .w(px(sizes.crash_notice_width))
            .p(px(sizes.pad + sizes.small))
            .flex()
            .flex_col()
            .gap(px(sizes.pad_small))
            .rounded(px(theme.radii.card))
            .border_1()
            .border_color(hsla(colors.crash))
            .bg(hsla(colors.card_base))
            .map(|el| card_shadow(el, theme))
            .text_size(px(sizes.text_label))
            .text_color(hsla(colors.muted))
            .child(
                div()
                    .text_size(px(sizes.text_title))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(colors.crash))
                    .child(words::title()),
            )
            .child(words::kind_on_when(label, &when))
            .child(div().text_color(hsla(colors.text)).child(cause))
            .children(events.into_iter().map(|event| {
                div()
                    .h(px(sizes.crash_event_height))
                    .font(self.fonts.mono.clone())
                    .text_size(px(sizes.text_small))
                    .text_color(hsla(colors.faint))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(event)
            }))
            .child(
                div()
                    .pt(px(sizes.small))
                    .flex()
                    .flex_wrap()
                    .justify_end()
                    .gap(px(sizes.pad_small))
                    .children(buttons),
            );
        Some(
            div()
                .id("last-crash-notice")
                .absolute()
                .top(px(sizes.top_bar_height + sizes.gap))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(card)
                .into_any_element(),
        )
    }
}
