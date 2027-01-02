//! The chat view of a leader pane: a mirror of the leader's Claude Code conversation,
//! read from the transcript the session's status line reported. The CLI keeps running in its
//! terminal, hidden while chat is shown. Reads run on the background executor, only while a
//! chat view is on screen.

use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Mutex},
};

use gpui::{
    AnyElement, App, AppContext, ClickEvent, Context, Div, Entity, Focusable, Font,
    InteractiveElement, IntoElement, LineCap, LineJoin, MouseButton, ParentElement, PathBuilder,
    PathPromptOptions, PathStyle, Pixels, RenderOnce, ScrollHandle, SharedString,
    StatefulInteractiveElement, StrokeOptions, Styled, Task, Window, canvas, deferred, div, point,
    prelude::FluentBuilder, px,
};
use roomia_core::{
    chat::transcript::Unsupported,
    leader_input::{Delivery, State, Store, Submitted, Target},
    models::display_name,
    settings::LeaderViewMode,
};

use super::{
    RoomiaApp, Tab, hsla,
    terminal::words as terminal_words,
    widgets::{
        button,
        chat::{ChatCtx, ChatEvent, Emit, TaskRow, chat_body, report_scroll},
        chat_links::{
            AttachPathError, list_workspace_files, validate_workspace_file,
            validate_workspace_files,
        },
        composer::{AttachEvent, Composer, ComposerEvent, OpenModelTerminal},
        menu_surface, tip, toggle as switch, wrapped_tip,
    },
};
use crate::state::{
    Details,
    chat::{ChatRow, ChatState, MASK, TranscriptStatus, row_id},
    chat_drafts::{ChatDrafts, DraftKey, SendId},
    jobs::state_colors,
    leader_chat::{
        Earlier, LEADER_JOB, Progress, TailRead, TranscriptTail, capabilities, view_mode,
    },
    leader_status::{LeaderStatus, MessageStage},
    room::JobState,
    settings_view::Tab as SettingsTab,
};
use crate::theme::{Color, Theme};

/// Base beat of the transcript read, before the hardware throttling of `poll_every`.
const POLL_MS: u64 = 500;
/// Maximum validated workspace files listed in the context attachment popover.
pub(super) const ATTACH_FILE_CAP: usize = 80;
/// The chair chat attaches context with the same words.
pub(super) use words::{attach_error, attach_picker_failed, attach_prompt};

/// The chat of one pane.
struct Follow {
    state: ChatState,
    scroll: ScrollHandle,
    /// The transcript the session reported, `None` until it has.
    path: Option<PathBuf>,
    /// The reader of `path`. Only the background executor locks it.
    tail: Option<Arc<Mutex<TranscriptTail>>>,
    /// Tells this reader apart from an earlier one of the same room.
    generation: u64,
    progress: Progress,
    /// The live tail keeps advancing while the reader browses a bounded older window.
    history: Option<ChatState>,
    loading: bool,
    anchor: Cell<Option<(usize, Pixels)>>,
}

impl Follow {
    fn visible(&self) -> &ChatState {
        self.history.as_ref().unwrap_or(&self.state)
    }

    fn visible_mut(&mut self) -> &mut ChatState {
        self.history.as_mut().unwrap_or(&mut self.state)
    }

    fn prepend(&mut self, page: Earlier) {
        self.loading = false;
        if page.items.is_empty() {
            let state = self.visible_mut();
            state.before = page.before;
            mark_earlier(state);
            return;
        }
        let old = self.visible();
        let (top, offset) = self.scroll.logical_scroll_top();
        let mut history = old.prepend(page);
        history.drop_thinking(false);
        mark_earlier(&mut history);
        if let Some(index) = anchor_index(&old.rows(), top, &history.rows()) {
            self.scroll.scroll_to_top_of_item(index);
            self.anchor.set(Some((index, offset)));
        }
        self.history = Some(history);
    }
}

/// Puts the "Load earlier" row at the top of the column while the transcript has more before
/// what is shown. Returns whether that changed.
fn mark_earlier(state: &mut ChatState) -> bool {
    let more = state.before > 0;
    std::mem::replace(&mut state.earlier_history, more) != more
}

/// The first visible item can move into an activity fold when a page joins two runs.
fn anchor_index(old: &[ChatRow], top: usize, new: &[ChatRow]) -> Option<usize> {
    let id = match old.get(top)? {
        ChatRow::Item { id, .. } => id.clone(),
        ChatRow::Summary { items, .. } => row_id(&items[0]),
    };
    new.iter().position(|row| match row {
        ChatRow::Item { id: current, .. } => *current == id,
        ChatRow::Summary { items, .. } => items.iter().any(|item| row_id(item) == id),
    })
}

struct ReadJob {
    room: PathBuf,
    generation: u64,
    tail: Arc<Mutex<TranscriptTail>>,
    before: Option<u64>,
}

enum Read {
    Live(TailRead),
    Earlier(Result<Option<Earlier>, Unsupported>),
}

/// Why the last message of a pane was not confirmed.
struct SendError {
    reason: String,
    /// The `leader_input` request that may have reached the session, and that session. The same
    /// text is not sent there again until the person dismisses it.
    ambiguous: Option<(String, Target)>,
}

impl SendError {
    /// The request to offer dismissing: only while its own session is the `live` one.
    fn resendable(&self, live: Option<&Target>) -> Option<&str> {
        let (id, sent_to) = self.ambiguous.as_ref()?;
        live?.same_session(sent_to).then_some(id)
    }
}

/// The chat views of the leader panes.
#[derive(Default)]
pub(super) struct LeaderChats {
    /// The panes whose chat is on screen, by room.
    panes: HashMap<PathBuf, Follow>,
    editors: HashMap<PathBuf, Entity<Composer>>,
    drafts: ChatDrafts,
    errors: HashMap<PathBuf, SendError>,
    /// Context-attachment validation or picker errors, kept separate from send errors.
    attach_errors: HashMap<PathBuf, String>,
    /// Cached validated room-relative files for each room's context attachment menu.
    attach_files: HashMap<PathBuf, Vec<String>>,
    /// Rooms currently scanning workspace files for the attachment menu.
    attach_loading: HashSet<PathBuf>,
    /// Rooms with an open system file picker for context attachment.
    attach_picking: HashSet<PathBuf>,
    /// Per-room generation so stale background workspace scans are dropped.
    attach_generation: HashMap<PathBuf, u64>,
    /// The session each pane's latest delivery went to.
    sent_to: HashMap<PathBuf, Target>,
    /// The header button's choice, by room. It lasts until the app closes.
    chosen: HashMap<PathBuf, LeaderViewMode>,
    /// The transcript each pane's session last reported.
    transcripts: HashMap<PathBuf, PathBuf>,
    /// The panes that went back to their terminal, by room: the transcript that could not be
    /// shown and why. It holds until the session reports another one or the user asks again,
    /// so the view does not flip back and forth.
    fallbacks: HashMap<PathBuf, (PathBuf, Unsupported)>,
    /// Window width at the last render, for the bubble widths.
    window_width: f32,
    next_generation: u64,
    /// The reading task is alive.
    running: bool,
    task: Option<Task<()>>,
}

impl LeaderChats {
    pub(super) fn has_error(&self, room: &Path) -> bool {
        self.errors.contains_key(room)
    }

    /// Drops what belonged to the former session of the pane of `room`.
    pub(super) fn forget(&mut self, room: &Path) {
        self.panes.remove(room);
        self.transcripts.remove(room);
        self.fallbacks.remove(room);
        self.attach_errors.remove(room);
        self.attach_files.remove(room);
        self.attach_loading.remove(room);
        self.attach_picking.remove(room);
        self.attach_generation.remove(room);
    }

