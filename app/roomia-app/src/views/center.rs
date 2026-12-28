//! The Leader tab: the dotted canvas with the operations cards around the leader region. The
//! region holds the open rooms: each shows its leader terminal or the room's state and Start
//! control (`terminal.rs`).

use std::{
    cell::Cell,
    collections::HashMap,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use gpui::{
    Animation, AnimationExt, AnyElement, BoxShadow, Context, Div, DragMoveEvent, ElementId,
    FocusHandle, FontWeight, IntoElement, KeyDownEvent, MouseButton, ParentElement, Pixels, Render,
    SharedString, Styled, WeakEntity, Window, canvas, deferred, div, ease_in_out, fill, point,
    prelude::*, pulsating_between, px, relative, size,
};

mod chat_preview;

use roomia_core::{cost_summary::tokens, leader_usage::TokenTotals, models::display_name};

use super::{
    MOTION_FRAME, RoomiaApp, Tab, marquee,
    widgets::{
        Icon, agent_icon as draw_agent_icon, button, card, card_head, chair_glyph, hsla, icon,
        note, pill, strip_card, tint_dot, wrapped_tip,
    },
};
use crate::{
    state::{
        Details, DetailsChange,
        agent_icon::{self, ChairGlyph},
        chair_x,
        dropdown::{MenuRow, TopCard, merge_rows},
        icon_style,
        job_read::JobCommand,
        jobs::{duration, state_colors},
        leader::{self, SwitchEvent, SwitchPhase},
        leader_status::{LeaderStatus, Level, Usage},
        merge::{DiffKind, diff_spans},
        panes::{self, Layout, Split},
        plan_label,
        room::{Chair, JobLine, JobState, Leader, RoomDetails, chair_job_text, clock},
        settings::ms,
    },
    theme::{Color, Theme},
};

mod words {
    use roomia_core::leaders::{WakeClass, wake_class};
    use roomia_i18n::t;

    use crate::state::wake::DeliveryStage;

    pub fn remove_from_layout() -> &'static str {
        t("center.remove_from_layout", "Remove from layout")
    }
    pub fn end_session() -> &'static str {
        t("center.end_session", "End session")
    }
    pub fn one_chair_working() -> &'static str {
        t("center.one_chair_working", "1 chair is working")
    }
    pub fn chairs_working(count: usize) -> String {
        t("center.chairs_working", "{count} chairs are working")
            .replace("{count}", &count.to_string())
    }
    pub fn end_session_warning(chairs: &str) -> String {
        t(
            "center.end_session_warning",
            "{chairs}. Ending the session can interrupt inline jobs. Detached jobs keep running.",
        )
        .replace("{chairs}", chairs)
    }
    pub fn chairs_meta(name: &str, total: usize, busy: usize) -> String {
        t(
            "center.chairs_meta",
            "{name} · {total} chairs · {busy} working",
        )
        .replace("{name}", name)
        .replace("{total}", &total.to_string())
        .replace("{busy}", &busy.to_string())
    }
    pub fn chairs_in_gate(count: usize) -> String {
        t("center.chairs_in_gate", ", {count} in gate").replace("{count}", &count.to_string())
    }
    pub fn chairs_waiting_review(count: usize) -> String {
        t(
            "center.chairs_waiting_review",
            "{count} waiting for leader review",
        )
        .replace("{count}", &count.to_string())
    }
    pub fn chairs_testing(count: usize) -> String {
        t("center.chairs_testing", "{count} testing").replace("{count}", &count.to_string())
    }
    pub fn gate_testing(job_id: &str, minutes: i64) -> String {
        t("center.gate_testing", "gate: {job_id} testing {minutes}m")
            .replace("{job_id}", job_id)
            .replace("{minutes}", &minutes.to_string())
    }
    pub fn gate_blocked(job_id: &str) -> String {
        t("center.gate_blocked", "blocked: {job_id}").replace("{job_id}", job_id)
    }
    pub fn drop_open_room() -> &'static str {
        t("center.drop_open_room", "Open room")
    }
    pub fn drop_split_left() -> &'static str {
        t("center.drop_split_left", "Split left")
    }
    pub fn drop_split_right() -> &'static str {
        t("center.drop_split_right", "Split right")
    }
    pub fn drop_above() -> &'static str {
        t("center.drop_above", "Above")
    }
    pub fn drop_below() -> &'static str {
        t("center.drop_below", "Below")
    }
    pub fn leader_process_unknown() -> &'static str {
        t(
            "center.leader_process_unknown",
            "The leader’s terminal process is unknown.",
        )
    }
    pub fn restore_pane(name: &str) -> String {
        t("center.restore_pane", "Restore {name}").replace("{name}", name)
    }
    pub fn restore_pane_full(name: &str) -> String {
        t(
            "center.restore_pane_full",
            "Close or minimize a pane to restore {name}",
        )
        .replace("{name}", name)
    }
    pub fn merge_queue() -> &'static str {
        t("center.merge_queue", "Merge queue")
    }
    pub fn switch_leader() -> &'static str {
        t("center.switch_leader", "Switch leader")
    }
    pub fn no_room_selected() -> &'static str {
        t("center.no_room_selected", "No room selected")
    }
    pub fn no_room_hint() -> &'static str {
        t(
            "center.no_room_hint",
            "Click a room in the sidebar to see it here.",
        )
    }
    pub fn no_leader_set() -> &'static str {
        t("center.no_leader_set", "no leader set")
    }
    pub fn leader_unreadable() -> &'static str {
        t("center.leader_unreadable", "leader setting unreadable")
    }
    pub fn busy_pill(count: usize) -> String {
        t("center.busy_pill", "{count} busy").replace("{count}", &count.to_string())
    }
    pub fn leader_running_elsewhere() -> &'static str {
        t(
            "center.leader_running_elsewhere",
            "leader running elsewhere",
        )
    }
    pub fn idle_mail() -> &'static str {
        t("center.idle_mail", "idle, unread mail")
    }
    pub fn idle_mail_tip() -> &'static str {
        t(
            "center.idle_mail_tip",
            "The leader’s terminal is quiet and its mail is unread. Type in the terminal to ask it to read the mail.",
        )
    }
    pub fn wake_pending() -> &'static str {
        t("center.wake_pending", "wake pending")
    }
    pub fn wake_failed() -> &'static str {
        t("center.wake_failed", "wake failed")
    }
    pub fn wake_unavailable() -> &'static str {
        t("center.wake_unavailable", "wake unavailable")
    }
    pub fn wake_failed_tip(reason: &str) -> String {
        t(
            "center.wake_failed_tip",
            "Mail is waiting and the leader could not be woken: {reason}",
        )
        .replace("{reason}", reason)
    }
    /// Tooltip of the leader's status line: how this leader is woken and how far the newest
    /// wake got. Only Codex and OpenCode wakes are sent, and so tracked, by the app.
    pub fn wake_tip(program: &str, unavailable: bool, delivery: Option<DeliveryStage>) -> String {
        let (mechanism, tracked) = match (program, wake_class(program)) {
            _ if unavailable => (t("center.wake_via_none", "none"), false),
            ("codex", _) => (t("center.wake_via_codex", "codex queue"), true),
            ("opencode", _) => (t("center.wake_via_opencode", "OpenCode server"), true),
            ("claude", _) => (
                t("center.wake_via_claude", "Claude Code job channel, if enabled"),
                false,
            ),
            (_, WakeClass::Recurring) => (
                t("center.wake_via_shell", "the leader’s background mail wait"),
                false,
            ),
            (_, WakeClass::CompletionBased) => (
                t("center.wake_via_subagent", "the leader’s background subagent"),
                false,
            ),
            _ => (t("center.wake_via_none", "none"), false),
        };
        if !tracked {
            return t(
                "center.wake_tip_untracked",
                "Wake: {mechanism}. The app does not track its delivery.",
            )
            .replace("{mechanism}", mechanism);
        }
        let state = match delivery {
            None => t("center.wake_delivery_none", "nothing sent yet"),
            Some(DeliveryStage::Queued) => t("center.wake_delivery_queued", "queued, not sent"),
            Some(DeliveryStage::Requested) => {
                t("center.wake_delivery_requested", "requested, not confirmed")
            }
            Some(DeliveryStage::Confirmed) => t("center.wake_delivery_confirmed", "confirmed"),
            Some(DeliveryStage::Consumed) => t("center.wake_delivery_consumed", "consumed"),
            Some(DeliveryStage::Failed) => t("center.wake_delivery_failed", "failed"),
        };
        t("center.wake_tip", "Wake: {mechanism}. Last delivery: {state}.")
            .replace("{mechanism}", mechanism)
            .replace("{state}", state)
    }
    pub fn leader_exit(exit: &str) -> String {
        t("center.leader_exit", "leader {exit}").replace("{exit}", exit)
    }
    pub fn no_live_jobs() -> &'static str {
        t("center.no_live_jobs", "no live jobs")
    }
    pub fn minimize_pane() -> &'static str {
        t("center.minimize_pane", "Minimize pane")
    }
    pub fn close_pane() -> &'static str {
        t("center.close_pane", "Close pane")
    }
    pub fn last_pane_stays_open() -> &'static str {
        t("center.last_pane_stays_open", "The last pane stays open")
    }
    pub fn reading_room() -> &'static str {
        t("center.reading_room", "Reading the room...")
    }
    pub fn room_unreadable() -> &'static str {
        t("center.room_unreadable", "Could not read the room:")
    }
    pub fn restart_if_updated() -> &'static str {
        t(
            "center.restart_if_updated",
            "If Roomia was just updated, restart the app.",
        )
    }
    pub fn ending_session() -> &'static str {
        t("center.ending_session", "Ending session…")
    }
    pub fn handoff_timed_out() -> &'static str {
        t("center.handoff_timed_out", "No handoff yet")
    }
    pub fn switching_leader() -> &'static str {
        t("center.switching_leader", "Switching leader...")
    }
    pub fn switch_leader_failed() -> &'static str {
        t("center.switch_leader_failed", "Could not switch leader")
    }
    pub fn waiting_handoff(account: &str) -> String {
        t(
            "center.waiting_handoff",
            "Waiting for {account}'s handoff...",
        )
        .replace("{account}", account)
    }
    pub fn cancel() -> &'static str {
        t("center.cancel", "Cancel")
    }
    pub fn switch_now() -> &'static str {
        t("center.switch_now", "Switch now")
    }
    pub fn switch_leader_of(name: &str) -> String {
        t("center.switch_leader_of", "Switch leader of {name}").replace("{name}", name)
    }
    pub fn provider_default() -> &'static str {
        t("center.provider_default", "provider default")
    }
    pub fn current_leader() -> &'static str {
        t("center.current_leader", "current")
    }
    pub fn switch_leader_help() -> &'static str {
        t(
            "center.switch_leader_help",
            "The current leader writes the handoff, then the new leader starts with it already read.",
        )
    }
    pub fn leader_configured(account: &str, program: &str) -> String {
        t(
            "center.leader_configured",
            "{account} ({program}), from the room settings",
        )
        .replace("{account}", account)
        .replace("{program}", program)
    }
    pub fn leader_none_settings() -> &'static str {
        t(
            "center.leader_none_settings",
            "none set in the room settings",
        )
    }
    pub fn leader_problem(problem: &str) -> String {
        t("center.leader_problem", "unreadable: {problem}").replace("{problem}", problem)
    }
    pub fn not_read() -> &'static str {
        t("center.not_read", "Not read")
    }
    pub fn fact_workspace() -> &'static str {
        t("center.fact_workspace", "Workspace")
    }
    pub fn fact_room_folder() -> &'static str {
        t("center.fact_room_folder", "Room folder")
    }
    pub fn fact_leader() -> &'static str {
        t("center.fact_leader", "Leader")
    }
    pub fn fact_profile() -> &'static str {
        t("center.fact_profile", "Profile")
    }
    pub fn none() -> &'static str {
        t("center.none", "none")
    }
    pub fn fact_trusted() -> &'static str {
        t("center.fact_trusted", "Trusted")
    }
    pub fn yes() -> &'static str {
        t("center.yes", "yes")
    }
    pub fn no() -> &'static str {
        t("center.no", "no")
    }
    pub fn fact_chairs() -> &'static str {
        t("center.fact_chairs", "Chairs")
    }
    pub fn fact_leader_session() -> &'static str {
        t("center.fact_leader_session", "Leader session")
    }
    pub fn fact_leader_today() -> &'static str {
        t("center.fact_leader_today", "Active today")
    }
    pub fn fact_leader_week() -> &'static str {
        t("center.fact_leader_week", "Active 7 days")
    }
    pub fn leader_tokens(input: &str, cached: &str, output: &str) -> String {
        t(
            "center.leader_tokens",
            "{input} in · {cached} cached · {output} out",
        )
        .replace("{input}", input)
        .replace("{cached}", cached)
        .replace("{output}", output)
    }
    pub fn chairs_busy_of_total(busy: usize, total: usize) -> String {
        t("center.chairs_busy_of_total", "{busy} of {total} busy")
            .replace("{busy}", &busy.to_string())
            .replace("{total}", &total.to_string())
    }
    pub fn no_unfinished_jobs() -> &'static str {
        t("center.no_unfinished_jobs", "No unfinished jobs.")
    }
    pub fn unfinished_jobs(count: usize) -> String {
        t("center.unfinished_jobs", "Unfinished jobs ({count})")
            .replace("{count}", &count.to_string())
    }
    pub fn unread_suffix(count: usize) -> String {
        t("center.unread_suffix", " · {count} unread").replace("{count}", &count.to_string())
    }
    pub fn no_chairs_configured() -> &'static str {
        t(
            "center.no_chairs_configured",
            "This room has no chairs configured.",
        )
    }
    pub fn select_room_chairs() -> &'static str {
        t(
            "center.select_room_chairs",
            "Select a room to see its chairs.",
        )
    }
    pub fn chair_number(number: usize) -> String {
        t("center.chair_number", "chair {number}").replace("{number}", &number.to_string())
    }
    pub fn chair_free() -> &'static str {
        t("center.chair_free", "free")
    }
    pub fn freeing_chair() -> &'static str {
        t("center.freeing_chair", "freeing the chair…")
    }
    pub fn cancelling() -> &'static str {
        t("center.cancelling", "cancelling…")
    }
    pub fn cancel_job_tip() -> &'static str {
        t("center.cancel_job_tip", "Cancel this job")
    }
    pub fn clear_chair_tip() -> &'static str {
        t("center.clear_chair_tip", "Clear this result from the chair")
    }
    pub fn cancel_job_question() -> &'static str {
        t("center.cancel_job_question", "Cancel this job?")
    }
    pub fn cancel_job_button() -> &'static str {
        t("center.cancel_job_button", "Cancel job")
    }
    pub fn keep_job_button() -> &'static str {
        t("center.keep_job_button", "Keep")
    }
    pub fn waiting_for_data() -> &'static str {
        t("center.waiting_for_data", "waiting for data")
    }
}

