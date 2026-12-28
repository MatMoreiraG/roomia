//! The Settings window, opened from the gear at the foot of the sidebar. It is its own GPUI
//! window with its own entity; the main window keeps showing the room. One page per file. Every
//! save goes through roomia-core, which checks the new content and refuses to overwrite an edit
//! made on disk since the read (`roomia_core::settings`, and `roomia_core::profile::custom` for
//! the Room page). The main window shares its theme reloads with this window, which also watches
//! settings.json and the Room page's files.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Mutex},
};

use gpui::{
    AnyElement, Bounds, Context, ElementId, FontWeight, InteractiveElement, IntoElement,
    KeyDownEvent, MouseButton, ParentElement, Render, SharedString, Styled, Task, TitlebarOptions,
    Window, WindowBackgroundAppearance, WindowBounds, WindowKind, WindowOptions, deferred, div,
    prelude::*, px, size,
};
use roomia_core::{
    profile::{
        custom::{self, Seen},
        fields::{self, RoomFieldValue},
    },
    quota::Period,
    roles::Role,
    settings::{
        BUDGET_FIELDS, ICONS_KEY, Row, RowKind, SaveError, Settings, SettingsFile, THEME_FILE_KEY,
        TomlFile,
    },
};

use super::{
    FilePollWake, RoomiaApp, ThemeNote,
    settings_controls::{
        self, CheckboxEvent, DropdownEvent, GroupEvent, NumberEvent, OrderedListEvent, SwitchEvent,
    },
    widgets::{Fonts, Icon, button, hsla, icon, menu_card, toggle, wrapped_tip},
};
use crate::{
    state::{
        dropdown::{Dropdown, SettingCard, TopCard},
        hardware::{HardwareConfig, HardwareSource},
        line_input::{self, LineInput, Outcome},
        room_actions::text as room_text,
        settings::{SettingsSource, ms},
        settings_budgets::{self, BudgetDraft, BudgetRow},
        settings_controls::{
            CheckboxState, Choice, Control, DropdownOtherState, NumberState, OrderedListState,
        },
        settings_models::{self, ModelsUiState},
        settings_roles::{self, Outcome as SeniorOutcome, RoleSummary, SeniorWithoutSandbox, Step},
        settings_view::{
            self, Change, DEFAULT_THEME_LABEL, Known, MiscAction, MiscData, MiscGroup, MiscRead,
            MiscRow, MiscSource, MiscTab, PROFILE_MENU, Page, PendingEdit, PinMark, RoomAction,
            RoomPage, RoutingSummary, SAVE_AS, SeniorPrompt, SettingsView, Status, SubTab, Tab,
            Value, marker, performance_value, room_folder, room_row, room_value, run_senior,
            senior_gate, senior_stamp,
        },
        updates::{self, Curl, Outcome as UpdateOutcome},
    },
    theme::{self, Problem, Theme},
};

pub(super) const FILE_PAGE_INSET: f32 = 24.0;

mod words {
    use roomia_i18n::t;

    pub fn window_title() -> &'static str {
        t("settings_window.window_title", "Settings")
    }
    pub fn not_saved(error: &str) -> String {
        t("settings_window.not_saved", "Not saved: {error}").replace("{error}", error)
    }
    pub fn sandbox_for_senior_agents() -> &'static str {
        t(
            "settings_window.sandbox_for_senior_agents",
            "Sandbox for senior agents",
        )
    }
    pub fn no_cancel() -> &'static str {
        t("settings_window.no_cancel", "No, cancel")
    }
    pub fn yes_continue_without_sandbox() -> &'static str {
        t(
            "settings_window.yes_continue_without_sandbox",
            "Yes, continue without sandbox",
        )
    }
    pub fn senior_confirm_body(agents: &str) -> String {
        t(
            "settings_window.senior_confirm_body",
            "Are you sure? {agents} will run commands on your computer with no sandbox until you turn the sandbox on.",
        )
        .replace("{agents}", agents)
    }
    pub fn turn_sandbox_on() -> &'static str {
        t(
            "settings_window.turn_sandbox_on",
            "Turn the sandbox on and continue",
        )
    }
    pub fn continue_without_sandbox() -> &'static str {
        t(
            "settings_window.continue_without_sandbox",
            "Continue without sandbox",
        )
    }
    pub fn cancel() -> &'static str {
        t("settings_window.cancel", "Cancel")
    }
    pub fn agents_list(agents: &str) -> String {
        t("settings_window.agents_list", "Agents: {agents}").replace("{agents}", agents)
    }
    pub fn accounts() -> &'static str {
        t("settings_window.accounts", "Accounts")
    }
    pub fn check_for_updates() -> &'static str {
        t("settings_window.check_for_updates", "Check for updates")
    }
    pub fn update() -> &'static str {
        t("settings_window.update", "Update")
    }
    pub fn checking() -> &'static str {
        t("settings_window.checking", "Checking...")
    }
    pub fn no_trusted_workspaces() -> &'static str {
        t(
            "settings_window.no_trusted_workspaces",
            "No trusted workspaces.",
        )
    }
    pub fn reading() -> &'static str {
        t("settings_window.reading", "Reading…")
    }
    pub fn locked_roles(roles: &str) -> String {
        t("settings_window.locked_roles", "Locked roles: {roles}").replace("{roles}", roles)
    }
    pub fn sandbox_required() -> &'static str {
        t("settings_window.sandbox_required", "Sandbox: required")
    }
    pub fn budget_ask_percent(ask: &str) -> String {
        t("settings_window.budget_ask_percent", " · ask {ask}%").replace("{ask}", ask)
    }
    pub fn default() -> &'static str {
        t("settings_window.default", "default")
    }
    pub fn custom_overrides() -> &'static str {
        t("settings_window.custom_overrides", "Custom overrides")
    }
    pub fn no_room_selected() -> &'static str {
        t(
            "settings_window.no_room_selected",
            "no room selected in the main window",
        )
    }
    pub fn no_config_folder_env() -> &'static str {
        t(
            "settings_window.no_config_folder_env",
            "no config folder (HOME or XDG_CONFIG_HOME is not set)",
        )
    }
    pub fn saved(label: &str) -> String {
        t("settings_window.saved", "Saved: {label}.").replace("{label}", label)
    }
    pub fn read_again() -> &'static str {
        t("settings_window.read_again", "Read again from disk.")
    }
    pub fn file_changed_on_disk() -> &'static str {
        t(
            "settings_window.file_changed_on_disk",
            "The file changed on disk since it was read.",
        )
    }
    pub fn room_files_changed_on_disk() -> &'static str {
        t(
            "settings_window.room_files_changed_on_disk",
            "The room's files changed on disk since they were read.",
        )
    }
    pub fn settings_changed_on_disk() -> &'static str {
        t(
            "settings_window.settings_changed_on_disk",
            "The settings changed on disk since they were read.",
        )
    }
    pub fn kept_as_written(keys: &str) -> String {
        t(
            "settings_window.kept_as_written",
            "Kept as written, not read: {keys}.",
        )
        .replace("{keys}", keys)
    }
    pub fn no_file_yet() -> &'static str {
        t(
            "settings_window.no_file_yet",
            "No file yet: the first save creates it.",
        )
    }
    pub fn open_in_editor() -> &'static str {
        t("settings_window.open_in_editor", "Open in editor")
    }
    pub fn reload() -> &'static str {
        t("settings_window.reload", "Reload")
    }
    pub fn keep_mine() -> &'static str {
        t("settings_window.keep_mine", "Keep mine")
    }
    pub fn not_applied(problem: &str) -> String {
        t(
            "settings_window.not_applied",
            "Not applied, the last good settings stay: {problem}",
        )
        .replace("{problem}", problem)
    }
    pub fn theme_overridden() -> &'static str {
        t(
            "settings_window.theme_overridden",
            "The app is using the theme passed with --theme.",
        )
    }
    pub fn applies_after_restart() -> &'static str {
        t(
            "settings_window.applies_after_restart",
            "applies after restart",
        )
    }
    pub fn reset() -> &'static str {
        t("settings_window.reset", "Reset")
    }
    pub fn room_pick_title() -> &'static str {
        t("settings_window.room_pick_title", "Choose a room")
    }
    pub fn room_pick_hint() -> &'static str {
        t(
            "settings_window.room_pick_hint",
            "Picking a room selects it in the main window too.",
        )
    }
    pub fn room_pick_empty() -> &'static str {
        t(
            "settings_window.room_pick_empty",
            "No rooms to pick from yet. Create one in the main window or with roomia init, then choose it here.",
        )
    }
    pub fn reading_room() -> &'static str {
        t("settings_window.reading_room", "Reading the room…")
    }
    pub fn no_profile() -> &'static str {
        t("settings_window.no_profile", "no profile")
    }
    pub fn reset_all() -> &'static str {
        t("settings_window.reset_all", "Reset all")
    }
    pub fn save_as_profile_ellipsis() -> &'static str {
        t(
            "settings_window.save_as_profile_ellipsis",
            "Save as profile…",
        )
    }
    pub fn profile_invalid(name: &str) -> String {
        t("settings_window.profile_invalid", "{name} (invalid)").replace("{name}", name)
    }
    pub fn switch_move_profile(current: &str, name: &str) -> String {
        t(
            "settings_window.switch_move_profile",
            "Move this room from profile {current} to {name}?",
        )
        .replace("{current}", current)
        .replace("{name}", name)
    }
    pub fn switch_put_profile(name: &str) -> String {
        t(
            "settings_window.switch_put_profile",
            "Put this room on profile {name}?",
        )
        .replace("{name}", name)
    }
    pub fn keep_room_values() -> &'static str {
        t(
            "settings_window.keep_room_values",
            "Keep this room's values",
        )
    }
    pub fn apply_profile(name: &str) -> String {
        t("settings_window.apply_profile", "Apply profile {name}").replace("{name}", name)
    }
    pub fn switch_help() -> &'static str {
        t(
            "settings_window.switch_help",
            "Keep: the room's settings stay as they are, and those that differ from the new profile show as custom. Apply: every setting takes the new profile's value.",
        )
    }
    pub fn no_profile_to_compare() -> &'static str {
        t(
            "settings_window.no_profile_to_compare",
            "No profile to compare with.",
        )
    }
    pub fn profile_does_not_set(name: &str) -> String {
        t(
            "settings_window.profile_does_not_set",
            "Profile {name} does not set it.",
        )
        .replace("{name}", name)
    }
    pub fn profile_empty(name: &str) -> String {
        t("settings_window.profile_empty", "Profile {name}: (empty)").replace("{name}", name)
    }
    pub fn profile_value(name: &str, text: &str) -> String {
        t("settings_window.profile_value", "Profile {name}: {text}")
            .replace("{name}", name)
            .replace("{text}", text)
    }
    pub fn last_change(change: &str) -> String {
        t("settings_window.last_change", "Last change: {change}").replace("{change}", change)
    }
    pub fn empty() -> &'static str {
        t("settings_window.empty", "(empty)")
    }
    pub fn no_config_folder_settings() -> &'static str {
        t(
            "settings_window.no_config_folder_settings",
            "No config folder to save settings in.",
        )
    }
    pub fn no_config_folder_theme() -> &'static str {
        t(
            "settings_window.no_config_folder_theme",
            "No config folder to save the theme in.",
        )
    }
    pub fn agent_icons_invalid() -> &'static str {
        t(
            "settings_window.agent_icons_invalid",
            "Agent icons must be one of cli, ai.",
        )
    }
    pub fn no_config_folder_hardware() -> &'static str {
        t(
            "settings_window.no_config_folder_hardware",
            "No config folder to save hardware.toml in.",
        )
    }
    pub fn routing_col_agent() -> &'static str {
        t("settings_window.routing_col_agent", "Agent")
    }
    pub fn routing_col_status() -> &'static str {
        t("settings_window.routing_col_status", "Status")
    }
    pub fn routing_col_role() -> &'static str {
        t("settings_window.routing_col_role", "Role")
    }
    pub fn routing_col_sandbox() -> &'static str {
        t("settings_window.routing_col_sandbox", "Sandbox")
    }
    pub fn routing_col_details() -> &'static str {
        t("settings_window.routing_col_details", "Overrides")
    }
    pub fn routing_enabled() -> &'static str {
        t("settings_window.routing_enabled", "Enabled")
    }
    pub fn routing_disabled() -> &'static str {
        t("settings_window.routing_disabled", "Disabled")
    }
    pub fn routing_custom_count(count: usize) -> String {
        t("settings_window.routing_custom_count", "{count} custom")
            .replace("{count}", &count.to_string())
    }
    pub fn filter_placeholder() -> &'static str {
        t("settings_window.filter_placeholder", "Filter settings…")
    }
    pub fn filter_no_match() -> &'static str {
        t(
            "settings_window.filter_no_match",
            "No settings match this filter.",
        )
    }
    pub fn remove() -> &'static str {
        t("settings_window.remove", "Remove")
    }
    pub fn untrust_title() -> &'static str {
        t(
            "settings_window.untrust_title",
            "Remove trust for this folder?",
        )
    }
    pub fn untrust_body() -> &'static str {
        t(
            "settings_window.untrust_body",
            "Room settings, extra CLI arguments and verification commands for this folder will be ignored until you trust it again with roomia trust.",
        )
    }
    pub fn untrust_confirm() -> &'static str {
        t("settings_window.untrust_confirm", "Remove trust")
    }
    pub fn untrust_done(path: &str) -> String {
        t("settings_window.untrust_done", "removed trust for {path}").replace("{path}", path)
    }
    pub fn untrust_failed(error: &str) -> String {
        t(
            "settings_window.untrust_failed",
            "Could not remove trust: {error}",
        )
        .replace("{error}", error)
    }
}

/// What a background save gives back.
#[allow(clippy::large_enum_variant)]
enum Saved {
    General(Result<SettingsFile, SaveError>),
    Appearance(Result<TomlFile, SaveError>),
    Performance(Result<TomlFile, SaveError>),
}

#[derive(Clone)]
enum ControlKey {
    Fixed(Page, &'static str),
    Misc(String, usize),
}

impl ControlKey {
    fn key(&self) -> &str {
        match self {
            Self::Fixed(_, key) => key,
            Self::Misc(key, _) => key,
        }
    }

    fn card(&self) -> TopCard {
        TopCard::Setting(match self {
            Self::Fixed(_, key) => SettingCard::Fixed(key),
            Self::Misc(_, index) => SettingCard::Row(*index),
        })
    }
}

impl RoomiaApp {
    /// The gear in the sidebar: opens Settings in its own window, or focuses that window when
    /// it is already open. A closed window's handle fails to update, so a stale one is replaced.
    /// Either way the Room page shows the room selected now.
    pub(super) fn toggle_settings(&mut self, cx: &mut Context<Self>) {
        self.dropdown.close();
        let room = self.shell.selected().map(Path::to_owned);
        if let Some(handle) = self.settings_window
            && handle
                .update(cx, |settings, window, cx| {
                    settings.show_room(room.clone(), cx);
                    window.activate_window();
                })
                .is_ok()
        {
            return;
        }
        self.settings_window = None;
        let start = SettingsWindowStart {
            room,
            theme: self.theme.clone(),
            theme_note: self.theme_note.clone(),
            fonts: self.fonts.clone(),
            settings: self.settings.clone(),
            settings_file: self.settings_file.clone(),
            settings_problem: self.settings_problem.clone(),
            hardware: self.hardware.clone(),
            hardware_path: self.hardware_path.clone(),
            auto_status: self.auto_status.clone(),
            theme_path: self.theme_path.clone(),
            theme_overridden: self.theme_overridden,
            file_poll_wake: self.file_poll_wake.clone(),
            settings_source: SettingsSource::new(self.settings_path.clone()),
            main: cx.entity().downgrade(),
        };
        let bounds = Bounds::centered(None, size(px(1024.), px(700.)), cx);
        let opened = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(520.), px(440.))),
                is_resizable: true,
                titlebar: Some(TitlebarOptions {
                    title: Some(SharedString::from(words::window_title())),
                    ..Default::default()
                }),
                // Floating makes GPUI parent the window to the focused one on Wayland, which is
                // what makes Hyprland float it. The own app id allows a windowrule as well.
                kind: WindowKind::Floating,
                app_id: Some("roomia-settings".into()),
                ..Default::default()
            },
            move |_, cx| cx.new(|cx| SettingsWindow::new(start, cx)),
        );
        match opened {
            Ok(window) => self.settings_window = Some(window),
            Err(error) => eprintln!("could not open the settings window: {error:#}"),
        }
    }
}

/// What the Settings window starts with: the main window's current theme and settings state,
/// cloned, plus fresh watchers on the same files.
pub struct SettingsWindowStart {
    /// The room selected in the main window, for the Room page.
    pub room: Option<PathBuf>,
    pub theme: Arc<Theme>,
    pub theme_note: ThemeNote,
    pub fonts: Fonts,
    pub settings: Arc<Settings>,
    pub settings_file: Option<SettingsFile>,
    pub settings_problem: Option<String>,
    /// The hardware file's config in use, for the Performance page's values and warnings.
    pub hardware: HardwareConfig,
    /// The hardware file the Performance page reads, watches and saves (`--hardware` or the
    /// config folder's).
    pub hardware_path: Option<PathBuf>,
    /// The main window's Auto controller status line, for the Performance page's live text.
    pub auto_status: Arc<Mutex<String>>,
    pub theme_path: Option<PathBuf>,
    pub theme_overridden: bool,
    pub file_poll_wake: Rc<FilePollWake>,
    pub settings_source: SettingsSource,
    /// The main window's view, for the Accounts button.
    pub main: gpui::WeakEntity<RoomiaApp>,
}