    fn sync_transcript(&mut self, room: &Path, status: &LeaderStatus) {
        let previous = self.transcripts.get(room).map(PathBuf::as_path);
        let path = status.follow_path(previous);
        if path == previous {
            return;
        }
        let path = path.map(Path::to_owned);
        self.fallbacks.remove(room);
        if let Some(path) = path {
            self.transcripts.insert(room.to_owned(), path);
        } else {
            self.transcripts.remove(room);
        }
    }

    pub(super) fn set_hide_content(&mut self, hide: bool) {
        for follow in self.panes.values_mut() {
            follow.state.hide_content = hide;
            if let Some(history) = &mut follow.history {
                history.hide_content = hide;
            }
        }
    }

    /// The readers to run in one beat.
    fn jobs(&self) -> Vec<ReadJob> {
        self.panes
            .iter()
            .filter_map(|(room, follow)| {
                let tail = follow.tail.clone()?;
                let before = follow.loading.then(|| follow.visible().before);
                Some(ReadJob {
                    room: room.clone(),
                    generation: follow.generation,
                    tail,
                    before,
                })
            })
            .collect()
    }
}

impl RoomiaApp {
    /// Whether the pane of `room` shows the chat view instead of its terminal.
    pub(super) fn shows_leader_chat(&self, room: &Path) -> bool {
        !self.shows_planning(room)
            && self.wants_leader_chat(room)
            && self.leader_chat_fallback(room).is_none()
    }

    /// Why the pane of `room` cannot show the chat of its current transcript.
    fn leader_chat_fallback(&self, room: &Path) -> Option<Unsupported> {
        let (path, reason) = self.leader_chats.fallbacks.get(room)?;
        (self.leader_chats.transcripts.get(room) == Some(path)).then_some(*reason)
    }

    /// The line over a terminal that stands in for the chat.
    pub(super) fn leader_chat_fallback_line(&self, room: &Path) -> Option<AnyElement> {
        let reason = self
            .leader_chat_fallback(room)
            .filter(|_| self.wants_leader_chat(room))?;
        let s = &self.theme.sizes;
        Some(
            div()
                .flex_none()
                .px(px(s.pad))
                .py(px(s.tiny))
                .text_size(px(s.text_small))
                .text_color(hsla(self.theme.colors.warn))
                .child(words::fallback(reason))
                .into_any_element(),
        )
    }

    /// Whether the pane of `room` is set to the chat view.
    fn wants_leader_chat(&self, room: &Path) -> bool {
        let Some(pane) = self.leaders.get(room) else {
            return false;
        };
        let of_room = match self.pane_details(room) {
            Some(Details::Ready(details)) => details.leader_view,
            _ => None,
        };
        view_mode(
            &pane.program,
            self.leader_chats.chosen.get(room).copied(),
            of_room,
            &self.settings.leader.view,
        ) == LeaderViewMode::Chat
    }

    /// The exact live session the composer of `room` can send to. Its only way to send is the
    /// terminal of a leader whose conversation it shows.
    fn leader_chat_target(&self, room: &Path) -> Option<Target> {
        let program = &self.leaders.get(room)?.program;
        match capabilities(program).delivery? {
            Delivery::Terminal => self.claude_target(room),
            Delivery::CodexQueue | Delivery::OpenCodeQueue => None,
        }
    }

    /// Matches the readers to the chat views on screen. Returns whether any remains.
    fn sync_leader_chats(&mut self) -> bool {
        for (room, pane) in &self.leaders {
            if let Some(status) = &pane.status {
                self.leader_chats.sync_transcript(room, status);
            }
        }
        self.leader_chats
            .transcripts
            .retain(|room, _| self.leaders.contains_key(room));
        self.leader_chats
            .fallbacks
            .retain(|room, _| self.leaders.contains_key(room));
        // The chair chat covers the panes.
        let wanted: Vec<PathBuf> = if self.shown_tab() == Tab::Leader && self.chat.is_none() {
            self.visible_pane_rooms()
                .into_iter()
                .filter(|room| self.shows_leader_chat(room))
                .collect()
        } else {
            Vec::new()
        };
        // Back to the terminal: it takes the keyboard again.
        if let Some(room) = self.shell.selected()
            && self.leader_chats.panes.contains_key(room)
            && !self.shows_leader_chat(room)
        {
            self.focus_pending = true;
        }
        self.leader_chats
            .panes
            .retain(|room, _| wanted.contains(room));
        for room in wanted {
            let path = self.leader_chats.transcripts.get(&room);
            let followed = self.leader_chats.panes.get(&room);
            if followed.is_some_and(|follow| follow.path.as_ref() == path) {
                continue;
            }
            self.leader_chats.next_generation += 1;
            let follow = Follow {
                state: self.previews.new_state(&room, LEADER_JOB, ""),
                scroll: ScrollHandle::new(),
                path: path.cloned(),
                tail: path.map(|path| Arc::new(Mutex::new(TranscriptTail::new(path)))),
                generation: self.leader_chats.next_generation,
                progress: Progress::Waiting,
                history: None,
                loading: false,
                anchor: Cell::default(),
            };
            let selected = self.shell.selected() == Some(room.as_path());
            if self.leader_chats.panes.insert(room, follow).is_none() && selected {
                // The terminal left the screen: the keyboard leaves it too.
                self.focus_pending = true;
            }
        }
        !self.leader_chats.panes.is_empty()
    }

    /// Starts the reading task when a chat view is on screen and none runs; called on render.
    /// No chat view means nothing is read.
    pub(super) fn drive_leader_chats(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.leader_chats.window_width = f32::from(window.viewport_size().width);
        let visible = self.sync_leader_chats();
        self.sync_leader_editors(window, cx);
        if !visible || self.leader_chats.running {
            return;
        }
        self.leader_chats.running = true;
        self.leader_chats.task = Some(cx.spawn(async move |this, cx| {
            let mut first = true;
            loop {
                if !first {
                    let Ok((every, presence)) = this.read_with(cx, |app, _| app.poll_wait(POLL_MS))
                    else {
                        return;
                    };
                    presence.pause(every, cx.background_executor()).await;
                }
                first = false;
                // A hidden window's chats are read when it returns, which also ends the pause.
                let Ok(visible) = this.read_with(cx, |app, _| app.presence.visible()) else {
                    return;
                };
                if !visible {
                    continue;
                }
                let jobs = this.update(cx, |app, _| {
                    let any = app.sync_leader_chats();
                    app.leader_chats.running = any;
                    any.then(|| app.leader_chats.jobs())
                });
                let Ok(Some(jobs)) = jobs else {
                    return;
                };
                for ReadJob {
                    room,
                    generation,
                    tail,
                    before,
                } in jobs
                {
                    let read = cx
                        .background_executor()
                        .spawn(async move {
                            let mut tail = tail.lock().unwrap_or_else(|poison| poison.into_inner());
                            match before {
                                Some(before) => Read::Earlier(tail.read_earlier(before)),
                                None => Read::Live(tail.read()),
                            }
                        })
                        .await;
                    let applied = this.update(cx, |app, cx| {
                        if app.apply_leader_read(&room, generation, read) {
                            cx.notify();
                        }
                    });
                    if applied.is_err() {
                        return;
                    }
                }
            }
        }));
    }

