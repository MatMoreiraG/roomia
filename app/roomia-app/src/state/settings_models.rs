//! State and persistence logic for the Settings "Models and efforts" page, with no GPUI types.
//!
//! Each routing/configured account gets an expandable block (alphabetical) listing every known
//! model and every supported effort with a three-way permission mark (`Blocked`, `Ask`, `Direct`).
//! Models or efforts marked in `settings.json` but missing from the refreshed catalog stay listed
//! as `Unavailable` and remain editable.

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    path::Path,
    sync::{Condvar, Mutex, OnceLock},
    time::Duration,
};

use chrono::{DateTime, Utc};
use roomia_core::{
    accounts,
    adapter::{Config, Effort},
    models::{self, CATALOG_REFRESH_INTERVAL, Catalog, CatalogSnapshot, ModelChoice, display_name},
    pin::{self, Reservation},
    route,
    settings::{self, ModelPermission, SaveError, Settings, SettingsFile, builtin_model_mark},
};

use super::plan_label;

/// User-facing strings for the Models and efforts page, routed through `roomia_i18n::t`.
pub mod text {
    use roomia_core::settings::ModelPermission;
    use roomia_i18n::t;

    pub fn page_title() -> &'static str {
        t("settings.models.title", "Models and efforts")
    }

    pub fn page_help() -> &'static str {
        t(
            "settings.models.help",
            "Mark each model and effort as Blocked, Ask or Direct.",
        )
    }

    pub fn models_heading() -> &'static str {
        t("settings.models.models_heading", "Models")
    }

    pub fn efforts_heading() -> &'static str {
        t("settings.models.efforts_heading", "Efforts")
    }

    pub fn permission_label(mark: ModelPermission) -> &'static str {
        match mark {
            ModelPermission::Blocked => t("settings.models.mark.blocked", "Blocked"),
            ModelPermission::Ask => t("settings.models.mark.ask", "Ask"),
            ModelPermission::Direct => t("settings.models.mark.direct", "Direct"),
        }
    }

    pub fn permission_help(mark: ModelPermission) -> &'static str {
        match mark {
            ModelPermission::Blocked => t(
                "settings.models.mark_help.blocked",
                "Refuses any call that uses this model or effort.",
            ),
            ModelPermission::Ask => t(
                "settings.models.mark_help.ask",
                "Requires a written reason from the leader before starting; no approval prompt.",
            ),
            ModelPermission::Direct => t(
                "settings.models.mark_help.direct",
                "Runs right away without a written reason.",
            ),
        }
    }

    pub fn unavailable() -> &'static str {
        t("settings.models.unavailable", "Unavailable")
    }

    pub fn no_models() -> &'static str {
        t(
            "settings.models.no_models",
            "No models known for this account.",
        )
    }

    pub fn choose_model() -> &'static str {
        t("settings.models.choose_model", "Choose a model")
    }

    pub fn more_marked(count: usize) -> String {
        t(
            "settings.models.more_marked",
            "{count} more marked models. Choose one above to edit it.",
        )
        .replace("{count}", &count.to_string())
    }

    pub fn loading() -> &'static str {
        t("settings.models.loading", "Reading models…")
    }

    pub fn builtin_placeholder_tip() -> &'static str {
        t(
            "settings.models.builtin_placeholder",
            "Built-in starting mark (not set in settings.json)",
        )
    }

    pub fn no_config_folder() -> &'static str {
        t(
            "settings.models.no_config_folder",
            "No config folder to save settings in.",
        )
    }

    pub fn updated_just_now() -> &'static str {
        t("settings.models.updated_just_now", "Updated just now")
    }

    pub fn updated_prefix() -> &'static str {
        t("settings.models.updated_prefix", "Updated")
    }

    pub fn could_not_update_prefix() -> &'static str {
        t("settings.models.could_not_update", "Could not update:")
    }

    pub fn age_min_ago() -> &'static str {
        t("settings.models.age.min_ago", "min ago")
    }

    pub fn age_hr_ago() -> &'static str {
        t("settings.models.age.hr_ago", "h ago")
    }

    pub fn age_day_ago() -> &'static str {
        t("settings.models.age.day_ago", "d ago")
    }

    pub fn not_updated_yet() -> &'static str {
        t("settings.models.not_updated_yet", "Not updated yet")
    }

    pub fn builtin_list() -> &'static str {
        t("settings.models.builtin_list", "Built-in list")
    }

    pub fn pin_button() -> &'static str {
        t("settings.models.pin", "Pin to this room")
    }

    pub fn unpin_button() -> &'static str {
        t("settings.models.unpin", "Unpin")
    }

    pub fn pinned_mark() -> &'static str {
        t("settings.models.pinned", "pinned to this room")
    }

    pub fn reserved_prefix() -> &'static str {
        t("settings.models.reserved", "reserved:")
    }

    pub fn expand_all() -> &'static str {
        t("settings.models.expand_all", "Expand all")
    }

    pub fn collapse_all() -> &'static str {
        t("settings.models.collapse_all", "Collapse all")
    }
}

/// Canonical display order of known effort levels.
const EFFORT_ORDER: [&str; 5] = [
    Effort::Low.name(),
    Effort::Medium.name(),
    Effort::High.name(),
    Effort::Xhigh.name(),
    Effort::Max.name(),
];

/// One catalog model entry after expanding `effort_in_id` variants to callable ids.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogEntry {
    pub id: String,
    pub label: String,
}

/// The catalog snapshot for one account: callable models, supported efforts, freshness, and error.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AccountCatalog {
    pub program: String,
    pub models: Vec<CatalogEntry>,
    pub efforts: Vec<String>,
    /// Timestamp of the last successful refresh.
    pub updated_at: Option<DateTime<Utc>>,
    /// Timestamp of the last refresh attempt (success or failure).
    pub attempted_at: Option<DateTime<Utc>>,
    /// Error text from the latest failed or empty refresh attempt.
    pub error: Option<String>,
    /// True only when the latest refresh for this agent succeeded with a non-empty list.
    pub refreshed: bool,
}

/// One model or effort row inside an account block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermissionRow {
    /// Exact id stored in `settings.json` (`gpt-6.3-astra`, `high`, ...).
    pub id: String,
    /// Human-readable label shown on the row.
    pub label: String,
    /// Explicit mark from `settings.json`, or `None` when unset.
    pub explicit: Option<ModelPermission>,
    /// Built-in starting mark applied when `explicit` is `None`.
    pub builtin: ModelPermission,
    /// Effective mark (`explicit.unwrap_or(builtin)`).
    pub effective: ModelPermission,
    /// Marked in the file but missing from the refreshed catalog.
    pub unavailable: bool,
}