/// The Settings window's root view: the page state plus the file state it edits.
pub struct SettingsWindow {
    pub(super) view: SettingsView,
    /// The main window's view, where the Accounts button opens Sign in.
    main: gpui::WeakEntity<RoomiaApp>,
    pub(super) theme: Arc<Theme>,
    theme_note: ThemeNote,
    /// The settings in use: the last good read of settings.json, else the defaults.
    pub(super) settings: Arc<Settings>,
    /// The file as last read, for the saves; `None` when it is unreadable.
    pub(super) settings_file: Option<SettingsFile>,
    /// Why settings.json is not applied (bad JSON or value); the last good settings stay.
    settings_problem: Option<String>,
    pub(super) settings_path: Option<PathBuf>,
    /// The theme file as text, for the Appearance page's saves; `None` when it is not TOML.
    appearance_file: Option<TomlFile>,
    /// The theme file Appearance edits, whether or not it exists.
    theme_path: Option<PathBuf>,
    theme_choice: String,
    theme_files: Vec<String>,
    theme_overridden: bool,
    file_poll_wake: Rc<FilePollWake>,
    /// The hardware file's config in use; its warnings show on the Performance page.
    hardware: HardwareConfig,
    /// The hardware file the window reads and watches, whether or not it exists.
    hardware_path: Option<PathBuf>,
    /// The hardware file as text, for the Performance page's saves; `None` when it is not TOML.
    hardware_file: Option<TomlFile>,
    /// The main window's Auto controller status line, read when the Performance page renders.
    auto_status: Arc<Mutex<String>>,
    /// The room selected in the main window when the gear was last clicked (its project folder
    /// or room folder, as the sidebar has it).
    pub(super) room: Option<PathBuf>,
    /// The Room page as last read, or why the room cannot be read; `None` before the first read.
    room_page: Option<Result<RoomPage, String>>,
    /// Expand/collapse and loaded catalogs for the Models and efforts page.
    pub(super) models_ui: ModelsUiState,
    misc_tab: MiscTab,
    /// Agents expanded on the Routing / Agents Advanced sub-tabs.
    routing_expanded: BTreeSet<String>,
    /// Sections expanded on the Room > Advanced sub-tab.
    room_advanced_expanded: BTreeSet<String>,
    /// Live filter text for Room > Advanced.
    room_filter: LineInput,
    /// Takes keys while the Room > Advanced filter box is focused.
    room_filter_focus: gpui::FocusHandle,
    /// Trusted folder awaiting confirmation before trust is removed.
    untrust_confirm: Option<PathBuf>,
    /// Takes keys while the untrust confirmation modal is open.
    untrust_focus: gpui::FocusHandle,
    /// The untrust confirmation modal just opened and must take focus on the next render.
    focus_untrust: bool,
    misc_read: Option<Arc<MiscRead>>,
    misc_read_id: u64,
    misc_error: Option<(String, String)>,
    /// Cap and ask typed on one Budgets window and not saved yet.
    budget_draft: Option<BudgetDraft>,
    /// The About page's last update check; `None` before the first one.
    update_check: Option<UpdateOutcome>,
    /// An update check is running.
    checking_updates: bool,
    pub(super) fonts: Fonts,
    applied_appearance: Option<WindowBackgroundAppearance>,
    dropdown: Dropdown,
    /// Takes the keys while a setting's choice list is open, so Escape closes it.
    menu_focus: gpui::FocusHandle,
    /// Takes the keys while a setting's text input is open.
    settings_input_focus: gpui::FocusHandle,
    /// Takes the keys while the senior-without-sandbox modal is open.
    senior_focus: gpui::FocusHandle,
    /// The modal just opened and must take the keyboard on the next render.
    focus_senior: bool,
    home: Option<PathBuf>,
    _tasks: Vec<Task<()>>,
    _main_rooms: Option<gpui::Subscription>,
    /// The hidden rooms for Settings > Rooms, read from the main window outside a draw: the first
    /// draw happens inside the main window's own update, where reading it again panics.
    hidden_rooms: Vec<(String, String)>,
    /// What the choosers offer, as last read.
    known: Known,
}

impl SettingsWindow {
    /// Starts from the main window's theme and settings.
    pub fn new(start: SettingsWindowStart, cx: &mut Context<Self>) -> Self {
        let theme_path = start.theme_path;
        let settings_path = start.settings_source.path().map(Path::to_owned);
        let appearance_file = theme_path
            .as_deref()
            .and_then(|path| TomlFile::load(path).ok());
        let hardware_path = start.hardware_path.clone();
        let hardware_file = hardware_path
            .as_deref()
            .and_then(|path| TomlFile::load(path).ok());
        let tasks = vec![
            Self::watch_files(start.settings_source, cx),
            Self::watch_hardware(hardware_path.clone(), cx),
            Self::watch_room(cx),
            Self::watch_misc(cx),
            Self::watch_senior(cx),
            Self::load_hidden_rooms(cx),
        ];
        let main_rooms = start.main.upgrade().map(|main| {
            cx.observe(&main, |settings, main, cx| {
                settings.hidden_rooms = main.read(cx).hidden_room_labels();
                settings.known.rooms = main.read(cx).known_room_folders();
                if settings.view.sub == SubTab::AppAndRooms
                    || (settings.view.tab == Tab::Room && settings.room.is_none())
                {
                    cx.notify();
                }
            })
        });
        let window = Self {
            view: SettingsView::new(),
            main: start.main,
            theme: start.theme,
            theme_note: start.theme_note,
            theme_choice: start.settings.theme_file.clone(),
            settings: start.settings,
            settings_file: start.settings_file,
            settings_problem: start.settings_problem,
            settings_path,
            appearance_file,
            theme_path,
            theme_files: Vec::new(),
            theme_overridden: start.theme_overridden,
            file_poll_wake: start.file_poll_wake,
            hardware: start.hardware,
            hardware_path,
            auto_status: start.auto_status,
            hardware_file,
            room: start.room,
            room_page: None,
            models_ui: ModelsUiState::default(),
            misc_tab: MiscTab::default(),
            routing_expanded: BTreeSet::new(),
            room_advanced_expanded: BTreeSet::new(),
            room_filter: LineInput::new(""),
            room_filter_focus: cx.focus_handle(),
            untrust_confirm: None,
            untrust_focus: cx.focus_handle(),
            focus_untrust: false,
            misc_read: None,
            misc_read_id: 0,
            misc_error: None,
            budget_draft: None,
            update_check: None,
            checking_updates: false,
            fonts: start.fonts,
            applied_appearance: None,
            dropdown: Dropdown::default(),
            menu_focus: cx.focus_handle(),
            settings_input_focus: cx.focus_handle(),
            senior_focus: cx.focus_handle(),
            focus_senior: false,
            home: std::env::var_os("HOME").map(PathBuf::from),
            _tasks: tasks,
            _main_rooms: main_rooms,
            hidden_rooms: Vec::new(),
            known: Known::default(),
        };
        window.read_known(cx);
        window
    }

