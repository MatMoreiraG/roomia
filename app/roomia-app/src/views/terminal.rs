//! The leader terminals: one `roomia-term` view per room whose leader the user started here.
//!
//! A terminal lives as long as the app, whichever room is selected: switching rooms only stops
//! drawing it, its program keeps running and its grid keeps filling. Closing the window with a
//! running leader asks first, then ends every process the leaders started (`state::leader`).

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use gpui::{
    AnyElement, App, Context, Entity, Focusable, FontWeight, Global, IntoElement, ParentElement,
    SharedString, Styled, Subscription, Window, deferred, div, prelude::*, px,
};
use roomia_core::{
    leader_input::{Outcome, Store, Target},
    leader_switch,
    leaders::{LastSession, TakeOver},
    models::display_name,
    room::Room,
};
use roomia_term::{
    Exit, Session,
    alacritty_terminal::{
        grid::Dimensions,
        index::{Column, Line},
        term::{TermMode, cell::Flags},
    },
    element::{CellMetrics, TerminalConfig, TerminalEvent, TerminalView, terminal_font},
    palette::Palette,
    settings::{CursorShape as TermCursorShape, TermSettings},
};

use super::{
    RoomiaApp, Tab,
    widgets::{button, hsla, menu_card, modal_backdrop, modal_card, modal_title, tint_dot},
};
use crate::{
    state::{
        dropdown::TopCard,
        hardware::{Knobs, ShadowStyle},
        leader::{
            self, Launch, LeadPick, StartChoice, StatusRecord, SwitchEvent, SwitchPhase, Switching,
            WakeSetup,
        },
        leader_chat::CHAT_PROGRAM,
        leader_status::{
            ClaudeScreen, Decision, IdleMail, InputBox, LeaderStatus, MessageStage, Readiness,
            ScreenRow, TranscriptWatch, Uncertain, holds_message,
        },
        room::{Leader, RoomDetails},
        settings::{self, ms},
        settings_models,
        wake::{BindState, DeliveryStage},
    },
    theme::{Color, CursorShape, Theme},
};

pub(super) mod words {
    use crate::state::leader_status::{MessageStage, Uncertain};
    use roomia_i18n::t;

    pub fn exited() -> &'static str {
        t("terminal.exited", "exited")
    }
    pub fn exited_code(code: &dyn std::fmt::Display) -> String {
        t("terminal.exited_code", "exited with code {code}").replace("{code}", &code.to_string())
    }
    pub fn ended_by_signal(signal: &dyn std::fmt::Display) -> String {
        t("terminal.ended_by_signal", "ended by {signal}").replace("{signal}", &signal.to_string())
    }
    pub fn could_not_request_handoff(error: &str) -> String {
        t(
            "terminal.could_not_request_handoff",
            "Could not request a handoff: {error}",
        )
        .replace("{error}", error)
    }
    pub fn could_not_clear_handoff(error: &str) -> String {
        t(
            "terminal.could_not_clear_handoff",
            "Could not clear the handoff request: {error}",
        )
        .replace("{error}", error)
    }
    pub fn unknown_process() -> &'static str {
        t(
            "terminal.unknown_process",
            "The leader's terminal process is unknown.",
        )
    }
    pub fn could_not_end_leader(error: &str) -> String {
        t(
            "terminal.could_not_end_leader",
            "Could not end the leader: {error}",
        )
        .replace("{error}", error)
    }
    pub fn could_not_start_leader(error: &str) -> String {
        t(
            "terminal.could_not_start_leader",
            "Could not start the leader: {error}",
        )
        .replace("{error}", error)
    }
    pub fn resume_picker() -> &'static str {
        t(
            "terminal.resume_picker",
            "Resume last session (opens session list)",
        )
    }
    pub fn resume_last() -> &'static str {
        t("terminal.resume_last", "Resume last session")
    }
    pub fn leader_exited(status: &str, account: &str) -> String {
        t("terminal.leader_exited", "Leader {status} ({account}).")
            .replace("{status}", status)
            .replace("{account}", account)
    }
    pub fn start_again() -> &'static str {
        t("terminal.start_again", "Start again")
    }
    pub fn close() -> &'static str {
        t("terminal.close", "Close")
    }
    pub fn title() -> &'static str {
        t("terminal.title", "Leader terminal")
    }
    pub fn no_leader_set() -> &'static str {
        t(
            "terminal.no_leader_set",
            "No leader is set for this room. Pick one in Settings > Room > Leader account.",
        )
    }
    pub fn leader_setting_problem(problem: &str) -> String {
        t(
            "terminal.leader_setting_problem",
            "The room's leader setting cannot be used: {problem}",
        )
        .replace("{problem}", problem)
    }
    pub fn no_account_found() -> &'static str {
        t(
            "terminal.no_account_found",
            "No account that roomia lead can start was found: no supported CLI is installed and no account of one is registered.",
        )
    }
    pub fn no_leader_running(workspace: &str) -> String {
        t(
            "terminal.no_leader_running",
            "No leader runs in this window for this room. Only sessions started by roomia are remembered. Start runs this in {workspace}:",
        )
        .replace("{workspace}", workspace)
    }
    pub fn start_room_leader(account: &str) -> String {
        t(
            "terminal.start_room_leader",
            "Start {account} (room's leader)",
        )
        .replace("{account}", account)
    }
    pub fn start_account(account: &str) -> String {
        t("terminal.start_account", "Start {account}").replace("{account}", account)
    }
    pub fn account_choice(account: &str) -> String {
        t("terminal.account_choice", "Account: {account}").replace("{account}", account)
    }
    pub fn cli_default() -> &'static str {
        t("terminal.cli_default", "CLI default")
    }
    pub fn model_choice(model: &str) -> String {
        t("terminal.model_choice", "Model: {model}").replace("{model}", model)
    }
    pub fn effort_choice(effort: &str) -> String {
        t("terminal.effort_choice", "Effort: {effort}").replace("{effort}", effort)
    }
    pub fn started_elsewhere_note() -> &'static str {
        t(
            "terminal.started_elsewhere_note",
            "A leader started elsewhere with roomia lead shows here instead of Start; one started another way (a plain agent CLI) is not seen.",
        )
    }
    pub fn message_no_session() -> &'static str {
        t(
            "terminal.message_no_session",
            "No running Claude Code session has reported itself in this terminal.",
        )
    }
    pub fn message_busy() -> &'static str {
        t(
            "terminal.message_busy",
            "Another message is still being sent to the leader.",
        )
    }
    pub fn message_still_covered() -> &'static str {
        t(
            "terminal.message_still_covered",
            "a dialog or menu still covers the input.",
        )
    }
    /// What the person has to know about a chat message, if anything.
    pub fn message_stage(stage: &MessageStage) -> Option<String> {
        Some(match stage {
            MessageStage::Sending | MessageStage::Acknowledged => return None,
            MessageStage::Held => t("terminal.message_held", "A dialog or menu covers the terminal's input. Your message goes into the input when you close it, and is not sent by itself.").to_owned(),
            MessageStage::Placed(reason) => {
                let reason = match reason {
                    Uncertain::Covered => t("terminal.message_covered", "A dialog or menu covered the input."),
                    Uncertain::Typed => t("terminal.message_typed", "The input already had text."),
                    Uncertain::Running => t("terminal.message_running", "The leader is in the middle of a turn."),
                    Uncertain::Command => t("terminal.message_command", "The message would run as a command."),
                    Uncertain::NotShown => t("terminal.message_not_shown", "The input did not show the message as written."),
                };
                t("terminal.message_by_hand", "{reason} Your message is in the terminal's input: check it and press Enter to send it.").replace("{reason}", reason)
            }
            MessageStage::Unconfirmed => t("terminal.message_unconfirmed", "The session did not confirm the message. Check the terminal before you send it again.").to_owned(),
            MessageStage::NotSent(reason) => {
                t("terminal.message_not_sent", "The message was not sent: {reason}").replace("{reason}", reason)
            }
        })
    }
    pub fn closing_ending() -> &'static str {
        t("terminal.closing_ending", "Ending the leaders...")
    }
    pub fn closing_one() -> &'static str {
        t("terminal.closing_one", "A leader is still running")
    }
    pub fn closing_many(count: usize) -> String {
        t("terminal.closing_many", "{count} leaders are still running")
            .replace("{count}", &count.to_string())
    }
    pub fn closing_prompt() -> &'static str {
        t(
            "terminal.closing_prompt",
            "Closing the window ends their terminals and every program they started. The conversations stay on disk and can be resumed.",
        )
    }
    pub fn closing_cancel() -> &'static str {
        t("terminal.closing_cancel", "Cancel")
    }
    pub fn closing_confirm() -> &'static str {
        t("terminal.closing_confirm", "End them and close")
    }
}

