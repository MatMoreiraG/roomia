//! The Usage screen, opened from the sidebar: the tokens of every account over time, in total, per
//! agent and account and per room, and each account's quota windows. The figures come from
//! `state::usage_screen`, read in the background; the quota rows are the sidebar's.

use chrono::Local;
use gpui::{
    AnyElement, Context, Div, FocusHandle, FontWeight, KeyDownEvent, MouseButton, SharedString,
    Task, Window, div, prelude::*, px, relative,
};

use super::{
    RoomiaApp,
    quota::window_name,
    widgets::{button, hsla, modal_backdrop, modal_buttons, modal_card, modal_title},
};
use crate::{
    state::{
        room::{QuotaBlock, QuotaStatus, capitalize, group_quotas},
        usage_screen::{self, Report, Spans, Split, Standing, TallyText, reset_text, standing},
    },
    theme::Theme,
};

const WIDTH: f32 = 720.0;
/// One column of figures, wide enough for `12M + unknown`.
const FIGURE_WIDTH: f32 = 130.0;
/// How often the open screen reads again.
const READ_MS: u64 = 30_000;

/// The open screen.
pub(super) struct UsagePanel {
    /// `None` until the first read is in.
    report: Option<Result<Report, String>>,
    focus: FocusHandle,
    /// Reads while the screen is open; dropped with it.
    _read: Task<()>,
}

impl RoomiaApp {
    pub(super) fn open_usage(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dropdown.close();
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        let read = cx.spawn(async move |this, cx| {
            loop {
                let Ok(include_temporary) =
                    this.read_with(cx, |app, _| app.settings.sidebar.show_temporary)
                else {
                    break;
                };
                let report = cx
                    .background_executor()
                    .spawn(async move { usage_screen::read(include_temporary) })
                    .await;
                if this
                    .update(cx, |app, cx| {
                        if let Some(panel) = &mut app.usage {
                            panel.report = Some(report);
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
                let Ok((every, presence)) = this.read_with(cx, |app, _| app.poll_wait(READ_MS))
                else {
                    break;
                };
                presence.pause(every, cx.background_executor()).await;
            }
        });
        self.usage = Some(UsagePanel {
            report: None,
            focus,
            _read: read,
        });
        cx.notify();
    }

    fn close_usage(&mut self, cx: &mut Context<Self>) {
        self.usage = None;
        self.focus_pending = true;
        cx.notify();
    }

    pub(super) fn usage_overlay(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let panel = self.usage.as_ref()?;
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let body = div()
            .id("usage-body")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(s.pad));
        let body = match &panel.report {
            None => body
                .child(faint(theme, text::reading()))
                .child(self.usage_quotas()),
            Some(Err(error)) => body
                .child(
                    div()
                        .flex_none()
                        .text_color(hsla(c.bad))
                        .child(error.clone()),
                )
                .child(self.usage_quotas()),
            Some(Ok(report)) => body
                .child(total_section(theme, report))
                .child(accounts_section(theme, report))
                .child(self.usage_quotas())
                .child(rooms_section(theme, report)),
        };
        let focus = panel.focus.clone();
        let card = modal_card(theme, WIDTH)
            .max_w_full()
            .h(relative(0.9))
            .min_h_0()
            .overflow_hidden()
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                focus.focus(window, cx);
                cx.stop_propagation();
            })
            .child(modal_title(theme, text::title()))
            .child(body)
            .child(
                modal_buttons(theme).child(
                    button(theme, "close-usage", text::close(), false)
                        .on_click(cx.listener(|this, _, _, cx| this.close_usage(cx))),
                ),
            );
        Some(
            modal_backdrop(theme, "usage-screen")
                .p(px(s.pad))
                .track_focus(&panel.focus)
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                    if event.keystroke.key == "escape" {
                        cx.stop_propagation();
                        this.close_usage(cx);
                    }
                }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.close_usage(cx)),
                )
                .occlude()
                .child(card)
                .into_any_element(),
        )
    }

    /// The quota windows of every account, as the sidebar has them for the selected room.
    fn usage_quotas(&self) -> Div {
        let theme = &self.theme;
        let programs = group_quotas(self.shell.quotas());
        let section = section(theme, text::quota());
        if programs.is_empty() {
            return section.child(faint(theme, text::no_quota()));
        }
        section.children(
            programs
                .iter()
                .flat_map(|program| &program.blocks)
                .map(|block| quota_block(theme, block)),
        )
    }
}

