//! Sign in: logs in to the AI provider CLIs. It opens once per app start on first run or with no
//! account signed in, and from Accounts later. A provider's login runs in an embedded terminal
//! (to copy its URL); the app only polls its exit-code state (`state::login`), never its text.

use std::path::PathBuf;

use gpui::{
    AnyElement, Context, Entity, Focusable, FontWeight, KeyDownEvent, MouseButton, ParentElement,
    SharedString, Styled, Subscription, Task, Window, div, prelude::*, px, relative,
};
use roomia_core::instances::{Agent, LoginCheck, LoginState};
use roomia_term::{
    Exit, Session, SpawnOptions,
    element::{TerminalEvent, TerminalView},
    pty::GridSize,
};

use super::{
    RoomiaApp,
    terminal::{exit_text, terminal_config},
    widgets::{
        Icon, agent_icon, button, disabled, hsla, icon, modal_backdrop, modal_buttons, modal_card,
        modal_title, pressable, tip,
    },
};
use crate::{
    state::{
        icon_style,
        login::{self, Flow, LoginLaunch, Phase, Provider, Scope, Target, WorkerLogin},
        settings::ms,
    },
    theme::{Color, Theme},
};

/// Width of the account-list dialog, matching the mockup's standard modal (`510px` with room for
/// provider action labels without wrapping).
const LIST_DIALOG_WIDTH: f32 = 540.0;
/// Width of the terminal waiting view so login URLs and CLI prompts remain readable.
const WAITING_DIALOG_WIDTH: f32 = 640.0;

/// Accent colour of a provider icon, matching the sidebar quota palette roles.
fn provider_color(theme: &Theme, program: &str) -> Color {
    match program {
        "claude" => theme.colors.coral,
        "codex" => theme.colors.teal,
        "agy" | "gemini" => theme.colors.blue,
        "opencode" => theme.colors.purple,
        _ => theme.tint(program),
    }
}

/// Clicking the scrim or pressing Escape only dismisses the list view; while an embedded login
/// terminal runs, dismissal requires an explicit Back or Close button click.
fn can_dismiss_login(waiting: bool) -> bool {
    !waiting
}

/// User-facing strings for the Sign in dialog, routed through `roomia_i18n::t`.
mod text {
    use roomia_i18n::t;

    pub fn could_not_start(error: &dyn std::fmt::Display) -> String {
        t(
            "login.could_not_start",
            "Could not start the login: {error}",
        )
        .replace("{error}", &error.to_string())
    }
    pub fn checking() -> &'static str {
        t("login.checking", "Checking...")
    }
    pub fn intro() -> &'static str {
        t(
            "login.intro",
            "Sign in to the AI providers your rooms will call. Each runs its own login.",
        )
    }
    pub fn check_again() -> &'static str {
        t("login.check_again", "Check again")
    }
    pub fn close() -> &'static str {
        t("login.close", "Close")
    }
    pub fn continue_label() -> &'static str {
        t("login.continue", "Continue")
    }
    pub fn signed_in_note(agent: &str) -> String {
        t("login.signed_in_note", "{agent} is signed in.").replace("{agent}", agent)
    }
    pub fn waiting_note(agent: &str) -> String {
        t(
            "login.waiting_note",
            "Finish the {agent} login in the terminal below. If no browser opens, copy the URL \
             it prints into one.",
        )
        .replace("{agent}", agent)
    }
    pub fn exited_note(exit: &str) -> String {
        t(
            "login.exited_note",
            "The login program {exit}. Still checking; press Back to try again.",
        )
        .replace("{exit}", exit)
    }
    pub fn back() -> &'static str {
        t("login.back", "Back")
    }
    pub fn add_another() -> &'static str {
        t("login.add_another", "Add another account")
    }
    pub fn done() -> &'static str {
        t("login.done", "Done")
    }
    pub fn worker_title() -> &'static str {
        t("login.worker_title", "Worker logins")
    }
    pub fn worker_intro() -> &'static str {
        t(
            "login.worker_intro",
            "A worker login is for the agents your rooms call. Signed in, they run with the \
             permissions and settings of the worker folder, not your own.",
        )
    }
    pub fn worker_state(state: super::LoginState) -> &'static str {
        match state {
            super::LoginState::LoggedIn => t("login.worker_signed_in", "Signed in"),
            super::LoginState::LoggedOut => t("login.worker_signed_out", "Not signed in"),
            super::LoginState::Unknown => t("login.worker_unknown", "Cannot tell"),
        }
    }
    pub fn worker_sign_in() -> &'static str {
        t("login.worker_sign_in", "Sign in")
    }
    pub fn worker_unreadable(error: &str) -> String {
        t(
            "login.worker_unreadable",
            "Cannot read the worker logins: {error}",
        )
        .replace("{error}", error)
    }
    pub fn worker_signed_in_note(account: &str) -> String {
        t(
            "login.worker_signed_in_note",
            "The worker login of {account} is signed in.",
        )
        .replace("{account}", account)
    }
    pub fn worker_waiting_note(account: &str) -> String {
        t(
            "login.worker_waiting_note",
            "Finish the worker login of {account} in the terminal below. Called agents will use \
             it, with the worker folder's permissions and settings, not your own. If no browser \
             opens, copy the URL it prints into one.",
        )
        .replace("{account}", account)
    }
}

