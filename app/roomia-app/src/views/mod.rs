//! GPUI views. They draw `state` and the theme, and run every read on a background thread.

mod approvals;
mod center;
mod chat;
mod close_jobs;
mod crash_notice;
mod existing;
mod fps_overlay;
mod globe;
mod graph_scene;
mod jobs;
mod leader_chat;
mod login;
mod logo;
mod marquee;
mod meeting;
mod memory;
mod memory_graph;
mod motion;
mod new_room_dialog;
mod plugin_adopt;
mod plugin_approval;
mod plugin_install;
mod plugin_log;
mod plugins;
mod project;
mod project_issues;
mod project_preview;
mod quota;
mod room_menu;
mod scores;
mod settings;
pub mod settings_controls;
mod settings_models;
mod sidebar;
mod terminal;
mod usage;
mod widgets;
mod wiki_parts;

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    future::poll_fn,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Mutex},
    task::{Poll, Waker},
    time::{Duration, Instant},
};

use gpui::{
    Animation, AnimationExt, Context, FutureExt, IntoElement, ParentElement, Render, SharedString,
    Styled, Subscription, Task, UniformListScrollHandle, Window, WindowBackgroundAppearance,
    canvas, div, prelude::*, px,
};

use crate::{
    state::{
        Details, DetailsChange, Shell,
        auto_driver::AutoDriver,
        chair_x::ChairPrompt,
        dropdown::Dropdown,
        free_tokens,
        graph_prepare::PreviewJob,
        hardware::{HardwareConfig, HardwareSource},
        job_read,
        jobs::JobsTab,
        last_crash::LastCrash,
        leader::{self, SwitchEvent, SwitchPhase, Switching},
        line_input::LineInput,
        memory::{GraphStep, MemoryTab, MemoryView, VaultPreview},
        merge::MergeDiffs,
        project_issues::ProjectSub,
        quota_refresh::Refresh,
        read,
        reload::{AnswerSweep, LastRead, RegistryRead},
        settings::{self as app_settings, HIDDEN_FACTOR, RoomRead, SettingsSource},
        sysload::{self, PlatformSampler, SysSampler},
        wake::WakeHostHandle,
    },
    theme::{Loaded, Problem, Theme, ThemeSource},
};
use project::{ProjectSource, ProjectView};
use roomia_core::{
    leader_switch, leaders, power,
    room::Room,
    settings::{Settings, SettingsFile, TomlFile},
};
use terminal::{Closing, LeaderPane};
use widgets::{Fonts, Icon, apply_appearance, hsla, icon, pressable};

// The read beats come from `poll.*` in settings.json (`roomia_core::settings`). Each loop reads
// its interval again after every pass, so a change applies without a restart. The registry read
// parses every entry and the Jobs read every job record, so their defaults are slower.

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Tab {
    Leader,
    Jobs,
    Memory,
    Project,
}

impl Tab {
    const ALL: [Tab; 4] = [Tab::Leader, Tab::Jobs, Tab::Memory, Tab::Project];