/// The account picked in the Start panel, by room and CLI. Kept while the app runs.
#[derive(Default)]
struct StartAccounts(HashMap<(PathBuf, String), String>);

impl Global for StartAccounts {}

/// The dropdown of a Start row's model list, and of its account list: both are
/// `TopCard::LeadModel`, told apart by parity.
fn model_card(row: usize) -> TopCard {
    TopCard::LeadModel(row * 2)
}

fn account_card(row: usize) -> TopCard {
    TopCard::LeadModel(row * 2 + 1)
}

/// The choices grouped by CLI, in the order each CLI and account first appears.
fn by_program(choices: &[StartChoice]) -> Vec<Vec<&StartChoice>> {
    let mut groups: Vec<Vec<&StartChoice>> = Vec::new();
    for choice in choices {
        match groups
            .iter_mut()
            .find(|group| group[0].program == choice.program)
        {
            Some(group) => group.push(choice),
            None => groups.push(vec![choice]),
        }
    }
    groups
}

/// A room's leader terminal.
pub struct LeaderPane {
    pub view: Entity<TerminalView>,
    pub launch: Launch,
    /// The process id of the shell that runs `roomia lead` (the session leader on the PTY).
    pub pid: Option<u32>,
    /// The program behind the account, for its hue.
    pub program: String,
    /// Set once the program exited and its PTY closed.
    pub exit: Option<Exit>,
    /// Monotonic wake launch generation assigned when this pane registered.
    pub wake_generation: Option<u64>,
    /// The leader's provider session id is not bound yet (a Codex launch before its first
    /// turn); the pane keeps polling and shows a pending marker until it binds.
    pub wake_pending: bool,
    /// Why the wake for the unread mail was given up on; shown until the mail is read.
    pub wake_failure: Option<String>,
    /// How far the newest wake got, for the status tooltip.
    pub wake_delivery: Option<DeliveryStage>,
    /// Why this launch cannot be watched at all, such as a private OpenCode server failure.
    pub wake_unavailable: Option<String>,
    pub idle_mail: IdleMail,
    /// The leader has been idle with unread mail for `leader.idle_mail_s`.
    pub idle_mail_shown: bool,
    pub status_record: Option<StatusRecord>,
    pub status: Option<LeaderStatus>,
    /// The chat message last handed to this leader.
    pub message: Option<LeaderMessage>,
    _events: Subscription,
}

impl LeaderPane {
    pub fn live(&self) -> bool {
        self.exit.is_none()
    }
}

/// A chat message on its way to a Claude Code leader.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeaderMessage {
    /// The id of its `leader_input` request.
    pub id: String,
    pub stage: MessageStage,
}

/// How often the terminal is looked at while a message is delivered, and while it waits in the
/// input for the person.
const MESSAGE_TICK: Duration = Duration::from_millis(200);
const PLACED_TICK: Duration = Duration::from_secs(1);
/// How long a message waits for a dialog or menu to leave the input. Below
/// `leader_input::SEND_TIMEOUT_SECONDS`, so the request does not expire meanwhile.
const HOLD_LIMIT: Duration = Duration::from_secs(60);
/// How long the input may take to show a message placed in it.
const SHOW_LIMIT: Duration = Duration::from_secs(3);
/// How long the transcript may take to show a submitted message.
const CONFIRM_LIMIT: Duration = Duration::from_secs(10);

/// One attempt to deliver a message, owned by its task.
struct Delivery {
    room: PathBuf,
    /// The pane's process: a restarted leader is another one.
    pid: Option<u32>,
    id: String,
    session_id: String,
    text: String,
    /// The message went after text that was already in the input.
    appended: bool,
    phase: Phase,
}

enum Phase {
    /// Nothing is placed yet.
    Deciding(Readiness),
    /// Nothing is placed: the input is covered. `open` once it was seen uncovered.
    Holding { since: Instant, open: bool },
    /// Placed, and Enter follows once the input shows it.
    Placing { since: Instant },
    /// Enter was sent.
    Submitted { since: Instant },
    /// Placed for the person to submit. `emptied` since the input is empty again.
    ByHand { emptied: Option<Instant> },
}

/// What one look at the terminal led to.
#[derive(Default)]
struct Step {
    /// To store on the request.
    record: Option<Outcome>,
    done: bool,
}

impl Step {
    fn end(record: Option<Outcome>) -> Self {
        Self { record, done: true }
    }
}

impl Delivery {
    /// The end of an attempt whose terminal or session is gone.
    fn lost(&self) -> Step {
        Step::end(match self.phase {
            Phase::Deciding(_) | Phase::Holding { .. } => Some(Outcome::Unavailable(
                "the leader session ended or changed".to_owned(),
            )),
            Phase::Placing { .. } | Phase::Submitted { .. } => Some(Outcome::Ambiguous(
                "the leader session ended before it confirmed the message".to_owned(),
            )),
            // Stored when it was placed.
            Phase::ByHand { .. } => None,
        })
    }
}

/// The live screen of `session`, whatever part of the history is scrolled into view.
fn claude_screen(session: &Session, title: Option<&str>) -> ClaudeScreen {
    let term = session.lock();
    let columns = term.columns();
    let rows = (0..term.screen_lines())
        .map(|y| {
            let line = &term.grid()[Line(y as i32)];
            let mut row = ScreenRow::default();
            for x in 0..columns {
                let cell = &line[Column(x)];
                if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                    continue;
                }
                // The cursor may be drawn over the first letter of a dim hint.
                let hint = cell.flags.contains(Flags::DIM)
                    || (cell.flags.contains(Flags::INVERSE)
                        && x + 1 < columns
                        && line[Column(x + 1)].flags.contains(Flags::DIM));
                let marks = cell.zerowidth().unwrap_or_default();
                row.text.push(cell.c);
                row.text.extend(marks);
                if hint {
                    row.solid.push(' ');
                } else {
                    row.solid.push(cell.c);
                    row.solid.extend(marks);
                }
            }
            row.text.truncate(row.text.trim_end().len());
            row.solid.truncate(row.solid.trim_end().len());
            row
        })
        .collect();
    ClaudeScreen {
        rows,
        title: title.unwrap_or_default().to_owned(),
        bracketed_paste: term.mode().contains(TermMode::BRACKETED_PASTE),
    }
}

/// The close request's state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Closing {
    Open,
    /// The window was asked to close while leaders run; the user is asked to confirm.
    Asking,
    /// The user confirmed; the leaders are being ended.
    Ending,
    /// The window was asked to close while jobs run; the user chooses what happens to them.
    AskingJobs,
    /// "Cancel jobs and close": the jobs are being cancelled.
    CancellingJobs,
}

/// The terminal's palette from the theme.
pub fn palette(theme: &Theme) -> Palette {
    let t = &theme.terminal;
    Palette {
        foreground: t.foreground.rgb_u32(),
        background: t.background.rgb_u32(),
        cursor: Some(t.cursor.rgb_u32()),
        selection: t.selection.over(t.background),
        ansi: t.ansi.map(Color::rgb_u32),
    }
}

/// Most redraws per second PTY output may cause, per hardware level. 0 means no cap (the display
/// rate). These are the terminal's own numbers: no graph knob feeds them.
pub const REDRAWS_LIGHT: u32 = 30;
pub const REDRAWS_MEDIUM: u32 = 60;
pub const REDRAWS_UNCAPPED: u32 = 0;

