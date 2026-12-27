//! A room whose leader already runs outside this window: instead of Start, the pane says so and
//! offers "Resume here and end the other" and "Resume here as a branch", or why either is not
//! possible. Nothing ends or starts without a click; ending asks first and warns when the other
//! leader looks mid-reply. The work is in `state::existing`.

use std::path::{Path, PathBuf};

use gpui::{
    AnyElement, Context, FontWeight, IntoElement, ParentElement, SharedString, Styled, Window, div,
    prelude::*, px,
};
use roomia_core::leaders::{Activity, Grace, LeftoverReason, TakeOver};

use super::{
    RoomiaApp,
    widgets::{button, hsla, tint_dot},
};
use crate::state::{
    existing::{self, ExistingLeader, Leftovers, Resume},
    leader::Launch,
    room::RoomDetails,
};

/// User-facing strings for the existing leader / takeover dialog, routed through `roomia_i18n::t`.
mod text {
    use roomia_i18n::t;

    pub fn title_one() -> &'static str {
        t(
            "existing.title_one",
            "A leader is already running for this room",
        )
    }
    pub fn title_many(count: usize) -> String {
        t(
            "existing.title_many",
            "{count} leaders are already running for this room",
        )
        .replace("{count}", &count.to_string())
    }
    pub fn intro() -> &'static str {
        t(
            "existing.intro",
            "It was started outside this window (another terminal or session). Take it over \
             here, or leave it running.",
        )
    }
    pub fn session_unknown() -> &'static str {
        t("existing.session_unknown", "not known to roomia")
    }
    pub fn facts(
        pid: u32,
        started: &dyn std::fmt::Display,
        workspace: &str,
        session: &str,
    ) -> String {
        t(
            "existing.facts",
            "process {pid} · started {started} · in {workspace} · session {session}",
        )
        .replace("{pid}", &pid.to_string())
        .replace("{started}", &started.to_string())
        .replace("{workspace}", workspace)
        .replace("{session}", session)
    }
    pub fn picker_note(program: &str) -> String {
        t(
            "existing.picker_note",
            "{program} does not report its session id, so it will show its own list of this \
             folder's sessions to pick from.",
        )
        .replace("{program}", program)
    }
    pub fn resume_end() -> &'static str {
        t("existing.resume_end", "Resume here and end the other")
    }
    pub fn resume_end_blocked(why: &dyn std::fmt::Display) -> String {
        t(
            "existing.resume_end_blocked",
            "Resume here and end the other: not offered, {why}.",
        )
        .replace("{why}", &why.to_string())
    }
    pub fn resume_branch() -> &'static str {
        t("existing.resume_branch", "Resume here as a branch")
    }
    pub fn resume_branch_blocked(why: &dyn std::fmt::Display) -> String {
        t(
            "existing.resume_branch_blocked",
            "Resume here as a branch: not offered, {why}.",
        )
        .replace("{why}", &why.to_string())
    }
    pub fn takeover_who(account: &str, program: &str, pid: u32, workspace: &str) -> String {
        t(
            "existing.takeover_who",
            "{account} ({program}), process {pid}, in {workspace}",
        )
        .replace("{account}", account)
        .replace("{program}", program)
        .replace("{pid}", &pid.to_string())
        .replace("{workspace}", workspace)
    }
    pub fn checking_title() -> &'static str {
        t("existing.checking_title", "Checking the other leader...")
    }
    pub fn checking_text() -> &'static str {
        t(
            "existing.checking_text",
            "Looking at whether it is in the middle of a reply.",
        )
    }
    pub fn busy_title() -> &'static str {
        t("existing.busy_title", "The other leader looks mid-reply")
    }
    pub fn busy_text(evidence: &str) -> String {
        t(
            "existing.busy_text",
            "It looks busy: {evidence}. Ending it now stops that reply; what it \
             already wrote stays in the session. The session is resumed here once \
             the other process is confirmed gone.",
        )
        .replace("{evidence}", evidence)
    }
    pub fn busy_confirm() -> &'static str {
        t("existing.busy_confirm", "End it anyway and resume here")
    }
    pub fn confirm_title() -> &'static str {
        t(
            "existing.confirm_title",
            "End the other leader and resume here?",
        )
    }
    pub fn idle_text(evidence: &str) -> String {
        t(
            "existing.idle_text",
            "It looks idle ({evidence}). The session is resumed here once the other \
             process is confirmed gone; if it cannot be ended, nothing is resumed.",
        )
        .replace("{evidence}", evidence)
    }
    pub fn confirm_button() -> &'static str {
        t("existing.confirm_button", "End it and resume here")
    }
    pub fn unknown_text(why: &str) -> String {
        t(
            "existing.unknown_text",
            "The app could not tell whether it is replying ({why}). The session is \
             resumed here once the other process is confirmed gone.",
        )
        .replace("{why}", why)
    }
    pub fn ending_title() -> &'static str {
        t("existing.ending_title", "Ending the other leader...")
    }
    pub fn ending_text() -> &'static str {
        t(
            "existing.ending_text",
            "Hangup first, then terminate, then kill, each only after checking it is \
             still the recorded leader.",
        )
    }
    pub fn checking_leftovers_title() -> &'static str {
        t(
            "existing.checking_leftovers_title",
            "Checking remaining processes...",
        )
    }
    pub fn checking_leftovers_text() -> &'static str {
        t(
            "existing.checking_leftovers_text",
            "Giving the remaining processes time to exit.",
        )
    }
    pub fn leftover_title() -> &'static str {
        t("existing.leftover_title", "The other leader exited")
    }
    pub fn leftover_text() -> &'static str {
        t(
            "existing.leftover_text",
            "These processes are still running and will be left alone.",
        )
    }
    pub fn try_again() -> &'static str {
        t("existing.try_again", "Try again")
    }
    pub fn failed_title() -> &'static str {
        t("existing.failed_title", "Not resumed")
    }
    pub fn leftovers_old_leader() -> &'static str {
        t(
            "existing.leftovers_old_leader",
            "started by the old leader:",
        )
    }
    pub fn process_pid(name: &str, pid: u32) -> String {
        t("existing.process_pid", "{name} (PID {pid})")
            .replace("{name}", name)
            .replace("{pid}", &pid.to_string())
    }
    pub fn leftovers_other() -> &'static str {
        t(
            "existing.leftovers_other",
            "from the old leader's session, parent already exited:",
        )
    }
    pub fn leftovers_jobs() -> &'static str {
        t(
            "existing.leftovers_jobs",
            "jobs running in this room (left alone):",
        )
    }
    pub fn leftovers_replaced() -> &'static str {
        t(
            "existing.leftovers_replaced",
            "older roomia processes (replaced by an install)",
        )
    }
    pub fn cancel() -> &'static str {
        t("existing.cancel", "Cancel")
    }
    pub fn continue_anyway() -> &'static str {
        t("existing.continue_anyway", "Continue anyway")
    }
}

