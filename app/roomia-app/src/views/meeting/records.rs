//! Meeting records (plan row M32): a concluded or archived meeting's minutes, rendered from
//! [`Meeting::generate_minutes`], its spending, and resume where [`Meeting::resume`] still
//! allows it. Plan approval has no flow in the core yet, so the view offers no approval control.

use std::path::Path;

use chrono::Utc;
use gpui::{
    AnyElement, Context, Div, Font, FontWeight, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, div, px, relative,
};
use roomia_core::meeting::{Actor, Meeting, Status};

use super::{
    super::{
        RoomiaApp, hsla,
        widgets::{button, disabled},
    },
    spending,
};
use crate::state::meeting::{Operation, PlanningTab};

impl RoomiaApp {
    /// The records page of a concluded or archived meeting: its minutes, spending and resume.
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
                    .flex_1()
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
            );
        if meeting.incomplete() {
            header = header.child(
                div()
                    .flex_none()
                    .text_size(px(12.))
                    .text_color(hsla(c.warn))
                    .child(words::incomplete()),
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
            .gap(px(14.))
            .child(minutes_body(
                theme,
                &self.fonts.mono,
                &meeting.generate_minutes(),
            ));

        column = column.child(spending::block(theme, meeting));

        if PlanningTab::is_resumable(meeting) {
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
            column = column.child(
                div()
                    .flex()
                    .items_center()
                    .child(div().flex_1())
                    .child(resume),
            );
            if let Some(error) = self.meetings.operations.error(&operation) {
                column = column.child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.bad))
                        .child(error.to_owned()),
                );
            }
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
                        "planning-records-scroll-{}",
                        room.display()
                    )))
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(column),
            )
            .into_any_element()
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
}