/// The redraw cap for the level the knobs stand for: Light is the level without animations,
/// Medium the one with soft shadows, High and Max (full shadows) are uncapped.
pub fn redraws_per_second(knobs: &Knobs) -> u32 {
    if !knobs.animations {
        REDRAWS_LIGHT
    } else if knobs.shadows == ShadowStyle::Soft {
        REDRAWS_MEDIUM
    } else {
        REDRAWS_UNCAPPED
    }
}

/// The terminal's tunables from the hardware knobs. Light (no animations) ticks every 100 ms
/// and never blinks the cursor; the redraw cap is [`redraws_per_second`].
pub fn term_settings(knobs: &Knobs, cursor: CursorShape) -> TermSettings {
    TermSettings {
        cursor_shape: match cursor {
            CursorShape::Block => TermCursorShape::Block,
            CursorShape::Beam => TermCursorShape::Beam,
            CursorShape::Underline => TermCursorShape::Underline,
        },
        scrollback: knobs.terminal_scrollback,
        cursor_blink: knobs.animations,
        max_redraws_per_second: redraws_per_second(knobs),
        housekeeping: Duration::from_millis(if knobs.animations { 50 } else { 100 }),
    }
}

/// The terminal's font, cell size and colours from the theme.
pub fn terminal_config(theme: &Theme, knobs: &Knobs, cx: &App) -> TerminalConfig {
    let t = &theme.terminal;
    let installed: Vec<String> = cx
        .text_system()
        .all_font_names()
        .into_iter()
        .map(|name| name.to_lowercase())
        .collect();
    let family = t
        .font
        .iter()
        .find(|family| installed.contains(&family.to_lowercase()))
        .unwrap_or(&t.font[0]);
    let font = terminal_font(family, cx);
    TerminalConfig {
        settings: term_settings(knobs, t.cursor_shape),
        metrics: CellMetrics::measure(&font, t.font_size, t.line_height, cx),
        font,
        palette: palette(theme),
    }
}

/// How an exit reads in the pane.
pub fn exit_text(exit: &Exit) -> String {
    match exit {
        Exit::Code(0) => words::exited().to_owned(),
        Exit::Code(code) => words::exited_code(code),
        Exit::Signal(signal) => words::ended_by_signal(signal),
    }
}

impl RoomiaApp {
    /// Process ids of the leaders still running.
    pub(super) fn live_leaders(&self) -> Vec<u32> {
        self.leaders
            .values()
            .filter(|pane| pane.live())
            .filter_map(|pane| pane.pid)
            .collect()
    }

    pub(super) fn live_count(&self) -> usize {
        self.leaders.values().filter(|pane| pane.live()).count()
    }

