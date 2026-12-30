//! Planning room list and overview: a left rail listing "All rooms" and each configured room slot,
//! paired with the overview page on the right ("In progress" and "Recent minutes").

use std::path::Path;

use gpui::{
    AnyElement, BoxShadow, Context, Div, FontWeight, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, div, prelude::FluentBuilder,
    px, relative,
};
use roomia_core::meeting::{Meeting, slots::Slot};

use super::super::{
    RoomiaApp, hsla,
    widgets::{Icon, button, icon, note},
};
use crate::{
    state::meeting::{ActiveView, PlanningTab, Selection},
    theme::{Color, Theme},
};

const RAIL_WIDTH_FRACTION: f32 = 0.20;
const RAIL_MIN_WIDTH: f32 = 124.0;
const OVERVIEW_MAX_WIDTH: f32 = 800.0;
const QUIET_ALPHA: f32 = 0.06;
const WASH_ALPHA: f32 = 0.13;

impl RoomiaApp {
    /// Renders the Planning room rail on the left and the active Planning page on the right.
    pub(super) fn planning_rooms_view(&self, room: &Path, cx: &mut Context<Self>) -> AnyElement {
        let Some(tab) = self.meetings.tab(room) else {
            return div().flex_1().min_w_0().min_h_0().into_any_element();
        };
        let c = &self.theme.colors;
        let s = &self.theme.sizes;

        div()
            .id(SharedString::from(format!(
                "planning-rooms-{}",
                room.display()
            )))
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_row()
            .gap(px(s.pad))
            .border_t_1()
            .border_color(hsla(c.line))
            .child(self.planning_rail(room, tab, cx))
            .child(self.planning_right_pane(room, tab, cx))
            .into_any_element()
    }

