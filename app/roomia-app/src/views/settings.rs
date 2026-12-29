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
mod about;
mod budgets;
mod controls;
mod header;
mod misc;
mod pages;
mod room;
mod routing;
mod rows;
mod save;
mod senior;
mod shell;
mod sources;
mod trust;
mod words;

pub(super) const FILE_PAGE_INSET: f32 = 24.0;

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
