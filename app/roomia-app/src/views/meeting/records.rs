//! Meeting records (plan row M32): a concluded or archived meeting's minutes, rendered from
//! [`Meeting::generate_minutes`], and its plan, on separate pages. The plan page approves or
//! rejects a pending plan; resume is offered where [`Meeting::resume`] still allows it.

use std::path::Path;

use chrono::Utc;
use gpui::{
    AnyElement, Context, Div, Font, FontWeight, Global, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, div, prelude::FluentBuilder,
    px, relative,
};
use roomia_core::meeting::{
    Actor, Approval, Meeting, Speaker, Status, events::EventKind, plan, slots::Rooms,
};

use super::{
    super::{
        RoomiaApp, hsla,
        widgets::{button, disabled},
    },
    rooms::{PlanningIcon, planning_icon},
    spending,
};
use crate::{
    state::meeting::{ArchiveSection, Operation, PlanAnswer, PlanAnswers, PlanningTab},
    theme::Theme,
};

impl Global for PlanAnswers {}

impl RoomiaApp {
    /// The records page of a concluded or archived meeting: its minutes and spending, or its plan.
    pub(super) fn planning_records_view(
        &self,
        room: &Path,
        meeting: &Meeting,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let operation = Operation::Resume(room.to_owned(), meeting.id().to_owned());
        let resuming = self.meetings.operations.is_pending(&operation);

        let status = match meeting.status() {
            Status::Archived => words::archived(),
            _ => words::ended(),
        };
        let mut header = div()
            .flex_none()
            .flex()
            .items_center()
            .min_h(px(36.))
            .py(px(4.))
            .gap(px(s.pad_small))
            .border_b_1()
            .border_color(hsla(c.line))
            .child(
                div()
                    .min_w_0()
                    .text_size(px(13.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(hsla(c.text))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(headline(meeting).to_owned()),
            )
            .child(
                div()
                    .flex_none()
                    .text_size(px(12.))
                    .text_color(hsla(c.faint))
                    .child(words::status(status, meeting.round())),
            )
            .child(div().flex_1());
        let proposal = meeting.plan();
        let on_plan = proposal.is_some()
            && self
                .meetings
                .tab(room)
                .is_some_and(|tab| tab.archive_section() == ArchiveSection::Plan);
        if proposal.is_some() {
            let (label, target) = if on_plan {
                (words::minutes(), ArchiveSection::Minutes)
            } else {
                (words::review_plan(), ArchiveSection::Plan)
            };
            let room_section = room.to_owned();
            header = header.child(
                button(
                    theme,
                    SharedString::from(format!("planning-records-section-{}", room.display())),
                    label,
                    !on_plan,
                )
                .px(px(7.))
                .py(px(5.))
                .gap(px(5.))
                .text_size(px(12.))
                .when(!on_plan, |el| {
                    el.child(planning_icon(PlanningIcon::Right, 14., c.button_text))
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(tab) = this.meetings.tab_mut(&room_section) {
                        tab.set_archive_section(target);
                        cx.notify();
                    }
                })),
            );
        }

        let mut column = div()
            .w(relative(0.96))
            .max_w(px(800.))
            .mx_auto()
            .px(px(6.))
            .py(px(20.))
            .flex()
            .flex_col()
            .gap(px(12.));
        let title = match proposal.filter(|_| on_plan).map(|plan| plan.approval) {
            None => words::meeting_minutes(),
            Some(Approval::Pending) => words::draft_plan(),
            Some(Approval::Approved) => words::approved_plan(),
            Some(Approval::Rejected) => words::rejected_plan(),
        };
        column = column.child(
            div()
                .text_size(px(s.h2))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(hsla(c.text))
                .child(title),
        );
        if on_plan && let Some(proposal) = proposal {
            column = column.child(
                div()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(words::version(proposal.version)),
            );
        }
        column = column.child(decision_block(theme, meeting));

        let inputs = meeting.priority_inputs();
        if !inputs.is_empty() {
            column = column.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(5.))
                    .child(section_title(theme, words::your_priority()))
                    .children(inputs.into_iter().map(|input| {
                        div()
                            .w_full()
                            .min_w_0()
                            .px(px(10.))
                            .py(px(5.))
                            .border_l_2()
                            .border_color(hsla(c.accent_2))
                            .text_color(hsla(c.text))
                            .child(input.text)
                    })),
            );
        }

