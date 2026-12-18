//! The chair chat controller: opens the chat of one job over the center area, reads its log live,
//! and closes it again. The chat replaces the tab content only while it is open; the leader
//! terminals and `center.layout` are not touched. Every read runs on the background executor, and
//! its result is dropped unless the chat it was started for is still the open one.

use std::{
    io::Read,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};
use gpui::{
    Animation, AnimationExt, AnyElement, Context, ElementId, FocusHandle, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, ScrollHandle, SharedString, Styled, Task, Window,
    div, ease_in_out, px,
};
use roomia_core::{
    chat::{ChatItem, ChatKind},
    registry::RoomPaths,
    view::{self, HistoryEntry},
};

use super::{
    RoomiaApp, Tab, hsla, motion,
    terminal::Closing,
    widgets::chat::{ChatCtx, ChatEvent, Emit, HeaderInfo, chat_body, chat_header, report_scroll},
};
use crate::state::{
    chat::ChatState,
    job_read::{ChatTail, ReadOutcome},
};

/// Base beat of the live read, before the hardware throttling of `poll_every`.
const CHAT_POLL_MS: u64 = 250;
/// The job record is read again every this many beats, to learn that the job finished.
const STATUS_EVERY: u32 = 8;
/// Most reads of the log in one beat while each one still finds something.
const READS_PER_BEAT: usize = 8;
/// How far the chat travels when it slides in, in pixels.
const SLIDE_PX: f32 = 48.0;
/// How long a toast stays.
const TOAST: Duration = Duration::from_secs(5);

/// What the header shows, read once when the chat opens.
#[derive(Debug, Clone, Default, PartialEq)]
struct Info {
    chair: String,
    agent: String,
    role: String,
}

/// The job record as the chat needs it.
#[derive(Debug, Clone)]
struct Meta {
    info: Info,
    started: DateTime<Utc>,
    finished: Option<DateTime<Utc>>,
    done: bool,
}

/// Everything read when the chat opens.
struct Loaded {
    history: Vec<HistoryEntry>,
    meta: Result<Meta, String>,
    reply: Option<String>,
    log: Option<PathBuf>,
}

/// What one beat of the live read found.
struct Beat {
    outcome: ReadOutcome,
    drained: Vec<ChatItem>,
    meta: Option<Meta>,
    /// The job was finished and the log has been read to its end.
    done: bool,
}

/// The open chat and its handles.
pub(super) struct ChatController {
    state: ChatState,
    /// Tells this open apart from an earlier one of the same job.
    generation: u64,
    info: Info,
    started: Option<DateTime<Utc>>,
    finished: Option<DateTime<Utc>>,
    elapsed_secs: u64,
    /// The final reply (`.md`), shown when the log has none.
    reply: Option<String>,
    scroll: ScrollHandle,
    focus: FocusHandle,
    focus_pending: bool,
    opened_at: Instant,
    /// Counts opens, so each slide has its own animation id.
    moves: u64,
    toast: Option<(u64, String)>,
    toast_seq: u64,
    /// The load and the live read. Dropping it ends them.
    _task: Option<Task<()>>,
}

impl ChatController {
    fn set_meta(&mut self, meta: &Meta) {
        self.info = meta.info.clone();
        self.started = Some(meta.started);
        self.finished = meta.finished;
    }

    /// Seconds since the job started, until it finished. Returns whether the shown value changed.
    fn tick_elapsed(&mut self, now: DateTime<Utc>) -> bool {
        let Some(started) = self.started else {
            return false;
        };
        let end = self.finished.unwrap_or(now);
        let secs = (end - started).num_seconds().max(0) as u64;
        std::mem::replace(&mut self.elapsed_secs, secs) != secs
    }
}

/// Whether a result for `(room, job_id, generation)` belongs to the chat that is open now.
/// `current` is the open chat's room, job and generation.
pub(super) fn accepts(
    current: Option<(&Path, &str, u64)>,
    room: &Path,
    job_id: &str,
    generation: u64,
) -> bool {
    current.is_some_and(|(r, j, g)| r == room && j == job_id && g == generation)
}

/// Whether the slide is still playing: motion is on and the chat opened `young_ms` ago, within
/// the slide's own length. A repaint long after the open must not replay it.
fn slide_plays(young_ms: u64, slide_ms: u64, moving: bool) -> bool {
    moving && young_ms <= slide_ms
}