impl PermissionRow {
    /// True when no explicit mark exists in `settings.json` and the built-in mark is shown as a
    /// placeholder.
    pub fn is_placeholder(&self) -> bool {
        self.explicit.is_none()
    }
}

/// The longest model list an account block shows whole, and the most marked models a longer
/// one keeps in view.
pub const LISTED_MODELS: usize = 8;

/// The model rows an account block draws, and how many marked ones it leaves out. A list longer
/// than [`LISTED_MODELS`] is reached through the model selector: only the chosen model and then
/// the marked or unavailable ones stay in view.
pub fn shown_models<'a>(
    models: &'a [PermissionRow],
    picked: Option<&str>,
) -> (Vec<&'a PermissionRow>, usize) {
    if models.len() <= LISTED_MODELS {
        return (models.iter().collect(), 0);
    }
    let is_picked = |row: &&PermissionRow| Some(row.id.as_str()) == picked;
    let mut marked = models
        .iter()
        .filter(|row| !is_picked(row) && (row.explicit.is_some() || row.unavailable));
    let mut shown: Vec<_> = models.iter().filter(is_picked).collect();
    shown.extend(marked.by_ref().take(LISTED_MODELS));
    (shown, marked.count())
}

/// One expandable block per account.
#[derive(Clone, Debug, PartialEq)]
pub struct AccountModelsBlock {
    pub account: String,
    pub program: String,
    pub models: Vec<PermissionRow>,
    pub efforts: Vec<PermissionRow>,
    pub updated_at: Option<DateTime<Utc>>,
    pub error: Option<String>,
    /// `true` when this room holds the pin on this agent.
    pub pinned: bool,
    /// The reservation another room holds on this agent, if any.
    pub reservation: Option<Reservation>,
}

impl AccountModelsBlock {
    /// One short status line showing the age of the catalog or the last refresh error.
    pub fn catalog_status(&self, now: DateTime<Utc>) -> String {
        format_catalog_status(&self.program, self.updated_at, self.error.as_deref(), now)
    }
}

/// Formats one short line per account describing when its catalog was last updated or why the
/// latest refresh failed (keeping the age of the old list when one exists).
pub fn format_catalog_status(
    program: &str,
    updated_at: Option<DateTime<Utc>>,
    error: Option<&str>,
    now: DateTime<Utc>,
) -> String {
    match (error, updated_at) {
        (Some(err), Some(at)) => {
            let age = format_updated_age(at, now);
            format!("{} {err} ({age})", text::could_not_update_prefix())
        }
        (Some(err), None) => format!("{} {err}", text::could_not_update_prefix()),
        (None, Some(at)) => format_updated_age(at, now),
        (None, None) => {
            if models::has_real_list(program) {
                text::not_updated_yet().to_owned()
            } else {
                text::builtin_list().to_owned()
            }
        }
    }
}

fn format_updated_age(updated_at: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let secs = (now - updated_at).num_seconds().max(0);
    if secs < 60 {
        return text::updated_just_now().to_owned();
    }
    let unit_text = if secs < 3600 {
        format!("{} {}", secs / 60, text::age_min_ago())
    } else if secs < 86_400 {
        format!("{} {}", secs / 3600, text::age_hr_ago())
    } else {
        format!("{} {}", secs / 86_400, text::age_day_ago())
    };
    format!("{} {unit_text}", text::updated_prefix())
}

/// All expandable account blocks, ordered alphabetically.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModelsPageData {
    pub accounts: Vec<AccountModelsBlock>,
}

/// The pin state for the current room: which agents it holds the pin on, and which agents are
/// reserved for another room.
#[derive(Clone, Debug, Default)]
pub struct PinState {
    /// Agents this room has pinned.
    pub pinned: BTreeSet<String>,
    /// Agents reserved for another room, with the reservation reason.
    pub reservations: BTreeMap<String, Reservation>,
}

/// UI-side transient state for the Models and efforts page.
#[derive(Clone, Debug, Default)]
pub struct ModelsUiState {
    /// Accounts whose block is currently expanded.
    pub expanded: BTreeSet<String>,
    /// The model chosen in each account's selector.
    pub picked: BTreeMap<String, String>,
    /// Refreshed account catalogs loaded off the UI thread (`None` while first load runs).
    pub catalogs: Option<BTreeMap<String, AccountCatalog>>,
    /// Pin state for the current room, loaded alongside catalogs.
    pub pin_state: Option<PinState>,
}

impl ModelsUiState {
    /// Keeps the selector's choice for `account`; `None` clears it.
    pub fn pick(&mut self, account: &str, model: Option<String>) {
        match model {
            Some(model) => self.picked.insert(account.to_owned(), model),
            None => self.picked.remove(account),
        };
    }

    pub fn toggle(&mut self, account: &str) {
        if !self.expanded.remove(account) {
            self.expanded.insert(account.to_owned());
        }
    }

    pub fn is_expanded(&self, account: &str) -> bool {
        self.expanded.contains(account)
    }

    pub fn expand_all<'a>(&mut self, accounts: impl IntoIterator<Item = &'a str>) {
        for account in accounts {
            self.expanded.insert(account.to_owned());
        }
    }

    pub fn collapse_all(&mut self) {
        self.expanded.clear();
    }

    pub fn all_expanded<'a>(&self, accounts: impl IntoIterator<Item = &'a str>) -> bool {
        let mut any = false;
        for account in accounts {
            any = true;
            if !self.expanded.contains(account) {
                return false;
            }
        }
        any
    }

    pub fn any_expanded<'a>(&self, accounts: impl IntoIterator<Item = &'a str>) -> bool {
        accounts
            .into_iter()
            .any(|account| self.expanded.contains(account))
    }
}

/// An edit on the Models and efforts page, saved to `settings.json` off the UI thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModelAction {
    SetModelMark {
        account: String,
        model: String,
        mark: ModelPermission,
    },
    SetEffortMark {
        account: String,
        effort: String,
        mark: ModelPermission,
    },
}

impl ModelAction {
    /// Short description for the status line.
    pub fn label(&self) -> String {
        match self {
            Self::SetModelMark {
                account,
                model,
                mark,
            } => format!("{account} · {model} → {}", text::permission_label(*mark)),
            Self::SetEffortMark {
                account,
                effort,
                mark,
            } => format!("{account} · {effort} → {}", text::permission_label(*mark)),
        }
    }