        if on_plan && let Some(proposal) = proposal {
            for (index, step) in proposal.steps.iter().enumerate() {
                let number = format!("{:02}", index + 1);
                let label = match step.owner {
                    Some(owner) => format!("{number} · {}", owner_name(meeting, owner)),
                    None => number,
                };
                column = column.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .pt(px(9.))
                        .border_t_1()
                        .border_color(hsla(c.line))
                        .child(
                            div()
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.teal))
                                .child(label),
                        )
                        .child(div().text_color(hsla(c.text)).child(step.text.clone())),
                );
            }
        } else {
            let checked = meeting
                .events()
                .iter()
                .any(|event| matches!(event.kind, EventKind::CheckResult { .. }));
            column = column
                .child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.faint))
                        .child(if checked {
                            words::check_recorded()
                        } else {
                            words::no_check()
                        }),
                )
                .child(spending::block(theme, meeting))
                .child(minutes_body(
                    theme,
                    &self.fonts.mono,
                    without_title(&meeting.generate_minutes()),
                ));
        }

        // The actions stay under the scrolled document, so a long plan does not hide them.
        let mut actions: Option<Div> = None;
        let bar = || {
            div()
                .flex_none()
                .w(relative(0.96))
                .max_w(px(800.))
                .mx_auto()
                .py(px(7.))
                .flex()
                .flex_col()
                .gap(px(5.))
                .border_t_1()
                .border_color(hsla(c.line))
        };
        if on_plan && let Some(proposal) = proposal {
            match proposal.approval {
                Approval::Approved => {
                    actions = Some(
                        bar().child(
                            div()
                                .flex()
                                .justify_end()
                                .text_size(px(13.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(hsla(c.good))
                                .child(words::approved_no_jobs()),
                        ),
                    );
                }
                Approval::Pending
                    if meeting.status() == Status::Concluded && !meeting.incomplete() =>
                {
                    actions = Some(self.answer_control(bar(), room, meeting, proposal.version, cx));
                }
                Approval::Pending | Approval::Rejected => {}
            }
        }

        // With a plan, resuming belongs to its page, as the approval does.
        if (on_plan || proposal.is_none()) && PlanningTab::is_resumable(meeting) {
            let room_resume = room.to_owned();
            let meeting_resume = meeting.clone();
            let button = button(
                theme,
                SharedString::from(format!("planning-resume-{}", room.display())),
                if resuming {
                    words::resuming()
                } else {
                    words::resume()
                },
                true,
            );
            let resume = if resuming {
                disabled(button, theme, true)
            } else {
                button.on_click(cx.listener(move |this, _, _, cx| {
                    this.resume_meeting(&room_resume, &meeting_resume, cx);
                }))
            };
            let mut resume_bar = bar().child(div().flex().justify_end().child(resume));
            if let Some(error) = self.meetings.operations.error(&operation) {
                resume_bar = resume_bar.child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.bad))
                        .child(error.to_owned()),
                );
            }
            actions = Some(resume_bar);
        }

        div()
            .id(SharedString::from(format!(
                "planning-records-{}-{}",
                room.display(),
                meeting.id()
            )))
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .child(header)
            .child(
                div()
                    .id(SharedString::from(format!(
                        "planning-records-scroll-{}-{}-{on_plan}",
                        room.display(),
                        meeting.id()
                    )))
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(column),
            )
            .children(actions)
            .into_any_element()
    }

    /// The "Reject plan" and "Approve plan" buttons and the failure of the last try, added to
    /// `column`.
    fn answer_control(
        &self,
        column: Div,
        room: &Path,
        meeting: &Meeting,
        version: u32,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = &self.theme;
        let state = cx
            .try_global::<PlanAnswers>()
            .and_then(|answers| answers.get(room, meeting.id()))
            .cloned();
        let saving = match state {
            Some(PlanAnswer::Saving { approve }) => Some(approve),
            _ => None,
        };
        let buttons = [false, true].map(|approve| {
            let (name, label) = match (approve, saving == Some(approve)) {
                (true, true) => ("approve", words::approving()),
                (true, false) => ("approve", words::approve()),
                (false, true) => ("reject", words::rejecting()),
                (false, false) => ("reject", words::reject()),
            };
            let button = button(
                theme,
                SharedString::from(format!("planning-{name}-{}", room.display())),
                label,
                approve,
            );
            if saving.is_some() {
                disabled(button, theme, approve)
            } else {
                let room = room.to_owned();
                let id = meeting.id().to_owned();
                button.on_click(cx.listener(move |this, _, _, cx| {
                    this.answer_meeting_plan(&room, &id, version, approve, cx);
                }))
            }
        });
        let mut column = column.child(
            div()
                .flex()
                .justify_end()
                .gap(px(theme.sizes.pad_small))
                .children(buttons),
        );
        if let Some(PlanAnswer::Failed(error)) = state {
            column = column.child(
                div()
                    .text_size(px(theme.sizes.text_small))
                    .text_color(hsla(theme.colors.bad))
                    .child(error),
            );
        }
        column
    }

    /// Records the person's answer to plan `version` and reloads the room's meetings, also after
    /// a refusal, so that a plan that changed is shown anew. It dispatches no job.
    fn answer_meeting_plan(
        &mut self,
        room: &Path,
        id: &str,
        version: u32,
        approve: bool,
        cx: &mut Context<Self>,
    ) {
        if !cx.default_global::<PlanAnswers>().begin(room, id, approve) {
            return;
        }
        if let Some(tab) = self.meetings.tab_mut(room) {
            tab.invalidate_refresh();
        }

        let room = room.to_owned();
        let id = id.to_owned();
        cx.spawn(async move |this, cx| {
            let (result, rooms) = cx
                .background_executor()
                .spawn({
                    let room = room.clone();
                    let id = id.clone();
                    async move {
                        let result =
                            plan::answer(&room, &id, Actor::Person, version, approve, Utc::now())
                                .map(|_| ())
                                .map_err(|error| format!("{error:#}"));
                        let rooms = Rooms::load(&room).map_err(|error| format!("{error:#}"));
                        (result, rooms)
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                cx.default_global::<PlanAnswers>()
                    .finish(&room, &id, result);
                if let Some(tab) = this.meetings.tab_mut(&room)
                    && let Some(token) = tab.begin_refresh()
                {
                    tab.apply_refresh(token, rooms);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Reopens an incomplete concluded meeting through [`Meeting::resume`], reloads the room's
    /// meetings so the record moves back to its slot or overflow, and conducts it.
    fn resume_meeting(&mut self, room: &Path, meeting: &Meeting, cx: &mut Context<Self>) {
        if !PlanningTab::is_resumable(meeting) {
            return;
        }
        let operation = Operation::Resume(room.to_owned(), meeting.id().to_owned());
        if !self.meetings.operations.begin(&operation) {
            return;
        }
        let limits = meeting.setup().limits;
        if let Some(tab) = self.meetings.tab_mut(room) {
            tab.invalidate_refresh();
        }

        let room_path = room.to_owned();
        let meeting_id = meeting.id().to_owned();
        let task_operation = operation.clone();
        let task = cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn({
                    let room = room_path.clone();
                    let id = meeting_id.clone();
                    async move {
                        let now = Utc::now();
                        Meeting::update_running(&room, &id, now, |meeting| {
                            meeting.resume(Actor::Person, limits, now)
                        })
                        .map_err(|error| format!("{error:#}"))
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(update) => {
                        this.meetings.finish(&task_operation, Ok(()));
                        if let Some(tab) = this.meetings.tab_mut(&room_path)
                            && let Some(token) = tab.begin_refresh()
                        {
                            let rooms = update.into_rooms(tab.rooms());
                            tab.apply_refresh(token, Ok(rooms));
                        }
                        this.launch_conductor(&room_path, &meeting_id, cx);
                    }
                    Err(error) => {
                        this.meetings.finish(&task_operation, Err(error));
                    }
                }
                cx.notify();
            });
        });
        self.meetings.operation_tasks.insert(operation, task);
        cx.notify();
    }
}

pub(super) fn headline(meeting: &Meeting) -> &str {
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

fn section_title(theme: &Theme, title: &'static str) -> Div {
    div()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(hsla(theme.colors.text))
        .child(title)
}

/// The decision of the plan, or that there is none, and whether the last round was cut short.
fn decision_block(theme: &Theme, meeting: &Meeting) -> Div {
    let c = &theme.colors;
    let decision = meeting
        .plan()
        .map(|plan| plan.decision.trim())
        .filter(|text| !text.is_empty());
    let (title, text) = match decision {
        Some(decision) => (words::decision(), decision.to_owned()),
        None => (words::open_question(), words::no_decision().to_owned()),
    };
    let mut block = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(5.))
        .child(section_title(theme, title))
        .child(div().text_color(hsla(c.text)).child(text));
    if meeting.incomplete() {
        block = block.child(
            div()
                .text_size(px(theme.sizes.text_small))
                .text_color(hsla(c.warn))
                .child(words::incomplete()),
        );
    }
    block
}

/// Who a plan step is for, by guest role where there is one.
fn owner_name(meeting: &Meeting, owner: Speaker) -> String {
    match owner {
        Speaker::Person => words::you().to_owned(),
        Speaker::Leader => words::leader().to_owned(),
        Speaker::Roomia => "Roomia".to_owned(),
        Speaker::Guest(seat) => meeting
            .setup()
            .guests
            .iter()
            .find(|guest| guest.seat == seat)
            .map_or_else(|| words::guest(seat), |guest| guest.role.clone()),
    }
}

/// The generated minutes without their first heading: the page has its own title.
fn without_title(minutes: &str) -> &str {
    match minutes.split_once('\n') {
        Some((title, rest)) if title.starts_with("# ") => rest,
        _ => minutes,
    }
}

/// One rendered piece of the minutes document.
enum Block {
    Heading(u8, String),
    Paragraph(String),
    Bullet(String),
    Code(Vec<String>),
}

/// Splits the generated minutes into blocks: headings, paragraphs, bullets and fenced code.
/// `**bold**` markers and a wrapping `_..._` are presentation the record does not need.
fn parse_minutes(minutes: &str) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut paragraph = String::new();
    let mut code: Vec<String> = Vec::new();
    let mut in_code = false;

    fn flush(blocks: &mut Vec<Block>, paragraph: &mut String) {
        if !paragraph.is_empty() {
            blocks.push(Block::Paragraph(clean(paragraph)));
            paragraph.clear();
        }
    }

    for raw in minutes.lines() {
        let line = raw.trim_end();
        let trimmed = line.trim();
        if in_code {
            if is_fence(trimmed) {
                in_code = false;
                blocks.push(Block::Code(std::mem::take(&mut code)));
            } else {
                code.push(line.to_owned());
            }
            continue;
        }
        if is_fence(trimmed) {
            flush(&mut blocks, &mut paragraph);
            in_code = true;
            continue;
        }
        if trimmed.is_empty() {
            flush(&mut blocks, &mut paragraph);
            continue;
        }
        if let Some(level) = heading_level(trimmed) {
            flush(&mut blocks, &mut paragraph);
            blocks.push(Block::Heading(
                level,
                clean(trimmed[level as usize..].trim()),
            ));
            continue;
        }
        if let Some(item) = trimmed.strip_prefix("- ") {
            flush(&mut blocks, &mut paragraph);
            blocks.push(Block::Bullet(clean(item)));
            continue;
        }
        // An indented line continues the bullet or paragraph before it.
        if line.starts_with(' ') {
            match blocks.last_mut() {
                Some(Block::Bullet(text)) => {
                    text.push(' ');
                    text.push_str(&clean(trimmed));
                    continue;
                }
                Some(Block::Paragraph(text)) => {
                    text.push(' ');
                    text.push_str(&clean(trimmed));
                    continue;
                }
                _ => {}
            }
        }
        if !paragraph.is_empty() {
            paragraph.push(' ');
        }
        paragraph.push_str(trimmed);
    }
    flush(&mut blocks, &mut paragraph);
    if in_code {
        blocks.push(Block::Code(code));
    }
    blocks
}

fn clean(text: &str) -> String {
    let text = text.replace("**", "");
    let trimmed = text.trim();
    trimmed
        .strip_prefix('_')
        .and_then(|rest| rest.strip_suffix('_'))
        .filter(|_| trimmed.len() > 2)
        .unwrap_or(trimmed)
        .to_owned()
}

fn is_fence(text: &str) -> bool {
    text.starts_with("```") || text.starts_with("~~~")
}

fn heading_level(text: &str) -> Option<u8> {
    let level = text.bytes().take_while(|&byte| byte == b'#').count();
    if (1..=3).contains(&level) && text[level..].starts_with(char::is_whitespace) {
        Some(level as u8)
    } else {
        None
    }
}

/// The minutes as a document column: headings, paragraphs, bullets and code blocks.
fn minutes_body(theme: &crate::theme::Theme, mono: &Font, minutes: &str) -> Div {
    let c = &theme.colors;
    let s = &theme.sizes;
    let body = s.text;
    let heading = |level: u8| {
        let size = match level {
            1 => s.h1,
            2 => s.h2,
            _ => s.h3,
        };
        div()
            .text_size(px(size))
            .line_height(px(size * 1.35))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(hsla(c.accent_3))
    };

    let mut column = div()
        .w_full()
        .min_w_0()
        .max_w(px(body * 64.0))
        .flex()
        .flex_col()
        .text_size(px(body))
        .line_height(px(body * 1.5))
        .text_color(hsla(c.text));

    let blocks = parse_minutes(minutes);
    for (index, block) in blocks.iter().enumerate() {
        let space = if index == 0 {
            0.0
        } else if matches!(block, Block::Heading(..)) {
            body * 0.9
        } else if matches!(blocks[index - 1], Block::Heading(..)) {
            s.tiny
        } else {
            body * 0.7
        };
        let element: Div = match block {
            Block::Heading(level, text) => heading(*level).child(text.clone()),
            Block::Paragraph(text) => div().child(text.clone()),
            Block::Bullet(text) => div()
                .flex()
                .gap(px(s.small))
                .child(
                    div()
                        .flex_none()
                        .w(px(body * 0.75))
                        .text_color(hsla(c.muted))
                        .child("•"),
                )
                .child(div().flex_1().min_w_0().child(text.clone())),
            Block::Code(lines) => div()
                .flex()
                .flex_col()
                .p(px(s.pad_small))
                .rounded(px(theme.radii.row))
                .bg(hsla(c.raised))
                .font(mono.clone())
                .text_size(px(body - 1.0))
                .children(lines.iter().cloned()),
        };
        column = column.child(div().w_full().min_w_0().pt(px(space)).child(element));
    }
    column
}

mod words {
    use roomia_i18n::t;

    pub fn ended() -> &'static str {
        t("meeting.ended", "Ended")
    }
    pub fn archived() -> &'static str {
        t("meeting.archived", "Archived")
    }
    pub fn status(status: &str, round: u32) -> String {
        t("meeting.records_status", "{status} · Round {round}")
            .replace("{status}", status)
            .replace("{round}", &round.to_string())
    }
    pub fn incomplete() -> &'static str {
        t("meeting.records_incomplete", "The last round ended early.")
    }
    pub fn resume() -> &'static str {
        t("meeting.records_resume", "Resume discussion")
    }
    pub fn resuming() -> &'static str {
        t("meeting.records_resuming", "Resuming…")
    }
    pub fn minutes() -> &'static str {
        t("meeting.minutes", "Minutes")
    }
    pub fn meeting_minutes() -> &'static str {
        t("meeting.records_title", "Meeting minutes")
    }
    pub fn review_plan() -> &'static str {
        t("meeting.records_review_plan", "Review plan")
    }
    pub fn draft_plan() -> &'static str {
        t("meeting.records_draft_plan", "Draft plan")
    }
    pub fn approved_plan() -> &'static str {
        t("meeting.records_approved_plan", "Approved plan")
    }
    pub fn rejected_plan() -> &'static str {
        t("meeting.records_rejected_plan", "Rejected plan")
    }
    pub fn decision() -> &'static str {
        t("meeting.records_decision", "Decision")
    }
    pub fn open_question() -> &'static str {
        t("meeting.records_open_question", "Open question")
    }
    pub fn no_decision() -> &'static str {
        t("meeting.records_no_decision", "No decision yet.")
    }
    pub fn your_priority() -> &'static str {
        t("meeting.records_your_priority", "You · Priority")
    }
    pub fn check_recorded() -> &'static str {
        t("meeting.records_check_recorded", "Leader’s check recorded")
    }
    pub fn no_check() -> &'static str {
        t("meeting.records_no_check", "No command result yet")
    }
    pub fn approve() -> &'static str {
        t("meeting.records_approve", "Approve plan")
    }
    pub fn approving() -> &'static str {
        t("meeting.records_approving", "Approving…")
    }
    pub fn reject() -> &'static str {
        t("meeting.records_reject", "Reject plan")
    }
    pub fn rejecting() -> &'static str {
        t("meeting.records_rejecting", "Rejecting…")
    }
    pub fn version(n: u32) -> String {
        t("meeting.records_version", "Version {version}").replace("{version}", &n.to_string())
    }
    pub fn approved_no_jobs() -> &'static str {
        t(
            "meeting.records_approved_no_jobs",
            "Approved · No jobs started",
        )
    }
    pub fn you() -> &'static str {
        t("meeting.records_you", "You")
    }
    pub fn leader() -> &'static str {
        t("meeting.records_leader", "Leader")
    }
    pub fn guest(n: u8) -> String {
        t("meeting.records_guest", "Guest {n}").replace("{n}", &n.to_string())
    }
}
