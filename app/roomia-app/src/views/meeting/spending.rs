//! Meeting spending (plan row M25): token totals per speaker from
//! [`Meeting::token_usage`]. A call whose reading was never recorded shows as unavailable;
//! nothing is estimated.

use gpui::{Div, FontWeight, ParentElement, Styled, div, prelude::FluentBuilder, px};
use roomia_core::{
    adapter::Usage,
    meeting::{Meeting, Speaker, usage::Spending},
};

use super::super::{hsla, widgets::Icon, widgets::icon};
use crate::{state::memory::thousands, theme::Theme};

/// The spending card of a meeting: one row per participant, then the total.
pub(super) fn block(theme: &Theme, meeting: &Meeting) -> Div {
    let c = &theme.colors;
    let s = &theme.sizes;
    let usage = meeting.token_usage();

    let mut card = div()
        .flex()
        .flex_col()
        .flex_none()
        .gap(px(2.))
        .p(px(s.pad))
        .rounded(px(9.))
        .bg(hsla(c.quiet))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(7.))
                .pb(px(4.))
                .child(icon(Icon::Token, 14., c.teal))
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(px(13.))
                        .text_color(hsla(c.text))
                        .child(words::title()),
                ),
        );

    for (speaker, spending) in &usage.participants {
        let (name, detail) = participant(meeting, *speaker);
        card = card.child(row(theme, name, detail, spending));
        if let (Speaker::Guest(_), Some(known)) = (speaker, spending.known) {
            card = card.child(
                div()
                    .text_size(px(11.5))
                    .text_color(hsla(c.faint))
                    .child(words::breakdown(known)),
            );
        }
    }

    card.child(
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(s.pad))
            .mt(px(4.))
            .pt(px(6.))
            .border_t_1()
            .border_color(hsla(c.line))
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(13.))
                    .text_color(hsla(c.text))
                    .child(words::total()),
            )
            .child(reading(theme, &usage.total)),
    )
}

fn row(theme: &Theme, name: String, detail: Option<String>, spending: &Spending) -> Div {
    let c = &theme.colors;
    let s = &theme.sizes;
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(s.pad))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(7.))
                .min_w_0()
                .child(
                    div()
                        .text_size(px(13.))
                        .text_color(hsla(c.text))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(name),
                )
                .when_some(detail, |el, detail| {
                    el.child(
                        div()
                            .flex_none()
                            .text_size(px(12.))
                            .text_color(hsla(c.faint))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(detail),
                    )
                }),
        )
        .child(reading(theme, spending))
}

/// The right side of a spending row: the known sum, with the unread calls named, or
/// "Unavailable" when no call has a reading. `Spending::default` is a real zero.
fn reading(theme: &Theme, spending: &Spending) -> Div {
    let c = &theme.colors;
    let (text, color) = match (spending.known, spending.unavailable) {
        (Some(usage), 0) => (tokens(usage), c.text),
        (Some(usage), unavailable) => (
            format!(
                "{} · {}",
                tokens(usage),
                words::unavailable_count(unavailable)
            ),
            c.text,
        ),
        (None, 0) => (tokens(Usage::default()), c.muted),
        (None, _) => (words::unavailable().to_owned(), c.warn),
    };
    div()
        .flex_none()
        .text_size(px(13.))
        .text_color(hsla(color))
        .child(text)
}

fn tokens(usage: Usage) -> String {
    let total = usage.input_tokens.saturating_add(usage.output_tokens);
    let count = thousands(total);
    if total == 1 {
        words::token(&count)
    } else {
        words::tokens(&count)
    }
}

/// The display name of a speaker and, for a guest, its role.
fn participant(meeting: &Meeting, speaker: Speaker) -> (String, Option<String>) {
    match speaker {
        Speaker::Leader => (
            meeting
                .leader()
                .map_or_else(|| words::leader().to_owned(), |seat| seat.account.clone()),
            None,
        ),
        Speaker::Guest(n) => match meeting.setup().guests.iter().find(|g| g.seat == n) {
            Some(guest) => (guest.runs_on.account.clone(), Some(guest.role.clone())),
            None => (words::guest(n), None),
        },
        Speaker::Person => (words::person().to_owned(), None),
        Speaker::Roomia => (words::roomia().to_owned(), None),
    }
}

mod words {
    use roomia_core::adapter::Usage;
    use roomia_i18n::t;

    use crate::state::memory::thousands;

    pub fn breakdown(usage: Usage) -> String {
        t(
            "meeting.spending_breakdown",
            "{input} input · {cached} cached · {output} output",
        )
        .replace("{input}", &thousands(usage.input_tokens))
        .replace("{cached}", &thousands(usage.cached_tokens))
        .replace("{output}", &thousands(usage.output_tokens))
    }

    pub fn title() -> &'static str {
        t("meeting.spending_title", "Spending")
    }
    pub fn total() -> &'static str {
        t("meeting.spending_total", "Total")
    }
    pub fn leader() -> &'static str {
        t("meeting.spending_leader", "Leader")
    }
    pub fn person() -> &'static str {
        t("meeting.spending_person", "Person")
    }
    pub fn roomia() -> &'static str {
        t("meeting.spending_roomia", "Roomia")
    }
    pub fn guest(n: u8) -> String {
        t("meeting.spending_guest", "Guest {n}").replace("{n}", &n.to_string())
    }
    pub fn token(count: &str) -> String {
        t("meeting.spending_token_one", "{count} token").replace("{count}", count)
    }
    pub fn tokens(count: &str) -> String {
        t("meeting.spending_tokens_many", "{count} tokens").replace("{count}", count)
    }
    pub fn unavailable() -> &'static str {
        t("meeting.spending_unavailable", "Unavailable")
    }
    pub fn unavailable_count(count: usize) -> String {
        t("meeting.spending_unavailable_count", "{count} unavailable")
            .replace("{count}", &count.to_string())
    }
}
