//! State and persistence logic for the Settings "Models and defaults" page, with no GPUI types.
//!
//! Each routing/configured account gets an expandable block (alphabetical) listing every known
//! model and every supported effort with a three-way permission mark (`Blocked`, `Ask`, `Direct`)
//! and a star for the account's `call_defaults`. Models or efforts present in `settings.json`
//! marks/defaults but missing from the refreshed catalog stay listed as `Unavailable` and remain
//! editable.

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    path::Path,
};

use roomia_core::{
    accounts,
    adapter::{Config, Effort},
    adapters::cursor,
    models::{self, Catalog, ModelChoice, display_name},
    route,
    settings::{
        ModelPermission, OPENCODE_MODELS_KEY, SaveError, Settings, SettingsFile,
        builtin_model_mark, valid_model_row,
    },
};

use super::plan_label;

/// User-facing strings for the Models and defaults page, routed through `roomia_i18n::t`.
pub mod text {
    use roomia_core::settings::ModelPermission;
    use roomia_i18n::t;

    pub fn page_title() -> &'static str {
        t("settings.models.title", "Models and defaults")
    }

    pub fn page_help() -> &'static str {
        t(
            "settings.models.help",
            "Mark each model and effort as Blocked, Ask or Direct. Click the star to set the account's default.",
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

    pub fn unavailable() -> &'static str {
        t("settings.models.unavailable", "Unavailable")
    }

    pub fn no_models() -> &'static str {
        t(
            "settings.models.no_models",
            "No models known for this account.",
        )
    }

    pub fn loading() -> &'static str {
        t("settings.models.loading", "Reading models…")
    }

    pub fn star_default_tip() -> &'static str {
        t("settings.models.star.default", "Default (click to clear)")
    }

    pub fn star_set_tip() -> &'static str {
        t("settings.models.star.set", "Set as default")
    }

    pub fn star_blocked_model_tip() -> &'static str {
        t(
            "settings.models.star.blocked_model",
            "Blocked models cannot hold the default star.",
        )
    }

    pub fn star_blocked_effort_tip() -> &'static str {
        t(
            "settings.models.star.blocked_effort",
            "Blocked efforts cannot hold the default star.",
        )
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

/// The refreshed catalog snapshot for one account: callable models and supported efforts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AccountCatalog {
    pub program: String,
    pub models: Vec<CatalogEntry>,
    pub efforts: Vec<String>,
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
    /// Whether this row holds the account's `call_defaults` star. Always `false` when `Blocked`.
    pub starred: bool,
    /// Present in file marks/defaults but missing from the refreshed catalog.
    pub unavailable: bool,
}

impl PermissionRow {
    /// True when no explicit mark exists in `settings.json` and the built-in mark is shown as a
    /// placeholder.
    pub fn is_placeholder(&self) -> bool {
        self.explicit.is_none()
    }

    /// True when this row is allowed to hold the default star (`Blocked` rows cannot).
    pub fn can_star(&self) -> bool {
        self.effective != ModelPermission::Blocked
    }
}

/// One expandable block per account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountModelsBlock {
    pub account: String,
    pub program: String,
    pub models: Vec<PermissionRow>,
    pub efforts: Vec<PermissionRow>,
}

impl AccountModelsBlock {
    /// Header title for the collapsible account block: the account name, plus its starred default
    /// model/effort when set.
    pub fn header_title(&self) -> String {
        let model = self
            .models
            .iter()
            .find(|row| row.starred)
            .map(|row| row.label.as_str());
        let effort = self
            .efforts
            .iter()
            .find(|row| row.starred)
            .map(|row| row.label.as_str());
        match (model, effort) {
            (Some(m), Some(e)) => format!("{} · ★ {m} · {e}", self.account),
            (Some(m), None) => format!("{} · ★ {m}", self.account),
            (None, Some(e)) => format!("{} · ★ {e}", self.account),
            (None, None) => self.account.clone(),
        }
    }
}

/// All expandable account blocks, ordered alphabetically.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelsPageData {
    pub accounts: Vec<AccountModelsBlock>,
}

/// UI-side transient state for the Models and defaults page.
#[derive(Clone, Debug, Default)]
pub struct ModelsUiState {
    /// Accounts whose block is currently expanded.
    pub expanded: BTreeSet<String>,
    /// Refreshed account catalogs loaded off the UI thread (`None` while first load runs).
    pub catalogs: Option<BTreeMap<String, AccountCatalog>>,
}