/// Width of the center area: the window less the sidebar when it is open.
fn center_width(window_width: f32, sidebar_open: bool, sidebar_width: f32) -> f32 {
    if sidebar_open {
        (window_width - sidebar_width).max(0.0)
    } else {
        window_width
    }
}

fn merge(into: &mut ReadOutcome, next: ReadOutcome) {
    into.reset |= next.reset;
    into.gap_before |= next.gap_before;
    if next.reset {
        // Items before a reset belong to the file that was replaced.
        into.items.clear();
    }
    into.items.extend(next.items);
}

fn finished_status(status: roomia_core::jobs::Status) -> bool {
    !status.pending()
}

/// The first `limit` bytes of a text file, `None` when it cannot be read or is empty.
fn read_reply(path: &Path, limit: u64) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

fn read_meta(room: &roomia_core::room::Room, job_id: &str) -> Result<Meta, String> {
    let job = view::job_view(room, job_id, Utc::now()).map_err(|error| format!("{error:#}"))?;
    Ok(Meta {
        info: Info {
            chair: job.chair.map(|n| format!("Chair {n}")).unwrap_or_default(),
            agent: job.agent.clone(),
            role: job.role.clone().unwrap_or_default(),
        },
        started: job.started,
        finished: job.finished,
        done: finished_status(job.status),
    })
}

/// Blocking: the session history, the job record and the reply of one job.
fn load(room_path: &Path, job_id: &str, reply_bytes: u64) -> Loaded {
    let room = match crate::state::read::open_room(room_path, &RoomPaths::read()) {
        Ok(room) => room,
        Err(error) => {
            return Loaded {
                history: Vec::new(),
                meta: Err(error),
                reply: None,
                log: None,
            };
        }
    };
    let history = view::session_history(&room, job_id).unwrap_or_default();
    let reply = view::job_file(&room, job_id, "md")
        .ok()
        .and_then(|path| read_reply(&path, reply_bytes));
    let log = view::job_file(&room, job_id, "log").ok();
    Loaded {
        history,
        meta: read_meta(&room, job_id),
        reply,
        log,
    }
}

/// Blocking: one beat. Reads what was appended; with `check` also reads the job record, and
/// once the job is finished reads the log to its end and drains the last line.
fn beat(tail: &Mutex<ChatTail>, log: &Path, room_path: &Path, job_id: &str, check: bool) -> Beat {
    let meta = check
        .then(|| {
            let room = crate::state::read::open_room(room_path, &RoomPaths::read()).ok()?;
            read_meta(&room, job_id).ok()
        })
        .flatten();
    let done = meta.as_ref().is_some_and(|meta| meta.done);
    let mut tail = tail.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut outcome = ReadOutcome::default();
    // A finished job is read to the end; a running one gets a bounded number of reads.
    let reads = if done { usize::MAX } else { READS_PER_BEAT };
    for _ in 0..reads {
        let next = tail.read_new(log);
        let more = !next.items.is_empty();
        merge(&mut outcome, next);
        if !more {
            break;
        }
    }
    let drained = if done { tail.drain() } else { Vec::new() };
    Beat {
        outcome,
        drained,
        meta,
        done,
    }
}

impl RoomiaApp {
    /// The open chat's room and job.
    #[allow(dead_code)] // read by the chair tiles
    pub(super) fn chat_open(&self) -> Option<(&Path, &str)> {
        self.chat
            .as_ref()
            .map(|chat| (chat.state.room.as_path(), chat.state.job_id.as_str()))
    }

    /// The one-line activity of the open chat's job, cut to `width` chars; empty when that job is
    /// not the open chat or nothing was read yet.
    #[allow(dead_code)] // read by the chair tiles
    pub(super) fn chat_activity(&self, room: &Path, job_id: &str, width: usize) -> String {
        self.chat
            .as_ref()
            .filter(|chat| chat.state.key() == (room, job_id))
            .map(|chat| chat.state.activity_line(width))
            .unwrap_or_default()
    }

    fn chat_accepts(&self, room: &Path, job_id: &str, generation: u64) -> bool {
        accepts(
            self.chat.as_ref().map(|chat| {
                (
                    chat.state.room.as_path(),
                    chat.state.job_id.as_str(),
                    chat.generation,
                )
            }),
            room,
            job_id,
            generation,
        )
    }