    fn name(self) -> &'static str {
        match self {
            Tab::Leader => "leader",
            Tab::Jobs => "jobs",
            Tab::Memory => "memory",
            Tab::Project => "project",
        }
    }

    /// `startup.tab`; anything else is the Leader tab.
    fn from_setting(name: &str) -> Self {
        match name {
            "jobs" => Tab::Jobs,
            "memory" => Tab::Memory,
            "project" => Tab::Project,
            _ => Tab::Leader,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Tab::Leader => "Leader",
            Tab::Jobs => "Jobs",
            Tab::Memory => "Memory",
            Tab::Project => "Project",
        }
    }

    fn icon(self) -> Icon {
        match self {
            Tab::Leader => Icon::Chat,
            Tab::Jobs => Icon::Jobs,
            Tab::Memory => Icon::Memory,
            Tab::Project => Icon::Code,
        }
    }

    /// What showing this tab needs: whether the leader terminal keeps the keyboard (only on the
    /// Leader tab, so keys never go to a hidden terminal), and which list to read at once rather
    /// than leave the previous room's on screen until the next poll.
    fn on_show(self) -> TabWork {
        TabWork {
            focus_terminal: self == Tab::Leader,
            focus_project: self == Tab::Project,
            read_jobs: self == Tab::Jobs,
            read_memory: self == Tab::Memory,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TabWork {
    focus_terminal: bool,
    focus_project: bool,
    read_jobs: bool,
    read_memory: bool,
}

/// Whether showing the vault now needs a full read (a snapshot with every note body).
/// The Memory tab always does. Otherwise only the sidebar card can need one: its
/// graph mode always, its last-note mode only until a snapshot is loaded, so the
/// card is not empty after a room change. With neither shown, nothing reads.
fn needs_full_read(
    memory_open: bool,
    sidebar_open: bool,
    preview: VaultPreview,
    has_snapshot: bool,
) -> bool {
    memory_open
        || (sidebar_open && preview == VaultPreview::Graph)
        || (sidebar_open && !has_snapshot)
}

/// Whether the Jobs poll reads now: only that tab shows the history, and nobody sees it in a
/// hidden window. The poll's wait ends when the window returns, so it is not stale then.
fn polls_job_history(visible: bool, tab: Tab) -> bool {
    visible && tab == Tab::Jobs
}

/// Where the current theme came from, shown in the tab bar.
#[derive(Clone, Debug)]
enum ThemeNote {
    Default,
    File(PathBuf),
    /// The file failed at start; the theme in use is the fallback the problem names (the default
    /// file or the built-in Tokyo Night Storm), and it follows that fallback.
    FellBack(Problem),
    /// The file failed on a reload or a switch; the theme in use before stays.
    Kept(Problem),
}

impl ThemeNote {
    fn problem(&self) -> Option<&Problem> {
        match self {
            Self::FellBack(problem) | Self::Kept(problem) => Some(problem),
            Self::Default | Self::File(_) => None,
        }
    }

    /// A theme read while the app runs: the theme to apply, if any, and the note after it.
    /// A failed read keeps the active theme, unless the app already runs on the start fallback
    /// and the read is that fallback again.
    fn after(&self, loaded: Loaded) -> (Option<Theme>, Self) {
        let follow = matches!(self, Self::FellBack(_)) && matches!(loaded, Loaded::Fallback(..));
        let (theme, problem) = loaded.settle(follow);
        let note = match (problem, &theme) {
            (Some(problem), Some(_)) => Self::FellBack(problem),
            (Some(problem), None) => Self::Kept(problem),
            (None, Some(theme)) => theme.source_path.clone().map_or(Self::Default, Self::File),
            (None, None) => Self::Default,
        };
        (theme, note)
    }
}

pub struct Options {
    /// Why the theme file could not be used at start, with the fallback in use.
    pub theme_problem: Option<Problem>,
    pub room: Option<PathBuf>,
    pub exit_after: Option<Duration>,
    /// `--roomia FILE`: the roomia binary to run.
    pub roomia: Option<PathBuf>,
    /// The first read of settings.json, or why it could not be used.
    pub settings: Result<SettingsFile, String>,
    /// The first read of hardware.toml (`--hardware` or the config folder's).
    pub hardware: HardwareConfig,
}

/// Wake the file watcher after a Settings save or an explicit Reload.
#[derive(Default)]
struct FilePollWake {
    pending: Cell<bool>,
    waiter: Cell<Option<Waker>>,
}

impl FilePollWake {
    fn request(&self) {
        self.pending.set(true);
        if let Some(waiter) = self.waiter.take() {
            waiter.wake();
        }
    }
}

/// Whether the main window is visible, shared with the loops that poll for it. While it is not,
/// their waits are longer, and end as soon as it returns, so nothing on it stays stale.
#[derive(Default)]
struct Presence {
    hidden: Cell<bool>,
    /// How many times the window came back.
    returns: Cell<u64>,
    /// The waits begun while hidden.
    waiters: RefCell<Vec<Waker>>,
}

impl Presence {
    fn visible(&self) -> bool {
        !self.hidden.get()
    }

    /// Takes the window's visibility; true when it changed.
    fn set_visible(&self, visible: bool) -> bool {
        if self.hidden.replace(!visible) != visible {
            return false;
        }
        if visible {
            self.returns.set(self.returns.get() + 1);
            for waker in self.waiters.take() {
                waker.wake();
            }
        }
        true
    }

    /// Ready once the window came back after `returns` read `seen`.
    fn poll_returned(&self, seen: u64, cx: &std::task::Context<'_>) -> Poll<()> {
        if self.returns.get() != seen {
            return Poll::Ready(());
        }
        let mut waiters = self.waiters.borrow_mut();
        if !waiters.iter().any(|waker| waker.will_wake(cx.waker())) {
            waiters.push(cx.waker().clone());
        }
        Poll::Pending
    }

    /// Waits `every`, which the caller has already stretched for a hidden window (`poll_every`).
    /// A wait begun while hidden ends early when the window returns.
    async fn pause(&self, every: Duration, executor: &gpui::BackgroundExecutor) {
        if self.visible() {
            executor.timer(every).await;
        } else {
            let seen = self.returns.get();
            let _ = poll_fn(|cx| self.poll_returned(seen, cx))
                .with_timeout(every, executor)
                .await;
        }
    }

    /// [`Self::pause`] for a fixed beat, which this stretches itself while the window is hidden.
    async fn beat(&self, every: Duration, executor: &gpui::BackgroundExecutor) {
        let every = if self.visible() {
            every
        } else {
            every * HIDDEN_FACTOR
        };
        self.pause(every, executor).await;
    }
}

const MOTION_FRAME: Duration = Duration::from_millis(50);
/// Thirty frames a second. The globe turns so slowly that a dot moves a fraction of a pixel per
/// frame, and each frame repaints the whole window, so the ticker only runs while
/// [`RoomiaApp::globe_can_spin`].
const GLOBE_FRAME: Duration = Duration::from_millis(33);
/// The longest a hidden window waits between two `crash::tick`s: the heartbeat takes a UI thread
/// quiet for 30 s for hung.
const HIDDEN_TICK_MAX: Duration = Duration::from_secs(20);

/// The earliest repaint needed by any marquee or merge pulse painted in the current frame.
#[derive(Default)]
struct MotionFrame {
    deadline: Cell<Option<Instant>>,
    waiter: Cell<Option<Waker>>,
}

impl MotionFrame {
    fn set_deadline(&self, deadline: Option<Instant>) {
        if self.deadline.replace(deadline) != deadline
            && let Some(waiter) = self.waiter.take()
        {
            waiter.wake();
        }
    }

    fn painted(&self, deadline: Instant) {
        if self.deadline.get().is_none_or(|current| deadline < current) {
            self.set_deadline(Some(deadline));
        }
    }

    async fn changed(&self, deadline: Option<Instant>) {
        poll_fn(|cx| {
            if self.deadline.get() != deadline {
                Poll::Ready(())
            } else {
                self.waiter.set(Some(cx.waker().clone()));
                Poll::Pending
            }
        })
        .await;
    }
}

pub struct RoomiaApp {
    theme: Arc<Theme>,
    theme_note: ThemeNote,
    /// The settings in use: the last good read of settings.json, else the defaults.
    settings: Arc<Settings>,
    /// The file as last read, for the Settings view's saves; `None` when it is unreadable.
    settings_file: Option<SettingsFile>,
    /// Why settings.json is not applied (bad JSON or value); the last good settings stay.
    settings_problem: Option<String>,
    settings_path: Option<PathBuf>,
    /// `--roomia FILE`, which wins over `roomia_binary`.
    roomia_flag: Option<PathBuf>,
    /// The Settings in-app overlay while it is open.
    settings_overlay: Option<gpui::Entity<settings::SettingsWindow>>,
    /// The handle focused before Settings opened, restored on close unless the underlying view changed.
    settings_return_focus: Option<gpui::FocusHandle>,
    /// Tracks whether Sign in was open on top of Settings so account state refreshes on return.
    settings_login_open: bool,
    plugins_window: Option<gpui::WindowHandle<plugins::PluginsWindow>>,
    scores_window: Option<gpui::WindowHandle<scores::ScoresWindow>>,
    delete_window: Option<gpui::WindowHandle<room_menu::DeleteDialog>>,
    /// The theme file the app reads and watches, whether or not it exists.
    theme_path: Option<PathBuf>,
    theme_overridden: bool,
    file_poll_wake: Rc<FilePollWake>,
    /// Whether the window is visible; the polls and tickers follow it.
    presence: Rc<Presence>,
    _visibility: Subscription,
    /// The hardware file's config, reloaded live.
    hardware: HardwareConfig,
    /// Auto mode: the controller, the knobs in effect (they follow `hardware` unless the level is
    /// Auto) and the ones waiting for a gesture to end. Read the knobs from here, not `hardware`.
    auto: AutoDriver,
    /// The Auto controller's status line, shared with the Settings window's Performance page.
    auto_status: Arc<Mutex<String>>,
    /// Whether the window was active at the last render; unfocused polls slow down.
    window_active: bool,
    /// The graph camera at the last render or poll, to tell a pan or zoom still moving.
    gesture_camera: Option<([f32; 2], f32)>,
    /// The hardware file the app reads and watches (`--hardware` or the config folder's).
    hardware_path: Option<PathBuf>,
    fonts: Fonts,
    applied_appearance: Option<WindowBackgroundAppearance>,
    shell: Shell,
    center: center::Center,
    index_took: Option<Duration>,
    /// Room to select once the first registry read is in (`--room`).
    wanted: Option<PathBuf>,
    sidebar_open: bool,
    sidebar_state: sidebar::SidebarState,
    /// Counts sidebar toggles, so each one starts its own animation.
    sidebar_moves: u64,
    /// When the sidebar last really opened or closed; the slide only plays while it is young.
    sidebar_toggled_at: Option<Instant>,
    /// When the selected room last changed; selection animations only play while it is young.
    selected_at: Option<Instant>,
    tab: Tab,
    /// The tab shown before the latest switch, while its top-bar slide plays.
    tab_slide_from: Option<Tab>,
    /// When the shown tab last changed; the slide only plays while it is young.
    tab_slid_at: Option<Instant>,
    /// Counts tab switches, so each one starts its own slide animation.
    tab_moves: u64,
    /// Each tab's left edge in the top bar, recorded for the slide's offset.
    tab_positions: Rc<RefCell<HashMap<Tab, f32>>>,
    /// The last frame's view and the running page transition.
    shown: Option<Shown>,
    page_turn: Option<motion::Turn>,
    /// When the palette last changed, and the theme it replaced.
    reveal: Option<(Instant, Arc<Theme>)>,
    list_scroll: UniformListScrollHandle,
    room_read: Option<Task<()>>,
    room_read_revision: u64,
    /// The last full read behind the details shown, by room and whether it was the selected one.
    reloads: HashMap<(PathBuf, bool), LastRead>,
    /// The Jobs tab: history rows, the open panel and loaded details.
    jobs: JobsTab,
    job_changes: HashMap<String, Instant>,
    toast: Option<(u64, String)>,
    toast_sequence: u64,
    /// The chair tile asking "Cancel this job?" after its X was pressed.
    chair_prompt: ChairPrompt,
    /// The chair chat while it is open: in the Leader tab's chairs dock, or over the tab content
    /// when opened elsewhere. The leader terminals and `center.layout` stay as they are
    /// (`views::chat`).
    chat: Option<chat::ChatController>,
    /// Counts chat opens; a read result is only used for the open it started with.
    chat_generation: u64,
    /// The small readers of the busy chairs on screen (`views::chat`).
    previews: chat::PreviewStore,
    /// What was typed in the chair chats and sent from them (`views::chat`).
    chair_replies: crate::state::chair_reply::Replies,
    /// The chat views of the leader panes (`views::leader_chat`).
    leader_chats: leader_chat::LeaderChats,
    /// The Planning views of the leader panes (`views::meeting`).
    meetings: meeting::MeetingViews,
    jobs_scroll: UniformListScrollHandle,
    jobs_read: Option<Task<()>>,
    jobs_history: job_read::HistoryReads,
    /// Takes Escape while a job's diff covers the Jobs list.
    jobs_diff_focus: gpui::FocusHandle,
    /// Takes the keys of the Jobs panel's reason or note.
    jobs_note_focus: gpui::FocusHandle,
    /// Takes the keys of the note on a line of a job's diff.
    jobs_line_focus: gpui::FocusHandle,
    /// Takes the keys of the Jobs list's text filter.
    jobs_filter_focus: gpui::FocusHandle,
    jobs_diff_scroll: UniformListScrollHandle,
    project: gpui::Entity<ProjectView>,
    /// The Memory tab: notes, search, graph and user-note editor.
    memory: MemoryTab,
    memory_scroll: UniformListScrollHandle,
    memory_read_revision: u64,
    memory_read: Option<Task<()>>,
    memory_search_focus: gpui::FocusHandle,
    memory_finder_focus: gpui::FocusHandle,
    /// Takes the keys of the graph's "Find a note" box.
    graph_find_focus: gpui::FocusHandle,
    /// Takes the keys of the sidebar's rooms filter.
    sidebar_filter_focus: gpui::FocusHandle,
    memory_editor_focus: gpui::FocusHandle,
    memory_editor_focus_pending: bool,
    /// Takes Escape while a vault action's dialog is open.
    vault_dialog_focus: gpui::FocusHandle,
    /// The graph takes the focus on a press, so Escape leaves an open region.
    graph_focus: gpui::FocusHandle,
    /// The graph's last scene, kept while nothing it is made from changes.
    graph_scene: graph_scene::SceneCache,
    memory_input: MemoryInput,
    memory_cursor: usize,
    /// The "New note" title being typed.
    memory_title: LineInput,
    /// Takes the keys of the new-note title field.
    memory_title_focus: gpui::FocusHandle,
    /// The Merge queue or Switch leader dropdown that is open, if any.
    dropdown: Dropdown,
    /// The changed files of the jobs the open Merge queue list shows, per sealed head.
    merge_diffs: MergeDiffs,
    /// Why the last click on a changed file did not open it (bad `editor.command`, a path
    /// outside the room, a program that would not start). Cleared by the next open, a closed
    /// list and another job.
    open_error: Option<String>,
    /// Takes the keys while a dropdown is open, so Escape closes it.
    menu_focus: gpui::FocusHandle,
    quota_detail: Option<quota::Detail>,
    quota_refresh: Refresh,
    quota_refresh_task: Option<Task<()>>,
    free_tokens_open: bool,
    free_tokens_focus: gpui::FocusHandle,
    home: Option<PathBuf>,
    /// Leader terminals by room folder. They stay alive while another room is shown.
    leaders: HashMap<PathBuf, LeaderPane>,
    /// In-app wake watcher host shared with background poll, registration and exit hooks.
    wake: WakeHostHandle,
    switching: HashMap<PathBuf, Switching>,
    /// The roomia binary to run, or why there is none.
    roomia: Result<PathBuf, String>,
    /// The last failed start, by room.
    start_error: Option<(PathBuf, String)>,
    /// The model and effort picked next to each Start button.
    lead_picks: crate::state::settings::LeadPicks,
    /// The cached model lists of the Start buttons whose chooser was opened, by account.
    lead_catalogs:
        std::collections::BTreeMap<String, crate::state::settings_models::AccountCatalog>,
    closing: Closing,
    /// Rooms with running jobs while the close dialog asks about them.
    close_rooms: Vec<PathBuf>,
    /// Takes the keys while the close dialog is shown, so Escape reaches it.
    close_focus: gpui::FocusHandle,
    /// Takes the keys while the New room dialog is shown.
    new_room_focus: gpui::FocusHandle,
    /// Takes the keys while the room menu or its Rename dialog is shown.
    room_menu_focus: gpui::FocusHandle,
    /// The Sign in screen while it is open (`login`).
    login: Option<login::LoginScreen>,
    /// The Usage screen while it is open (`usage`).
    usage: Option<usage::UsagePanel>,
    /// "Resume here and end the other" in progress.
    takeover: Option<existing::Takeover>,
    /// Call approval requests that leaders' calls wait on (`views::approvals`).
    approvals: crate::state::approvals::Approvals,
    /// The previous run's crash to show on the first screen (`views::crash_notice`), if any.
    crash_notice: Option<LastCrash>,
    /// The low disk space warning (`views::crash_notice`).
    low_disk: crate::crash::LowDiskNotice,
    /// Whether the realtime limit warning (`views::crash_notice`) was dismissed.
    realtime_dismissed: bool,
    /// Move keyboard focus on the next frame, after a tab or room change.
    focus_pending: bool,
    /// The debug FPS overlay's numbers while it is on (`fps_overlay`); `None` costs nothing.
    fps: Option<crate::state::frame_stats::FrameStats>,
    fps_epoch: Instant,
    motion_frame: Rc<MotionFrame>,
    globe_power_allows_spin: bool,
    /// Whether the globe ticker runs (see `ensure_globe_ticker`).
    globe_ticking: bool,
    /// `debug.fps_overlay` as the theme last said, so only a change of it flips the overlay.
    fps_theme: bool,
    _tasks: Vec<Task<()>>,
    _quit: Subscription,
    _keys: Subscription,
    _project_events: Subscription,
}

/// What the center area shows; a change plays the page transition.
#[derive(PartialEq)]
struct Shown {
    tab: Tab,
    room: Option<PathBuf>,
    memory: Option<MemoryView>,
    diff: bool,
    live: bool,
    project: Option<ProjectSub>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MemoryInput {
    None,
    Search,
    Finder,
    /// The graph's "Find a note" box.
    GraphFinder,
    Editor,
    /// The one-line title field "New note" asks for first.
    Title,
}

impl RoomiaApp {
    pub fn new(
        theme: Theme,
        source: ThemeSource,
        settings_source: SettingsSource,
        hardware_source: HardwareSource,
        options: Options,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let fonts = Fonts::resolve(&theme, cx);
        eprintln!("UI_FONT={}", fonts.ui_family);
        let settings_path = settings_source.path().map(Path::to_owned);
        let theme_path = source.path().map(Path::to_owned);
        let theme_overridden = source.overridden();
        let file_poll_wake = Rc::new(FilePollWake::default());
        let theme_choice = options
            .settings
            .as_ref()
            .map_or_else(|_| String::new(), |file| file.settings().theme_file.clone());
        let hardware_path = hardware_source.path().map(Path::to_owned);
        let sidebar_open = theme.layout.sidebar_open;
        let motion_frame = Rc::new(MotionFrame::default());
        let wake = WakeHostHandle::default();
        let mut tasks = vec![
            Self::watch_motion(motion_frame.clone(), cx),
            Self::watch_rooms(wake.clone(), cx),
            Self::watch_room_usage(cx),
            Self::watch_selected_room(window, cx),
            Self::watch_wake(wake.clone(), cx),
            Self::watch_jobs(cx),
            Self::watch_memory(cx),
            Self::watch_files(
                source,
                settings_source,
                hardware_source,
                theme_choice,
                file_poll_wake.clone(),
                cx,
            ),
            Self::watch_approvals(cx),
            Self::watch_login_start(window, cx),
            Self::watch_model_catalogs(cx),
        ];
        if let Some(every) = crate::memory_log::interval() {
            tasks.push(Self::watch_memory_log(every, cx));
        }
        if let Some(delay) = options.exit_after {
            let start = Instant::now();
            tasks.push(cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(delay.saturating_sub(start.elapsed()))
                    .await;
                let _ = this.update(cx, |app, cx| {
                    eprintln!("{}", app.summary(cx));
                    app.end_leaders_now();
                });
                cx.update(|cx| cx.quit());
            }));
        }
        let (settings_file, settings_problem) = match options.settings {
            Ok(file) => (Some(file), None),
            Err(problem) => (None, Some(problem)),
        };
        let settings = settings_file
            .as_ref()
            .map(|file| file.settings().clone())
            .unwrap_or_default();
        let roomia = find_roomia(options.roomia.as_deref(), &settings);
        if let Err(error) = &roomia {
            eprintln!("{error}");
        }
        let mut shell = Shell::default();
        shell.set_show_missing(settings.sidebar.show_missing);
        shell.set_hidden(settings.sidebar.hidden_rooms.clone());
        // A platform quit skips the close confirmation; still leave no leader behind.
        let quit = cx.on_app_quit(|app, _| {
            app.end_leaders_now();
            async {}
        });
        let fps_theme = theme.debug.fps_overlay;
        let fps_on = fps_theme || fps_overlay::env_on();
        let keys = cx.observe_keystrokes(fps_overlay::on_key);
        let theme_note = match (options.theme_problem, &theme.source_path) {
            (Some(problem), _) => ThemeNote::FellBack(problem),
            (None, Some(path)) => ThemeNote::File(path.clone()),
            (None, None) => ThemeNote::Default,
        };
        // The Auto driver, and its status line in a shared cell the Settings window reads. Auto
        // starts from the dials it remembered in the cache folder, else from the probe.
        let auto = AutoDriver::new(
            &options.hardware,
            crate::state::hardware_auto_store::default_path()
                .map(crate::state::hardware_auto_store::AutoStore::open),
            || Some(sysload::first_start_probe()),
            std::env::var_os("ROOMIA_FRAME_STATS").is_some(),
        );
        let auto_status = Arc::new(Mutex::new(auto.status_line()));
        let theme = Arc::new(theme);
        let project = cx.new(|cx| ProjectView::new(theme.clone(), cx));
        // Visible until the platform says otherwise.
        let presence = Rc::new(Presence::default());
        project.update(cx, |project, _| project.presence = presence.clone());
        let app = cx.weak_entity();
        let visibility = window.observe_window_visibility(move |visibility, _, cx| {
            let _ = app.update(cx, |app, cx| {
                app.set_window_visible(visibility.is_visible(), cx)
            });
        });
        let project_events =
            cx.subscribe(&project, |this, _, event: &project::ProjectEvent, cx| {
                this.on_project_event(event, cx);
            });
        let center = center::Center::new(
            options.room.is_none() && settings.startup.room == "last",
            cx,
        );
        // The previous run's crash, read once by `crash::init` before it replaced the marker.
        let crash_notice = crate::crash::last_crash();
        Self {
            theme,
            theme_note,
            wanted: app_settings::startup_room(options.room, &settings),
            tab: Tab::from_setting(&settings.startup.tab),
            tab_slide_from: None,
            tab_slid_at: None,
            tab_moves: 0,
            tab_positions: Rc::new(RefCell::new(HashMap::new())),
            settings: Arc::new(settings),
            settings_file,
            settings_problem,
            settings_path,
            roomia_flag: options.roomia,
            settings_overlay: None,
            settings_return_focus: None,
            settings_login_open: false,
            plugins_window: None,
            scores_window: None,
            delete_window: None,
            theme_path,
            theme_overridden,
            file_poll_wake,
            presence,
            _visibility: visibility,
            window_active: true,
            auto,
            auto_status,
            gesture_camera: None,
            hardware: options.hardware,
            hardware_path,
            fonts,
            applied_appearance: None,
            shell,
            center,
            index_took: None,
            sidebar_open,
            sidebar_state: Default::default(),
            sidebar_moves: 0,
            sidebar_toggled_at: None,
            selected_at: None,
            shown: None,
            page_turn: None,
            reveal: None,
            list_scroll: UniformListScrollHandle::new(),
            room_read: None,
            room_read_revision: 0,
            reloads: HashMap::new(),
            jobs: JobsTab::default(),
            job_changes: HashMap::new(),
            toast: None,
            toast_sequence: 0,
            chair_prompt: ChairPrompt::default(),
            chat: None,
            chat_generation: 0,
            previews: chat::PreviewStore::default(),
            chair_replies: crate::state::chair_reply::Replies::default(),
            leader_chats: leader_chat::LeaderChats::default(),
            meetings: meeting::MeetingViews::default(),
            jobs_scroll: UniformListScrollHandle::new(),
            jobs_read: None,
            jobs_history: job_read::HistoryReads::default(),
            jobs_diff_focus: cx.focus_handle(),
            jobs_note_focus: cx.focus_handle(),
            jobs_line_focus: cx.focus_handle(),
            jobs_filter_focus: cx.focus_handle(),
            jobs_diff_scroll: UniformListScrollHandle::new(),
            project,
            memory: MemoryTab::with_persisted_filter(),
            memory_scroll: UniformListScrollHandle::new(),
            memory_read_revision: 0,
            memory_read: None,
            memory_search_focus: cx.focus_handle(),
            memory_finder_focus: cx.focus_handle(),
            graph_find_focus: cx.focus_handle(),
            sidebar_filter_focus: cx.focus_handle(),
            memory_editor_focus: cx.focus_handle(),
            memory_editor_focus_pending: false,
            vault_dialog_focus: cx.focus_handle(),
            graph_focus: cx.focus_handle(),
            graph_scene: graph_scene::SceneCache::default(),
            memory_input: MemoryInput::None,
            memory_cursor: 0,
            memory_title: LineInput::default(),
            memory_title_focus: cx.focus_handle(),
            dropdown: Dropdown::default(),
            merge_diffs: MergeDiffs::default(),
            open_error: None,
            menu_focus: cx.focus_handle(),
            quota_detail: None,
            quota_refresh: Refresh::default(),
            quota_refresh_task: None,
            free_tokens_open: false,
            free_tokens_focus: cx.focus_handle(),
            home: std::env::var_os("HOME").map(PathBuf::from),
            leaders: HashMap::new(),
            wake,
            switching: HashMap::new(),
            roomia,
            start_error: None,
            lead_picks: crate::state::settings::lead_picks(),
            lead_catalogs: std::collections::BTreeMap::new(),
            closing: Closing::Open,
            close_rooms: Vec::new(),
            close_focus: cx.focus_handle(),
            new_room_focus: cx.focus_handle(),
            room_menu_focus: cx.focus_handle(),
            login: None,
            usage: None,
            takeover: None,
            approvals: Default::default(),
            crash_notice,
            low_disk: Default::default(),
            realtime_dismissed: false,
            focus_pending: false,
            fps: fps_on.then(Default::default),
            fps_epoch: Instant::now(),
            motion_frame,
            globe_power_allows_spin: false,
            globe_ticking: false,
            fps_theme,
            _tasks: tasks,
            _quit: quit,
            _keys: keys,
            _project_events: project_events,
        }
    }

    fn watch_rooms(wake: WakeHostHandle, cx: &mut Context<Self>) -> Task<()> {
        let started = chrono::Utc::now();
        cx.spawn(async move |this, cx| {
            let mut startup = true;
            let mut pane_ids = HashMap::new();
            let mut last: Option<RegistryRead> = None;
            loop {
                let Ok((show_temporary, pane_rooms, hiding)) = this.read_with(cx, |app, _| {
                    (
                        app.settings.sidebar.show_temporary,
                        app.pane_room_paths()
                            .map(Path::to_owned)
                            .collect::<Vec<_>>(),
                        !app.shell.hidden().is_empty(),
                    )
                }) else {
                    break;
                };
                let wake_bg = wake.clone();
                let (result, ids, read) = cx
                    .background_executor()
                    .spawn(async move {
                        if last.as_ref().is_some_and(|read| {
                            read.still_holds(&pane_rooms, show_temporary, hiding, Instant::now())
                        }) {
                            return (None, pane_ids, last);
                        }
                        let mut read = RegistryRead::start(&pane_rooms, show_temporary, hiding);
                        let paths = roomia_core::registry::RoomPaths::read();
                        let (mut entries, took) =
                            read::rooms_with_paths(show_temporary || startup, &paths);
                        if startup && let Ok(entries) = &mut entries {
                            let leaders_dir = leaders::directory().ok();
                            let mut saved = leaders_dir
                                .as_deref()
                                .map(|dir| leaders::saved_rooms_located(dir, &paths))
                                .unwrap_or_default();
                            let mut reconcile = pane_rooms.clone();
                            for entry in entries.iter() {
                                saved.remove(&entry.room);
                                if entry.exists {
                                    reconcile.push(entry.room.clone());
                                    if entry.leaders.is_empty() {
                                        leader::clear_stale_switch(&entry.room, started, &paths);
                                    }
                                }
                            }
                            for room in saved {
                                reconcile.push(room.clone());
                                leader::clear_stale_switch(&room, started, &paths);
                            }
                            if let Some(dir) = leaders_dir.as_deref() {
                                wake_bg.reconcile_rooms(&reconcile, dir);
                            }
                            if !show_temporary {
                                entries.retain(|entry| !entry.temporary);
                            }
                        }
                        let moved = crate::state::panes::resolve_open_rooms(
                            &pane_rooms,
                            &paths,
                            &mut pane_ids,
                        );
                        // Hidden rooms are kept by id; read the ids only while some are hidden.
                        let room_ids = match &entries {
                            Ok(entries) if hiding => Some(
                                entries
                                    .iter()
                                    .filter_map(|entry| {
                                        let id = paths.current(&entry.room)?.id.to_string();
                                        Some((entry.room.clone(), id))
                                    })
                                    .collect::<HashMap<_, _>>(),
                            ),
                            _ => None,
                        };
                        let next = entries.as_ref().ok().map(|entries| {
                            read.finish(entries);
                            read
                        });
                        (Some((entries, took, moved, room_ids)), pane_ids, next)
                    })
                    .await;
                pane_ids = ids;
                last = read;
                if let Some((entries, took, moved, room_ids)) = result {
                    startup &= entries.is_err();
                    let alive = this.update(cx, |app, cx| {
                        app.index_took = Some(took);
                        let ids_changed = room_ids.is_some_and(|ids| app.shell.set_room_ids(ids));
                        let first = !app.shell.index_loaded();
                        if app.shell.set_entries(entries) || first || !moved.is_empty() {
                            if app.shell.index_error().is_none() {
                                app.sync_pane_rooms(&moved, cx);
                                let pending_wake: Vec<(PathBuf, u32)> = app
                                    .leaders
                                    .iter()
                                    .filter(|(_, pane)| {
                                        pane.live() && pane.wake_generation.is_none()
                                    })
                                    .filter_map(|(room, pane)| {
                                        let pid = pane.pid?;
                                        let has_session = app.shell.entries().iter().any(|entry| {
                                            entry.room == *room
                                                && entry
                                                    .leaders
                                                    .iter()
                                                    .any(|leader| leader.session.is_some())
                                        });
                                        has_session.then(|| (room.clone(), pid))
                                    })
                                    .collect();
                                for (room, pid) in pending_wake {
                                    app.sync_wake_registration(&room, pid, cx);
                                }
                            }
                            cx.notify();
                        } else if ids_changed {
                            cx.notify();
                        }
                    });
                    if alive.is_err() {
                        break;
                    }
                }
                let Ok((every, presence)) =
                    this.read_with(cx, |app, _| app.poll_wait(app.settings.poll.registry_ms))
                else {
                    break;
                };
                presence.pause(every, cx.background_executor()).await;
            }
        })
    }

    /// Refreshes CLI model catalogs at app start and at most once an hour while the app runs.
    fn watch_model_catalogs(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                let Ok((room, settings)) = this.read_with(cx, |app, _| {
                    (
                        app.shell
                            .selected()
                            .map(crate::state::settings_view::room_folder),
                        (*app.settings).clone(),
                    )
                }) else {
                    break;
                };
                let refreshed = cx
                    .background_executor()
                    .spawn(async move {
                        crate::state::settings_models::refresh_catalogs_if_due(
                            room.as_deref(),
                            &settings,
                        )
                    })
                    .await;
                if let Some(catalogs) = refreshed {
                    let alive = this.update(cx, |app, cx| {
                        if let Some(settings) = &app.settings_overlay {
                            settings.update(cx, |settings, cx| {
                                settings.sync_model_catalogs(catalogs, cx);
                            });
                        }
                    });
                    if alive.is_err() {
                        break;
                    }
                }
                let wait = crate::state::settings_models::next_refresh_delay();
                cx.background_executor().timer(wait).await;
            }
        })
    }

    fn watch_selected_room(window: &Window, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn_in(window, async move |this, cx| {
            let mut sweep = AnswerSweep::default();
            loop {
                let Ok((every, presence)) =
                    this.read_with(cx, |app, _| app.poll_wait(app.settings.poll.room_ms))
                else {
                    break;
                };
                presence.pause(every, cx.background_executor()).await;
                let Ok((selected, pending)) = this.read_with(cx, |app, _| {
                    let pending = app
                        .switching
                        .iter()
                        .filter(|(_, switch)| switch.phase == SwitchPhase::Waiting)
                        .map(|(path, switch)| (path.clone(), switch.id.clone()))
                        .collect::<Vec<_>>();
                    (app.shell.selected().map(Path::to_owned), pending)
                }) else {
                    break;
                };
                if !pending.is_empty() {
                    let ready = cx
                        .background_executor()
                        .spawn(async move {
                            pending
                                .into_iter()
                                .map(|(path, id)| {
                                    let ready = Room::open(&path)
                                        .is_ok_and(|room| leader_switch::ready(&room, &id));
                                    (path, id, ready)
                                })
                                .collect::<Vec<_>>()
                        })
                        .await;
                    let _ = this.update_in(cx, |app, window, cx| {
                        let timeout = Duration::from_secs(app.settings.switch.timeout_s);
                        let now = Instant::now();
                        for (path, id, ready) in ready {
                            if app
                                .switching
                                .get(&path)
                                .is_some_and(|switch| switch.id == id)
                            {
                                app.advance_switch(
                                    &path,
                                    SwitchEvent::Poll {
                                        ready,
                                        now,
                                        timeout,
                                    },
                                    window,
                                    cx,
                                );
                            }
                        }
                    });
                }
                if let Some(path) = selected {
                    if sweep.due(&path, Instant::now()) {
                        let Ok(binary) = this.read_with(cx, |app, _| app.roomia.clone()) else {
                            break;
                        };
                        let swept = path.clone();
                        cx.background_executor()
                            .spawn(async move { job_read::answer_unanswered(binary, &swept) })
                            .await;
                    }
                    Self::read_room(this.clone(), path, cx).await;
                }
                Self::read_other_panes(this.clone(), cx).await;
            }
        })
    }

    async fn read_room(this: gpui::WeakEntity<Self>, path: PathBuf, cx: &mut gpui::AsyncApp) {
        let read_path = path.clone();
        let Ok((own, revision, record, settings, last)) = this.read_with(cx, |app, _| {
            let selected = app.shell.selected() == Some(path.as_path());
            if selected {
                crate::crash::set_room(&path);
            }
            // Only a place that shows read details may keep them.
            let shown = if selected {
                matches!(app.shell.details(), Some(Details::Ready(_)))
            } else {
                app.center.has_details(&path)
            };
            let last = app
                .reloads
                .get(&(path.clone(), selected))
                .filter(|_| shown)
                .cloned();
            let record = app
                .leaders
                .get(&path)
                .and_then(|pane| pane.status_record.as_ref())
                .map(|record| (record.path.clone(), record.started));
            (
                app.live_leaders(),
                app.room_read_revision,
                record,
                RoomRead::of(&app.settings),
                last,
            )
        }) else {
            return;
        };
        let (read, leader_status, activity) = cx
            .background_executor()
            .spawn(async move {
                let now = Instant::now();
                let read = read::room_if_changed(&read_path, &own, settings, last.as_ref(), now);
                let status = record.map(|(path, started)| {
                    let status = read::leader_status(&path, started);
                    (path, started, status)
                });
                let activity = read
                    .as_ref()
                    .and_then(|(details, _)| details.as_ref().ok())
                    .map(crate::crash::Activity::from_room);
                (read, status, activity)
            })
            .await;
        let _ = this.update(cx, |app, cx| {
            if app.room_read_revision != revision {
                return;
            }
            let selected = app.shell.selected() == Some(path.as_path());
            let mut changed = false;
            let mut repaint = false;
            if let Some((details, last)) = read {
                match last {
                    Some(last) => app.reloads.insert((path.clone(), selected), last),
                    None => app.reloads.remove(&(path.clone(), selected)),
                };
                let change = if selected {
                    crate::crash::set_activity(activity);
                    if details.is_err()
                        && let Some(last) = app.center.last_details(&path)
                    {
                        app.shell.recall(&path, last);
                    }
                    let change = app.shell.set_details(&path, details);
                    if change == DetailsChange::Changed {
                        crate::crash::event("room reload");
                    }
                    change
                } else {
                    app.center.set_details(&path, details)
                };
                // A tick moves only the clock fields: repaint so they keep counting, without
                // the reload a real change brings.
                changed = change == DetailsChange::Changed;
                repaint = change != DetailsChange::None;
                if changed && app.shows_planning(&path) {
                    app.sync_planning_leader(&path);
                }
            }
            // A read started before exit or restart belongs to the previous pane.
            let mut wake_sync_pid = None;
            if let Some((record_path, started, status)) = leader_status
                && let Some(pane) = app.leaders.get_mut(&path)
                && pane
                    .status_record
                    .as_ref()
                    .is_some_and(|record| record.path == record_path && record.started == started)
                && pane.status != status
            {
                pane.status = status;
                wake_sync_pid = pane.live().then_some(pane.pid).flatten();
                changed = true;
            }
            if let Some(pid) = wake_sync_pid {
                app.sync_wake_registration(&path, pid, cx);
            }
            if changed && selected {
                app.sync_project(cx);
                app.read_merge_diffs(cx);
            }
            if changed || repaint {
                cx.notify();
            }
        });
    }

    /// Polls every room that has a live leader pane for wake registration updates and unread mail.
    /// Touches no disk when no leader pane is live; wake ticks need a watchable registration, and
    /// the idle-mail notice reads each live pane's mailbox unless it is turned off.
    fn watch_wake(wake: WakeHostHandle, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            let mut last_leaders_stamp = None::<std::time::SystemTime>;
            let mut checked_panes = std::collections::HashSet::<(PathBuf, u32)>::new();
            loop {
                let Ok((every, presence)) =
                    this.read_with(cx, |app, _| app.poll_wait(app.settings.poll.wake_ms))
                else {
                    break;
                };
                presence.pause(every, cx.background_executor()).await;
                // Output counters are read before the mailboxes, so later output is seen next poll.
                let Ok((idle_on, terminals)) = this.read_with(cx, |app, cx| {
                    let terminals = app
                        .leaders
                        .iter()
                        .filter(|(_, pane)| pane.live())
                        .map(|(room, pane)| {
                            let reads = pane.view.read(cx).session().reads();
                            (room.clone(), pane.pid, reads)
                        })
                        .collect::<Vec<_>>();
                    (app.settings.leader.idle_mail_s > 0, terminals)
                }) else {
                    break;
                };
                let Ok(panes) = this.read_with(cx, |app, _| {
                    app.leaders
                        .iter()
                        .filter(|(_, pane)| pane.live())
                        .map(|(room, pane)| {
                            (
                                room.clone(),
                                pane.pid,
                                pane.wake_generation,
                                pane.wake_pending,
                                (pane.wake_failure.clone(), pane.wake_delivery),
                            )
                        })
                        .collect::<Vec<_>>()
                }) else {
                    break;
                };
                if panes.is_empty() {
                    checked_panes.clear();
                    continue;
                }
                let wake_bg = wake.clone();
                let (next_stamp, next_checked, registered, pending, unavailable, reports, idle) =
                    cx.background_executor()
                        .spawn(async move {
                            let idle: Vec<_> = terminals
                                .into_iter()
                                .map(|(room, pid, reads)| {
                                    let waiting =
                                        idle_on && crate::state::wake::mail_waiting(&room);
                                    (room, pid, reads, waiting)
                                })
                                .collect();
                            let leaders_dir = leaders::directory().ok();
                            let current_stamp = leaders_dir
                                .as_deref()
                                .and_then(|dir| std::fs::metadata(dir).ok()?.modified().ok());
                            let dir_changed =
                                current_stamp.is_some() && current_stamp != last_leaders_stamp;
                            let live_keys: std::collections::HashSet<(PathBuf, u32)> = panes
                                .iter()
                                .filter_map(|(room, pid, ..)| Some((room.clone(), (*pid)?)))
                                .collect();
                            checked_panes.retain(|key| live_keys.contains(key));

                            let mut newly_registered = Vec::new();
                            let mut pending_panes = Vec::new();
                            let mut unavailable_panes = Vec::new();
                            let mut tick_rooms = Vec::new();
                            let mut shown_reports = Vec::new();
                            for (room, pid, current_generation, was_pending, shown) in panes {
                                let mut effective_generation = current_generation;
                                if let Some(pid) = pid {
                                    shown_reports.push((room.clone(), pid, shown));
                                }
                                if let (Some(dir), Some(pid)) = (leaders_dir.as_deref(), pid) {
                                    let first_check = checked_panes.insert((room.clone(), pid));
                                    // A pane whose session id is still unbound (a Codex launch
                                    // before its first turn) retries every poll until it binds.
                                    if first_check || dir_changed || was_pending {
                                        match wake_bg.register_for_pane(
                                            &room,
                                            dir,
                                            pid,
                                            current_generation,
                                        ) {
                                            Ok(crate::state::wake::BindState::Bound(
                                                generation,
                                            )) => {
                                                // Re-apply when the pane was pending so the marker
                                                // clears even if the generation did not change.
                                                if current_generation != Some(generation)
                                                    || was_pending
                                                {
                                                    newly_registered.push((
                                                        room.clone(),
                                                        pid,
                                                        generation,
                                                    ));
                                                }
                                                effective_generation = Some(generation);
                                            }
                                            Ok(crate::state::wake::BindState::Pending) => {
                                                if !was_pending {
                                                    pending_panes.push((room.clone(), pid));
                                                }
                                            }
                                            Ok(crate::state::wake::BindState::Unavailable(
                                                reason,
                                            )) => {
                                                unavailable_panes.push((room.clone(), pid, reason));
                                            }
                                            Ok(crate::state::wake::BindState::Keep) => {}
                                            Err(error) => {
                                                eprintln!(
                                                    "wake register {}: {error:#}",
                                                    room.display()
                                                );
                                            }
                                        }
                                    }
                                }
                                if effective_generation.is_some() {
                                    tick_rooms.push(room);
                                }
                            }
                            if !tick_rooms.is_empty() {
                                for (room, error) in
                                    wake_bg.tick_rooms(&tick_rooms, chrono::Utc::now())
                                {
                                    eprintln!("wake tick {}: {error:#}", room.display());
                                }
                            }
                            let mut failures = wake_bg.failures(&tick_rooms);
                            let mut deliveries = wake_bg.deliveries(&tick_rooms);
                            let changed_reports: Vec<_> = shown_reports
                                .into_iter()
                                .filter_map(|(room, pid, shown)| {
                                    let report = (failures.remove(&room), deliveries.remove(&room));
                                    (report != shown).then_some((room, pid, report))
                                })
                                .collect();
                            (
                                current_stamp,
                                checked_panes,
                                newly_registered,
                                pending_panes,
                                unavailable_panes,
                                changed_reports,
                                idle,
                            )
                        })
                        .await;
                last_leaders_stamp = next_stamp;
                checked_panes = next_checked;
                let alive = this.update(cx, |app, cx| {
                    // Every poll, since time alone can bring the notice up.
                    for (room, pid, reads, waiting) in idle {
                        app.observe_idle_mail(&room, pid, reads, waiting, cx);
                    }
                    if !registered.is_empty()
                        || !pending.is_empty()
                        || !unavailable.is_empty()
                        || !reports.is_empty()
                    {
                        for (room, pid, generation) in registered {
                            app.apply_wake_generation(&room, pid, generation, cx);
                        }
                        for (room, pid) in pending {
                            app.mark_wake_pending(&room, pid, cx);
                        }
                        for (room, pid, reason) in unavailable {
                            app.mark_wake_unavailable(&room, pid, reason, cx);
                        }
                        for (room, pid, (failure, delivery)) in reports {
                            app.set_wake_report(&room, pid, failure, delivery, cx);
                        }
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        })
    }

    fn watch_jobs(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                let Ok((every, presence)) =
                    this.read_with(cx, |app, _| app.poll_wait(app.settings.poll.jobs_ms))
                else {
                    break;
                };
                presence.pause(every, cx.background_executor()).await;
                let Ok(read) = this.update(cx, |app, _| {
                    polls_job_history(app.presence.visible(), app.shown_tab())
                        .then(|| app.start_job_history())
                        .flatten()
                }) else {
                    break;
                };
                if let Some(read) = read {
                    Self::read_job_history(this.clone(), read, cx).await;
                }
            }
        })
    }

    /// Appends one memory log line now and then every `every` (`ROOMIA_MEMORY_LOG`). It only
    /// reads the app and never repaints; the files are read and written off the UI thread.
    fn watch_memory_log(every: Duration, cx: &mut Context<Self>) -> Task<()> {
        let Some(dir) = crate::crash::state_dir() else {
            return Task::ready(());
        };
        let start = Instant::now();
        cx.spawn(async move |this, cx| {
            loop {
                let Ok(sizes) = this.read_with(cx, |app, cx| app.collection_sizes(cx)) else {
                    break;
                };
                let dir = dir.clone();
                let written = cx
                    .background_executor()
                    .spawn(async move { crate::memory_log::append(&dir, start.elapsed(), &sizes) })
                    .await;
                if let Err(error) = written {
                    eprintln!("memory log: {error}");
                }
                cx.background_executor().timer(every).await;
            }
        })
    }

    /// The sizes of the app's own caches and collections that can grow or feed the GPU.
    fn collection_sizes(&self, cx: &gpui::App) -> Vec<(&'static str, u64)> {
        let (bodies, body_bytes) = self.memory.body_cache_stats();
        let (label_lines, label_sizes) = graph_scene::label_cache_sizes();
        let mut sizes: Vec<(&'static str, u64)> = [
            ("memory_notes", self.memory.notes().len()),
            ("graph_nodes", self.memory.graph.len()),
            ("graph_edges", self.memory.graph.edges.len()),
            ("note_bodies", bodies),
            ("note_body_bytes", body_bytes),
            ("label_lines", label_lines),
            ("label_font_sizes", label_sizes),
            ("job_details", self.jobs.details_held()),
            ("merge_diffs", self.merge_diffs.held()),
            ("room_reads", self.reloads.len()),
            ("chair_previews", self.previews.held()),
            ("leader_terminals", self.leaders.len()),
            ("windows", cx.windows().len()),
        ]
        .map(|(name, size)| (name, size as u64))
        .to_vec();
        sizes.extend(self.graph_scene.sizes());
        sizes.extend(self.project.read(cx).sizes(cx));
        sizes
    }

    fn watch_memory(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                let Ok((every, presence)) =
                    this.read_with(cx, |app, _| app.poll_wait(app.settings.poll.memory_ms))
                else {
                    break;
                };
                presence.pause(every, cx.background_executor()).await;
                let Ok((selected, include_logs)) = this.read_with(cx, |app, _| {
                    (
                        // The sidebar's vault card reads the notes too, unless it only
                        // shows the last note and a snapshot is already loaded.
                        needs_full_read(
                            app.shown_tab() == Tab::Memory,
                            app.sidebar_open,
                            app.memory.preview,
                            app.memory.has_full_read(),
                        )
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
        let Ok(Some((revision, previous, staleness_due, level))) = this.update(cx, |app, _| {
            app.memory.show_room(&path);
            // No vault read while nobody can see it: `watch_memory` reads on the return.
            app.presence.visible().then(|| {
                (
                    app.memory_read_revision,
                    app.memory.latest_snapshot(),
                    app.memory.take_staleness_due(Instant::now()),
                    app.hardware.level,
                )
            })
        }) else {
            return;
        };
        // First read of this room: paint the map from the disk index (plan H12) before any
        // `.md` is read. Opening it is one file read off the UI thread; a missing or bad index
        // only means this step is skipped and the refresh below is the first picture.
        if previous.is_none() {
            let index_path = path.clone();
            let early = cx
                .background_executor()
                .spawn(async move {
                    crate::state::memory_read::read_from_index(&index_path, include_logs)
                })
                .await;
            match early {
                Ok(Some(snapshot)) => {
                    let _ = this.update(cx, |app, cx| {
                        if app.memory_read_revision == revision
                            && app.shell.selected() == Some(path.as_path())
                            && app.memory.latest_snapshot().is_none()
                            && app.memory.set_snapshot(&path, Ok(snapshot))
                        {
                            app.drive_graph_prep(cx);
                        }
                    });
                }
                Ok(None) => {}
                Err(error) => eprintln!("vault index: {error}; rebuilding it after the read"),
            }
        }
        let read_path = path.clone();
        // The refresh (plan H13), off the UI thread: the stat walk and `git diff` name the notes
        // to read again, the disk index is updated, and the snapshot is built from it, stubs
        // only. The staleness pass (core's full read, every body, dropped at once) runs on the
        // room's first refresh and then every `STALENESS_EVERY`. An unchanged vault reads no
        // note and costs the UI nothing.
        let changed = cx
            .background_executor()
            .spawn(async move {
                let states = staleness_due
                    .then(|| crate::state::memory_read::staleness(&read_path))
                    .and_then(|states| {
                        states
                            .map_err(|error| eprintln!("vault staleness: {error}"))
                            .ok()
                    });
                let latest = previous.as_deref();
                let stamp = latest.and_then(|latest| latest.as_ref().ok().map(|s| s.stamp));
                match crate::state::memory_read::refresh(
                    &read_path,
                    include_logs,
                    states.as_ref(),
                    stamp,
                    level,
                ) {
                    Ok(snapshot) => snapshot.map(Ok),
                    // The same error again changes nothing on screen.
                    Err(error) => (latest.and_then(|latest| latest.as_ref().err()) != Some(&error))
                        .then_some(Err(error)),
                }
            })
            .await;
        let _ = this.update(cx, |app, cx| {
            if let Some(result) = changed
                && app.memory_read_revision == revision
                && app.shell.selected() == Some(path.as_path())
                && app.memory.set_snapshot(&path, result)
            {
                app.drive_graph_prep(cx);
            }
        });
    }

    /// Starts, or schedules, the next graph rebuild: the work runs on a background thread, at
    /// most ten times a second, and the UI thread only swaps the result in.
    pub(super) fn drive_graph_prep(&mut self, cx: &mut Context<Self>) {
        match self.memory.next_graph_step(Instant::now()) {
            GraphStep::Idle => {}
            GraphStep::Wait(after) => {
                cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(after).await;
                    let _ = this.update(cx, |app, cx| {
                        app.memory.graph_timer_fired();
                        app.drive_graph_prep(cx);
                    });
                })
                .detach();
            }
            GraphStep::Start(job) => {
                cx.spawn(async move |this, cx| {
                    let built = cx
                        .background_executor()
                        .spawn(async move { job.run() })
                        .await;
                    let retired = this.update(cx, |app, cx| {
                        let retired = app.memory.apply_graph(built);
                        cx.notify();
                        app.drive_graph_prep(cx);
                        if app.memory.graph.positions_pending() {
                            app.follow_graph_positions(cx);
                        }
                        retired
                    });
                    if let Ok(Some(retired)) = retired {
                        cx.background_executor()
                            .spawn(async move { drop(retired) })
                            .detach();
                    }
                })
                .detach();
            }
        }
    }

    /// The physics thread is catching up with a new graph while the card is the only thing on
    /// screen (nothing else repaints): look again shortly, and repaint once its positions arrive.
    fn follow_graph_positions(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            for _ in 0..100 {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(30))
                    .await;
                let Ok(pending) = this.update(cx, |app, cx| {
                    app.memory.graph.poll();
                    let pending = app.memory.graph.positions_pending();
                    if !pending {
                        cx.notify();
                    }
                    pending
                }) else {
                    return;
                };
                if !pending {
                    return;
                }
            }
        })
        .detach();
    }

    /// Computes the card's picture once, for a graph whose physics has not run.
    fn spawn_card_layout(&mut self, job: PreviewJob, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let layout = cx
                .background_executor()
                .spawn(async move { job.run(memory_graph::CARD_LIMITS) })
                .await;
            let _ = this.update(cx, |app, cx| {
                if app.memory.graph.apply_preview(layout) {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Reads the selected room's job history now (the Jobs tab opened, a cancel finished).
    fn read_jobs(&mut self, cx: &mut Context<Self>) {
        let Some(read) = self.start_job_history() else {
            return;
        };
        self.jobs_read =
            Some(cx.spawn(async move |this, cx| Self::read_job_history(this, read, cx).await));
    }

    fn start_job_history(&mut self) -> Option<job_read::HistoryRead> {
        let path = self.shell.selected()?.to_owned();
        self.jobs.show_room(&path);
        Some(self.jobs_history.start(path))
    }

    async fn read_job_history(
        this: gpui::WeakEntity<Self>,
        read: job_read::HistoryRead,
        cx: &mut gpui::AsyncApp,
    ) {
        let response = cx
            .background_executor()
            .spawn(async move { read.run() })
            .await;
        let _ = this.update(cx, |app, cx| {
            let Some(path) = app.shell.selected() else {
                return;
            };
            let Some(rows) = app.jobs_history.accept(response, path) else {
                return;
            };
            if app.jobs.rows() != Some(&rows) && motion::moving() {
                let previous: HashMap<_, _> = app
                    .jobs
                    .row_list()
                    .iter()
                    .map(|row| (row.id.as_str(), row))
                    .collect();
                let now = Instant::now();
                app.job_changes
                    .retain(|_, at| now.duration_since(*at) < Duration::from_millis(670));
                for row in rows.iter().flatten() {
                    if previous.get(row.id.as_str()).is_some_and(|old| {
                        old.status != row.status
                            || old.stage != row.stage
                            || old.review != row.review
                            || old.landed_outside != row.landed_outside
                            || old.state_text() != row.state_text()
                    }) {
                        app.job_changes.insert(row.id.clone(), now);
                    }
                }
            }
            if app.jobs.set_rows(path, rows) {
                app.refresh_open_job(cx);
                cx.notify();
            }
        });
    }

    /// Checks the theme, settings and hardware files every `poll.files_ms` and applies a
    /// change.
    fn watch_files(
        mut theme: ThemeSource,
        mut settings: SettingsSource,
        mut hardware: HardwareSource,
        mut theme_choice: String,
        wake: Rc<FilePollWake>,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        let mut sampler = PlatformSampler::new();
        let mut pressure = sysload::MemoryPressure::default();
        cx.spawn(async move |this, cx| {
            loop {
                let force = wake.pending.take();
                let (back, loaded, settings_read, hardware_read, sample, power_source, stalls) = cx
                    .background_executor()
                    .spawn(async move {
                        if force {
                            settings = SettingsSource::new(settings.path().map(Path::to_owned));
                        }
                        let read = settings.poll();
                        if let Some(Ok(file)) = &read {
                            theme_choice.clone_from(&file.settings().theme_file);
                        }
                        let loaded = theme.poll(&theme_choice, force).map(|loaded| {
                            let path = theme.path().map(Path::to_owned);
                            let file = path.as_deref().and_then(|path| TomlFile::load(path).ok());
                            (loaded, path, file)
                        });
                        let hardware_read = hardware.poll();
                        // Load and power share the existing hardware poll.
                        let sample = sampler.sample();
                        (
                            (theme, settings, hardware, sampler, theme_choice),
                            loaded,
                            read,
                            hardware_read,
                            sample,
                            power::current(),
                            sysload::memory_pressure(),
                        )
                    })
                    .await;
                (theme, settings, hardware, sampler, theme_choice) = back;
                let reclaim = pressure.reclaim(stalls);
                let alive = this.update(cx, |app, cx| {
                    if let Some(read) = settings_read {
                        app.apply_settings(read, cx);
                        cx.notify();
                    }
                    if let Some((loaded, path, file)) = loaded {
                        app.apply_theme(loaded, path, cx);
                        if let Some(settings) = app.settings_overlay.clone() {
                            settings.update(cx, |settings, cx| {
                                settings.sync_theme(app, file, cx);
                            });
                        }
                        if let Some(window) = app.plugins_window {
                            let _ = window.update(cx, |plugins, _, cx| {
                                plugins.sync_theme(app.theme.clone(), app.fonts.clone(), cx);
                            });
                        }
                        if let Some(window) = app.scores_window {
                            let _ = window.update(cx, |scores, _, cx| {
                                scores.sync_theme(app.theme.clone(), app.fonts.clone(), cx);
                            });
                        }
                        cx.notify();
                    }
                    if let Some(config) = hardware_read {
                        app.apply_hardware(config, cx);
                        cx.notify();
                    }
                    let globe_power_allows_spin = power_source != power::Power::Battery;
                    if app.globe_power_allows_spin != globe_power_allows_spin {
                        app.globe_power_allows_spin = globe_power_allows_spin;
                        cx.notify();
                    }
                    crate::crash::tick();
                    if app.low_disk.update(crate::crash::low_disk()) {
                        cx.notify();
                    }
                    if reclaim {
                        app.memory.release_bodies();
                        app.graph_scene.release(cx);
                        app.project.update(cx, |project, _| project.release_image());
                    }
                    app.auto_tick(sample, cx);
                    app.sync_project(cx);
                    let (every, presence) = app.poll_wait(app.settings.poll.files_ms);
                    let every = if presence.visible() {
                        every
                    } else {
                        every.min(HIDDEN_TICK_MAX)
                    };
                    (every, presence)
                });
                let Ok((every, presence)) = alive else {
                    break;
                };
                if reclaim {
                    cx.background_executor()
                        .spawn(async {
                            roomia_core::jobs::Jobs::clear_record_cache();
                            sysload::trim_heap();
                        })
                        .await;
                }
                // A wait begun while hidden also ends when the window returns.
                let returns = (!presence.visible()).then(|| presence.returns.get());
                let _ = poll_fn(|cx| {
                    let returned =
                        returns.is_some_and(|seen| presence.poll_returned(seen, cx).is_ready());
                    if wake.pending.get() || returned {
                        Poll::Ready(())
                    } else {
                        wake.waiter.set(Some(cx.waker().clone()));
                        Poll::Pending
                    }
                })
                .with_timeout(every, cx.background_executor())
                .await;
                wake.waiter.take();
            }
        })
    }

    /// A new read of settings.json. A bad file keeps the settings in use and shows why.
    fn apply_settings(&mut self, read: Result<SettingsFile, String>, cx: &mut Context<Self>) {
        let file = match read {
            Ok(file) => file,
            Err(problem) => {
                if self.settings_problem.as_ref() != Some(&problem) {
                    eprintln!("settings: {problem}");
                }
                self.settings_problem = Some(problem);
                self.settings_file = None;
                return;
            }
        };
        self.settings_problem = None;
        let new = file.settings().clone();
        self.settings_file = Some(file);
        if new == *self.settings {
            return;
        }
        let old = std::mem::replace(&mut self.settings, Arc::new(new));
        let new = self.settings.clone();
        if old.language != new.language {
            roomia_i18n::select(&new.language);
            cx.refresh_windows();
        }
        if old.sidebar.show_missing != new.sidebar.show_missing {
            self.shell.set_show_missing(new.sidebar.show_missing);
        }
        // Ids of rooms hidden by hand in settings.json come with the next registry read.
        if old.sidebar.hidden_rooms != new.sidebar.hidden_rooms {
            self.shell.set_hidden(new.sidebar.hidden_rooms.clone());
        }
        if old.roomia_binary != new.roomia_binary && self.roomia_flag.is_none() {
            self.roomia = find_roomia(None, &new);
        }
        if old.sidebar.show_temporary != new.sidebar.show_temporary {
            // Read the registry now so the list follows the switch.
            cx.spawn(async move |this, cx| {
                let (entries, took) = cx
                    .background_executor()
                    .spawn(async move { read::rooms(new.sidebar.show_temporary) })
                    .await;
                let _ = this.update(cx, |app, cx| {
                    app.index_took = Some(took);
                    if app.shell.set_entries(entries) {
                        cx.notify();
                    }
                });
            })
            .detach();
        }
    }

    /// A new read of hardware.toml. Parsing is lenient, so every read applies; its warnings
    /// show on the Performance page.
    fn apply_hardware(&mut self, config: HardwareConfig, cx: &mut Context<Self>) {
        if config != self.hardware {
            self.hardware = config;
            if self.auto.reload(&self.hardware).is_some() {
                self.push_knobs(cx);
            }
            self.publish_auto_status();
        }
    }

    /// Waits for paint to arm the timer, then asks for one repaint at the next deadline.
    fn watch_motion(frame: Rc<MotionFrame>, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            let mut last_tick = None::<Instant>;
            loop {
                let deadline = frame.deadline.get();
                if let Some(at) = deadline {
                    let at = last_tick.map_or(at, |last| at.max(last + MOTION_FRAME));
                    let delay = at.saturating_duration_since(Instant::now());
                    if delay.is_zero() {
                        frame.set_deadline(None);
                        last_tick = Some(Instant::now());
                        if this.update(cx, |_, cx| cx.notify()).is_err() {
                            break;
                        }
                    } else {
                        let _ = frame
                            .changed(deadline)
                            .with_timeout(delay, cx.background_executor())
                            .await;
                        frame.waiter.take();
                    }
                } else {
                    frame.changed(None).await;
                }
            }
        })
    }

    /// The window was hidden (covered, minimized, on a sleeping screen) or is seen again.
    fn set_window_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if !self.presence.set_visible(visible) {
            return;
        }
        for pane in self.leaders.values() {
            pane.view
                .update(cx, |terminal, cx| terminal.set_unseen(!visible, cx));
        }
        if visible {
            // An open chat's job may have finished meanwhile: ask at once, not beats from now.
            self.check_open_chat_now();
        } else {
            self.motion_frame.set_deadline(None);
        }
        // The Project pane's polls take their interval from here.
        self.sync_project(cx);
        if visible {
            cx.notify();
        }
    }

    fn globe_can_spin(&self) -> bool {
        self.presence.visible()
            && self.window_active
            && self.globe_power_allows_spin
            && motion::moving()
    }

    /// Starts the [`GLOBE_FRAME`] ticker when a globe may be shown. A tick only repaints after a
    /// globe was painted, and the next render can restart the ticker after it stops.
    fn ensure_globe_ticker(&mut self, cx: &mut Context<Self>) {
        let sidebar_globe = self.sidebar_open
            && self.memory.preview == VaultPreview::Graph
            && matches!(self.memory.snapshot(), Some(Ok(_)))
            && self.memory.graph.len() > 0;
        let graph_globe = self.shown_tab() == Tab::Memory && self.memory.view == MemoryView::Graph;
        let may_show = sidebar_globe || graph_globe;
        if self.globe_ticking || !may_show || !self.globe_can_spin() {
            return;
        }
        self.globe_ticking = true;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(GLOBE_FRAME).await;
                let painted = globe::visible_this_frame();
                let alive = this.update(cx, |app, cx| {
                    let go = painted && app.globe_can_spin();
                    if go {
                        cx.notify();
                    } else {
                        app.globe_ticking = false;
                    }
                    go
                });
                if !matches!(alive, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    /// Seconds since the app started: the clock Auto's controller runs on.
    fn poll_every(&self, base_ms: u64) -> std::time::Duration {
        let scale = self.auto.knobs().poll_scale;
        if self.presence.visible() {
            crate::state::settings::effective_interval(base_ms, scale, self.window_active)
        } else {
            crate::state::settings::hidden_interval(base_ms, scale)
        }
    }

    /// [`Self::poll_every`] with what waits it out, see [`Presence::pause`].
    fn poll_wait(&self, base_ms: u64) -> (Duration, Rc<Presence>) {
        (self.poll_every(base_ms), self.presence.clone())
    }

    fn auto_now(&self) -> f64 {
        self.fps_epoch.elapsed().as_secs_f64()
    }

    /// Whether the graph is being dragged, panned or zoomed: its camera moved since the last poll.
    fn graph_gesture(&mut self) -> bool {
        let graph = &self.memory.graph;
        let camera = (graph.camera.center, graph.camera.zoom);
        let moved = self.gesture_camera.replace(camera) != Some(camera);
        moved || !matches!(graph.drag, crate::state::memory::Drag::None)
    }

    /// Stores the Auto controller's status line in the shared cell the Settings window reads.
    fn publish_auto_status(&self) {
        let line = self.auto.status_line();
        let mut status = self
            .auto_status
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        *status = line;
    }

    /// The periodic poll: feeds the system sample to Auto and applies knobs that were waiting.
    fn auto_tick(&mut self, sample: sysload::SysSample, cx: &mut Context<Self>) {
        let now = self.auto_now();
        if let Some(line) = self.auto.sys(sample, now, &self.hardware) {
            eprintln!("{line}");
        }
        let gesture = self.graph_gesture();
        if self.auto.take_pending(gesture).is_some() {
            self.push_knobs(cx);
            cx.notify();
        }
        self.publish_auto_status();
    }

    /// New effective knobs: the graph reads them at its next render, open terminals now.
    fn push_knobs(&mut self, cx: &mut Context<Self>) {
        self.memory.graph.set_knobs(*self.auto.knobs());
        self.retheme_terminals(cx);
    }

    /// Ends a render: feeds Auto the frame time and prints a statistics line when one is due.
    fn finish_frame(&mut self, started: Instant, low_power: bool) {
        let ms = started.elapsed().as_secs_f32() * 1000.0;
        crate::crash::frame(ms);
        let now = self.auto_now();
        // This render follows the last paint's own frame request, or a drag in progress: the
        // interval since the previous render is then real frame time, not the app sitting idle.
        let graph = &self.memory.graph;
        let requested = graph.frame_requested.take();
        let dragging = !matches!(graph.drag, crate::state::memory::Drag::None);
        let throttled = !self.window_active || low_power;
        self.auto.note_continuing(requested, dragging, throttled);
        if let Some(line) = self.auto.finish_render(ms, now, &self.hardware) {
            eprintln!("{line}");
        }
        self.publish_auto_status();
    }

    fn apply_theme(&mut self, loaded: Loaded, path: Option<PathBuf>, cx: &mut Context<Self>) {
        self.theme_path = path;
        // A bad file, whether edited, reloaded or newly picked, keeps the active theme.
        let (theme, note) = self.theme_note.after(loaded);
        if let Some(problem) = note.problem() {
            eprintln!("theme: {}", problem.notice());
        }
        self.theme_note = note;
        let Some(theme) = theme else { return };
        crate::crash::event(if theme.fonts != self.theme.fonts {
            "theme and fonts changed"
        } else {
            "theme changed"
        });
        if theme.fonts != self.theme.fonts {
            self.fonts = Fonts::resolve(&theme, cx);
        }
        // `layout.sidebar_open` opens or closes the sidebar when it changes.
        if theme.layout.sidebar_open != self.theme.layout.sidebar_open
            && theme.layout.sidebar_open != self.sidebar_open
        {
            self.sidebar_open = theme.layout.sidebar_open;
            self.sidebar_moves += 1;
            self.sidebar_toggled_at = Some(Instant::now());
        }
        self.follow_theme_fps(theme.debug.fps_overlay);
        let before = self.shown_tab();
        let terminal_changed = theme.terminal != self.theme.terminal;
        if theme.colors != self.theme.colors {
            self.reveal = motion::start_reveal(&self.theme, motion::theme_style(), Instant::now());
        }
        self.theme = Arc::new(theme);
        if before != self.shown_tab() {
            self.settings_return_focus = None;
            self.focus_pending = true;
        }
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

    /// Whether the room-selection animations (sidebar row highlight and pane fade) play this
    /// frame: motion is on and a room was really selected within `motion.select_ms`.
    pub(super) fn selection_plays(&self) -> bool {
        let young = self.selected_at.map(|at| at.elapsed().as_millis() as u64);
        sidebar::slide_plays(young, self.theme.motion.select_ms, motion::moving())
    }

    fn select_room(&mut self, path: PathBuf, tab: Tab, cx: &mut Context<Self>) {
        if !self.shell.select(&path) {
            return;
        }
        self.free_tokens_open = false;
        self.jobs_history.invalidate();
        self.selected_at = Some(Instant::now());
        let remembered = path.clone();
        cx.background_executor()
            .spawn(async move {
                if let Err(error) = app_settings::remember_room(&remembered) {
                    eprintln!("could not remember the selected room: {error}");
                }
            })
            .detach();
        self.memory_input = MemoryInput::None;
        self.memory_editor_focus_pending = false;
        self.settings_return_focus = None;
        self.jobs_scroll = UniformListScrollHandle::new();
        self.jobs.show_room(&path);
        self.memory.show_room(&path);
        self.focus_pending = true;
        self.show_tab(tab, cx);
        self.read_selected_room(cx);
        cx.notify();
    }

    /// Shows `tab` for the selected room: moves the keyboard (see [`Tab::on_show`]) and reads
    /// the tab's list now.
    fn show_tab(&mut self, tab: Tab, cx: &mut Context<Self>) {
        let before = self.shown_tab();
        self.tab = tab;
        // Choosing a tab or a room ends an open chat (Back does it through `close_chat`).
        self.drop_chat();
        self.dropdown.close();
        let shown = self.shown_tab();
        if shown != before {
            self.settings_return_focus = None;
            self.tab_slide_from = Some(before);
            self.tab_slid_at = Some(Instant::now());
            self.tab_moves += 1;
        }
        let work = shown.on_show();
        // Clicking the tab already shown keeps the keyboard where it is (the Memory editor).
        if shown != before || work.focus_terminal || work.focus_project {
            self.focus_pending = true;
        }
        self.sync_project(cx);
        if work.read_jobs {
            self.read_jobs(cx);
            self.read_merge_diffs(cx);
        }
        if !work.read_memory {
            self.memory_input = MemoryInput::None;
        }
        // The sidebar's vault card shows the room's notes whatever tab is open, unless
        // it only shows the last note and a snapshot is already loaded.
        if needs_full_read(
            work.read_memory,
            self.sidebar_open,
            self.memory.preview,
            self.memory.has_full_read(),
        ) {
            self.read_memory(cx);
        }
    }

    fn read_selected_room(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.shell.selected().map(Path::to_owned) else {
            return;
        };
        // An older periodic read may still be running when a selection or refresh asks for a read.
        self.room_read_revision += 1;
        self.reloads.remove(&(path.clone(), true));
        self.room_read =
            Some(cx.spawn(async move |this, cx| Self::read_room(this, path, cx).await));
    }

    /// One line on what the window holds, printed by `--exit-after-ms` for start-up checks.
    fn summary(&self, cx: &gpui::App) -> String {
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
            ThemeNote::FellBack(problem) | ThemeNote::Kept(problem) => {
                format!("THEME={} ({})", self.theme.name, problem.notice())
            }
        };
        let settings = match (&self.settings_problem, &self.settings_path) {
            (Some(problem), _) => format!("SETTINGS=file not applied: {problem}"),
            (None, Some(path))
                if self
                    .settings_file
                    .as_ref()
                    .is_some_and(SettingsFile::exists) =>
            {
                format!("SETTINGS=from {}", path.display())
            }
            _ => "SETTINGS=defaults".to_owned(),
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
        let project = self.project.read(cx).summary();
        format!("{rooms}\n{selected}\n{theme}\n{settings}\n{leaders}\nPROJECT={project}")
    }

    /// Shows the workspace file `path` on `line` in the Project tab.
    fn open_code(&mut self, path: String, line: u32, cx: &mut Context<Self>) {
        self.show_tab(Tab::Project, cx);
        let room = self.shell.selected().map(Path::to_owned);
        self.project
            .update(cx, |project, cx| project.open_at(room, path, line, cx));
    }

    fn sync_project(&self, cx: &mut Context<Self>) {
        let (source, room) = match self.shell.details() {
            Some(Details::Ready(room)) => (
                ProjectSource::Workspace(room.workspace.clone()),
                Some(room.room.clone()),
            ),
            Some(Details::Loading) => (ProjectSource::Loading, None),
            Some(Details::Failed(_)) => (ProjectSource::Unavailable, None),
            None => (ProjectSource::NoRoom, None),
        };
        let knobs = self.auto.knobs();
        let title = room
            .as_deref()
            .map_or_else(String::new, |room| self.room_name(room));
        let config = project::ProjectConfig {
            room,
            title,
            every: self.poll_every(self.settings.poll.files_ms),
            file_cap: knobs.project_file_cap,
            editor: self.settings.editor.command.clone(),
            project_editor: self.settings.project_editor.clone(),
            limits: crate::state::project_file::Limits::from_knobs(
                knobs.project_max_file_mb,
                knobs.project_highlight_max_lines,
            ),
        };
        let shown = self.shown_tab() == Tab::Project;
        self.project.update(cx, |project, cx| {
            project.sync(source, shown, config, &self.theme, cx);
        });
    }

    fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.sidebar_open = !self.sidebar_open;
        self.sidebar_moves += 1;
        self.sidebar_toggled_at = Some(Instant::now());
        cx.notify();
    }

    /// The room tabs `layout.tabs` shows, in its order.
    fn tabs(&self) -> Vec<Tab> {
        self.theme
            .tabs()
            .filter_map(|name| Tab::ALL.into_iter().find(|tab| tab.name() == name))
            .collect()
    }

    /// The tab drawn: the chosen one, or the first shown when `layout.tabs` hides it.
    fn shown_tab(&self) -> Tab {
        let tabs = self.tabs();
        if tabs.contains(&self.tab) {
            self.tab
        } else {
            tabs.first().copied().unwrap_or(Tab::Leader)
        }
    }

    fn short(&self, path: &Path) -> String {
        crate::state::room::short_path(path, self.home.as_deref())
    }

    /// Starts the page transition when the center area shows something else.
    fn follow_view(&mut self, cx: &gpui::App) {
        let tab = self.shown_tab();
        let room = self.shell.selected().map(Path::to_owned);
        let shown = Shown {
            tab,
            live: room
                .as_ref()
                .and_then(|room| self.leaders.get(room))
                .is_some_and(|pane| pane.live()),
            room,
            memory: (tab == Tab::Memory).then_some(self.memory.view),
            diff: tab == Tab::Jobs && self.jobs.diff().is_some(),
            project: (tab == Tab::Project).then(|| self.project.read(cx).sub()),
        };
        if self.shown.as_ref() == Some(&shown) {
            return;
        }
        let from = self.shown.replace(shown).map(|previous| previous.tab);
        let back = from.is_some_and(|from| from as usize > tab as usize);
        self.page_turn = motion::moving().then(|| motion::Turn {
            at: Instant::now(),
            dir: if back { -1.0 } else { 1.0 },
        });
    }

    fn tab_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let shown = self.shown_tab();
        let free = match self.shell.details() {
            Some(Details::Ready(details)) => free_tokens::label_parts(&details.free_tokens),
            _ => None,
        };
        // The slide of the tab a switch just activated, while it is young (motion.js): only the
        // page styles above Calm slide, at the chosen speed.
        let slide_ms = (theme.motion.tab_slide_ms as f32 / motion::speed()) as u64;
        let slides = !matches!(
            motion::cue("page"),
            widgets::Effect::Off | widgets::Effect::Calm
        );
        let slide_from = self.tab_slide_from.filter(|_| {
            sidebar::slide_plays(
                self.tab_slid_at.map(|at| at.elapsed().as_millis() as u64),
                slide_ms,
                slides && motion::moving(),
            )
        });
        // `translateX(old.x - r.x)`: the new tab starts where the old one was.
        let slide_dx = slide_from.and_then(|from| {
            let positions = self.tab_positions.borrow();
            positions
                .get(&from)
                .zip(positions.get(&shown))
                .map(|(from_x, to_x)| from_x - to_x)
        });
        let pill_height = tab_pill_height(s.top_bar_height);
        div()
            .h(px(s.top_bar_height))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(s.small))
            .px(px(14.))
            .bg(hsla(theme.backdrop(c.sidebar)))
            .border_b_1()
            .border_color(hsla(c.line))
            .when(!self.sidebar_open, |el| {
                el.child(
                    self.icon_button("open-sidebar", Icon::Side, cx)
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_sidebar(cx))),
                )
            })
            .children(self.tabs().into_iter().map(|tab| {
                let active = tab == shown;
                // The active tab is a wash pill; the others keep the bar's full height.
                let radius = if active { theme.radii.pill } else { 0. };
                let inner = div()
                    .id(SharedString::from(tab.label()))
                    .map(|el| {
                        if active {
                            el.h(px(pill_height)).rounded(px(radius)).bg(hsla(c.wash))
                        } else {
                            el.h_full()
                        }
                    })
                    .px(px(15.))
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(8.))
                    .whitespace_nowrap()
                    .text_size(px(s.text))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .cursor_pointer()
                    .text_color(hsla(if active { c.ink } else { c.muted }))
                    .map(|el| pressable(el, &theme, radius))
                    .child(icon(
                        tab.icon(),
                        17.0,
                        if active { c.highlight } else { c.muted },
                    ))
                    .child(tab.label())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.show_tab(tab, cx);
                        cx.notify();
                    }));
                let body = if active && slide_from.is_some() {
                    let dx = slide_dx.unwrap_or(0.);
                    inner
                        .with_animation(
                            gpui::ElementId::NamedInteger("tab-slide".into(), self.tab_moves),
                            Animation::new(Duration::from_millis(slide_ms))
                                .with_easing(|t| motion::bezier(motion::EASE_OUT, t)),
                            move |el, t| {
                                el.relative()
                                    .left(px(dx * (1. - t)))
                                    .opacity(0.24 + 0.76 * t)
                            },
                        )
                        .into_any_element()
                } else {
                    inner.into_any_element()
                };
                // Records the wrapper's left edge for the next switch's slide offset; kept
                // outside the animated tab so the offset does not feed back into it.
                let positions = self.tab_positions.clone();
                div()
                    .h_full()
                    .flex()
                    .flex_none()
                    .items_center()
                    .relative()
                    .child(body)
                    .child(
                        canvas(
                            move |bounds, _, _| {
                                positions
                                    .borrow_mut()
                                    .insert(tab, f32::from(bounds.origin.x));
                            },
                            |_, _, _, _| (),
                        )
                        .absolute()
                        .left_0()
                        .top_0()
                        .size(px(0.)),
                    )
            }))
            .child(div().flex_1())
            .when_some(free, |el, (free, amount, tokens)| {
                let mut tnum = self.fonts.ui.clone();
                tnum.features = gpui::FontFeatures::new(vec![(
                    gpui::FontFeatureTag::expect_valid(*b"tnum"),
                    1,
                )]);
                el.child(
                    div()
                        .w(px(1.))
                        .h(px(16.))
                        .mx(px(5.))
                        .flex_none()
                        .bg(hsla(c.line)),
                )
                .child(
                    div()
                        .id("free-tokens")
                        .h_full()
                        .max_w(relative_width(0.5))
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(px(7.))
                        .px(px(5.))
                        .font(tnum)
                        .whitespace_nowrap()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.muted))
                        .cursor_pointer()
                        .tooltip(widgets::tip(
                            roomia_i18n::t("free_tokens.open", "View free tokens by account")
                                .into(),
                            theme.clone(),
                            self.fonts.mono.clone(),
                        ))
                        .map(|el| pressable(el, &theme, 0.))
                        .child(icon(Icon::Token, 15.0, c.warn))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .overflow_hidden()
                                .child(free)
                                .child(
                                    div()
                                        .flex_none()
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(hsla(c.ink))
                                        .child(amount),
                                )
                                .child(tokens),
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.free_tokens_open = true;
                            this.free_tokens_focus.focus(window, cx);
                            cx.notify();
                        })),
                )
            })
    }

    fn close_free_tokens(&mut self, cx: &mut Context<Self>) {
        self.free_tokens_open = false;
        self.focus_pending = true;
        cx.notify();
    }

    fn free_tokens_dialog(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let Some(Details::Ready(details)) = self.shell.details() else {
            return None;
        };
        if !self.free_tokens_open {
            return None;
        }
        let theme = &self.theme;
        let rows = details.free_tokens.iter().map(|(account, tokens)| {
            div()
                .flex_none()
                .child(
                    div()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(format!("{account} · {tokens}")),
                )
                .child(
                    div().text_color(hsla(theme.colors.muted)).children(
                        free_tokens::quota_lines(account, &details.quotas)
                            .into_iter()
                            .map(|line| div().child(line)),
                    ),
                )
        });
        let card = widgets::modal_card(theme, 420.)
            .max_w_full()
            .max_h_full()
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(widgets::modal_title(
                theme,
                roomia_i18n::t("free_tokens.title", "Free tokens spent"),
            ))
            .child(
                div()
                    .id("free-tokens-accounts")
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap(px(theme.sizes.pad_small))
                    .children(rows),
            )
            .child(
                widgets::modal_buttons(theme).child(
                    widgets::button(
                        theme,
                        "close-free-tokens",
                        roomia_i18n::t("free_tokens.close", "Close"),
                        false,
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.close_free_tokens(cx))),
                ),
            );
        Some(
            widgets::modal_backdrop(theme, "free-tokens-dialog")
                .p(px(theme.sizes.pad))
                .track_focus(&self.free_tokens_focus)
                .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                    if event.keystroke.key == "escape" {
                        cx.stop_propagation();
                        this.close_free_tokens(cx);
                    }
                }))
                .on_mouse_down(
                    gpui::MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.close_free_tokens(cx)),
                )
                .occlude()
                .child(card),
        )
    }

    /// Whether another app-level overlay is currently stacked above the Settings overlay.
    pub(in crate::views) fn has_overlay_above_settings(&self) -> bool {
        self.login.is_some()
            || self.crash_notice.is_some()
            || self.approvals.current().is_some()
            || self.takeover.is_some()
            || self.sidebar_state.new_room.is_some()
            || self.sidebar_state.room_menu.is_some()
            || self.sidebar_state.rename_dialog.is_some()
            || self.closing != Closing::Open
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
            .map(|el| pressable(el, theme, theme.radii.button))
            .child(icon(glyph, theme.sizes.icon, theme.colors.faint))
    }
}

