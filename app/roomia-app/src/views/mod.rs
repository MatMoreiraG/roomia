//! GPUI views. They draw `state` and the theme, and run every read on a background thread.

mod center;
mod close_jobs;
mod existing;
mod jobs;
mod marquee;
mod memory;
mod quota;
mod sidebar;
mod terminal;
mod widgets;

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use gpui::{
    Context, IntoElement, ParentElement, Render, SharedString, Styled, Subscription, Task,
    UniformListScrollHandle, Window, WindowBackgroundAppearance, div, prelude::*, px,
};

use crate::{
    state::{
        Details, Shell, dropdown::Dropdown, job_read, jobs::JobsTab, leader, memory::MemoryTab,
        quota_refresh::Refresh, read,
    },
    theme::{Loaded, Theme, ThemeSource},
};
use terminal::{Closing, LeaderPane};
use widgets::{Fonts, Icon, hsla, icon};

/// How often the rooms registry is read again. Each read parses every entry (thousands on a
/// machine that ran the test suite) and checks job runners, so it stays on a slow beat.
const INDEX_EVERY: Duration = Duration::from_secs(3);
/// How often the selected room is read again.
const ROOM_EVERY: Duration = Duration::from_secs(1);
/// How often the theme file is checked for a change.
const THEME_EVERY: Duration = Duration::from_secs(1);
/// How often the job history is read again while the Jobs tab is shown. Each read parses every
/// job record of the room (hundreds), so it runs only on that tab and on a slower beat.
const JOBS_EVERY: Duration = Duration::from_secs(2);
const MEMORY_EVERY: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Leader,
    Jobs,
    Memory,
}

impl Tab {
    const ALL: [Tab; 3] = [Tab::Leader, Tab::Jobs, Tab::Memory];

    fn label(self) -> &'static str {
        match self {
            Tab::Leader => "Leader",
            Tab::Jobs => "Jobs",
            Tab::Memory => "Memory",
        }
    }

    fn icon(self) -> Icon {
        match self {
            Tab::Leader => Icon::Chat,
            Tab::Jobs => Icon::Jobs,
            Tab::Memory => Icon::Memory,
        }
    }
}

/// Where the current theme came from, shown in the tab bar.
enum ThemeNote {
    Default,
    File(PathBuf),
    /// The file is broken; the previous theme stays in use.
    Error(String),
}

pub struct Options {
    /// The theme file, when the starting theme came from it.
    pub theme_path: Option<PathBuf>,
    /// Why the theme file could not be used at start.
    pub theme_problem: Option<String>,
    pub room: Option<PathBuf>,
    pub exit_after: Option<Duration>,
    /// `--roomia FILE`: the roomia binary to run.
    pub roomia: Option<PathBuf>,
}