pub(super) struct Center {
    layout: Option<Layout>,
    prefer_saved_focus: bool,
    layout_path: Option<PathBuf>,
    save: Arc<Mutex<LayoutSave>>,
    details: HashMap<PathBuf, Details>,
    busy_elsewhere: Vec<BusyChair>,
    focus: FocusHandle,
    divider_origin: Rc<Cell<Pixels>>,
    room_drag_preview: Option<WeakEntity<RoomPaneDrag>>,
    close_prompt: Option<PaneClosePrompt>,
}

struct PaneClosePrompt {
    room: PathBuf,
    choices: [&'static str; 2],
    ending: bool,
    error: Option<String>,
}

fn pane_close_choices(has_session: bool) -> Option<[&'static str; 2]> {
    has_session.then_some([words::remove_from_layout(), words::end_session()])
}

fn pane_close_warning(busy: usize) -> Option<String> {
    let chairs = match busy {
        0 => return None,
        1 => words::one_chair_working().to_owned(),
        _ => words::chairs_working(busy),
    };
    Some(words::end_session_warning(&chairs))
}

/// The Chairs card title. Every held chair counts as working, and those in the check gate are
/// named: `sala · 4 chairs · 2 working (1 waiting for leader review, 1 testing)`.
fn chairs_meta(
    name: &str,
    chairs_total: usize,
    chairs_busy: usize,
    testing: usize,
    review: usize,
    gate: usize,
) -> String {
    let mut meta = words::chairs_meta(name, chairs_total, chairs_busy);
    if gate > 0 {
        meta.push_str(&words::chairs_in_gate(gate));
    }
    let mut phases = Vec::new();
    if review > 0 {
        phases.push(words::chairs_waiting_review(review));
    }
    if testing > 0 {
        phases.push(words::chairs_testing(testing));
    }
    if phases.is_empty() {
        return meta;
    }
    format!("{meta} ({})", phases.join(", "))
}

#[derive(Default)]
struct LayoutSave {
    pending: Option<Layout>,
    writing: bool,
}

#[derive(PartialEq, Eq)]
struct BusyChair {
    room: PathBuf,
    job_id: String,
    number: usize,
    agent: String,
}

/// A chair-less row of the Chairs card; the job id stays so the row can open the job's chat.
#[derive(Debug, Clone, PartialEq, Eq)]
enum GateRow {
    Testing { job_id: String, minutes: i64 },
    Blocked { job_id: String },
}

impl GateRow {
    fn job_id(&self) -> &str {
        match self {
            Self::Testing { job_id, .. } | Self::Blocked { job_id } => job_id,
        }
    }

    fn text(&self) -> String {
        match self {
            Self::Testing { job_id, minutes } => words::gate_testing(job_id, *minutes),
            Self::Blocked { job_id } => words::gate_blocked(job_id),
        }
    }
}

impl Center {
    pub(super) fn new(prefer_saved_focus: bool, cx: &mut Context<RoomiaApp>) -> Self {
        let layout_path = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| {
                std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state"))
            })
            .map(|state| state.join("roomia/layout.toml"));
        Self {
            layout: layout_path.as_deref().and_then(panes::load),
            prefer_saved_focus,
            layout_path,
            save: Arc::default(),
            details: HashMap::new(),
            busy_elsewhere: Vec::new(),
            focus: cx.focus_handle(),
            divider_origin: Rc::new(Cell::new(px(0.0))),
            room_drag_preview: None,
            close_prompt: None,
        }
    }

    fn commit(&mut self, layout: Layout, cx: &gpui::App) -> bool {
        if self.layout.as_ref() == Some(&layout) {
            return false;
        }
        self.details
            .retain(|room, _| layout.panes.iter().any(|pane| &pane.room == room));
        if layout.panes.is_empty() {
            self.busy_elsewhere.clear();
        }
        if self.close_prompt.as_ref().is_some_and(|prompt| {
            layout.panes.len() < 2 || !layout.panes.iter().any(|pane| pane.room == prompt.room)
        }) {
            self.close_prompt = None;
        }
        self.save_layout(&layout, cx);
        self.layout = (!layout.panes.is_empty()).then_some(layout);
        true
    }

    fn save_layout(&self, layout: &Layout, cx: &gpui::App) {
        let Some(path) = self.layout_path.clone() else {
            return;
        };
        let mut save = self.save.lock().unwrap();
        save.pending = Some(layout.clone());
        if save.writing {
            return;
        }
        save.writing = true;
        drop(save);

        // Keep writes ordered and coalesce queued updates during a divider drag.
        let save = self.save.clone();
        cx.background_executor()
            .spawn(async move {
                loop {
                    let layout = {
                        let mut save = save.lock().unwrap();
                        let Some(layout) = save.pending.take() else {
                            save.writing = false;
                            break;
                        };
                        layout
                    };
                    if let Err(error) = panes::save(&path, &layout) {
                        eprintln!("could not save {}: {error}", path.display());
                    }
                }
            })
            .detach();
    }

    /// Whether the pane shows read details, which an unchanged room may keep.
    pub(super) fn has_details(&self, room: &Path) -> bool {
        matches!(self.details.get(room), Some(Details::Ready(_)))
    }

    /// The details last kept for a pane's room.
    pub(super) fn last_details(&self, room: &Path) -> Option<&Details> {
        self.details.get(room)
    }

    pub(super) fn set_details(
        &mut self,
        room: &Path,
        details: Result<RoomDetails, String>,
    ) -> DetailsChange {
        if !self
            .layout
            .as_ref()
            .is_some_and(|layout| layout.panes.iter().any(|pane| pane.room == room))
        {
            return DetailsChange::None;
        }
        let details = Details::after_read(self.details.get(room), details);
        let change = self
            .details
            .get(room)
            .map_or(DetailsChange::Changed, |old| old.change_from(&details));
        if change == DetailsChange::None {
            return change;
        }
        self.details.insert(room.to_owned(), details);
        change
    }
}

#[derive(Clone, Copy)]
enum DropEdge {
    Left,
    Right,
    Top,
    Bottom,
}

impl DropEdge {
    fn label(self, count: usize) -> &'static str {
        if count == 0 {
            return words::drop_open_room();
        }
        match self {
            Self::Left => words::drop_split_left(),
            Self::Right => words::drop_split_right(),
            Self::Top => words::drop_above(),
            Self::Bottom => words::drop_below(),
        }
    }

    fn placement(self, split: Split, count: usize) -> Option<(Split, usize)> {
        let (axis, index) = match self {
            Self::Left => (Split::Horizontal, 0),
            Self::Right => (Split::Horizontal, count),
            Self::Top => (Split::Vertical, 0),
            Self::Bottom => (Split::Vertical, count),
        };
        (count <= 1 || axis == split).then_some((axis, index))
    }
}

fn pixel_delta_to_ratio(delta: f32, extent: f32) -> f32 {
    if delta.is_finite() && extent.is_finite() && extent > 0.0 {
        delta / extent
    } else {
        0.0
    }
}

struct DividerDrag {
    index: usize,
    split: Split,
    rooms: [PathBuf; 2],
    initial_ratio: f32,
    origin: Rc<Cell<Pixels>>,
}

struct DividerPreview;

impl Render for DividerPreview {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

#[derive(Clone)]
pub(super) struct RoomPaneDrag {
    pub(super) room: PathBuf,
    pub(super) label: String,
}

impl Render for RoomPaneDrag {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(root) = window.root::<RoomiaApp>().flatten() else {
            return div().child(self.label.clone());
        };
        let app = root.read(cx);
        let theme = app.theme.clone();
        let font = app.fonts.ui.clone();
        let preview = cx.weak_entity();
        // GPUI owns the preview for the lifetime of the drag. It renders the preview
        // after the root, so register it for the next render.
        if app.center.room_drag_preview.as_ref() != Some(&preview) {
            window.defer(cx, move |_, cx| {
                root.update(cx, |app, cx| {
                    app.center.room_drag_preview = Some(preview);
                    cx.notify();
                });
            });
        }
        div()
            .px(px(theme.sizes.pad_small * 0.75))
            .py(px(theme.sizes.pad_small * 0.25))
            .rounded(px(theme.radii.button))
            .bg(hsla(theme.colors.raised))
            .border_1()
            .border_color(hsla(theme.colors.line))
            .font(font)
            .text_size(px(theme.sizes.text_small))
            .text_color(hsla(theme.colors.text))
            .child(self.label.clone())
    }
}

impl RoomiaApp {
    pub(super) fn select(&mut self, room: PathBuf, cx: &mut Context<Self>) {
        let mut layout = self
            .center
            .layout
            .clone()
            .unwrap_or_else(|| Layout::single(room.clone()));
        if !layout.replace_focused(room.clone()) {
            return;
        }
        if self.center.commit(layout, cx) {
            cx.notify();
        }
        self.select_pane_room(room, Tab::from_setting(&self.settings.startup.tab), cx);
    }

    pub(super) fn pane_room_paths(&self) -> impl Iterator<Item = &Path> {
        self.center.layout.iter().flat_map(Layout::room_paths)
    }

    pub(super) fn sync_pane_rooms(
        &mut self,
        moved: &HashMap<PathBuf, Option<PathBuf>>,
        cx: &mut Context<Self>,
    ) {
        if !self.center.prefer_saved_focus {
            self.select_wanted(cx);
        }
        self.retain_pane_rooms(moved, cx);
        // The last-room file predates split panes. Use it when no saved pane survived.
        if self.center.layout.is_some() {
            self.wanted = None;
        } else {
            self.select_wanted(cx);
        }
    }

    fn retain_pane_rooms(
        &mut self,
        moved: &HashMap<PathBuf, Option<PathBuf>>,
        cx: &mut Context<Self>,
    ) {
        let Some(mut layout) = self.center.layout.clone() else {
            return;
        };
        layout.resolve_rooms(|room| moved.get(room).and_then(Clone::clone));
        let exists = |room: &Path| {
            moved.get(room).is_some_and(Option::is_none)
                || self
                    .shell
                    .entries()
                    .iter()
                    .find(|entry| entry.room == room)
                    .map_or_else(|| room.is_dir(), |entry| entry.exists)
        };
        let focused = layout.panes[layout.focused].room.clone();
        layout.retain_rooms(exists);
        // retain_rooms clamps the index, so look up the old focused room after reindexing.
        layout.focus_room(&focused);
        if layout.panes.is_empty()
            && let Some(room) = self.shell.selected().filter(|room| exists(room))
        {
            layout = Layout::single(room.to_owned());
        }
        self.apply_pane_layout(layout, cx);
    }

    fn apply_pane_layout(&mut self, layout: Layout, cx: &mut Context<Self>) {
        let room = layout
            .panes
            .get(layout.focused)
            .map(|pane| pane.room.clone());
        if self.center.commit(layout, cx) {
            cx.notify();
        }
        if let Some(room) = room {
            self.select_pane_room(room, self.tab, cx);
        } else {
            self.focus_pending = true;
        }
    }

    fn activate_pane_layout(
        &mut self,
        layout: Layout,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.apply_pane_layout(layout, cx);
        self.focus_pending = false;
        self.focus_leader_pane(window, cx);
    }

    fn request_close_pane(&mut self, room: &Path, window: &mut Window, cx: &mut Context<Self>) {
        if self.center.close_prompt.is_some()
            || self.center.layout.as_ref().is_none_or(|layout| {
                layout.panes.len() < 2 || !layout.panes.iter().any(|pane| pane.room == room)
            })
        {
            return;
        }
        let has_session = self.leader_state(room) == Some(true)
            || matches!(self.pane_details(room), Some(Details::Ready(details)) if !details.existing.is_empty())
            || self
                .shell
                .entries()
                .iter()
                .any(|entry| entry.room == room && !entry.leaders.is_empty());
        if let Some(choices) = pane_close_choices(has_session) {
            self.center.close_prompt = Some(PaneClosePrompt {
                room: room.to_owned(),
                choices,
                ending: false,
                error: None,
            });
            self.focus_pending = false;
            self.center.focus.focus(window, cx);
            cx.notify();
        } else {
            self.close_pane(room, window, cx);
        }
    }