    fn planning_rail(&self, room: &Path, tab: &PlanningTab, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let overview_selected = matches!(tab.selection(), Selection::Overview);
        let room_path = room.to_owned();

        let all_rooms_btn = rail_button_shell(
            theme,
            SharedString::from(format!("planning-all-rooms-{}", room.display())),
            overview_selected,
        )
        .py(px(s.pad_small))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(s.icon_gap))
                .min_w_0()
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .text_size(px(s.text_label))
                        .text_color(hsla(if overview_selected { c.text } else { c.muted }))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(words::all_rooms()),
                ),
        )
        .on_click(cx.listener(move |this, _, _, cx| {
            if let Some(tab) = this.meetings.tab_mut(&room_path)
                && tab.open_overview()
            {
                cx.notify();
            }
        }));

        let mut rail = div()
            .id(SharedString::from(format!(
                "planning-rail-{}",
                room.display()
            )))
            .flex_none()
            .w(relative(RAIL_WIDTH_FRACTION))
            .min_w(px(RAIL_MIN_WIDTH))
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(s.small))
            .pt(px(s.pad_small))
            .pr(px(s.pad_small))
            .pb(px(s.pad_small))
            .border_r_1()
            .border_color(hsla(c.line))
            .overflow_y_scroll()
            .child(all_rooms_btn);

        for (index, slot) in tab.slots().iter().enumerate() {
            rail = rail.child(self.planning_rail_slot(room, tab, index, slot, cx));
        }

        rail.into_any_element()
    }

    fn planning_rail_slot(
        &self,
        room: &Path,
        tab: &PlanningTab,
        index: usize,
        slot: &Slot,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let is_current = matches!(tab.selection(), Selection::Slot(name) if name == &slot.name);
        let live = slot.active.as_ref();
        let subtitle: SharedString = match live {
            Some(meeting) => words::round_topic(meeting.round(), meeting_headline(meeting)).into(),
            None => words::empty().into(),
        };
        let indicator = match live {
            Some(_) => status_dot(theme, live_dot_color(theme)).into_any_element(),
            None => icon(Icon::Plus, s.icon_small, c.faint).into_any_element(),
        };
        let room_path = room.to_owned();
        let slot_name = slot.name.clone();

        rail_button_shell(
            theme,
            SharedString::from(format!("planning-slot-{index}-{}", room.display())),
            is_current,
        )
        .py(px(s.pad_small))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(s.icon_gap))
                .min_w_0()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(px(s.text_label))
                        .text_color(hsla(if is_current { c.text } else { c.muted }))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(slot.name.clone()),
                )
                .child(indicator),
        )
        .child(
            div()
                .text_size(px(s.text_small))
                .text_color(hsla(c.faint))
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .child(subtitle),
        )
        .on_click(cx.listener(move |this, _, _, cx| {
            if let Some(tab) = this.meetings.tab_mut(&room_path)
                && tab.select_slot(&slot_name)
            {
                this.meetings.ensure_setup_ui(&room_path, cx);
                this.sync_planning_leader(&room_path);
                if let Some(ui) = this.meetings.setup_ui_mut(&room_path) {
                    ui.clear_transient();
                }
                cx.notify();
            }
        }))
        .into_any_element()
    }

    fn planning_right_pane(
        &self,
        room: &Path,
        tab: &PlanningTab,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match tab.active_view() {
            ActiveView::Overview => self.planning_overview(room, tab, cx),
            ActiveView::Setup { slot, draft, .. } => {
                self.planning_setup_view(room, slot, draft, cx)
            }
            ActiveView::Live { slot, meeting } => {
                let heading = slot.unwrap_or_else(|| meeting_headline(meeting)).to_owned();
                let body = words::live_placeholder().to_owned();
                self.planning_detail_placeholder(room, heading, body)
            }
            ActiveView::Archive { meeting, .. } => {
                let heading = meeting_headline(meeting).to_owned();
                let body = words::archive_placeholder().to_owned();
                self.planning_detail_placeholder(room, heading, body)
            }
        }
    }

    fn planning_detail_placeholder(
        &self,
        room: &Path,
        heading: String,
        body: String,
    ) -> AnyElement {
        let c = &self.theme.colors;
        let s = &self.theme.sizes;
        div()
            .id(SharedString::from(format!(
                "planning-detail-placeholder-{}",
                room.display()
            )))
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(s.icon_gap))
            .p(px(s.pad))
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(s.text))
                    .text_color(hsla(c.text))
                    .child(heading),
            )
            .child(note(&self.theme, body))
            .into_any_element()
    }

    fn planning_overview(
        &self,
        room: &Path,
        tab: &PlanningTab,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let available = tab.available_slot_count();
        let total = tab.slots().len();

        let mut header = div()
            .flex()
            .items_center()
            .gap(px(s.pad_small))
            .min_w_0()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(s.text_title))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(c.text))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(words::rooms_title()),
            )
            .child(
                div()
                    .flex_none()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(words::slots_available(available, total)),
            );

        if available > 0 {
            let room_path = room.to_owned();
            header = header.child(
                button(
                    theme,
                    SharedString::from(format!("planning-new-meeting-{}", room.display())),
                    words::new_meeting(),
                    true,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(tab) = this.meetings.tab_mut(&room_path)
                        && tab.select_first_empty_slot().is_some()
                    {
                        this.meetings.ensure_setup_ui(&room_path, cx);
                        this.sync_planning_leader(&room_path);
                        if let Some(ui) = this.meetings.setup_ui_mut(&room_path) {
                            ui.clear_transient();
                        }
                        cx.notify();
                    }
                })),
            );
        }

        let live_slots: Vec<(&str, &Meeting)> = tab
            .slots()
            .iter()
            .filter_map(|slot| slot.active.as_ref().map(|m| (slot.name.as_str(), m)))
            .collect();
        let overflow = tab.overflow();
        let live_count = live_slots.len() + overflow.len();

        let mut in_progress = div().flex().flex_col().gap(px(s.small)).child(
            div()
                .flex()
                .items_center()
                .gap(px(s.icon_gap))
                .pt(px(s.pad))
                .pb(px(s.tiny))
                .child(status_dot(theme, live_dot_color(theme)))
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(px(s.text))
                        .text_color(hsla(c.text))
                        .child(words::in_progress(live_count)),
                ),
        );

        if live_count == 0 {
            in_progress = in_progress.child(note(theme, words::none_in_progress()));
        } else {
            for (index, (slot_name, meeting)) in live_slots.into_iter().enumerate() {
                let meta = words::slot_round(slot_name, meeting.round());
                let room_path = room.to_owned();
                let target_slot = slot_name.to_owned();
                in_progress = in_progress.child(
                    meeting_row(
                        theme,
                        SharedString::from(format!("planning-live-{index}-{}", room.display())),
                        meta,
                        meeting,
                        words::open(),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(tab) = this.meetings.tab_mut(&room_path)
                            && tab.select_slot(&target_slot)
                        {
                            cx.notify();
                        }
                    })),
                );
            }
            for (index, meeting) in overflow.iter().enumerate() {
                let meta = match meeting.slot() {
                    Some(slot_name) => words::slot_round(slot_name, meeting.round()),
                    None => words::round(meeting.round()),
                };
                let room_path = room.to_owned();
                let meeting_id = meeting.id().to_owned();
                in_progress = in_progress.child(
                    meeting_row(
                        theme,
                        SharedString::from(format!("planning-overflow-{index}-{}", room.display())),
                        meta,
                        meeting,
                        words::open(),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(tab) = this.meetings.tab_mut(&room_path)
                            && tab.select_overflow(&meeting_id)
                        {
                            cx.notify();
                        }
                    })),
                );
            }
        }

        let recent = tab.filtered_recent();
        let mut recent_section = div().flex().flex_col().gap(px(s.small)).child(
            div()
                .flex()
                .items_center()
                .gap(px(s.icon_gap))
                .pt(px(s.pad))
                .pb(px(s.tiny))
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(px(s.text))
                        .text_color(hsla(c.text))
                        .child(words::recent_minutes()),
                ),
        );

        if recent.is_empty() {
            recent_section = recent_section.child(note(theme, words::no_recent_minutes()));
        } else {
            for (index, meeting) in recent.into_iter().enumerate() {
                let meta = match meeting.slot() {
                    Some(slot_name) => words::slot_ended(slot_name),
                    None => words::ended().to_owned(),
                };
                let room_path = room.to_owned();
                let meeting_id = meeting.id().to_owned();
                recent_section = recent_section.child(
                    meeting_row(
                        theme,
                        SharedString::from(format!("planning-recent-{index}-{}", room.display())),
                        meta,
                        meeting,
                        words::minutes(),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(tab) = this.meetings.tab_mut(&room_path)
                            && tab.select_archive(&meeting_id)
                        {
                            cx.notify();
                        }
                    })),
                );
            }
        }

        let mut content = div()
            .w_full()
            .max_w(px(OVERVIEW_MAX_WIDTH))
            .mx_auto()
            .flex()
            .flex_col()
            .child(header);

        if let Some(error) = tab.load_error() {
            content = content.child(
                div()
                    .pt(px(s.pad_small))
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.bad))
                    .child(error.to_owned()),
            );
        }

        content = content.child(in_progress).child(recent_section);

        div()
            .id(SharedString::from(format!(
                "planning-overview-{}",
                room.display()
            )))
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_y_scroll()
            .px(px(s.pad))
            .py(px(s.pad))
            .child(content)
            .into_any_element()
    }
}