    /// Applies the action to `file` and saves `settings.json`. Returns `Ok(true)` when a write
    /// occurred, `Ok(false)` when no change was needed.
    pub fn apply(&self, file: &mut SettingsFile) -> Result<bool, SaveError> {
        match self {
            Self::SetModelMark {
                account,
                model,
                mark,
            } => file.choose_model_permission(account, model, *mark),
            Self::SetEffortMark {
                account,
                effort,
                mark,
            } => file.choose_effort_permission(account, effort, *mark),
        }
    }
}

/// Expands `ModelChoice` entries into callable model ids, deduplicated in catalog order.
pub fn catalog_entries(choices: &[ModelChoice]) -> Vec<CatalogEntry> {
    let mut seen = HashSet::new();
    let mut entries = Vec::new();
    for choice in choices {
        if choice.effort_in_id && !choice.variants.is_empty() {
            for (effort, variant_id) in &choice.variants {
                if seen.insert(variant_id.clone()) {
                    entries.push(CatalogEntry {
                        id: variant_id.clone(),
                        label: format!("{} ({effort})", choice.label),
                    });
                }
            }
        } else if seen.insert(choice.id.clone()) {
            entries.push(CatalogEntry {
                id: choice.id.clone(),
                label: choice.label.clone(),
            });
        }
    }
    entries
}

/// Supported separate efforts for `program`, ordered canonically (`low`..`max`, then extras).
pub fn supported_efforts(program: &str, catalog: &Catalog, choices: &[ModelChoice]) -> Vec<String> {
    if program == "agy" || !Config::takes_effort(program, Some("explicit")) {
        return Vec::new();
    }
    let mut found: BTreeSet<String> = BTreeSet::new();
    for choice in choices {
        for effort in catalog.efforts_for(program, &choice.id) {
            found.insert(effort);
        }
    }
    if found.is_empty() {
        let probe = if program == "copilot" { "explicit" } else { "" };
        for effort in catalog.efforts_for(program, probe) {
            found.insert(effort);
        }
    }
    let mut ordered = Vec::with_capacity(found.len());
    for standard in EFFORT_ORDER {
        if found.remove(standard) {
            ordered.push(standard.to_owned());
        }
    }
    ordered.extend(found);
    ordered
}

fn catalog_for_account_mode(
    account: &str,
    registered: &[accounts::Account],
    refresh: bool,
) -> AccountCatalog {
    let reg = registered.iter().find(|entry| entry.name == account);
    let program = reg.map_or_else(|| models::program_of(account), |a| a.service.as_str());
    let plan = plan_label::plan_label(account, Some(program));
    let config = Config {
        config_dir: reg.map(|entry| entry.dir.clone()),
        ..Config::default()
    };
    let snapshot = if cfg!(test) {
        CatalogSnapshot::default()
    } else if refresh {
        Catalog::load_snapshot(program, &config)
    } else {
        Catalog::cached_snapshot(program, &config)
    };
    let plan_name = plan.as_deref().unwrap_or_default();
    let choices = snapshot.catalog.choices(program, plan_name);
    let entries = catalog_entries(&choices);
    let refreshed = snapshot.refreshed && !entries.is_empty();
    AccountCatalog {
        program: program.to_owned(),
        models: entries,
        efforts: supported_efforts(program, &snapshot.catalog, &choices),
        updated_at: snapshot.updated_at,
        attempted_at: snapshot.attempted_at,
        error: snapshot.error,
        refreshed,
    }
}

/// Merges a newly fetched account catalog into the previous one, keeping the last good list
/// whenever the refresh fails or returns an empty list.
pub fn merge_account_catalog(
    previous: Option<&AccountCatalog>,
    mut incoming: AccountCatalog,
) -> AccountCatalog {
    let has_models = !incoming.models.is_empty();
    if incoming.refreshed && has_models {
        incoming.error = None;
        return incoming;
    }
    let empty_list_error = incoming.refreshed && !has_models;
    let error = incoming
        .error
        .or_else(|| empty_list_error.then(|| "returned no models".to_owned()));
    if let Some(prev) = previous
        && !prev.models.is_empty()
        && (error.is_some() || !has_models)
    {
        return AccountCatalog {
            program: incoming.program,
            models: prev.models.clone(),
            efforts: prev.efforts.clone(),
            updated_at: prev.updated_at.or(incoming.updated_at),
            attempted_at: incoming.attempted_at.or(prev.attempted_at),
            error,
            refreshed: false,
        };
    }
    AccountCatalog {
        refreshed: false,
        error,
        ..incoming
    }
}

/// Single-flight and hourly-throttle state for background catalog refreshes.
#[derive(Clone, Debug, Default)]
pub struct CatalogRefreshGate {
    in_flight: bool,
    last_attempt: Option<DateTime<Utc>>,
    catalogs: Option<BTreeMap<String, AccountCatalog>>,
}

impl CatalogRefreshGate {
    pub fn is_in_flight(&self) -> bool {
        self.in_flight
    }

    pub fn is_stale(&self, now: DateTime<Utc>) -> bool {
        !self
            .last_attempt
            .is_some_and(|at| at <= now && now - at < CATALOG_REFRESH_INTERVAL)
    }

    /// Claims the right to run a refresh if none is in flight and the last attempt is older than
    /// [`CATALOG_REFRESH_INTERVAL`].
    pub fn try_begin(&mut self, now: DateTime<Utc>) -> bool {
        if self.in_flight || !self.is_stale(now) {
            return false;
        }
        self.in_flight = true;
        true
    }

    /// Records the result of a refresh pass, preserving the last good list per account.
    pub fn finish(
        &mut self,
        now: DateTime<Utc>,
        incoming: BTreeMap<String, AccountCatalog>,
    ) -> BTreeMap<String, AccountCatalog> {
        let previous = self.catalogs.as_ref();
        let mut merged = BTreeMap::new();
        if let Some(prev) = previous {
            for (account, catalog) in prev {
                merged.insert(account.clone(), catalog.clone());
            }
        }
        for (account, catalog) in incoming {
            let prev = previous.and_then(|map| map.get(&account));
            merged.insert(account, merge_account_catalog(prev, catalog));
        }
        let cutoff = now - CATALOG_REFRESH_INTERVAL;
        let effective_attempt = merged
            .values()
            .filter(|cat| models::has_real_list(&cat.program))
            .filter_map(|cat| cat.attempted_at)
            .filter(|at| *at > cutoff && *at <= now)
            .min()
            .unwrap_or(now);
        self.in_flight = false;
        self.last_attempt = Some(effective_attempt);
        self.catalogs = Some(merged.clone());
        merged
    }

    pub fn abort(&mut self) {
        self.in_flight = false;
    }

    pub fn snapshot(&self) -> Option<BTreeMap<String, AccountCatalog>> {
        self.catalogs.clone()
    }