impl ModelsUiState {
    pub fn toggle(&mut self, account: &str) {
        if !self.expanded.remove(account) {
            self.expanded.insert(account.to_owned());
        }
    }

    pub fn is_expanded(&self, account: &str) -> bool {
        self.expanded.contains(account)
    }
}

/// An edit on the Models and defaults page, saved to `settings.json` off the UI thread.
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
    StarModel {
        account: String,
        model: String,
    },
    StarEffort {
        account: String,
        effort: String,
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
            Self::StarModel { account, model } => format!("{account} · {model}"),
            Self::StarEffort { account, effort } => format!("{account} · {effort}"),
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
            } => apply_model_mark(file, account, model, *mark),
            Self::SetEffortMark {
                account,
                effort,
                mark,
            } => apply_effort_mark(file, account, effort, *mark),
            Self::StarModel { account, model } => apply_star_model(file, account, model),
            Self::StarEffort { account, effort } => apply_star_effort(file, account, effort),
        }
    }
}

fn apply_model_mark(
    file: &mut SettingsFile,
    account: &str,
    model: &str,
    mark: ModelPermission,
) -> Result<bool, SaveError> {
    let builtin = builtin_model_mark(account, model).unwrap_or(ModelPermission::Ask);
    let current_explicit = file
        .settings()
        .model_permissions
        .get(account)
        .and_then(|entry| entry.models.get(model).copied());
    let target = if mark == builtin { None } else { Some(mark) };
    let needs_star_clear =
        mark == ModelPermission::Blocked && is_default_model(file, account, model);

    if current_explicit == target && !needs_star_clear {
        return Ok(false);
    }
    if current_explicit != target {
        file.set_model_permission(account, model, target)?;
    }
    if needs_star_clear {
        clear_default_model(file, account, model)?;
    }
    Ok(true)
}

fn apply_effort_mark(
    file: &mut SettingsFile,
    account: &str,
    effort: &str,
    mark: ModelPermission,
) -> Result<bool, SaveError> {
    let builtin = ModelPermission::Ask;
    let current_explicit = file
        .settings()
        .model_permissions
        .get(account)
        .and_then(|entry| entry.efforts.get(effort).copied());
    let target = if mark == builtin { None } else { Some(mark) };
    let needs_star_clear =
        mark == ModelPermission::Blocked && is_default_effort(file, account, effort);

    if current_explicit == target && !needs_star_clear {
        return Ok(false);
    }
    if current_explicit != target {
        file.set_effort_permission(account, effort, target)?;
    }
    if needs_star_clear {
        file.unset(&format!("call_defaults.{account}.effort"))?;
    }
    Ok(true)
}

fn apply_star_model(
    file: &mut SettingsFile,
    account: &str,
    model: &str,
) -> Result<bool, SaveError> {
    if file.settings().model_mark(account, model) == ModelPermission::Blocked {
        return Err(SaveError::Invalid(
            text::star_blocked_model_tip().to_owned(),
        ));
    }
    if is_default_model(file, account, model) {
        clear_default_model(file, account, model)?;
        return Ok(true);
    }
    if account == "opencode" {
        let existing_list = file
            .settings()
            .call_defaults
            .get("opencode")
            .map(|entry| entry.models.clone())
            .unwrap_or_default();
        if !existing_list.is_empty() && valid_model_row(model) {
            let mut next = Vec::with_capacity(existing_list.len() + 1);
            next.push(serde_json::Value::String(model.to_owned()));
            for row in existing_list {
                if row != model {
                    next.push(serde_json::Value::String(row));
                }
            }
            file.set(OPENCODE_MODELS_KEY, serde_json::Value::Array(next))?;
            file.unset("call_defaults.opencode.model")?;
            return Ok(true);
        }
        if !existing_list.is_empty() {
            file.unset(OPENCODE_MODELS_KEY)?;
        }
    }
    file.set(
        &format!("call_defaults.{account}.model"),
        serde_json::Value::String(model.to_owned()),
    )?;
    Ok(true)
}

fn apply_star_effort(
    file: &mut SettingsFile,
    account: &str,
    effort: &str,
) -> Result<bool, SaveError> {
    if file.settings().effort_mark(account, effort) == ModelPermission::Blocked {
        return Err(SaveError::Invalid(
            text::star_blocked_effort_tip().to_owned(),
        ));
    }
    let key = format!("call_defaults.{account}.effort");
    if is_default_effort(file, account, effort) {
        file.unset(&key)?;
    } else {
        file.set(&key, serde_json::Value::String(effort.to_owned()))?;
    }
    Ok(true)
}