    /// Opens the chat of `job_id` over the center area; `origin` is the tab Back returns to.
    #[allow(dead_code)] // called by the chair tiles
    pub(super) fn open_chat(
        &mut self,
        room: PathBuf,
        job_id: String,
        origin: Tab,
        cx: &mut Context<Self>,
    ) {
        if self.shell.selected() != Some(room.as_path()) {
            self.select_room(room.clone(), origin, cx);
            if self.shell.selected() != Some(room.as_path()) {
                return;
            }
        }
        if let Some(chat) = &mut self.chat
            && chat.state.key() == (room.as_path(), job_id.as_str())
        {
            chat.focus_pending = true;
            cx.notify();
            return;
        }
        self.chat_generation += 1;
        let generation = self.chat_generation;
        let task = self.spawn_chat_task(generation, room.clone(), job_id.clone(), cx);
        self.chat = Some(ChatController {
            state: ChatState::new(&room, &job_id, origin.name()),
            generation,
            info: Info::default(),
            started: None,
            finished: None,
            elapsed_secs: 0,
            reply: None,
            scroll: ScrollHandle::new(),
            focus: cx.focus_handle(),
            focus_pending: true,
            opened_at: Instant::now(),
            moves: generation,
            toast: None,
            toast_seq: 0,
            _task: Some(task),
        });
        self.focus_pending = true;
        cx.notify();
    }

    /// Back and Esc: closes the chat and returns to the tab it was opened from.
    pub(super) fn close_chat(&mut self, cx: &mut Context<Self>) {
        let Some(chat) = self.chat.take() else {
            return;
        };
        let tab = Tab::from_setting(&chat.state.origin_tab);
        // The tab keeps its own scroll handles; showing it gives the keyboard back.
        self.show_tab(tab, cx);
        self.focus_pending = true;
        cx.notify();
    }

    fn spawn_chat_task(
        &self,
        generation: u64,
        room: PathBuf,
        job_id: String,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        cx.spawn(async move |this, cx| {
            let Ok(reply_bytes) = this.read_with(cx, |app, _| {
                app.settings.jobs.reply_preview_kib.saturating_mul(1024)
            }) else {
                return;
            };
            let loaded = {
                let (room, job_id) = (room.clone(), job_id.clone());
                cx.background_executor()
                    .spawn(async move { load(&room, &job_id, reply_bytes) })
                    .await
            };
            let started = this.update(cx, |app, cx| {
                app.chat_loaded(generation, &room, &job_id, loaded, cx)
            });
            let Ok(Some((tail, log))) = started else {
                return;
            };
            let mut beats = 0u32;
            loop {
                if beats > 0 {
                    let Ok(every) = this.read_with(cx, |app, _| app.poll_every(CHAT_POLL_MS))
                    else {
                        return;
                    };
                    cx.background_executor().timer(every).await;
                }
                match this.read_with(cx, |app, _| app.chat_accepts(&room, &job_id, generation)) {
                    Ok(true) => {}
                    _ => return,
                }
                let check = beats % STATUS_EVERY == 0;
                beats += 1;
                let result = {
                    let (tail, log) = (tail.clone(), log.clone());
                    let (room, job_id) = (room.clone(), job_id.clone());
                    cx.background_executor()
                        .spawn(async move { beat(&tail, &log, &room, &job_id, check) })
                        .await
                };
                match this.update(cx, |app, cx| {
                    app.chat_beat(generation, &room, &job_id, result, cx)
                }) {
                    Ok(false) => {}
                    _ => return,
                }
            }
        })
    }

    /// The load finished: shows what it read and returns the reader to start the live read with,
    /// or `None` when the result is stale or there is no log to read.
    fn chat_loaded(
        &mut self,
        generation: u64,
        room: &Path,
        job_id: &str,
        loaded: Loaded,
        cx: &mut Context<Self>,
    ) -> Option<(Arc<Mutex<ChatTail>>, PathBuf)> {
        if !self.chat_accepts(room, job_id, generation) {
            return None;
        }
        let chat = self.chat.as_mut()?;
        chat.state.set_history(loaded.history);
        chat.reply = loaded.reply;
        let result = match loaded.meta {
            Ok(meta) => {
                chat.set_meta(&meta);
                chat.tick_elapsed(Utc::now());
                match loaded.log {
                    Some(log) => Some((
                        Arc::new(Mutex::new(ChatTail::new(&meta.info.agent, job_id))),
                        log,
                    )),
                    None => None,
                }
            }
            Err(error) => {
                self.chat_toast(format!("Could not read job {job_id}: {error}"), cx);
                None
            }
        };
        cx.notify();
        result
    }