fn rail_button_shell(
    theme: &Theme,
    id: impl Into<gpui::ElementId>,
    current: bool,
) -> gpui::Stateful<Div> {
    let c = &theme.colors;
    let s = &theme.sizes;
    div()
        .id(id)
        .w_full()
        .flex()
        .flex_col()
        .gap(px(s.tiny))
        .px(px(s.pad_small))
        .rounded(px(theme.radii.button))
        .border_1()
        .cursor_pointer()
        .when(current, |el| {
            el.border_color(hsla(c.accent_2))
                .bg(hsla(c.accent_2.alpha(WASH_ALPHA)))
        })
        .when(!current, |el| {
            el.border_color(hsla(c.accent_2.alpha(0.0)))
                .bg(hsla(c.text.alpha(QUIET_ALPHA)))
                .hover(|style| style.bg(hsla(c.hover)))
        })
}

fn meeting_row(
    theme: &Theme,
    id: impl Into<gpui::ElementId>,
    meta: String,
    meeting: &Meeting,
    action_label: &'static str,
) -> gpui::Stateful<Div> {
    let c = &theme.colors;
    let s = &theme.sizes;
    let headline = meeting_headline(meeting).to_owned();
    let preview = meeting_preview(meeting);

    let mut body = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(s.tiny))
        .child(
            div()
                .text_size(px(s.text_small))
                .text_color(hsla(c.faint))
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .child(meta),
        )
        .child(
            div()
                .text_size(px(s.text))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(hsla(c.text))
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .child(headline),
        );

    if let Some(preview) = preview {
        body = body.child(
            div()
                .text_size(px(s.text_label))
                .text_color(hsla(c.muted))
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .child(preview),
        );
    }

    div()
        .id(id)
        .w_full()
        .flex()
        .items_center()
        .gap(px(s.pad))
        .p(px(s.pad))
        .rounded(px(theme.radii.row))
        .bg(hsla(c.text.alpha(QUIET_ALPHA)))
        .cursor_pointer()
        .hover(|style| style.bg(hsla(c.hover)))
        .child(body)
        .child(
            div()
                .flex_none()
                .text_size(px(s.text_label))
                .font_weight(FontWeight::MEDIUM)
                .text_color(hsla(c.accent_2))
                .child(action_label),
        )
}