    fn dismiss_pane_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .center
            .close_prompt
            .as_ref()
            .is_some_and(|prompt| !prompt.ending)
        {
            self.center.close_prompt = None;
            self.focus_leader_pane(window, cx);
            cx.notify();
        }
    }

    fn confirm_pane_close(
        &mut self,
        end_session: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(prompt) = self
            .center
            .close_prompt
            .as_mut()
            .filter(|prompt| !prompt.ending)
        else {
            return;
        };
        let room = prompt.room.clone();
        if !end_session {
            self.center.close_prompt = None;
            self.close_pane(&room, window, cx);
            return;
        }

        let (pid, wake_generation) = match self.leaders.get(&room).filter(|pane| pane.live()) {
            Some(pane) if pane.pid.is_none() => {
                prompt.error = Some(words::leader_process_unknown().into());
                cx.notify();
                return;
            }
            Some(pane) => (pane.pid, pane.wake_generation),
            None => (None, None),
        };
        prompt.ending = true;
        prompt.error = None;
        // An in-progress handoff must not launch a replacement after this session ends.
        let handoff = self.switching.remove(&room).map(|switch| switch.id);
        let grace = ms(self.settings.leader.end_grace_ms);
        let wake = self.wake.clone();
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let path = room.clone();
            let result = cx
                .background_executor()
                .spawn(async move {
                    let result = leader::end_room_session(&path, pid, handoff.as_deref(), grace);
                    if result.is_ok() {
                        wake.revoke_and_remove(&path, wake_generation);
                    }
                    result
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if let Some(prompt) = this.center.close_prompt.as_mut()
                    && prompt.room == room
                    && prompt.ending
                {
                    match result {
                        Ok(()) => {
                            if let Some(pane) = this.leaders.get_mut(&room) {
                                pane.wake_generation = None;
                                pane.wake_pending = false;
                                pane.wake_unavailable = None;
                            }
                            this.wake.set_opencode(&room, None);
                            this.center.close_prompt = None;
                            this.close_pane(&room, window, cx);
                        }
                        Err(error) => {
                            prompt.ending = false;
                            prompt.error = Some(error);
                            cx.notify();
                        }
                    }
                }
            });
        })
        .detach();
    }

    fn close_pane(&mut self, room: &Path, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(mut layout) = self.center.layout.clone()
            && let Some(index) = layout.panes.iter().position(|pane| pane.room == room)
            && layout.close(index)
        {
            self.activate_pane_layout(layout, window, cx);
        }
    }

    fn minimize_pane(&mut self, room: &Path, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(mut layout) = self.center.layout.clone()
            && let Some(index) = layout.panes.iter().position(|pane| pane.room == room)
            && layout.minimize(index)
        {
            self.activate_pane_layout(layout, window, cx);
        }
    }

    fn select_pane_room(&mut self, room: PathBuf, tab: Tab, cx: &mut Context<Self>) {
        if let Some(previous) = self.shell.selected()
            && previous != room
            && self
                .center
                .layout
                .as_ref()
                .is_some_and(|layout| layout.panes.iter().any(|pane| pane.room == previous))
            && let Some(details @ (Details::Ready(_) | Details::Failed(_))) = self.shell.details()
        {
            self.center
                .details
                .insert(previous.to_owned(), details.clone());
        }
        self.select_room(room, tab, cx);
    }

    pub(super) fn pane_details(&self, room: &Path) -> Option<&Details> {
        if self.shell.selected() == Some(room) {
            let details = self.shell.details();
            if details == Some(&Details::Loading) {
                self.center.details.get(room).or(details)
            } else {
                details
            }
        } else {
            self.center.details.get(room)
        }
    }

    pub(super) async fn read_other_panes(this: gpui::WeakEntity<Self>, cx: &mut gpui::AsyncApp) {
        let Ok(Some((panes, busy_rooms))) = this.read_with(cx, |app, _| {
            let layout = app.center.layout.as_ref()?;
            if app.shown_tab() != Tab::Leader {
                return None;
            }
            let panes = layout
                .panes
                .iter()
                .filter(|pane| app.shell.selected() != Some(pane.room.as_path()))
                .map(|pane| pane.room.clone())
                .collect::<Vec<_>>();
            let busy_rooms = app
                .shell
                .entries()
                .iter()
                .filter(|entry| entry.exists && entry.chairs_busy > 0)
                .map(|entry| entry.room.clone())
                .collect::<Vec<_>>();
            Some((panes, busy_rooms))
        }) else {
            return;
        };
        for path in panes {
            Self::read_room(this.clone(), path, cx).await;
        }
        let busy = cx
            .background_executor()
            .spawn(async move {
                busy_rooms
                    .into_iter()
                    .flat_map(|room| {
                        // Core's chair numbers are room-local. Keep a foreign seat's actual owner.
                        roomia_core::jobs::statusline_jobs(&room)
                            .into_iter()
                            .filter_map(move |job| {
                                let number = job.chair?;
                                JobState::of(job.status)
                                    .filter(|state| state.holds_chair(job.phase()))?;
                                if job.dismissed.is_some() {
                                    return None;
                                }
                                Some(BusyChair {
                                    room: room.clone(),
                                    job_id: job.id,
                                    number,
                                    agent: job.agent,
                                })
                            })
                    })
                    .collect::<Vec<_>>()
            })
            .await;
        let _ = this.update(cx, |app, cx| {
            if app.center.layout.is_some() && app.center.busy_elsewhere != busy {
                app.center.busy_elsewhere = busy;
                cx.notify();
            }
        });
    }

    /// The rooms of the panes on screen; minimized ones are not.
    pub(super) fn visible_pane_rooms(&self) -> Vec<PathBuf> {
        self.center
            .layout
            .iter()
            .flat_map(|layout| &layout.panes)
            .map(|pane| pane.room.clone())
            .collect()
    }

    /// The share of the region's width the pane of `room` has.
    pub(super) fn pane_share(&self, room: &Path) -> f32 {
        self.center
            .layout
            .as_ref()
            .filter(|layout| layout.split == Split::Horizontal)
            .and_then(|layout| {
                let index = layout.panes.iter().position(|pane| pane.room == room)?;
                layout.ratios.get(index).copied()
            })
            .unwrap_or(1.0)
    }

    pub(super) fn focus_leader_pane(&self, window: &mut Window, cx: &mut Context<Self>) {
        if self.shown_tab() == Tab::Leader && self.center.layout.is_none() {
            window.blur(cx);
            return;
        }
        // The chat view draws no terminal, so keys must not reach the one behind it.
        if self.shown_tab() == Tab::Leader
            && self
                .shell
                .selected()
                .is_some_and(|room| self.shows_leader_chat(room))
        {
            self.center.focus.focus(window, cx);
            return;
        }
        self.focus_selected_terminal(window, cx);
        if self.shown_tab() == Tab::Leader
            && self
                .center
                .layout
                .as_ref()
                .is_some_and(|layout| layout.panes.len() > 1)
            && self
                .shell
                .selected()
                .is_none_or(|room| !self.leaders.contains_key(room))
        {
            self.center.focus.focus(window, cx);
        }
    }

    fn pane_shortcut(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = &event.keystroke;
        if self.center.close_prompt.is_some() {
            if key.key == "escape" {
                self.dismiss_pane_close(window, cx);
            }
            cx.stop_propagation();
            return;
        }
        let modifiers = key.modifiers;
        if !modifiers.control
            || modifiers.alt
            || modifiers.shift
            || modifiers.platform
            || modifiers.function
            || event.prefer_character_input
        {
            return;
        }
        let Some(mut layout) = self
            .center
            .layout
            .clone()
            .filter(|layout| layout.panes.len() > 1)
        else {
            return;
        };
        match key.key.as_str() {
            "w" => {
                // Ignore repeats while there are still several panes.
                if !event.is_held {
                    self.request_close_pane(&layout.panes[layout.focused].room, window, cx);
                }
                cx.stop_propagation();
                return;
            }
            "1" => layout.focus(0),
            "2" if layout.panes.len() > 1 => layout.focus(1),
            "3" if layout.panes.len() > 2 => layout.focus(2),
            "4" if layout.panes.len() > 3 => layout.focus(3),
            _ => return,
        }
        self.activate_pane_layout(layout, window, cx);
        cx.stop_propagation();
    }

    pub(super) fn leader_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let dot = hsla(theme.colors.canvas_dot);
        let (step, dot_size) = (s.canvas_step, s.canvas_dot);
        let grid = canvas(
            |_, _, _| (),
            move |bounds, _, window: &mut Window, _| {
                let (w, h) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
                let mut y = step * 0.5;
                while y < h {
                    let mut x = step * 0.5;
                    while x < w {
                        window.paint_quad(
                            fill(
                                gpui::Bounds {
                                    origin: bounds.origin + point(px(x), px(y)),
                                    size: size(px(dot_size), px(dot_size)),
                                },
                                dot,
                            )
                            .corner_radii(px(dot_size * 0.5)),
                        );
                        x += step;
                    }
                    y += step;
                }
            },
        )
        .absolute()
        .size_full();

        // `layout.top_cards`: order and which are shown (`switch_leader` is the pane-head menu).
        let cards: Vec<TopCard> = theme
            .layout
            .top_cards
            .iter()
            .filter_map(|name| match name.as_str() {
                "merge_queue" => Some(TopCard::MergeQueue),
                _ => None,
            })
            .collect();
        let top = (!cards.is_empty()).then(|| {
            div()
                .h(px(s.top_strip_height()))
                .flex_none()
                .flex()
                .gap(px(s.gap))
                .children(cards.into_iter().map(|card| self.top_card(card, cx)))
        });
        let layout = self.center.layout.as_ref();
        let focused_room = layout
            .and_then(|layout| layout.panes.get(layout.focused))
            .map(|pane| pane.room.as_path());

        div()
            .flex_1()
            .min_h_0()
            .relative()
            .flex()
            .flex_col()
            .gap(px(s.gap))
            .pt(px(s.gap))
            .px(px(s.gap + s.tiny))
            .pb(px(s.bottom_edge()))
            .bg(hsla(theme.backdrop(theme.colors.base)))
            .track_focus(&self.center.focus)
            .capture_key_down(cx.listener(Self::pane_shortcut))
            .child(grid)
            .children(
                layout
                    .filter(|layout| !layout.minimized.is_empty())
                    .map(|layout| self.minimized_tabs(layout, cx)),
            )
            .children(top)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .p(px(s.pad_small + s.tiny))
                    .rounded(px(theme.radii.region))
                    .border_1()
                    .border_color(hsla(theme.colors.line_soft))
                    .bg(hsla(theme.colors.region))
                    .child(self.pane_grid(layout, cx)),
            )
            .child(self.chairs_strip(focused_room, cx))
    }

    fn minimized_tabs(&self, layout: &Layout, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let can_restore = layout.panes.len() < panes::MAX_PANES;
        div()
            .id("minimized-panes")
            .flex()
            .flex_none()
            .min_w_0()
            .gap(px(s.tiny))
            .border_b_1()
            .border_color(hsla(c.line))
            .overflow_hidden()
            .overflow_x_scroll()
            .children(layout.minimized.iter().map(|pane| {
                let room = pane.room.clone();
                let name = self.room_name(&room);
                let busy = self
                    .shell
                    .list
                    .position(&room)
                    .is_some_and(|index| self.shell.list.rows[index].working > 0);
                let tip = if can_restore {
                    words::restore_pane(&name)
                } else {
                    words::restore_pane_full(&name)
                };
                div()
                    .id(SharedString::from(format!("minimized-{}", room.display())))
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(s.icon_gap))
                    .px(px(s.pad_small))
                    .py(px(s.tiny))
                    .rounded_t(px(theme.radii.button))
                    .border_t_1()
                    .border_l_1()
                    .border_r_1()
                    .border_color(hsla(c.line))
                    .bg(hsla(c.raised))
                    .text_size(px(s.text_small))
                    .text_color(hsla(if can_restore { c.text } else { c.muted }))
                    .whitespace_nowrap()
                    .tooltip(wrapped_tip(
                        tip.into(),
                        theme.clone(),
                        self.fonts.ui.clone(),
                        s.chair_tooltip_width,
                    ))
                    .when(can_restore, |el| {
                        el.cursor_pointer().hover(|style| style.bg(hsla(c.hover)))
                    })
                    .child(name)
                    .when(busy, |el| {
                        el.child(
                            div()
                                .flex_none()
                                .size(px(s.status_dot))
                                .rounded_full()
                                .bg(hsla(c.warn)),
                        )
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if let Some(mut layout) = this.center.layout.clone()
                            && layout.restore(&room)
                        {
                            this.activate_pane_layout(layout, window, cx);
                        }
                    }))
            }))
    }

    fn pane_grid(&self, layout: Option<&Layout>, cx: &mut Context<Self>) -> Div {
        let count = layout.map_or(0, |layout| layout.panes.len());
        let split = layout.map_or(Split::Horizontal, |layout| layout.split);
        let thickness = px(self.theme.sizes.small);
        let grid = div()
            .relative()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .when(split == Split::Vertical, |el| el.flex_col());
        let grid = match layout {
            Some(layout) if count > 1 => {
                let mut grid = grid.on_drag_move(cx.listener(
                    move |this, event: &DragMoveEvent<DividerDrag>, _, cx| {
                        let extent = match split {
                            Split::Horizontal => event.bounds.size.width,
                            Split::Vertical => event.bounds.size.height,
                        } - thickness * (count - 1) as f32;
                        let drag = event.drag(cx);
                        let position = match split {
                            Split::Horizontal => event.event.position.x,
                            Split::Vertical => event.event.position.y,
                        };
                        let ratio = drag.initial_ratio
                            + pixel_delta_to_ratio(
                                f32::from(position - drag.origin.get()),
                                extent.into(),
                            );
                        let Some(mut layout) = this.center.layout.clone() else {
                            return;
                        };
                        let divider = drag.index;
                        if drag.split == layout.split
                            && layout.panes.get(divider..divider + 2).is_some_and(|panes| {
                                panes
                                    .iter()
                                    .zip(&drag.rooms)
                                    .all(|(pane, room)| &pane.room == room)
                            })
                        {
                            layout.drag_divider(divider, ratio - layout.ratios[divider]);
                            if this.center.commit(layout, cx) {
                                cx.notify();
                            }
                        }
                    },
                ));
                for (index, (pane, &ratio)) in layout.panes.iter().zip(&layout.ratios).enumerate() {
                    if index > 0 {
                        grid = grid.child(self.pane_divider(layout, index - 1, thickness));
                    }
                    let room = pane.room.clone();
                    grid = grid.child(
                        div()
                            .id(SharedString::from(format!(
                                "leader-pane-{}",
                                room.display()
                            )))
                            .flex_1()
                            .flex_grow(ratio)
                            .min_w_0()
                            .min_h_0()
                            .flex()
                            .flex_col()
                            .child(self.pane(Some(&room), true, cx)),
                    );
                }
                grid
            }
            _ => grid.child(
                self.pane(
                    layout
                        .and_then(|layout| layout.panes.first())
                        .map(|pane| pane.room.as_path()),
                    false,
                    cx,
                ),
            ),
        };
        if !cx.has_active_drag()
            || self
                .center
                .room_drag_preview
                .as_ref()
                .and_then(WeakEntity::upgrade)
                .is_none()
        {
            return grid;
        }
        if count == 0 {
            return grid.child(self.pane_drop_target(DropEdge::Left, count, cx));
        }
        grid.children(
            [
                DropEdge::Left,
                DropEdge::Right,
                DropEdge::Top,
                DropEdge::Bottom,
            ]
            .into_iter()
            .filter(|edge| edge.placement(split, count).is_some())
            .map(|edge| self.pane_drop_target(edge, count, cx)),
        )
    }

    fn pane_divider(&self, layout: &Layout, index: usize, thickness: Pixels) -> impl IntoElement {
        let split = layout.split;
        let colors = &self.theme.colors;
        let origin = self.center.divider_origin.clone();
        div()
            .id(("pane-divider", index))
            .flex_none()
            .map(|el| match split {
                Split::Horizontal => el.w(thickness).h_full().cursor_col_resize(),
                Split::Vertical => el.h(thickness).w_full().cursor_row_resize(),
            })
            .flex()
            .items_center()
            .justify_center()
            .child(div().bg(hsla(colors.line)).map(|el| match split {
                Split::Horizontal => el.w(px(1.0)).h_full(),
                Split::Vertical => el.h(px(1.0)).w_full(),
            }))
            .hover(|style| style.bg(hsla(colors.hover)))
            .on_mouse_down(MouseButton::Left, {
                let origin = origin.clone();
                move |event, _, _| {
                    origin.set(match split {
                        Split::Horizontal => event.position.x,
                        Split::Vertical => event.position.y,
                    });
                }
            })
            .on_drag(
                DividerDrag {
                    index,
                    split,
                    rooms: [
                        layout.panes[index].room.clone(),
                        layout.panes[index + 1].room.clone(),
                    ],
                    initial_ratio: layout.ratios[index],
                    origin,
                },
                |_, _, _, cx| cx.new(|_| DividerPreview),
            )
    }

    fn pane_drop_target(&self, edge: DropEdge, count: usize, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let colors = &theme.colors;
        let band = relative(0.35);
        let accent = hsla(colors.accent_2.alpha(theme.opacity.pill_soft));
        let app = cx.weak_entity();
        div()
            .absolute()
            .map(|el| {
                if count == 0 {
                    return el.inset_0();
                }
                match edge {
                    DropEdge::Left => el.left_0().top_0().bottom_0().w(band),
                    DropEdge::Right => el.right_0().top_0().bottom_0().w(band),
                    DropEdge::Top => el.top_0().left_0().right_0().h(band),
                    DropEdge::Bottom => el.bottom_0().left_0().right_0().h(band),
                }
            })
            .flex()
            .items_center()
            .justify_center()
            .child(pill(theme, edge.label(count), colors.text, colors.raised))
            .occlude()
            // GPUI consumes a rejected drop as well. Repaint to remove the zones.
            .capture_any_mouse_up(|_, window, _| window.refresh())
            .can_drop(move |value, _, cx| {
                let Some(drag) = value.downcast_ref::<RoomPaneDrag>() else {
                    return false;
                };
                app.upgrade().is_some_and(|app| {
                    let app = app.read(cx);
                    app.shell
                        .entries()
                        .iter()
                        .any(|entry| entry.room == drag.room && entry.exists)
                        && app.center.layout.as_ref().is_none_or(|layout| {
                            layout.panes.len() < panes::MAX_PANES
                                || layout.panes.iter().any(|pane| pane.room == drag.room)
                        })
                })
            })
            .drag_over::<RoomPaneDrag>(move |style, _, _, _| style.bg(accent))
            .on_drop(cx.listener(move |this, drag: &RoomPaneDrag, _, cx| {
                let mut layout = this
                    .center
                    .layout
                    .clone()
                    .unwrap_or_else(|| Layout::single(drag.room.clone()));
                let Some((split, index)) = edge.placement(layout.split, layout.panes.len()) else {
                    return;
                };
                let already_open = layout.panes.iter().any(|pane| pane.room == drag.room)
                    || layout.is_minimized(&drag.room);
                if layout.open(drag.room.clone(), index) {
                    if !already_open {
                        layout.split = split;
                    }
                    this.apply_pane_layout(layout, cx);
                }
            }))
    }

    /// A top card: one line, and its dropdown under it while open.
    fn top_card(&self, which: TopCard, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let c = &theme.colors;
        let s = &theme.sizes;
        let details = match self.shell.details() {
            Some(Details::Ready(details)) => Some(&**details),
            _ => None,
        };
        let (name, id) = match which {
            TopCard::MergeQueue => (words::merge_queue(), "top-card-merge"),
            TopCard::SwitchLeader
            | TopCard::Rooms
            | TopCard::VaultActions
            | TopCard::JobsFilter(_)
            | TopCard::Setting(_) => (words::switch_leader(), "switch-leader-card"),
        };
        let (line, line_color, has_items) = match (which, details) {
            (_, None) => (String::new(), c.muted, false),
            (TopCard::MergeQueue, Some(details)) => {
                let merge = &details.merge;
                let color = if merge.error.is_some() {
                    c.bad
                } else {
                    c.muted
                };
                (merge.line(), color, merge.has_items())
            }
            (
                TopCard::SwitchLeader
                | TopCard::Rooms
                | TopCard::VaultActions
                | TopCard::JobsFilter(_)
                | TopCard::Setting(_),
                Some(details),
            ) => (details.name.clone(), c.muted, false),
        };
        let open = self.dropdown.open() == Some(which);
        let content = div()
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(s.pad_small))
            .whitespace_nowrap()
            .child(
                div()
                    .flex_none()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(name),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .text_size(px(s.text_label))
                    .text_color(hsla(line_color))
                    .child(line),
            )
            .when(has_items, |el| {
                el.child(
                    div()
                        .flex_none()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.faint))
                        .child(if open { "▴" } else { "▾" }),
                )
            });
        let card = strip_card(&theme, c.neutral, content)
            .id(id)
            .when(has_items, |el| el.cursor_pointer())
            .on_click(cx.listener(move |this, _, window, cx| {
                this.toggle_dropdown(which, has_items, window, cx)
            }));
        div()
            .relative()
            .flex_1()
            .min_w_0()
            .flex()
            .child(card)
            .when_some(details.filter(|_| open), |el, details| {
                el.child(deferred(self.top_menu(which, details, cx)).with_priority(1))
            })
            .into_any_element()
    }

    pub(super) fn toggle_dropdown(
        &mut self,
        which: TopCard,
        has_items: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dropdown.toggle(which, has_items);
        if self.dropdown.open().is_some() {
            // Escape reaches the dropdown, not the terminal under it.
            self.menu_focus.focus(window, cx);
        }
        self.read_merge_diffs(cx);
        cx.notify();
    }

    /// While the Merge queue list is open: reads the changed files of each listed job not read
    /// yet, off the UI thread, once per sealed head (`MergeDiffs`).
    pub(super) fn read_merge_diffs(&mut self, cx: &mut Context<Self>) {
        // The Jobs panel lists the changed files of its open job too.
        let jobs_panel = self.shown_tab() == super::Tab::Jobs && self.jobs.open().is_some();
        if self.dropdown.open() != Some(TopCard::MergeQueue) && !jobs_panel {
            return;
        }
        crate::crash::event("merge queue refresh");
        let Some(Details::Ready(details)) = self.shell.details() else {
            return;
        };
        self.merge_diffs.retain(&details.merge);
        let wanted = self.merge_diffs.start(&details.merge);
        if wanted.is_empty() {
            return;
        }
        let room = details.room.clone();
        cx.spawn(async move |this, cx| {
            let read = cx
                .background_executor()
                .spawn(async move {
                    let room = roomia_core::room::Room::open(&room);
                    wanted
                        .into_iter()
                        .map(|(id, head)| {
                            let files = match &room {
                                Ok(room) => roomia_core::view::job_changes(room, &id, &head)
                                    .map_err(|error| format!("{error:#}")),
                                Err(error) => Err(format!("{error:#}")),
                            };
                            (head, files)
                        })
                        .collect::<Vec<_>>()
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                for (head, files) in read {
                    app.merge_diffs.finish(&head, files);
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn close_dropdown(&mut self, cx: &mut Context<Self>) {
        self.open_error = None;
        if self.dropdown.close() {
            self.focus_pending = true;
            cx.notify();
        }
    }

    /// While a dropdown is open: an invisible layer over the window that closes it on a click
    /// outside the list or on Escape. The list itself is drawn above it.
    pub(super) fn menu_backdrop(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        self.dropdown.open()?;
        Some(
            div()
                .id("top-menu-backdrop")
                .absolute()
                .inset_0()
                .track_focus(&self.menu_focus)
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                    if event.keystroke.key == "escape" {
                        this.close_dropdown(cx);
                    }
                }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.close_dropdown(cx)),
                )
                .occlude()
                .into_any_element(),
        )
    }

    /// The open dropdown, under its card and as wide as it.
    fn top_menu(
        &self,
        which: TopCard,
        details: &RoomDetails,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        let c = &theme.colors;
        let s = &theme.sizes;
        let (head, rows, foot) = match which {
            TopCard::MergeQueue => (
                details.merge.line(),
                merge_rows(&details.merge, &self.merge_diffs, &theme),
                details.merge.other_rooms_line(),
            ),
            TopCard::SwitchLeader
            | TopCard::Rooms
            | TopCard::VaultActions
            | TopCard::JobsFilter(_)
            | TopCard::Setting(_) => (words::switch_leader().to_owned(), Vec::new(), None),
        };
        let caption = |text: String| {
            div()
                .px(px(s.pad))
                .py(px(s.tiny))
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(s.text_small))
                .text_color(hsla(c.faint))
                .child(text)
        };
        let style = &theme.card;
        div()
            .id("top-menu")
            .absolute()
            .top(gpui::relative(1.))
            .left_0()
            .right_0()
            .mt(px(s.tiny))
            .max_h(px(s.top_menu_max_height))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .py(px(s.tiny))
            .rounded(px(theme.radii.card))
            .border(px(s.card_border_width))
            .border_color(hsla(c.line))
            .bg(hsla(c.card_base))
            .when(super::motion::shadow(), |el| {
                el.shadow(vec![
                    BoxShadow::new(px(0.), px(style.shadow_offset), hsla(c.shadow))
                        .blur_radius(px(style.shadow_blur)),
                ])
            })
            .occlude()
            .child(caption(head))
            .children(
                rows.iter()
                    .enumerate()
                    .map(|(index, row)| self.menu_row(index, row, cx)),
            )
            .when_some(self.open_error.clone(), |el, error| {
                el.child(caption(error).text_color(hsla(c.bad)))
            })
            .when_some(foot, |el, foot| el.child(caption(foot)))
            .into_any_element()
    }

    /// A queue entry: dot, id, title, agent and model, state, then a note line (why it is
    /// parked), its changes and one line per changed file. The dot of the entry under test
    /// pulses.
    fn menu_row(&self, index: usize, row: &MenuRow, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let ellipsis = || div().overflow_hidden().whitespace_nowrap().text_ellipsis();
        let dot_size = px(s.status_dot);
        let dot = div().flex_none().size(dot_size);
        let dot = if row.pulse && super::motion::pulsing() {
            let frame = self.motion_frame.clone();
            let period = Duration::from_millis(theme.motion.merge_pulse_ms.max(1)).as_secs_f64();
            let ease = pulsating_between(theme.opacity.free_chair, 1.0);
            let color = hsla(row.color);
            dot.id(ElementId::NamedInteger("merge-pulse".into(), index as u64))
                .child(
                    canvas(
                        |_, window, cx| {
                            let start = window.use_keyed_state("start", cx, |_, _| Instant::now());
                            *start.read(cx)
                        },
                        move |bounds, start, window, _| {
                            if bounds.is_empty()
                                || !bounds.intersects(&window.content_mask().bounds)
                            {
                                return;
                            }
                            let now = Instant::now();
                            let phase = now.duration_since(start).as_secs_f64() % period / period;
                            let mut color = color;
                            color.a *= ease(phase as f32);
                            window.paint_quad(fill(bounds, color).corner_radii(dot_size * 0.5));
                            if window.is_visible() {
                                frame.painted(now + MOTION_FRAME);
                            }
                        },
                    )
                    .size_full(),
                )
                .into_any_element()
        } else {
            dot.rounded_full().bg(hsla(row.color)).into_any_element()
        };
        let detail = |text: String| {
            ellipsis()
                .pl(px(s.status_dot + s.pad_small))
                .text_size(px(s.text_small))
                .text_color(hsla(c.faint))
                .child(text)
        };
        // A changes line with its `+N` green and its `-N` red.
        let detail_diff = |text: &str| {
            let spans = diff_spans(text).into_iter().map(|(run, kind)| {
                let span = div().child(run.to_owned());
                match kind {
                    DiffKind::Added => span.text_color(hsla(c.diff_added)),
                    DiffKind::Removed => span.text_color(hsla(c.diff_removed)),
                    DiffKind::Plain => span,
                }
            });
            detail(String::new()).flex().children(spans)
        };
        div()
            .flex()
            .flex_col()
            .px(px(s.pad))
            .pb(px(s.tiny))
            .when(index > 0, |el| {
                el.border_t_1().border_color(hsla(c.line_soft))
            })
            .child(
                div()
                    .h(px(s.row_height))
                    .flex()
                    .items_center()
                    .gap(px(s.pad_small))
                    .text_size(px(s.text_label))
                    .child(dot)
                    .child(
                        div()
                            .flex_none()
                            .font(self.fonts.mono.clone())
                            .text_size(px(s.text_small))
                            .text_color(hsla(c.faint))
                            .child(row.lead.clone()),
                    )
                    .child(ellipsis().flex_1().min_w_0().child(row.title.clone()))
                    .child(
                        ellipsis()
                            .flex_none()
                            .w(px(s.top_menu_who_width))
                            .text_size(px(s.text_small))
                            .text_color(hsla(c.muted))
                            .child(row.who.clone()),
                    )
                    .child(
                        div()
                            .flex_none()
                            .w(px(s.top_menu_state_width))
                            .text_size(px(s.text_small))
                            .text_color(hsla(row.color))
                            .child(row.label),
                    ),
            )
            .when_some(row.note.clone(), |el, note| el.child(detail(note)))
            .when_some(row.changes.as_deref(), |el, changes| {
                el.child(detail_diff(changes))
            })
            .children(
                row.files
                    .iter()
                    .zip(&row.paths)
                    .enumerate()
                    .map(|(n, (file, path))| {
                        let path = path.clone();
                        detail_diff(file)
                            .font(self.fonts.mono.clone())
                            .text_color(hsla(c.muted))
                            .id(SharedString::from(format!("merge-file-{index}-{n}")))
                            .cursor_pointer()
                            .hover(|style| style.bg(hsla(c.hover)))
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.open_in_editor(&path, cx)),
                            )
                    }),
            )
    }

    fn pane_tint(&self, room: Option<&Path>, details: Option<&Details>) -> Color {
        if let Some(pane) = room.and_then(|room| self.leaders.get(room)) {
            return self.theme.tint(&pane.program);
        }
        match details {
            Some(Details::Ready(details)) => match &details.leader {
                Leader::Configured { program, .. } => self.theme.tint(program),
                _ => self.theme.colors.neutral,
            },
            _ => self.theme.colors.neutral,
        }
    }

    pub(super) fn pane_header_button(
        &self,
        id: &'static str,
        label: &'static str,
        glyph: impl IntoElement,
        enabled: bool,
    ) -> gpui::Stateful<Div> {
        let theme = &self.theme;
        let s = &theme.sizes;
        div()
            .id(id)
            .flex()
            .flex_none()
            .size(px(s.chair_line_height()))
            .items_center()
            .justify_center()
            .rounded(px(theme.radii.button))
            .when(enabled, |el| {
                el.cursor_pointer()
                    .hover(|style| style.bg(hsla(theme.colors.hover)))
            })
            .when(!enabled, |el| el.opacity(theme.opacity.free_chair))
            .tooltip(wrapped_tip(
                label.into(),
                theme.clone(),
                self.fonts.ui.clone(),
                s.chair_tooltip_width,
            ))
            .child(glyph)
    }

    fn pane(&self, room: Option<&Path>, split: bool, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let c = &theme.colors;
        let s = &theme.sizes;
        let Some(selected) = room else {
            return div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(s.icon_gap))
                .rounded(px(theme.radii.pane))
                .border_1()
                .border_color(hsla(c.line))
                .text_color(hsla(c.faint))
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(hsla(c.muted))
                        .child(words::no_room_selected()),
                )
                .child(words::no_room_hint())
                .into_any_element();
        };
        let focused = self.shell.selected() == room;
        let details = self.pane_details(selected);
        let tint = self.pane_tint(room, details);
        let lead = self.leader_state(selected);
        let row = self
            .shell
            .list
            .position(selected)
            .map(|ix| &self.shell.list.rows[ix]);
        let ready = match details {
            Some(Details::Ready(details)) => Some(&**details),
            _ => None,
        };
        let busy = ready.map_or_else(
            || row.map_or(0, |row| row.working),
            |details| details.chairs_busy,
        );
        let name = ready
            .map(|details| details.name.clone())
            .or_else(|| row.map(|row| row.name.clone()))
            .unwrap_or_else(|| selected.display().to_string());
        let terminal = self.leaders.get(selected);
        let other = ready.and_then(|details| details.existing.first());
        let elsewhere = other.is_some() || row.is_some_and(|row| row.leaders > 0);
        let running = row.is_some_and(|row| row.running) || elsewhere || lead == Some(true);
        let active_account = terminal
            .filter(|pane| pane.live())
            .map(|pane| &pane.launch.account)
            .or_else(|| other.map(|other| &other.record.account));
        let leader: SharedString = active_account
            .or_else(|| terminal.map(|pane| &pane.launch.account))
            .map(|account| account.clone().into())
            .unwrap_or_else(|| match ready.map(|details| &details.leader) {
                Some(Leader::Configured { account, .. }) => account.clone().into(),
                Some(Leader::None) if !elsewhere => words::no_leader_set().into(),
                Some(Leader::Problem(_)) if !elsewhere => words::leader_unreadable().into(),
                _ => "".into(),
            });
        let leader_control = self
            .switching
            .get(selected)
            .zip(terminal)
            .map(|(switch, pane)| {
                self.switching_control(selected, &pane.launch.account, switch.phase, cx)
            })
            .or_else(|| {
                terminal
                    .filter(|pane| pane.live() && self.theme.layout.shows_card("switch_leader"))
                    .and_then(|_| {
                        ready
                            .filter(|details| {
                                details.existing.is_empty() && details.lead_choices.len() > 1
                            })
                            .and_then(|details| {
                                active_account.map(|current| {
                                    self.leader_switch_control(details, current, focused, cx)
                                })
                            })
                    })
            })
            .unwrap_or_else(|| {
                div()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(hsla(c.muted))
                    .child(leader.clone())
            });
        let folder = ready
            .map(|details| self.short(&details.workspace))
            .unwrap_or_else(|| self.short(selected));

        let focus_pane = || {
            let room = selected.to_owned();
            cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                if matches!(event.button, MouseButton::Left | MouseButton::Middle)
                    && this.center.close_prompt.is_none()
                    && this.shell.selected() != Some(room.as_path())
                    && let Some(mut layout) = this.center.layout.clone()
                    && layout.focus_room(&room)
                {
                    this.activate_pane_layout(layout, window, cx);
                }
            })
        };
        let (focus_header, focus_body) = (focus_pane(), focus_pane());
        let head_content = div()
            .flex()
            .flex_1()
            .min_w_0()
            .items_center()
            .gap(px(s.icon_gap))
            .when(split, |el| el.capture_any_mouse_down(focus_header))
            .child(tint_dot(&theme, tint, running))
            .child(
                div()
                    .when(split, |el| {
                        el.flex_none().max_w(gpui::relative(0.55)).truncate()
                    })
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(s.text_label))
                    .child(name),
            )
            .when(split && busy > 0, |el| {
                el.child(pill(
                    &theme,
                    words::busy_pill(busy),
                    c.warn,
                    c.warn.alpha(theme.opacity.pill_soft),
                ))
            })
            .child(leader_control)
            .map(|el| {
                if let Some(pane) = terminal.filter(|pane| pane.live()) {
                    let wake_tip = words::wake_tip(
                        &pane.program,
                        pane.wake_unavailable.is_some(),
                        pane.wake_delivery,
                    );
                    let wake_id = format!("wake-state-{}", selected.display());
                    el.child(
                        leader_status(&theme, pane.status.as_ref())
                            .id(SharedString::from(wake_id))
                            .tooltip(wrapped_tip(
                                wake_tip.into(),
                                theme.clone(),
                                self.fonts.ui.clone(),
                                s.chair_tooltip_width,
                            )),
                    )
                    .when(pane.idle_mail_shown, |el| {
                        let id = format!("idle-mail-{}", selected.display());
                        el.child(
                            pill(
                                &theme,
                                words::idle_mail(),
                                c.warn,
                                c.warn.alpha(theme.opacity.pill_soft),
                            )
                            .id(SharedString::from(id))
                            .tooltip(wrapped_tip(
                                words::idle_mail_tip().into(),
                                theme.clone(),
                                self.fonts.ui.clone(),
                                s.chair_tooltip_width,
                            )),
                        )
                    })
                    .when(pane.wake_pending, |el| {
                            el.child(pill(
                                &theme,
                                words::wake_pending(),
                                c.muted,
                                c.muted.alpha(theme.opacity.pill_soft),
                            ))
                        })
                        .when_some(
                            match (&pane.wake_unavailable, &pane.wake_failure) {
                                (Some(reason), _) => {
                                    Some((words::wake_unavailable(), reason.clone()))
                                }
                                (None, Some(reason)) => {
                                    Some((words::wake_failed(), words::wake_failed_tip(reason)))
                                }
                                (None, None) => None,
                            },
                            |el, (label, tip)| {
                                let id = format!("wake-failed-{}", selected.display());
                                el.child(
                                    pill(
                                        &theme,
                                        label,
                                        c.bad,
                                        c.bad.alpha(theme.opacity.pill_soft),
                                    )
                                    .id(SharedString::from(id))
                                    .tooltip(wrapped_tip(
                                        tip.into(),
                                        theme.clone(),
                                        self.fonts.ui.clone(),
                                        s.chair_tooltip_width,
                                    )),
                                )
                            },
                        )
                } else if elsewhere {
                    el.child(pill(
                        &theme,
                        words::leader_running_elsewhere(),
                        c.warn,
                        c.warn.alpha(theme.opacity.pill_soft),
                    ))
                } else if let Some(exit) = terminal.and_then(|pane| pane.exit.as_ref()) {
                    el.child(pill(
                        &theme,
                        words::leader_exit(&super::terminal::exit_text(exit)),
                        c.bad,
                        c.bad.alpha(theme.opacity.pill_soft),
                    ))
                } else if !running {
                    el.child(
                        div()
                            .px(px(s.icon_gap))
                            .rounded(px(theme.radii.button))
                            .border_1()
                            .border_color(hsla(c.line))
                            .text_color(hsla(c.faint))
                            .child(words::no_live_jobs()),
                    )
                } else {
                    el
                }
            })
            .child(div().flex_1())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(s.icon_gap))
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_color(hsla(c.faint))
                    .child(icon(Icon::Folder, s.icon_small, c.faint))
                    .child(folder),
            );
        let style = &theme.card;
        let close_room = selected.to_owned();
        let minimize_room = selected.to_owned();
        let head = div()
            .h(px(s.pane_head_height))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(s.tiny))
            .pl(px(s.pad))
            .pr(px(s.pad_small))
            .bg(hsla(tint.alpha(style.pane_head)))
            .border_b_1()
            .border_color(hsla(tint.alpha(style.pane_border * 0.75)))
            .text_size(px(s.text_small))
            .child(head_content)
            .when_some(terminal.map(|pane| pane.program.as_str()), |el, program| {
                el.child(self.leader_view_button(selected, program, cx))
            })
            .when(split, |el| {
                el.child(
                    self.pane_header_button(
                        "minimize-pane",
                        words::minimize_pane(),
                        div()
                            .w(px(s.icon_small * 0.6))
                            .h(px(s.card_border_width))
                            .rounded_full()
                            .bg(hsla(c.faint)),
                        true,
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.minimize_pane(&minimize_room, window, cx);
                    })),
                )
            })
            .child(
                self.pane_header_button(
                    "close-pane",
                    if split {
                        words::close_pane()
                    } else {
                        words::last_pane_stays_open()
                    },
                    icon(Icon::Close, s.icon_small, c.faint),
                    split,
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.request_close_pane(&close_room, window, cx);
                })),
            );

        let mut last_session = None;
        let mut show_terminal = true;
        if let Some(Details::Ready(details)) = details {
            last_session = details.last_session.as_ref();
            show_terminal = self.switching.contains_key(selected)
                || self.leader_state(selected) == Some(true)
                || details.existing.is_empty();
        }
        let terminal_body = show_terminal
            .then(|| self.terminal_body(selected, last_session, cx))
            .flatten();
        let body: AnyElement = match (terminal_body, details) {
            (Some(terminal), _) => terminal,
            (None, None | Some(Details::Loading)) => note(&theme, words::reading_room())
                .px(px(s.pad))
                .into_any_element(),
            (None, Some(Details::Failed(error))) => {
                self.load_error_note(error).p(px(s.pad)).into_any_element()
            }
            (None, Some(Details::Ready(details))) => {
                self.room_body(details, split, cx).into_any_element()
            }
        };
        let body = div()
            .flex_1()
            .min_h_0()
            .flex()
            .when(split, |el| el.capture_any_mouse_down(focus_body))
            .child(body);
        // The room fade runs only while motion is allowed (not Light, not reduce motion)
        // and just after a room selection.
        let body: AnyElement = if !split && self.selection_plays() {
            body.with_animation(
                ElementId::NamedInteger("pane".into(), self.shell.selection),
                Animation::new(Duration::from_millis(theme.motion.select_ms))
                    .with_easing(ease_in_out),
                |el, t| el.opacity(t),
            )
            .into_any_element()
        } else {
            body.into_any_element()
        };

        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .relative()
            .flex()
            .flex_col()
            .rounded(px(theme.radii.pane))
            .overflow_hidden()
            .border_1()
            .border_color(hsla(if split && focused {
                c.accent_2
            } else {
                tint.alpha(style.pane_border)
            }))
            .bg(hsla(c.card_base))
            .when(super::motion::shadow(), |el| {
                let mut shadows = Vec::with_capacity(2);
                if super::motion::glow() {
                    shadows.push(
                        BoxShadow::new(px(0.), px(0.), hsla(tint.alpha(style.pane_glow)))
                            .blur_radius(px(style.pane_glow_blur)),
                    );
                }
                shadows.push(
                    BoxShadow::new(px(0.), px(style.pane_shadow_offset), hsla(c.shadow))
                        .blur_radius(px(style.pane_shadow_blur)),
                );
                el.shadow(shadows)
            })
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex_none()
                            .h(gpui::relative(style.pane_wash_middle))
                            .bg(gpui::linear_gradient(
                                180.,
                                gpui::linear_color_stop(hsla(tint.alpha(style.pane_wash[0])), 0.),
                                gpui::linear_color_stop(hsla(tint.alpha(style.pane_wash[1])), 1.),
                            )),
                    )
                    .child(div().flex_1().bg(gpui::linear_gradient(
                        180.,
                        gpui::linear_color_stop(hsla(tint.alpha(style.pane_wash[1])), 0.),
                        gpui::linear_color_stop(hsla(tint.alpha(style.pane_wash[2])), 1.),
                    ))),
            )
            .child(head.relative())
            .children(
                self.center
                    .close_prompt
                    .as_ref()
                    .filter(|prompt| prompt.room == selected)
                    .map(|prompt| self.pane_close_bar(prompt, busy, cx)),
            )
            .child(body)
            .into_any_element()
    }

    fn pane_close_bar(&self, prompt: &PaneClosePrompt, busy: usize, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let [remove, end] = prompt.choices;
        div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(s.small))
            .px(px(s.pad))
            .py(px(s.pad_small))
            .border_b_1()
            .border_color(hsla(c.line))
            .bg(hsla(c.card_base))
            .text_size(px(s.text_small))
            .on_mouse_down_out(cx.listener(|this, _, window, cx| {
                this.dismiss_pane_close(window, cx);
                cx.stop_propagation();
            }))
            .when_some(pane_close_warning(busy), |el, warning| {
                el.child(div().text_color(hsla(c.warn)).child(warning))
            })
            .when_some(prompt.error.clone(), |el, error| {
                el.child(div().text_color(hsla(c.bad)).child(error))
            })
            .map(|el| {
                if prompt.ending {
                    el.child(words::ending_session())
                } else {
                    el.child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap(px(s.small))
                            .child(button(theme, "remove-pane", remove, false).on_click(
                                cx.listener(|this, _, window, cx| {
                                    this.confirm_pane_close(false, window, cx);
                                }),
                            ))
                            .child(
                                button(theme, "end-pane-session", end, false)
                                    .text_color(hsla(c.bad))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.confirm_pane_close(true, window, cx);
                                    })),
                            ),
                    )
                }
            })
    }

    fn switching_control(
        &self,
        room: &Path,
        current: &str,
        phase: SwitchPhase,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = &self.theme;
        let text = match phase {
            SwitchPhase::TimedOut => words::handoff_timed_out().to_owned(),
            SwitchPhase::Ending => words::switching_leader().to_owned(),
            SwitchPhase::Failed => words::switch_leader_failed().to_owned(),
            _ => words::waiting_handoff(current),
        };
        let cancel_room = room.to_owned();
        let switch_room = room.to_owned();
        div()
            .flex()
            .items_center()
            .gap(px(theme.sizes.pad_small))
            .text_color(hsla(theme.colors.muted))
            .child(text)
            .when(phase != SwitchPhase::Ending, |el| {
                el.child(
                    button(theme, "handoff-cancel", words::cancel(), false).on_click(cx.listener(
                        move |this, _, window, cx| {
                            this.advance_switch(&cancel_room, SwitchEvent::Cancel, window, cx);
                        },
                    )),
                )
                .child(
                    button(theme, "handoff-switch-now", words::switch_now(), false).on_click(
                        cx.listener(move |this, _, window, cx| {
                            this.advance_switch(&switch_room, SwitchEvent::SwitchNow, window, cx);
                        }),
                    ),
                )
            })
    }

    fn leader_switch_control(
        &self,
        details: &RoomDetails,
        current: &str,
        focused: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let current = current.to_owned();
        let open = focused && self.dropdown.open() == Some(TopCard::SwitchLeader);
        let mut control = div()
            .relative()
            .flex()
            .items_center()
            .gap(px(s.tiny))
            .child(
                div()
                    .id("switch-leader-trigger")
                    .flex()
                    .items_center()
                    .gap(px(s.tiny))
                    .cursor_pointer()
                    .text_color(hsla(theme.colors.muted))
                    .child(div().font_weight(FontWeight::MEDIUM).child(current.clone()))
                    .child(
                        div()
                            .text_size(px(s.text_small))
                            .text_color(hsla(theme.colors.faint))
                            .child(if open { "▴" } else { "▾" }),
                    )
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_dropdown(TopCard::SwitchLeader, true, window, cx)
                    })),
            );
        if open {
            control = control
                .child(deferred(self.switch_leader_menu(details, &current, cx)).with_priority(1));
        }
        control
    }

    fn switch_leader_menu(
        &self,
        details: &RoomDetails,
        current: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        let c = &theme.colors;
        let s = &theme.sizes;
        let style = &theme.card;
        let mut menu = div()
            .id("switch-leader-menu")
            .absolute()
            .top(gpui::relative(1.))
            .left_0()
            .mt(px(s.tiny))
            .min_w(px(s.top_menu_who_width * 2.0))
            .max_h(px(s.top_menu_max_height))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .py(px(s.tiny))
            .rounded(px(theme.radii.card))
            .border(px(s.card_border_width))
            .border_color(hsla(c.line))
            .bg(hsla(c.card_base))
            .when(super::motion::shadow(), |el| {
                el.shadow(vec![
                    BoxShadow::new(px(0.), px(style.shadow_offset), hsla(c.shadow))
                        .blur_radius(px(style.shadow_blur)),
                ])
            })
            .occlude()
            .child(
                div()
                    .px(px(s.pad))
                    .py(px(s.tiny))
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(words::switch_leader_of(&details.name)),
            );
        for (index, choice) in details.lead_choices.iter().enumerate() {
            let is_current = choice.account == current;
            let detail = choice
                .model
                .as_deref()
                .map_or_else(|| words::provider_default().to_owned(), display_name);
            let mut row = div()
                .id(gpui::ElementId::NamedInteger(
                    "switch-leader-choice".into(),
                    index as u64,
                ))
                .flex()
                .flex_col()
                .px(px(s.pad))
                .py(px(s.tiny))
                .text_size(px(s.text_label))
                .when(index > 0, |el| {
                    el.border_t_1().border_color(hsla(c.line_soft))
                })
                .when(is_current, |el| el.opacity(theme.opacity.free_chair))
                .when(!is_current, |el| {
                    el.cursor_pointer().hover(|style| style.bg(hsla(c.hover)))
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(s.pad_small))
                        .child(draw_agent_icon(
                            icon_style::icon(&theme, &choice.account, &choice.program),
                            s.icon_small,
                            theme.tint(&choice.program),
                        ))
                        .child(
                            div()
                                .flex_1()
                                .flex()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .child(choice.account.clone())
                                .when_some(
                                    plan_label::plan_label(&choice.account, Some(&choice.program)),
                                    |el, plan| {
                                        el.child(
                                            div()
                                                .ml(px(s.tiny))
                                                .flex_none()
                                                .text_color(hsla(c.faint))
                                                .child(format!("· {plan}")),
                                        )
                                    },
                                ),
                        )
                        .when(is_current, |el| {
                            el.child(
                                div()
                                    .text_size(px(s.text_small))
                                    .text_color(hsla(c.faint))
                                    .child(words::current_leader()),
                            )
                        }),
                )
                .child(
                    div()
                        .pl(px(s.icon_small + s.pad_small))
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.faint))
                        .child(detail.to_owned()),
                );
            if !is_current {
                let choice = choice.clone();
                let details = details.clone();
                row = row.on_click(cx.listener(move |this, _, _, cx| {
                    this.switch_leader(&details, &choice, cx);
                }));
            }
            menu = menu.child(row);
        }
        menu = menu.child(
            div()
                .px(px(s.pad))
                .pt(px(s.pad_small))
                .text_size(px(s.text_small))
                .text_color(hsla(c.faint))
                .border_t_1()
                .border_color(hsla(c.line_soft))
                .child(words::switch_leader_help()),
        );
        menu.into_any_element()
    }

    /// Left: the Start control in the leader terminal's place. Right: the room's facts and its
    /// unfinished jobs.
    fn room_body(
        &self,
        details: &RoomDetails,
        split: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme.clone();
        let c = &theme.colors;
        let s = &theme.sizes;
        let start = if details.existing.is_empty() {
            self.start_control(details, cx)
        } else {
            self.existing_control(details, cx)
        };

        let leader = match &details.leader {
            Leader::Configured { account, program } => words::leader_configured(account, program),
            Leader::None => words::leader_none_settings().to_owned(),
            Leader::Problem(problem) => words::leader_problem(problem),
        };
        let skipped = (!details.account_issues.is_empty()).then(|| {
            (
                words::not_read(),
                details
                    .account_issues
                    .iter()
                    .map(|(account, _)| account.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
            )
        });
        let facts = [
            (words::fact_workspace(), self.short(&details.workspace)),
            (words::fact_room_folder(), self.short(&details.room)),
            (words::fact_leader(), leader),
            (
                words::fact_profile(),
                details
                    .profile
                    .clone()
                    .unwrap_or_else(|| words::none().to_owned()),
            ),
            (
                words::fact_trusted(),
                if details.trusted {
                    words::yes()
                } else {
                    words::no()
                }
                .to_owned(),
            ),
            (
                words::fact_chairs(),
                words::chairs_busy_of_total(details.chairs_busy, details.chairs_total),
            ),
        ];
        let leader_tokens = details.leader_usage.map(|usage| {
            let value = |totals: TokenTotals| {
                words::leader_tokens(
                    &tokens(
                        totals
                            .input_tokens
                            .saturating_add(totals.cache_creation_input_tokens),
                    ),
                    &tokens(totals.cache_read_input_tokens),
                    &tokens(totals.output_tokens),
                )
            };
            [
                (words::fact_leader_session(), value(usage.session)),
                (
                    roomia_i18n::t("center.fact_leader_quota", "Session quota use"),
                    usage.session_share.summary(),
                ),
                (words::fact_leader_today(), value(usage.today)),
                (words::fact_leader_week(), value(usage.week)),
            ]
        });
        let label_width = s.sidebar_width * 0.36;
        let issues = details
            .account_issues
            .iter()
            .map(|(account, error)| format!("{account}: {error}"))
            .collect::<Vec<_>>()
            .join("\n");
        let facts = div().flex().flex_col().gap(px(s.tiny)).children(
            facts
                .into_iter()
                .chain(leader_tokens.into_iter().flatten())
                .chain(skipped)
                .map(|(label, value)| {
                    div()
                        .flex()
                        .gap(px(s.pad_small))
                        .text_size(px(s.text_label))
                        .child(
                            div()
                                .w(px(label_width))
                                .flex_none()
                                .text_color(hsla(c.faint))
                                .child(label),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .child(value),
                        )
                }),
        );

        let jobs_title = if details.jobs.is_empty() {
            words::no_unfinished_jobs().to_owned()
        } else {
            words::unfinished_jobs(details.jobs.len())
        };
        let jobs = div()
            .flex()
            .flex_col()
            .child(
                div()
                    .pt(px(s.pad))
                    .pb(px(s.small))
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(jobs_title),
            )
            .children(
                details
                    .jobs
                    .iter()
                    .enumerate()
                    .map(|(i, job)| self.job_row(i, job)),
            );

        div()
            .id("room-body")
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .when(split, |el| el.flex_col().overflow_y_scroll())
            .child(if split {
                div().flex().flex_none().child(start).into_any_element()
            } else {
                start
            })
            .child(
                div()
                    .id("room-facts")
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .pl(px(if split { s.pad } else { 0.0 }))
                    .when(split, |el| el.flex_none())
                    .when(!split, |el| el.overflow_y_scroll())
                    .py(px(s.pad))
                    .pr(px(s.pad + s.tiny))
                    .when_some(details.load_error.as_deref(), |el, error| {
                        el.child(self.load_error_note(error).pb(px(s.pad_small)))
                    })
                    .child(facts)
                    .when(!issues.is_empty(), |el| {
                        el.child(
                            note(&theme, issues)
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.bad)),
                        )
                    })
                    .child(jobs),
            )
    }

    fn job_row(&self, index: usize, job: &JobLine) -> Div {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let (fg, bg) = state_colors(theme, job.state);
        div()
            .h(px(s.row_height - s.tiny))
            .flex()
            .items_center()
            .gap(px(s.pad_small))
            .text_size(px(s.text_label))
            .when(index > 0, |el| {
                el.border_t_1().border_color(hsla(c.line_soft))
            })
            .child(
                div()
                    .flex_none()
                    .font(self.fonts.mono.clone())
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(job.id.clone()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(job.task.clone()),
            )
            .child(
                div()
                    .flex_none()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(job.agent.clone()),
            )
            .child(pill(theme, job.state.label(), fg, bg))
            .child(
                div()
                    .flex_none()
                    .font(self.fonts.mono.clone())
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(clock(job.elapsed_seconds)),
            )
    }

    fn chairs_strip(&self, room: Option<&Path>, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let s = &theme.sizes;
        let details = room.and_then(|room| self.pane_details(room));
        let (meta, body, body_height) = match details {
            Some(Details::Ready(details)) => {
                let testing = details
                    .chairs
                    .iter()
                    .filter(|chair| chair.job.as_ref().is_some_and(JobLine::testing))
                    .count();
                let review = details
                    .chairs
                    .iter()
                    .filter(|chair| {
                        chair
                            .job
                            .as_ref()
                            .is_some_and(|job| job.state == JobState::Review)
                    })
                    .count();
                let mut meta = chairs_meta(
                    &details.name,
                    details.chairs_total,
                    details.chairs_busy,
                    testing,
                    review,
                    details.gate_jobs().count(),
                );
                if details.unread > 0 {
                    meta.push_str(&words::unread_suffix(details.unread));
                }
                let row_height = if details.chairs.iter().any(|chair| chair.job.is_some()) {
                    s.busy_chair_height()
                } else {
                    s.free_chair_height()
                };
                let foreign = self
                    .center
                    .busy_elsewhere
                    .iter()
                    .filter(|chair| chair.room != details.room);
                let gate_rows: Vec<GateRow> = details
                    .gate_jobs()
                    .map(|job| GateRow::Testing {
                        job_id: job.id.clone(),
                        minutes: job.elapsed_seconds.max(0) / 60,
                    })
                    .chain(details.blocked_merges().map(|entry| GateRow::Blocked {
                        job_id: entry.id.clone(),
                    }))
                    .collect();
                let tile_count = details.chairs.len() + foreign.clone().count() + gate_rows.len();
                let body = if tile_count == 0 {
                    self.chairs_note(words::no_chairs_configured())
                } else {
                    let tile = || {
                        div()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .h(px(row_height))
                            .min_w(px(s.chair_min_width))
                    };
                    div()
                        .id(SharedString::from(format!(
                            "chairs-{}",
                            details.room.display()
                        )))
                        .w_full()
                        .min_w_0()
                        .overflow_y_scroll()
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .flex_none()
                                .min_w_0()
                                .gap(px(s.icon_gap))
                                .children(details.chairs.iter().map(|chair| {
                                    tile().child(self.chair(&details.room, chair, cx))
                                }))
                                .children(
                                    foreign
                                        .map(|chair| tile().child(self.foreign_chair(chair, cx))),
                                )
                                .children(gate_rows.into_iter().map(|row| {
                                    tile().child(self.gate_row(&details.room, row, cx))
                                })),
                        )
                        .into_any_element()
                };
                let mut body_height = s.chair_tiles_height(tile_count, row_height);
                let body = match details.load_error.as_deref() {
                    Some(error) => {
                        let error_height = s.free_chair_height() * 2.0;
                        body_height += error_height;
                        div()
                            .w_full()
                            .min_w_0()
                            .min_h_0()
                            .flex()
                            .flex_col()
                            .child(
                                self.load_error_note(error)
                                    .id("chairs-load-error")
                                    .flex_none()
                                    .max_h(px(error_height))
                                    .overflow_y_scroll(),
                            )
                            .child(body)
                            .into_any_element()
                    }
                    None => body,
                };
                (meta, body, body_height)
            }
            Some(Details::Failed(error)) => {
                let body_height = s.busy_chair_height() + s.free_chair_height();
                let body = self
                    .load_error_note(error)
                    .id("chairs-load-error")
                    .max_h(px(body_height))
                    .overflow_y_scroll()
                    .into_any_element();
                (String::new(), body, body_height)
            }
            _ => {
                let text = if room.is_some() {
                    words::reading_room()
                } else {
                    words::select_room_chairs()
                };
                (String::new(), self.chairs_note(text), s.free_chair_height())
            }
        };
        card(
            theme,
            self.pane_tint(room, details),
            card_head(theme, words::fact_chairs(), meta),
            body,
        )
        // The height follows the content: one row of chairs, more only when they wrap.
        // `body_height` is the most it grows before the body scrolls.
        .flex_none()
        .max_h(px(s.card_height_with_body(body_height)))
    }

    /// A chair-less row: a job in the check gate, or a merge blocked until a retry.
    fn gate_row(&self, room: &Path, row: GateRow, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let s = &theme.sizes;
        let label = row.text();
        let messages = self.chat_recent(room, row.job_id(), chat_preview::HOVER_MESSAGES);
        let (room, job_id) = (room.to_owned(), row.job_id().to_owned());
        let origin = self.shown_tab();
        div()
            .id(SharedString::from(format!("gate-row-{job_id}")))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.open_chat(room.clone(), job_id.clone(), origin, cx);
            }))
            .h(px(s.free_chair_height()))
            .px(px(s.pad_small))
            .rounded(px(theme.radii.chair))
            .border_1()
            .border_color(hsla(theme.colors.line))
            .bg(hsla(theme.colors.raised))
            .line_height(px(s.chair_line_height()))
            .text_size(px(s.text_label))
            .text_color(hsla(theme.colors.muted))
            .overflow_hidden()
            .whitespace_nowrap()
            .text_ellipsis()
            .tooltip(chat_preview::balloon(
                label.clone(),
                messages,
                theme.clone(),
                self.fonts.ui.clone(),
            ))
            .child(label)
    }

    fn foreign_chair(&self, chair: &BusyChair, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let s = &theme.sizes;
        let mut name = self.room_name(&chair.room);
        if let Some(hint) = self
            .shell
            .list
            .position(&chair.room)
            .and_then(|index| self.shell.list.rows[index].hint.as_deref())
        {
            name.push_str(&format!(" ({hint})"));
        }
        let label = format!("{name} #{} · {}", chair.number, chair.agent);
        let identity = format!(
            "{} #{} · {}",
            self.short(&chair.room),
            chair.number,
            chair.agent
        );
        let messages = self.chat_recent(&chair.room, &chair.job_id, chat_preview::HOVER_MESSAGES);
        let (room, job_id) = (chair.room.clone(), chair.job_id.clone());
        let origin = self.shown_tab();
        div()
            .id(SharedString::from(format!(
                "foreign-chair-{}-{}",
                chair.room.display(),
                chair.number
            )))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.open_chat(room.clone(), job_id.clone(), origin, cx);
            }))
            .h(px(s.free_chair_height()))
            .px(px(s.pad_small))
            .rounded(px(theme.radii.chair))
            .border_1()
            .border_color(hsla(theme.colors.line))
            .bg(hsla(theme.colors.raised))
            .line_height(px(s.chair_line_height()))
            .text_size(px(s.text_label))
            .text_color(hsla(theme.colors.muted))
            .overflow_hidden()
            .whitespace_nowrap()
            .text_ellipsis()
            .tooltip(chat_preview::balloon(
                identity,
                messages,
                theme.clone(),
                self.fonts.ui.clone(),
            ))
            .child(label)
    }

    /// Why the room cannot be read. The error names the file it came from.
    fn load_error_note(&self, error: &str) -> Div {
        let theme = &self.theme;
        div()
            .flex()
            .flex_col()
            .min_w_0()
            .text_size(px(theme.sizes.text_label))
            .text_color(hsla(theme.colors.bad))
            .child(words::room_unreadable())
            .child(error.to_owned())
            .child(
                div()
                    .text_color(hsla(theme.colors.muted))
                    .child(words::restart_if_updated()),
            )
    }

    fn chairs_note(&self, text: &'static str) -> AnyElement {
        let s = &self.theme.sizes;
        note(&self.theme, text)
            .py(px(s.tiny))
            .line_height(px(s.chair_line_height()))
            .whitespace_nowrap()
            .text_ellipsis()
            .into_any_element()
    }

    fn chair(&self, room: &Path, chair: &Chair, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let tint = chair
            .job
            .as_ref()
            .map(|job| theme.tint(&job.program))
            .unwrap_or(c.neutral);
        let (glyph, icon_color) = agent_icon::chair_icon(
            chair.job.as_ref().map(|job| job.program.as_str()),
            chair.job.as_ref().map(|job| job.state),
            theme,
        );
        // The colour comes from the chair's state; the glyph follows the theme's icon style.
        let glyph = chair.job.as_ref().map_or(glyph, |job| {
            ChairGlyph::Agent(icon_style::icon(theme, &job.agent, &job.program))
        });
        let base = div()
            .flex_none()
            .flex()
            .flex_col()
            .rounded(px(theme.radii.chair))
            .overflow_hidden()
            .bg(hsla(tint.alpha(theme.card.head)))
            .border(px(s.card_border_width))
            .border_color(hsla(tint.alpha(theme.card.border * 0.9)))
            .text_size(px(s.text_label))
            .line_height(px(s.chair_line_height()))
            .whitespace_nowrap();
        let content = div().flex_1().min_h_0().px(px(s.pad_small)).py(px(s.tiny));
        let Some(job) = &chair.job else {
            return base
                .h(px(s.free_chair_height()))
                .opacity(theme.opacity.free_chair)
                .child(
                    content
                        .flex()
                        .items_center()
                        .gap(px(s.icon_gap))
                        .child(chair_glyph(theme, glyph, s.icon_small, icon_color))
                        .child(words::chair_number(chair.number))
                        .child(div().flex_1())
                        .child(
                            div()
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.faint))
                                .child(words::chair_free()),
                        ),
                )
                .into_any_element();
        };
        let (fg, _) = state_colors(theme, job.state);
        let chair_group = SharedString::from(format!("chair-{}", chair.number));
        // A finished job stays until another job takes the chair: its result and final
        // duration replace the clock, and nothing on the tile moves.
        let finished = matches!(job.state, JobState::Finished(_));
        // The estimate is for the agent's work; a merge past it keeps the merging colour.
        let merging = matches!(job.state, JobState::Review | JobState::Merging);
        let over = !finished
            && !merging
            && job
                .estimate_minutes
                .is_some_and(|minutes| job.elapsed_seconds as f64 > minutes * 60.0);
        let progress = job
            .estimate_minutes
            .filter(|minutes| !finished && !merging && *minutes > 0.0)
            .map(|minutes| (job.elapsed_seconds as f64 / (minutes * 60.0)).clamp(0.0, 1.0) as f32);
        let mut detail = job
            .model
            .as_deref()
            .map(display_name)
            .or_else(|| job.progress.clone())
            .unwrap_or_default();
        if let Some(effort) = job.effort
            && job.model.is_some()
        {
            detail.push_str(&format!(" · {}", effort.name()));
        }
        if let Some(role) = &job.role {
            if !detail.is_empty() {
                detail.push(' ');
            }
            detail.push_str(&format!("({role})"));
        }
        // Model, effort and role move to the hover once the job has something to show live.
        let hover_identity = chat_preview::identity(job, job.model.as_deref().map(display_name));
        if !finished {
            if merging {
                // Review, gate and blocked phases stay visible even when the agent is silent.
                if let Some(phase) = job.phase.as_deref().filter(|phase| !phase.is_empty()) {
                    detail = phase.to_owned();
                }
            } else {
                let indent =
                    2.0 * s.pad_small + s.icon_small + s.icon_gap + 2.0 * s.card_border_width;
                let chars = chat_preview::activity_chars(s.chair_min_width, s.text_small, indent);
                let activity = self.chat_activity(room, &job.id, chars);
                if !activity.is_empty() {
                    detail = activity;
                }
            }
        }
        let focused = self.shell.selected() == Some(room);
        let running = focused && self.jobs.running.as_deref() == Some(job.id.as_str());
        let command_error = focused
            .then(|| self.jobs.command_error(&job.id, Instant::now()))
            .flatten();
        let action = chair_x::action(job.state);
        let asking =
            focused && action == Some(JobCommand::Cancel) && self.chair_prompt.asks(&job.id);
        if running {
            detail = match action {
                Some(JobCommand::Dismiss) => words::freeing_chair().into(),
                _ => words::cancelling().into(),
            };
        } else if let Some(error) = command_error {
            detail = error.lines().next().unwrap_or(error).to_owned();
        }
        // Hidden until the pointer is over the tile; it overlays the right edge, so nothing moves.
        let x = action.filter(|_| !asking && !running).map(|action| {
            let (id, state) = (job.id.clone(), job.state);
            let room = room.to_owned();
            let tip = match action {
                JobCommand::Cancel => words::cancel_job_tip(),
                JobCommand::Dismiss => words::clear_chair_tip(),
            };
            div()
                .id(SharedString::from(format!("chair-x-{}", job.id)))
                .absolute()
                .top(px(s.tiny))
                .right(px(s.tiny))
                .size(px(s.chair_line_height()))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(theme.radii.button))
                .bg(hsla(c.raised))
                .border_1()
                .border_color(hsla(c.line))
                .cursor_pointer()
                .invisible()
                .group_hover(chair_group.clone(), |style| style.visible())
                .hover(|style| style.bg(hsla(c.hover)))
                .tooltip(wrapped_tip(
                    tip.into(),
                    theme.clone(),
                    self.fonts.ui.clone(),
                    s.chair_tooltip_width,
                ))
                .child(icon(Icon::Close, s.icon_small * 0.8, c.muted))
                .on_click(cx.listener(move |this, _, _, cx| {
                    // The tile under it opens the chat; this click is only the cancel.
                    cx.stop_propagation();
                    if this.shell.selected() == Some(room.as_path())
                        && let Some(command) = this.chair_prompt.press(&id, state)
                    {
                        this.run_job_command(command, &id, cx);
                    }
                    cx.notify();
                }))
        });
        let (job_text, tooltip) = chair_job_text(
            &job.title,
            &job.folder,
            self.home.as_deref(),
            s.chair_folder_chars,
        );
        base.h(px(s.busy_chair_height()))
            .relative()
            .group(chair_group)
            .child(
                content
                    .flex()
                    .flex_col()
                    .justify_center()
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap(px(s.icon_gap))
                            .child(chair_glyph(theme, glyph, s.icon_small, icon_color))
                            .child(
                                div()
                                    .flex_1()
                                    .flex()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .child(job.agent.clone())
                                    .when_some(
                                        plan_label::plan_label(&job.agent, Some(&job.program)),
                                        |el, plan| {
                                            el.child(
                                                div()
                                                    .ml(px(s.tiny))
                                                    .flex_none()
                                                    .text_color(hsla(c.faint))
                                                    .child(format!("· {plan}")),
                                            )
                                        },
                                    ),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .flex()
                                    .gap(px(s.small))
                                    .text_size(px(s.text_small))
                                    .items_center()
                                    .text_color(hsla(if over {
                                        c.warn
                                    } else if job.testing() || job.state == JobState::Review {
                                        c.muted
                                    } else {
                                        fg
                                    }))
                                    .when(finished, |el| {
                                        el.child(
                                            div()
                                                .size(px(s.tint_dot))
                                                .flex_none()
                                                .rounded_full()
                                                .bg(hsla(fg)),
                                        )
                                    })
                                    .child(job.state_text().to_owned())
                                    .child(div().font(self.fonts.mono.clone()).child(
                                        if finished {
                                            duration(job.elapsed_seconds)
                                        } else {
                                            clock(job.elapsed_seconds)
                                        },
                                    )),
                            ),
                    )
                    .when(asking, |el| el.child(self.chair_question(room, job, cx)))
                    .when(!asking, |el| {
                        el.child(
                            div()
                                .flex_none()
                                .h(px(s.chair_line_height()))
                                .pl(px(s.icon_small + s.icon_gap))
                                .font(self.fonts.mono.clone())
                                .text_size(px(s.text_small))
                                .text_color(hsla(if command_error.is_some() {
                                    c.bad
                                } else {
                                    c.faint
                                }))
                                .overflow_hidden()
                                .text_ellipsis()
                                .child(detail),
                        )
                        .child(
                            div().flex_none().pl(px(s.icon_small + s.icon_gap)).child(
                                div()
                                    .id(SharedString::from(format!(
                                        "chair-job-{}-{}",
                                        self.shell.selection, job.id
                                    )))
                                    .overflow_hidden()
                                    .text_size(px(s.text_small))
                                    .text_color(hsla(c.muted))
                                    .tooltip(wrapped_tip(
                                        tooltip.into(),
                                        theme.clone(),
                                        self.fonts.ui.clone(),
                                        s.chair_tooltip_width,
                                    ))
                                    .when(
                                        finished
                                            || !theme.motion.chair_marquee
                                            || !super::motion::moving(),
                                        |el| el.text_ellipsis().child(job_text.clone()),
                                    )
                                    .when(
                                        !finished
                                            && theme.motion.chair_marquee
                                            && super::motion::moving(),
                                        |el| {
                                            el.child(marquee::line(
                                                job_text.into(),
                                                theme,
                                                self.motion_frame.clone(),
                                            ))
                                        },
                                    ),
                            ),
                        )
                    }),
            )
            .when_some(x, |el, x| el.child(x))
            .child(
                div()
                    .flex_none()
                    .h(px(s.progress))
                    .bg(hsla(c.line_soft))
                    .when_some(progress, |el, fraction| {
                        el.child(div().h_full().w(gpui::relative(fraction)).bg(hsla(if over {
                            c.warn
                        } else {
                            c.accent_2
                        })))
                    }),
            )
            .id(SharedString::from(format!("chair-tile-{}", job.id)))
            .cursor_pointer()
            // While the cancel question shows, a click on the tile must not open the chat.
            .when_some(
                chat_preview::opens_chat(Some(job)).filter(|_| !asking),
                |el, job_id| {
                    let (room, job_id) = (room.to_owned(), job_id.to_owned());
                    let origin = self.shown_tab();
                    el.on_click(cx.listener(move |this, _, _, cx| {
                        this.open_chat(room.clone(), job_id.clone(), origin, cx);
                    }))
                },
            )
            .tooltip(chat_preview::balloon(
                hover_identity,
                self.chat_recent(room, &job.id, chat_preview::HOVER_MESSAGES),
                theme.clone(),
                self.fonts.ui.clone(),
            ))
            .into_any_element()
    }
}