    /// One beat arrived. Returns whether the live read is over.
    fn chat_beat(
        &mut self,
        generation: u64,
        room: &Path,
        job_id: &str,
        beat: Beat,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.chat_accepts(room, job_id, generation) {
            return true;
        }
        let Some(chat) = self.chat.as_mut() else {
            return true;
        };
        let mut changed = chat.state.apply(beat.outcome);
        if !beat.drained.is_empty() {
            changed |= chat.state.apply(ReadOutcome {
                items: beat.drained,
                ..ReadOutcome::default()
            });
        }
        if let Some(meta) = &beat.meta {
            chat.set_meta(meta);
        }
        changed |= chat.tick_elapsed(Utc::now());
        if beat.done {
            // The reply file says what the log may not: show it unless the log has a final one.
            let has_final = chat
                .state
                .display_items()
                .iter()
                .any(|item| matches!(item.kind, ChatKind::AgentMessage { final_: true, .. }));
            if !has_final && let Some(text) = chat.reply.take() {
                chat.state.apply(ReadOutcome {
                    items: vec![ChatItem {
                        job_id: job_id.to_owned(),
                        offset: u64::MAX,
                        event_id: Some(format!("reply-{job_id}")),
                        kind: ChatKind::AgentMessage { text, final_: true },
                    }],
                    ..ReadOutcome::default()
                });
                changed = true;
            }
        }
        if changed {
            cx.notify();
        }
        beat.done
    }