fn live_dot_color(theme: &Theme) -> Color {
    theme.colors.folder_color("commands")
}

fn status_dot(theme: &Theme, color: Color) -> Div {
    let d = theme.sizes.status_dot;
    div()
        .size(px(d))
        .rounded_full()
        .flex_none()
        .bg(hsla(color))
        .shadow(vec![
            BoxShadow::new(px(0.), px(0.), hsla(color.alpha(theme.opacity.dot_glow)))
                .blur_radius(px(d)),
        ])
}

fn meeting_headline(meeting: &Meeting) -> &str {
    let topic = meeting.topic().trim();
    if !topic.is_empty() {
        return topic;
    }
    let title = meeting.title().trim();
    if !title.is_empty() {
        return title;
    }
    meeting.id()
}

fn meeting_preview(meeting: &Meeting) -> Option<String> {
    if let Some(decision) = meeting
        .plan()
        .map(|plan| plan.decision.trim())
        .filter(|text| !text.is_empty())
    {
        return Some(single_line(decision));
    }
    if let Some(turn) = meeting
        .turns()
        .iter()
        .rev()
        .find(|turn| !turn.text.trim().is_empty())
    {
        return Some(single_line(&turn.text));
    }
    meeting
        .minutes()
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(single_line)
}

fn single_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

mod words {
    use roomia_i18n::t;

    pub fn all_rooms() -> &'static str {
        t("meeting.all_rooms", "All rooms")
    }
    pub fn empty() -> &'static str {
        t("meeting.empty", "Empty")
    }
    pub fn round_topic(n: u32, topic: &str) -> String {
        t("meeting.round_topic", "Round {n} · {topic}")
            .replace("{n}", &n.to_string())
            .replace("{topic}", topic)
    }
    pub fn rooms_title() -> &'static str {
        t("meeting.rooms_title", "Meeting rooms")
    }
    pub fn slots_available(available: usize, total: usize) -> String {
        t(
            "meeting.slots_available",
            "{available} of {total} available",
        )
        .replace("{available}", &available.to_string())
        .replace("{total}", &total.to_string())
    }
    pub fn new_meeting() -> &'static str {
        t("meeting.new_meeting", "New meeting")
    }
    pub fn in_progress(count: usize) -> String {
        t("meeting.in_progress", "In progress ({count})").replace("{count}", &count.to_string())
    }
    pub fn none_in_progress() -> &'static str {
        t("meeting.none_in_progress", "No meetings in progress.")
    }
    pub fn recent_minutes() -> &'static str {
        t("meeting.recent_minutes", "Recent minutes")
    }
    pub fn no_recent_minutes() -> &'static str {
        t("meeting.no_recent_minutes", "No recent minutes.")
    }
    pub fn slot_round(slot: &str, n: u32) -> String {
        t("meeting.slot_round", "{slot} · Round {n}")
            .replace("{slot}", slot)
            .replace("{n}", &n.to_string())
    }
    pub fn round(n: u32) -> String {
        t("meeting.round", "Round {n}").replace("{n}", &n.to_string())
    }
    pub fn slot_ended(slot: &str) -> String {
        t("meeting.slot_ended", "{slot} · Ended").replace("{slot}", slot)
    }
    pub fn ended() -> &'static str {
        t("meeting.ended", "Ended")
    }
    pub fn open() -> &'static str {
        t("meeting.open", "Open")
    }
    pub fn minutes() -> &'static str {
        t("meeting.minutes", "Minutes")
    }
    pub fn live_placeholder() -> &'static str {
        t(
            "meeting.live_placeholder",
            "Live meeting view will appear here.",
        )
    }
    pub fn archive_placeholder() -> &'static str {
        t(
            "meeting.archive_placeholder",
            "Meeting minutes will appear here.",
        )
    }
}