    /// How long until the next refresh will be allowed (zero if due now).
    pub fn next_refresh_in(&self, now: DateTime<Utc>) -> Duration {
        let Some(at) = self.last_attempt else {
            return Duration::ZERO;
        };
        if at > now {
            return Duration::ZERO;
        }
        let remaining = CATALOG_REFRESH_INTERVAL - (now - at);
        remaining.to_std().unwrap_or(Duration::ZERO)
    }
}

struct RefreshCoordinator {
    state: Mutex<CatalogRefreshGate>,
    done: Condvar,
}

fn coordinator() -> &'static RefreshCoordinator {
    static COORDINATOR: OnceLock<RefreshCoordinator> = OnceLock::new();
    COORDINATOR.get_or_init(|| RefreshCoordinator {
        state: Mutex::new(CatalogRefreshGate::default()),
        done: Condvar::new(),
    })
}

struct InFlightGuard {
    finished: bool,
}

impl InFlightGuard {
    fn disarm(mut self) {
        self.finished = true;
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if !self.finished {
            let coord = coordinator();
            let mut gate = coord.state.lock().unwrap_or_else(|e| e.into_inner());
            gate.abort();
            coord.done.notify_all();
        }
    }
}

/// Accounts to list, alphabetical: routing agents, registered accounts, and any account present in
/// `model_permissions`.
pub fn discover_accounts(
    room: Option<&Path>,
    settings: &Settings,
    registered: &[accounts::Account],
) -> Vec<String> {
    let routing = room
        .and_then(|dir| route::Settings::load(dir).ok())
        .unwrap_or_default();
    let mut names: BTreeSet<String> = routing.agents().map(str::to_owned).collect();
    for account in registered {
        names.insert(account.name.clone());
    }
    for account in settings.model_permissions.keys() {
        names.insert(account.clone());
    }
    names.into_iter().collect()
}

fn load_catalogs_with_refresh(
    room: Option<&Path>,
    settings: &Settings,
    refresh: bool,
) -> BTreeMap<String, AccountCatalog> {
    let registered = accounts::all();
    let accounts = discover_accounts(room, settings, &registered);
    accounts
        .into_iter()
        .map(|account| {
            let catalog = catalog_for_account_mode(&account, &registered, refresh);
            (account, catalog)
        })
        .collect()
}

/// The cached catalog of one account as the Start control names it, without spawning any CLI.
pub fn cached_catalog(account: &str) -> AccountCatalog {
    let account = roomia_core::names::Names::load().id(account).to_owned();
    let in_memory = coordinator()
        .state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .snapshot();
    in_memory
        .and_then(|mut map| map.remove(&account))
        .unwrap_or_else(|| catalog_for_account_mode(&account, &accounts::all(), false))
}

/// Reads cached catalogs for all discovered accounts without spawning any CLI.
pub fn cached_catalogs(
    room: Option<&Path>,
    settings: &Settings,
) -> BTreeMap<String, AccountCatalog> {
    let in_memory = {
        let gate = coordinator()
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        gate.snapshot()
    };
    let registered = accounts::all();
    let accounts = discover_accounts(room, settings, &registered);
    accounts
        .into_iter()
        .map(|account| {
            let catalog = in_memory
                .as_ref()
                .and_then(|map| map.get(&account))
                .cloned()
                .unwrap_or_else(|| catalog_for_account_mode(&account, &registered, false));
            (account, catalog)
        })
        .collect()
}

/// Runs one background catalog refresh if none is in flight and the cached list is older than an
/// hour. Call off the UI thread.
pub fn refresh_catalogs_if_due(
    room: Option<&Path>,
    settings: &Settings,
) -> Option<BTreeMap<String, AccountCatalog>> {
    let coord = coordinator();
    {
        let mut gate = coord.state.lock().unwrap_or_else(|e| e.into_inner());
        if !gate.try_begin(Utc::now()) {
            return None;
        }
    }
    let guard = InFlightGuard { finished: false };
    let fresh = load_catalogs_with_refresh(room, settings, true);
    let merged = {
        let mut gate = coord.state.lock().unwrap_or_else(|e| e.into_inner());
        let merged = gate.finish(Utc::now(), fresh);
        guard.disarm();
        coord.done.notify_all();
        merged
    };
    Some(merged)
}

/// If a refresh is due, runs it; if one is already running on another worker thread, waits for it
/// and returns the resulting cached catalogs. Returns `None` when the cache is already fresh and
/// no refresh is running. Call off the UI thread.
pub fn wait_or_refresh_catalogs(
    room: Option<&Path>,
    settings: &Settings,
) -> Option<BTreeMap<String, AccountCatalog>> {
    if let Some(refreshed) = refresh_catalogs_if_due(room, settings) {
        return Some(refreshed);
    }
    let coord = coordinator();
    let mut gate = coord.state.lock().unwrap_or_else(|e| e.into_inner());
    if !gate.is_in_flight() {
        return None;
    }
    while gate.is_in_flight() {
        gate = coord.done.wait(gate).unwrap_or_else(|e| e.into_inner());
    }
    drop(gate);
    Some(cached_catalogs(room, settings))
}

/// Spawns one worker thread to refresh the catalog when Settings opens and the cached list is
/// older than an hour. Never blocks the UI thread and never starts a second concurrent refresh.
pub fn spawn_refresh_if_stale() {
    if cfg!(test) {
        return;
    }
    let coord = coordinator();
    {
        let mut gate = coord.state.lock().unwrap_or_else(|e| e.into_inner());
        if !gate.try_begin(Utc::now()) {
            return;
        }
    }
    let guard = InFlightGuard { finished: false };
    let spawned = std::thread::Builder::new()
        .name("catalog-refresh".into())
        .spawn(move || {
            let settings = settings::path()
                .and_then(|path| SettingsFile::load(&path).ok())
                .map(|file| file.settings().clone())
                .unwrap_or_default();
            let fresh = load_catalogs_with_refresh(None, &settings, true);
            let mut gate = coord.state.lock().unwrap_or_else(|e| e.into_inner());
            let _ = gate.finish(Utc::now(), fresh);
            guard.disarm();
            coord.done.notify_all();
        });
    if spawned.is_err() {
        // `guard` was moved into the closure only when `spawn` took ownership; if `Builder::spawn`
        // failed, it returns `Err` after dropping the closure and its `InFlightGuard`, which aborts
        // `in_flight` automatically.
    }
}

/// How long the background refresh loop should sleep before its next pass.
pub fn next_refresh_delay() -> Duration {
    let delay = {
        let gate = coordinator()
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        gate.next_refresh_in(Utc::now())
    };
    let floor = Duration::from_secs(60);
    let max = CATALOG_REFRESH_INTERVAL
        .to_std()
        .unwrap_or(Duration::from_secs(3600));
    delay.clamp(floor, max)
}

