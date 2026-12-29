//! The Settings view's state, with no GPUI types: its pages, the rows each page shows, the edit in
//! progress and what the last save did.
//!
//! One page is one file. General lists `roomia_core::settings::FIELDS` (settings.json); Appearance
//! lists [`APPEARANCE`] (the theme file); Performance lists [`PERFORMANCE`] (hardware.toml) plus
//! the Graphics card row ([`gpu_row`]), a settings.json key the renderer reads at start; Room
//! lists `roomia_core::profile::fields` for the selected room's room.toml, compared with the
//! room's profile ([`RoomPage`]). Misc has one sub-tab per file. About has no file: the build and the
//! update check (`super::updates`).

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context as _, anyhow, ensure};
use chrono::Utc;
use roomia_core::{
    accounts::{self, account_dir},
    call_approval::Kind as ApprovalKind,
    instances,
    names::Names,
    pin::Reservation,
    profile::{
        self, Profile,
        custom::{self, Seen},
        fields::{self, FieldKind, FieldOrigin, RoomField, RoomFieldValue},
        leader,
    },
    quota::{self, Budgets, BudgetsFile, Period},
    roles,
    room::Room,
    route, sandbox_ack,
    settings::{
        self, ABOVE_DEFAULT_FIELDS, APPEARANCE, Applies, ApprovalTimeout, DEBUG_FIELDS,
        DECIMAL_ROWS, ICON_AGENTS, ICON_STYLES, ICONS_KEY, Kind, PERFORMANCE, ROUTING_FIELDS, Row,
        RowKind, SaveError, Settings, SettingsFile, THEME_FILE_KEY, TomlFile,
    },
    trust,
};

use super::{
    hardware, leader as app_leader,
    line_input::LineInput,
    room::Leader,
    settings_budgets::{self, BudgetInputs, BudgetRow, RoomInput},
    settings_controls::{Choice, Control, NumberState, Unit, ValueKind, pick_control_free},
    settings_models::{self, ModelAction},
    settings_roles::{
        self, AgentRoleInput, AgentRoleSetting, Outcome, RoleMenu, RolesPolicy, SeniorConfirmation,
    },
};
use crate::{theme::Theme, watch::FileWatch};

mod choosers;
mod misc;
mod misc_action;
mod misc_read;
mod room_page;
mod rows;
mod senior;
mod tabs;
#[cfg(test)]
mod tests;
/// User-facing strings for the Settings tabs and sub-tabs, routed through `roomia_i18n::t`.
pub mod text;
mod words;

pub use choosers::*;
pub use misc::*;
pub use misc_action::*;
use misc_read::*;
pub use room_page::*;
pub use rows::*;
pub use senior::*;
pub use tabs::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    General,
    Room,
    Models,
    Appearance,
    Performance,
    Misc,
    /// The build and the update check; no file.
    About,
}

impl Page {
    #[cfg(test)]
    pub const ALL: [Page; 7] = [
        Page::General,
        Page::Room,
        Page::Models,
        Page::Appearance,
        Page::Performance,
        Page::Misc,
        Page::About,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Page::General => "General",
            Page::Room => "Room",
            Page::Models => settings_models::text::page_title(),
            Page::Appearance => "Appearance",
            Page::Performance => "Performance",
            Page::Misc => "Misc",
            Page::About => "About",
        }
    }
}

#[derive(Debug)]
pub struct SettingsView {
    pub page: Page,
    /// The open tab and sub-tab; `page` is always `sub.page()`.
    pub tab: Tab,
    pub sub: SubTab,
    /// The sub-tab last open in each tab (in `Tab::ALL` order), kept while the window is open.
    remembered: [SubTab; 7],
    /// The row whose text input is open, and its text.
    pub editing: Option<(String, LineInput)>,
    pub status: Option<Status>,
    /// A save or reload is running.
    pub busy: bool,
    /// The profile picked in the Room page's dropdown, while the dialog asks whether to keep the
    /// room's values or apply the profile.
    pub switch_to: Option<String>,
    /// The senior-without-sandbox confirmation that holds an edit, while it asks.
    pub senior: Option<SeniorPrompt>,
    /// The files the confirmation was last asked about (room.toml and routing.toml, hashed), so a
    /// file edit asks once, not on every reload.
    pub senior_asked: Option<String>,
    /// Whether each checkbox group's rows are open, by row key; absent means open.
    pub expanded: BTreeMap<String, bool>,
}

impl SettingsView {
    pub fn new() -> Self {
        settings_models::spawn_refresh_if_stale();
        Self {
            page: Page::General,
            tab: Tab::General,
            sub: SubTab::AppAndRooms,
            remembered: Tab::ALL.map(Tab::default_sub),
            editing: None,
            status: None,
            busy: false,
            switch_to: None,
            senior: None,
            senior_asked: None,
            expanded: BTreeMap::new(),
        }
    }

    pub fn show(&mut self, page: Page) {
        if self.page != page {
            self.page = page;
            self.editing = None;
            self.status = None;
            self.switch_to = None;
        }
    }

    /// Opens a tab on the sub-tab last open in it.
    #[cfg(test)]
    pub fn show_tab(&mut self, tab: Tab) {
        self.show_sub(self.remembered_sub(tab));
    }

    /// The sub-tab last open in `tab`, or its default.
    pub fn remembered_sub(&self, tab: Tab) -> SubTab {
        let index = Tab::ALL.iter().position(|t| *t == tab).unwrap_or(0);
        self.remembered[index]
    }

    /// Opens a sub-tab and remembers it for its tab. Another file's edit and status do not carry
    /// over.
    pub fn show_sub(&mut self, sub: SubTab) {
        let tab = sub.tab();
        if let Some(index) = Tab::ALL.iter().position(|t| *t == tab) {
            self.remembered[index] = sub;
        }
        if self.sub != sub {
            self.sub = sub;
            self.tab = tab;
            self.editing = None;
            self.status = None;
            self.switch_to = None;
        }
        self.show(sub.page());
    }

    /// Picking an invalid profile reports its reason and leaves the switch dialog closed.
    pub fn pick_profile(&mut self, profile: &profile::State, chosen: bool) {
        if !profile.valid {
            self.switch_to = None;
            let reason = profile
                .reason
                .as_deref()
                .unwrap_or_else(|| words::no_reason_available());
            self.status = Some(Status::Problem(words::profile_invalid(
                &profile.name,
                reason,
            )));
        } else if !chosen {
            self.switch_to = Some(profile.name.clone());
            self.status = None;
        }
    }

    /// Enter in the open input: its text, closing the input. While another save runs the input
    /// stays open with the text and this returns `None`, since the save would be dropped.
    pub fn submit(&mut self) -> Option<String> {
        if self.busy {
            return None;
        }
        self.editing.take().map(|(_, input)| input.text())
    }
}

/// The row of a page with this key.
pub fn find_row(page: Page, key: &str) -> Option<Row> {
    match page {
        Page::General => general_rows().into_iter().find(|row| row.key == key),
        Page::Appearance => APPEARANCE.iter().copied().find(|row| row.key == key),
        Page::Performance => PERFORMANCE
            .iter()
            .copied()
            .chain(std::iter::once(gpu_row()))
            .find(|row| row.key == key),
        Page::Room => fields::room_field(key).map(room_row),
        Page::Models | Page::Misc | Page::About => None,
    }
}