    fn chat_toast(&mut self, text: String, cx: &mut Context<Self>) {
        let Some(chat) = self.chat.as_mut() else {
            return;
        };
        chat.toast_seq += 1;
        let seq = chat.toast_seq;
        chat.toast = Some((seq, text));
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(TOAST).await;
            let _ = this.update(cx, |app, cx| {
                if let Some(chat) = app.chat.as_mut()
                    && chat.toast.as_ref().is_some_and(|(s, _)| *s == seq)
                {
                    chat.toast = None;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn chat_event(&mut self, event: ChatEvent, cx: &mut Context<Self>) {
        let Some(chat) = self.chat.as_mut() else {
            return;
        };
        match event {
            ChatEvent::ToggleRow(id) => {
                chat.state.toggle(&id);
                cx.notify();
            }
            ChatEvent::ScrollToBottom => {
                chat.state.follow();
                chat.scroll.scroll_to_bottom();
                cx.notify();
            }
            ChatEvent::ToggleHideContent => {
                chat.state.toggle_hide_content();
                cx.notify();
            }
            ChatEvent::Scrolled => {
                let before = (chat.state.follow_tail, chat.state.new_messages);
                report_scroll(&mut chat.state, &chat.scroll);
                if before != (chat.state.follow_tail, chat.state.new_messages) {
                    cx.notify();
                }
            }
            ChatEvent::Back => self.close_chat(cx),
            ChatEvent::LoadEarlier => {
                // The reader keeps the window it started with, so there is nothing more to read.
                self.chat_toast(
                    "Only the last part of a long log is kept; the full log is in the job folder"
                        .into(),
                    cx,
                );
            }
            ChatEvent::StopJob => {
                // The cancel question lives on the chair tile, which the chat covers: name the job
                // and leave Cancel on the Jobs tab as the way.
                let text = format!(
                    "Job {} can be cancelled from the Jobs tab",
                    chat.state.job_id
                );
                self.chat_toast(text, cx);
            }
            ChatEvent::OpenDiff(_) => {}
        }
    }

    /// A modal that has the keyboard and takes Escape before the chat does.
    fn chat_modal_open(&self) -> bool {
        self.sidebar_state.room_menu.is_some()
            || self.sidebar_state.rename_dialog.is_some()
            || !matches!(self.closing, Closing::Open)
            || self.login.is_some()
            || self.takeover.is_some()
    }

    /// Escape: an open dropdown first, then a modal; otherwise the chat closes. Always consumed,
    /// so it never reaches a terminal.
    fn chat_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        if event.keystroke.key != "escape" {
            return;
        }
        cx.stop_propagation();
        if self.dropdown.open().is_some() {
            self.close_dropdown(cx);
        } else if !self.chat_modal_open() {
            self.close_chat(cx);
        }
    }

    /// Moves the keyboard to the chat when it asked for it. Returns whether a chat is open.
    pub(super) fn focus_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(chat) = self.chat.as_mut() else {
            return false;
        };
        chat.focus_pending = false;
        chat.focus.focus(window, cx);
        true
    }

    /// The chat as the content of the center area, `None` while no chat is open.
    pub(super) fn chat_view(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if self.chat.as_ref().is_some_and(|chat| chat.focus_pending) {
            self.focus_chat(window, cx);
        }
        let chat = self.chat.as_ref()?;
        let theme = self.theme.clone();
        let width = center_width(
            f32::from(window.viewport_size().width),
            self.sidebar_open,
            theme.sizes.sidebar_width,
        );
        let this = cx.entity().downgrade();
        let emit: Emit = Rc::new(move |event, _, app| {
            let _ = this.update(app, |app, cx| app.chat_event(event, cx));
        });
        let ctx = ChatCtx {
            theme: &theme,
            fonts: &self.fonts,
            usable_width: width,
            agent_name: &chat.info.agent,
            frame: self.motion_frame.clone(),
            emit,
        };
        let header = HeaderInfo {
            chair: &chat.info.chair,
            agent: &chat.info.agent,
            role: &chat.info.role,
            elapsed_secs: chat.elapsed_secs,
        };
        let c = &theme.colors;
        let view = div()
            .id("chat-view")
            .flex_1()
            .min_w_0()
            .min_h_0()
            .relative()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(hsla(theme.backdrop(c.base)))
            .track_focus(&chat.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| this.chat_key(event, cx)))
            .child(chat_header(&ctx, &chat.state, &header))
            .child(chat_body(&ctx, &chat.state, &chat.scroll))
            .children(chat.toast.as_ref().map(|(_, text)| {
                div()
                    .absolute()
                    .bottom(px(theme.sizes.pad))
                    .left(px(theme.sizes.pad))
                    .px(px(theme.sizes.pad))
                    .py(px(theme.sizes.pad_small))
                    .rounded(px(theme.radii.button))
                    .bg(hsla(c.raised))
                    .border_1()
                    .border_color(hsla(c.line))
                    .text_size(px(theme.sizes.text_small))
                    .text_color(hsla(c.text))
                    .child(SharedString::from(text.clone()))
            }));
        let young = chat.opened_at.elapsed().as_millis() as u64;
        let slide_ms = theme.motion.select_ms;
        // The clip keeps the sliding chat inside the center area.
        let clip = div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .overflow_hidden();
        Some(if slide_plays(young, slide_ms, motion::moving()) {
            clip.child(view.with_animation(
                ElementId::NamedInteger("chat-slide".into(), chat.moves),
                Animation::new(Duration::from_millis(slide_ms)).with_easing(ease_in_out),
                |el, t| el.left(px((1.0 - t) * SLIDE_PX)),
            ))
            .into_any_element()
        } else {
            clip.child(view).into_any_element()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_open_chat_of_the_same_generation_accepts_a_result() {
        let room = Path::new("/room");
        let open = Some((room, "j1", 3));
        assert!(accepts(open, room, "j1", 3));
        assert!(!accepts(open, room, "j1", 2));
        assert!(!accepts(open, room, "j2", 3));
        assert!(!accepts(open, Path::new("/other"), "j1", 3));
        assert!(!accepts(None, room, "j1", 3));
    }

    #[test]
    fn closing_returns_to_the_origin_tab() {
        for tab in Tab::ALL {
            let state = ChatState::new("/room", "j1", tab.name());
            assert!(Tab::from_setting(&state.origin_tab) == tab);
        }
    }

    #[test]
    fn the_slide_plays_only_while_young_and_moving() {
        assert!(slide_plays(0, 180, true));
        assert!(slide_plays(180, 180, true));
        assert!(!slide_plays(181, 180, true));
        assert!(!slide_plays(0, 180, false));
    }

    #[test]
    fn the_center_is_the_window_less_an_open_sidebar() {
        assert_eq!(center_width(1000.0, true, 244.0), 756.0);
        assert_eq!(center_width(1000.0, false, 244.0), 1000.0);
        assert_eq!(center_width(100.0, true, 244.0), 0.0);
    }

    #[test]
    fn a_reset_drops_the_items_read_before_it() {
        let item = |id: &str| ChatItem {
            job_id: "j".into(),
            offset: 0,
            event_id: Some(id.into()),
            kind: ChatKind::Thinking,
        };
        let mut out = ReadOutcome::default();
        merge(
            &mut out,
            ReadOutcome {
                items: vec![item("a")],
                ..ReadOutcome::default()
            },
        );
        merge(
            &mut out,
            ReadOutcome {
                items: vec![item("b")],
                reset: true,
                gap_before: true,
            },
        );
        assert!(out.reset && out.gap_before);
        assert_eq!(out.items.len(), 1);
        assert_eq!(out.items[0].event_id.as_deref(), Some("b"));
    }
}