/// Builds the page state from loaded catalogs, current settings, and pin state. Any account
/// added to `settings.json` after catalogs were loaded is still included.
pub fn build_page_from_catalogs(
    catalogs: &BTreeMap<String, AccountCatalog>,
    settings: &Settings,
    pin_state: &PinState,
) -> ModelsPageData {
    let mut names: BTreeSet<String> = catalogs.keys().cloned().collect();
    for account in settings.model_permissions.keys() {
        names.insert(account.clone());
    }
    let accounts: Vec<String> = names.into_iter().collect();
    build_page(&accounts, settings, pin_state, |account| {
        catalogs
            .get(account)
            .cloned()
            .unwrap_or_else(|| AccountCatalog {
                program: models::program_of(account).to_owned(),
                ..AccountCatalog::default()
            })
    })
}

/// Pure page builder from a list of account names, current settings, pin state, and a catalog
/// lookup.
pub fn build_page(
    accounts: &[String],
    settings: &Settings,
    pin_state: &PinState,
    catalog_for: impl Fn(&str) -> AccountCatalog,
) -> ModelsPageData {
    let sorted: BTreeSet<&str> = accounts.iter().map(String::as_str).collect();
    let blocks = sorted
        .into_iter()
        .map(|account| {
            let catalog = catalog_for(account);
            // A model is Unavailable only when the refresh for its agent succeeded and the model
            // is missing from it.
            let mark_unavailable = catalog.refreshed && !catalog.models.is_empty();
            let perms = settings.model_permissions.get(account);

            let mut known_models: HashSet<String> = HashSet::new();
            let mut models = Vec::with_capacity(catalog.models.len());
            for entry in catalog.models {
                if !known_models.insert(entry.id.clone()) {
                    continue;
                }
                let explicit = perms.and_then(|p| p.models.get(&entry.id).copied());
                let builtin =
                    builtin_model_mark(account, &entry.id).unwrap_or(ModelPermission::Ask);
                let effective = explicit.unwrap_or(builtin);
                models.push(PermissionRow {
                    id: entry.id,
                    label: entry.label,
                    explicit,
                    builtin,
                    effective,
                    unavailable: false,
                });
            }

            // Models marked in the file but missing from the refreshed catalog.
            let mut extra_models: BTreeSet<&str> = BTreeSet::new();
            if let Some(p) = perms {
                for id in p.models.keys() {
                    if !known_models.contains(id) {
                        extra_models.insert(id.as_str());
                    }
                }
            }
            for id in extra_models {
                let explicit = perms.and_then(|p| p.models.get(id).copied());
                let builtin = builtin_model_mark(account, id).unwrap_or(ModelPermission::Ask);
                let effective = explicit.unwrap_or(builtin);
                models.push(PermissionRow {
                    id: id.to_owned(),
                    label: display_name(id),
                    explicit,
                    builtin,
                    effective,
                    unavailable: mark_unavailable,
                });
            }

            let mut known_efforts: HashSet<String> = HashSet::new();
            let mut efforts = Vec::with_capacity(catalog.efforts.len());
            for id in catalog.efforts {
                if !known_efforts.insert(id.clone()) {
                    continue;
                }
                let explicit = perms.and_then(|p| p.efforts.get(&id).copied());
                let builtin = ModelPermission::Ask;
                let effective = explicit.unwrap_or(builtin);
                efforts.push(PermissionRow {
                    label: id.clone(),
                    id,
                    explicit,
                    builtin,
                    effective,
                    unavailable: false,
                });
            }

            let mut extra_efforts: BTreeSet<&str> = BTreeSet::new();
            if let Some(p) = perms {
                for id in p.efforts.keys() {
                    if !known_efforts.contains(id) {
                        extra_efforts.insert(id.as_str());
                    }
                }
            }
            for id in extra_efforts {
                let explicit = perms.and_then(|p| p.efforts.get(id).copied());
                let builtin = ModelPermission::Ask;
                let effective = explicit.unwrap_or(builtin);
                efforts.push(PermissionRow {
                    id: id.to_owned(),
                    label: id.to_owned(),
                    explicit,
                    builtin,
                    effective,
                    unavailable: mark_unavailable,
                });
            }

            let pinned = pin_state.pinned.contains(account);
            let reservation = pin_state.reservations.get(account).cloned();

            AccountModelsBlock {
                account: account.to_owned(),
                program: catalog.program,
                models,
                efforts,
                updated_at: catalog.updated_at,
                error: catalog.error,
                pinned,
                reservation,
            }
        })
        .collect();
    ModelsPageData { accounts: blocks }
}

/// An action that pins or unpins an agent in the current room.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PinAction {
    Pin { agent: String },
    Unpin { agent: String },
}

impl PinAction {
    /// Short description for the status line.
    pub fn label(&self) -> String {
        match self {
            PinAction::Pin { agent } => format!("{} → {}", agent, text::pin_button()),
            PinAction::Unpin { agent } => format!("{} → {}", agent, text::unpin_button()),
        }
    }
}

/// Runs a pin or unpin action for the room at `room_path`. Returns the agent name on success.
pub fn run_pin_action(room_path: &Path, action: &PinAction) -> Result<String, String> {
    let room = roomia_core::room::Room::open(room_path).map_err(|error| format!("{error:#}"))?;
    match action {
        PinAction::Pin { agent } => {
            pin::set_pin(&room, agent).map_err(|error| format!("{error:#}"))?;
            Ok(agent.clone())
        }
        PinAction::Unpin { agent } => {
            pin::clear_pin(&room, agent).map_err(|error| format!("{error:#}"))?;
            Ok(agent.clone())
        }
    }
}

/// Reads the pin state for the room at `room_path`: which agents it pinned and which are
/// reserved for another room.
pub fn load_pin_state(room_path: Option<&Path>) -> PinState {
    let Some(room_path) = room_path else {
        return PinState::default();
    };
    let Ok(room) = roomia_core::room::Room::open(room_path) else {
        return PinState::default();
    };
    let pinned: BTreeSet<String> = pin::pinned_agents(&room).into_iter().collect();
    let reservations: BTreeMap<String, Reservation> =
        pin::reservations(&room).into_iter().collect();
    PinState {
        pinned,
        reservations,
    }
}

/// Loads `settings.json` for a reload or conflict recovery.
pub fn load_settings_file(path: &Path) -> Result<SettingsFile, String> {
    SettingsFile::load(path).map_err(|error| format!("{error:#}"))
}