pub struct RoomiaApp {
    theme: Arc<Theme>,
    theme_note: ThemeNote,
    fonts: Fonts,
    applied_appearance: Option<WindowBackgroundAppearance>,
    shell: Shell,
    index_took: Option<Duration>,
    /// Room to select once the first registry read is in (`--room`).
    wanted: Option<PathBuf>,
    sidebar_open: bool,
    /// Counts sidebar toggles, so each one starts its own animation.
    sidebar_moves: u64,
    tab: Tab,
    list_scroll: UniformListScrollHandle,
    room_read: Option<Task<()>>,
    room_read_revision: u64,
    /// The Jobs tab: history rows, the open panel and loaded details.
    jobs: JobsTab,
    jobs_scroll: UniformListScrollHandle,
    jobs_read: Option<Task<()>>,
    jobs_read_revision: u64,
    /// The Memory tab: notes, search, graph and user-note editor.
    memory: MemoryTab,
    memory_scroll: UniformListScrollHandle,
    memory_read_revision: u64,
    memory_read: Option<Task<()>>,
    memory_search_focus: gpui::FocusHandle,
    memory_editor_focus: gpui::FocusHandle,
    memory_editor_focus_pending: bool,
    memory_input: MemoryInput,
    memory_cursor: usize,
    /// The Plan or Merge queue dropdown that is open, if any.
    dropdown: Dropdown,
    /// Takes the keys while a dropdown is open, so Escape closes it.
    menu_focus: gpui::FocusHandle,
    quota_refresh: Refresh,
    quota_refresh_task: Option<Task<()>>,
    home: Option<PathBuf>,
    /// Leader terminals by room folder. They stay alive while another room is shown.
    leaders: HashMap<PathBuf, LeaderPane>,
    /// The roomia binary to run, or why there is none.
    roomia: Result<PathBuf, String>,
    /// The last failed start, by room.
    start_error: Option<(PathBuf, String)>,
    closing: Closing,
    /// Rooms with running jobs while the close dialog asks about them.
    close_rooms: Vec<PathBuf>,
    /// Takes the keys while the close dialog is shown, so Escape reaches it.
    close_focus: gpui::FocusHandle,
    /// "Resume here and end the other" in progress.
    takeover: Option<existing::Takeover>,
    /// Focus the selected room's terminal on the next frame (after a room change).
    focus_pending: bool,
    _tasks: Vec<Task<()>>,
    _quit: Subscription,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MemoryInput {
    None,
    Search,
    Editor,
}

impl RoomiaApp {
    pub fn new(
        theme: Theme,
        source: ThemeSource,
        options: Options,
        cx: &mut Context<Self>,
    ) -> Self {
        let fonts = Fonts::resolve(&theme, cx);
        eprintln!("UI_FONT={}", fonts.ui_family);
        let mut tasks = vec![
            Self::watch_rooms(cx),
            Self::watch_selected_room(cx),
            Self::watch_jobs(cx),
            Self::watch_memory(cx),
            Self::watch_theme(source, cx),
        ];
        if let Some(delay) = options.exit_after {
            let start = Instant::now();
            tasks.push(cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(delay.saturating_sub(start.elapsed()))
                    .await;
                let _ = this.update(cx, |app, _| {
                    eprintln!("{}", app.summary());
                    app.end_leaders_now();
                });
                cx.update(|cx| cx.quit());
            }));
        }
        let roomia = leader::find_roomia(options.roomia.as_deref());
        if let Err(error) = &roomia {
            eprintln!("{error}");
        }
        // A platform quit skips the close confirmation; still leave no leader behind.
        let quit = cx.on_app_quit(|app, _| {
            app.end_leaders_now();
            async {}
        });
        let theme_note = match (options.theme_problem, options.theme_path) {
            (Some(problem), _) => ThemeNote::Error(problem),
            (None, Some(path)) => ThemeNote::File(path),
            (None, None) => ThemeNote::Default,
        };
        Self {
            theme: Arc::new(theme),
            theme_note,
            fonts,
            applied_appearance: None,
            shell: Shell::default(),
            index_took: None,
            wanted: options.room,
            sidebar_open: true,
            sidebar_moves: 0,
            tab: Tab::Leader,
            list_scroll: UniformListScrollHandle::new(),
            room_read: None,
            room_read_revision: 0,
            jobs: JobsTab::default(),
            jobs_scroll: UniformListScrollHandle::new(),
            jobs_read: None,
            jobs_read_revision: 0,
            memory: MemoryTab::default(),
            memory_scroll: UniformListScrollHandle::new(),
            memory_read_revision: 0,
            memory_read: None,
            memory_search_focus: cx.focus_handle(),
            memory_editor_focus: cx.focus_handle(),
            memory_editor_focus_pending: false,
            memory_input: MemoryInput::None,
            memory_cursor: 0,
            dropdown: Dropdown::default(),
            menu_focus: cx.focus_handle(),
            quota_refresh: Refresh::default(),
            quota_refresh_task: None,
            home: std::env::var_os("HOME").map(PathBuf::from),
            leaders: HashMap::new(),
            roomia,
            start_error: None,
            closing: Closing::Open,
            close_rooms: Vec::new(),
            close_focus: cx.focus_handle(),
            takeover: None,
            focus_pending: false,
            _tasks: tasks,
            _quit: quit,
        }
    }

    fn watch_rooms(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                let (entries, took) = cx
                    .background_executor()
                    .spawn(async { read::rooms(false) })
                    .await;
                let alive = this.update(cx, |app, cx| {
                    app.index_took = Some(took);
                    let first = !app.shell.index_loaded();
                    if app.shell.set_entries(entries) || first {
                        if first {
                            app.select_wanted(cx);
                        }
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
                cx.background_executor().timer(INDEX_EVERY).await;
            }
        })
    }

    fn watch_selected_room(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(ROOM_EVERY).await;
                let Ok(selected) =
                    this.read_with(cx, |app, _| app.shell.selected().map(Path::to_owned))
                else {
                    break;
                };
                if let Some(path) = selected {
                    Self::read_room(this.clone(), path, cx).await;
                }
            }
        })
    }

    async fn read_room(this: gpui::WeakEntity<Self>, path: PathBuf, cx: &mut gpui::AsyncApp) {
        let read_path = path.clone();
        let Ok((own, revision, record)) = this.read_with(cx, |app, _| {
            let record = app
                .leaders
                .get(&path)
                .and_then(|pane| pane.status_record.as_ref())
                .map(|record| (record.path.clone(), record.started));
            (app.live_leaders(), app.room_read_revision, record)
        }) else {
            return;
        };
        let (details, leader_status) = cx
            .background_executor()
            .spawn(async move {
                let details = read::room(&read_path, &own);
                let status = record.map(|(path, started)| {
                    let status = read::leader_status(&path, started);
                    (path, started, status)
                });
                (details, status)
            })
            .await;
        let _ = this.update(cx, |app, cx| {
            if app.room_read_revision != revision {
                return;
            }
            let mut changed = app.shell.set_details(&path, details);
            // A read started before exit or restart belongs to the previous pane.
            if let Some((record_path, started, status)) = leader_status
                && let Some(pane) = app.leaders.get_mut(&path)
                && pane
                    .status_record
                    .as_ref()
                    .is_some_and(|record| record.path == record_path && record.started == started)
                && pane.status != status
            {
                pane.status = status;
                changed = true;
            }
            if changed {
                cx.notify();
            }
        });
    }

    fn watch_jobs(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(JOBS_EVERY).await;
                let Ok(selected) = this.read_with(cx, |app, _| {
                    (app.tab == Tab::Jobs)
                        .then(|| app.shell.selected().map(Path::to_owned))
                        .flatten()
                }) else {
                    break;
                };
                if let Some(path) = selected {
                    Self::read_job_history(this.clone(), path, cx).await;
                }
            }
        })
    }

    fn watch_memory(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(MEMORY_EVERY).await;
                let Ok((selected, include_logs)) = this.read_with(cx, |app, _| {
                    (
                        (app.tab == Tab::Memory)
                            .then(|| app.shell.selected().map(Path::to_owned))
                            .flatten(),
                        app.memory.show_logs,
                    )
                }) else {
                    break;
                };
                if let Some(path) = selected {
                    Self::read_memory_for_room(this.clone(), path, include_logs, cx).await;
                }
            }
        })
    }

    fn read_memory(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.shell.selected().map(Path::to_owned) else {
            return;
        };
        let include_logs = self.memory.show_logs;
        self.memory_read_revision += 1;
        self.memory_read = Some(cx.spawn(async move |this, cx| {
            Self::read_memory_for_room(this, path, include_logs, cx).await;
        }));
    }

    async fn read_memory_for_room(
        this: gpui::WeakEntity<Self>,
        path: PathBuf,
        include_logs: bool,
        cx: &mut gpui::AsyncApp,
    ) {
        let Ok(revision) = this.update(cx, |app, _| {
            app.memory.show_room(&path);
            app.memory_read_revision
        }) else {
            return;
        };
        let read_path = path.clone();
        let result = cx
            .background_executor()
            .spawn(async move { crate::state::memory_read::read(&read_path, include_logs) })
            .await;
        let _ = this.update(cx, |app, cx| {
            if app.memory_read_revision == revision
                && app.shell.selected() == Some(path.as_path())
                && app.memory.set_snapshot(&path, result)
            {
                cx.notify();
            }
        });
    }

    /// Reads the selected room's job history now (the Jobs tab opened, a cancel finished).
    fn read_jobs(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.shell.selected().map(Path::to_owned) else {
            return;
        };
        self.jobs_read_revision += 1;
        self.jobs_read =
            Some(cx.spawn(async move |this, cx| Self::read_job_history(this, path, cx).await));
    }

    async fn read_job_history(
        this: gpui::WeakEntity<Self>,
        path: PathBuf,
        cx: &mut gpui::AsyncApp,
    ) {
        let Ok(revision) = this.update(cx, |app, _| {
            app.jobs.show_room(&path);
            app.jobs_read_revision
        }) else {
            return;
        };
        let read_path = path.clone();
        let rows = cx
            .background_executor()
            .spawn(async move { job_read::history_with_plans(&read_path) })
            .await;
        let _ = this.update(cx, |app, cx| {
            if app.jobs_read_revision != revision || app.shell.selected() != Some(path.as_path()) {
                return;
            }
            if app.jobs.set_rows(&path, rows) {
                app.refresh_open_job(cx);
                cx.notify();
            }
        });
    }

    fn watch_theme(mut source: ThemeSource, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                let (back, loaded) = cx
                    .background_executor()
                    .spawn(async move {
                        let loaded = source.poll();
                        (source, loaded)
                    })
                    .await;
                source = back;
                if let Some(loaded) = loaded {
                    let path = source.path().map(Path::to_owned);
                    let alive = this.update(cx, |app, cx| {
                        app.apply_theme(loaded, path, cx);
                        cx.notify();
                    });
                    if alive.is_err() {
                        break;
                    }
                }
                cx.background_executor().timer(THEME_EVERY).await;
            }
        })
    }

    fn apply_theme(&mut self, loaded: Loaded, path: Option<PathBuf>, cx: &mut Context<Self>) {
        let theme = match loaded {
            Loaded::Default => {
                self.theme_note = ThemeNote::Default;
                Theme::default()
            }
            Loaded::File(theme) => {
                self.theme_note = ThemeNote::File(path.unwrap_or_default());
                *theme
            }
            Loaded::Error(error) => {
                eprintln!("theme: {error}");
                self.theme_note = ThemeNote::Error(error);
                return;
            }
        };
        if theme.fonts != self.theme.fonts {
            self.fonts = Fonts::resolve(&theme, cx);
        }
        let terminal_changed = theme.terminal != self.theme.terminal;
        self.theme = Arc::new(theme);
        if terminal_changed {
            self.retheme_terminals(cx);
        }
    }

    fn select_wanted(&mut self, cx: &mut Context<Self>) {
        let Some(wanted) = self.wanted.take() else {
            return;
        };
        let wanted = wanted.canonicalize().unwrap_or(wanted);
        // `--room` may name the project folder or the room folder inside it.
        let found = [wanted.clone(), wanted.join(".roomia"), wanted.join("room")]
            .into_iter()
            .find(|path| self.shell.list.position(path).is_some());
        match found {
            Some(path) => self.select(path, cx),
            None => eprintln!(
                "--room {}: not in the rooms registry, nothing selected",
                wanted.display()
            ),
        }
    }

    fn select(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if !self.shell.select(&path) {
            return;
        }
        self.tab = Tab::Leader;
        self.dropdown.close();
        self.focus_pending = true;
        self.memory_input = MemoryInput::None;
        self.memory_editor_focus_pending = false;
        self.jobs_scroll = UniformListScrollHandle::new();
        self.memory.show_room(&path);
        self.read_selected_room(cx);
        cx.notify();
    }

    fn read_selected_room(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.shell.selected().map(Path::to_owned) else {
            return;
        };
        // An older periodic read may still be running when a selection or refresh asks for a read.
        self.room_read_revision += 1;
        self.room_read =
            Some(cx.spawn(async move |this, cx| Self::read_room(this, path, cx).await));
    }

    /// One line on what the window holds, printed by `--exit-after-ms` for start-up checks.
    fn summary(&self) -> String {
        let list = &self.shell.list;
        let rooms = match (self.shell.index_error(), self.shell.index_loaded()) {
            (Some(error), _) => format!("ROOMS=error {error}"),
            (None, false) => "ROOMS=not read yet".to_owned(),
            (None, true) => format!(
                "ROOMS={} shown, {} missing hidden, {}, last read {} ms",
                list.rows.len(),
                if self.shell.show_missing {
                    0
                } else {
                    list.missing
                },
                list.summary(),
                self.index_took.map_or(0, |took| took.as_millis())
            ),
        };
        let selected = match (self.shell.selected(), self.shell.details()) {
            (None, _) => "SELECTED=none".to_owned(),
            (Some(path), details) => {
                let state = match details {
                    Some(Details::Ready(room)) => format!(
                        "ready: {}, leader {:?}, chairs {}/{}, {} unfinished jobs, \
                         {} accounts not read, start choices [{}]",
                        room.name,
                        room.leader,
                        room.chairs_busy,
                        room.chairs_total,
                        room.jobs.len(),
                        room.account_issues.len(),
                        room.lead_choices
                            .iter()
                            .map(|choice| choice.account.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                    Some(Details::Failed(error)) => format!("failed: {error}"),
                    _ => "loading".to_owned(),
                };
                format!("SELECTED={} ({state})", path.display())
            }
        };
        let theme = match &self.theme_note {
            ThemeNote::Default => format!("THEME={} (default)", self.theme.name),
            ThemeNote::File(path) => format!("THEME={} from {}", self.theme.name, path.display()),
            ThemeNote::Error(error) => {
                format!("THEME={} (file not applied: {error})", self.theme.name)
            }
        };
        let mut leaders: Vec<String> = self
            .leaders
            .iter()
            .map(|(room, pane)| {
                let state = match &pane.exit {
                    None => "running".to_owned(),
                    Some(exit) => terminal::exit_text(exit),
                };
                format!("{} {} {state}", room.display(), pane.launch.account)
            })
            .collect();
        leaders.sort();
        let leaders = format!(
            "LEADERS={} (roomia: {})",
            if leaders.is_empty() {
                "none".to_owned()
            } else {
                leaders.join("; ")
            },
            match &self.roomia {
                Ok(path) => path.display().to_string(),
                Err(error) => error.clone(),
            }
        );
        format!("{rooms}\n{selected}\n{theme}\n{leaders}")
    }

    fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.sidebar_open = !self.sidebar_open;
        self.sidebar_moves += 1;
        cx.notify();
    }

    fn short(&self, path: &Path) -> String {
        crate::state::room::short_path(path, self.home.as_deref())
    }

    fn tab_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let note: Option<(SharedString, crate::theme::Color)> = match &self.theme_note {
            ThemeNote::Default => None,
            ThemeNote::File(path) => Some((format!("theme {}", self.short(path)).into(), c.faint)),
            ThemeNote::Error(error) => {
                Some((format!("Theme file not applied: {error}").into(), c.bad))
            }
        };
        div()
            .h(px(s.bar_height))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(s.tiny))
            .px(px(s.pad_small))
            .bg(hsla(theme.backdrop(c.bar)))
            .border_b_1()
            .border_color(hsla(c.line))
            .when(!self.sidebar_open, |el| {
                el.child(
                    self.icon_button("open-sidebar", Icon::Side, cx)
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_sidebar(cx))),
                )
            })
            .children(Tab::ALL.into_iter().map(|tab| {
                let active = tab == self.tab;
                div()
                    .id(SharedString::from(tab.label()))
                    .h(px(s.row_height))
                    .px(px(s.pad_small + s.tiny))
                    .rounded(px(theme.radii.row))
                    .flex()
                    .items_center()
                    .gap(px(s.icon_gap))
                    .text_size(px(s.text_label))
                    .cursor_pointer()
                    .text_color(hsla(if active { c.text } else { c.faint }))
                    .when(active, |el| el.bg(hsla(c.raised)))
                    .when(!active, |el| {
                        el.hover(|style| style.bg(hsla(c.hover)).text_color(hsla(c.text)))
                    })
                    .child(icon(
                        tab.icon(),
                        s.icon_small,
                        if active { c.text } else { c.faint },
                    ))
                    .child(tab.label())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.tab = tab;
                        this.dropdown.close();
                        if tab == Tab::Jobs {
                            this.read_jobs(cx);
                        }
                        if tab == Tab::Memory {
                            this.read_memory(cx);
                        } else {
                            this.memory_input = MemoryInput::None;
                        }
                        cx.notify();
                    }))
            }))
            .child(div().flex_1())
            .when_some(note, |el, (text, color)| {
                el.child(
                    div()
                        .max_w(relative_width(0.5))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(s.text_small))
                        .text_color(hsla(color))
                        .child(text),
                )
            })
    }

    fn icon_button(
        &self,
        id: &'static str,
        glyph: Icon,
        _cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let theme = &self.theme;
        div()
            .id(id)
            .size(px(theme.sizes.button))
            .rounded(px(theme.radii.button))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(|style| style.bg(hsla(theme.colors.hover)))
            .child(icon(glyph, theme.sizes.icon, theme.colors.faint))
    }
}