    fn sync_leader_editors(&mut self, window: &Window, cx: &mut Context<Self>) {
        let sendable: Vec<PathBuf> = self
            .leader_chats
            .panes
            .keys()
            .filter(|room| self.leader_chat_target(room).is_some())
            .cloned()
            .collect();
        let chats = &mut self.leader_chats;
        chats
            .editors
            .retain(|room, _| chats.panes.contains_key(room));
        chats
            .attach_errors
            .retain(|room, _| chats.panes.contains_key(room));
        chats
            .attach_files
            .retain(|room, _| chats.panes.contains_key(room));
        chats
            .attach_loading
            .retain(|room| chats.panes.contains_key(room));
        chats
            .attach_picking
            .retain(|room| chats.panes.contains_key(room));
        for room in chats.panes.keys() {
            // The draft belongs to the room's leader tab across restarts. Only a submitted
            // request binds to a particular provider session and launch generation.
            let key = DraftKey::new(room, LEADER_JOB);
            let pane = &self.leaders[room];
            let status = pane.status.as_ref();
            let disabled = if !pane.live() {
                Some(words::stopped().to_owned())
            } else if !sendable.contains(room) {
                Some(
                    pane.wake_unavailable
                        .clone()
                        .unwrap_or_else(|| terminal_words::message_no_session().to_owned()),
                )
            } else {
                None
            };
            let queued = chats
                .drafts
                .has_in_flight(&key)
                .then(|| words::queued().to_owned());
            let attach_files = chats.attach_files.get(room).cloned().unwrap_or_default();
            let attach_loading = chats.attach_loading.contains(room);
            let editor =
                chats.editors.entry(room.clone()).or_insert_with(|| {
                    let editor = cx.new(|cx| {
                        let mut editor = Composer::new(self.theme.clone(), self.fonts.clone(), cx);
                        editor.set_placeholder(words::placeholder(), cx);
                        editor.set_attach_enabled(true, cx);
                        editor
                    });
                    let model_room = room.clone();
                    cx.subscribe_in(
                        &editor,
                        window,
                        move |app, _, _: &OpenModelTerminal, window, cx| {
                            app.set_leader_view(&model_room, LeaderViewMode::Terminal, window, cx);
                        },
                    )
                    .detach();
                    let key_for_attach = key.clone();
                    let key = key.clone();
                    cx.subscribe(&editor, move |app, editor, event, cx| match event {
                        ComposerEvent::Changed => {
                            let state = editor.read(cx).state().clone();
                            let slot = app.leader_chats.drafts.composer_mut(&key);
                            if *slot != state {
                                *slot = state;
                                app.leader_chats.attach_errors.remove(key.room());
                            }
                        }
                        ComposerEvent::Send(text) => {
                            app.leader_chats.attach_errors.remove(key.room());
                            app.send_leader_chat(key.clone(), text, cx);
                        }
                    })
                    .detach();
                    cx.subscribe_in(&editor, window, move |app, _editor, event, window, cx| {
                        match event {
                            AttachEvent::Open => {
                                app.load_leader_attach_files(key_for_attach.room().to_owned(), cx);
                            }
                            AttachEvent::SelectFile(path) => {
                                app.attach_leader_file(
                                    key_for_attach.room().to_owned(),
                                    path.clone(),
                                    window,
                                    cx,
                                );
                            }
                            AttachEvent::Browse => {
                                app.browse_leader_attach_files(
                                    key_for_attach.room().to_owned(),
                                    window,
                                    cx,
                                );
                            }
                        }
                    })
                    .detach();
                    editor
                });
            let model_note =
                (!capabilities(&pane.program).selects_model).then(words::model_in_terminal);
            editor.update(cx, |editor, cx| {
                editor.set_theme(self.theme.clone(), self.fonts.clone(), cx);
                editor.set_leader(&pane.launch.account, &pane.program, cx);
                editor.set_model_note(model_note, cx);
                editor.set_attach_enabled(true, cx);
                editor.set_attach_files(attach_files, attach_loading, cx);
                editor.set_status(
                    status.and_then(|s| s.model.as_deref()).map(display_name),
                    status.map(|s| s.context).unwrap_or_default(),
                    cx,
                );
                let draft = chats.drafts.draft_text(&key).unwrap_or_default();
                if editor.text() != draft {
                    editor.set_text(draft, window, cx);
                }
                if editor.state().disabled_reason() != disabled.as_deref() {
                    editor.set_disabled(disabled, cx);
                }
                if editor.state().queued_label() != queued.as_deref() {
                    editor.set_queued_label(queued, cx);
                }
            });
        }
    }

    fn leader_workspace(&self, room: &Path) -> Option<PathBuf> {
        if let Some(Details::Ready(details)) = self.pane_details(room) {
            return Some(details.workspace.clone());
        }
        self.leaders
            .get(room)
            .map(|pane| pane.launch.workspace.clone())
    }