fn is_default_model(file: &SettingsFile, account: &str, model: &str) -> bool {
    file.settings()
        .call_defaults
        .get(account)
        .and_then(|entry| entry.first_model())
        == Some(model)
}

fn is_default_effort(file: &SettingsFile, account: &str, effort: &str) -> bool {
    file.settings()
        .call_defaults
        .get(account)
        .and_then(|entry| entry.effort.as_deref())
        == Some(effort)
}

fn clear_default_model(
    file: &mut SettingsFile,
    account: &str,
    model: &str,
) -> Result<(), SaveError> {
    if account == "opencode" {
        let existing_list = file
            .settings()
            .call_defaults
            .get("opencode")
            .map(|entry| entry.models.clone())
            .unwrap_or_default();
        if !existing_list.is_empty() {
            let remaining: Vec<serde_json::Value> = existing_list
                .into_iter()
                .filter(|row| row != model)
                .map(serde_json::Value::String)
                .collect();
            if remaining.is_empty() {
                file.unset(OPENCODE_MODELS_KEY)?;
            } else {
                file.set(OPENCODE_MODELS_KEY, serde_json::Value::Array(remaining))?;
            }
        }
        if file
            .settings()
            .call_defaults
            .get("opencode")
            .and_then(|entry| entry.model.as_deref())
            == Some(model)
        {
            file.unset("call_defaults.opencode.model")?;
        }
        return Ok(());
    }
    file.unset(&format!("call_defaults.{account}.model"))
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

/// Refreshes or reads the catalog for one account. Unit tests never spawn a CLI.
pub fn catalog_for_account(account: &str, registered: &[accounts::Account]) -> AccountCatalog {
    let reg = registered.iter().find(|entry| entry.name == account);
    let program = reg.map_or_else(|| models::program_of(account), |a| a.service.as_str());
    let plan = plan_label::plan_label(account, Some(program));
    let config = Config {
        config_dir: reg.map(|entry| entry.dir.clone()),
        ..Config::default()
    };
    let catalog = if cfg!(test) {
        Catalog::default()
    } else {
        Catalog::load(program, &config)
    };
    let plan_name = plan.as_deref().unwrap_or_default();
    let choices = if program == "cursor" && !cfg!(test) {
        let listed = cursor::models(&config.home).unwrap_or_default();
        models::models_for_listed(program, plan_name, &listed)
    } else {
        catalog.choices(program, plan_name)
    };
    AccountCatalog {
        program: program.to_owned(),
        models: catalog_entries(&choices),
        efforts: supported_efforts(program, &catalog, &choices),
    }
}

/// Accounts to list, alphabetical: routing agents, registered accounts, and any account present in
/// `call_defaults` or `model_permissions`.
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
    for account in settings.call_defaults.keys() {
        names.insert(account.clone());
    }
    for account in settings.model_permissions.keys() {
        names.insert(account.clone());
    }
    names.into_iter().collect()
}

/// Loads catalogs for all discovered accounts (call off the UI thread).
pub fn load_catalogs(room: Option<&Path>, settings: &Settings) -> BTreeMap<String, AccountCatalog> {
    let registered = accounts::all();
    let accounts = discover_accounts(room, settings, &registered);
    accounts
        .into_iter()
        .map(|account| {
            let catalog = catalog_for_account(&account, &registered);
            (account, catalog)
        })
        .collect()
}

/// Builds the page state from loaded catalogs and current settings. Any account added to
/// `settings.json` after catalogs were loaded is still included.
pub fn build_page_from_catalogs(
    catalogs: &BTreeMap<String, AccountCatalog>,
    settings: &Settings,
) -> ModelsPageData {
    let mut names: BTreeSet<String> = catalogs.keys().cloned().collect();
    for account in settings.call_defaults.keys() {
        names.insert(account.clone());
    }
    for account in settings.model_permissions.keys() {
        names.insert(account.clone());
    }
    let accounts: Vec<String> = names.into_iter().collect();
    build_page(&accounts, settings, |account| {
        catalogs
            .get(account)
            .cloned()
            .unwrap_or_else(|| AccountCatalog {
                program: models::program_of(account).to_owned(),
                models: Vec::new(),
                efforts: Vec::new(),
            })
    })
}