fn relative_width(fraction: f32) -> gpui::DefiniteLength {
    gpui::relative(fraction)
}

impl Render for RoomiaApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let appearance = if self.theme.transparency.enabled {
            WindowBackgroundAppearance::Transparent
        } else {
            WindowBackgroundAppearance::Opaque
        };
        if self.applied_appearance != Some(appearance) {
            window.set_background_appearance(appearance);
            self.applied_appearance = Some(appearance);
        }
        if self.focus_pending {
            self.focus_pending = false;
            self.focus_selected_terminal(window, cx);
        }
        if self.memory_editor_focus_pending {
            self.memory_editor_focus_pending = false;
            self.memory_editor_focus.focus(window, cx);
        }
        let theme = self.theme.clone();
        let main = div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .child(self.tab_bar(cx))
            .child(match self.tab {
                Tab::Leader => self.leader_view(cx).into_any_element(),
                Tab::Jobs => self.jobs_view(cx).into_any_element(),
                Tab::Memory => self.memory_view(cx).into_any_element(),
            });
        div()
            .relative()
            .size_full()
            .flex()
            .bg(hsla(theme.backdrop(theme.colors.base)))
            .font(self.fonts.ui.clone())
            .text_size(px(theme.sizes.text))
            .text_color(hsla(theme.colors.text))
            .child(self.sidebar(cx))
            .child(main)
            .children(self.menu_backdrop(cx))
            .children(self.takeover_overlay(cx))
            .children(self.closing_overlay(cx))
    }
}