    fn load_leader_attach_files(&mut self, room: PathBuf, cx: &mut Context<Self>) {
        self.leader_chats.attach_errors.remove(&room);
        let Some(workspace) = self.leader_workspace(&room) else {
            self.leader_chats.attach_files.remove(&room);
            self.leader_chats.attach_loading.remove(&room);
            cx.notify();
            return;
        };
        let hints: Vec<String> = self
            .leader_chats
            .panes
            .get(&room)
            .map(|follow| {
                follow
                    .visible()
                    .timeline()
                    .link_files()
                    .iter()
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let next_gen = self
            .leader_chats
            .attach_generation
            .get(&room)
            .copied()
            .unwrap_or(0)
            + 1;
        self.leader_chats
            .attach_generation
            .insert(room.clone(), next_gen);
        self.leader_chats.attach_loading.insert(room.clone());
        if let Some(editor) = self.leader_chats.editors.get(&room) {
            let cached = self
                .leader_chats
                .attach_files
                .get(&room)
                .cloned()
                .unwrap_or_default();
            editor.update(cx, |editor, cx| editor.set_attach_files(cached, true, cx));
        }
        cx.spawn(async move |this, cx| {
            let files = cx
                .background_executor()
                .spawn(async move { list_workspace_files(&workspace, &hints, ATTACH_FILE_CAP) })
                .await;
            let _ = this.update(cx, |app, cx| {
                if app.leader_chats.attach_generation.get(&room) != Some(&next_gen)
                    || !app.leader_chats.panes.contains_key(&room)
                {
                    return;
                }
                app.leader_chats.attach_loading.remove(&room);
                app.leader_chats
                    .attach_files
                    .insert(room.clone(), files.clone());
                if let Some(editor) = app.leader_chats.editors.get(&room) {
                    editor.update(cx, |editor, cx| editor.set_attach_files(files, false, cx));
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn insert_validated_attachments(
        &mut self,
        room: &Path,
        valid: &[String],
        rejected: Option<AttachPathError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !valid.is_empty()
            && let Some(editor) = self.leader_chats.editors.get(room).cloned()
        {
            let inserted = editor.update(cx, |editor, cx| {
                editor.insert_context_files(valid, window, cx)
            });
            if inserted {
                let key = DraftKey::new(room, LEADER_JOB);
                *self.leader_chats.drafts.composer_mut(&key) = editor.read(cx).state().clone();
            }
        }
        if let Some(err) = rejected {
            self.leader_chats
                .attach_errors
                .insert(room.to_owned(), words::attach_error(err).to_owned());
        } else {
            self.leader_chats.attach_errors.remove(room);
        }
        self.focus_leader_composer(room, window, cx);
        cx.notify();
    }

    fn attach_leader_file(
        &mut self,
        room: PathBuf,
        relative: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.leader_workspace(&room) else {
            self.insert_validated_attachments(
                &room,
                &[],
                Some(AttachPathError::WorkspaceUnavailable),
                window,
                cx,
            );
            return;
        };
        cx.spawn_in(window, async move |this, cx| {
            let validated = cx
                .background_executor()
                .spawn(async move { validate_workspace_file(&workspace, Path::new(&relative)) })
                .await;
            let _ = this.update_in(cx, |app, window, cx| {
                if !app.leader_chats.panes.contains_key(&room) {
                    return;
                }
                match validated {
                    Ok(path) => {
                        app.insert_validated_attachments(&room, &[path], None, window, cx);
                    }
                    Err(err) => {
                        app.insert_validated_attachments(&room, &[], Some(err), window, cx);
                    }
                }
            });
        })
        .detach();
    }

    fn browse_leader_attach_files(
        &mut self,
        room: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.leader_chats.attach_picking.contains(&room) {
            return;
        }
        let Some(workspace) = self.leader_workspace(&room) else {
            self.insert_validated_attachments(
                &room,
                &[],
                Some(AttachPathError::WorkspaceUnavailable),
                window,
                cx,
            );
            return;
        };
        self.leader_chats.attach_picking.insert(room.clone());
        self.leader_chats.attach_errors.remove(&room);
        let picked = cx.prompt_for_paths(PathPromptOptions {
            starting_directory: None,
            files: true,
            directories: false,
            multiple: true,
            prompt: Some(words::attach_prompt().into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            enum PickOutcome {
                Cancelled,
                Picked {
                    valid: Vec<String>,
                    rejected: Option<AttachPathError>,
                },
                Failed,
            }
            let outcome = match picked.await {
                Ok(Ok(Some(paths))) if !paths.is_empty() => {
                    let (valid, rejected) = cx
                        .background_executor()
                        .spawn(async move { validate_workspace_files(&workspace, &paths) })
                        .await;
                    PickOutcome::Picked { valid, rejected }
                }
                Ok(Ok(_)) => PickOutcome::Cancelled,
                Ok(Err(_)) | Err(_) => PickOutcome::Failed,
            };
            let _ = this.update_in(cx, |app, window, cx| {
                app.leader_chats.attach_picking.remove(&room);
                if !app.leader_chats.panes.contains_key(&room) {
                    return;
                }
                match outcome {
                    PickOutcome::Cancelled => {
                        app.focus_leader_composer(&room, window, cx);
                        cx.notify();
                    }
                    PickOutcome::Picked { valid, rejected } => {
                        app.insert_validated_attachments(&room, &valid, rejected, window, cx);
                    }
                    PickOutcome::Failed => {
                        app.leader_chats
                            .attach_errors
                            .insert(room.clone(), words::attach_picker_failed().to_owned());
                        app.focus_leader_composer(&room, window, cx);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn send_leader_chat(&mut self, key: DraftKey, text: &str, cx: &mut Context<Self>) {
        let target = self.leader_chat_target(key.room());
        let chats = &mut self.leader_chats;
        let Some(send) = chats.drafts.enqueue(&key, text) else {
            return;
        };
        chats.errors.remove(key.room());
        chats.drafts.mark_queued(&key, send.id);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let store = Store::new(key.room());
            let result = cx
                .background_executor()
                .spawn(async move {
                    let target = target
                        .ok_or_else(|| (terminal_words::message_no_session().to_owned(), None))?;
                    let now = chrono::Utc::now();
                    // A send cut short by an app exit is ambiguous, not busy for ever.
                    store.expire(now).map_err(|e| (e.to_string(), None))?;
                    let id = format!("chat-{}-{}", now.timestamp_micros(), send.id.get());
                    let (request, is_new) = match store
                        .submit(&id, target.clone(), &send.text, now)
                        .map_err(|e| (e.to_string(), None))?
                    {
                        Submitted::New(request) => (request, true),
                        Submitted::Duplicate(request) => (request, false),
                    };
                    match request.state {
                        State::Queued | State::Unavailable { .. } => {
                            Ok((target, request.id, is_new))
                        }
                        State::Ambiguous { reason } => Err((
                            terminal_words::message_stage(&MessageStage::Unconfirmed)
                                .unwrap_or(reason),
                            Some((request.id, target)),
                        )),
                        _ => Err((terminal_words::message_busy().to_owned(), None)),
                    }
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                let result = result.and_then(|(target, id, is_new)| {
                    let delivered = if app.leader_chat_target(key.room()).as_ref() == Some(&target)
                    {
                        app.deliver_to_claude(key.room(), &id, cx)
                    } else {
                        Err(terminal_words::message_no_session())
                    };
                    if let Err(reason) = delivered {
                        // A duplicate can belong to an earlier delivery.
                        if is_new {
                            let store = Store::new(key.room());
                            cx.background_executor()
                                .spawn(async move {
                                    let _ = store.dismiss(&id, chrono::Utc::now());
                                })
                                .detach();
                        }
                        return Err((reason.to_owned(), None));
                    }
                    app.leader_chats
                        .sent_to
                        .insert(key.room().to_owned(), target);
                    let drafts = &mut app.leader_chats.drafts;
                    drafts.set_operation_id(&key, send.id, id);
                    drafts.mark_sending(&key, send.id);
                    Ok(())
                });
                if let Err((reason, ambiguous)) = result {
                    let error = SendError { reason, ambiguous };
                    app.restore_leader_message(&key, send.id, error, cx);
                }
            });
        })
        .detach();
    }

    fn restore_leader_message(
        &mut self,
        key: &DraftKey,
        id: SendId,
        error: SendError,
        cx: &mut Context<Self>,
    ) {
        let chats = &mut self.leader_chats;
        chats.drafts.mark_failed(key, id, &error.reason);
        chats.drafts.restore_to_composer(key, id);
        chats.errors.insert(key.room.clone(), error);
        cx.notify();
    }

    /// Gives up on the ambiguous request of `room`, so its restored draft can be sent again.
    fn dismiss_leader_message(&mut self, room: PathBuf, id: String, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let store = Store::new(&room);
            let dismissed = cx
                .background_executor()
                .spawn(async move { store.dismiss(&id, chrono::Utc::now()) })
                .await;
            let _ = this.update(cx, |app, cx| {
                match dismissed {
                    Ok(_) => {
                        app.leader_chats.errors.remove(&room);
                    }
                    Err(error) => {
                        if let Some(shown) = app.leader_chats.errors.get_mut(&room) {
                            shown.reason = error.to_string();
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Gives the keyboard to the composer of the chat of `room`. Returns whether there is one.
    pub(super) fn focus_leader_composer(
        &self,
        room: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(editor) = self.leader_chats.editors.get(room) else {
            return false;
        };
        let handle = editor.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
        true
    }

    pub(super) fn leader_chat_delivery(
        &mut self,
        room: &Path,
        operation: &str,
        stage: &MessageStage,
        cx: &mut Context<Self>,
    ) {
        let key = DraftKey::new(room, LEADER_JOB);
        let drafts = &mut self.leader_chats.drafts;
        let Some(id) = drafts
            .pending(&key)
            .iter()
            .find(|p| p.operation_id.as_deref() == Some(operation))
            .map(|p| p.id)
        else {
            return;
        };
        match stage {
            MessageStage::Sending | MessageStage::Held | MessageStage::Placed(_) => return,
            MessageStage::Acknowledged => {
                drafts.acknowledge(&key, id);
            }
            MessageStage::NotSent(_) | MessageStage::Unconfirmed => {
                if let Some(reason) = terminal_words::message_stage(stage) {
                    let ambiguous = self
                        .leader_chats
                        .sent_to
                        .get(room)
                        .filter(|_| matches!(stage, MessageStage::Unconfirmed))
                        .map(|sent_to| (operation.to_owned(), sent_to.clone()));
                    let error = SendError { reason, ambiguous };
                    self.restore_leader_message(&key, id, error, cx);
                }
            }
        }
        cx.notify();
    }

    /// Applies one read, unless its reader is gone. Returns whether the view changed.
    fn apply_leader_read(&mut self, room: &Path, generation: u64, read: Read) -> bool {
        let live = self.leader_state(room) == Some(true);
        let status = self.leaders.get(room).and_then(|pane| pane.status.as_ref());
        let Some(follow) = self
            .leader_chats
            .panes
            .get_mut(room)
            .filter(|follow| follow.generation == generation)
            .filter(|follow| {
                let path = follow.path.as_deref();
                status.is_none_or(|status| status.follow_path(path) == path)
            })
        else {
            return false;
        };
        let fallback = match read {
            Read::Earlier(_) if !follow.loading => return false,
            Read::Earlier(Ok(Some(page))) => {
                follow.prepend(page);
                return true;
            }
            Read::Earlier(Ok(None)) => {
                follow.loading = false;
                return true;
            }
            Read::Earlier(Err(reason)) => reason,
            Read::Live(read) => {
                if let Some(reason) = read.fallback {
                    reason
                } else {
                    if read.outcome.reset {
                        follow.history = None;
                        follow.anchor.set(None);
                        follow.loading = false;
                    }
                    let mut changed = follow.progress != read.progress;
                    follow.progress = read.progress;
                    changed |= follow.state.apply(read.outcome);
                    if read.before > follow.state.before {
                        follow.state.before = read.before;
                        changed = true;
                    }
                    changed |= follow.state.drop_thinking(live);
                    changed |= mark_earlier(&mut follow.state);
                    return changed;
                }
            }
        };
        // A reader without a path never runs.
        let Some(path) = follow.path.clone() else {
            return false;
        };
        self.leader_chats
            .fallbacks
            .insert(room.to_owned(), (path, fallback));
        true
    }

    /// What the task list of the leader's chat says about the jobs of `room`: those in a chair
    /// and those not finished.
    fn leader_tasks(&self, room: &Path, hide_content: bool) -> HashMap<String, TaskRow> {
        let details = if self.shell.selected() == Some(room) {
            self.shell.details()
        } else {
            self.center.last_details(room)
        };
        let Some(Details::Ready(details)) = details else {
            return HashMap::new();
        };
        details
            .chairs
            .iter()
            .filter_map(|chair| chair.job.as_ref())
            .chain(&details.jobs)
            .map(|job| {
                let row = TaskRow {
                    name: job.chair.map_or_else(|| job.agent.clone(), words::chair),
                    account: job.agent.clone(),
                    program: job.program.clone(),
                    title: if hide_content {
                        MASK.to_owned()
                    } else {
                        job.title.clone()
                    },
                    status: job.state.label(),
                    color: state_colors(&self.theme, job.state).0,
                    working: matches!(job.state, JobState::Working),
                };
                (job.id.clone(), row)
            })
            .collect()
    }

    /// The chat view of the pane of `room`, `None` while it shows the terminal.
    pub(super) fn leader_chat_body(
        &self,
        room: &Path,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let pane = self.leaders.get(room)?;
        let follow = self.leader_chats.panes.get(room)?;
        if !self.shows_leader_chat(room) {
            return None;
        }
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let sidebar = if self.sidebar_open {
            s.sidebar_width_at(self.leader_chats.window_width)
        } else {
            0.0
        };
        let pane_width =
            (self.leader_chats.window_width - sidebar).max(0.0) * self.pane_share(room);
        // Less the margins of the canvas, the pane and the chat box.
        let width =
            pane_width - 2.0 * (s.gap + s.tiny) - 2.0 * (s.pad_small + s.tiny) - 2.0 * s.pad_small;
        let this = cx.entity().downgrade();
        let key = room.to_owned();
        let emit: Emit = Rc::new(move |event, _, app| {
            let _ = this.update(app, |app, cx| app.leader_chat_event(&key, event, cx));
        });
        let model = pane
            .status
            .as_ref()
            .and_then(|status| status.model.as_deref())
            .map(display_name);
        let tasks = Rc::new(self.leader_tasks(room, follow.visible().hide_content));
        let ctx = ChatCtx {
            theme,
            fonts: &self.fonts,
            usable_width: width.max(0.0),
            agent_name: &pane.launch.account,
            prompt_name: Some(words::you()),
            model: model.as_deref(),
            tasks,
            frame: self.motion_frame.clone(),
            emit,
        };
        let note = |text: &'static str| {
            div()
                .flex_none()
                .px(px(s.pad))
                .py(px(s.tiny))
                .text_size(px(s.text_small))
                .text_color(hsla(c.faint))
                .child(text)
        };
        let state = follow.visible();
        // Only an older window needs a way back; it floats over the bottom of the column.
        let latest = follow.history.is_some().then(|| {
            div()
                .absolute()
                .bottom(px(s.pad))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(
                    button(theme, "leader-latest", words::latest(), true)
                        .on_click(ctx.click(ChatEvent::ScrollToBottom)),
                )
        });
        let status = match state.transcript_status(follow.progress) {
            TranscriptStatus::Waiting if follow.path.is_none() => Some(words::waiting()),
            TranscriptStatus::Waiting => Some(words::waiting_file()),
            TranscriptStatus::Incomplete => Some(words::incomplete()),
            TranscriptStatus::Activity => Some(words::activity()),
            TranscriptStatus::Empty => Some(words::empty()),
            TranscriptStatus::Messages => None,
        };
        Some(
            div()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .flex()
                .flex_col()
                .overflow_hidden()
                .when(follow.loading, |el| el.child(note(words::loading())))
                .when_some(status, |el, text| el.child(note(text)))
                .child(
                    div()
                        .relative()
                        .flex_1()
                        .min_h_0()
                        .flex()
                        .flex_col()
                        .overflow_hidden()
                        .when(!state.is_empty() || state.earlier_history, |el| {
                            el.child(chat_body(&ctx, state, &follow.scroll))
                        })
                        .children(latest)
                        .when_some(follow.anchor.take(), |el, (index, offset)| {
                            let scroll = follow.scroll.clone();
                            el.on_children_prepainted(move |_, window, _| {
                                // GPUI has aligned the row. Restore the pixels already
                                // scrolled inside it once the new row heights are known.
                                let Some(bounds) = scroll.bounds_for_item(index) else {
                                    return;
                                };
                                let mut position = scroll.offset();
                                let y = scroll.bounds().top() - bounds.top() + offset;
                                position.y = y.clamp(-scroll.max_offset().y, px(0.));
                                if position != scroll.offset() {
                                    scroll.set_offset(position);
                                    window.refresh();
                                }
                            })
                        }),
                )
                .child(
                    reading_column(div())
                        .flex_none()
                        .flex()
                        .flex_col()
                        .mt(px(8.))
                        .mb(px(21.))
                        .when_some(self.leader_chats.errors.get(room), |el, error| {
                            let live = self.leader_chat_target(room);
                            let resend = error.resendable(live.as_ref()).map(|id| {
                                let id = id.to_owned();
                                let room = room.to_owned();
                                button(theme, "leader-chat-resend", words::allow_resend(), false)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.focus_leader_composer(&room, window, cx);
                                        this.dismiss_leader_message(room.clone(), id.clone(), cx);
                                    }))
                            });
                            el.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(s.pad_small))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_size(px(s.text_small))
                                            .text_color(hsla(c.warn))
                                            .child(error.reason.clone()),
                                    )
                                    .children(resend),
                            )
                        })
                        .when_some(self.leader_chats.attach_errors.get(room), |el, error| {
                            el.child(
                                div()
                                    .flex_none()
                                    .text_size(px(s.text_small))
                                    .text_color(hsla(c.warn))
                                    .child(error.clone()),
                            )
                        })
                        .child(self.leader_chats.editors.get(room)?.clone()),
                )
                .into_any_element(),
        )
    }

    fn leader_chat_event(&mut self, room: &Path, event: ChatEvent, cx: &mut Context<Self>) {
        if event == ChatEvent::ToggleHideContent {
            self.toggle_hide_content();
            cx.notify();
            return;
        }
        if let ChatEvent::Open(target) = event {
            self.open_tag(room, target, cx);
            return;
        }
        let Some(follow) = self.leader_chats.panes.get_mut(room) else {
            return;
        };
        match event {
            ChatEvent::ToggleRow(id) => {
                follow.visible_mut().toggle(&id);
                cx.notify();
            }
            ChatEvent::LoadEarlier => {
                if !follow.loading && follow.visible().before > 0 {
                    follow.loading = true;
                    cx.notify();
                }
            }
            ChatEvent::ScrollToBottom => {
                follow.loading = false;
                follow.history = None;
                follow.anchor.set(None);
                follow.state.follow();
                follow.scroll.scroll_to_bottom();
                cx.notify();
            }
            ChatEvent::Scrolled => {
                if follow.history.is_some() {
                    return;
                }
                let before = (follow.state.follow_tail, follow.state.new_messages);
                report_scroll(&mut follow.state, &follow.scroll);
                if before != (follow.state.follow_tail, follow.state.new_messages) {
                    cx.notify();
                }
            }
            _ => {}
        }
    }

    /// The "more" button of the pane header and its menu, only while the chat view is on screen.
    pub(super) fn leader_more_button(
        &self,
        room: &Path,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if self.shows_planning(room) || !self.shows_leader_chat(room) {
            return None;
        }
        let hide_content = self.leader_chats.panes.get(room)?.visible().hide_content;
        let menu = LeaderMenu {
            editor: self.leader_chats.editors.get(room)?.clone(),
            theme: self.theme.clone(),
            font: self.fonts.ui.clone(),
            room: room.to_owned(),
            hide_content,
            room_settings: Rc::new(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.open_room_settings(window, cx);
            })),
            toggle_hide: Rc::new(cx.listener(|this, _: &ClickEvent, _, cx| {
                this.toggle_hide_content();
                cx.notify();
            })),
        };
        Some(menu.into_any_element())
    }

    /// Opens Settings on its Room tab.
    fn open_room_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.settings_open() {
            self.toggle_settings(window, cx);
        }
        if let Some(overlay) = self.settings_overlay.clone() {
            overlay.update(cx, |settings, cx| {
                settings.view.show_tab(SettingsTab::Room);
                // Reads what the Room page shows.
                settings.refresh_after_accounts(cx);
            });
        }
    }

    /// The pane header's segmented switch: the chat and the terminal view when there is a
    /// `program` to show, a divider, and Planning. Sizes are those of `.seg` in the mockup.
    pub(super) fn leader_view_button(
        &self,
        room: &Path,
        program: Option<&str>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let c = &self.theme.colors;
        let views = program.map(|program| self.leader_view_segments(room, program, cx));
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(2.))
            .p(px(3.))
            .rounded(px(self.theme.radii.card))
            .bg(hsla(c.sidebar))
            .when_some(views, |el, views| {
                el.children(views)
                    .child(div().w(px(1.)).h(px(16.)).mx(px(2.)).bg(hsla(c.line)))
            })
            .child(self.planning_view_button(room, cx))
            .into_any_element()
    }

    fn leader_view_segments(
        &self,
        room: &Path,
        program: &str,
        cx: &mut Context<Self>,
    ) -> [AnyElement; 2] {
        let supported = capabilities(program).reads_transcript;
        // Neither is selected while Planning is on screen.
        let shown = (!self.shows_planning(room)).then(|| {
            if supported && self.shows_leader_chat(room) {
                LeaderViewMode::Chat
            } else {
                LeaderViewMode::Terminal
            }
        });
        let chat_tip = if supported {
            words::show_chat()
        } else {
            words::claude_only()
        };
        let chat = self.leader_view_segment(
            room,
            LeaderViewMode::Chat,
            chat_tip,
            shown == Some(LeaderViewMode::Chat),
            supported,
            cx,
        );
        let terminal = self.leader_view_segment(
            room,
            LeaderViewMode::Terminal,
            words::show_terminal(),
            shown == Some(LeaderViewMode::Terminal),
            true,
            cx,
        );
        [chat, terminal]
    }

    fn leader_view_segment(
        &self,
        room: &Path,
        mode: LeaderViewMode,
        tip: &'static str,
        selected: bool,
        enabled: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.theme;
        let id = match mode {
            LeaderViewMode::Chat => "leader-view-chat",
            LeaderViewMode::Terminal => "leader-view-terminal",
        };
        let room = room.to_owned();
        self.view_segment(id, selected, enabled)
            .when(enabled, |el| {
                el.on_click(cx.listener(move |this, _, window, cx| {
                    this.set_leader_view(&room, mode, window, cx);
                }))
            })
            .tooltip(wrapped_tip(
                tip.into(),
                theme.clone(),
                self.fonts.ui.clone(),
                theme.sizes.chair_tooltip_width,
            ))
            .child(view_glyph(mode))
            .into_any_element()
    }

    /// One segment of the pane header's switch: padding, colours and selected fill. The caller
    /// adds the content and, when `enabled`, the click.
    pub(super) fn view_segment(
        &self,
        id: impl Into<gpui::ElementId>,
        selected: bool,
        enabled: bool,
    ) -> gpui::Stateful<gpui::Div> {
        let c = &self.theme.colors;
        // `--ink` and `--quiet` of the mockup.
        let ink = mix(c.text, c.accent_3, 0.73);
        let quiet = c.text.alpha(0.06);
        let hover = c.hover;
        div()
            .id(id)
            .flex()
            .flex_none()
            .items_center()
            .h(px(SEG_ICON + 8.))
            .px(px(10.))
            .py(px(4.))
            .rounded(px(self.theme.radii.button))
            .text_color(hsla(if selected { ink } else { c.muted }))
            .when(selected, |el| el.bg(hsla(hover)))
            .when(!enabled, |el| el.opacity(0.65))
            .when(enabled, |el| {
                el.cursor_pointer()
                    .when(!selected, |el| {
                        el.hover(move |style| style.text_color(hsla(ink)).bg(hsla(quiet)))
                    })
                    .active(move |style| style.bg(hsla(hover)))
            })
    }

    /// Shows the terminal of the pane of `room`, where the person has to act.
    pub(super) fn show_leader_terminal(&mut self, room: &Path, cx: &mut Context<Self>) {
        self.leader_chats
            .chosen
            .insert(room.to_owned(), LeaderViewMode::Terminal);
        if self.shell.selected() == Some(room) {
            self.focus_pending = true;
        }
        cx.notify();
    }

    fn set_leader_view(
        &mut self,
        room: &Path,
        next: LeaderViewMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.leave_planning(room);
        self.leader_chats.chosen.insert(room.to_owned(), next);
        // Asking for the chat again reads the transcript anew.
        if next == LeaderViewMode::Chat {
            self.leader_chats.fallbacks.remove(room);
        }
        if self.shell.selected() == Some(room) {
            self.focus_leader_pane(window, cx);
        }
        cx.notify();
    }
}

type Click = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

/// The "more" button of the leader pane's header and its menu.
#[derive(IntoElement)]
struct LeaderMenu {
    editor: Entity<Composer>,
    theme: Arc<Theme>,
    font: Font,
    room: PathBuf,
    hide_content: bool,
    room_settings: Click,
    toggle_hide: Click,
}

impl RenderOnce for LeaderMenu {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let key = SharedString::from(format!("leader-menu-{}", self.room.display()));
        let state = window.use_keyed_state(key, cx, |_, _| false);
        let open = *state.read(cx);
        let theme = self.theme;
        let c = &theme.colors;
        let radius = theme.radii.button;
        let hover = c.hover;
        let muted = c.muted;

        let toggle = state.clone();
        let button = div()
            .id("leader-options")
            .flex_none()
            .size(px(24.))
            .flex()
            .items_center()
            .justify_center()
            .gap(px(2.))
            .rounded(px(radius))
            .cursor_pointer()
            .hover(move |style| style.bg(hsla(hover)))
            .tooltip(tip(words::options().into(), theme.clone(), self.font))
            // On mouse down, like the menu's own outside click, so one press cannot reopen it.
            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                toggle.update(cx, |value, cx| {
                    *value = !open;
                    cx.notify();
                });
            })
            .children((0..3).map(|_| div().size(px(3.)).rounded_full().bg(hsla(muted))));

        let anchor = div().relative().flex_none().child(button);
        if !open {
            return anchor;
        }

        let close = |state: &Entity<bool>, cx: &mut App| {
            state.update(cx, |value, cx| {
                *value = false;
                cx.notify();
            });
        };
        let outside = state.clone();
        let context = state.clone();
        let editor = self.editor;
        let settings = state.clone();
        let room_settings = self.room_settings;
        let toggle_hide = self.toggle_hide;
        let menu = menu_surface(&theme)
            .id("leader-options-menu")
            .absolute()
            .top(gpui::relative(1.))
            .right_0()
            .mt(px(theme.sizes.tiny))
            .occlude()
            .on_mouse_down_out(move |_, _, cx| close(&outside, cx))
            .child(
                div()
                    .id("leader-context-window")
                    .px(px(10.))
                    .py(px(6.))
                    .rounded(px(radius))
                    .cursor_pointer()
                    .whitespace_nowrap()
                    .hover(move |style| style.bg(hsla(hover)))
                    .on_click(move |_, window, cx| {
                        close(&context, cx);
                        editor.update(cx, |editor, cx| editor.open_context(window, cx));
                    })
                    .child(words::context_window()),
            )
            .child(
                div()
                    .id("leader-room-settings")
                    .px(px(10.))
                    .py(px(6.))
                    .rounded(px(radius))
                    .cursor_pointer()
                    .whitespace_nowrap()
                    .hover(move |style| style.bg(hsla(hover)))
                    .on_click(move |event, window, cx| {
                        close(&settings, cx);
                        room_settings(event, window, cx);
                    })
                    .child(words::room_settings()),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(theme.sizes.icon_gap))
                    .px(px(10.))
                    .py(px(6.))
                    .whitespace_nowrap()
                    .child(words::hide_content())
                    .child(
                        switch(&theme, "leader-hide-content", self.hide_content)
                            .on_click(move |event, window, cx| toggle_hide(event, window, cx)),
                    ),
            );
        anchor.child(deferred(menu).with_priority(1))
    }
}

/// Centres `el` on the transcript's reading column, so what is under a chat lines up with it.
pub(super) fn reading_column(el: Div) -> Div {
    el.mx_auto().w(gpui::relative(0.96)).max_w(px(810.))
}

/// Side of the switch's icons.
const SEG_ICON: f32 = 15.0;

/// `color-mix(in srgb, a share, b)` for opaque colours.
fn mix(a: Color, b: Color, share: f32) -> Color {
    let channel =
        |a: u8, b: u8| (f32::from(a) * share + f32::from(b) * (1.0 - share)).round() as u8;
    Color {
        r: channel(a.r, b.r),
        g: channel(a.g, b.g),
        b: channel(a.b, b.b),
        a: 1.0,
    }
}

/// The mockup's `chat` and `terminal` icons (`design.js`, 24 unit box, stroke 1.7), drawn in the
/// text colour of the button so they follow its hover.
fn view_glyph(mode: LeaderViewMode) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let unit = SEG_ICON / 24.0;
            let o = |x: f32, y: f32| bounds.origin + point(px(x * unit), px(y * unit));
            let width = 1.7 * unit;
            let mut p =
                PathBuilder::stroke(px(width)).with_style(PathStyle::Stroke(StrokeOptions {
                    line_width: width,
                    line_cap: LineCap::Round,
                    line_join: LineJoin::Round,
                    miter_limit: 4.,
                }));
            match mode {
                LeaderViewMode::Chat => {
                    p.move_to(o(6., 4.));
                    p.line_to(o(18., 4.));
                    p.curve_to(o(21., 7.), o(21., 4.));
                    p.line_to(o(21., 16.));
                    p.curve_to(o(18., 18.), o(21., 18.));
                    p.line_to(o(9., 18.));
                    p.line_to(o(4., 21.));
                    p.line_to(o(4., 7.));
                    p.curve_to(o(6., 4.), o(4., 4.));
                    p.move_to(o(8., 9.));
                    p.line_to(o(17., 9.));
                    p.move_to(o(8., 13.));
                    p.line_to(o(13., 13.));
                }
                LeaderViewMode::Terminal => {
                    p.move_to(o(3., 4.));
                    p.line_to(o(21., 4.));
                    p.line_to(o(21., 20.));
                    p.line_to(o(3., 20.));
                    p.line_to(o(3., 4.));
                    p.move_to(o(7., 9.));
                    p.line_to(o(10., 12.));
                    p.line_to(o(7., 15.));
                    p.move_to(o(13., 15.));
                    p.line_to(o(17., 15.));
                }
            }
            if let Ok(path) = p.build() {
                let color = window.text_style().color;
                window.paint_path(path, color);
            }
        },
    )
    .size(px(SEG_ICON))
    .flex_none()
}

mod words {
    use roomia_core::chat::transcript::Unsupported;
    use roomia_i18n::t;

    pub fn chair(n: usize) -> String {
        t("chat.chair", "Chair {n}").replace("{n}", &n.to_string())
    }

    pub fn fallback(reason: Unsupported) -> String {
        let reason = match reason {
            Unsupported::Unreadable => t(
                "leader_chat.unreadable",
                "The conversation transcript cannot be read",
            ),
            Unsupported::Malformed => t(
                "leader_chat.fallback.malformed",
                "A transcript record is damaged",
            ),
            Unsupported::TooLarge => t(
                "leader_chat.fallback.too_large",
                "A transcript record is too large to read",
            ),
            Unsupported::TooLong => t(
                "leader_chat.fallback.too_long",
                "A message is too long to show in full",
            ),
            Unsupported::UnknownRecord => t(
                "leader_chat.fallback.unknown_record",
                "The transcript has a record the chat does not know",
            ),
            Unsupported::UnknownContent => t(
                "leader_chat.fallback.unknown_content",
                "A message has content the chat does not know",
            ),
            Unsupported::Mismatch => t(
                "leader_chat.fallback.mismatch",
                "A message would not match the original",
            ),
            Unsupported::Interactive => t(
                "leader_chat.fallback.interactive",
                "Claude Code asked something only the terminal shows",
            ),
            Unsupported::ShellCommand => t(
                "leader_chat.fallback.shell_command",
                "A ! command was run, which the chat does not show",
            ),
            Unsupported::Attachment => t(
                "leader_chat.fallback.attachment",
                "A message has an attachment the chat cannot show",
            ),
        };
        t("leader_chat.fallback", "Showing the terminal. {reason}.").replace("{reason}", reason)
    }

    pub fn allow_resend() -> &'static str {
        t("leader_chat.allow_resend", "Allow sending again")
    }
    pub fn model_in_terminal() -> &'static str {
        t(
            "leader_chat.model_in_terminal",
            "Change the model in the terminal",
        )
    }
    pub fn placeholder() -> &'static str {
        t("leader_chat.placeholder", "Message the leader…")
    }
    pub fn queued() -> &'static str {
        t("leader_chat.queued", "Queued")
    }
    pub fn stopped() -> &'static str {
        t("leader_chat.stopped", "The leader has stopped.")
    }
    pub fn waiting() -> &'static str {
        t(
            "leader_chat.waiting",
            "Waiting for Claude Code to report this session. The chat needs `roomia statusline` as its status line.",
        )
    }
    pub fn empty() -> &'static str {
        t("leader_chat.empty", "No messages yet")
    }
    pub fn activity() -> &'static str {
        t(
            "leader_chat.activity",
            "Only activity in this part of the conversation",
        )
    }
    pub fn incomplete() -> &'static str {
        t("leader_chat.incomplete", "Transcript read incomplete")
    }
    pub fn context_window() -> &'static str {
        t("composer.context", "Context window")
    }
    pub fn options() -> &'static str {
        t("leader_chat.options", "Leader options")
    }
    pub fn room_settings() -> &'static str {
        t("leader_chat.room_settings", "Room settings")
    }
    pub fn hide_content() -> &'static str {
        t("widget_chat.hide_content", "Hide content")
    }
    pub fn latest() -> &'static str {
        t("leader_chat.latest", "Jump to latest")
    }
    pub fn loading() -> &'static str {
        t("leader_chat.loading", "Loading earlier messages…")
    }
    pub fn waiting_file() -> &'static str {
        t(
            "leader_chat.waiting_file",
            "Waiting for the conversation transcript",
        )
    }
    pub fn you() -> &'static str {
        t("leader_chat.you", "You")
    }
    pub fn show_chat() -> &'static str {
        t("leader_chat.show_chat", "Show as chat")
    }
    pub fn show_terminal() -> &'static str {
        t("leader_chat.show_terminal", "Show the terminal")
    }
    pub fn claude_only() -> &'static str {
        t(
            "leader_chat.claude_only",
            "The chat view works only with Claude Code in this version",
        )
    }
    pub fn attach_prompt() -> &'static str {
        t(
            "leader_chat.attach_prompt",
            "Choose files from this room's workspace",
        )
    }
    pub fn attach_picker_failed() -> &'static str {
        t(
            "leader_chat.attach_picker_failed",
            "Could not open the file picker.",
        )
    }
    pub fn attach_error(error: super::AttachPathError) -> &'static str {
        match error {
            super::AttachPathError::WorkspaceUnavailable => t(
                "leader_chat.attach_workspace_unavailable",
                "This room's workspace is unavailable.",
            ),
            super::AttachPathError::OutsideWorkspace => t(
                "leader_chat.attach_outside",
                "Only files inside this room's workspace can be attached.",
            ),
            super::AttachPathError::NotAFile => t(
                "leader_chat.attach_not_a_file",
                "Choose an existing file inside this room's workspace.",
            ),
            super::AttachPathError::InvalidReference => t(
                "leader_chat.attach_invalid_ref",
                "That file path cannot be attached as a context reference.",
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::job_read::ReadOutcome;
    use roomia_core::chat::{ChatItem, ChatKind, CommandStatus};

    #[test]
    fn the_composer_column_matches_the_transcript_column() {
        let mut column = reading_column(div());
        let style = column.style();
        assert_eq!(style.size.width, Some(gpui::relative(0.96).into()));
        assert_eq!(style.max_size.width, Some(px(810.).into()));
        assert_eq!(style.margin.left, Some(gpui::Length::Auto));
        assert_eq!(style.margin.right, Some(gpui::Length::Auto));
    }

    #[test]
    fn a_session_switch_expires_the_old_terminal_fallback_while_waiting_for_a_path() {
        let mut chats = LeaderChats::default();
        let room = Path::new("room");
        let root = if cfg!(windows) { "C:" } else { "" };
        let path = PathBuf::from(format!("{root}/t/old.jsonl"));
        chats.transcripts.insert(room.to_owned(), path.clone());
        chats
            .fallbacks
            .insert(room.to_owned(), (path, Unsupported::Mismatch));

        let pending = LeaderStatus::parse(br#"{"session_id":"new"}"#).unwrap();
        chats.sync_transcript(room, &pending);
        assert!(!chats.transcripts.contains_key(room));
        assert!(!chats.fallbacks.contains_key(room));
    }

    #[test]
    fn an_uncertain_message_is_resendable_only_in_its_own_session() {
        let target = |session: &str, generation| Target {
            program: "claude".into(),
            session_id: session.into(),
            generation,
        };
        let error = SendError {
            reason: "unconfirmed".into(),
            ambiguous: Some(("request".into(), target("a", 1))),
        };
        // A relaunch that resumes the session is still that session.
        assert_eq!(error.resendable(Some(&target("a", 2))), Some("request"));
        assert_eq!(error.resendable(Some(&target("b", 1))), None);
        assert_eq!(error.resendable(None), None);
    }

    #[test]
    fn the_scroll_anchor_survives_a_new_activity_fold() {
        let command = |id: &str| ChatItem {
            job_id: LEADER_JOB.into(),
            offset: 0,
            event_id: Some(id.into()),
            kind: ChatKind::Command {
                command: "ls".into(),
                status: CommandStatus::Completed,
                exit_code: Some(0),
                deviation: false,
            },
        };
        let mut state = ChatState::new("/room", LEADER_JOB, "");
        state.apply(ReadOutcome {
            items: vec![command("current")],
            ..Default::default()
        });
        let earlier = state.prepend(Earlier {
            items: vec![
                ChatItem {
                    kind: ChatKind::LeaderMessage {
                        text: "question".into(),
                    },
                    ..command("question")
                },
                command("previous"),
            ],
            before: 0,
        });
        assert_eq!(anchor_index(&state.rows(), 0, &earlier.rows()), Some(1));
    }

    #[test]
    fn attach_validation_errors_do_not_expose_unrelated_paths_and_forget_clears_attach_state() {
        let mut chats = LeaderChats::default();
        let room = Path::new("/rooms/a");
        chats
            .attach_files
            .insert(room.to_owned(), vec!["src/main.rs".into()]);
        chats.attach_loading.insert(room.to_owned());
        chats.attach_picking.insert(room.to_owned());
        chats.attach_generation.insert(room.to_owned(), 3);
        chats.attach_errors.insert(
            room.to_owned(),
            words::attach_error(AttachPathError::OutsideWorkspace).to_owned(),
        );
        for err in [
            AttachPathError::WorkspaceUnavailable,
            AttachPathError::OutsideWorkspace,
            AttachPathError::NotAFile,
            AttachPathError::InvalidReference,
        ] {
            let msg = words::attach_error(err);
            assert!(!msg.is_empty());
            assert!(!msg.contains("/etc"));
            assert!(!msg.contains(".."));
        }
        chats.forget(room);
        assert!(!chats.attach_files.contains_key(room));
        assert!(!chats.attach_loading.contains(room));
        assert!(!chats.attach_picking.contains(room));
        assert!(!chats.attach_generation.contains_key(room));
        assert!(!chats.attach_errors.contains_key(room));
    }
}