/// "Resume here and end the other", from the click to the resumed terminal.
pub struct Takeover {
    pub room: PathBuf,
    /// The room's project folder, used when the other leader's folder is gone.
    pub workspace: PathBuf,
    pub other: ExistingLeader,
    pub stage: Stage,
}

pub enum Stage {
    /// Watching the other leader for a moment before asking.
    Checking,
    /// Asking the user, with what the check saw.
    Confirm(Activity),
    /// Ending the other leader.
    Ending,
    CheckingLeftovers,
    /// The leader exited. Ask about the processes still running.
    LeftOver(Leftovers),
    /// It could not be ended or confirmed gone; nothing was resumed.
    Failed(String),
}

impl RoomiaApp {
    /// Where the terminal goes for a room whose leader runs elsewhere.
    pub(super) fn existing_control(
        &self,
        details: &RoomDetails,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        let c = &theme.colors;
        let s = &theme.sizes;
        let count = details.existing.len();
        let mut body = div()
            .flex_1()
            .min_w_0()
            .m(px(s.pad))
            .p(px(s.pad))
            .flex()
            .flex_col()
            .justify_center()
            .gap(px(s.pad_small))
            .rounded(px(theme.radii.card))
            .border_1()
            .border_color(hsla(c.line))
            .text_size(px(s.text_label))
            .text_color(hsla(c.muted))
            .child(
                div()
                    .text_size(px(s.text_title))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(c.text))
                    .child(if count == 1 {
                        text::title_one().to_owned()
                    } else {
                        text::title_many(count)
                    }),
            )
            .child(text::intro());
        for (ix, other) in details.existing.iter().enumerate() {
            body = body.child(self.existing_row(details, other, ix, cx));
        }
        let error = self
            .start_error
            .as_ref()
            .filter(|(room, _)| *room == details.room)
            .map(|(_, error)| error.clone())
            .or_else(|| self.roomia.as_ref().err().cloned());
        body.when_some(error, |el, error| {
            el.child(div().text_color(hsla(c.bad)).child(error))
        })
        .into_any_element()
    }

    fn existing_row(
        &self,
        details: &RoomDetails,
        other: &ExistingLeader,
        ix: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        let c = &theme.colors;
        let s = &theme.sizes;
        let record = &other.record;
        let started = record
            .started
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M");
        let session = record
            .session
            .as_deref()
            .unwrap_or_else(|| text::session_unknown());
        let facts = text::facts(
            record.pid,
            &started,
            &self.short(&record.workspace),
            session,
        );
        let picker = |take: &TakeOver| {
            matches!(take, TakeOver::Picker).then(|| text::picker_note(&record.program))
        };
        let mut buttons = div().flex().flex_wrap().gap(px(s.pad_small));
        let mut reasons: Vec<String> = Vec::new();
        match other.resume_blocked() {
            None => {
                let details = details.clone();
                let other = other.clone();
                buttons = buttons.child(
                    button(
                        &theme,
                        gpui::ElementId::NamedInteger("resume-end".into(), ix as u64),
                        text::resume_end(),
                        false,
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.ask_end_and_resume(&details, &other, window, cx)
                    })),
                );
            }
            Some(why) => reasons.push(text::resume_end_blocked(&why)),
        }
        match other.fork_blocked() {
            None => {
                let details = details.clone();
                let other = other.clone();
                buttons = buttons.child(
                    button(
                        &theme,
                        gpui::ElementId::NamedInteger("resume-branch".into(), ix as u64),
                        text::resume_branch(),
                        true,
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.resume_branch(&details, &other, window, cx)
                    })),
                );
            }
            Some(why) => reasons.push(text::resume_branch_blocked(&why)),
        }
        let notes: Vec<String> = [picker(&other.resume), picker(&other.fork)]
            .into_iter()
            .flatten()
            .take(1)
            .chain(reasons)
            .collect();
        div()
            .flex()
            .flex_col()
            .gap(px(s.small))
            .pt(px(s.small))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(s.icon_gap))
                    .text_color(hsla(c.text))
                    .font_weight(FontWeight::MEDIUM)
                    .child(tint_dot(&theme, theme.tint(&record.program), true))
                    .child(format!("{} ({})", record.account, record.program)),
            )
            .child(
                div()
                    .font(self.fonts.mono.clone())
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(facts),
            )
            .child(buttons)
            .children(notes.into_iter().map(|note| {
                div()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(note)
            }))
            .into_any_element()
    }

    /// "Resume here and end the other": look at the other leader first, then ask.
    fn ask_end_and_resume(
        &mut self,
        details: &RoomDetails,
        other: &ExistingLeader,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.takeover.is_some() {
            return;
        }
        self.takeover = Some(Takeover {
            room: details.room.clone(),
            workspace: details.workspace.clone(),
            other: other.clone(),
            stage: Stage::Checking,
        });
        cx.notify();
        let record = other.record.clone();
        let sample = crate::state::settings::ms(self.settings.poll.activity_ms);
        cx.spawn_in(window, async move |this, cx| {
            let activity = cx
                .background_executor()
                .spawn(async move { existing::activity(&record, sample) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(takeover) = &mut this.takeover
                    && matches!(takeover.stage, Stage::Checking)
                {
                    takeover.stage = Stage::Confirm(activity);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// The user confirmed: end the other leader off the UI thread, and resume here only once it
    /// is confirmed gone.
    fn confirm_end_and_resume(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(takeover) = &mut self.takeover else {
            return;
        };
        if !matches!(
            takeover.stage,
            Stage::Confirm(_) | Stage::Failed(_) | Stage::LeftOver(_)
        ) {
            return;
        }
        let retry_leftovers = matches!(takeover.stage, Stage::LeftOver(_));
        takeover.stage = if retry_leftovers {
            Stage::CheckingLeftovers
        } else {
            Stage::Ending
        };
        cx.notify();
        let record = takeover.other.record.clone();
        cx.spawn_in(window, async move |this, cx| {
            let ended = cx
                .background_executor()
                .spawn(async move {
                    let grace = Grace::default();
                    if retry_leftovers {
                        Ok(existing::check_leftovers(&record, grace.children))
                    } else {
                        existing::end_for_resume(&record, grace)
                    }
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                let Some(takeover) = this.takeover.take() else {
                    return;
                };
                let stage = match ended {
                    Ok(Resume::Ready) => return this.resume_ended(takeover, window, cx),
                    Ok(Resume::AskAbout(leftovers)) => Stage::LeftOver(leftovers),
                    Err(why) => Stage::Failed(why),
                };
                this.takeover = Some(Takeover { stage, ..takeover });
                cx.notify();
            });
        })
        .detach();
    }

    fn continue_anyway(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .takeover
            .as_ref()
            .is_some_and(|takeover| matches!(takeover.stage, Stage::LeftOver(_)))
            && let Some(takeover) = self.takeover.take()
        {
            self.resume_ended(takeover, window, cx);
        }
    }

    fn resume_ended(&mut self, takeover: Takeover, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(args) = existing::lead_args(&takeover.other.resume, false) {
            self.launch_takeover(
                &takeover.room,
                &takeover.workspace,
                &takeover.other,
                args,
                window,
                cx,
            );
        }
        cx.notify();
    }

    /// "Resume here as a branch": the other keeps running; nothing is signalled.
    fn resume_branch(
        &mut self,
        details: &RoomDetails,
        other: &ExistingLeader,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(args) = existing::lead_args(&other.fork, true) else {
            return;
        };
        self.launch_takeover(&details.room, &details.workspace, other, args, window, cx);
    }

    fn launch_takeover(
        &mut self,
        room: &Path,
        workspace: &Path,
        other: &ExistingLeader,
        args: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let roomia = match &self.roomia {
            Ok(path) => path.clone(),
            Err(error) => {
                self.start_error = Some((room.to_owned(), error.clone()));
                cx.notify();
                return;
            }
        };
        let launch = Launch {
            roomia,
            room: room.to_owned(),
            workspace: other.folder(workspace),
            account: other.record.account.clone(),
            args,
        };
        self.launch(launch, other.record.program.clone(), window, cx);
    }

    /// The take-over confirmation, drawn over the window.
    pub(super) fn takeover_overlay(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let takeover = self.takeover.as_ref()?;
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let record = &takeover.other.record;
        let who = text::takeover_who(
            &record.account,
            &record.program,
            record.pid,
            &self.short(&record.workspace),
        );
        let (title, text, color, confirm): (&str, SharedString, _, Option<&str>) =
            match &takeover.stage {
                Stage::Checking => (
                    text::checking_title(),
                    text::checking_text().into(),
                    c.muted,
                    None,
                ),
                Stage::Confirm(Activity::Busy(evidence)) => (
                    text::busy_title(),
                    text::busy_text(evidence).into(),
                    c.bad,
                    Some(text::busy_confirm()),
                ),
                Stage::Confirm(Activity::Idle(evidence)) => (
                    text::confirm_title(),
                    text::idle_text(evidence).into(),
                    c.muted,
                    Some(text::confirm_button()),
                ),
                Stage::Confirm(Activity::Unknown(why)) => (
                    text::confirm_title(),
                    text::unknown_text(why).into(),
                    c.warn,
                    Some(text::confirm_button()),
                ),
                Stage::Ending => (
                    text::ending_title(),
                    text::ending_text().into(),
                    c.muted,
                    None,
                ),
                Stage::CheckingLeftovers => (
                    text::checking_leftovers_title(),
                    text::checking_leftovers_text().into(),
                    c.muted,
                    None,
                ),
                Stage::LeftOver(_) => (
                    text::leftover_title(),
                    text::leftover_text().into(),
                    c.warn,
                    Some(text::try_again()),
                ),
                Stage::Failed(why) => (
                    text::failed_title(),
                    why.clone().into(),
                    c.bad,
                    Some(text::try_again()),
                ),
            };
        let busy = matches!(
            takeover.stage,
            Stage::Checking | Stage::Ending | Stage::CheckingLeftovers
        );
        let has_leftovers = matches!(takeover.stage, Stage::LeftOver(_));
        let card = div()
            .w(px(s.sidebar_width * 1.9))
            .max_h_full()
            .p(px(s.pad + s.small))
            .flex()
            .flex_col()
            .gap(px(s.pad_small))
            .rounded(px(theme.radii.card))
            .border_1()
            .border_color(hsla(c.line))
            .bg(hsla(c.card_base))
            .when(super::motion::shadow(), |el| {
                el.shadow(vec![
                    gpui::BoxShadow::new(px(0.), px(theme.card.shadow_offset), hsla(c.shadow))
                        .blur_radius(px(theme.card.shadow_blur)),
                ])
            })
            .text_size(px(s.text_label))
            .text_color(hsla(c.muted))
            .child(
                div()
                    .text_size(px(s.text_title))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(c.text))
                    .child(title),
            )
            .child(
                div()
                    .font(self.fonts.mono.clone())
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.text))
                    .child(who),
            )
            .child(div().text_color(hsla(color)).child(text))
            .when_some(
                match &takeover.stage {
                    Stage::LeftOver(leftovers) => Some(leftovers),
                    _ => None,
                },
                |el, leftovers| {
                    let from_old_leader: Vec<_> = leftovers
                        .remaining
                        .iter()
                        .filter(|process| process.reason == LeftoverReason::OldLeader)
                        .collect();
                    let other: Vec<_> = leftovers
                        .remaining
                        .iter()
                        .filter(|process| process.reason == LeftoverReason::Other)
                        .collect();
                    el.child(
                        div()
                            .id("takeover-leftovers")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .flex()
                            .flex_col()
                            .gap(px(s.small))
                            .when(!from_old_leader.is_empty(), |el| {
                                el.child(
                                    div()
                                        .text_size(px(s.text_small))
                                        .text_color(hsla(c.faint))
                                        .child(text::leftovers_old_leader()),
                                )
                                .children(
                                    from_old_leader.into_iter().map(|process| {
                                        div().child(text::process_pid(&process.name, process.pid))
                                    }),
                                )
                            })
                            .when(!other.is_empty(), |el| {
                                el.child(
                                    div()
                                        .text_size(px(s.text_small))
                                        .text_color(hsla(c.faint))
                                        .child(text::leftovers_other()),
                                )
                                .children(other.into_iter().map(|process| {
                                    div().child(text::process_pid(&process.name, process.pid))
                                }))
                            })
                            .when(!leftovers.jobs.is_empty(), |el| {
                                el.child(
                                    div()
                                        .text_size(px(s.text_small))
                                        .text_color(hsla(c.faint))
                                        .child(text::leftovers_jobs()),
                                )
                                .children(
                                    leftovers.jobs.iter().map(|process| {
                                        div().child(text::process_pid(&process.name, process.pid))
                                    }),
                                )
                            }),
                    )
                    .when(!leftovers.replaced.is_empty(), |el| {
                        el.child(
                            div()
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.faint))
                                .child(text::leftovers_replaced()),
                        )
                    })
                },
            )
            .when(!busy, |el| {
                el.child(
                    div()
                        .pt(px(s.small))
                        .flex()
                        .flex_wrap()
                        .justify_end()
                        .gap(px(s.pad_small))
                        .child(
                            button(theme, "takeover-cancel", text::cancel(), false).on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.takeover = None;
                                    cx.notify();
                                }),
                            ),
                        )
                        .when_some(confirm, |el, label| {
                            el.child(
                                button(theme, "takeover-confirm", label, !has_leftovers).on_click(
                                    cx.listener(|this, _, window, cx| {
                                        this.confirm_end_and_resume(window, cx)
                                    }),
                                ),
                            )
                        })
                        .when(has_leftovers, |el| {
                            el.child(
                                button(theme, "takeover-continue", text::continue_anyway(), true)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.continue_anyway(window, cx)
                                    })),
                            )
                        }),
                )
            });
        Some(
            div()
                .id("takeover")
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .p(px(s.pad))
                .bg(hsla(c.shadow))
                .occlude()
                .child(
                    // The card fits the window; the leftover list inside it scrolls.
                    div()
                        .id("takeover-scroll")
                        .max_h_full()
                        .overflow_y_scroll()
                        .child(card),
                )
                .into_any_element(),
        )
    }
}