/// `--roomia FILE` first, then `roomia_binary`, then beside the app and `PATH`.
fn find_roomia(flag: Option<&Path>, settings: &Settings) -> Result<PathBuf, String> {
    let configured = Some(settings.roomia_binary.as_str())
        .filter(|path| !path.is_empty())
        .map(Path::new);
    leader::find_roomia(flag.or(configured))
}

/// The active tab's pill: 68% of the top bar inside its 1px bottom border, 34px by default.
fn tab_pill_height(bar_height: f32) -> f32 {
    ((bar_height - 1.) * 0.68).max(0.).round()
}

fn relative_width(fraction: f32) -> gpui::DefiniteLength {
    gpui::relative(fraction)
}

impl RoomiaApp {
    fn show_toast(&mut self, message: String, cx: &mut Context<Self>) {
        self.toast_sequence += 1;
        let sequence = self.toast_sequence;
        self.toast = Some((sequence, message));
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(3200))
                .await;
            let _ = this.update(cx, |app, cx| {
                if app.toast_sequence == sequence {
                    app.toast = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn toast_overlay(&self) -> Option<gpui::Div> {
        let (sequence, message) = self.toast.as_ref()?;
        let theme = &self.theme;
        let toast = div()
            .max_w(gpui::relative(0.7))
            .px(px(16.))
            .py(px(11.))
            .rounded(px(9.))
            .text_size(px(13.))
            .text_color(widgets::hsla(theme.colors.text))
            .bg(widgets::hsla(theme.colors.hover))
            .map(|el| widgets::card_shadow(el, theme))
            .child(message.clone());
        Some(
            div()
                .absolute()
                .left_0()
                .right_0()
                .bottom(px(24.))
                .flex()
                .justify_center()
                .child(widgets::enter(
                    toast,
                    gpui::ElementId::NamedInteger("notice".into(), *sequence),
                    theme,
                )),
        )
    }
}

impl Render for RoomiaApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let render_started = Instant::now();
        let window_active = window.is_window_active();
        if self.window_active != window_active {
            self.window_active = window_active;
            self.sync_project(cx);
        }
        self.drive_previews(cx);
        self.drive_leader_chats(window, cx);
        let frame_started = self.fps.is_some().then_some(render_started);
        let level = self.hardware.effective_level();
        motion::apply(
            self.auto.knobs(),
            cx.reduce_motion(),
            level,
            self.window_active,
        );
        self.motion_frame.set_deadline(None);
        globe::set_spinning(self.globe_can_spin());
        let transparent =
            motion::transparency_allowed(self.auto.knobs(), self.theme.transparency.enabled);
        apply_appearance(window, &mut self.applied_appearance, transparent);
        let shown = self.shown_tab();
        let overlay_above_settings = self.has_overlay_above_settings();
        let room_menu_focused =
            self.sidebar_state.room_menu.is_some() || self.sidebar_state.rename_dialog.is_some();
        // Like the free tokens dialog, the Usage screen keeps the keyboard until it closes.
        if self.focus_pending
            && !room_menu_focused
            && !self.free_tokens_open
            && self.usage.is_none()
        {
            match settings::resolve_app_focus(
                overlay_above_settings,
                self.settings_overlay.is_some(),
                self.settings_return_focus.is_some(),
            ) {
                settings::AppFocusTarget::Defer => {}
                settings::AppFocusTarget::SettingsOverlay => {
                    self.focus_pending = false;
                    if let Some(settings) = self.settings_overlay.clone() {
                        settings.update(cx, |settings, cx| settings.request_focus(cx));
                    }
                }
                settings::AppFocusTarget::SavedFocus => {
                    self.focus_pending = false;
                    if let Some(handle) = self.settings_return_focus.take() {
                        handle.focus(window, cx);
                    }
                }
                settings::AppFocusTarget::DefaultPane => {
                    self.focus_pending = false;
                    // An open chat keeps the keyboard, so keys never go to a terminal under it.
                    if !self.focus_chat(window, cx) {
                        // A job's diff takes the keys, for Escape.
                        if shown == Tab::Jobs && self.jobs.diff().is_some() {
                            self.jobs_diff_focus.focus(window, cx);
                        } else if shown.on_show().focus_project {
                            self.project
                                .update(cx, |project, cx| project.focus(window, cx));
                        } else {
                            self.focus_leader_pane(window, cx);
                        }
                    }
                }
            }
        }
        self.sync_settings_overlay(overlay_above_settings, window, cx);
        self.sync_login_focus(window, cx);
        if self.memory_editor_focus_pending {
            self.memory_editor_focus_pending = false;
            self.memory_editor_focus.focus(window, cx);
        }
        self.ensure_globe_ticker(cx);
        let theme = self.theme.clone();
        // The physics steps only while the Memory tab's graph is on screen: every other tab,
        // view or card leaves it paused, whatever else is repainting.
        if shown != Tab::Memory || self.memory.view != MemoryView::Graph {
            self.memory.graph.hide();
        }
        self.follow_view(cx);
        // The graph has its own entrance.
        let graph = shown == Tab::Memory && self.memory.view == MemoryView::Graph;
        let turn = self.page_turn.filter(|_| !graph);
        let content = match self.chat_view(window, cx) {
            Some(chat) if self.docked_chat().is_some() => {
                self.leader_view(Some(chat), cx).into_any_element()
            }
            Some(chat) => chat,
            None => match shown {
                Tab::Leader => self.leader_view(None, cx).into_any_element(),
                Tab::Jobs => self.jobs_view(window, cx),
                Tab::Memory => self.memory_view(cx).into_any_element(),
                Tab::Project => self.project.clone().into_any_element(),
            },
        };
        let main = div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .child(self.tab_bar(cx))
            .child(motion::page(content, turn, motion::cue("page"), &theme));
        let reveal = self
            .reveal
            .as_ref()
            .and_then(|(at, old)| motion::theme_reveal(*at, old, &theme, self.sidebar_open));
        if reveal.is_none() {
            self.reveal = None;
        }
        if let Some(job) = self.memory.sync_preview(self.sidebar_open) {
            self.spawn_card_layout(job, cx);
        }
        let sidebar = self.sidebar(window, cx);
        let right = theme.layout.sidebar_side == crate::theme::Side::Right;
        div()
            .relative()
            .size_full()
            .flex()
            .bg(hsla(theme.backdrop(theme.colors.base)))
            .font(self.fonts.ui.clone())
            .font_weight(gpui::FontWeight(theme.sizes.text_weight))
            .line_height(gpui::relative(theme.sizes.line_height))
            .text_size(px(theme.sizes.text))
            // The mockup's `body { letter-spacing: .008em }`: one length, inherited by all.
            .letter_spacing(px(theme.sizes.text * 0.008))
            .text_color(hsla(theme.colors.text))
            .map(|el| {
                if right {
                    el.child(main).child(sidebar)
                } else {
                    el.child(sidebar).child(main)
                }
            })
            .children(self.menu_backdrop(cx))
            .children(
                [
                    self.free_tokens_dialog(cx)
                        .map(IntoElement::into_any_element),
                    (shown == Tab::Memory)
                        .then(|| self.vault_dialog(cx))
                        .flatten(),
                    self.usage_overlay(cx),
                    self.settings_overlay(cx),
                ]
                .into_iter()
                .flatten()
                .map(|el| gpui::deferred(el).with_priority(widgets::DIALOG_PRIORITY)),
            )
            .children({
                let upper = [
                    self.login_overlay(cx),
                    self.bottom_notices_overlay(cx),
                    self.crash_notice_overlay(cx),
                    self.approval_overlay(cx),
                    self.takeover_overlay(cx),
                    self.new_room_overlay(cx),
                    self.room_menu_overlay(cx),
                    self.room_dialog_overlay(cx),
                    self.closing_overlay(cx),
                    self.toast_overlay().map(IntoElement::into_any_element),
                    reveal,
                    self.fps_overlay(frame_started),
                ];
                // Settings menus and confirmations are deferred by Settings itself.
                // When covered, paint the higher overlays in that same round, last.
                upper.iter().any(Option::is_some).then(|| {
                    let layer = div()
                        .absolute()
                        .inset_0()
                        .children(upper.into_iter().flatten());
                    let layer = if overlay_above_settings && self.settings_overlay.is_some() {
                        div().absolute().inset_0().child(
                            gpui::deferred(layer).with_priority(widgets::DIALOG_PRIORITY + 1),
                        )
                    } else {
                        layer
                    };
                    gpui::deferred(layer).with_priority(widgets::DIALOG_PRIORITY)
                })
            })
            .children({
                // Last: the render's time is known once the tree is built.
                let low_power = cx.power_mode() == gpui::PowerMode::LowPower;
                self.finish_frame(render_started, low_power);
                None::<gpui::AnyElement>
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switching_to_a_bad_theme_file_keeps_the_previous_theme() {
        let dir = tempfile::tempdir().unwrap();
        let default = dir.path().join("theme.toml");
        std::fs::write(&default, "name = 'Default file'").unwrap();
        let themes = dir.path().join("themes");
        std::fs::create_dir(&themes).unwrap();
        std::fs::write(themes.join("good.toml"), "name = 'Good'").unwrap();
        std::fs::write(themes.join("bad.toml"), "[colors]\naccnet = '#ff0000'\n").unwrap();
        let mut source = ThemeSource::new(Some(default.clone()), None);

        let (theme, note) = ThemeNote::Default.after(source.poll("good.toml", false).unwrap());
        assert_eq!(theme.unwrap().name, "Good");
        assert!(matches!(note, ThemeNote::File(_)));

        // The picker switches to the broken file: nothing is applied, the Problem is shown.
        let (theme, note) = note.after(source.poll("bad.toml", false).unwrap());
        assert!(theme.is_none(), "the active theme must stay");
        let ThemeNote::Kept(problem) = &note else {
            panic!("expected Kept, got {note:?}");
        };
        assert_eq!(problem.line, Some(2));
        assert_eq!(problem.hint.as_deref(), Some("accent"));
        let notice = problem.notice();
        assert!(
            notice.starts_with("Not applied, the active theme stays: ")
                && notice.contains("bad.toml"),
            "{notice}"
        );
        // The default file changing meanwhile does not replace the kept theme either.
        std::fs::write(&default, "name = 'Edited default'").unwrap();
        let (theme, note) = note.after(source.poll("bad.toml", false).unwrap());
        assert!(theme.is_none() && matches!(note, ThemeNote::Kept(_)));
        // Fixing the file applies it.
        std::fs::write(themes.join("bad.toml"), "name = 'Fixed'").unwrap();
        let (theme, note) = note.after(source.poll("bad.toml", false).unwrap());
        assert_eq!(theme.unwrap().name, "Fixed");
        assert!(matches!(note, ThemeNote::File(_)));

        // Started on the fallback, the app follows the default file while the choice is broken.
        std::fs::write(themes.join("bad.toml"), "[broken").unwrap();
        let mut source = ThemeSource::new(Some(default.clone()), None);
        let (theme, problem) = source.poll("bad.toml", false).unwrap().settle(true);
        assert_eq!(theme.unwrap().name, "Edited default");
        let note = ThemeNote::FellBack(problem.unwrap());
        std::fs::write(&default, "name = 'Followed'").unwrap();
        let (theme, note) = note.after(source.poll("bad.toml", false).unwrap());
        assert_eq!(theme.unwrap().name, "Followed");
        assert!(matches!(note, ThemeNote::FellBack(_)));
    }

    #[test]
    fn only_the_leader_tab_keeps_the_terminal_focused_and_each_list_tab_reads_its_list() {
        let work = |tab: Tab| tab.on_show();
        for tab in Tab::ALL {
            assert_eq!(work(tab).focus_terminal, tab == Tab::Leader);
            assert_eq!(work(tab).focus_project, tab == Tab::Project);
        }
        assert!(work(Tab::from_setting("jobs")).read_jobs);
        assert!(work(Tab::from_setting("memory")).read_memory);
        assert!(work(Tab::from_setting("project")).focus_project);
        let leader = work(Tab::from_setting("leader"));
        assert!(!leader.read_jobs && !leader.read_memory);
    }

    #[test]
    fn the_active_tab_pill_is_34px_in_the_default_top_bar() {
        assert_eq!(tab_pill_height(Theme::default().sizes.top_bar_height), 34.);
        assert_eq!(tab_pill_height(0.), 0.);
    }

    #[test]
    fn only_a_return_from_hidden_ends_the_waits() {
        #[derive(Default)]
        struct Woken(std::sync::atomic::AtomicUsize);
        impl std::task::Wake for Woken {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        let woken = Arc::new(Woken::default());
        // Cloned once so it compares equal to the clones the waits keep.
        let waker = Waker::from(woken.clone()).clone();
        let context = std::task::Context::from_waker(&waker);
        let presence = Presence::default();
        assert!(presence.visible());
        assert!(!presence.set_visible(true), "nothing changed");

        assert!(presence.set_visible(false));
        assert!(!presence.set_visible(false), "nothing changed");
        assert!(!presence.visible());
        let seen = presence.returns.get();
        assert!(presence.poll_returned(seen, &context).is_pending());
        assert!(presence.poll_returned(seen, &context).is_pending());
        assert_eq!(presence.waiters.borrow().len(), 1, "one task waits once");

        assert!(presence.set_visible(true));
        assert!(presence.visible());
        assert_eq!(woken.0.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert!(presence.poll_returned(seen, &context).is_ready());
    }

    #[test]
    fn the_jobs_poll_reads_only_the_tab_on_a_visible_window() {
        assert!(polls_job_history(true, Tab::Jobs));
        assert!(!polls_job_history(false, Tab::Jobs));
        assert!(!polls_job_history(true, Tab::Leader));
    }

    #[test]
    fn only_the_last_note_card_skips_the_full_read() {
        // The Memory tab itself always reads.
        assert!(needs_full_read(true, false, VaultPreview::LastNote, true));
        assert!(needs_full_read(true, true, VaultPreview::LastNote, true));
        assert!(needs_full_read(true, false, VaultPreview::Graph, true));
        // The graph card reads whatever tab is shown, snapshot or not.
        assert!(needs_full_read(false, true, VaultPreview::Graph, true));
        assert!(needs_full_read(false, true, VaultPreview::Graph, false));
        // The last-note card reads only until a snapshot fills it.
        assert!(needs_full_read(false, true, VaultPreview::LastNote, false));
        assert!(!needs_full_read(false, true, VaultPreview::LastNote, true));
        // Nothing shows the vault: no read.
        assert!(!needs_full_read(false, false, VaultPreview::Graph, false));
        assert!(!needs_full_read(
            false,
            false,
            VaultPreview::LastNote,
            false
        ));
    }
}