    /// Start `choice` as the leader of this room.
    fn start_leader(
        &mut self,
        room: &Path,
        workspace: &Path,
        choice: &StartChoice,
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
            workspace: workspace.to_owned(),
            account: choice.account.clone(),
            args,
        };
        self.launch(launch, choice.program.clone(), window, cx);
    }

    /// Ask the current leader to prepare a handoff while its terminal stays open.
    pub(super) fn switch_leader(
        &mut self,
        details: &RoomDetails,
        choice: &StartChoice,
        cx: &mut Context<Self>,
    ) {
        self.close_dropdown(cx);
        let path = &details.room;
        let Some(pane) = self.leaders.get(path).filter(|pane| pane.live()) else {
            return;
        };
        if self.switching.contains_key(path) || pane.launch.account == choice.account {
            return;
        }
        let id = match Room::open(path)
            .and_then(|room| leader_switch::request(&room, &choice.account))
        {
            Ok(id) => id,
            Err(error) => {
                self.start_error = Some((
                    path.clone(),
                    words::could_not_request_handoff(&format!("{error:#}")),
                ));
                cx.notify();
                return;
            }
        };
        self.start_error = None;
        self.switching.insert(
            path.clone(),
            Switching::requested(choice.clone(), id, Instant::now()),
        );
        if pane.program != "claude"
            || !pane
                .status_record
                .as_ref()
                .is_some_and(|record| leader_switch::channel_active(&record.path))
        {
            let instruction = leader_switch::handoff_instruction(&choice.account);
            pane.view.update(cx, |view, cx| {
                view.paste(Some(instruction), cx);
                view.session().send(b"\r");
            });
        }
        cx.notify();
    }

    pub(super) fn advance_switch(
        &mut self,
        room: &Path,
        event: SwitchEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.closing != Closing::Open {
            return;
        }
        let Some(switch) = self.switching.get_mut(room) else {
            return;
        };
        let next = switch.transition(event);
        if next == switch.phase {
            return;
        }
        match next {
            SwitchPhase::Cancelled => {
                let id = switch.id.clone();
                self.start_error = None;
                if self.clear_handoff_request(room, &id) {
                    self.switching.remove(room);
                }
            }
            SwitchPhase::Ending => {
                switch.phase = next;
                self.finish_switch(room, window, cx);
            }
            _ => switch.phase = next,
        }
        cx.notify();
    }

    fn clear_handoff_request(&mut self, room: &Path, id: &str) -> bool {
        if let Err(error) =
            Room::open(room).and_then(|room| leader_switch::cancel_if_current(&room, id))
        {
            let message = words::could_not_clear_handoff(&format!("{error:#}"));
            if let Some((path, previous)) = &mut self.start_error
                && path == room
            {
                previous.push_str(&format!(" {message}"));
            } else {
                self.start_error = Some((room.to_owned(), message));
            }
            return false;
        }
        true
    }

    fn finish_switch(&mut self, room: &Path, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pane) = self.leaders.get(room) else {
            return;
        };
        let workspace = pane.launch.workspace.clone();
        let pid = pane.live().then_some(pane.pid);
        let wake_generation = pane.wake_generation;
        let path = room.to_owned();
        let grace = ms(self.settings.leader.end_grace_ms);
        let wake = self.wake.clone();
        cx.spawn_in(window, async move |this, cx| {
            let end_path = path.clone();
            let ended = cx
                .background_executor()
                .spawn(async move {
                    let result = match pid {
                        Some(Some(pid)) => leader::end_for_switch(&end_path, pid, grace),
                        Some(None) => Err(words::unknown_process().to_owned()),
                        None => Ok(()),
                    };
                    if result.is_ok() {
                        wake.revoke_and_remove(&end_path, wake_generation);
                    }
                    result
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if matches!(this.closing, Closing::Ending | Closing::CancellingJobs) {
                    return;
                }
                if let Err(error) = ended {
                    if let Some(switch) = this.switching.get_mut(&path) {
                        switch.phase = SwitchPhase::Failed;
                    }
                    this.start_error = Some((path, words::could_not_end_leader(&error)));
                    cx.notify();
                    return;
                }
                if let Some(pane) = this.leaders.get_mut(&path) {
                    pane.wake_generation = None;
                    pane.wake_pending = false;
                    pane.wake_unavailable = None;
                }
                this.wake.set_opencode(&path, None);
                if let Some(switch) = this.switching.remove(&path) {
                    let args = leader::handoff_args(&switch.to.program);
                    this.start_leader(&path, &workspace, &switch.to, args, window, cx);
                    this.clear_handoff_request(&path, &switch.id);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Start an exited leader again with the same account and folders. Runs only from a click.
    pub(super) fn restart_leader(
        &mut self,
        room: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.switching.contains_key(room) {
            return;
        }
        if let Some(pane) = self.leaders.get(room).filter(|pane| !pane.live()) {
            let (launch, program) = (pane.launch.clone(), pane.program.clone());
            self.launch(launch, program, window, cx);
        }
    }

    pub(super) fn launch(
        &mut self,
        launch: Launch,
        program: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let room = launch.room.clone();
        self.start_error = None;
        let config = terminal_config(&self.theme, self.auto.knobs(), cx);
        let started = roomia_core::leaders::directory().and_then(|dir| {
            launch
                .spawn_with(config.answers(), config.settings, &dir, &program)
                .map_err(Into::into)
        });
        let (session, updates, status_record, wake_setup) = match started {
            Ok(started) => started,
            Err(error) => {
                self.start_error = Some((room, words::could_not_start_leader(&error.to_string())));
                cx.notify();
                return;
            }
        };
        let pid = session.pid();
        let view = cx.new(|cx| TerminalView::new(session, updates, config, cx));
        let key = room.clone();
        let events = cx.subscribe(&view, move |this, _, event: &TerminalEvent, cx| {
            if let TerminalEvent::Exited(exit) = event
                && let Some(pane) = this.leaders.get_mut(&key)
            {
                let generation = pane.wake_generation.take();
                pane.wake_pending = false;
                pane.wake_unavailable = None;
                pane.exit = Some(exit.clone());
                pane.status_record = None;
                pane.status = None;
                this.wake.set_opencode(&key, None);
                this.revoke_and_remove_wake_async(&key, generation, cx);
                cx.notify();
            }
        });
        // The former session's transcript is not this one's.
        self.leader_chats.forget(&room);
        if self.shell.selected() == Some(room.as_path())
            && self.shown_tab() == Tab::Leader
            && !self.shows_planning(&room)
        {
            view.read(cx).focus_handle(cx).focus(window, cx);
        }
        // A restart replaces the exited pane; dropping it reaps its program.
        let (server, wake_unavailable) = match wake_setup {
            WakeSetup::OpenCode(server) => (Some(server), None),
            WakeSetup::Unavailable(reason) => (None, Some(reason)),
            WakeSetup::Other => (None, None),
        };
        let wake_pending = server.is_some();
        self.wake.set_opencode(&room, server);
        let replaced = self.leaders.insert(
            room.clone(),
            LeaderPane {
                view,
                launch,
                pid,
                program,
                exit: None,
                wake_generation: None,
                wake_pending,
                wake_failure: None,
                wake_delivery: None,
                wake_unavailable,
                idle_mail: IdleMail::default(),
                idle_mail_shown: false,
                status_record: Some(status_record),
                status: None,
                message: None,
                _events: events,
            },
        );
        if let Some(old_generation) = replaced.and_then(|pane| pane.wake_generation) {
            self.revoke_wake_async(&room, old_generation, cx);
        }
        // A pane that opens as a chat or planning view takes the keyboard off its terminal.
        if self.shows_leader_chat(&room) || self.shows_planning(&room) {
            self.focus_pending = true;
        }
        if let Some(pid) = pid {
            self.sync_wake_registration(&room, pid, cx);
        }
        cx.notify();
    }

    /// The exact Claude Code session the pane of `room` runs, once it reported itself.
    pub(super) fn claude_target(&self, room: &Path) -> Option<Target> {
        let pane = self
            .leaders
            .get(room)
            .filter(|pane| pane.live() && pane.program == CHAT_PROGRAM)?;
        Some(Target {
            program: pane.program.clone(),
            session_id: pane.status.as_ref()?.session_id()?.to_owned(),
            generation: pane.wake_generation?,
        })
    }

    /// The Claude Code session of `room` when its mail channel runs. A meeting reaches it through
    /// its mail (`leader_mail::post_meeting`), so that nothing is typed into its terminal. `None`
    /// keeps the way through [`Self::deliver_to_claude`].
    pub(super) fn claude_mail_target(&self, room: &Path) -> Option<Target> {
        let record = self.leaders.get(room)?.status_record.as_ref()?;
        self.claude_target(room)
            .filter(|_| leader_switch::channel_active(&record.path))
    }

    /// Delivers the stored `leader_input` request `id` to the Claude Code leader of `room`. The
    /// message is submitted only when the terminal is certain to be ready. Otherwise it is left
    /// in the input, the pane shows its terminal, and the request is ambiguous until the person
    /// submits it. [`LeaderPane::message`] tells how far it got. An error means that nothing was
    /// started and the request is untouched.
    pub(super) fn deliver_to_claude(
        &mut self,
        room: &Path,
        id: &str,
        cx: &mut Context<Self>,
    ) -> Result<(), &'static str> {
        let target = self
            .claude_target(room)
            .ok_or_else(words::message_no_session)?;
        let pane = self
            .leaders
            .get_mut(room)
            .ok_or_else(words::message_no_session)?;
        let transcript = pane
            .status
            .as_ref()
            .and_then(|status| status.transcript.clone())
            .ok_or_else(words::message_no_session)?;
        if pane.message.as_ref().is_some_and(|message| {
            message.stage.busy()
                || (message.id == id && matches!(message.stage, MessageStage::Placed(_)))
        }) {
            return Err(words::message_busy());
        }
        pane.message = Some(LeaderMessage {
            id: id.to_owned(),
            stage: MessageStage::Sending,
        });
        let pid = pane.pid;
        let room = room.to_owned();
        let id = id.to_owned();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let store = Store::new(&room);
            let begun = cx
                .background_executor()
                .spawn({
                    let (store, id, target) = (store.clone(), id.clone(), target.clone());
                    async move {
                        let request = store.begin(&id, &target, chrono::Utc::now())?;
                        Ok::<_, roomia_core::leader_input::Error>((
                            request,
                            TranscriptWatch::new(transcript),
                        ))
                    }
                })
                .await;
            let (request, mut watch) = match begun {
                Ok(begun) => begun,
                Err(error) => {
                    let _ = this.update(cx, |app, cx| {
                        let stage = MessageStage::NotSent(error.to_string());
                        app.set_message_stage(&room, pid, &id, stage, cx);
                    });
                    return;
                }
            };
            let mut delivery = Delivery {
                room,
                pid,
                id: id.clone(),
                session_id: target.session_id,
                // Control characters are keys to a terminal.
                text: request
                    .text
                    .replace("\r\n", "\n")
                    .chars()
                    .filter(|&c| matches!(c, '\n' | '\t') || !c.is_control())
                    .collect(),
                appended: false,
                phase: Phase::Deciding(Readiness::default()),
            };
            loop {
                let mut confirmed = false;
                if matches!(
                    delivery.phase,
                    Phase::Submitted { .. } | Phase::ByHand { .. }
                ) {
                    let (text, appended) = (delivery.text.clone(), delivery.appended);
                    (watch, confirmed) = cx
                        .background_executor()
                        .spawn(async move {
                            let gained = watch.gained(&text, appended);
                            (watch, gained)
                        })
                        .await;
                }
                let Ok(step) = this.update(cx, |app, cx| {
                    app.step_message(&mut delivery, confirmed, Instant::now(), cx)
                }) else {
                    return;
                };
                if let Some(outcome) = step.record {
                    let (store, id) = (store.clone(), id.clone());
                    let stored = cx
                        .background_executor()
                        .spawn(async move { store.finish(&id, outcome, chrono::Utc::now()) })
                        .await;
                    if let Err(error) = stored {
                        eprintln!("leader message {}: {error}", delivery.room.display());
                    }
                }
                if step.done {
                    return;
                }
                let tick = match delivery.phase {
                    Phase::ByHand { .. } => PLACED_TICK,
                    _ => MESSAGE_TICK,
                };
                cx.background_executor().timer(tick).await;
            }
        })
        .detach();
        Ok(())
    }

    fn set_message_stage(
        &mut self,
        room: &Path,
        pid: Option<u32>,
        id: &str,
        stage: MessageStage,
        cx: &mut Context<Self>,
    ) {
        // The originating pane may have been replaced while the request was in flight.
        self.leader_chat_delivery(room, id, &stage, cx);
        if let Some(pane) = self.leaders.get_mut(room)
            && pane.pid == pid
            && let Some(message) = pane.message.as_mut().filter(|message| message.id == id)
        {
            message.stage = stage;
            cx.notify();
        }
    }

    /// Looks at the terminal once and takes the next step of `delivery`. Each key is sent in the
    /// same step that checked the screen. `confirmed`: the transcript has the message.
    fn step_message(
        &mut self,
        delivery: &mut Delivery,
        confirmed: bool,
        now: Instant,
        cx: &mut Context<Self>,
    ) -> Step {
        let (room, pid, id) = (delivery.room.clone(), delivery.pid, delivery.id.clone());
        if confirmed {
            self.set_message_stage(&room, pid, &id, MessageStage::Acknowledged, cx);
            return Step::end(Some(Outcome::Acknowledged));
        }
        let current = self.leaders.get(&room).filter(|pane| {
            pane.live()
                && pane.pid == pid
                && pane.message.as_ref().is_some_and(|m| m.id == id)
                && pane.status.as_ref().and_then(LeaderStatus::session_id)
                    == Some(delivery.session_id.as_str())
        });
        let Some(pane) = current else {
            let lost = delivery.lost();
            let stage = match lost.record {
                Some(Outcome::Unavailable(_)) => {
                    MessageStage::NotSent(words::message_no_session().to_owned())
                }
                _ => MessageStage::Unconfirmed,
            };
            self.set_message_stage(&room, pid, &id, stage, cx);
            return lost;
        };
        let view = pane.view.clone();
        let screen = {
            let view = view.read(cx);
            claude_screen(view.session(), view.title())
        };
        let input = screen.input();
        let waited = |since: Instant| now.saturating_duration_since(since);
        match &mut delivery.phase {
            Phase::Deciding(readiness) => {
                match readiness.observe(&screen, &delivery.text, now) {
                    Decision::Wait => {}
                    Decision::Submit => {
                        let text = delivery.text.clone();
                        view.update(cx, |view, cx| view.paste(Some(text), cx));
                        delivery.phase = Phase::Placing { since: now };
                    }
                    Decision::ByHand(Uncertain::Covered) => {
                        // Keys would answer the dialog, so the message waits for the input.
                        delivery.phase = Phase::Holding {
                            since: now,
                            open: false,
                        };
                        self.set_message_stage(&room, pid, &id, MessageStage::Held, cx);
                        self.show_leader_terminal(&room, cx);
                    }
                    Decision::ByHand(reason) => {
                        return self.place_message(delivery, &view, &input, reason, cx);
                    }
                }
                Step::default()
            }
            Phase::Holding { since, open } => {
                if input != InputBox::Hidden {
                    // One dialog may follow another: place it at the second look.
                    if std::mem::replace(open, true) {
                        let reason = Uncertain::Covered;
                        return self.place_message(delivery, &view, &input, reason, cx);
                    }
                    return Step::default();
                }
                *open = false;
                if waited(*since) < HOLD_LIMIT {
                    return Step::default();
                }
                let stage = MessageStage::NotSent(words::message_still_covered().to_owned());
                self.set_message_stage(&room, pid, &id, stage, cx);
                Step::end(Some(Outcome::Unavailable(
                    "a dialog or menu covered the input".to_owned(),
                )))
            }
            Phase::Placing { since } => {
                let shown = matches!(&input, InputBox::Typed(typed)
                    if holds_message(typed, &delivery.text));
                if shown && !screen.turn_running() {
                    view.read(cx).session().send(b"\r");
                    delivery.phase = Phase::Submitted { since: now };
                    return Step::default();
                }
                if !shown && waited(*since) < SHOW_LIMIT {
                    return Step::default();
                }
                let reason = if shown {
                    Uncertain::Running
                } else {
                    Uncertain::NotShown
                };
                self.leave_message(delivery, reason, cx)
            }
            Phase::Submitted { since } => {
                if waited(*since) < CONFIRM_LIMIT {
                    return Step::default();
                }
                if matches!(input, InputBox::Typed(_)) {
                    return self.leave_message(delivery, Uncertain::NotShown, cx);
                }
                self.set_message_stage(&room, pid, &id, MessageStage::Unconfirmed, cx);
                self.show_leader_terminal(&room, cx);
                Step::end(Some(Outcome::Ambiguous(
                    "the transcript did not show the message".to_owned(),
                )))
            }
            Phase::ByHand { emptied } => {
                if input != InputBox::Empty {
                    *emptied = None;
                    return Step::default();
                }
                if waited(*emptied.get_or_insert(now)) < CONFIRM_LIMIT {
                    return Step::default();
                }
                // Changed before it was submitted, or deleted: the person dealt with it.
                self.set_message_stage(&room, pid, &id, MessageStage::Unconfirmed, cx);
                Step::end(None)
            }
        }
    }

    /// Puts the message in the input, after any text there, and leaves it to the person.
    fn place_message(
        &mut self,
        delivery: &mut Delivery,
        view: &Entity<TerminalView>,
        input: &InputBox,
        reason: Uncertain,
        cx: &mut Context<Self>,
    ) -> Step {
        let mut text = delivery.text.clone();
        if matches!(input, InputBox::Typed(_)) {
            delivery.appended = true;
            text.insert(0, '\n');
        }
        view.update(cx, |view, cx| view.paste(Some(text), cx));
        self.leave_message(delivery, reason, cx)
    }

    /// Leaves a message that is in the input for the person to submit in the terminal. It may be
    /// submitted at any time from here on, so the request must not be sent again.
    fn leave_message(
        &mut self,
        delivery: &mut Delivery,
        reason: Uncertain,
        cx: &mut Context<Self>,
    ) -> Step {
        delivery.phase = Phase::ByHand { emptied: None };
        let stage = MessageStage::Placed(reason);
        self.set_message_stage(&delivery.room, delivery.pid, &delivery.id, stage, cx);
        self.show_leader_terminal(&delivery.room, cx);
        Step {
            record: Some(Outcome::Ambiguous(
                "placed in the terminal's input for the person to submit".to_owned(),
            )),
            done: false,
        }
    }

    /// The line over the terminal about a chat message that needs the person.
    fn leader_message_line(&self, pane: &LeaderPane) -> Option<AnyElement> {
        let text = words::message_stage(&pane.message.as_ref()?.stage)?;
        let s = &self.theme.sizes;
        Some(
            div()
                .flex_none()
                .px(px(s.pad))
                .py(px(s.tiny))
                .text_size(px(s.text_small))
                .text_color(hsla(self.theme.colors.warn))
                .child(text)
                .into_any_element(),
        )
    }

    pub(super) fn sync_wake_registration(&self, room: &Path, pid: u32, cx: &mut Context<Self>) {
        let current_generation = self
            .leaders
            .get(room)
            .filter(|pane| pane.live() && pane.pid == Some(pid))
            .and_then(|pane| pane.wake_generation);
        let room = room.to_owned();
        let wake = self.wake.clone();
        cx.spawn(async move |this, cx| {
            let synced = cx
                .background_executor()
                .spawn(async move {
                    let Ok(dir) = roomia_core::leaders::directory() else {
                        return None;
                    };
                    match wake.register_for_pane(&room, &dir, pid, current_generation) {
                        Ok(state) => Some((room, pid, state)),
                        Err(error) => {
                            eprintln!("wake register {}: {error:#}", room.display());
                            None
                        }
                    }
                })
                .await;
            if let Some((room, pid, state)) = synced {
                let _ = this.update(cx, |app, cx| {
                    app.apply_wake_bind(&room, pid, state, cx);
                });
            }
        })
        .detach();
    }

    /// Applies one registration attempt's outcome to the pane: a bound generation, or the
    /// visible pending marker while a Codex launch waits for its rollout.
    pub(super) fn apply_wake_bind(
        &mut self,
        room: &Path,
        pid: u32,
        state: BindState,
        cx: &mut Context<Self>,
    ) {
        match state {
            BindState::Bound(generation) => {
                self.apply_wake_generation(room, pid, generation, cx);
            }
            BindState::Pending => self.mark_wake_pending(room, pid, cx),
            BindState::Unavailable(reason) => self.mark_wake_unavailable(room, pid, reason, cx),
            BindState::Keep => {}
        }
    }

    pub(super) fn mark_wake_unavailable(
        &mut self,
        room: &Path,
        pid: u32,
        reason: String,
        cx: &mut Context<Self>,
    ) {
        if let Some(pane) = self.leaders.get_mut(room)
            && pane.live()
            && pane.pid == Some(pid)
        {
            pane.wake_pending = false;
            pane.wake_unavailable = Some(reason);
            cx.notify();
        }
    }

    pub(super) fn mark_wake_pending(&mut self, room: &Path, pid: u32, cx: &mut Context<Self>) {
        if let Some(pane) = self.leaders.get_mut(room)
            && pane.live()
            && pane.pid == Some(pid)
            && !pane.wake_pending
        {
            pane.wake_pending = true;
            cx.notify();
        }
    }

    /// Shows on the pane why its wake was given up on (or clears that) and how far it got.
    pub(super) fn set_wake_report(
        &mut self,
        room: &Path,
        pid: u32,
        failure: Option<String>,
        delivery: Option<DeliveryStage>,
        cx: &mut Context<Self>,
    ) {
        if let Some(pane) = self.leaders.get_mut(room)
            && pane.live()
            && pane.pid == Some(pid)
        {
            pane.wake_failure = failure;
            pane.wake_delivery = delivery;
            cx.notify();
        }
    }

    /// Applies one wake poll's reading to the pane's idle-mail notice. `reads` is the terminal's
    /// output counter taken before `waiting` was read.
    pub(super) fn observe_idle_mail(
        &mut self,
        room: &Path,
        pid: Option<u32>,
        reads: u64,
        waiting: bool,
        cx: &mut Context<Self>,
    ) {
        let delay = Duration::from_secs(self.settings.leader.idle_mail_s);
        if let Some(pane) = self.leaders.get_mut(room)
            && pane.live()
            && pane.pid == pid
        {
            let shown = pane
                .idle_mail
                .observe(reads, waiting, Instant::now(), delay);
            if shown != pane.idle_mail_shown {
                pane.idle_mail_shown = shown;
                cx.notify();
            }
        }
    }

    pub(super) fn apply_wake_generation(
        &mut self,
        room: &Path,
        pid: u32,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.closing, Closing::Ending | Closing::CancellingJobs)
            && let Some(pane) = self.leaders.get_mut(room)
            && pane.live()
            && pane.pid == Some(pid)
        {
            pane.wake_generation = Some(generation);
            pane.wake_pending = false;
            pane.wake_unavailable = None;
        } else {
            // The pane exited, closed or was replaced while registration ran off-thread.
            self.revoke_wake_async(room, generation, cx);
        }
    }

    fn revoke_wake_async(&self, room: &Path, generation: u64, cx: &mut Context<Self>) {
        let room = room.to_owned();
        let wake = self.wake.clone();
        cx.background_executor()
            .spawn(async move {
                wake.revoke(&room, generation);
            })
            .detach();
    }

    fn revoke_and_remove_wake_async(
        &self,
        room: &Path,
        generation: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        let room = room.to_owned();
        let wake = self.wake.clone();
        cx.background_executor()
            .spawn(async move {
                wake.revoke_and_remove(&room, generation);
            })
            .detach();
    }

    fn resume_last(&mut self, saved: LastSession, window: &mut Window, cx: &mut Context<Self>) {
        let roomia = match &self.roomia {
            Ok(roomia) => roomia.clone(),
            Err(error) => {
                self.start_error = Some((saved.room, error.clone()));
                cx.notify();
                return;
            }
        };
        let room = saved.room.clone();
        let program = saved.program.clone();
        cx.spawn_in(window, async move |this, cx| {
            let launch = cx
                .background_executor()
                .spawn(async move { Launch::resume_last(roomia, &saved) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.shell.selected() != Some(room.as_path())
                    || this.leader_state(&room) == Some(true)
                    || this.switching.contains_key(&room)
                    || this.closing != Closing::Open
                {
                    return;
                }
                match launch {
                    Ok(launch) => this.launch(launch, program, window, cx),
                    Err(error) => {
                        this.start_error = Some((room, format!("{error:#}")));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn resume_last_button(&self, saved: &LastSession, cx: &mut Context<Self>) -> AnyElement {
        let action = match saved.resume_choice() {
            TakeOver::Picker => words::resume_picker(),
            _ => words::resume_last(),
        };
        let last_used = saved
            .last_used
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M");
        let label = format!(
            "{action} · {} · {} · {last_used}",
            saved.account, saved.program
        );
        let saved = saved.clone();
        button(&self.theme, "resume-last", label, true)
            .on_click(
                cx.listener(move |this, _, window, cx| this.resume_last(saved.clone(), window, cx)),
            )
            .into_any_element()
    }

    /// Drop an exited leader's pane, so the room shows its Start control again.
    pub(super) fn close_leader(&mut self, room: &Path, cx: &mut Context<Self>) {
        if !self.switching.contains_key(room)
            && self.leaders.get(room).is_some_and(|pane| !pane.live())
        {
            if let Some(pane) = self.leaders.remove(room) {
                self.revoke_and_remove_wake_async(room, pane.wake_generation, cx);
            }
            cx.notify();
        }
    }

    /// Apply a theme change to every terminal.
    pub(super) fn retheme_terminals(&mut self, cx: &mut Context<Self>) {
        if self.leaders.is_empty() {
            return;
        }
        let config = terminal_config(&self.theme, self.auto.knobs(), cx);
        for pane in self.leaders.values() {
            let config = config.clone();
            pane.view.update(cx, |view, cx| view.set_config(config, cx));
        }
    }

    /// The window asks whether it may close. With running jobs, ask what happens to them (they
    /// win over the leader question, which their dialog covers); with running leaders, ask too.
    /// A running model test comes first: its own window asks.
    pub fn should_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.model_test_holds_close(cx) {
            return false;
        }
        if matches!(
            self.closing,
            Closing::Ending | Closing::AskingJobs | Closing::CancellingJobs
        ) || self.ask_about_jobs(window, cx)
        {
            return false;
        }
        if self.live_count() == 0 {
            return true;
        }
        self.closing = Closing::Asking;
        cx.notify();
        false
    }

    /// The user confirmed: end every leader's processes off the UI thread, then close.
    pub(super) fn end_and_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.closing = Closing::Ending;
        cx.notify();
        let leaders = self.live_leaders();
        let to_revoke: Vec<(PathBuf, Option<u64>)> = self
            .leaders
            .iter_mut()
            .map(|(room, pane)| (room.clone(), pane.wake_generation.take()))
            .collect();
        let wake = self.wake.clone();
        let grace = ms(self.settings.leader.end_grace_ms);
        cx.spawn_in(window, async move |this, cx| {
            let left = cx
                .background_executor()
                .spawn(async move {
                    let left = leader::end_all(&leaders, grace);
                    wake.revoke_all(&to_revoke);
                    left
                })
                .await;
            if !left.is_empty() {
                eprintln!("leader processes still running after the close: {left:?}");
            }
            let _ = this.update_in(cx, |this, window, _| {
                this.leaders.clear();
                window.remove_window();
            });
        })
        .detach();
    }

    /// Last resort when the app quits another way (`--exit-after-ms`, a platform quit): end the
    /// leaders that still run, with a short grace (`terminal.quit_grace_ms`).
    pub(super) fn end_leaders_now(&mut self) {
        let leaders = self.live_leaders();
        let to_revoke: Vec<(PathBuf, Option<u64>)> = self
            .leaders
            .iter_mut()
            .map(|(room, pane)| (room.clone(), pane.wake_generation.take()))
            .collect();
        if !leaders.is_empty() {
            let left = roomia_term::reap::end(&leaders, ms(self.settings.terminal.quit_grace_ms));
            if !left.is_empty() {
                eprintln!("leader processes still running at quit: {left:?}");
            }
        }
        self.wake.revoke_all(&to_revoke);
        self.leaders.clear();
    }

    /// The pane body for a room with a terminal: the terminal, and an exit bar once it ended.
    pub(super) fn terminal_body(
        &self,
        room: &Path,
        last_session: Option<&LastSession>,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let pane = self.leaders.get(room)?;
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let restart_error = self
            .start_error
            .as_ref()
            .filter(|(failed, _)| failed == room)
            .map(|(_, error)| error.clone());
        let exit_bar = pane.exit.as_ref().map(|exit| {
            let restart_room = room.to_owned();
            let close_room = room.to_owned();
            div()
                .flex_none()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(s.pad_small))
                .px(px(s.pad))
                .py(px(s.small))
                .border_t_1()
                .border_color(hsla(c.line))
                .bg(hsla(c.card_base))
                .text_size(px(s.text_label))
                .child(
                    div()
                        .flex_1()
                        .text_color(hsla(if matches!(exit, Exit::Code(0)) {
                            c.muted
                        } else {
                            c.bad
                        }))
                        .child(words::leader_exited(&exit_text(exit), &pane.launch.account))
                        .when_some(restart_error.clone(), |el, error| {
                            el.child(div().text_color(hsla(c.bad)).child(error))
                        }),
                )
                .when_some(
                    last_session.filter(|_| !self.switching.contains_key(room)),
                    |el, saved| el.child(self.resume_last_button(saved, cx)),
                )
                .when(!self.switching.contains_key(room), |el| {
                    el.child(
                        button(
                            theme,
                            "leader-restart",
                            words::start_again(),
                            last_session.is_none(),
                        )
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.restart_leader(&restart_room, window, cx)
                            },
                        )),
                    )
                    .child(
                        button(theme, "leader-close", words::close(), false).on_click(
                            cx.listener(move |this, _, _, cx| this.close_leader(&close_room, cx)),
                        ),
                    )
                })
        });
        Some(
            div()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .flex()
                .flex_col()
                .children(self.leader_chat_fallback_line(room))
                .when(
                    !self.shows_leader_chat(room) || !self.leader_chats.has_error(room),
                    |el| el.children(self.leader_message_line(pane)),
                )
                .child(self.leader_chat_body(room, cx).unwrap_or_else(|| {
                    // The padding is outside the view, so the grid is sized to what is left and
                    // nothing covers a cell. A click in the padding focuses the terminal too.
                    let focus = pane.view.read(cx).focus_handle(cx);
                    div()
                        .flex_1()
                        .min_w_0()
                        .min_h_0()
                        .m(px(s.pad_small))
                        .p(px(s.pad))
                        .rounded(px(theme.radii.card))
                        .border_1()
                        .border_color(hsla(c.line))
                        .track_focus(&focus)
                        .in_focus(|style| style.border_color(hsla(c.accent_2)))
                        .overflow_hidden()
                        .bg(hsla(theme.terminal.background))
                        .child(pane.view.clone())
                        .into_any_element()
                }))
                .when_some(restart_error.filter(|_| pane.live()), |el, error| {
                    el.child(
                        div()
                            .px(px(s.pad))
                            .text_size(px(s.text_label))
                            .text_color(hsla(c.bad))
                            .child(error),
                    )
                })
                .children(exit_bar)
                .into_any_element(),
        )
    }

    /// Where the terminal goes for a room without one: the Start control, or why there is none.
    pub(super) fn start_control(
        &self,
        details: &RoomDetails,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        let c = &theme.colors;
        let s = &theme.sizes;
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
                    .child(words::title()),
            );
        // Why the room's own leader is not among the choices, when it is not.
        let leader_note = match &details.leader {
            Leader::Configured { .. } => None,
            Leader::None => Some((words::no_leader_set().to_owned(), c.faint)),
            Leader::Problem(problem) => Some((words::leader_setting_problem(problem), c.bad)),
        };
        let choices = &details.lead_choices;
        let resume = details.last_session.as_ref();
        if choices.is_empty() {
            if let Some(saved) = resume {
                body = body.child(div().child(self.resume_last_button(saved, cx)));
            }
            body = body.child(words::no_account_found());
        } else {
            let example = Launch {
                roomia: "roomia".into(),
                room: details.room.clone(),
                workspace: details.workspace.clone(),
                account: "ACCOUNT".into(),
                args: Vec::new(),
            }
            .display();
            let groups = by_program(choices);
            body = body
                .child(words::no_leader_running(&self.short(&details.workspace)))
                .child(
                    div()
                        .font(self.fonts.mono.clone())
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.text))
                        .overflow_hidden()
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .child(example),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .items_start()
                        .gap(px(s.pad_small))
                        .when_some(resume, |row, saved| {
                            row.child(self.resume_last_button(saved, cx))
                        })
                        .children(groups.into_iter().enumerate().map(|(ix, group)| {
                            let details = details.clone();
                            // The room's leader is the first choice, so it is the default here.
                            let choice = cx
                                .try_global::<StartAccounts>()
                                .and_then(|picked| {
                                    let key = (details.room.clone(), group[0].program.clone());
                                    picked.0.get(&key)
                                })
                                .and_then(|account| {
                                    group.iter().find(|choice| choice.account == *account)
                                })
                                .unwrap_or(&group[0]);
                            let choice = (*choice).clone();
                            let account = (group.len() > 1).then(|| {
                                self.account_chooser(&details.room, ix, &group, &choice, cx)
                            });
                            let label: SharedString = if choice.configured {
                                words::start_room_leader(&choice.program)
                            } else {
                                words::start_account(&choice.program)
                            }
                            .into();
                            let start = button(
                                &theme,
                                gpui::ElementId::NamedInteger("start".into(), ix as u64),
                                label,
                                choice.configured && resume.is_none(),
                            )
                            .child(tint_dot(
                                &theme,
                                theme.tint(&choice.program),
                                true,
                            ));
                            let pick = self.lead_pick(&details.room, &choice.account);
                            let model = LeadPick::takes_model(&choice.program)
                                .then(|| self.lead_chooser(&details.room, ix, &choice, false, cx));
                            let effort =
                                LeadPick::takes_effort(&choice.program, pick.model.as_deref())
                                    .then(|| {
                                        self.lead_chooser(&details.room, ix, &choice, true, cx)
                                    });
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap(px(s.tiny))
                                .child(start.on_click(cx.listener(move |this, _, window, cx| {
                                    let args = this
                                        .lead_pick(&details.room, &choice.account)
                                        .add_to(&choice.program, Vec::new());
                                    this.start_leader(
                                        &details.room,
                                        &details.workspace,
                                        &choice,
                                        args,
                                        window,
                                        cx,
                                    )
                                })))
                                .children(account)
                                .children(model)
                                .children(effort)
                        })),
                )
                .child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.faint))
                        .child(words::started_elsewhere_note()),
                );
        }
        body = body.when_some(leader_note, |el, (text, color)| {
            el.child(
                div()
                    .text_size(px(s.text_small))
                    .text_color(hsla(color))
                    .child(text),
            )
        });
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

    fn lead_pick(&self, room: &Path, account: &str) -> LeadPick {
        self.lead_picks
            .get(room)
            .and_then(|accounts| accounts.get(account))
            .cloned()
            .unwrap_or_default()
    }

    /// Reads the account's cached model list off the UI thread.
    fn read_lead_catalog(&mut self, account: String, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let name = account.clone();
            let catalog = cx
                .background_executor()
                .spawn(async move { settings_models::cached_catalog(&name) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.lead_catalogs.insert(account, catalog);
                cx.notify();
            });
        })
        .detach();
    }

    /// Keeps `value` (`None`: the CLI's default) as the room's pick for `account`.
    fn choose_for_lead(
        &mut self,
        room: &Path,
        account: &str,
        effort: bool,
        value: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let mut pick = self.lead_pick(room, account);
        if effort {
            pick.effort = value;
        } else {
            pick.model = value;
        }
        self.lead_picks
            .entry(room.to_owned())
            .or_default()
            .insert(account.to_owned(), pick.clone());
        let (room, account) = (room.to_owned(), account.to_owned());
        cx.background_executor()
            .spawn(async move {
                if let Err(error) = settings::remember_lead_pick(&room, &account, &pick) {
                    eprintln!("Could not remember the leader's model and effort: {error}");
                }
            })
            .detach();
        self.close_dropdown(cx);
        cx.notify();
    }

    /// The account button of a CLI with more than one account, with its list while open.
    fn account_chooser(
        &self,
        room: &Path,
        ix: usize,
        group: &[&StartChoice],
        current: &StartChoice,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let card = account_card(ix);
        let toggle = button(
            theme,
            gpui::ElementId::NamedInteger("lead-account".into(), ix as u64),
            SharedString::from(words::account_choice(&current.account)),
            false,
        )
        .child("▾")
        .on_click(cx.listener(move |this, _, window, cx| {
            this.toggle_dropdown(card, true, window, cx);
        }));
        let mut control = div().relative().child(toggle);
        if self.dropdown.open() == Some(card) {
            let rows = group.iter().enumerate().map(|(row, choice)| {
                let selected = choice.account == current.account;
                let key = (room.to_owned(), choice.program.clone());
                let account = choice.account.clone();
                div()
                    .id(gpui::ElementId::NamedInteger(
                        "lead-choice".into(),
                        row as u64,
                    ))
                    .px(px(s.pad_small))
                    .py(px(s.tiny))
                    .cursor_pointer()
                    .text_size(px(s.text_label))
                    .text_color(hsla(if selected { c.accent_2 } else { c.text }))
                    .hover(|style| style.bg(hsla(c.hover)))
                    .child(choice.account.clone())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.default_global::<StartAccounts>()
                            .0
                            .insert(key.clone(), account.clone());
                        this.close_dropdown(cx);
                        cx.notify();
                    }))
            });
            let list = menu_card(theme, "lead-choice-menu")
                .right_auto()
                .min_w_full()
                .whitespace_nowrap()
                .children(rows);
            // Deferred so the list is above the window's click-away backdrop.
            control = control.child(deferred(list).with_priority(1));
        }
        control.into_any_element()
    }

    /// The model (or effort) button next to a Start button, with its list while open.
    fn lead_chooser(
        &self,
        room: &Path,
        ix: usize,
        choice: &StartChoice,
        effort: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let (card, name) = if effort {
            (TopCard::LeadEffort(ix), "lead-effort")
        } else {
            (model_card(ix), "lead-model")
        };
        let pick = self.lead_pick(room, &choice.account);
        let current = if effort { pick.effort } else { pick.model };
        let shown = match &current {
            None => words::cli_default().to_owned(),
            Some(id) if effort => id.clone(),
            Some(id) => display_name(id),
        };
        let label = if effort {
            words::effort_choice(&shown)
        } else {
            words::model_choice(&shown)
        };
        let account = choice.account.clone();
        let toggle = button(
            theme,
            gpui::ElementId::NamedInteger(name.into(), ix as u64),
            SharedString::from(label),
            false,
        )
        .child("▾")
        .on_click(cx.listener(move |this, _, window, cx| {
            this.toggle_dropdown(card, true, window, cx);
            if this.dropdown.open() == Some(card) {
                this.read_lead_catalog(account.clone(), cx);
            }
        }));
        let mut control = div().relative().child(toggle);
        if self.dropdown.open() == Some(card) {
            let catalog = self.lead_catalogs.get(&choice.account);
            let listed: Vec<(Option<String>, String)> = catalog
                .into_iter()
                .flat_map(|catalog| {
                    if effort {
                        catalog
                            .efforts
                            .iter()
                            .map(|id| (Some(id.clone()), id.clone()))
                            .collect::<Vec<_>>()
                    } else {
                        catalog
                            .models
                            .iter()
                            .map(|entry| (Some(entry.id.clone()), entry.label.clone()))
                            .collect()
                    }
                })
                .collect();
            let note = match catalog {
                None => Some(settings_models::text::loading()),
                Some(catalog) if !effort && catalog.models.is_empty() => {
                    Some(settings_models::text::no_models())
                }
                Some(_) => None,
            };
            let rows = std::iter::once((None, words::cli_default().to_owned()))
                .chain(listed)
                .enumerate()
                .map(|(row, (value, label))| {
                    let selected = value == current;
                    let room = room.to_owned();
                    let account = choice.account.clone();
                    div()
                        .id(gpui::ElementId::NamedInteger(
                            "lead-choice".into(),
                            row as u64,
                        ))
                        .px(px(s.pad_small))
                        .py(px(s.tiny))
                        .cursor_pointer()
                        .text_size(px(s.text_label))
                        .text_color(hsla(if selected { c.accent_2 } else { c.text }))
                        .hover(|style| style.bg(hsla(c.hover)))
                        .child(label)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.choose_for_lead(&room, &account, effort, value.clone(), cx)
                        }))
                });
            let list = menu_card(theme, "lead-choice-menu")
                .right_auto()
                .min_w_full()
                .whitespace_nowrap()
                .children(rows)
                .children(note.map(|note| {
                    div()
                        .px(px(s.pad_small))
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.faint))
                        .child(note)
                }));
            // Deferred so the list is above the window's click-away backdrop.
            control = control.child(deferred(list).with_priority(1));
        }
        control.into_any_element()
    }

    /// The close confirmation, drawn over the window.
    pub(super) fn closing_overlay(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        match self.closing {
            Closing::Open => return None,
            Closing::AskingJobs | Closing::CancellingJobs => return self.jobs_closing_overlay(cx),
            // Nothing to show while the window goes away with no leader to end.
            Closing::Ending if self.live_count() == 0 => return None,
            _ => {}
        }
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let mut rooms: Vec<(String, String)> = self
            .leaders
            .iter()
            .filter(|(_, pane)| pane.live())
            .map(|(room, pane)| (self.room_name(room), pane.launch.account.clone()))
            .collect();
        rooms.sort();
        let count = rooms.len();
        let ending = self.closing == Closing::Ending;
        let title = if ending {
            words::closing_ending().to_owned()
        } else if count == 1 {
            words::closing_one().to_owned()
        } else {
            words::closing_many(count)
        };
        let card = modal_card(theme, s.sidebar_width * 1.8)
            .child(modal_title(theme, title))
            .child(words::closing_prompt())
            .children(rooms.into_iter().map(|(room, account)| {
                div()
                    .font(self.fonts.mono.clone())
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.text))
                    .child(format!("{room}: {account}"))
            }))
            .when(!ending, |el| {
                el.child(
                    div()
                        .pt(px(s.small))
                        .flex()
                        .justify_end()
                        .gap(px(s.pad_small))
                        .child(
                            button(theme, "close-cancel", words::closing_cancel(), false).on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.closing = Closing::Open;
                                    cx.notify();
                                }),
                            ),
                        )
                        .child(
                            button(theme, "close-confirm", words::closing_confirm(), true)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.end_and_close(window, cx)
                                })),
                        ),
                )
            });
        Some(
            modal_backdrop(theme, "closing")
                // Keep clicks and scrolls from reaching the window under the dialog.
                .occlude()
                .child(card)
                .into_any_element(),
        )
    }

    /// The room's name as the sidebar shows it.
    pub(super) fn room_name(&self, room: &Path) -> String {
        self.shell
            .list
            .position(room)
            .map(|ix| self.shell.list.rows[ix].name.clone())
            .unwrap_or_else(|| self.short(room))
    }

    /// Whether the room has a terminal here, and whether its leader still runs.
    pub(super) fn leader_state(&self, room: &Path) -> Option<bool> {
        self.leaders.get(room).map(LeaderPane::live)
    }

    /// Focus the selected room's terminal, if it has one and the Leader tab shows it.
    pub(super) fn focus_selected_terminal(&self, window: &mut Window, cx: &mut App) {
        if let Some(pane) = self
            .shell
            .selected()
            .filter(|_| self.shown_tab().on_show().focus_terminal)
            .and_then(|room| self.leaders.get(room))
        {
            pane.view.read(cx).focus_handle(cx).focus(window, cx);
        } else {
            // Keys must not reach a terminal that is no longer shown.
            window.blur(cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::hardware::{Preset, presets};

    fn knobs(preset: Preset) -> Knobs {
        presets().into_iter().find(|(p, _)| *p == preset).unwrap().1
    }

    #[test]
    fn the_terminal_redraw_cap_is_per_level_and_ignores_the_graph_rate() {
        assert_eq!(redraws_per_second(&knobs(Preset::Light)), REDRAWS_LIGHT);
        assert_eq!(redraws_per_second(&knobs(Preset::Medium)), REDRAWS_MEDIUM);
        assert_eq!(redraws_per_second(&knobs(Preset::High)), REDRAWS_UNCAPPED);
        assert_eq!(redraws_per_second(&knobs(Preset::Max)), REDRAWS_UNCAPPED);
        assert_eq!((REDRAWS_LIGHT, REDRAWS_MEDIUM), (30, 60));
        let mut pinned = knobs(Preset::High);
        pinned.graph_sim_ticks_per_second = 5;
        assert_eq!(
            term_settings(&pinned, CursorShape::Beam).max_redraws_per_second,
            0
        );
    }
}