/// Convenience helper for applying an action when saving with `keep_mine` (re-reads disk first).
pub fn run_action_on_disk(
    current: Option<&SettingsFile>,
    path: Option<&Path>,
    action: &ModelAction,
    keep_mine: bool,
) -> Result<(SettingsFile, bool), SaveError> {
    let mut file = match (current, path) {
        (Some(file), _) if !keep_mine => file.clone(),
        (_, Some(path)) => {
            SettingsFile::load(path).map_err(|error| SaveError::Invalid(format!("{error:#}")))?
        }
        _ => {
            return Err(SaveError::Invalid(text::no_config_folder().to_owned()));
        }
    };
    let changed = action.apply(&mut file)?;
    Ok((file, changed))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use chrono::TimeDelta;
    use roomia_core::settings::AccountPermissions;
    use serde_json::json;

    use super::*;

    fn table_catalog(account: &str) -> AccountCatalog {
        let program = models::program_of(account);
        let choices = models::models_for(account, "Pro");
        AccountCatalog {
            program: program.to_owned(),
            models: catalog_entries(&choices),
            efforts: supported_efforts(program, &Catalog::default(), &choices),
            updated_at: None,
            attempted_at: None,
            error: None,
            refreshed: true,
        }
    }

    fn temp_settings(content: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(&path, content).unwrap();
        (dir, path)
    }

    fn model_rows(count: usize) -> Vec<PermissionRow> {
        (0..count)
            .map(|index| PermissionRow {
                id: format!("m{index}"),
                label: format!("m{index}"),
                explicit: None,
                builtin: ModelPermission::Ask,
                effective: ModelPermission::Ask,
                unavailable: false,
            })
            .collect()
    }

    fn ids<'a>(rows: &[&'a PermissionRow]) -> Vec<&'a str> {
        rows.iter().map(|row| row.id.as_str()).collect()
    }

    #[test]
    fn a_short_model_list_shows_whole() {
        let rows = model_rows(LISTED_MODELS);
        let (shown, hidden) = shown_models(&rows, Some("m3"));
        assert_eq!(shown.len(), LISTED_MODELS);
        assert_eq!(hidden, 0);
    }

    #[test]
    fn a_long_model_list_shows_the_chosen_and_marked_models_only() {
        let mut rows = model_rows(500);
        assert_eq!(shown_models(&rows, None), (Vec::new(), 0));
        rows[7].explicit = Some(ModelPermission::Direct);
        rows[9].unavailable = true;
        let (shown, hidden) = shown_models(&rows, Some("m400"));
        assert_eq!(ids(&shown), ["m400", "m7", "m9"]);
        assert_eq!(hidden, 0);
        // A chosen model that is also marked is listed once.
        assert_eq!(ids(&shown_models(&rows, Some("m7")).0), ["m7", "m9"]);
    }

    #[test]
    fn many_marked_models_are_capped_and_counted() {
        let mut rows = model_rows(300);
        for row in &mut rows {
            row.explicit = Some(ModelPermission::Direct);
        }
        let (shown, hidden) = shown_models(&rows, Some("m299"));
        assert_eq!(shown.len(), LISTED_MODELS + 1);
        assert_eq!(shown[0].id, "m299");
        assert_eq!(hidden, 300 - LISTED_MODELS - 1);
    }

    #[test]
    fn each_account_keeps_its_own_chosen_model() {
        let mut ui = ModelsUiState::default();
        ui.pick("claude", Some("opus".into()));
        ui.pick("codex", Some("astra".into()));
        ui.pick("claude", None);
        assert_eq!(
            ui.picked,
            BTreeMap::from([("codex".to_owned(), "astra".to_owned())])
        );
    }

    #[test]
    fn accounts_are_alphabetical_and_include_routing_registered_and_settings_entries() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("routing.toml"),
            "[claude2]\nadapter = \"claude\"\n[codex]\nadapter = \"codex\"\n",
        )
        .unwrap();
        let mut settings = Settings::default();
        settings
            .model_permissions
            .insert("claude3".into(), AccountPermissions::default());
        settings
            .model_permissions
            .insert("devin".into(), AccountPermissions::default());
        let registered = vec![accounts::Account {
            name: "agy".into(),
            service: "agy".into(),
            dir: dir.path().to_path_buf(),
            auth: "login".into(),
            scoped: false,
            aliases: Vec::new(),
            order: None,
        }];
        let found = discover_accounts(Some(dir.path()), &settings, &registered);
        assert!(found.windows(2).all(|pair| pair[0] < pair[1]), "{found:?}");
        for expected in ["agy", "claude2", "claude3", "codex", "devin"] {
            assert!(
                found.iter().any(|name| name == expected),
                "{expected} in {found:?}"
            );
        }
    }

    #[test]
    fn builtin_marks_show_as_placeholder_and_explicit_marks_always_win() {
        let mut settings = Settings::default();
        settings.model_permissions.insert(
            "claude".into(),
            AccountPermissions {
                models: BTreeMap::from([("claude-sonnet-5-6".into(), ModelPermission::Ask)]),
                efforts: BTreeMap::from([("high".into(), ModelPermission::Direct)]),
            },
        );
        let pin_state = PinState::default();
        let page = build_page(
            &["claude".into(), "codex".into()],
            &settings,
            &pin_state,
            table_catalog,
        );
        let claude = &page.accounts[0];
        let sonnet = claude
            .models
            .iter()
            .find(|r| r.id == "claude-sonnet-5-6")
            .unwrap();
        assert_eq!(sonnet.builtin, ModelPermission::Direct);
        assert_eq!(sonnet.explicit, Some(ModelPermission::Ask));
        assert_eq!(sonnet.effective, ModelPermission::Ask);
        assert!(!sonnet.is_placeholder());

        let haiku = claude
            .models
            .iter()
            .find(|r| r.id == "claude-haiku-5-5")
            .unwrap();
        assert_eq!(haiku.builtin, ModelPermission::Direct);
        assert_eq!(haiku.explicit, None);
        assert_eq!(haiku.effective, ModelPermission::Direct);
        assert!(haiku.is_placeholder());

        let opus = claude
            .models
            .iter()
            .find(|r| r.id == "claude-opus-5-6")
            .unwrap();
        assert_eq!(opus.builtin, ModelPermission::Ask);
        assert_eq!(opus.effective, ModelPermission::Ask);
        assert!(opus.is_placeholder());

        let high = claude.efforts.iter().find(|r| r.id == "high").unwrap();
        assert_eq!(high.explicit, Some(ModelPermission::Direct));
        assert_eq!(high.effective, ModelPermission::Direct);
        assert!(!high.is_placeholder());

        let low = claude.efforts.iter().find(|r| r.id == "low").unwrap();
        assert_eq!(low.explicit, None);
        assert_eq!(low.builtin, ModelPermission::Ask);
        assert!(low.is_placeholder());
    }

    #[test]
    fn choosing_builtin_mark_removes_key_and_preserves_unknown_keys() {
        let (_dir, path) = temp_settings(r#"{"unknown_flag": true}"#);
        let mut file = SettingsFile::load(&path).unwrap();

        // Override built-in Direct on gpt-6.3-astra with explicit Ask.
        let ask = ModelAction::SetModelMark {
            account: "codex".into(),
            model: "gpt-6.3-astra".into(),
            mark: ModelPermission::Ask,
        };
        assert_eq!(ask.apply(&mut file), Ok(true));
        assert_eq!(
            file.settings().model_permissions["codex"].models["gpt-6.3-astra"],
            ModelPermission::Ask
        );

        // Choosing the built-in Direct again removes the key.
        let direct = ModelAction::SetModelMark {
            account: "codex".into(),
            model: "gpt-6.3-astra".into(),
            mark: ModelPermission::Direct,
        };
        assert_eq!(direct.apply(&mut file), Ok(true));
        assert!(!file.settings().model_permissions.contains_key("codex"));
        // Choosing Direct again while already unset is a no-op.
        assert_eq!(direct.apply(&mut file), Ok(false));

        let saved: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved, json!({"unknown_flag": true}));
    }

    #[test]
    fn unavailable_file_marks_are_listed_labelled_and_editable() {
        let (_dir, path) = temp_settings(
            r#"{
                "model_permissions": {
                    "accounts": {
                        "claude": {
                            "models": {"claude-retired-1": "blocked"},
                            "efforts": {"turbo": "direct"}
                        }
                    }
                }
            }"#,
        );
        let mut file = SettingsFile::load(&path).unwrap();
        let pin_state = PinState::default();
        let page = build_page(
            &["claude".into()],
            file.settings(),
            &pin_state,
            table_catalog,
        );
        let claude = &page.accounts[0];

        let retired = claude
            .models
            .iter()
            .find(|r| r.id == "claude-retired-1")
            .expect("missing model from file marks must be listed");
        assert!(retired.unavailable);
        assert_eq!(retired.effective, ModelPermission::Blocked);
        assert!(!retired.is_placeholder());

        let turbo = claude
            .efforts
            .iter()
            .find(|r| r.id == "turbo")
            .expect("missing effort from file marks must be listed");
        assert!(turbo.unavailable);
        assert_eq!(turbo.effective, ModelPermission::Direct);

        // Still editable: changing from Blocked to Direct updates the file.
        ModelAction::SetModelMark {
            account: "claude".into(),
            model: "claude-retired-1".into(),
            mark: ModelPermission::Direct,
        }
        .apply(&mut file)
        .unwrap();
        assert_eq!(
            file.settings().model_mark("claude", "claude-retired-1"),
            ModelPermission::Direct
        );
    }

    #[test]
    fn agy_expands_variant_ids_and_gets_builtin_neon_direct() {
        let settings = Settings::default();
        let pin_state = PinState::default();
        let page = build_page(&["agy".into()], &settings, &pin_state, table_catalog);
        let agy = &page.accounts[0];
        let neon_high = agy
            .models
            .iter()
            .find(|r| r.id == "gemini-4-neon-high")
            .expect("agy variant id must be listed");
        assert_eq!(neon_high.builtin, ModelPermission::Direct);
        assert_eq!(neon_high.effective, ModelPermission::Direct);
        assert!(neon_high.is_placeholder());
        assert!(agy.efforts.is_empty());
    }

    #[test]
    fn stale_edit_on_disk_is_refused_until_keep_mine_reloads() {
        let (_dir, path) = temp_settings(r#"{"poll": {"room_ms": 1500}}"#);
        let original = SettingsFile::load(&path).unwrap();
        fs::write(&path, r#"{"poll": {"room_ms": 2000}}"#).unwrap();

        let action = ModelAction::SetModelMark {
            account: "claude".into(),
            model: "claude-opus-5-5".into(),
            mark: ModelPermission::Direct,
        };
        let err = run_action_on_disk(Some(&original), Some(&path), &action, false).unwrap_err();
        assert_eq!(err, SaveError::ChangedOnDisk);

        // Keep mine reloads disk and applies the mark without losing the disk edit.
        let (saved, changed) =
            run_action_on_disk(Some(&original), Some(&path), &action, true).unwrap();
        assert!(changed);
        assert_eq!(saved.settings().poll.room_ms, 2000);
        assert_eq!(
            saved.settings().model_mark("claude", "claude-opus-5-5"),
            ModelPermission::Direct
        );
    }

    fn codex_catalog(
        ids: &[&str],
        updated_at: Option<DateTime<Utc>>,
        attempted_at: Option<DateTime<Utc>>,
        error: Option<&str>,
        refreshed: bool,
    ) -> AccountCatalog {
        AccountCatalog {
            program: "codex".into(),
            models: ids
                .iter()
                .map(|id| CatalogEntry {
                    id: (*id).to_owned(),
                    label: display_name(id),
                })
                .collect(),
            efforts: vec!["low".into(), "medium".into(), "high".into()],
            updated_at,
            attempted_at,
            error: error.map(str::to_owned),
            refreshed,
        }
    }

    #[test]
    fn failed_refresh_keeps_previous_list_and_does_not_mark_unavailable() {
        let t0 = Utc::now() - TimeDelta::hours(2);
        let t1 = t0 + TimeDelta::hours(1);
        let mut gate = CatalogRefreshGate::default();
        assert!(gate.try_begin(t0));
        let first = BTreeMap::from([(
            "codex".into(),
            codex_catalog(
                &["gpt-6-sol", "gpt-6.2-sol"],
                Some(t0),
                Some(t0),
                None,
                true,
            ),
        )]);
        gate.finish(t0, first);

        assert!(gate.try_begin(t1));
        let failed = BTreeMap::from([(
            "codex".into(),
            codex_catalog(&[], None, Some(t1), Some("network timeout"), false),
        )]);
        let merged = gate.finish(t1, failed);
        let codex = &merged["codex"];
        let ids: Vec<&str> = codex.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["gpt-6-sol", "gpt-6.2-sol"]);
        assert_eq!(codex.updated_at, Some(t0));
        assert_eq!(codex.error.as_deref(), Some("network timeout"));
        assert!(!codex.refreshed);

        let mut settings = Settings::default();
        settings.model_permissions.insert(
            "codex".into(),
            AccountPermissions {
                models: BTreeMap::from([
                    ("gpt-6-sol".into(), ModelPermission::Direct),
                    ("gpt-5-retired".into(), ModelPermission::Blocked),
                ]),
                efforts: BTreeMap::new(),
            },
        );
        let page = build_page_from_catalogs(&merged, &settings, &PinState::default());
        let block = &page.accounts[0];
        assert!(block.models.iter().all(|row| !row.unavailable));
        assert_eq!(
            block.catalog_status(t0 + TimeDelta::minutes(12)),
            "Could not update: network timeout (Updated 12 min ago)"
        );
    }

    #[test]
    fn empty_list_does_not_mark_everything_unavailable() {
        let t0 = Utc::now() - TimeDelta::hours(1);
        let mut settings = Settings::default();
        settings.model_permissions.insert(
            "codex".into(),
            AccountPermissions {
                models: BTreeMap::from([
                    ("gpt-6-sol".into(), ModelPermission::Direct),
                    ("gpt-6.2-sol".into(), ModelPermission::Ask),
                ]),
                efforts: BTreeMap::from([("high".into(), ModelPermission::Direct)]),
            },
        );

        // Even if a caller passes an empty list with `refreshed: true`, nothing becomes
        // Unavailable and merging keeps a previous good list.
        let empty = codex_catalog(&[], None, Some(t0), None, true);
        let page = build_page(&["codex".into()], &settings, &PinState::default(), |_| {
            empty.clone()
        });
        let block = &page.accounts[0];
        assert!(block.models.iter().all(|row| !row.unavailable));
        assert!(block.efforts.iter().all(|row| !row.unavailable));

        let prev = codex_catalog(
            &["gpt-6-sol", "gpt-6.2-sol"],
            Some(t0 - TimeDelta::hours(1)),
            Some(t0 - TimeDelta::hours(1)),
            None,
            true,
        );
        let merged = merge_account_catalog(Some(&prev), empty);
        assert_eq!(merged.models.len(), 2);
        assert!(!merged.refreshed);
        assert_eq!(merged.error.as_deref(), Some("returned no models"));
    }

    #[test]
    fn successful_refresh_without_a_model_marks_it_unavailable() {
        let t0 = Utc::now() - TimeDelta::minutes(12);
        let mut settings = Settings::default();
        settings.model_permissions.insert(
            "codex".into(),
            AccountPermissions {
                models: BTreeMap::from([
                    ("gpt-6-sol".into(), ModelPermission::Blocked),
                    ("gpt-6.2-sol".into(), ModelPermission::Direct),
                ]),
                efforts: BTreeMap::new(),
            },
        );
        let refreshed = BTreeMap::from([(
            "codex".into(),
            codex_catalog(&["gpt-6.2-sol"], Some(t0), Some(t0), None, true),
        )]);
        let page = build_page_from_catalogs(&refreshed, &settings, &PinState::default());
        let block = &page.accounts[0];
        let kept = block.models.iter().find(|r| r.id == "gpt-6.2-sol").unwrap();
        let vanished = block.models.iter().find(|r| r.id == "gpt-6-sol").unwrap();
        assert!(!kept.unavailable);
        assert!(vanished.unavailable);
        assert_eq!(
            block.catalog_status(t0 + TimeDelta::minutes(12)),
            "Updated 12 min ago"
        );
    }

    #[test]
    fn pin_state_marks_pinned_and_reserved_blocks() {
        let settings = Settings::default();
        let mut pin_state = PinState::default();
        pin_state.pinned.insert("claude".into());
        pin_state.reservations.insert(
            "codex".into(),
            Reservation {
                room: std::path::PathBuf::from("/tmp/owner-room"),
                reason: "reserved for room owner".into(),
                stale: false,
            },
        );
        let page = build_page(
            &["claude".into(), "codex".into()],
            &settings,
            &pin_state,
            table_catalog,
        );
        let claude = page
            .accounts
            .iter()
            .find(|block| block.account == "claude")
            .unwrap();
        assert!(claude.pinned);
        assert!(claude.reservation.is_none());
        let codex = page
            .accounts
            .iter()
            .find(|block| block.account == "codex")
            .unwrap();
        assert!(!codex.pinned);
        assert_eq!(
            codex.reservation.as_ref().map(|res| res.reason.as_str()),
            Some("reserved for room owner")
        );
    }

    #[test]
    fn hourly_throttle_and_single_flight_gate() {
        let t0 = Utc::now();
        let mut gate = CatalogRefreshGate::default();
        assert!(gate.try_begin(t0));
        // At most one refresh at a time.
        assert!(!gate.try_begin(t0));
        assert!(!gate.try_begin(t0 + TimeDelta::hours(2)));

        let pass = BTreeMap::from([(
            "codex".into(),
            codex_catalog(&["gpt-6-sol"], Some(t0), Some(t0), None, true),
        )]);
        gate.finish(t0, pass);

        // Throttled for one hour after completion.
        assert!(!gate.try_begin(t0 + TimeDelta::minutes(59)));
        assert!(gate.next_refresh_in(t0 + TimeDelta::minutes(59)) >= Duration::from_secs(60));
        // Allowed once an hour has elapsed.
        assert!(gate.try_begin(t0 + TimeDelta::hours(1)));
        gate.abort();
        assert!(!gate.is_in_flight());

        // If startup reused a 50-minute-old disk cache, the next refresh is due in 10 minutes.
        let mut warm_gate = CatalogRefreshGate::default();
        assert!(warm_gate.try_begin(t0));
        let disk_ts = t0 - TimeDelta::minutes(50);
        let warm = BTreeMap::from([(
            "codex".into(),
            codex_catalog(&["gpt-6-sol"], Some(disk_ts), Some(disk_ts), None, true),
        )]);
        warm_gate.finish(t0, warm);
        assert!(!warm_gate.try_begin(t0 + TimeDelta::minutes(9)));
        assert!(warm_gate.try_begin(t0 + TimeDelta::minutes(10)));
    }

    #[test]
    fn expand_all_and_collapse_all_update_models_ui_state() {
        let accounts = ["agy", "claude", "codex"];
        let mut ui = ModelsUiState::default();
        assert!(!ui.any_expanded(accounts));
        assert!(!ui.all_expanded(accounts));

        ui.toggle("claude");
        assert!(ui.any_expanded(accounts));
        assert!(!ui.all_expanded(accounts));

        ui.expand_all(accounts);
        assert!(ui.any_expanded(accounts));
        assert!(ui.all_expanded(accounts));

        ui.collapse_all();
        assert!(!ui.any_expanded(accounts));
        assert!(!ui.all_expanded(accounts));
    }
}