impl RoomiaApp {
    /// "Cancel this job?" with Cancel job / Keep, in the two lines under the agent's name.
    fn chair_question(&self, room: &Path, job: &JobLine, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let small_button = |id: String, label: &'static str, colour: Color| {
            div()
                .id(SharedString::from(id))
                .flex_none()
                .h(px(s.chair_line_height()))
                .px(px(s.small))
                .flex()
                .items_center()
                .rounded(px(theme.radii.button))
                .border_1()
                .border_color(hsla(c.line))
                .cursor_pointer()
                .text_size(px(s.text_small))
                .text_color(hsla(colour))
                .hover(|style| style.bg(hsla(c.hover)))
                .child(label)
        };
        let (room, id, state) = (room.to_owned(), job.id.clone(), job.state);
        div()
            .flex_none()
            .pl(px(s.icon_small + s.icon_gap))
            .flex()
            .flex_col()
            .text_size(px(s.text_small))
            .child(
                div()
                    .h(px(s.chair_line_height()))
                    .text_color(hsla(c.text))
                    .child(words::cancel_job_question()),
            )
            .child(
                div()
                    .flex()
                    .gap(px(s.small))
                    .child(
                        small_button(
                            format!("chair-cancel-{id}"),
                            words::cancel_job_button(),
                            c.bad,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.shell.selected() == Some(room.as_path())
                                && let Some(command) = this.chair_prompt.confirm(&id, state)
                            {
                                this.run_job_command(command, &id, cx);
                            }
                            cx.notify();
                        })),
                    )
                    .child(
                        small_button(
                            format!("chair-keep-{}", job.id),
                            words::keep_job_button(),
                            c.text,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.chair_prompt.keep();
                            cx.notify();
                        })),
                    ),
            )
    }
}