    /// Reads what the choosers offer, off the UI thread.
    fn read_known(&self, cx: &mut Context<Self>) {
        let selected = self.room.clone();
        let settings = (*self.settings).clone();
        cx.spawn(async move |this, cx| {
            let wanted = selected.clone();
            let known = cx
                .background_executor()
                .spawn(async move {
                    let room = selected.as_deref().map(room_folder);
                    Known::read(room.as_deref(), &settings)
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                if app.room == wanted {
                    let rooms = std::mem::take(&mut app.known.rooms);
                    app.known = Known { rooms, ..known };
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Reads the hidden rooms once the window exists, after the update that opened it ends.
    fn load_hidden_rooms(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            this.update(cx, |settings, cx| {
                if let Some(main) = settings.main.upgrade() {
                    settings.hidden_rooms = main.read(cx).hidden_room_labels();
                    settings.known.rooms = main.read(cx).known_room_folders();
                    cx.notify();
                }
            })
            .ok();
        })
    }

    /// Checks settings.json every `poll.files_ms` so saves use a fresh snapshot.
    fn watch_files(mut settings: SettingsSource, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                let (back, read) = cx
                    .background_executor()
                    .spawn(async move {
                        let read = settings.poll();
                        (settings, read)
                    })
                    .await;
                settings = back;
                let alive = this.update(cx, |app, cx| {
                    if let Some(read) = read {
                        app.apply_settings(read);
                        cx.notify();
                    }
                    ms(app.settings.poll.files_ms)
                });
                let Ok(every) = alive else {
                    break;
                };
                cx.background_executor().timer(every).await;
            }
        })
    }

    /// Checks hardware.toml every `poll.files_ms` and applies a change; parsing is lenient, so
    /// a bad file reloads as defaults plus warnings instead of an error.
    fn watch_hardware(path: Option<PathBuf>, cx: &mut Context<Self>) -> Task<()> {
        let mut source = HardwareSource::new(path);
        cx.spawn(async move |this, cx| {
            loop {
                let (back, read) = cx
                    .background_executor()
                    .spawn(async move {
                        let read = source.poll();
                        (source, read)
                    })
                    .await;
                source = back;
                let file = source.path().map(Path::to_owned);
                let alive = this.update(cx, |app, cx| {
                    if let Some(config) = read {
                        app.hardware_file =
                            file.as_deref().and_then(|path| TomlFile::load(path).ok());
                        app.apply_hardware(config);
                        cx.notify();
                    }
                    ms(app.settings.poll.files_ms)
                });
                let Ok(every) = alive else {
                    break;
                };
                cx.background_executor().timer(every).await;
            }
        })
    }

    /// A new read of hardware.toml; its warnings show on the Performance page.
    fn apply_hardware(&mut self, config: HardwareConfig) {
        if config != self.hardware {
            self.hardware = config;
        }
    }

    /// While the Room page is shown, checks the room's files every `poll.files_ms` and reads the
    /// page again when they changed on disk, by hand or by the leader.
    fn watch_room(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                let Ok((watched, every)) = this.update(cx, |app, _| app.room_to_watch()) else {
                    break;
                };
                if let Some((selected, seen)) = watched {
                    let wanted = selected.clone();
                    let read = cx
                        .background_executor()
                        .spawn(async move {
                            let room = room_folder(&selected);
                            let fresh = Seen::read(&room).ok();
                            if fresh.is_some() && fresh == seen {
                                return None;
                            }
                            Some(RoomPage::read(&room, false))
                        })
                        .await;
                    if let Some(read) = read {
                        let _ = this.update(cx, |app, cx| app.watched_read(&wanted, read, cx));
                    }
                }
                cx.background_executor().timer(every).await;
            }
        })
    }

    fn watch_misc(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                let Ok((target, every)) = this.update(cx, |app, _| {
                    let target = app
                        .can_read_misc()
                        .then(|| app.misc_read.clone().map(|read| (app.misc_source(), read)))
                        .flatten();
                    (target, ms(app.settings.poll.files_ms))
                }) else {
                    break;
                };
                if let Some((source, current)) = target {
                    let wanted = source.clone();
                    let before = current.clone();
                    let read = cx
                        .background_executor()
                        .spawn(async move {
                            current.changed(source.tab).then(|| Arc::new(source.read()))
                        })
                        .await;
                    if let Some(read) = read {
                        let _ = this.update(cx, |app, cx| {
                            let same_read = app
                                .misc_read
                                .as_ref()
                                .is_some_and(|now| Arc::ptr_eq(now, &before));
                            if same_read && app.can_read_misc() && app.misc_source() == wanted {
                                if read.data.is_err() {
                                    app.view.status = None;
                                }
                                app.misc_read = Some(read);
                                cx.notify();
                            }
                        });
                    }
                }
                cx.background_executor().timer(every).await;
            }
        })
    }

    fn misc_source(&self) -> MiscSource {
        let room = match self.misc_tab {
            MiscTab::Budgets | MiscTab::Routing => self.room.clone(),
            MiscTab::Names | MiscTab::Trust | MiscTab::Debug => None,
        };
        MiscSource {
            tab: self.misc_tab,
            room,
            theme: self.theme_path.clone(),
        }
    }

    fn can_read_misc(&self) -> bool {
        self.view.page == Page::Misc
            && !self.view.busy
            && self.view.editing.is_none()
            && self.dropdown.open().is_none()
            && !matches!(self.view.status, Some(Status::MiscConflict(_)))
    }

    fn read_misc(&mut self, reloaded: bool, cx: &mut Context<Self>) {
        self.misc_read_id += 1;
        self.misc_read = None;
        self.misc_error = None;
        self.view.editing = None;
        self.view.status = None;
        self.dropdown.close();
        let source = self.misc_source();
        let read_id = self.misc_read_id;
        cx.spawn(async move |this, cx| {
            let read = cx
                .background_executor()
                .spawn(async move { Arc::new(source.read()) })
                .await;
            let _ = this.update(cx, |app, cx| {
                if app.view.page == Page::Misc && app.misc_read_id == read_id {
                    if reloaded && read.data.is_ok() {
                        app.view.status = Some(Status::Reloaded);
                    }
                    app.misc_read = Some(read);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// What the room watcher checks now, and when to check again: the selected room and its
    /// files as the page read them, while the Room page is shown and nothing is saving.
    fn room_to_watch(&self) -> (Option<(PathBuf, Option<Seen>)>, std::time::Duration) {
        let every = ms(self.settings.poll.files_ms);
        if self.view.page != Page::Room || self.view.busy {
            return (None, every);
        }
        let seen = match &self.room_page {
            Some(Ok(page)) => Some(page.seen.clone()),
            _ => None,
        };
        (self.room.clone().map(|room| (room, seen)), every)
    }

    /// A read the room watcher made, applied when its room is still the one shown and nothing
    /// is saving.
    fn watched_read(
        &mut self,
        room: &Path,
        read: Result<RoomPage, String>,
        cx: &mut Context<Self>,
    ) {
        if self.room.as_deref() != Some(room) || self.view.busy {
            return;
        }
        if self.room_page.as_ref() != Some(&read) {
            self.room_page = Some(read);
            cx.notify();
        }
    }

    /// The room selected in the main window, for the Room page. Another room drops the page
    /// shown, and reads the new one when the Room page is open.
    pub fn show_room(&mut self, room: Option<PathBuf>, cx: &mut Context<Self>) {
        if self.room == room {
            return;
        }
        let misc = self.misc_source();
        self.room = room;
        self.room_page = None;
        self.room_filter = LineInput::new("");
        self.models_ui.pin_state = None;
        self.read_known(cx);
        if self.view.page == Page::Room {
            self.view.editing = None;
            self.view.status = None;
            self.view.switch_to = None;
            self.read_room_page(false, cx);
        }
        if self.view.page == Page::Misc && misc != self.misc_source() {
            self.read_misc(false, cx);
        }
        if self.view.page == Page::Models {
            self.read_models_page(false, cx);
        }
        cx.notify();
    }

    /// Reads the Room page off the UI thread; `reloaded` says so in the status line.
    fn read_room_page(&mut self, reloaded: bool, cx: &mut Context<Self>) {
        let Some(selected) = self.room.clone() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let wanted = selected.clone();
            let read = cx
                .background_executor()
                .spawn(async move {
                    let room = room_folder(&selected);
                    RoomPage::read(&room, false)
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                if app.room.as_ref() != Some(&wanted) {
                    return;
                }
                app.room_page = Some(read);
                if reloaded && app.view.page == Page::Room {
                    app.view.status = Some(Status::Reloaded);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Runs a Room page change through roomia-core off the UI thread, then reads the room again
    /// and brings its difference file up to date. `keep_mine` reads the room files again first,
    /// so the change lands on top of an edit made on disk.
    fn run_room_action(&mut self, action: RoomAction, keep_mine: bool, cx: &mut Context<Self>) {
        if self.view.busy {
            return;
        }
        let Some(Ok(page)) = &self.room_page else {
            return;
        };
        let room = page.room.clone();
        let seen = (!keep_mine).then(|| page.seen.clone());
        let current = page.profile.clone();
        let selected = self.room.clone();
        self.view.busy = true;
        self.view.switch_to = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let job = action.clone();
            let (ran, read, gate) = cx
                .background_executor()
                .spawn(async move {
                    let edit = PendingEdit::Room(job.clone());
                    let gate = if edit.senior_scope().is_some() {
                        match seen.clone().map_or_else(|| Seen::read(&room), Ok) {
                            Ok(seen) => senior_gate(&room, &seen, &edit),
                            Err(error) => Err(error),
                        }
                    } else {
                        Ok(Vec::new())
                    };
                    let gate = match gate {
                        Ok(agents) if agents.is_empty() => None,
                        Ok(agents) => Some((agents, seen.clone())),
                        Err(error) => {
                            return (Err(error), RoomPage::read(&room, false), None);
                        }
                    };
                    if gate.is_some() {
                        return (Ok(()), RoomPage::read(&room, false), gate);
                    }
                    let ran = job.run(&room, seen, current.as_deref());
                    let read = RoomPage::read(&room, ran.is_ok());
                    (ran, read, None)
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.view.busy = false;
                if let Some((agents, seen)) = gate {
                    app.ask_senior(PendingEdit::Room(action), agents, seen, cx);
                    return;
                }
                if app.room == selected {
                    app.room_page = Some(read);
                    if app.view.page == Page::Room {
                        app.view.status = Some(match ran {
                            Ok(()) => Status::Done(action.label()),
                            Err(error) if custom::changed_on_disk(&error) => {
                                Status::RoomConflict(action)
                            }
                            Err(error) => Status::Problem(words::not_saved(&format!("{error:#}"))),
                        });
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Holds `edit` and asks the user how to go on: some agent would run senior without a sandbox.
    /// Nothing is saved until the answer.
    fn ask_senior(
        &mut self,
        edit: PendingEdit,
        agents: Vec<String>,
        seen: Option<Seen>,
        cx: &mut Context<Self>,
    ) {
        self.dropdown.close();
        self.view.editing = None;
        self.view.status = None;
        self.view.senior = Some(SeniorPrompt::new(edit, agents, seen));
        self.focus_senior = true;
        cx.notify();
    }

    fn senior_choice(&mut self, choice: SeniorWithoutSandbox, cx: &mut Context<Self>) {
        if let Some(prompt) = self.view.senior.as_mut() {
            prompt.dialog.choose(choice);
        }
        self.senior_step(cx);
    }

    fn senior_second(&mut self, yes: bool, cx: &mut Context<Self>) {
        if let Some(prompt) = self.view.senior.as_mut() {
            prompt.dialog.confirm_second(yes);
        }
        self.senior_step(cx);
    }

    /// Escape: Cancel, or No on the second card.
    fn senior_escape(&mut self, cx: &mut Context<Self>) {
        let second = self
            .view
            .senior
            .as_ref()
            .is_some_and(|prompt| prompt.dialog.needs_second_confirmation());
        if second {
            self.senior_second(false, cx);
        } else {
            self.senior_choice(SeniorWithoutSandbox::Cancel, cx);
        }
    }

    /// Acts on the dialog once it has decided.
    fn senior_step(&mut self, cx: &mut Context<Self>) {
        let Some(Step::Done(outcome)) = self.view.senior.as_ref().map(|prompt| prompt.dialog.step)
        else {
            cx.notify();
            return;
        };
        let Some(prompt) = self.view.senior.take() else {
            return;
        };
        if outcome == SeniorOutcome::Cancelled {
            // Nothing was saved, so every row still shows its old value.
            cx.notify();
            return;
        }
        let Some(room) = self.room.clone() else {
            cx.notify();
            return;
        };
        if self.view.busy {
            return;
        }
        self.view.busy = true;
        cx.notify();
        let label = match &prompt.edit {
            PendingEdit::Routing(action) => action.key.clone(),
            PendingEdit::Room(action) => action.label(),
            PendingEdit::Disk => words::sandbox_for_senior_agents().to_owned(),
        };
        cx.spawn(async move |this, cx| {
            let folder = room_folder(&room);
            let ran = cx
                .background_executor()
                .spawn(async move {
                    let ran = run_senior(&folder, prompt.seen.clone(), &prompt, outcome);
                    let page = RoomPage::read(&folder, ran.is_ok());
                    (ran, page)
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.view.busy = false;
                let (ran, page) = ran;
                if app.room.as_ref() == Some(&room) {
                    app.room_page = Some(page);
                    if app.view.page == Page::Misc {
                        app.read_misc(false, cx);
                    }
                    app.view.status = Some(match ran {
                        Ok(()) => Status::Done(label),
                        Err(error) => Status::Problem(words::not_saved(&format!("{error:#}"))),
                    });
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Looks at the selected room's files for a senior agent without a sandbox and without a
    /// confirmation (an edit made outside the app), once per change of the files.
    fn watch_senior(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                let Ok((room, asked, every)) = this.update(cx, |app, _| {
                    let idle = app.view.senior.is_none() && !app.view.busy;
                    (
                        app.room.clone().filter(|_| idle),
                        app.view.senior_asked.clone(),
                        ms(app.settings.poll.files_ms),
                    )
                }) else {
                    break;
                };
                if let Some(room) = room {
                    let wanted = room.clone();
                    let found = cx
                        .background_executor()
                        .spawn(async move {
                            let folder = room_folder(&room);
                            let stamp = senior_stamp(&folder).ok()?;
                            if asked.as_deref() == Some(stamp.as_str()) {
                                return None;
                            }
                            let agents = Seen::read(&folder)
                                .and_then(|seen| senior_gate(&folder, &seen, &PendingEdit::Disk))
                                .unwrap_or_default();
                            Some((stamp, agents))
                        })
                        .await;
                    if let Some((stamp, agents)) = found {
                        let _ = this.update(cx, |app, cx| {
                            if app.room.as_ref() != Some(&wanted)
                                || app.view.senior.is_some()
                                || app.view.busy
                            {
                                return;
                            }
                            app.view.senior_asked = Some(stamp);
                            if !agents.is_empty() {
                                app.ask_senior(PendingEdit::Disk, agents, None, cx);
                            }
                        });
                    }
                }
                cx.background_executor().timer(every).await;
            }
        })
    }

    /// The modal over the window: the question, then for "Continue without sandbox" a second
    /// card. Escape cancels; Enter takes the highlighted default on the first card.
    fn senior_modal(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let prompt = self.view.senior.as_ref()?;
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let agents = prompt.agents.join(", ");
        let second = prompt.dialog.needs_second_confirmation();
        let mut card = div()
            .flex()
            .flex_col()
            .gap(px(s.pad_small))
            .max_w(px(520.0))
            .p(px(s.pad))
            .rounded(px(theme.radii.card))
            .border_1()
            .border_color(hsla(c.accent))
            .bg(hsla(c.raised))
            .child(
                div()
                    .text_size(px(s.text_label))
                    .child(SeniorWithoutSandbox::confirmation_text()),
            );
        if second {
            let no = button(&theme, "senior-no", words::no_cancel(), false)
                .on_click(cx.listener(|this, _, _, cx| this.senior_second(false, cx)));
            let yes = button(
                &theme,
                "senior-yes",
                words::yes_continue_without_sandbox(),
                false,
            )
            .on_click(cx.listener(|this, _, _, cx| this.senior_second(true, cx)));
            card = card
                .child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.muted))
                        .child(words::senior_confirm_body(&agents)),
                )
                .child(div().flex().gap(px(s.pad_small)).child(no).child(yes));
        } else {
            let on = button(&theme, "senior-sandbox", words::turn_sandbox_on(), true).on_click(
                cx.listener(|this, _, _, cx| {
                    this.senior_choice(SeniorWithoutSandbox::TurnSandboxOnAndContinue, cx)
                }),
            );
            let without = button(
                &theme,
                "senior-without",
                words::continue_without_sandbox(),
                false,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.senior_choice(SeniorWithoutSandbox::ContinueWithoutSandbox, cx)
            }));
            let cancel = button(&theme, "senior-cancel", words::cancel(), false).on_click(
                cx.listener(|this, _, _, cx| this.senior_choice(SeniorWithoutSandbox::Cancel, cx)),
            );
            card = card
                .child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.muted))
                        .child(words::agents_list(&agents)),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap(px(s.pad_small))
                        .child(on)
                        .child(without)
                        .child(cancel),
                );
        }
        Some(
            div()
                .id("senior-modal")
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .track_focus(&self.senior_focus)
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                    match event.keystroke.key.as_str() {
                        "escape" => this.senior_escape(cx),
                        "enter"
                            if this.view.senior.as_ref().is_some_and(|prompt| {
                                !prompt.dialog.needs_second_confirmation()
                            }) =>
                        {
                            this.senior_choice(SeniorWithoutSandbox::TurnSandboxOnAndContinue, cx)
                        }
                        _ => {}
                    }
                }))
                .on_mouse_down(MouseButton::Left, |_, _, _| {})
                .occlude()
                .child(div().absolute().inset_0().bg(hsla(c.base)).opacity(0.7))
                .child(card)
                .into_any_element(),
        )
    }

    pub(super) fn sync_theme(
        &mut self,
        app: &RoomiaApp,
        file: Option<TomlFile>,
        cx: &mut Context<Self>,
    ) {
        if self.theme_path != app.theme_path && self.view.page == Page::Appearance {
            self.view.editing = None;
            if matches!(self.view.status, Some(Status::Conflict { key, .. }) if key != THEME_FILE_KEY)
            {
                self.view.status = None;
            }
            self.dropdown.close();
        }
        self.theme = app.theme.clone();
        self.theme_note = app.theme_note.clone();
        self.fonts = app.fonts.clone();
        self.theme_path.clone_from(&app.theme_path);
        self.theme_choice.clone_from(&app.settings.theme_file);
        self.appearance_file = file;
        cx.notify();
    }

    fn refresh_theme_files(&mut self, cx: &mut Context<Self>) {
        let default = theme::default_path();
        cx.spawn(async move |this, cx| {
            let files = cx
                .background_executor()
                .spawn(async move { default.as_deref().map_or_else(Vec::new, theme::theme_files) })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.theme_files = files;
                cx.notify();
            });
        })
        .detach();
    }

    /// A new read of settings.json. A bad file keeps the settings in use and shows why.
    pub(super) fn apply_settings(&mut self, read: Result<SettingsFile, String>) {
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
        if !self.theme_overridden && new.theme_file != self.settings.theme_file {
            self.file_poll_wake.request();
        }
        if new != *self.settings {
            self.settings = Arc::new(new);
        }
    }

    fn toggle_dropdown(
        &mut self,
        which: TopCard,
        has_items: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dropdown.toggle(which, has_items);
        if self.dropdown.open().is_some() {
            // Escape reaches the dropdown, not the row under it.
            self.menu_focus.focus(window, cx);
        }
        cx.notify();
    }

    fn close_dropdown(&mut self, cx: &mut Context<Self>) {
        if self.dropdown.close() {
            cx.notify();
        }
    }

    /// While a dropdown is open: an invisible layer over the window that closes it on a click
    /// outside the list or on Escape. The list itself is drawn above it.
    fn menu_backdrop(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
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

    fn short(&self, path: &Path) -> String {
        crate::state::room::short_path(path, self.home.as_deref())
    }

    /// Opens a sub-tab, reading what its file needs the way the old page tabs did.
    fn open_sub(&mut self, sub: SubTab, cx: &mut Context<Self>) {
        let old_page = self.view.page;
        let old_misc = self.misc_tab;
        self.view.show_sub(sub);
        self.dropdown.close();
        self.untrust_confirm = None;
        let page = sub.page();
        if let Some(misc) = sub.misc_tab() {
            self.misc_tab = misc;
        }
        if matches!(page, Page::General | Page::Room) && old_page != page {
            self.read_known(cx);
        }
        if page == Page::Room {
            self.read_room_page(false, cx);
        } else if page == Page::Models && (old_page != page || self.models_ui.catalogs.is_none()) {
            self.read_models_page(false, cx);
        } else if page == Page::Appearance {
            self.refresh_theme_files(cx);
        } else if page == Page::Misc && (old_page != page || old_misc != self.misc_tab) {
            self.read_misc(false, cx);
        }
        cx.notify();
    }

    /// The window's content: the tabs and a close button over the open sub-tab.
    fn page_view(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let bar = div()
            .h(px(s.bar_height))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(s.tiny))
            .px(px(s.pad_small))
            .bg(hsla(theme.backdrop(c.bar)))
            .border_b_1()
            .border_color(hsla(c.line))
            .children(Tab::ALL.into_iter().map(|tab| {
                let active = tab == self.view.tab;
                div()
                    .id(SharedString::from(format!("settings-page-{}", tab.label())))
                    .h(px(s.row_height))
                    .px(px(s.pad_small + s.tiny))
                    .rounded(px(theme.radii.row))
                    .flex()
                    .items_center()
                    .text_size(px(s.text_label))
                    .cursor_pointer()
                    .text_color(hsla(if active { c.text } else { c.faint }))
                    .when(active, |el| el.bg(hsla(c.raised)))
                    .when(!active, |el| {
                        el.hover(|style| style.bg(hsla(c.hover)).text_color(hsla(c.text)))
                    })
                    .child(tab.label())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let sub = this.view.remembered_sub(tab);
                        this.open_sub(sub, cx);
                    }))
            }))
            .child(div().flex_1())
            .child(
                button(&theme, "settings-accounts", words::accounts(), false).on_click(
                    cx.listener(|this, _, window, cx| {
                        // Sign in lives in the main window; closing Settings brings it back.
                        if this.main.update(cx, |app, cx| app.open_login(cx)).is_ok() {
                            window.remove_window();
                        }
                    }),
                ),
            )
            .child(
                self.icon_button("close-settings", Icon::Close, cx)
                    .on_click(cx.listener(|_, _, window, _| window.remove_window())),
            );
        let strip = self.view.tab.has_strip().then(|| {
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(s.tiny))
                .px(px(s.pad_small))
                .h(px(s.bar_height))
                .bg(hsla(theme.backdrop(c.bar)))
                .border_b_1()
                .border_color(hsla(c.line_soft))
                .children(self.view.tab.subs().iter().copied().map(|sub| {
                    let active = sub == self.view.sub;
                    div()
                        .id(SharedString::from(format!("settings-sub-{:?}", sub)))
                        .h(px(s.row_height))
                        .px(px(s.pad_small + s.tiny))
                        .rounded(px(theme.radii.row))
                        .flex()
                        .items_center()
                        .text_size(px(s.text_label))
                        .cursor_pointer()
                        .text_color(hsla(if active { c.text } else { c.faint }))
                        .when(active, |el| el.bg(hsla(c.raised)))
                        .when(!active, |el| {
                            el.hover(|style| style.bg(hsla(c.hover)).text_color(hsla(c.text)))
                        })
                        .child(sub.label())
                        .on_click(cx.listener(move |this, _, _, cx| this.open_sub(sub, cx)))
                }))
        });
        let body = match self.view.sub.page() {
            Page::General | Page::Appearance => self.file_page(self.view.sub, cx),
            Page::Models => self.models_page(cx),
            Page::Performance => self.performance_page(self.view.sub, cx),
            Page::Room => self.room_page_view(self.view.sub, window, cx),
            Page::Misc => self.misc_page(cx),
            Page::About => self.about_page(cx),
        };
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(bar)
            .children(strip)
            .child(body)
            .into_any_element()
    }

    /// Asks GitHub for the newest release on a background thread; the button stays disabled until
    /// the answer is in.
    fn check_updates(&mut self, cx: &mut Context<Self>) {
        if self.checking_updates {
            return;
        }
        self.checking_updates = true;
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move { updates::check(&Curl, &updates::BUILD) })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.checking_updates = false;
                app.update_check = Some(outcome);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// The build line, Check for updates and a disabled Update, and the check's result line.
    fn about_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let checking = self.checking_updates;
        let check = button(&theme, "check-updates", words::check_for_updates(), false)
            .when(checking, |el| el.opacity(0.5).cursor_default())
            .when(!checking, |el| {
                el.on_click(cx.listener(|this, _, _, cx| this.check_updates(cx)))
            });
        let update = button(&theme, "update-app", words::update(), false)
            .opacity(0.5)
            .cursor_default()
            .tooltip(wrapped_tip(
                updates::update_button_tooltip(updates::PACKAGE_MANAGER).into(),
                theme.clone(),
                self.fonts.ui.clone(),
                360.,
            ));
        let download = div()
            .id("download-page")
            .cursor_pointer()
            .text_size(px(s.text_small))
            .text_color(hsla(c.accent_2))
            .hover(|style| style.underline())
            .child(updates::download_page_label())
            .on_click(cx.listener(|_, _, _, cx| cx.open_url(updates::DOWNLOAD_PAGE_URL)));
        let result = if checking {
            Some((words::checking().to_owned(), c.muted))
        } else {
            self.update_check.as_ref().map(|outcome| {
                let color = match outcome {
                    UpdateOutcome::UpToDate => c.good,
                    UpdateOutcome::Newer(_) => c.accent,
                    UpdateOutcome::NoReleases | UpdateOutcome::Failed(_) => c.muted,
                };
                (outcome.text(), color)
            })
        };
        div()
            .id("settings-about")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(s.pad_small))
            .px(px(FILE_PAGE_INSET))
            .pt(px(s.pad_small))
            .bg(hsla(theme.backdrop(c.base)))
            .child(
                div()
                    .text_size(px(20.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(c.text))
                    .child(settings_view::text::about()),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(s.small))
                    .child(
                        div()
                            .text_size(px(16.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(hsla(c.text))
                            .child(settings_view::text::about_version(updates::BUILD.version)),
                    )
                    .child(
                        div()
                            .flex_none()
                            .px(px(s.small))
                            .py(px(1.0))
                            .rounded(px(theme.radii.button))
                            .border_1()
                            .border_color(hsla(c.line))
                            .text_size(px(s.text_small))
                            .text_color(hsla(c.muted))
                            .child(settings_view::text::stage_label(
                                roomia_core::stage::CURRENT,
                            )),
                    ),
            )
            .child(
                div()
                    .font(self.fonts.mono.clone())
                    .text_color(hsla(c.text))
                    .child(updates::BUILD.line()),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(s.pad_small))
                    .child(check)
                    .child(update)
                    .child(download),
            )
            .when_some(result, |el, (text, color)| {
                el.child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(color))
                        .child(text),
                )
            })
            .into_any_element()
    }

    fn misc_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        if self.view.sub == SubTab::AgentRouting && self.room.is_none() {
            return div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .bg(hsla(theme.backdrop(c.base)))
                .child(self.file_header(Page::Room, cx))
                .child(self.room_picker(cx))
                .into_any_element();
        }
        let routing = self.misc_tab == MiscTab::Routing;
        let budgets = self.misc_tab == MiscTab::Budgets;
        let mut list = div()
            .id(SharedString::from(format!(
                "misc-rows-{}",
                self.misc_tab.label()
            )))
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px(px(s.pad + s.small))
            .py(px(s.pad_small))
            .when(routing, |el| el.flex().flex_col().gap(px(s.small)));
        let data = self.misc_read.as_ref().map(|read| &read.data);
        match data {
            Some(Ok(MiscData::Editable(page))) => {
                let advanced = self.view.sub.is_advanced();
                if budgets {
                    list = list.child(self.budgets_legend());
                }
                if routing && !page.groups.is_empty() {
                    let names: Vec<String> =
                        page.groups.iter().map(|group| group.name.clone()).collect();
                    let all_open = names
                        .iter()
                        .all(|name| self.routing_expanded.contains(name));
                    let any_open = names
                        .iter()
                        .any(|name| self.routing_expanded.contains(name));
                    let expand_btn = button(
                        theme,
                        "routing-expand-all",
                        settings_models::text::expand_all(),
                        false,
                    )
                    .when(all_open, |el| el.opacity(0.5).cursor_default())
                    .when(!all_open, |el| {
                        el.on_click(cx.listener(move |this, _, _, cx| {
                            for name in &names {
                                this.routing_expanded.insert(name.clone());
                            }
                            cx.notify();
                        }))
                    });
                    let collapse_btn = button(
                        theme,
                        "routing-collapse-all",
                        settings_models::text::collapse_all(),
                        false,
                    )
                    .when(!any_open, |el| el.opacity(0.5).cursor_default())
                    .when(any_open, |el| {
                        el.on_click(cx.listener(|this, _, _, cx| {
                            this.routing_expanded.clear();
                            cx.notify();
                        }))
                    });
                    list = list.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(s.small))
                            .pb(px(s.tiny))
                            .child(expand_btn)
                            .child(collapse_btn),
                    );
                    if !advanced {
                        list = list.child(self.routing_table_header());
                    }
                }
                let mut index = 0;
                for (group_index, group) in page.groups.iter().enumerate() {
                    if routing {
                        list = list.child(self.routing_group_card(
                            group_index,
                            index,
                            group,
                            advanced,
                            cx,
                        ));
                        index += group.rows.len();
                        continue;
                    }
                    list = list.child(self.settings_section_header(group.name.clone()));
                    if let Some(note) = &group.note {
                        list = list.child(
                            div()
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.warn))
                                .child(note.clone()),
                        );
                    }
                    let mut visible_in_group = 0usize;
                    for row in &group.rows {
                        // The index counts every row, so both sub-tabs keep each row's id.
                        if row.field.advanced == advanced {
                            list = list.child(self.misc_row(index, visible_in_group > 0, row, cx));
                            visible_in_group += 1;
                        }
                        index += 1;
                    }
                    for (win_pos, window) in group.windows.iter().enumerate() {
                        list = list.child(self.budget_window(index, win_pos > 0, window, cx));
                        index += 1;
                    }
                }
                if !page.notices.is_empty() {
                    list = list
                        .child(
                            self.settings_section_header(settings_budgets::text::notices_heading()),
                        )
                        .children(page.notices.iter().map(|notice| {
                            div()
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.muted))
                                .child(notice.clone())
                        }));
                }
            }
            Some(Ok(MiscData::Trusted(entries))) => {
                if entries.is_empty() {
                    list = list.child(
                        div()
                            .text_size(px(s.text_label))
                            .text_color(hsla(c.muted))
                            .child(words::no_trusted_workspaces()),
                    );
                }
                for (index, path) in entries.iter().enumerate() {
                    let full = path.display().to_string();
                    let short = self.short(path);
                    let to_remove = path.clone();
                    list = list.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(s.pad_small))
                            .py(px(s.pad_small))
                            .border_b_1()
                            .border_color(hsla(c.line_soft))
                            .child(
                                div()
                                    .id(ElementId::NamedInteger(
                                        "trusted-folder-path".into(),
                                        index as u64,
                                    ))
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .font(self.fonts.mono.clone())
                                    .text_size(px(s.text_label))
                                    .text_color(hsla(c.text))
                                    .tooltip(wrapped_tip(
                                        full.into(),
                                        theme.clone(),
                                        self.fonts.mono.clone(),
                                        480.,
                                    ))
                                    .child(short),
                            )
                            .child(
                                button(
                                    theme,
                                    ElementId::NamedInteger(
                                        "trusted-folder-remove".into(),
                                        index as u64,
                                    ),
                                    words::remove(),
                                    false,
                                )
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.untrust_confirm = Some(to_remove.clone());
                                        this.focus_untrust = true;
                                        cx.notify();
                                    },
                                )),
                            ),
                    );
                }
            }
            None => list = list.child(words::reading()),
            Some(Err(_)) => {}
        }
        let command = match self.misc_tab {
            MiscTab::Names => Some("roomia account rename <id> <name>"),
            MiscTab::Trust => Some("roomia trust"),
            _ => None,
        };
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(hsla(theme.backdrop(c.base)))
            .child(self.file_header(Page::Misc, cx))
            .when_some(command, |el, command| {
                el.child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(px(s.pad_small))
                        .px(px(s.pad + s.small))
                        .pt(px(s.pad_small))
                        .child(div().font(self.fonts.mono.clone()).child(command)),
                )
            })
            .child(list)
            .into_any_element()
    }

    /// Top-of-page legend explaining Cap and Ask at on the Budgets page.
    fn budgets_legend(&self) -> AnyElement {
        let s = &self.theme.sizes;
        let c = &self.theme.colors;
        div()
            .flex()
            .flex_col()
            .gap(px(3.0))
            .pb(px(s.small))
            .text_size(px(s.text_small))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_baseline()
                    .gap(px(s.small))
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(hsla(c.text))
                            .child(settings_budgets::text::cap_label()),
                    )
                    .child(
                        div()
                            .text_color(hsla(c.muted))
                            .child(settings_budgets::text::cap_help()),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_baseline()
                    .gap(px(s.small))
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(hsla(c.text))
                            .child(settings_budgets::text::ask_label()),
                    )
                    .child(
                        div()
                            .text_color(hsla(c.muted))
                            .child(settings_budgets::text::ask_help()),
                    ),
            )
            .child(
                div()
                    .text_color(hsla(c.faint))
                    .child(settings_budgets::text::empty_help()),
            )
            .into_any_element()
    }

    /// Column headings for the Agent routing summary table.
    fn routing_table_header(&self) -> AnyElement {
        let s = &self.theme.sizes;
        let c = &self.theme.colors;
        div()
            .flex()
            .items_center()
            .gap(px(s.small))
            .px(px(s.pad_small))
            .pt(px(2.0))
            .text_size(px(s.text_small))
            .font_weight(FontWeight::MEDIUM)
            .text_color(hsla(c.faint))
            .child(
                div()
                    .flex_none()
                    .w(px(160.0))
                    .child(words::routing_col_agent()),
            )
            .child(
                div()
                    .flex_none()
                    .w(px(76.0))
                    .child(words::routing_col_status()),
            )
            .child(
                div()
                    .flex_none()
                    .w(px(136.0))
                    .child(words::routing_col_role()),
            )
            .child(
                div()
                    .flex_none()
                    .w(px(96.0))
                    .child(words::routing_col_sandbox()),
            )
            .child(div().flex_1().min_w_0().child(words::routing_col_details()))
            .into_any_element()
    }

    /// One collapsible agent card for Room > Agent routing and Agents > Advanced. Even while
    /// collapsed, the header shows status, role, sandbox and overrides so the whole room is
    /// readable without clicking through every agent.
    fn routing_group_card(
        &self,
        group_index: usize,
        base_index: usize,
        group: &MiscGroup,
        advanced: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let expanded = self.routing_expanded.contains(&group.name);
        let summary = RoutingSummary::from_group(group, advanced);
        let agent_name = group.name.clone();

        let mut extra_parts = summary.details.clone();
        if !advanced && let Some(mark) = &group.pin_mark {
            match mark {
                PinMark::Pinned => {
                    extra_parts.insert(0, settings_models::text::pinned_mark().to_owned())
                }
                PinMark::Reserved(res) => extra_parts.insert(
                    0,
                    format!(
                        "{} {}",
                        settings_models::text::reserved_prefix(),
                        res.reason
                    ),
                ),
            }
        }
        let extra_text = extra_parts.join(" · ");

        let header = if !advanced {
            let status_el = match summary.enabled {
                Some(true) => div()
                    .flex_none()
                    .w(px(76.0))
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.good))
                    .child(words::routing_enabled()),
                Some(false) => div()
                    .flex_none()
                    .w(px(76.0))
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(words::routing_disabled()),
                None => div()
                    .flex_none()
                    .w(px(76.0))
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child("—"),
            };
            let mut details_el = div()
                .id(ElementId::NamedInteger(
                    "routing-agent-details".into(),
                    group_index as u64,
                ))
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(s.text_small))
                .text_color(hsla(c.muted))
                .child(extra_text.clone());
            if !extra_text.is_empty() {
                details_el = details_el.tooltip(wrapped_tip(
                    extra_text.into(),
                    theme.clone(),
                    self.fonts.ui.clone(),
                    360.,
                ));
            }
            div()
                .id(ElementId::NamedInteger(
                    "routing-agent-header".into(),
                    group_index as u64,
                ))
                .flex()
                .items_center()
                .gap(px(s.small))
                .py(px(s.tiny))
                .cursor_pointer()
                .hover(|style| style.text_color(hsla(c.accent_2)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if !this.routing_expanded.remove(&agent_name) {
                        this.routing_expanded.insert(agent_name.clone());
                    }
                    cx.notify();
                }))
                .child(
                    div()
                        .flex_none()
                        .w(px(160.0))
                        .flex()
                        .items_center()
                        .gap(px(s.icon_gap))
                        .overflow_hidden()
                        .child(
                            div()
                                .flex_none()
                                .text_color(hsla(c.muted))
                                .child(if expanded { "▾" } else { "▸" }),
                        )
                        .child(
                            div()
                                .font_weight(FontWeight::MEDIUM)
                                .text_size(px(s.text_label))
                                .text_color(hsla(c.text))
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .child(group.name.clone()),
                        )
                        .when(summary.custom_count > 0, |el| {
                            el.child(
                                div()
                                    .flex_none()
                                    .text_size(px(s.text_small))
                                    .text_color(hsla(c.warn))
                                    .child(words::routing_custom_count(summary.custom_count)),
                            )
                        }),
                )
                .child(status_el)
                .child(
                    div()
                        .flex_none()
                        .w(px(136.0))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.text))
                        .child(summary.role.unwrap_or_else(|| "—".to_owned())),
                )
                .child(
                    div()
                        .flex_none()
                        .w(px(96.0))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.muted))
                        .child(summary.sandbox.unwrap_or_else(|| "—".to_owned())),
                )
                .child(details_el)
        } else {
            let mut details_el = div()
                .id(ElementId::NamedInteger(
                    "routing-adv-details".into(),
                    group_index as u64,
                ))
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(s.text_small))
                .text_color(hsla(c.muted))
                .child(extra_text.clone());
            if !extra_text.is_empty() {
                details_el = details_el.tooltip(wrapped_tip(
                    extra_text.into(),
                    theme.clone(),
                    self.fonts.ui.clone(),
                    360.,
                ));
            }
            div()
                .id(ElementId::NamedInteger(
                    "routing-agent-header".into(),
                    group_index as u64,
                ))
                .flex()
                .items_center()
                .gap(px(s.small))
                .py(px(s.tiny))
                .cursor_pointer()
                .hover(|style| style.text_color(hsla(c.accent_2)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if !this.routing_expanded.remove(&agent_name) {
                        this.routing_expanded.insert(agent_name.clone());
                    }
                    cx.notify();
                }))
                .child(
                    div()
                        .flex_none()
                        .w(px(160.0))
                        .flex()
                        .items_center()
                        .gap(px(s.icon_gap))
                        .overflow_hidden()
                        .child(
                            div()
                                .flex_none()
                                .text_color(hsla(c.muted))
                                .child(if expanded { "▾" } else { "▸" }),
                        )
                        .child(
                            div()
                                .font_weight(FontWeight::MEDIUM)
                                .text_size(px(s.text_label))
                                .text_color(hsla(c.text))
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .child(group.name.clone()),
                        )
                        .when(summary.custom_count > 0, |el| {
                            el.child(
                                div()
                                    .flex_none()
                                    .text_size(px(s.text_small))
                                    .text_color(hsla(c.warn))
                                    .child(words::routing_custom_count(summary.custom_count)),
                            )
                        }),
                )
                .child(details_el)
        };

        let mut card = div()
            .flex()
            .flex_col()
            .px(px(s.pad_small))
            .py(px(s.tiny))
            .rounded(px(theme.radii.card))
            .border_1()
            .border_color(hsla(c.line_soft))
            .bg(hsla(c.raised.alpha(0.35)))
            .child(header);

        if expanded {
            let mut body = div()
                .flex()
                .flex_col()
                .pl(px(s.pad))
                .pt(px(s.tiny))
                .border_t_1()
                .border_color(hsla(c.line_soft));
            if !advanced && let Some(mark) = &group.pin_mark {
                body = body.child(self.pin_mark_row(&group.name, mark));
            }
            if let Some(note) = &group.note {
                body = body.child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.warn))
                        .child(note.clone()),
                );
            }
            let mut visible = 0usize;
            for (offset, row) in group.rows.iter().enumerate() {
                if row.field.advanced == advanced {
                    body = body.child(self.misc_row(base_index + offset, visible > 0, row, cx));
                    visible += 1;
                }
            }
            if !advanced
                && let Some((roles, reason)) = roomia_core::agent_limits::locked_roles(&group.name)
            {
                body = body.child(self.locked_role_row(&group.name, &roles, reason));
            }
            if !advanced && let Some(limit) = roomia_core::agent_limits::sandbox_lock(&group.name) {
                body = body.child(self.sandbox_required_row(&group.name, limit.reason));
            }
            card = card.child(body);
        }

        card.into_any_element()
    }

    /// Removes trust for a folder off the UI thread after confirmation, then reloads the list.
    fn remove_trusted_folder(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.untrust_confirm = None;
        if self.view.busy {
            return;
        }
        let source = self.misc_source();
        let read_id = self.misc_read_id;
        let shown = self.short(&path);
        self.view.busy = true;
        self.view.status = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let wanted = source.clone();
            let (result, read) = cx
                .background_executor()
                .spawn(async move {
                    let result = settings_view::remove_trusted_folder(&path);
                    let read = result.is_ok().then(|| Arc::new(wanted.read()));
                    (result, read)
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.view.busy = false;
                if app.view.page == Page::Misc
                    && app.misc_tab == MiscTab::Trust
                    && app.misc_read_id == read_id
                {
                    match result {
                        Ok(_) => {
                            app.misc_read = read;
                            app.view.status = Some(Status::Done(words::untrust_done(&shown)));
                        }
                        Err(error) => {
                            app.view.status = Some(Status::Problem(words::untrust_failed(
                                &format!("{error:#}"),
                            )));
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Confirmation modal before removing a folder from the trusted list.
    fn untrust_modal(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let path = self.untrust_confirm.as_ref()?;
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let confirm_path = path.clone();
        let confirm = button(&theme, "untrust-confirm", words::untrust_confirm(), true).on_click(
            cx.listener(move |this, _, _, cx| {
                this.remove_trusted_folder(confirm_path.clone(), cx);
            }),
        );
        let cancel = button(&theme, "untrust-cancel", words::cancel(), false).on_click(
            cx.listener(|this, _, _, cx| {
                this.untrust_confirm = None;
                cx.notify();
            }),
        );
        let card = div()
            .flex()
            .flex_col()
            .gap(px(s.pad_small))
            .max_w(px(520.0))
            .p(px(s.pad))
            .rounded(px(theme.radii.card))
            .border_1()
            .border_color(hsla(c.accent))
            .bg(hsla(c.raised))
            .child(
                div()
                    .text_size(px(s.text_label))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(words::untrust_title()),
            )
            .child(
                div()
                    .font(self.fonts.mono.clone())
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.text))
                    .child(path.display().to_string()),
            )
            .child(
                div()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.muted))
                    .child(words::untrust_body()),
            )
            .child(
                div()
                    .flex()
                    .gap(px(s.pad_small))
                    .child(confirm)
                    .child(cancel),
            );
        Some(
            div()
                .id("untrust-modal")
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .track_focus(&self.untrust_focus)
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                    if event.keystroke.key == "escape" {
                        this.untrust_confirm = None;
                        cx.notify();
                    }
                }))
                .on_mouse_down(MouseButton::Left, |_, _, _| {})
                .occlude()
                .child(div().absolute().inset_0().bg(hsla(c.base)).opacity(0.7))
                .child(card)
                .into_any_element(),
        )
    }

    /// The Routing tab's small mark for one agent: "pinned to this room" when this room holds
    /// the pin, or "reserved: <reason>" when another room reserved the agent (#178). The agent
    /// stays listed either way; a reservation also repeats its reason on hover.
    fn pin_mark_row(&self, agent: &str, mark: &PinMark) -> AnyElement {
        let s = &self.theme.sizes;
        let c = &self.theme.colors;
        let (label, color) = match mark {
            PinMark::Pinned => (settings_models::text::pinned_mark().to_owned(), c.good),
            PinMark::Reserved(reservation) => (
                format!(
                    "{} {}",
                    settings_models::text::reserved_prefix(),
                    reservation.reason
                ),
                c.warn,
            ),
        };
        let row = div()
            .id(SharedString::from(format!("routing-pin-{agent}")))
            .text_size(px(s.text_small))
            .text_color(hsla(color))
            .child(label);
        match mark {
            PinMark::Reserved(reservation) => row
                .tooltip(wrapped_tip(
                    reservation.reason.clone().into(),
                    self.theme.clone(),
                    self.fonts.ui.clone(),
                    360.,
                ))
                .into_any_element(),
            PinMark::Pinned => row.into_any_element(),
        }
    }

    /// The roles a CLI cannot run, read-only, with the reason from `agent_limits` on hover.
    fn locked_role_row(
        &self,
        agent: &str,
        roles: &[roomia_core::roles::Role],
        reason: &str,
    ) -> AnyElement {
        let s = &self.theme.sizes;
        let c = &self.theme.colors;
        let names: Vec<_> = roles.iter().map(|role| role.name()).collect();
        div()
            .id(SharedString::from(format!("{agent}-role-locked")))
            .px(px(s.pad))
            .py(px(s.tiny))
            .flex()
            .gap(px(s.pad_small))
            .items_center()
            .text_size(px(s.text_label))
            .text_color(hsla(c.faint))
            .child(icon(Icon::Lock, s.text_small, c.faint))
            .child(div().child(words::locked_roles(&names.join(", "))))
            .tooltip(wrapped_tip(
                reason.to_owned().into(),
                self.theme.clone(),
                self.fonts.ui.clone(),
                360.,
            ))
            .into_any_element()
    }

    /// "Sandbox: required", read-only, with the reason from `agent_limits` on hover.
    fn sandbox_required_row(&self, agent: &str, reason: &str) -> AnyElement {
        let s = &self.theme.sizes;
        let c = &self.theme.colors;
        div()
            .id(SharedString::from(format!("{agent}-sandbox-locked")))
            .px(px(s.pad))
            .py(px(s.tiny))
            .flex()
            .gap(px(s.pad_small))
            .items_center()
            .text_size(px(s.text_label))
            .text_color(hsla(c.faint))
            .child(icon(Icon::Lock, s.text_small, c.faint))
            .child(div().child(words::sandbox_required()))
            .tooltip(wrapped_tip(
                reason.to_owned().into(),
                self.theme.clone(),
                self.fonts.ui.clone(),
                360.,
            ))
            .into_any_element()
    }

    /// One budget window of an account: cap and ask threshold as a pair with one Save, and the
    /// line that says where the effective value comes from (omitted when unset with the built-in
    /// default).
    fn budget_window(
        &self,
        index: usize,
        divider: bool,
        row: &BudgetRow,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let s = &self.theme.sizes;
        let c = &self.theme.colors;
        let (account, period) = (row.account.clone(), row.period);
        let window_key = format!("{account}.{}", period.key());
        let draft = self
            .budget_draft
            .as_ref()
            .filter(|draft| draft.is(&account, period));
        let mut field = |ask: bool| {
            let key = format!("{window_key}_{}", if ask { "ask" } else { "cap" });
            let field = BUDGET_FIELDS.iter().find(|field| {
                field.key == format!("{}_{}", period.key(), if ask { "ask" } else { "cap" })
            });
            let saved = if ask { row.ask } else { row.cap };
            let typed = draft.and_then(|draft| match ask {
                true => draft.ask.clone(),
                false => draft.cap.clone(),
            });
            let value = typed.unwrap_or_else(|| saved.map(|v| v.to_string()).unwrap_or_default());
            let (label, help) = if ask {
                (
                    settings_budgets::text::ask_label(),
                    settings_budgets::text::ask_help(),
                )
            } else {
                (
                    settings_budgets::text::cap_label(),
                    settings_budgets::text::cap_help(),
                )
            };
            let control = field.map(|field| {
                let field = Row {
                    unit: "%",
                    ..*field
                };
                self.control(ControlKey::Misc(key.clone(), index), field, &value, cx)
            });
            div()
                .flex_none()
                .w(px(150.0))
                .flex()
                .flex_col()
                .gap(px(s.tiny))
                .child(
                    div()
                        .id(SharedString::from(format!("budget-label-{key}")))
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.muted))
                        .tooltip(wrapped_tip(
                            help.into(),
                            self.theme.clone(),
                            self.fonts.ui.clone(),
                            320.,
                        ))
                        .child(label),
                )
                .children(control)
        };
        let cap = field(false);
        let ask = field(true);
        let status_line = row.has_status_line().then(|| {
            let effective = match row.effective {
                Some(value) => format!(
                    "{} {}%{}",
                    settings_budgets::text::effective(),
                    value.cap,
                    value.ask.map_or(String::new(), |ask| {
                        words::budget_ask_percent(&ask.to_string())
                    })
                ),
                None => settings_budgets::text::none().to_owned(),
            };
            let provenance = row.provenance.text();
            let ignored = matches!(
                row.provenance,
                settings_budgets::Provenance::IgnoredUntrusted { .. }
            );
            div()
                .id(SharedString::from(format!("budget-source-{window_key}")))
                .text_size(px(s.text_small))
                .text_color(hsla(if ignored { c.warn } else { c.muted }))
                .child(format!("{effective} · {provenance}"))
                .tooltip(wrapped_tip(
                    row.explanation.clone().into(),
                    self.theme.clone(),
                    self.fonts.ui.clone(),
                    360.,
                ))
        });
        let error = self
            .misc_error
            .as_ref()
            .filter(|(key, _)| *key == window_key)
            .map(|(_, error)| error.clone());
        let save = draft.is_some().then(|| {
            let (account, window_key) = (account.clone(), window_key.clone());
            button(
                &self.theme,
                ElementId::NamedInteger("budget-save".into(), index as u64),
                settings_budgets::text::save(),
                false,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.save_budget_pair(&account, period, &window_key, cx)
            }))
        });
        div()
            .flex()
            .flex_col()
            .gap(px(s.tiny))
            .py(px(s.pad_small))
            .when(divider, |el| {
                el.border_t_1().border_color(hsla(c.line_soft))
            })
            .child(
                div()
                    .text_size(px(s.text_label))
                    .text_color(hsla(c.text))
                    .child(format!("{account} · {}", period.label())),
            )
            .child(
                div()
                    .flex()
                    .items_end()
                    .gap(px(s.pad_small))
                    .child(cap)
                    .child(ask)
                    .children(save),
            )
            .children(status_line)
            .children(error.map(|error| {
                div()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.bad))
                    .child(error)
            }))
            .into_any_element()
    }

    /// Keeps a typed cap or ask in the draft of its window; nothing is written until Save.
    fn draft_budget_field(&mut self, key: &str, text: String) -> bool {
        let Some((account, field)) = key.split_once('.') else {
            return false;
        };
        let Some((period, ask)) = settings_view::budget_field(field) else {
            return false;
        };
        let draft = self
            .budget_draft
            .take()
            .filter(|draft| draft.is(account, period))
            .unwrap_or(BudgetDraft {
                account: account.to_owned(),
                period,
                cap: None,
                ask: None,
            });
        let mut draft = draft;
        if ask {
            draft.ask = Some(text);
        } else {
            draft.cap = Some(text);
        }
        self.budget_draft = Some(draft);
        self.misc_error = None;
        true
    }

    /// Saves cap and ask of one window together. A pair `validate_pair` refuses is not written;
    /// the message shows under the window.
    fn save_budget_pair(
        &mut self,
        account: &str,
        period: Period,
        window_key: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(draft) = self
            .budget_draft
            .clone()
            .filter(|draft| draft.is(account, period))
        else {
            return;
        };
        let saved = match &self.misc_read.as_ref().map(|read| &read.data) {
            Some(Ok(MiscData::Editable(page))) => page
                .groups
                .iter()
                .filter(|group| group.name == account)
                .flat_map(|group| &group.windows)
                .find(|row| row.period == period)
                .map(|row| (row.cap, row.ask)),
            _ => None,
        };
        let (saved_cap, saved_ask) = saved.unwrap_or_default();
        let text = |typed: Option<String>, saved: Option<u8>| {
            typed.unwrap_or_else(|| saved.map(|v| v.to_string()).unwrap_or_default())
        };
        let pair = settings_budgets::parse_percent(&text(draft.cap, saved_cap))
            .and_then(|cap| {
                settings_budgets::parse_percent(&text(draft.ask, saved_ask)).map(|ask| (cap, ask))
            })
            .and_then(|(cap, ask)| {
                settings_budgets::validate_pair(period, cap, ask)?;
                Ok((cap, ask))
            });
        match pair {
            Ok((cap, ask)) => {
                let action = MiscAction::budget_pair(account, period, cap, ask);
                self.run_misc_action(action, false, cx);
            }
            Err(message) => {
                self.misc_error = Some((window_key.to_owned(), message));
                cx.notify();
            }
        }
    }

    fn misc_row(
        &self,
        index: usize,
        divider: bool,
        row: &MiscRow,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let s = &self.theme.sizes;
        let c = &self.theme.colors;
        let marker = row.marker.map(|marker| {
            div()
                .text_size(px(s.text_small))
                .text_color(hsla(c.warn))
                .child(marker)
        });
        let label: SharedString = if self.misc_tab == MiscTab::Names {
            row.key.clone().into()
        } else {
            row.field.label.into()
        };
        let mut text = self.row_text(label, marker, row.field.restart, row.field.help);
        if let Some(note) = &row.note {
            text = text.child(
                div()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.muted))
                    .child(note.clone()),
            );
        }
        if let Some((key, error)) = &self.misc_error
            && key == &row.key
        {
            text = text.child(
                div()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.bad))
                    .child(error.clone()),
            );
        }
        if let Some(menu) = &row.role {
            if let Some(reason) = &menu.row.lowered_reason {
                text = text.child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.warn))
                        .child(reason.clone()),
                );
            }
            if !menu.row.senior_on && menu.row.effective == Role::Operator {
                text = text.child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.warn))
                        .child(format!(
                            "{} {}.",
                            settings_roles::text::senior_off_note(),
                            settings_roles::text::role_name(menu.row.default_role)
                        )),
                );
            }
            for restriction in &menu.row.restrictions {
                text = text.child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.muted))
                        .child(restriction.clone()),
                );
            }
        }
        let control = if row.editable {
            let target = ControlKey::Misc(row.key.clone(), index);
            match &row.role {
                Some(menu) => {
                    let shown = menu.shown_label();
                    self.choice_control(&target, &shown, menu.current_value(), menu.choices(), cx)
                }
                None => self.control(target, row.field, &row.value, cx),
            }
        } else {
            div()
                .text_size(px(s.text_small))
                .text_color(hsla(c.muted))
                .font(self.fonts.mono.clone())
                .child(row.value.clone())
                .into_any_element()
        };
        let reset = (row.editable && row.resettable).then(|| {
            let id = ElementId::NamedInteger("misc-reset".into(), index as u64);
            let action = MiscAction {
                key: row.key.clone(),
                value: None,
            };
            self.reset_link(id)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.run_misc_action(action.clone(), false, cx);
                }))
        });
        let tip = wrapped_tip(
            row.key.clone().into(),
            self.theme.clone(),
            self.fonts.ui.clone(),
            360.,
        );
        let text = div()
            .id(ElementId::Name(format!("settings-key-{}", row.key).into()))
            .flex_1()
            .min_w_0()
            .tooltip(tip)
            .child(text);
        let frame = self.row_frame(divider, text, reset, control);
        if let Some(menu) = &row.role {
            return div()
                .flex()
                .flex_col()
                .child(frame)
                .child(self.role_summaries_card(&menu.row.agent))
                .into_any_element();
        }
        frame
    }

    /// The three fixed role descriptions (Intern, Junior, Senior) under an agent's role dropdown.
    fn role_summaries_card(&self, agent: &str) -> AnyElement {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        div()
            .id(SharedString::from(format!("role-summaries-{agent}")))
            .flex()
            .flex_col()
            .gap(px(s.tiny))
            .mb(px(12.0))
            .p(px(s.pad_small))
            .rounded(px(theme.radii.card))
            .border_1()
            .border_color(hsla(c.line_soft))
            .bg(hsla(c.raised))
            .child(
                div()
                    .text_size(px(s.text_small))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(c.muted))
                    .child(settings_roles::text::role_descriptions_heading()),
            )
            .children(RoleSummary::all().into_iter().map(|summary| {
                div()
                    .flex()
                    .flex_wrap()
                    .items_baseline()
                    .gap(px(s.small))
                    .text_size(px(s.text_small))
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(hsla(c.text))
                            .child(settings_roles::text::role_name(summary.role)),
                    )
                    .child(div().text_color(hsla(c.muted)).child(summary.description()))
            }))
            .into_any_element()
    }

    fn run_misc_action(&mut self, action: MiscAction, keep_mine: bool, cx: &mut Context<Self>) {
        if self.view.busy {
            return;
        }
        let Some(current) = self.misc_read.clone() else {
            return;
        };
        if !matches!(&current.data, Ok(MiscData::Editable(_))) {
            return;
        }
        let source = self.misc_source();
        let read_id = self.misc_read_id;
        self.view.busy = true;
        self.view.editing = None;
        self.misc_error = None;
        self.view.status = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let job = action.clone();
            let wanted = source.clone();
            let (result, read, gate) = cx
                .background_executor()
                .spawn(async move {
                    let Ok(MiscData::Editable(page)) = &current.data else {
                        return (Ok(()), None, None);
                    };
                    match job.senior_gate(page, keep_mine) {
                        Ok(Some(held)) => return (Ok(()), None, Some(held)),
                        Ok(None) => {}
                        Err(error) => return (Err(error), None, None),
                    }
                    let result = job.run(page, keep_mine);
                    let read = result.is_ok().then(|| Arc::new(wanted.read()));
                    (result, read, None)
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.view.busy = false;
                if let Some((agents, seen)) = gate {
                    app.ask_senior(PendingEdit::Routing(action), agents, seen, cx);
                    return;
                }
                if app.view.page == Page::Misc && app.misc_read_id == read_id {
                    match result {
                        Ok(()) => {
                            if app.budget_draft.as_ref().is_some_and(|draft| {
                                action.key == format!("{}.{}", draft.account, draft.period.key())
                            }) {
                                app.budget_draft = None;
                            }
                            app.misc_read = read;
                            if app.file_problem(Page::Misc).is_none() {
                                app.view.status = Some(Status::Done(action.key));
                            }
                        }
                        Err(error) if custom::changed_on_disk(&error) => {
                            app.view.status = Some(Status::MiscConflict(action));
                        }
                        Err(error) => app.misc_error = Some((action.key, format!("{error:#}"))),
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn settings_section_header(&self, label: impl Into<SharedString>) -> gpui::Div {
        let s = &self.theme.sizes;
        let c = &self.theme.colors;
        div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .py(px(16.0))
            .text_size(px(s.text_small))
            .text_color(hsla(c.muted))
            .child(label.into())
            .child(div().h(px(1.0)).bg(hsla(c.line_soft)))
    }

    /// The rooms hidden from the sidebar (`sidebar.hidden_rooms`, set by the room menu's Hide),
    /// each with Show. The names come from the main window's last registry read.
    fn hidden_rooms_section(&self, cx: &mut Context<Self>) -> gpui::Div {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let hidden = self.hidden_rooms.clone();
        div()
            .flex()
            .flex_col()
            .gap(px(s.small))
            .child(self.settings_section_header(room_text::HIDDEN_ROOMS))
            .when(hidden.is_empty(), |el| {
                el.child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.faint))
                        .child(room_text::HIDDEN_NONE),
                )
            })
            .children(hidden.into_iter().enumerate().map(|(index, (key, label))| {
                div()
                    .flex()
                    .items_center()
                    .gap(px(s.pad_small))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(px(s.text_small))
                            .text_color(hsla(c.text))
                            .child(label),
                    )
                    .child(
                        button(
                            &theme,
                            ElementId::NamedInteger("settings-show-room".into(), index as u64),
                            room_text::SHOW,
                            false,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let key = key.clone();
                            let _ = this
                                .main
                                .update(cx, |app, cx| app.show_hidden_room(key, cx));
                            cx.notify();
                        })),
                    )
            }))
    }

    /// A page for one file: its title and header, then a row per setting.
    fn file_page(&self, sub: SubTab, cx: &mut Context<Self>) -> AnyElement {
        let page = sub.page();
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        // The index stays the row's place in the whole page, so a split keeps every row's id.
        let rows: Vec<(usize, Row)> = match page {
            Page::General => settings_view::general_rows(),
            _ => settings_view::appearance_rows(),
        }
        .into_iter()
        .enumerate()
        .filter(|(_, row)| match page {
            // The settings.json rows split by key (`settings_key_sub_tab`), so a split
            // keeps every row's id.
            Page::General => settings_view::settings_key_sub_tab(row.key) == sub,
            _ => row.advanced == sub.is_advanced(),
        })
        .collect();
        let mut list = div()
            .id(SharedString::from(format!(
                "settings-rows-{}",
                page.label()
            )))
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px(px(FILE_PAGE_INSET))
            .pb(px(s.pad))
            .children(
                rows.into_iter()
                    .map(|(index, row)| self.setting_row(page, index, row, cx)),
            );
        // The rooms hidden from the sidebar used to be the Rooms tab; they live under App and rooms.
        if sub == SubTab::AppAndRooms {
            list = list.child(self.hidden_rooms_section(cx));
        }
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(hsla(theme.backdrop(c.base)))
            .child(
                div()
                    .flex_none()
                    .px(px(FILE_PAGE_INSET))
                    .pt(px(s.pad_small))
                    .text_size(px(20.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(c.text))
                    .child(sub.label()),
            )
            .child(self.file_header(page, cx))
            .child(list)
            .into_any_element()
    }

    /// The Performance page: `level` of hardware.toml, the Graphics card row (a settings.json
    /// key), then the `[custom]` knob pins under a Custom header.
    fn performance_page(&self, sub: SubTab, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let mut list = div()
            .id("settings-rows-Performance")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px(px(FILE_PAGE_INSET))
            .pb(px(s.pad));
        let mut custom_header_shown = false;
        for (index, row) in settings_view::performance_rows()
            .into_iter()
            .enumerate()
            .filter(|(_, row)| row.advanced == sub.is_advanced())
        {
            if row.key.starts_with("custom.") && !custom_header_shown {
                custom_header_shown = true;
                list = list.child(self.settings_section_header(words::custom_overrides()));
            }
            list = list.child(self.setting_row(Page::Performance, index, row, cx));
        }
        // The Auto mode's status line, under the setting rows: live, read at render.
        let status = self
            .auto_status
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        if !status.is_empty() && !sub.is_advanced() {
            list = list.child(
                div()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.muted))
                    .child(status),
            );
        }
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(hsla(theme.backdrop(c.base)))
            .child(
                div()
                    .flex_none()
                    .px(px(FILE_PAGE_INSET))
                    .pt(px(s.pad_small))
                    .text_size(px(20.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(c.text))
                    .child(sub.label()),
            )
            .child(self.file_header(Page::Performance, cx))
            .child(list)
            .into_any_element()
    }

    fn page_path(&self, page: Page) -> Option<PathBuf> {
        match page {
            Page::General | Page::Models => self.settings_path.clone(),
            Page::Appearance => self.theme_path.clone(),
            Page::Performance => self.hardware_path.clone(),
            Page::Room => match &self.room_page {
                Some(Ok(room)) => Some(room.room.join("room.toml")),
                _ => None,
            },
            Page::Misc => self.misc_read.as_ref()?.path.clone(),
            Page::About => None,
        }
    }

    /// Path, Open in editor, Reload and a status line (saved, changed on disk, or why the file is
    /// not applied).
    pub(super) fn file_header(&self, page: Page, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let path = self.page_path(page);
        let exists = path.as_deref().is_some_and(Path::is_file);
        let shown: SharedString = match (&path, &self.room) {
            (Some(path), _) if page == Page::Misc => path.display().to_string().into(),
            (Some(path), _) => self.short(path).into(),
            (None, Some(room)) if page == Page::Room => self.short(room).into(),
            (None, None) if page == Page::Room => words::no_room_selected().into(),
            (None, _) if page == Page::Misc => SharedString::default(),
            (None, _) => words::no_config_folder_env().into(),
        };
        let (status, color): (Option<String>, _) = match self.view.status.clone() {
            Some(Status::Saved(label)) => (Some(words::saved(label)), c.good),
            Some(Status::Done(done)) => (Some(words::saved(&done)), c.good),
            // A file read again that still fails says so, not only that it was read.
            Some(Status::Reloaded) => match self.file_problem(page) {
                Some(problem) => (Some(problem), c.bad),
                None => (Some(words::read_again().into()), c.faint),
            },
            Some(Status::Problem(problem)) => (Some(problem), c.bad),
            Some(Status::Conflict { .. }) => (Some(words::file_changed_on_disk().into()), c.warn),
            Some(Status::RoomConflict(_)) => {
                (Some(words::room_files_changed_on_disk().into()), c.warn)
            }
            Some(Status::MiscConflict(_) | Status::ModelsConflict(_)) => {
                (Some(words::settings_changed_on_disk().into()), c.warn)
            }
            None => (self.file_problem(page), c.bad),
        };
        let conflict = matches!(
            self.view.status,
            Some(
                Status::Conflict { .. }
                    | Status::RoomConflict(_)
                    | Status::MiscConflict(_)
                    | Status::ModelsConflict(_)
            )
        );
        let note = match page {
            Page::General | Page::Models => self
                .settings_file
                .as_ref()
                .filter(|file| !file.unknown().is_empty())
                .map(|file| words::kept_as_written(&file.unknown().join(", "))),
            _ => None,
        }
        .or_else(|| {
            let missing = !exists
                && match page {
                    Page::Room => false,
                    Page::Misc => {
                        path.is_some()
                            && matches!(
                                self.misc_tab,
                                MiscTab::Budgets
                                    | MiscTab::Routing
                                    | MiscTab::Names
                                    | MiscTab::Debug
                            )
                    }
                    _ => true,
                };
            missing.then(|| words::no_file_yet().to_owned())
        });
        let open_path = path.clone();
        let titled = matches!(
            page,
            Page::General | Page::Models | Page::Appearance | Page::Performance
        );
        let header_pad_y = s.pad_small + s.tiny;
        div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(s.small))
            .px(px(if titled {
                FILE_PAGE_INSET
            } else {
                s.pad + s.small
            }))
            .pt(px(if titled { 8.0 } else { header_pad_y }))
            .pb(px(header_pad_y))
            .border_b_1()
            .border_color(hsla(c.line_soft))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(s.pad_small))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .font(self.fonts.mono.clone())
                            .text_size(px(s.text_small))
                            .text_color(hsla(c.muted))
                            .child(shown),
                    )
                    .when(
                        exists && !(page == Page::Misc && self.misc_tab == MiscTab::Trust),
                        |el| {
                            el.child(
                                button(
                                    &theme,
                                    "settings-open-file",
                                    words::open_in_editor(),
                                    false,
                                )
                                .on_click(cx.listener(
                                    move |_, _, _, cx| {
                                        if let Some(path) = &open_path {
                                            cx.open_with_system(path);
                                        }
                                    },
                                )),
                            )
                        },
                    )
                    .child(
                        button(&theme, "settings-reload", words::reload(), false).on_click(
                            cx.listener(move |this, _, _, cx| this.reload_page(page, cx)),
                        ),
                    ),
            )
            .when_some(status, |el, status| {
                el.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(s.pad_small))
                        .text_size(px(s.text_small))
                        .text_color(hsla(color))
                        .child(status)
                        .when(conflict, |el| {
                            el.child(
                                button(&theme, "settings-conflict-reload", words::reload(), false)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.reload_page(page, cx)
                                    })),
                            )
                            .child(
                                button(&theme, "settings-conflict-keep", words::keep_mine(), true)
                                    .on_click(cx.listener(|this, _, _, cx| this.keep_mine(cx))),
                            )
                        }),
                )
            })
            .when(
                page == Page::Appearance
                    && !matches!(self.view.status, None | Some(Status::Reloaded)),
                |el| {
                    el.when_some(self.file_problem(page), |el, problem| {
                        el.child(
                            div()
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.bad))
                                .child(problem),
                        )
                    })
                },
            )
            .when_some(note, |el, note| {
                el.child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.faint))
                        .child(note),
                )
            })
    }

    /// Why the page's file is not in use, when it is not.
    fn file_problem(&self, page: Page) -> Option<String> {
        match page {
            Page::General | Page::Models => self
                .settings_problem
                .as_ref()
                .map(|problem| words::not_applied(problem)),
            Page::Appearance => self.theme_note.problem().map(Problem::notice),
            Page::Performance => (!self.hardware.warnings.is_empty())
                .then(|| format!("hardware.toml: {}", self.hardware.warnings.join("; "))),
            Page::Room => match &self.room_page {
                Some(Err(problem)) => Some(problem.clone()),
                _ => None,
            },
            Page::Misc => self.misc_read.as_ref()?.data.as_ref().err().cloned(),
            Page::About => None,
        }
    }

    /// The value in use and whether the file sets it.
    fn row_value(&self, page: Page, key: &str) -> (String, bool) {
        match page {
            Page::Appearance if key == THEME_FILE_KEY => {
                let choice = if self.theme_overridden {
                    &self.settings.theme_file
                } else {
                    &self.theme_choice
                };
                (choice.clone(), false)
            }
            Page::General => (
                settings_view::general_value(&self.settings, key),
                self.settings_file
                    .as_ref()
                    .is_some_and(|file| file.explicit(key).is_some()),
            ),
            Page::Performance if key == settings_view::GPU_KEY => (
                settings_view::gpu_value(&self.settings),
                self.settings_file
                    .as_ref()
                    .is_some_and(|file| file.explicit(key).is_some()),
            ),
            Page::Performance => (
                performance_value(&self.hardware, key),
                self.hardware_file
                    .as_ref()
                    .is_some_and(|file| file.get(key).is_some()),
            ),
            _ => (
                settings_view::appearance_value(&self.theme, key),
                self.appearance_file.as_ref().is_some_and(|file| {
                    if key == ICONS_KEY {
                        settings_view::icons_explicit(file)
                    } else {
                        file.get(key).is_some()
                    }
                }),
            ),
        }
    }

    fn setting_row(
        &self,
        page: Page,
        index: usize,
        row: Row,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (value, explicit) = self.row_value(page, row.key);
        let key = row.key;
        let help = if key == THEME_FILE_KEY && self.theme_overridden {
            words::theme_overridden()
        } else {
            row.help
        };
        let text = self.row_text(row.label.into(), None, row.restart, help);
        let tip = wrapped_tip(key.into(), self.theme.clone(), self.fonts.ui.clone(), 360.);
        let text = div()
            .id(ElementId::Name(format!("settings-key-{key}").into()))
            .flex_1()
            .min_w_0()
            .tooltip(tip)
            .child(text);
        let control = self.row_control(page, row, &value, cx);
        let reset = explicit.then(|| {
            let id = ElementId::NamedInteger("settings-reset".into(), index as u64);
            let on_click = cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                this.save_setting(page, key, Change::Reset, false, cx)
            });
            self.reset_link(id).on_click(on_click)
        });
        self.row_frame(index > 0, text, reset, control)
    }

    /// A row's left side: the label with a marker after it, if any, then the help. The setting's
    /// key stays out of the row; callers put it in the row's hover tooltip.
    fn row_text(
        &self,
        label: SharedString,
        marker: Option<gpui::Div>,
        restart: bool,
        help: &'static str,
    ) -> gpui::Div {
        let s = &self.theme.sizes;
        let c = &self.theme.colors;
        div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(
                div()
                    .flex()
                    .items_baseline()
                    .gap(px(s.icon_gap))
                    .child(
                        div()
                            .text_size(px(s.text_label))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(hsla(c.text))
                            .child(label),
                    )
                    .children(marker)
                    .when(restart, |el| {
                        el.child(
                            div()
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.faint))
                                .child(words::applies_after_restart()),
                        )
                    }),
            )
            .when(!help.is_empty(), |el| {
                el.child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.muted))
                        .child(help),
                )
            })
    }

    /// The Reset link of a row that has something to reset.
    fn reset_link(&self, id: ElementId) -> gpui::Stateful<gpui::Div> {
        let s = &self.theme.sizes;
        let c = &self.theme.colors;
        div()
            .id(id)
            .flex_none()
            .cursor_pointer()
            .text_size(px(s.text_small))
            .text_color(hsla(c.accent_2))
            .hover(|style| style.text_color(hsla(c.text)))
            .child(words::reset())
    }

    /// A setting row: its text, the Reset link when there is one, and its control.
    fn row_frame(
        &self,
        divider: bool,
        text: impl IntoElement,
        reset: Option<impl IntoElement>,
        control: AnyElement,
    ) -> AnyElement {
        let c = &self.theme.colors;
        div()
            .flex()
            .items_center()
            .gap(px(16.0))
            .py(px(12.0))
            .when(divider, |el| {
                el.border_t_1().border_color(hsla(c.line_soft))
            })
            .child(text)
            .children(reset)
            .child(div().flex_none().w(px(240.0)).child(control))
            .into_any_element()
    }

    /// The Room page: the room's file header, its profile bar and a row per setting.
    fn room_page_view(&self, sub: SubTab, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let page = div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(hsla(theme.backdrop(theme.colors.base)))
            .child(self.file_header(Page::Room, cx));
        let page = match &self.room_page {
            Some(Ok(room)) if sub == SubTab::ProfileFile => page
                .child(self.room_bar(room, cx))
                .children(self.switch_dialog(room, cx)),
            Some(Ok(room)) => page.child(self.room_rows(room, sub, window, cx)),
            // The header says why.
            Some(Err(_)) => page,
            None if self.room.is_none() => page.child(self.room_picker(cx)),
            None => page.child(later(&theme, words::reading_room())),
        };
        page.into_any_element()
    }

    /// The Room page with no room selected: a chooser over the main window's rooms. Picking one
    /// selects it in the main window and reads its page here.
    fn room_picker(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let mut rows = div().flex().flex_col();
        if self.known.rooms.is_empty() {
            rows = rows.child(
                div()
                    .px(px(s.pad))
                    .py(px(s.tiny))
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.muted))
                    .child(words::room_pick_empty()),
            );
        } else {
            for (index, (folder, name)) in self.known.rooms.iter().enumerate() {
                let folder = folder.clone();
                let id = ElementId::NamedInteger("room-pick".into(), index as u64);
                rows = rows.child(
                    div()
                        .id(id)
                        .flex_none()
                        .px(px(s.pad))
                        .py(px(s.tiny))
                        .rounded(px(theme.radii.row))
                        .text_size(px(s.text_label))
                        .cursor_pointer()
                        .text_color(hsla(c.text))
                        .hover(|style| style.bg(hsla(c.hover)))
                        .child(div().min_w_0().child(name.clone()))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.pick_room(&folder, cx);
                        })),
                );
            }
        }
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .items_center()
            .px(px(s.pad + s.small))
            .py(px(s.pad))
            .child(
                div()
                    .w_full()
                    .max_w(px(520.0))
                    .flex()
                    .flex_col()
                    .gap(px(s.small))
                    .p(px(s.pad))
                    .rounded(px(theme.radii.card))
                    .border_1()
                    .border_color(hsla(c.line_soft))
                    .bg(hsla(c.raised))
                    .child(
                        div()
                            .text_size(px(s.text_label))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(hsla(c.text))
                            .child(words::room_pick_title()),
                    )
                    .when(!self.known.rooms.is_empty(), |el| {
                        el.child(
                            div()
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.muted))
                                .child(words::room_pick_hint()),
                        )
                    })
                    .child(
                        div()
                            .id("room-pick-rows")
                            .max_h(px(280.0))
                            .overflow_y_scroll()
                            .flex()
                            .flex_col()
                            .child(rows),
                    ),
            )
            .into_any_element()
    }

    /// Selects a room picked on the Room page: in the main window, then here.
    fn pick_room(&mut self, folder: &str, cx: &mut Context<Self>) {
        let room = PathBuf::from(folder);
        if let Some(main) = self.main.upgrade() {
            main.update(cx, |app, cx| app.select(room.clone(), cx));
        }
        self.show_room(Some(room), cx);
    }

    /// The Room page's bar: the profile and whether the room differs from it, the profile
    /// dropdown, Reset all and Save as profile.
    fn room_bar(&self, page: &RoomPage, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let card = TopCard::Setting(SettingCard::Fixed(PROFILE_MENU));
        let open = self.dropdown.open() == Some(card);
        let current = match &page.profile {
            Some(name) => name.clone(),
            None => words::no_profile().to_owned(),
        };
        let has_profiles = !page.profiles.is_empty();
        let placeholder = page.profile.is_none();
        let trigger = self
            .menu_trigger("room-profile", current.into(), placeholder, open)
            .on_click(cx.listener(move |this, _, window, cx| {
                this.toggle_dropdown(card, has_profiles, window, cx)
            }));
        let mut profile = div()
            .relative()
            .w(px(s.top_menu_who_width * 1.2))
            .child(trigger);
        if open {
            profile = profile.child(deferred(self.profile_menu(page, cx)).with_priority(1));
        }
        let reset_all = (page.differs() && page.profile.is_some()).then(|| {
            self.action_button(
                "reset-all",
                words::reset_all(),
                false,
                RoomAction::ResetAll,
                cx,
            )
        });
        let saving = self
            .view
            .editing
            .as_ref()
            .is_some_and(|(key, _)| *key == SAVE_AS);
        let save_as = if saving {
            div()
                .w(px(s.top_menu_who_width * 1.2))
                .child(self.row_control(Page::Room, SAVE_AS_ROW, "", cx))
                .into_any_element()
        } else {
            let start = cx.listener(|this, _: &gpui::ClickEvent, window, cx| {
                this.view.editing = Some((SAVE_AS.into(), LineInput::new("")));
                this.settings_input_focus.focus(window, cx);
                cx.notify();
            });
            button(
                &theme,
                "room-save-as",
                words::save_as_profile_ellipsis(),
                false,
            )
            .on_click(start)
            .into_any_element()
        };
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(s.pad_small))
            .px(px(s.pad + s.small))
            .py(px(s.pad_small))
            .border_b_1()
            .border_color(hsla(c.line_soft))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(s.text_label))
                    .text_color(hsla(c.muted))
                    .child(page.label.clone()),
            )
            .child(profile)
            .children(reset_all)
            .child(save_as)
            .into_any_element()
    }

    /// The profile dropdown's list, including the reason each invalid profile cannot be used.
    fn profile_menu(&self, page: &RoomPage, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        menu_card(&self.theme, "room-profile-menu")
            .children(page.profiles.iter().enumerate().map(|(index, profile)| {
                let chosen = profile.valid && page.profile.as_ref() == Some(&profile.name);
                let name = if profile.valid {
                    profile.name.clone()
                } else {
                    words::profile_invalid(&profile.name)
                };
                let picked = profile.clone();
                let id = ElementId::NamedInteger("room-profile".into(), index as u64);
                div()
                    .id(id)
                    .flex_none()
                    .px(px(s.pad))
                    .py(px(s.tiny))
                    .text_size(px(s.text_label))
                    .cursor_pointer()
                    .when(chosen, |el| el.font_weight(FontWeight::SEMIBOLD))
                    .when(!profile.valid, |el| el.text_color(hsla(c.muted)))
                    .hover(|style| style.bg(hsla(c.hover)))
                    .child(div().child(name))
                    .when_some(profile.reason.clone(), |el, reason| {
                        el.child(div().text_size(px(s.text_small)).child(reason))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.view.pick_profile(&picked, chosen);
                        this.close_dropdown(cx);
                    }))
            }))
            .into_any_element()
    }

    /// Asks how to move the room to the profile picked in the dropdown.
    fn switch_dialog(&self, page: &RoomPage, cx: &mut Context<Self>) -> Option<AnyElement> {
        let name = self.view.switch_to.clone()?;
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let question = match &page.profile {
            Some(current) => words::switch_move_profile(current, &name),
            None => words::switch_put_profile(&name),
        };
        let keep = RoomAction::Keep(name.clone());
        let keep = self.action_button("switch-keep", words::keep_room_values(), false, keep, cx);
        let apply_label = words::apply_profile(&name);
        let apply = RoomAction::Apply(name);
        let apply = self.action_button("switch-apply", apply_label, true, apply, cx);
        let on_cancel = cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
            this.view.switch_to = None;
            cx.notify();
        });
        let cancel = button(&theme, "switch-cancel", words::cancel(), false).on_click(on_cancel);
        Some(
            div()
                .flex_none()
                .flex()
                .flex_col()
                .gap(px(s.pad_small))
                .mx(px(s.pad + s.small))
                .mt(px(s.pad_small))
                .p(px(s.pad))
                .rounded(px(theme.radii.card))
                .border_1()
                .border_color(hsla(c.accent))
                .bg(hsla(c.raised))
                .child(div().text_size(px(s.text_label)).child(question))
                .child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.muted))
                        .child(words::switch_help()),
                )
                .child(
                    div()
                        .flex()
                        .gap(px(s.pad_small))
                        .child(keep)
                        .child(apply)
                        .child(cancel),
                )
                .into_any_element(),
        )
    }

    /// A button that runs a Room page change.
    fn action_button(
        &self,
        id: &'static str,
        label: impl Into<SharedString>,
        primary: bool,
        action: RoomAction,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let on_click = cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
            this.run_room_action(action.clone(), false, cx)
        });
        button(&self.theme, id, label, primary).on_click(on_click)
    }

    /// One row per setting of core's field list, then the room's other settings
    /// (`limits.ACCOUNT.*`, `roles.ROLE.*`...), which are shown here and edited in the file.
    /// Room > Advanced groups them into collapsible sections with a live filter box.
    fn room_rows(
        &self,
        page: &RoomPage,
        sub: SubTab,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        if !sub.is_advanced() {
            let rows: Vec<AnyElement> = page
                .shown_rows()
                .filter(|(_, row)| !fields::is_advanced(&row.key))
                .enumerate()
                .map(|(pos, (index, row))| self.room_setting_row(page, index, pos > 0, row, cx))
                .collect();
            return div()
                .id("settings-rows-Room")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .px(px(s.pad + s.small))
                .pb(px(s.pad))
                .children(rows)
                .into_any_element();
        }

        let query = self.room_filter.text();
        let filtering = !query.trim().is_empty();
        let sections = settings_view::group_room_advanced(page, &query);
        let focused = self.room_filter_focus.is_focused(window);
        let (before, after) = self.room_filter.split();

        let filter_box = div()
            .id("room-advanced-filter")
            .flex_1()
            .min_w_0()
            .h(px(s.button + s.small))
            .px(px(s.pad_small))
            .flex()
            .items_center()
            .gap(px(s.tiny))
            .rounded(px(theme.radii.button))
            .border_1()
            .border_color(hsla(if focused { c.accent } else { c.line }))
            .cursor_text()
            .overflow_hidden()
            .whitespace_nowrap()
            .text_size(px(s.text_label))
            .track_focus(&self.room_filter_focus)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.room_filter_focus.focus(window, cx);
                    cx.notify();
                }),
            )
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                let keystroke = &event.keystroke;
                let typed = line_input::typed(
                    keystroke.key_char.as_deref(),
                    keystroke.modifiers.control,
                    keystroke.modifiers.platform,
                );
                match this.room_filter.key(&keystroke.key, typed) {
                    Outcome::Edited => {}
                    Outcome::Cancel => {
                        this.room_filter = LineInput::new("");
                    }
                    Outcome::Submit => {}
                }
                cx.stop_propagation();
                cx.notify();
            }))
            .map(|el| {
                if focused {
                    el.child(before)
                        .child(div().w(px(1.)).h(px(s.text_label)).bg(hsla(c.accent_2)))
                        .child(after)
                        .child(div().flex_1())
                } else if query.is_empty() {
                    el.child(
                        div()
                            .flex_1()
                            .text_color(hsla(c.faint))
                            .child(words::filter_placeholder()),
                    )
                } else {
                    el.child(
                        div()
                            .flex_1()
                            .overflow_hidden()
                            .text_ellipsis()
                            .text_color(hsla(c.text))
                            .child(query.clone()),
                    )
                }
            })
            .when(!query.is_empty(), |el| {
                el.child(
                    div()
                        .id("room-advanced-filter-clear")
                        .flex_none()
                        .px(px(s.tiny))
                        .cursor_pointer()
                        .text_color(hsla(c.muted))
                        .hover(|style| style.text_color(hsla(c.text)))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.room_filter = LineInput::new("");
                            cx.notify();
                        }))
                        .child("×"),
                )
            });

        let section_ids: Vec<String> = sections.iter().map(|section| section.id.clone()).collect();
        let all_open = !section_ids.is_empty()
            && section_ids
                .iter()
                .all(|id| self.room_advanced_expanded.contains(id));
        let any_open = section_ids
            .iter()
            .any(|id| self.room_advanced_expanded.contains(id));

        let toolbar = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(s.small))
            .px(px(s.pad + s.small))
            .py(px(s.pad_small))
            .border_b_1()
            .border_color(hsla(c.line_soft))
            .child(filter_box)
            .when(!filtering && !section_ids.is_empty(), |el| {
                let ids = section_ids.clone();
                let expand_btn = button(
                    &theme,
                    "room-adv-expand-all",
                    settings_models::text::expand_all(),
                    false,
                )
                .when(all_open, |el| el.opacity(0.5).cursor_default())
                .when(!all_open, |el| {
                    el.on_click(cx.listener(move |this, _, _, cx| {
                        for id in &ids {
                            this.room_advanced_expanded.insert(id.clone());
                        }
                        cx.notify();
                    }))
                });
                let collapse_btn = button(
                    &theme,
                    "room-adv-collapse-all",
                    settings_models::text::collapse_all(),
                    false,
                )
                .when(!any_open, |el| el.opacity(0.5).cursor_default())
                .when(any_open, |el| {
                    el.on_click(cx.listener(|this, _, _, cx| {
                        this.room_advanced_expanded.clear();
                        cx.notify();
                    }))
                });
                el.child(expand_btn).child(collapse_btn)
            });

        let mut list = div()
            .id("settings-rows-Room")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px(px(s.pad + s.small))
            .py(px(s.pad_small))
            .flex()
            .flex_col()
            .gap(px(s.small));

        if sections.is_empty() && filtering {
            list = list.child(
                div()
                    .text_size(px(s.text_label))
                    .text_color(hsla(c.muted))
                    .child(words::filter_no_match()),
            );
        }

        for (sec_index, section) in sections.iter().enumerate() {
            let expanded = filtering || self.room_advanced_expanded.contains(&section.id);
            let sec_id = section.id.clone();
            let header = div()
                .id(ElementId::NamedInteger(
                    "room-adv-section".into(),
                    sec_index as u64,
                ))
                .flex()
                .items_center()
                .gap(px(s.icon_gap))
                .py(px(s.tiny))
                .cursor_pointer()
                .hover(|style| style.text_color(hsla(c.accent_2)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if !this.room_advanced_expanded.remove(&sec_id) {
                        this.room_advanced_expanded.insert(sec_id.clone());
                    }
                    cx.notify();
                }))
                .child(
                    div()
                        .flex_none()
                        .text_color(hsla(c.muted))
                        .child(if expanded { "▾" } else { "▸" }),
                )
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .text_size(px(s.text_label))
                        .text_color(hsla(c.text))
                        .child(format!("{} ({})", section.label, section.rows.len())),
                )
                .when(section.custom_count > 0, |el| {
                    el.child(
                        div()
                            .text_size(px(s.text_small))
                            .text_color(hsla(c.warn))
                            .child(words::routing_custom_count(section.custom_count)),
                    )
                });
            let mut card = div()
                .flex()
                .flex_col()
                .px(px(s.pad_small))
                .py(px(s.tiny))
                .rounded(px(theme.radii.card))
                .border_1()
                .border_color(hsla(c.line_soft))
                .bg(hsla(c.raised.alpha(0.35)))
                .child(header);
            if expanded {
                let mut body = div()
                    .flex()
                    .flex_col()
                    .pl(px(s.pad))
                    .pt(px(s.tiny))
                    .border_t_1()
                    .border_color(hsla(c.line_soft));
                for (pos, (index, row)) in section.rows.iter().enumerate() {
                    body = body.child(self.room_setting_row(page, *index, pos > 0, row, cx));
                }
                card = card.child(body);
            }
            list = list.child(card);
        }

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(toolbar)
            .child(list)
            .into_any_element()
    }

    /// One room setting: its label with `(custom)` after it, a hover with the
    /// profile's value and the last logged change, a Reset when it differs from the profile, and
    /// its control.
    fn room_setting_row(
        &self,
        page: &RoomPage,
        index: usize,
        divider: bool,
        setting: &RoomFieldValue,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let row = setting.field.map(room_row);
        let shown = room_value(setting.value.as_ref());
        let differs = marker(setting).is_some();
        let tag = marker(setting).map(|text| {
            div()
                .text_size(px(s.text_small))
                .text_color(hsla(c.warn))
                .child(text)
        });
        let (label, help, restart) = match row {
            Some(row) => (SharedString::from(row.label), row.help, row.restart),
            None => (SharedString::from(setting.key.clone()), "", false),
        };
        let mut hover = format!(
            "{}\n{}",
            setting.key,
            match (&page.profile, &setting.profile_default) {
                (None, _) => words::no_profile_to_compare().to_owned(),
                (Some(name), None) => words::profile_does_not_set(name),
                (Some(name), Some(value)) => match room_value(Some(value)) {
                    text if text.is_empty() => words::profile_empty(name),
                    text => words::profile_value(name, &text),
                },
            }
        );
        if let Some(change) = page.last_change.get(&setting.key) {
            hover = format!("{hover}\n{}", words::last_change(change));
        }
        let key = setting.key.clone();
        let id = ElementId::NamedInteger("room-setting".into(), index as u64);
        let tip = wrapped_tip(hover.into(), theme.clone(), self.fonts.ui.clone(), 360.);
        let text = self.row_text(label, tag, restart, help);
        let text = div().id(id).flex_1().min_w_0().tooltip(tip).child(text);
        let reset = (differs && page.profile.is_some()).then(|| {
            let id = ElementId::NamedInteger("room-reset".into(), index as u64);
            let on_click = cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                this.run_room_action(RoomAction::Reset(key.clone()), false, cx)
            });
            self.reset_link(id).on_click(on_click)
        });
        let control = match row {
            Some(row) => self.row_control(Page::Room, row, &shown, cx),
            None => div()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .font(self.fonts.mono.clone())
                .text_size(px(s.text_label))
                .text_color(hsla(c.muted))
                .child(shown)
                .into_any_element(),
        };
        self.row_frame(divider, text, reset, control)
    }

    fn row_control(&self, page: Page, row: Row, value: &str, cx: &mut Context<Self>) -> AnyElement {
        self.control(ControlKey::Fixed(page, row.key), row, value, cx)
    }

    fn control(
        &self,
        target: ControlKey,
        row: Row,
        value: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        let key = target.key();
        // The typed controls: a row whose kind has one is drawn by it. Budget cap and ask are
        // saved as a pair, so they keep the text field.
        let paired = matches!(target, ControlKey::Misc(..)) && self.misc_tab == MiscTab::Budgets;
        if let ControlKey::Fixed(page, name) = &target
            && let Some(choices) = self.chooser_choices(*page, name)
        {
            return self.dropdown_row(&target, row, value, choices, cx);
        }
        if !paired {
            match settings_view::row_control(&row) {
                Control::Switch => return self.switch_row(&target, value, cx),
                Control::DropdownOther | Control::Dropdown => {
                    let mut choices = settings_view::row_choices(&row);
                    if row.kind == RowKind::ThemeFile {
                        choices.extend(
                            self.theme_files
                                .iter()
                                .map(|name| Choice::new(name, theme::file_label(name), true)),
                        );
                    }
                    return self.dropdown_row(&target, row, value, choices, cx);
                }
                Control::Checkboxes => return self.checkbox_row(&target, row, value, cx),
                Control::OrderedList => return self.ordered_row(&target, row, value, cx),
                Control::Number { .. } if settings_view::number_state(&row, value).is_some() => {
                    return self.number_row(&target, row, value, cx);
                }
                _ => {}
            }
        }
        match row.kind {
            RowKind::Toggle => {
                let on = value == "true";
                toggle(&theme, SharedString::from(format!("toggle-{key}")), on)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.save_control(&target, Value::Bool(!on), cx)
                    }))
                    .into_any_element()
            }
            RowKind::Choice(options) => {
                // An unset icon style shows the icon job's default.
                let shown = if value.is_empty() {
                    words::default()
                } else {
                    value
                };
                self.choice_control(
                    &target,
                    shown,
                    value,
                    options.iter().map(|&word| (word, word)),
                    cx,
                )
            }
            RowKind::ThemeFile => {
                let shown = if value.is_empty() {
                    DEFAULT_THEME_LABEL
                } else {
                    theme::file_label(value)
                };
                let choices = std::iter::once((DEFAULT_THEME_LABEL, "")).chain(
                    self.theme_files
                        .iter()
                        .map(|name| (theme::file_label(name), name.as_str())),
                );
                self.choice_control(&target, shown, value, choices, cx)
            }
            RowKind::Whole | RowKind::Decimal | RowKind::Text | RowKind::List => {
                self.text_field(&target, row, value, value, cx)
            }
        }
    }

    /// The plain text field a row keeps when its kind has no typed control (and the add box of
    /// an ordered list). `shown` is the text when not editing; `seed` starts the input on click.
    fn text_field(
        &self,
        target: &ControlKey,
        row: Row,
        shown: &str,
        seed: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let key = target.key();
        let editing = self
            .view
            .editing
            .as_ref()
            .filter(|(editing, _)| editing == key)
            .map(|(_, input)| input.split());
        let unit = row.unit;
        let shown = shown.to_owned();
        let seed = seed.to_owned();
        let input_key = key.to_owned();
        let target = target.clone();
        div()
            .id(SharedString::from(format!("input-{key}")))
            .h(px(s.button + s.small))
            .px(px(s.pad_small))
            .flex()
            .items_center()
            .gap(px(s.tiny))
            .rounded(px(theme.radii.button))
            .border_1()
            .border_color(hsla(if editing.is_some() { c.accent } else { c.line }))
            .cursor_text()
            .overflow_hidden()
            .whitespace_nowrap()
            .text_size(px(s.text_label))
            .font(self.fonts.mono.clone())
            .map(|el| match &editing {
                Some((before, after)) => el
                    .child(before.clone())
                    .child(div().w(px(1.)).h(px(s.text_label)).bg(hsla(c.accent_2)))
                    .child(after.clone())
                    .child(div().flex_1()),
                None => el.child(
                    div()
                        .flex_1()
                        .overflow_hidden()
                        .text_ellipsis()
                        .text_color(hsla(if shown.is_empty() { c.faint } else { c.text }))
                        .child(if shown.is_empty() {
                            words::empty().to_owned()
                        } else {
                            shown.clone()
                        }),
                ),
            })
            .when(!unit.is_empty(), |el| {
                el.child(
                    div()
                        .flex_none()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.faint))
                        .child(unit),
                )
            })
            .when(editing.is_some(), |el| {
                el.track_focus(&self.settings_input_focus)
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    if this
                        .view
                        .editing
                        .as_ref()
                        .is_none_or(|(editing, _)| *editing != input_key)
                    {
                        this.view.editing = Some((input_key.clone(), LineInput::new(&seed)));
                    }
                    this.settings_input_focus.focus(window, cx);
                    cx.notify();
                }),
            )
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                this.settings_input_key(&target, row, event, cx)
            }))
            .into_any_element()
    }

    /// The value a row shows now, for controls that rebuild their state at save time.
    fn control_value(&self, target: &ControlKey) -> String {
        match target {
            ControlKey::Fixed(Page::Room, key) => self
                .room_page
                .as_ref()
                .and_then(|page| page.as_ref().ok())
                .and_then(|page| page.rows.iter().find(|setting| setting.key == *key))
                .map_or_else(String::new, |setting| room_value(setting.value.as_ref())),
            ControlKey::Fixed(page, key) => self.row_value(*page, key).0,
            ControlKey::Misc(key, _) => self
                .misc_read
                .as_ref()
                .and_then(|read| match &read.data {
                    Ok(MiscData::Editable(page)) => page
                        .groups
                        .iter()
                        .flat_map(|group| &group.rows)
                        .find(|row| row.key == *key)
                        .map(|row| row.value.clone()),
                    _ => None,
                })
                .unwrap_or_default(),
        }
    }

    /// A boolean row: the switch writes the same `true`/`false` text the toggle did.
    fn switch_row(&self, target: &ControlKey, value: &str, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let on = value == "true";
        let entity = cx.entity().downgrade();
        let target = target.clone();
        settings_controls::switch_control(
            &theme,
            SharedString::from(format!("switch-{}", target.key())),
            on,
            move |SwitchEvent::Toggled, _, cx| {
                let _ = entity.update(cx, |this, cx| {
                    this.save_control(&target, Value::Bool(!on), cx);
                });
            },
        )
        .into_any_element()
    }

    /// The choices roomia knows for a text setting, when it has a chooser.
    fn chooser_choices(&self, page: Page, key: &str) -> Option<Vec<Choice>> {
        let agent = settings_view::model_agent_key(key)
            .map(|agent| self.control_value(&ControlKey::Fixed(page, agent)))
            .unwrap_or_default();
        let app_leader = if page == Page::Room {
            self.settings.posture.leader.as_str()
        } else {
            ""
        };
        if page == Page::Room && key == "leader.view" {
            return Some(settings_view::room_leader_view_choices());
        }
        settings_view::chooser(&self.known, key, &agent, app_leader)
    }

    /// A row with choices (fixed words, the theme file, or what roomia knows): the dropdown with
    /// an Other entry. Other's text types and saves like the row's plain text field.
    fn dropdown_row(
        &self,
        target: &ControlKey,
        row: Row,
        value: &str,
        choices: Vec<Choice>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        let key = target.key().to_owned();
        let choices = settings_view::with_unset(&row, value, choices);
        let mut state = DropdownOtherState::new(value, &choices);
        let editing = self
            .view
            .editing
            .as_ref()
            .is_some_and(|(editing, _)| *editing == key);
        if editing {
            // Other picked with its text open: show the typed text in the box.
            state.choose_other();
            if let Some((_, input)) = &self.view.editing {
                state.edit_text(&input.text());
            }
        }
        let open = self.dropdown.open() == Some(target.card());
        let card = target.card();
        let entity = cx.entity().downgrade();
        let typed_target = target.clone();
        let target = target.clone();
        let saved = value.to_owned();
        let event_key = key.clone();
        let on_event = move |event: DropdownEvent, window: &mut Window, cx: &mut gpui::App| {
            // What Other's box shows for the saved value, for when its text opens.
            let other_text = || {
                let mut probe = DropdownOtherState::new(&saved, &choices);
                probe.choose_other();
                probe.value().to_owned()
            };
            match event {
                DropdownEvent::ToggleMenu => {
                    let _ =
                        entity.update(cx, |this, cx| this.toggle_dropdown(card, true, window, cx));
                }
                DropdownEvent::Picked(picked) => {
                    let _ = entity.update(cx, |this, cx| {
                        this.close_dropdown(cx);
                        if this
                            .view
                            .editing
                            .as_ref()
                            .is_some_and(|(editing, _)| *editing == event_key)
                        {
                            this.view.editing = None;
                        }
                        this.save_control(&target, Value::Text(picked), cx);
                    });
                }
                DropdownEvent::PickedOther | DropdownEvent::FocusText => {
                    let _ = entity.update(cx, |this, cx| {
                        this.close_dropdown(cx);
                        if this
                            .view
                            .editing
                            .as_ref()
                            .is_none_or(|(editing, _)| *editing != event_key)
                        {
                            this.view.editing =
                                Some((event_key.clone(), LineInput::new(&other_text())));
                        }
                        this.settings_input_focus.focus(window, cx);
                        cx.notify();
                    });
                }
            }
        };
        let dropdown =
            settings_controls::dropdown_other(&theme, &key, &state, open, editing, on_event);
        div()
            .id(SharedString::from(format!("dropdown-{key}")))
            .when(editing, |el| el.track_focus(&self.settings_input_focus))
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                this.settings_input_key(&typed_target, row, event, cx)
            }))
            .child(dropdown)
            .into_any_element()
    }

    /// A list row with a closed set of values: one checkbox per choice, unknown saved values kept
    /// as extra rows. Toggling saves the whole list at once.
    fn checkbox_row(
        &self,
        target: &ControlKey,
        row: Row,
        value: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        let key = target.key().to_owned();
        let choices = settings_view::row_choices(&row);
        let state = CheckboxState::new(&settings_view::list_items(value), &choices);
        let expanded = self.view.expanded.get(&key).copied().unwrap_or(true);
        let entity = cx.entity().downgrade();
        let on_header = {
            let entity = entity.clone();
            let key = key.clone();
            move |GroupEvent::Toggled, _: &mut Window, cx: &mut gpui::App| {
                let _ = entity.update(cx, |this, cx| {
                    let open = this.view.expanded.entry(key.clone()).or_insert(true);
                    *open = !*open;
                    cx.notify();
                });
            }
        };
        let on_event = {
            let entity = entity.clone();
            let target = target.clone();
            move |event: CheckboxEvent, _: &mut Window, cx: &mut gpui::App| {
                let CheckboxEvent::Toggled(index) = event;
                let _ = entity.update(cx, |this, cx| {
                    let value = this.control_value(&target);
                    let mut state =
                        CheckboxState::new(&settings_view::list_items(&value), &choices);
                    let Some(value) = state.rows().get(index).map(|row| row.value.clone()) else {
                        return;
                    };
                    state.toggle(&value);
                    this.save_control(&target, Value::List(state.values()), cx);
                });
            }
        };
        settings_controls::checkbox_group(
            &theme, &key, row.label, &state, expanded, on_header, on_event,
        )
        .into_any_element()
    }

    /// A free list row: the items in order, each removable and movable; the text field under it
    /// adds one item on Enter.
    fn ordered_row(
        &self,
        target: &ControlKey,
        row: Row,
        value: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        let key = target.key().to_owned();
        let state = OrderedListState::new(&settings_view::list_items(value));
        let entity = cx.entity().downgrade();
        let event_target = target.clone();
        let on_event = move |event: OrderedListEvent, _: &mut Window, cx: &mut gpui::App| {
            let _ = entity.update(cx, |this, cx| {
                let value = this.control_value(&event_target);
                let mut state = OrderedListState::new(&settings_view::list_items(&value));
                match event {
                    OrderedListEvent::MovedUp(index) => state.move_up(index),
                    OrderedListEvent::MovedDown(index) => state.move_down(index),
                    OrderedListEvent::Removed(index) => state.remove(index),
                    OrderedListEvent::Focused(_) => return,
                }
                this.save_control(&event_target, Value::List(state.items().to_vec()), cx);
            });
        };
        let list = settings_controls::ordered_list(&theme, &key, &state, None, on_event);
        let add = self.text_field(target, row, "", "", cx);
        div()
            .flex()
            .flex_col()
            .gap(px(theme.sizes.tiny))
            .child(list)
            .child(add)
            .into_any_element()
    }

    /// A size or duration row: the number field with its unit; the text box inside edits the
    /// shown number and Enter saves it, like the plain field did.
    fn number_row(
        &self,
        target: &ControlKey,
        row: Row,
        value: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        let key = target.key().to_owned();
        let Some(state) = settings_view::number_state(&row, value) else {
            return self.text_field(target, row, value, value, cx);
        };
        let editing = self
            .view
            .editing
            .as_ref()
            .is_some_and(|(editing, _)| *editing == key);
        let can_decrement = number_step(&state, false).is_some();
        let can_increment = number_step(&state, true).is_some();
        let seed = state.display_value().to_string();
        let entity = cx.entity().downgrade();
        let event_key = key.clone();
        let event_target = target.clone();
        let target = target.clone();
        let on_event =
            move |event: NumberEvent, window: &mut Window, cx: &mut gpui::App| match event {
                NumberEvent::Decrement | NumberEvent::Increment => {
                    let up = matches!(event, NumberEvent::Increment);
                    let _ = entity.update(cx, |this, cx| {
                        let value = this.control_value(&event_target);
                        if let Some(state) = settings_view::number_state(&row, &value)
                            && let Some(stored) = number_step(&state, up)
                        {
                            this.save_control(&event_target, Value::Whole(stored), cx);
                        }
                    });
                }
                NumberEvent::FocusText => {
                    let _ = entity.update(cx, |this, cx| {
                        if this
                            .view
                            .editing
                            .as_ref()
                            .is_none_or(|(editing, _)| *editing != event_key)
                        {
                            this.view.editing = Some((event_key.clone(), LineInput::new(&seed)));
                        }
                        this.settings_input_focus.focus(window, cx);
                        cx.notify();
                    });
                }
            };
        let field = settings_controls::number_field(
            &theme,
            &key,
            &state,
            editing,
            can_decrement,
            can_increment,
            on_event,
        );
        div()
            .id(SharedString::from(format!("number-{key}")))
            .when(editing, |el| el.track_focus(&self.settings_input_focus))
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                this.settings_input_key(&target, row, event, cx)
            }))
            .child(field)
            .into_any_element()
    }

    /// A dropdown's button: the value shown, faint when it is a placeholder, and an arrow.
    fn menu_trigger(
        &self,
        id: impl Into<ElementId>,
        text: SharedString,
        placeholder: bool,
        open: bool,
    ) -> gpui::Stateful<gpui::Div> {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        div()
            .id(id)
            .h(px(s.button + s.small))
            .px(px(s.pad_small))
            .flex()
            .items_center()
            .gap(px(s.tiny))
            .rounded(px(theme.radii.button))
            .border_1()
            .border_color(hsla(if open { c.accent } else { c.line }))
            .cursor_pointer()
            .hover(|style| style.bg(hsla(c.hover)))
            .text_size(px(s.text_label))
            .child(
                div()
                    .flex_1()
                    .when(placeholder, |el| el.text_color(hsla(c.faint)))
                    .child(text),
            )
            .child(
                div()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(if open { "▴" } else { "▾" }),
            )
    }

    fn choice_control<'a>(
        &self,
        target: &ControlKey,
        shown: &str,
        current: &str,
        choices: impl Iterator<Item = (&'a str, &'a str)>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let key = target.key();
        let card = target.card();
        let open = self.dropdown.open() == Some(card);
        let id = SharedString::from(format!("choice-{key}"));
        let trigger = self
            .menu_trigger(
                id,
                shown.to_owned().into(),
                matches!(shown, "default" | "no default") && current.is_empty(),
                open,
            )
            .on_click(
                cx.listener(move |this, _, window, cx| {
                    this.toggle_dropdown(card, true, window, cx)
                }),
            );
        div()
            .relative()
            .child(trigger)
            .when(open, |control| {
                control.child(
                    deferred(self.choice_menu(target, choices, current, cx)).with_priority(1),
                )
            })
            .into_any_element()
    }

    fn choice_menu<'a>(
        &self,
        target: &ControlKey,
        choices: impl Iterator<Item = (&'a str, &'a str)>,
        current: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let key = target.key();
        menu_card(
            &self.theme,
            SharedString::from(format!("choice-menu-{key}")),
        )
        .children(choices.enumerate().map(|(index, (label, value))| {
            let chosen = value == current;
            let value = value.to_owned();
            let target = target.clone();
            div()
                .id(ElementId::NamedInteger(
                    SharedString::from(format!("choice-{key}")),
                    index as u64,
                ))
                .px(px(s.pad))
                .py(px(s.tiny))
                .text_size(px(s.text_label))
                .cursor_pointer()
                .when(chosen, |el| el.font_weight(FontWeight::SEMIBOLD))
                .hover(|style| style.bg(hsla(c.hover)))
                .child(label.to_owned())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.close_dropdown(cx);
                    if !chosen {
                        this.save_control(&target, Value::Text(value.clone()), cx);
                    }
                }))
        }))
        .into_any_element()
    }

    fn settings_input_key(
        &mut self,
        target: &ControlKey,
        row: Row,
        event: &KeyDownEvent,
        cx: &mut Context<Self>,
    ) {
        let Some((key, input)) = &mut self.view.editing else {
            return;
        };
        if key.as_str() != target.key() {
            return;
        }
        let keystroke = &event.keystroke;
        let typed = line_input::typed(
            keystroke.key_char.as_deref(),
            keystroke.modifiers.control,
            keystroke.modifiers.platform,
        );
        match input.key(&keystroke.key, typed) {
            Outcome::Edited => {}
            Outcome::Cancel => self.view.editing = None,
            Outcome::Submit => {
                let Some(text) = self.view.submit() else {
                    // Another save is running; the text stays in the open input for a retry.
                    cx.stop_propagation();
                    cx.notify();
                    return;
                };
                if target.key() == SAVE_AS {
                    let name = text.trim().to_owned();
                    if !name.is_empty() {
                        self.run_room_action(RoomAction::SaveAs(name), false, cx);
                    }
                } else if let ControlKey::Misc(key, _) = target
                    && self.misc_tab == MiscTab::Budgets
                {
                    // Cap and ask are saved as a pair with the window's Save button.
                    self.draft_budget_field(key, text.trim().to_owned());
                } else if settings_view::row_control(&row) == Control::OrderedList {
                    // One new item for an ordered list; a blank or repeated one changes nothing.
                    let value = self.control_value(target);
                    let mut state = OrderedListState::new(&settings_view::list_items(&value));
                    let before = state.items().to_vec();
                    state.push(&text);
                    if state.items() != before.as_slice() {
                        self.save_control(target, Value::List(state.items().to_vec()), cx);
                    }
                } else if let Some(mut state) =
                    settings_view::number_state(&row, &self.control_value(target))
                {
                    match state.parse(&text) {
                        Ok(stored) => self.save_control(target, Value::Whole(stored), cx),
                        Err(problem) => {
                            let key = target.key();
                            self.view.status = Some(Status::Problem(format!("{key}: {problem}")));
                        }
                    }
                } else if let ControlKey::Misc(key, _) = target {
                    match MiscAction::from_text(self.misc_tab, key, row, &text) {
                        Ok(action) => self.run_misc_action(action, false, cx),
                        Err(problem) => {
                            self.misc_error = Some((key.clone(), format!("{problem:#}")))
                        }
                    }
                } else {
                    match Value::parse(row.kind, &text) {
                        Ok(value) => self.save_control(target, value, cx),
                        Err(problem) => {
                            let key = target.key();
                            self.view.status = Some(Status::Problem(format!("{key}: {problem}")));
                        }
                    }
                }
            }
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn save_control(&mut self, target: &ControlKey, value: Value, cx: &mut Context<Self>) {
        // An empty text is the default: the key goes. The Room page's change does that itself.
        let empty = matches!(&value, Value::Text(text) if text.is_empty());
        match target {
            ControlKey::Fixed(page, key) => {
                let change = if empty && *page != Page::Room {
                    Change::Reset
                } else {
                    Change::Set(value)
                };
                self.save_setting(*page, key, change, false, cx);
            }
            ControlKey::Misc(key, _) => self.run_misc_action(
                MiscAction {
                    key: key.clone(),
                    value: (!empty).then(|| value.to_toml_value()),
                },
                false,
                cx,
            ),
        }
    }

    /// Saves one change off the UI thread. `keep_mine` reads the file again first, so the change
    /// lands on top of an edit made on disk.
    fn save_setting(
        &mut self,
        page: Page,
        key: &'static str,
        change: Change,
        keep_mine: bool,
        cx: &mut Context<Self>,
    ) {
        if self.view.busy {
            return;
        }
        let label = settings_view::find_row(page, key).map_or(key, |row| row.label);
        // Both `theme_file` and `render.gpu` are settings.json keys shown on another page, so
        // their saves go through the General page's settings.json path.
        let source = if key == THEME_FILE_KEY || key == settings_view::GPU_KEY {
            Page::General
        } else {
            page
        };
        let edit_path = self.theme_path.clone();
        let task = match source {
            Page::General => {
                let file = match (&self.settings_file, &self.settings_path) {
                    (Some(file), _) if !keep_mine => Ok(file.clone()),
                    (_, Some(path)) => Err(path.clone()),
                    _ => {
                        self.view.status =
                            Some(Status::Problem(words::no_config_folder_settings().into()));
                        cx.notify();
                        return;
                    }
                };
                let change = change.clone();
                cx.background_executor().spawn(async move {
                    let file = match file {
                        Ok(file) => Ok(file),
                        Err(path) => SettingsFile::load(&path)
                            .map_err(|error| SaveError::Invalid(format!("{error:#}"))),
                    };
                    Saved::General(file.and_then(|mut file| {
                        match change {
                            Change::Set(value) => file.set(key, value.to_json()),
                            Change::Reset => file.unset(key),
                        }
                        .map(|()| file)
                    }))
                })
            }
            Page::Appearance => {
                if !self.theme_overridden && self.theme_choice != self.settings.theme_file {
                    return;
                }
                let Some(path) = self.theme_path.clone() else {
                    self.view.status =
                        Some(Status::Problem(words::no_config_folder_theme().into()));
                    cx.notify();
                    return;
                };
                let file = self.appearance_file.clone().filter(|_| !keep_mine);
                let change = change.clone();
                cx.background_executor().spawn(async move {
                    let file = match file {
                        Some(file) => Ok(file),
                        None => TomlFile::load(&path)
                            .map_err(|error| SaveError::Invalid(format!("{error:#}"))),
                    };
                    let check = |text: &str| Theme::parse(text).map(drop);
                    Saved::Appearance(file.and_then(|mut file| {
                        match (key, change) {
                            // The Agent icons row is the same style on every agent's key.
                            (ICONS_KEY, Change::Set(Value::Text(style))) => {
                                settings_view::write_icons(&mut file, Some(&style), check)
                            }
                            (ICONS_KEY, Change::Set(_)) => {
                                Err(SaveError::Invalid(words::agent_icons_invalid().to_owned()))
                            }
                            (ICONS_KEY, Change::Reset) => {
                                settings_view::write_icons(&mut file, None, check)
                            }
                            (_, Change::Set(value)) => file.set(key, value.to_toml(), check),
                            (_, Change::Reset) => file.unset(key, check),
                        }
                        .map(|()| file)
                    }))
                })
            }
            Page::Performance => {
                let Some(path) = self.hardware_path.clone() else {
                    self.view.status =
                        Some(Status::Problem(words::no_config_folder_hardware().into()));
                    cx.notify();
                    return;
                };
                let file = self.hardware_file.clone().filter(|_| !keep_mine);
                let change = change.clone();
                cx.background_executor().spawn(async move {
                    let file = match file {
                        Some(file) => Ok(file),
                        None => TomlFile::load(&path)
                            .map_err(|error| SaveError::Invalid(format!("{error:#}"))),
                    };
                    let check = roomia_core::settings::check_hardware_text;
                    Saved::Performance(file.and_then(|mut file| {
                        match change {
                            Change::Set(value) => file.set(key, value.to_toml(), check),
                            Change::Reset => file.unset(key, check),
                        }
                        .map(|()| file)
                    }))
                })
            }
            Page::Room => {
                let action = match change {
                    Change::Set(value) => RoomAction::Set(key, value.to_toml_value()),
                    Change::Reset => RoomAction::Reset(key.to_owned()),
                };
                self.run_room_action(action, keep_mine, cx);
                return;
            }
            Page::Models | Page::Misc | Page::About => return,
        };
        self.view.busy = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let saved = task.await;
            let _ = this.update(cx, |app, cx| {
                let result = match saved {
                    Saved::General(Ok(file)) => {
                        app.apply_settings(Ok(file));
                        Ok(())
                    }
                    Saved::Appearance(Ok(file)) => {
                        if app.theme_path.as_deref() == Some(file.path()) {
                            app.appearance_file = Some(file);
                        }
                        app.file_poll_wake.request();
                        Ok(())
                    }
                    Saved::Performance(Ok(file)) => {
                        app.apply_hardware(crate::state::hardware::parse(file.text()));
                        app.hardware_file = Some(file);
                        Ok(())
                    }
                    Saved::General(Err(error))
                    | Saved::Appearance(Err(error))
                    | Saved::Performance(Err(error)) => Err(error),
                };
                app.view.busy = false;
                if app.view.page == page
                    && (source != Page::Appearance || app.theme_path == edit_path)
                {
                    app.view.status = Some(match result {
                        Ok(()) => Status::Saved(label),
                        Err(SaveError::ChangedOnDisk) => Status::Conflict { page, key, change },
                        Err(error) => Status::Problem(format!("{label}: {error}")),
                    });
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// "Keep mine" after a conflict: read the file again and save the waiting change on top.
    fn keep_mine(&mut self, cx: &mut Context<Self>) {
        match self.view.status.clone() {
            Some(Status::Conflict { page, key, change }) => {
                self.save_setting(page, key, change, true, cx)
            }
            Some(Status::RoomConflict(action)) => self.run_room_action(action, true, cx),
            Some(Status::MiscConflict(action)) => self.run_misc_action(action, true, cx),
            Some(Status::ModelsConflict(action)) => self.run_model_action(action, true, cx),
            _ => {}
        }
    }

    /// Reads the page's file again now, dropping a waiting change.
    fn reload_page(&mut self, page: Page, cx: &mut Context<Self>) {
        if page == Page::About {
            return;
        }
        if page == Page::Misc {
            if !self.view.busy {
                self.read_misc(true, cx);
                cx.notify();
            }
            return;
        }
        if page == Page::Room {
            self.read_room_page(true, cx);
            return;
        }
        if page == Page::Models {
            self.read_models_page(true, cx);
            return;
        }
        if page == Page::Appearance {
            self.refresh_theme_files(cx);
            self.file_poll_wake.request();
            self.view.status = Some(Status::Reloaded);
            cx.notify();
            return;
        }
        let Some(path) = self.page_path(page) else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let read = cx
                .background_executor()
                .spawn(async move {
                    match page {
                        Page::General => Reread::General(
                            SettingsFile::load(&path).map_err(|error| format!("{error:#}")),
                        ),
                        Page::Performance => Reread::Performance(
                            TomlFile::load(&path).ok(),
                            crate::state::hardware::load(&path),
                        ),
                        Page::Appearance | Page::Room | Page::Models | Page::Misc | Page::About => {
                            unreachable!("handled above")
                        }
                    }
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                match read {
                    Reread::General(settings) => app.apply_settings(settings),
                    Reread::Performance(file, config) => {
                        app.hardware_file = file;
                        app.apply_hardware(config);
                    }
                }
                if app.view.page == page {
                    app.view.status = Some(Status::Reloaded);
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for SettingsWindow {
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
        if self.focus_senior {
            self.focus_senior = false;
            self.senior_focus.focus(window, cx);
        }
        if self.focus_untrust {
            self.focus_untrust = false;
            self.untrust_focus.focus(window, cx);
        }
        let theme = self.theme.clone();
        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(hsla(theme.backdrop(theme.colors.base)))
            .font(self.fonts.ui.clone())
            .text_size(px(theme.sizes.text))
            .text_color(hsla(theme.colors.text))
            .child(self.page_view(window, cx))
            .children(self.menu_backdrop(cx))
            .children(self.senior_modal(cx))
            .children(self.untrust_modal(cx))
    }
}

/// A file read again on Reload.
#[allow(clippy::large_enum_variant)]
enum Reread {
    General(Result<SettingsFile, String>),
    Performance(Option<TomlFile>, HardwareConfig),
}

/// The Room page's "Save as profile" input, drawn like a text setting.
const SAVE_AS_ROW: Row = Row {
    key: SAVE_AS,
    label: "Save as profile",
    kind: RowKind::Text,
    advanced: false,
    default: "",
    restart: false,
    help: "",
    unit: "",
};

/// The stored value one shown-unit step from `state`, when it stays in range.
fn number_step(state: &NumberState, up: bool) -> Option<u64> {
    let current = state.display_value();
    let next = if up {
        current.checked_add(1)?
    } else {
        current.checked_sub(1)?
    };
    let mut probe = state.clone();
    probe.parse(&next.to_string()).ok()
}

/// A faint one-line note where a page has nothing to show yet.
fn later(theme: &Theme, text: &'static str) -> AnyElement {
    div()
        .flex_1()
        .px(px(theme.sizes.pad + theme.sizes.small))
        .py(px(theme.sizes.pad))
        .bg(hsla(theme.backdrop(theme.colors.base)))
        .text_size(px(theme.sizes.text_label))
        .text_color(hsla(theme.colors.faint))
        .child(text)
        .into_any_element()
}