/// The open screen.
pub(super) struct LoginScreen {
    /// The providers as last read; `None` until the first read is in.
    providers: Option<Vec<Provider>>,
    /// The worker logins as last read; `None` until the first read is in.
    workers: Option<Result<Vec<WorkerLogin>, String>>,
    /// Counts reads, so an older read never replaces a newer one.
    read_id: u64,
    read: Option<Task<()>>,
    /// The waiting view, while a login runs.
    waiting: Option<Waiting>,
    /// Why the last login could not start.
    error: Option<String>,
    focus: gpui::FocusHandle,
    /// Take the keys next frame (opened from Settings, which has no handle on this one).
    focus_pending: bool,
}

/// A login running in the embedded terminal.
struct Waiting {
    agent: Agent,
    target: Target,
    display: String,
    view: Entity<TerminalView>,
    /// The shell on the PTY, the session leader of the login program.
    pid: Option<u32>,
    exit: Option<Exit>,
    phase: Phase,
    _poll: Task<()>,
    _events: Subscription,
    _quit: Subscription,
}

impl RoomiaApp {
    /// At start: open the screen once when this is a first run or no account is signed in.
    pub(super) fn watch_login_start(window: &Window, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn_in(window, async move |this, cx| {
            let opens = cx
                .background_executor()
                .spawn(async move {
                    let first_run = roomia_core::profile::setup::first_run().unwrap_or(false);
                    let states = Scope::new(None).states(LoginCheck::UseCache);
                    login::opens_on_start(first_run, &states)
                })
                .await;
            if opens {
                let _ = this.update_in(cx, |this, window, cx| {
                    if this.login.is_none() {
                        this.open_login(cx);
                        this.sync_login_focus(window, cx);
                    }
                });
            }
        })
    }

    /// Show the Sign in screen (the Accounts buttons, and the start check).
    pub(super) fn open_login(&mut self, cx: &mut Context<Self>) {
        self.dropdown.close();
        let screen = self.login.get_or_insert_with(|| LoginScreen {
            providers: None,
            workers: None,
            read_id: 0,
            read: None,
            waiting: None,
            error: None,
            focus: cx.focus_handle(),
            focus_pending: false,
        });
        screen.focus_pending = screen.waiting.is_none();
        self.read_login(LoginCheck::UseCache, cx);
        cx.notify();
    }