fn leader_status(theme: &Theme, status: Option<&LeaderStatus>) -> Div {
    let c = &theme.colors;
    let s = &theme.sizes;
    let Some(status) = status else {
        return div()
            .text_color(hsla(c.muted))
            .child(words::waiting_for_data());
    };
    let identity = match (&status.model, &status.effort) {
        (Some(model), Some(effort)) => Some(format!("{} · {effort}", display_name(model))),
        (model, effort) => model
            .as_deref()
            .map(display_name)
            .or_else(|| effort.clone()),
    };
    let context = status.context.map(|usage| {
        let colour = hsla(usage_colour(theme, usage));
        let fill = usage.percent.clamp(0, 100) as f32 / 100.0;
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(s.leader_status_gap * 0.6))
            .child("ctx")
            .child(
                div()
                    .w(px(s.leader_context_bar_width))
                    .h(px(s.leader_context_bar_height))
                    .bg(hsla(c.line_soft))
                    .child(div().w(gpui::relative(fill)).h_full().bg(colour)),
            )
            .children(
                status
                    .context_text()
                    .map(|text| div().text_color(colour).child(text)),
            )
    });
    let five_hour = status.five_hour.map(|usage| {
        div()
            .flex_none()
            .text_color(hsla(usage_colour(theme, usage)))
            .child(format!("5h {}%", usage.percent))
    });
    let parts = [
        identity.map(|text| div().min_w_0().truncate().child(text)),
        context,
        five_hour,
    ];
    let mut line = div()
        .flex()
        .items_center()
        .min_w_0()
        .gap(px(s.leader_status_gap))
        .whitespace_nowrap()
        .text_color(hsla(c.text));
    for (index, part) in parts.into_iter().flatten().enumerate() {
        if index > 0 {
            line = line.child(div().flex_none().text_color(hsla(c.muted)).child("│"));
        }
        line = line.child(part);
    }
    line
}