fn section(theme: &Theme, title: &'static str) -> Div {
    div()
        .flex_none()
        .flex()
        .flex_col()
        .gap(px(theme.sizes.pad_small))
        .child(
            div()
                .text_size(px(theme.sizes.text_title))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(hsla(theme.colors.ink))
                .child(title),
        )
}

/// A titled block, the title on top, as the quota blocks are.
fn block(theme: &Theme) -> Div {
    div()
        .flex_none()
        .flex()
        .flex_col()
        .gap(px(2.))
        .pt(px(6.))
        .border_t_1()
        .border_color(hsla(theme.colors.line_soft))
}

fn block_title(theme: &Theme, title: impl Into<SharedString>) -> Div {
    div()
        .flex_1()
        .min_w_0()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(hsla(theme.colors.ink))
        .child(title.into())
}

fn faint(theme: &Theme, text: impl Into<SharedString>) -> Div {
    div()
        .flex_none()
        .text_color(hsla(theme.colors.faint))
        .child(text.into())
}

/// A label and its three figures, in columns.
fn row(theme: &Theme, label: &'static str, cells: [String; 3]) -> Div {
    div()
        .flex()
        .gap(px(8.))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_color(hsla(theme.colors.muted))
                .child(label),
        )
        .children(cells.map(|cell| {
            div()
                .w(px(FIGURE_WIDTH))
                .min_w_0()
                .flex()
                .justify_end()
                .child(cell)
        }))
}

fn figures(spans: Spans) -> [String; 3] {
    [spans.day.text(), spans.week.text(), spans.all.text()]
}

fn column_heads(theme: &Theme) -> Div {
    row(
        theme,
        "",
        [text::day(), text::week(), text::all_time()].map(str::to_owned),
    )
    .flex_none()
    .text_color(hsla(theme.colors.faint))
}

fn split_block(theme: &Theme, title: String, usage: &Split) -> Div {
    block(theme)
        .child(block_title(theme, title))
        .child(row(theme, text::leader(), figures(usage.leader)))
        .child(row(theme, text::jobs(), figures(usage.jobs)))
}

fn total_section(theme: &Theme, report: &Report) -> Div {
    let section = section(theme, text::tokens())
        .child(column_heads(theme))
        .child(
            block(theme)
                .child(row(theme, text::leader(), figures(report.total.leader)))
                .child(row(theme, text::jobs(), figures(report.total.jobs)))
                .child(
                    row(theme, text::total(), figures(report.total.total()))
                        .font_weight(FontWeight::SEMIBOLD),
                ),
        )
        .child(faint(theme, text::note()));
    if report.unread_rooms == 0 {
        return section;
    }
    section.child(
        div()
            .flex_none()
            .text_color(hsla(theme.colors.warn))
            .child(text::unread_rooms(report.unread_rooms)),
    )
}

fn accounts_section(theme: &Theme, report: &Report) -> Div {
    let section = section(theme, text::accounts());
    if report.accounts.is_empty() {
        return section.child(faint(theme, text::no_accounts()));
    }
    section
        .child(column_heads(theme))
        .children(report.accounts.iter().map(|row| {
            let account = row
                .account
                .as_deref()
                .map_or_else(|| text::unknown_account().to_owned(), capitalize);
            split_block(theme, format!("{account} · {}", row.agent), &row.usage)
        }))
}

fn rooms_section(theme: &Theme, report: &Report) -> Div {
    let section = section(theme, text::rooms());
    if report.rooms.is_empty() {
        return section.child(faint(theme, text::no_rooms()));
    }
    section
        .child(column_heads(theme))
        .children(
            report
                .rooms
                .iter()
                .map(|room| split_block(theme, room.name.clone(), &room.usage)),
        )
}