/// Pure page builder from a list of account names, current settings, and a catalog lookup.
pub fn build_page(
    accounts: &[String],
    settings: &Settings,
    catalog_for: impl Fn(&str) -> AccountCatalog,
) -> ModelsPageData {
    let sorted: BTreeSet<&str> = accounts.iter().map(String::as_str).collect();
    let blocks = sorted
        .into_iter()
        .map(|account| {
            let catalog = catalog_for(account);
            let perms = settings.model_permissions.get(account);
            let default = settings.call_defaults.get(account);
            let default_model = default.and_then(|entry| entry.first_model());
            let default_effort = default.and_then(|entry| entry.effort.as_deref());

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
                let starred = default_model == Some(entry.id.as_str())
                    && effective != ModelPermission::Blocked;
                models.push(PermissionRow {
                    id: entry.id,
                    label: entry.label,
                    explicit,
                    builtin,
                    effective,
                    starred,
                    unavailable: false,
                });
            }

            // Models present in file marks or call_defaults but missing from the refreshed catalog.
            let mut extra_models: BTreeSet<&str> = BTreeSet::new();
            if let Some(p) = perms {
                for id in p.models.keys() {
                    if !known_models.contains(id) {
                        extra_models.insert(id.as_str());
                    }
                }
            }
            if let Some(id) = default_model
                && !known_models.contains(id)
            {
                extra_models.insert(id);
            }
            for id in extra_models {
                let explicit = perms.and_then(|p| p.models.get(id).copied());
                let builtin = builtin_model_mark(account, id).unwrap_or(ModelPermission::Ask);
                let effective = explicit.unwrap_or(builtin);
                let starred = default_model == Some(id) && effective != ModelPermission::Blocked;
                models.push(PermissionRow {
                    id: id.to_owned(),
                    label: display_name(id),
                    explicit,
                    builtin,
                    effective,
                    starred,
                    unavailable: true,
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
                let starred =
                    default_effort == Some(id.as_str()) && effective != ModelPermission::Blocked;
                efforts.push(PermissionRow {
                    label: id.clone(),
                    id,
                    explicit,
                    builtin,
                    effective,
                    starred,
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
            if let Some(id) = default_effort
                && !known_efforts.contains(id)
            {
                extra_efforts.insert(id);
            }
            for id in extra_efforts {
                let explicit = perms.and_then(|p| p.efforts.get(id).copied());
                let builtin = ModelPermission::Ask;
                let effective = explicit.unwrap_or(builtin);
                let starred = default_effort == Some(id) && effective != ModelPermission::Blocked;
                efforts.push(PermissionRow {
                    id: id.to_owned(),
                    label: id.to_owned(),
                    explicit,
                    builtin,
                    effective,
                    starred,
                    unavailable: true,
                });
            }

            AccountModelsBlock {
                account: account.to_owned(),
                program: catalog.program,
                models,
                efforts,
            }
        })
        .collect();
    ModelsPageData { accounts: blocks }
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

    use roomia_core::settings::{AccountPermissions, CallDefault};
    use serde_json::json;

    use super::*;

    fn table_catalog(account: &str) -> AccountCatalog {
        let program = models::program_of(account);
        let choices = models::models_for(account, "Pro");
        AccountCatalog {
            program: program.to_owned(),
            models: catalog_entries(&choices),
            efforts: supported_efforts(program, &Catalog::default(), &choices),
        }
    }

    fn temp_settings(content: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(&path, content).unwrap();
        (dir, path)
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
            .call_defaults
            .insert("devin".into(), CallDefault::default());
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
                models: BTreeMap::from([("claude-sonnet-5-5".into(), ModelPermission::Ask)]),
                efforts: BTreeMap::from([("high".into(), ModelPermission::Direct)]),
            },
        );
        let page = build_page(&["claude".into(), "codex".into()], &settings, table_catalog);
        let claude = &page.accounts[0];
        let sonnet = claude
            .models
            .iter()
            .find(|r| r.id == "claude-sonnet-5-5")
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
            .find(|r| r.id == "claude-opus-5-5")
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
    fn star_moves_call_defaults_and_blocked_models_cannot_hold_star() {
        let (_dir, path) = temp_settings("{}");
        let mut file = SettingsFile::load(&path).unwrap();

        // Move star to sonnet, then to opus.
        ModelAction::StarModel {
            account: "claude".into(),
            model: "claude-sonnet-5-5".into(),
        }
        .apply(&mut file)
        .unwrap();
        assert_eq!(
            file.settings().call_defaults["claude"].model.as_deref(),
            Some("claude-sonnet-5-5")
        );

        ModelAction::StarModel {
            account: "claude".into(),
            model: "claude-opus-5-5".into(),
        }
        .apply(&mut file)
        .unwrap();
        assert_eq!(
            file.settings().call_defaults["claude"].model.as_deref(),
            Some("claude-opus-5-5")
        );

        // Blocking the currently starred model clears the star.
        ModelAction::SetModelMark {
            account: "claude".into(),
            model: "claude-opus-5-5".into(),
            mark: ModelPermission::Blocked,
        }
        .apply(&mut file)
        .unwrap();
        assert!(
            file.settings()
                .call_defaults
                .get("claude")
                .and_then(|d| d.model.as_deref())
                .is_none()
        );

        // Attempting to star a blocked model is refused.
        let refused = ModelAction::StarModel {
            account: "claude".into(),
            model: "claude-opus-5-5".into(),
        }
        .apply(&mut file);
        assert!(matches!(refused, Err(SaveError::Invalid(_))));

        // Even if hand-edited in settings.json, a blocked model is never shown starred.
        let mut hand = file.settings().clone();
        hand.call_defaults.insert(
            "claude".into(),
            CallDefault {
                model: Some("claude-opus-5-5".into()),
                effort: Some("max".into()),
                models: Vec::new(),
            },
        );
        hand.model_permissions
            .entry("claude".into())
            .or_default()
            .efforts
            .insert("max".into(), ModelPermission::Blocked);
        let page = build_page(&["claude".into()], &hand, table_catalog);
        let opus = page.accounts[0]
            .models
            .iter()
            .find(|r| r.id == "claude-opus-5-5")
            .unwrap();
        assert!(!opus.starred && !opus.can_star());
        let max_effort = page.accounts[0]
            .efforts
            .iter()
            .find(|r| r.id == "max")
            .unwrap();
        assert!(!max_effort.starred && !max_effort.can_star());
    }

    #[test]
    fn effort_star_and_blocking_behave_like_model_star() {
        let (_dir, path) = temp_settings("{}");
        let mut file = SettingsFile::load(&path).unwrap();

        ModelAction::StarEffort {
            account: "claude".into(),
            effort: "high".into(),
        }
        .apply(&mut file)
        .unwrap();
        assert_eq!(
            file.settings().call_defaults["claude"].effort.as_deref(),
            Some("high")
        );

        // Blocking the starred effort clears it from call_defaults.
        ModelAction::SetEffortMark {
            account: "claude".into(),
            effort: "high".into(),
            mark: ModelPermission::Blocked,
        }
        .apply(&mut file)
        .unwrap();
        assert!(
            file.settings()
                .call_defaults
                .get("claude")
                .and_then(|d| d.effort.as_deref())
                .is_none()
        );

        // Starring a blocked effort is refused.
        assert!(matches!(
            ModelAction::StarEffort {
                account: "claude".into(),
                effort: "high".into(),
            }
            .apply(&mut file),
            Err(SaveError::Invalid(_))
        ));

        // Clicking an active star clears the default.
        ModelAction::StarEffort {
            account: "claude".into(),
            effort: "medium".into(),
        }
        .apply(&mut file)
        .unwrap();
        assert_eq!(
            file.settings().call_defaults["claude"].effort.as_deref(),
            Some("medium")
        );
        ModelAction::StarEffort {
            account: "claude".into(),
            effort: "medium".into(),
        }
        .apply(&mut file)
        .unwrap();
        assert!(file.settings().call_defaults.is_empty());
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
        let page = build_page(&["claude".into()], file.settings(), table_catalog);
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
        let page = build_page(&["agy".into()], &settings, table_catalog);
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
    fn opencode_star_reorders_models_list_and_blocking_removes_it() {
        let (_dir, path) = temp_settings(
            r#"{"call_defaults": {"opencode": {"models": ["kenari/glm-5", "opencode/big-pickle"]}}}"#,
        );
        let mut file = SettingsFile::load(&path).unwrap();

        ModelAction::StarModel {
            account: "opencode".into(),
            model: "opencode/big-pickle".into(),
        }
        .apply(&mut file)
        .unwrap();
        assert_eq!(
            file.settings().call_defaults["opencode"].models,
            ["opencode/big-pickle", "kenari/glm-5"]
        );

        ModelAction::SetModelMark {
            account: "opencode".into(),
            model: "opencode/big-pickle".into(),
            mark: ModelPermission::Blocked,
        }
        .apply(&mut file)
        .unwrap();
        assert_eq!(
            file.settings().call_defaults["opencode"].models,
            ["kenari/glm-5"]
        );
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
}