fn usage_colour(theme: &Theme, usage: Usage) -> Color {
    let c = &theme.colors;
    match usage.level() {
        Level::Green => c.good,
        Level::Amber => c.warn,
        Level::Red => c.leader_status_red,
    }
}

#[cfg(test)]
mod pane_tests {
    use super::{
        DropEdge, Split, chairs_meta, pane_close_choices, pane_close_warning, pixel_delta_to_ratio,
        words,
    };
    use crate::state::wake::DeliveryStage;

    #[test]
    fn wake_tip_names_the_mechanism_and_only_the_states_the_app_tracks() {
        assert_eq!(
            words::wake_tip("codex", false, None),
            "Wake: codex queue. Last delivery: nothing sent yet."
        );
        for (stage, state) in [
            (DeliveryStage::Requested, "requested, not confirmed"),
            (DeliveryStage::Confirmed, "confirmed"),
            (DeliveryStage::Consumed, "consumed"),
        ] {
            assert_eq!(
                words::wake_tip("opencode", false, Some(stage)),
                format!("Wake: OpenCode server. Last delivery: {state}.")
            );
        }
        assert_eq!(
            words::wake_tip("claude", false, None),
            "Wake: Claude Code job channel, if enabled. The app does not track its delivery."
        );
        assert_eq!(
            words::wake_tip("opencode", true, None),
            "Wake: none. The app does not track its delivery."
        );
    }