fn quota_block(theme: &Theme, quota: &QuotaBlock) -> Div {
    let c = &theme.colors;
    let title = if quota.provider == "opencode" {
        format!("OpenCode · {}", quota.title)
    } else {
        capitalize(&quota.title)
    };
    let (available, color) = match standing(&quota.status) {
        Standing::Available => (text::available(), c.good),
        Standing::NotAvailable => (text::not_available(), c.warn),
        Standing::Unknown => (text::unknown(), c.faint),
    };
    let element = block(theme).child(
        div()
            .flex()
            .gap(px(8.))
            .child(block_title(theme, title))
            .child(div().flex_none().text_color(hsla(color)).child(available)),
    );
    match &quota.status {
        QuotaStatus::Windows(windows) => element.children(windows.iter().map(|window| {
            let used = if window.used_percent.is_some() {
                window.label.clone()
            } else {
                text::unknown().to_owned()
            };
            let mut reset = reset_text(window.resets_at, &Local);
            if window.stale {
                reset = format!("{reset} · {}", text::stale());
            }
            div()
                .flex()
                .gap(px(8.))
                .text_color(hsla(c.muted))
                .child(div().w(px(FIGURE_WIDTH)).child(window_name(window)))
                .child(div().flex_1().min_w_0().child(used))
                .child(div().flex_none().child(reset))
        })),
        QuotaStatus::Availability(status) => {
            element.child(div().text_color(hsla(c.muted)).child(status.text.clone()))
        }
        QuotaStatus::Error(error) => {
            element.child(div().text_color(hsla(c.warn)).child(error.clone()))
        }
    }
}

mod text {
    use roomia_i18n::t;

    pub fn title() -> &'static str {
        t("usage.title", "Usage")
    }
    pub fn close() -> &'static str {
        t("usage.close", "Close")
    }
    pub fn reading() -> &'static str {
        t("usage.reading", "Reading the rooms…")
    }
    pub fn tokens() -> &'static str {
        t("usage.tokens", "Tokens")
    }
    pub fn accounts() -> &'static str {
        t("usage.accounts", "Agents and accounts")
    }
    pub fn rooms() -> &'static str {
        t("usage.rooms", "Rooms")
    }
    pub fn quota() -> &'static str {
        t("usage.quota", "Quota")
    }
    pub fn day() -> &'static str {
        t("usage.day", "Last 24h")
    }
    pub fn week() -> &'static str {
        t("usage.week", "7 days")
    }
    pub fn all_time() -> &'static str {
        t("usage.all_time", "All time")
    }
    pub fn leader() -> &'static str {
        t("usage.leader", "Leader")
    }
    pub fn jobs() -> &'static str {
        t("usage.jobs", "Jobs")
    }
    pub fn total() -> &'static str {
        t("usage.total", "Total")
    }
    pub fn note() -> &'static str {
        t(
            "usage.note",
            "Input and output tokens. The leader counts ended sessions only.",
        )
    }
    pub fn unread_rooms(count: usize) -> String {
        t(
            "usage.unread_rooms",
            "Rooms that could not be read in full: {count}. What is missing is not in the \
             account figures.",
        )
        .replace("{count}", &count.to_string())
    }
    pub fn unknown() -> &'static str {
        t("usage.unknown", "Unknown")
    }
    pub fn unknown_account() -> &'static str {
        t("usage.unknown_account", "Unknown account")
    }
    pub fn no_accounts() -> &'static str {
        t("usage.no_accounts", "No usage recorded.")
    }
    pub fn no_rooms() -> &'static str {
        t("usage.no_rooms", "No rooms yet.")
    }
    pub fn no_quota() -> &'static str {
        t(
            "usage.no_quota",
            "Unknown. Open a room to read the account quotas.",
        )
    }
    pub fn available() -> &'static str {
        t("usage.available", "Available")
    }
    pub fn not_available() -> &'static str {
        t("usage.not_available", "Not available")
    }
    pub fn stale() -> &'static str {
        t("usage.stale", "stale")
    }
}