    /// Called from the render: give the screen the keys when it asked for them.
    pub(super) fn sync_login_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(screen) = &mut self.login
            && screen.focus_pending
        {
            screen.focus_pending = false;
            screen.focus.focus(window, cx);
        }
    }

    fn login_room(&self) -> Option<PathBuf> {
        self.shell.selected().map(Into::into)
    }

    /// Read every account's state again, on the background executor.
    fn read_login(&mut self, check: LoginCheck, cx: &mut Context<Self>) {
        let room = self.login_room();
        let Some(screen) = &mut self.login else {
            return;
        };
        screen.read_id += 1;
        let id = screen.read_id;
        screen.read = Some(cx.spawn(async move |this, cx| {
            let (states, workers) = cx
                .background_executor()
                .spawn(async move {
                    let scope = Scope::new(room.as_deref());
                    (scope.states(check), scope.workers(check))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(screen) = &mut this.login
                    && screen.read_id == id
                {
                    screen.providers = Some(login::providers(&states));
                    screen.workers = Some(workers);
                    screen.read = None;
                    cx.notify();
                }
            });
        }));
    }

    /// Close the screen, ending a login still running, and remember that it was seen.
    fn close_login(&mut self, cx: &mut Context<Self>) {
        let _ = roomia_core::profile::setup::mark_sign_in_seen();
        self.end_login_terminal(cx);
        self.login = None;
        self.focus_pending = true;
        cx.notify();
    }

    /// Leave the waiting view for the list, ending its terminal.
    fn login_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.end_login_terminal(cx);
        if let Some(screen) = &self.login {
            screen.focus.focus(window, cx);
        }
        self.read_login(LoginCheck::UseCache, cx);
        cx.notify();
    }

    /// End the waiting view's program: its process tree gets `SIGHUP`, then is killed after the
    /// leader grace. The terminal is kept until then.
    fn end_login_terminal(&mut self, cx: &mut Context<Self>) {
        let Some(waiting) = self.login.as_mut().and_then(|screen| screen.waiting.take()) else {
            return;
        };
        let Waiting {
            view, pid, exit, ..
        } = waiting;
        let Some(pid) = pid.filter(|_| exit.is_none()) else {
            return;
        };
        let grace = ms(self.settings.leader.end_grace_ms);
        let ending = cx
            .background_executor()
            .spawn(async move { roomia_term::reap::end(&[pid], grace) });
        cx.spawn(async move |_, _| {
            let left = ending.await;
            if !left.is_empty() {
                eprintln!("login processes still running: {left:?}");
            }
            drop(view);
        })
        .detach();
    }

    /// A click on a provider: run its login in the embedded terminal.
    fn start_login(
        &mut self,
        agent: Agent,
        flow: Flow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let roomia = match &self.roomia {
            Ok(path) => path.clone(),
            Err(error) if flow == Flow::Additional => {
                if let Some(screen) = &mut self.login {
                    screen.error = Some(error.clone());
                }
                cx.notify();
                return;
            }
            // The provider's own login does not need roomia.
            Err(_) => PathBuf::from("roomia"),
        };
        self.end_login_terminal(cx);
        let room = self.login_room();
        cx.spawn_in(window, async move |this, cx| {
            let (launch, cwd) = cx
                .background_executor()
                .spawn(async move {
                    let scope = Scope::new(room.as_deref());
                    let taken = match flow {
                        Flow::Additional => scope.taken_names(),
                        Flow::Primary => Vec::new(),
                    };
                    let home = roomia_platform::dirs::home();
                    (login::launch(agent, flow, &roomia, &taken), home)
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this
                    .login
                    .as_ref()
                    .is_some_and(|screen| screen.waiting.is_none())
                {
                    this.spawn_login(launch, cwd, window, cx);
                }
            });
        })
        .detach();
    }

    /// A click on a worker login: run `roomia worker login` in the embedded terminal.
    fn start_worker_login(
        &mut self,
        agent: Agent,
        account: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let launch = match &self.roomia {
            Ok(roomia) => login::worker_launch(agent, account, roomia),
            Err(error) => {
                if let Some(screen) = &mut self.login {
                    screen.error = Some(error.clone());
                }
                cx.notify();
                return;
            }
        };
        self.end_login_terminal(cx);
        self.spawn_login(launch, roomia_platform::dirs::home(), window, cx);
    }

    fn spawn_login(
        &mut self,
        launch: LoginLaunch,
        cwd: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let config = terminal_config(&self.theme, self.auto.knobs(), cx);
        // The home folder, with no room: `roomia account add` then makes an account every room
        // can use rather than one linked to the room the app shows.
        let options = SpawnOptions {
            cwd,
            answers: config.answers(),
            settings: config.settings,
            size: GridSize::new(100, 24),
            ..SpawnOptions::default()
        };
        let (session, updates) = match Session::spawn(&launch.program, &options) {
            Ok(started) => started,
            Err(error) => {
                if let Some(screen) = &mut self.login {
                    screen.error = Some(text::could_not_start(&error));
                }
                cx.notify();
                return;
            }
        };
        let pid = session.pid();
        let view = cx.new(|cx| TerminalView::new(session, updates, config, cx));
        let events = cx.subscribe(&view, |this, emitter, event: &TerminalEvent, cx| {
            if let TerminalEvent::Exited(exit) = event
                && let Some(waiting) = this
                    .login
                    .as_mut()
                    .and_then(|screen| screen.waiting.as_mut())
                && waiting.view == emitter
            {
                waiting.exit = Some(exit.clone());
                cx.notify();
            }
        });
        // A quit skips Back: still leave no login program behind.
        let quit = cx.on_app_quit(|this, _| {
            if let Some(waiting) = this.login.as_ref().and_then(|s| s.waiting.as_ref())
                && let (Some(pid), None) = (waiting.pid, &waiting.exit)
            {
                roomia_term::reap::end(&[pid], ms(this.settings.terminal.quit_grace_ms));
            }
            async {}
        });
        let poll = Self::poll_login(launch.agent, launch.target.clone(), self.login_room(), cx);
        view.read(cx).focus_handle(cx).focus(window, cx);
        if let Some(screen) = &mut self.login {
            screen.error = None;
            screen.waiting = Some(Waiting {
                agent: launch.agent,
                target: launch.target,
                display: launch.display,
                view,
                pid,
                exit: None,
                phase: Phase::Waiting,
                _poll: poll,
                _events: events,
                _quit: quit,
            });
        }
        cx.notify();
    }

    /// Every [`login::POLL_EVERY`], check the watched account now; stop once it is signed in.
    /// The task is dropped with the waiting view, which ends the loop.
    fn poll_login(
        agent: Agent,
        target: Target,
        room: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(login::POLL_EVERY).await;
                let (target, room) = (target.clone(), room.clone());
                let state = cx
                    .background_executor()
                    .spawn(async move { Scope::new(room.as_deref()).target_state(agent, &target) })
                    .await;
                let Ok(done) = this.update(cx, |this, cx| {
                    let Some(waiting) = this
                        .login
                        .as_mut()
                        .and_then(|screen| screen.waiting.as_mut())
                    else {
                        return true;
                    };
                    let next = login::poll_step(waiting.phase, state);
                    let done = next == Phase::SignedIn;
                    if next != waiting.phase {
                        waiting.phase = next;
                        this.read_login(LoginCheck::UseCache, cx);
                        cx.notify();
                    }
                    done
                }) else {
                    break;
                };
                if done {
                    break;
                }
            }
        })
    }

    fn login_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        // The terminal has its own keys; Escape belongs to the login program there.
        let Some(screen) = &self.login else {
            return;
        };
        if !can_dismiss_login(screen.waiting.is_some()) {
            return;
        }
        cx.stop_propagation();
        if event.keystroke.key == "escape" {
            self.close_login(cx);
        }
    }

    pub(super) fn login_overlay(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let screen = self.login.as_ref()?;
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let waiting = screen.waiting.as_ref();
        let width = if waiting.is_some() {
            WAITING_DIALOG_WIDTH
        } else {
            LIST_DIALOG_WIDTH
        };
        let (title_text, title_signed) = match waiting {
            Some(waiting) if waiting.phase == Phase::SignedIn => (login::SIGNED_IN_TITLE, true),
            Some(_) => (login::WAITING_TITLE, false),
            None => (login::TITLE, false),
        };
        let header = self.login_header(title_text, title_signed, cx);
        let (body, footer) = match waiting {
            Some(waiting) => (
                self.login_waiting_body(waiting, cx),
                self.login_waiting_footer(waiting, cx),
            ),
            None => {
                let providers = screen
                    .providers
                    .clone()
                    .unwrap_or_else(|| login::providers(&[]));
                let can_continue = login::can_continue(&providers);
                (
                    self.login_list_body(screen, &providers, can_continue, cx),
                    self.login_list_footer(can_continue, cx),
                )
            }
        };
        let focus = screen.focus.clone();
        let focus_on_click = waiting.is_none();
        let card = modal_card(theme, width)
            .max_w_full()
            .max_h(relative(0.9))
            .min_h_0()
            .overflow_hidden()
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                if focus_on_click {
                    focus.focus(window, cx);
                }
                cx.stop_propagation();
            })
            .child(header)
            .child(body)
            .when_some(screen.error.clone(), |el, error| {
                el.child(
                    div()
                        .id("login-error")
                        .flex_none()
                        .max_h(px(96.))
                        .overflow_y_scroll()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.bad))
                        .child(error),
                )
            })
            .child(footer);
        Some(
            modal_backdrop(theme, "login-screen")
                .p(px(s.pad))
                .track_focus(&screen.focus)
                .on_key_down(
                    cx.listener(|this, event: &KeyDownEvent, _, cx| this.login_key(event, cx)),
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        let waiting = this
                            .login
                            .as_ref()
                            .is_some_and(|screen| screen.waiting.is_some());
                        if can_dismiss_login(waiting) {
                            this.close_login(cx);
                        }
                    }),
                )
                // Keep clicks and scrolls from reaching the window under the screen.
                .occlude()
                .child(card)
                .into_any_element(),
        )
    }

    fn login_header(
        &self,
        text: impl Into<SharedString>,
        signed: bool,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let title = div()
            .flex_1()
            .min_w_0()
            .truncate()
            .text_color(hsla(if signed { c.good } else { c.ink }))
            .child(text.into());
        let close = pressable(
            div()
                .id("login-header-close")
                .flex_none()
                .size(px(s.button))
                .rounded(px(theme.radii.button))
                .flex()
                .items_center()
                .justify_center(),
            theme,
            theme.radii.button,
        )
        .tooltip(tip(
            text::close().into(),
            self.theme.clone(),
            self.fonts.ui.clone(),
        ))
        .child(icon(Icon::Close, s.icon, c.faint))
        .on_click(cx.listener(|this, _, _, cx| this.close_login(cx)));
        modal_title(theme, title)
            .flex()
            .items_center()
            .justify_between()
            .gap(px(s.pad_small))
            .child(close)
    }

    fn login_list_body(
        &self,
        screen: &LoginScreen,
        providers: &[Provider],
        can_continue: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let read = screen.providers.is_some();
        let rows = providers.iter().map(|provider| {
            let agent = provider.agent;
            let flow = provider.flow();
            let action = provider.action();
            let signed = provider.count.signed_in > 0;
            let name = provider.name();
            let mark = icon_style::icon(theme, name, name);
            let status_color = if signed { c.good } else { c.faint };
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(s.pad_small))
                .py(px(11.))
                .border_b_1()
                .border_color(hsla(c.line))
                .child(agent_icon(mark, 18., provider_color(theme, name)))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .truncate()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_size(px(s.text))
                                .text_color(hsla(c.ink))
                                .child(name),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(s.icon_gap))
                                .min_w_0()
                                .child(
                                    div()
                                        .flex_none()
                                        .size(px(s.status_dot))
                                        .rounded_full()
                                        .bg(hsla(status_color)),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(s.text_small))
                                        .text_color(hsla(status_color))
                                        .child(if read {
                                            provider.count_line()
                                        } else {
                                            text::checking().to_owned()
                                        }),
                                ),
                        ),
                )
                .when_some(action, |el, action| {
                    el.child(
                        button(
                            theme,
                            SharedString::from(format!("login-{name}")),
                            action,
                            false,
                        )
                        .text_size(px(s.text_small))
                        .on_click(cx.listener(
                            move |this, _, window, cx| this.start_login(agent, flow, window, cx),
                        )),
                    )
                })
        });
        // Everything between the pinned header and footer scrolls as one bounded list, so a
        // small window or a long account list still reaches every provider, worker and action.
        div()
            .id("login-list-content")
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(s.pad_small))
            .pt(px(s.small))
            .child(
                div()
                    .text_size(px(s.text))
                    .line_height(relative(1.5))
                    .text_color(hsla(c.muted))
                    .child(text::intro()),
            )
            .child(
                div()
                    .id("login-providers")
                    .flex()
                    .flex_col()
                    .border_t_1()
                    .border_color(hsla(c.line))
                    .children(rows),
            )
            .child(
                div()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(login::LOCAL_NOTE),
            )
            .when(read && !can_continue, |el| {
                el.child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.warn))
                        .child(login::NO_AGENT_NOTE),
                )
            })
            .child(
                div()
                    .pt(px(s.pad_small))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(s.text_title))
                    .text_color(hsla(c.ink))
                    .child(text::worker_title()),
            )
            .child(
                div()
                    .text_size(px(s.text_small))
                    .line_height(relative(1.5))
                    .text_color(hsla(c.muted))
                    .child(text::worker_intro()),
            )
            .child(self.worker_logins(screen, cx))
            .into_any_element()
    }

    fn login_list_footer(&self, can_continue: bool, cx: &mut Context<Self>) -> gpui::Div {
        let theme = &self.theme;
        modal_buttons(theme)
            .items_center()
            .child(
                button(theme, "login-refresh", text::check_again(), false).on_click(
                    cx.listener(|this, _, _, cx| this.read_login(LoginCheck::ForceRefresh, cx)),
                ),
            )
            .child(div().flex_1())
            .child(
                button(theme, "login-close", text::close(), false)
                    .on_click(cx.listener(|this, _, _, cx| this.close_login(cx))),
            )
            .child(
                button(
                    theme,
                    "login-continue",
                    text::continue_label(),
                    can_continue,
                )
                .when(!can_continue, |el| disabled(el, theme, false))
                .when(can_continue, |el| {
                    el.on_click(cx.listener(|this, _, _, cx| this.close_login(cx)))
                }),
            )
    }

    fn worker_logins(&self, screen: &LoginScreen, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let workers = match &screen.workers {
            Some(Ok(workers)) => workers,
            Some(Err(error)) => {
                return div()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.bad))
                    .child(text::worker_unreadable(error))
                    .into_any_element();
            }
            None => {
                return div()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(text::checking())
                    .into_any_element();
            }
        };
        if workers.is_empty() {
            return div().id("login-workers").into_any_element();
        }
        let rows = workers.iter().map(|worker| {
            let agent = worker.agent;
            let account = worker.account.clone();
            let color = match worker.state {
                LoginState::LoggedIn => c.good,
                LoginState::LoggedOut => c.warn,
                LoginState::Unknown => c.faint,
            };
            let mark = icon_style::icon(theme, &worker.account, agent.name());
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(s.pad_small))
                .py(px(10.))
                .border_b_1()
                .border_color(hsla(c.line))
                .child(agent_icon(mark, 16., provider_color(theme, agent.name())))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .flex()
                                .items_baseline()
                                .gap(px(s.icon_gap))
                                .min_w_0()
                                .child(
                                    div()
                                        .truncate()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_size(px(s.text))
                                        .text_color(hsla(c.ink))
                                        .child(worker.shown.clone()),
                                )
                                .child(
                                    div()
                                        .flex_none()
                                        .text_size(px(s.text_small))
                                        .text_color(hsla(c.muted))
                                        .child(agent.name()),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(s.icon_gap))
                                .min_w_0()
                                .child(
                                    div()
                                        .flex_none()
                                        .size(px(s.status_dot))
                                        .rounded_full()
                                        .bg(hsla(color)),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(s.text_small))
                                        .text_color(hsla(color))
                                        .child(text::worker_state(worker.state)),
                                ),
                        ),
                )
                .when(worker.offers_login(), |el| {
                    el.child(
                        button(
                            theme,
                            SharedString::from(format!("worker-login-{account}")),
                            text::worker_sign_in(),
                            false,
                        )
                        .text_size(px(s.text_small))
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.start_worker_login(agent, &account, window, cx)
                            },
                        )),
                    )
                })
        });
        div()
            .id("login-workers")
            .flex()
            .flex_col()
            .border_t_1()
            .border_color(hsla(c.line))
            .children(rows)
            .into_any_element()
    }

    fn login_waiting_body(&self, waiting: &Waiting, _cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let signed = waiting.phase == Phase::SignedIn;
        let agent = waiting.agent;
        let worker = match &waiting.target {
            Target::Worker(account) => Some(account.as_str()),
            Target::Primary | Target::Account(_) => None,
        };
        let note = match (worker, signed) {
            (Some(account), true) => text::worker_signed_in_note(account),
            (Some(account), false) => text::worker_waiting_note(account),
            (None, true) => text::signed_in_note(agent.name()),
            (None, false) => text::waiting_note(agent.name()),
        };
        let exit = waiting.exit.as_ref().filter(|_| !signed).map(|exit| {
            div()
                .flex_none()
                .text_size(px(s.text_small))
                .text_color(hsla(c.warn))
                .child(text::exited_note(&exit_text(exit)))
        });
        div()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(s.pad_small))
            .pt(px(s.small))
            .child(
                div()
                    .flex_none()
                    .text_size(px(s.text))
                    .line_height(relative(1.5))
                    .text_color(hsla(c.muted))
                    .child(note),
            )
            .child(
                div()
                    .id("login-command")
                    .flex_none()
                    .px(px(s.pad_small))
                    .py(px(s.small))
                    .rounded(px(theme.radii.button))
                    .border_1()
                    .border_color(hsla(c.line))
                    .bg(hsla(c.base))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .font(self.fonts.mono.clone())
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.muted))
                    .tooltip(tip(
                        waiting.display.clone().into(),
                        self.theme.clone(),
                        self.fonts.mono.clone(),
                    ))
                    .child(waiting.display.clone()),
            )
            .child(
                div()
                    .h(px(s.sidebar_width * 1.3))
                    .min_h(px(160.))
                    .min_w_0()
                    .rounded(px(theme.radii.row))
                    .border_1()
                    .border_color(hsla(c.line))
                    .overflow_hidden()
                    .bg(hsla(theme.terminal.background))
                    .child(waiting.view.clone()),
            )
            .children(exit)
            .into_any_element()
    }

    fn login_waiting_footer(&self, waiting: &Waiting, cx: &mut Context<Self>) -> gpui::Div {
        let theme = &self.theme;
        let signed = waiting.phase == Phase::SignedIn;
        let agent = waiting.agent;
        let worker = matches!(waiting.target, Target::Worker(_));
        // A worker login belongs to an account that exists: it adds none.
        let another = !worker && login::can_add_another(agent, signed);
        modal_buttons(theme)
            .items_center()
            .child(
                button(theme, "login-back", text::back(), false)
                    .on_click(cx.listener(|this, _, window, cx| this.login_back(window, cx))),
            )
            .child(div().flex_1())
            .when(signed, |el| {
                el.when(another, |el| {
                    el.child(
                        button(theme, "login-another", text::add_another(), false).on_click(
                            cx.listener(move |this, _, window, cx| {
                                this.start_login(agent, Flow::Additional, window, cx)
                            }),
                        ),
                    )
                })
                .child(
                    button(theme, "login-done", text::done(), true)
                        .on_click(cx.listener(|this, _, window, cx| this.login_back(window, cx))),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    fn collect_i18n_keys(src: &str) -> Vec<&str> {
        let mut keys = Vec::new();
        let bytes = src.as_bytes();
        let mut i = 0;
        while let Some(offset) = src[i..].find(concat!("t", "(")) {
            let start = i + offset;
            let preceded_by_ident =
                start > 0 && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_');
            i = start + 2;
            if preceded_by_ident {
                continue;
            }
            let rest = src[i..].trim_start();
            if let Some(after_quote) = rest.strip_prefix('"')
                && let Some(end) = after_quote.find('"')
            {
                keys.push(&after_quote[..end]);
            }
        }
        keys
    }

    #[test]
    fn login_dismissal_is_blocked_only_while_waiting_in_terminal() {
        assert!(super::can_dismiss_login(false));
        assert!(!super::can_dismiss_login(true));
    }

    #[test]
    fn an_unknown_worker_login_reads_neither_signed_in_nor_out() {
        use roomia_core::instances::LoginState;
        let unknown = super::text::worker_state(LoginState::Unknown);
        assert_ne!(unknown, super::text::worker_state(LoginState::LoggedIn));
        assert_ne!(unknown, super::text::worker_state(LoginState::LoggedOut));
    }

    #[test]
    fn all_dialog_keys_exist_in_pt_br() {
        let sources = [
            include_str!("login.rs"),
            include_str!("new_room_dialog.rs"),
            include_str!("close_jobs.rs"),
            include_str!("approvals.rs"),
            include_str!("existing.rs"),
        ];
        let mut keys = Vec::new();
        for src in sources {
            keys.extend(collect_i18n_keys(src));
        }
        assert!(!keys.is_empty());
        let report = roomia_i18n::key_report("pt-BR", &keys);
        assert!(
            report.missing.is_empty(),
            "missing pt-BR keys: {:?}",
            report.missing
        );
    }
}