    #[test]
    fn chairs_title_names_how_many_chairs_are_testing() {
        // Without a gate job the text is what it always was.
        assert_eq!(
            chairs_meta("sala", 4, 0, 0, 0, 0),
            "sala · 4 chairs · 0 working"
        );
        assert_eq!(
            chairs_meta("sala", 4, 2, 0, 0, 0),
            "sala · 4 chairs · 2 working"
        );
        assert_eq!(
            chairs_meta("sala", 4, 2, 1, 0, 0),
            "sala · 4 chairs · 2 working (1 testing)"
        );
        assert_eq!(
            chairs_meta("sala", 4, 2, 1, 1, 0),
            "sala · 4 chairs · 2 working (1 waiting for leader review, 1 testing)"
        );
    }

    #[test]
    fn pane_close_choices_require_a_live_session() {
        assert_eq!(pane_close_choices(false), None);
        assert_eq!(
            pane_close_choices(true),
            Some(["Remove from layout", "End session"])
        );
    }

    #[test]
    fn pane_close_warning_counts_busy_chairs_and_explains_job_survival() {
        assert_eq!(pane_close_warning(0), None);
        assert_eq!(
            pane_close_warning(1).as_deref(),
            Some(
                "1 chair is working. Ending the session can interrupt inline jobs. Detached jobs keep running."
            )
        );
        assert_eq!(
            pane_close_warning(2).as_deref(),
            Some(
                "2 chairs are working. Ending the session can interrupt inline jobs. Detached jobs keep running."
            )
        );
    }

    #[test]
    fn divider_delta_is_relative_to_the_available_extent() {
        assert_eq!(pixel_delta_to_ratio(20.0, 200.0), 0.1);
        assert_eq!(pixel_delta_to_ratio(-20.0, 400.0), -0.05);
        for extent in [0.0, -1.0, f32::NAN, f32::INFINITY] {
            assert_eq!(pixel_delta_to_ratio(20.0, extent), 0.0);
        }
        assert_eq!(pixel_delta_to_ratio(f32::NAN, 200.0), 0.0);
    }

    #[test]
    fn drop_edges_insert_before_or_after_the_existing_panes() {
        use DropEdge::{Bottom, Left, Right, Top};
        use Split::{Horizontal, Vertical};

        for (edge, split, index) in [
            (Left, Horizontal, 0),
            (Right, Horizontal, 1),
            (Top, Vertical, 0),
            (Bottom, Vertical, 1),
        ] {
            assert_eq!(edge.placement(Horizontal, 1), Some((split, index)));
        }
        assert_eq!(Left.placement(Horizontal, 3), Some((Horizontal, 0)));
        assert_eq!(Right.placement(Horizontal, 3), Some((Horizontal, 3)));
        assert_eq!(Top.placement(Vertical, 3), Some((Vertical, 0)));
        assert_eq!(Bottom.placement(Vertical, 3), Some((Vertical, 3)));
        assert_eq!(Top.placement(Horizontal, 3), None);
        assert_eq!(Right.placement(Vertical, 3), None);
    }

    #[test]
    fn drop_labels_describe_opening_or_splitting() {
        use DropEdge::{Bottom, Left, Right, Top};

        for (edge, label) in [
            (Left, "Split left"),
            (Right, "Split right"),
            (Top, "Above"),
            (Bottom, "Below"),
        ] {
            assert_eq!(edge.label(0), "Open room");
            assert_eq!(edge.label(1), label);
        }
    }
}
