//! Selectable meeting participants built from the account catalogs, model permissions,
//! effort options, room pins and OpenCode provider availability that Settings already reads.
//! No GPUI types.

#![allow(dead_code)]

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use chrono::{DateTime, Utc};
use roomia_core::{
    accounts,
    adapter::{Config, Effort},
    adapters::opencode::ProviderClass,
    instances::Agent,
    meeting::Seat,
    models::fit_effort,
    quota::{self, FreeAllowance, ProviderState, ProviderStatus},
    settings::{ModelPermission, Settings},
    view::AccountQuota,
};

use super::settings_models::{self, AccountCatalog, PermissionRow, PinState};

/// Availability snapshot for one OpenCode provider (such as `groq` or `nvidia`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenCodeProviderAvailability {
    pub name: String,
    pub state: ProviderState,
    pub class: ProviderClass,
    pub last_try_failed: bool,
    pub zero_cost_models: Vec<String>,
}

impl From<&ProviderStatus> for OpenCodeProviderAvailability {
    fn from(status: &ProviderStatus) -> Self {
        Self {
            name: status.name.clone(),
            state: status.state.clone(),
            class: status.class,
            last_try_failed: status.last_try_failed,
            zero_cost_models: status.zero_cost_models.clone(),
        }
    }
}

/// Availability snapshot for an OpenCode account: its Zen free allowance and per-provider states.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OpenCodeAvailability {
    pub free_allowance: Option<FreeAllowance>,
    pub providers: Vec<OpenCodeProviderAvailability>,
}

impl OpenCodeAvailability {
    /// Extracts per-account OpenCode availability from room quota snapshots.
    pub fn from_quotas(quotas: &[AccountQuota]) -> BTreeMap<String, Self> {
        let mut by_account = BTreeMap::new();
        for account in quotas
            .iter()
            .filter(|account| account.adapter == Agent::Opencode)
        {
            let entry = Self {
                free_allowance: account.free_allowance.clone(),
                providers: account
                    .providers
                    .iter()
                    .map(OpenCodeProviderAvailability::from)
                    .collect(),
            };
            for name in [&account.account, &account.quota.agent]
                .into_iter()
                .chain(&account.agents)
            {
                by_account.insert(name.clone(), entry.clone());
            }
        }
        by_account
    }
}

/// OpenCode provider metadata attached to a participant running on OpenCode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenCodeProviderInfo {
    /// Provider prefix (e.g. `groq`), or `None` for OpenCode Zen (`opencode/...`).
    pub name: Option<String>,
    pub class: Option<ProviderClass>,
    pub last_try_failed: bool,
    pub zero_cost: bool,
}

/// Whether a meeting participant can currently be selected and run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Availability {
    /// Ready to select and run.
    Available,
    /// Available, though the last OpenCode provider call hit a limit.
    Degraded { provider: String },
    /// Temporarily unavailable until `until` (OpenCode Zen or provider cooldown).
    CooldownUntil {
        provider: Option<String>,
        until: DateTime<Utc>,
    },
    /// OpenCode provider is unavailable without a known return time.
    ProviderUnavailable { provider: String },
    /// OpenCode quota cache could not be read.
    QuotaUnreadable { error: String },
    /// Marked in `settings.json` but absent from the account's refreshed catalog.
    MissingFromCatalog,
    /// Account is reserved (pinned) for another room.
    Reserved { room: PathBuf, reason: String },
}

impl Availability {
    pub fn is_available(&self) -> bool {
        matches!(self, Self::Available | Self::Degraded { .. })
    }
}

/// One selectable or restricted effort level for a participant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffortOption {
    pub id: String,
    pub effort: Option<Effort>,
    pub permission: ModelPermission,
    pub unavailable: bool,
}

impl EffortOption {
    pub fn is_selectable(&self) -> bool {
        self.permission != ModelPermission::Blocked && !self.unavailable && self.effort.is_some()
    }
}

/// One candidate meeting participant combining account, model, permission, efforts and availability.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParticipantOption {
    pub account: String,
    pub program: String,
    /// Exact callable model id, or `None` when the account has no listed models yet.
    pub model: Option<String>,
    pub label: String,
    pub permission: ModelPermission,
    pub availability: Availability,
    pub efforts: Vec<EffortOption>,
    pub default_effort: Option<Effort>,
    pub opencode_provider: Option<OpenCodeProviderInfo>,
    pub pinned: bool,
}

impl ParticipantOption {
    /// Whether this participant may be selected for a meeting seat.
    pub fn is_selectable(&self) -> bool {
        self.permission != ModelPermission::Blocked && self.availability.is_available()
    }

    /// Whether this participant accepts a separate effort setting.
    pub fn takes_effort(&self) -> bool {
        !self.efforts.is_empty()
    }

    /// Effort options that can be chosen for this participant.
    pub fn selectable_efforts(&self) -> impl Iterator<Item = &EffortOption> {
        self.efforts.iter().filter(|effort| effort.is_selectable())
    }

    /// Effective permission for this participant with `effort`, taking the stricter mark
    /// (matching [`roomia_core::call_policy::model_verdict`]).
    pub fn effective_permission(&self, effort: Option<Effort>) -> ModelPermission {
        let Some(effort) = effort else {
            return self.permission;
        };
        let effort_mark = self
            .efforts
            .iter()
            .find(|option| option.effort == Some(effort))
            .map_or(ModelPermission::Ask, |option| option.permission);
        match (self.permission, effort_mark) {
            (ModelPermission::Blocked, _) | (_, ModelPermission::Blocked) => {
                ModelPermission::Blocked
            }
            (ModelPermission::Direct, ModelPermission::Direct) => ModelPermission::Direct,
            _ => ModelPermission::Ask,
        }
    }

    /// Builds a [`Seat`] for this participant with the requested effort (dropped when unsupported).
    pub fn to_seat(&self, effort: Option<Effort>) -> Seat {
        Seat {
            account: self.account.clone(),
            model: self.model.clone(),
            effort: if self.takes_effort() { effort } else { None },
        }
    }
}

/// Why a [`Seat`] is rejected against a [`ParticipantCatalog`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SeatRejection {
    UnknownAccount,
    UnknownModel,
    ModelBlocked,
    Unavailable(Availability),
    EffortNotSupported,
    UnknownEffort,
    EffortBlocked,
    EffortUnavailable,
}

/// Unified list of meeting participants across all known accounts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParticipantCatalog {
    pub participants: Vec<ParticipantOption>,
}

impl ParticipantCatalog {
    /// Combines account catalogs, `settings.json` model permissions, room pins and OpenCode
    /// provider availability into one ordered participant list.
    pub fn build(
        catalogs: &BTreeMap<String, AccountCatalog>,
        settings: &Settings,
        pin_state: &PinState,
        opencode: &BTreeMap<String, OpenCodeAvailability>,
        now: DateTime<Utc>,
    ) -> Self {
        let page = settings_models::build_page_from_catalogs(catalogs, settings, pin_state);
        let mut participants = Vec::new();

        for block in page.accounts {
            let active_reservation = block
                .reservation
                .as_ref()
                .filter(|reservation| !reservation.stale);
            let account_efforts: Vec<EffortOption> = block
                .efforts
                .iter()
                .map(|row| EffortOption {
                    id: row.id.clone(),
                    effort: row.id.parse().ok(),
                    permission: row.effective,
                    unavailable: row.unavailable,
                })
                .collect();
            let opencode_state = (block.program == "opencode")
                .then(|| opencode.get(&block.account))
                .flatten();

            if block.models.is_empty() {
                let (availability, opencode_provider) = resolve_availability(
                    &block.program,
                    None,
                    false,
                    active_reservation,
                    opencode_state,
                    now,
                );
                let efforts = if Config::takes_effort(&block.program, None) {
                    account_efforts.clone()
                } else {
                    Vec::new()
                };
                let default_effort = pick_default_effort(&efforts);
                participants.push(ParticipantOption {
                    account: block.account.clone(),
                    program: block.program.clone(),
                    model: None,
                    label: block.account.clone(),
                    permission: ModelPermission::Direct,
                    availability,
                    efforts,
                    default_effort,
                    opencode_provider,
                    pinned: block.pinned,
                });
                continue;
            }

            for row in &block.models {
                participants.push(build_model_participant(
                    &block.account,
                    &block.program,
                    block.pinned,
                    active_reservation,
                    row,
                    &account_efforts,
                    opencode_state,
                    now,
                ));
            }
        }

        Self { participants }
    }

    pub fn all(&self) -> &[ParticipantOption] {
        &self.participants
    }

    pub fn selectable(&self) -> impl Iterator<Item = &ParticipantOption> {
        self.participants
            .iter()
            .filter(|entry| entry.is_selectable())
    }

    /// Distinct account names in catalog order.
    pub fn accounts(&self) -> Vec<&str> {
        let mut names: Vec<&str> = Vec::new();
        for entry in &self.participants {
            if names.last().copied() != Some(entry.account.as_str()) {
                names.push(entry.account.as_str());
            }
        }
        names
    }

    pub fn for_account<'a>(
        &'a self,
        account: &'a str,
    ) -> impl Iterator<Item = &'a ParticipantOption> {
        self.participants
            .iter()
            .filter(move |entry| entry.account == account)
    }

    /// Looks up a participant by account and optional model id. When `model` is `None`, matches
    /// a default (`model: None`) entry first, otherwise the first selectable entry for `account`
    /// (falling back to the first entry for `account`).
    pub fn find(&self, account: &str, model: Option<&str>) -> Option<&ParticipantOption> {
        match model {
            Some(model_id) => self
                .participants
                .iter()
                .find(|entry| entry.account == account && entry.model.as_deref() == Some(model_id)),
            None => self
                .participants
                .iter()
                .find(|entry| entry.account == account && entry.model.is_none())
                .or_else(|| {
                    self.participants
                        .iter()
                        .find(|entry| entry.account == account && entry.is_selectable())
                })
                .or_else(|| {
                    self.participants
                        .iter()
                        .find(|entry| entry.account == account)
                }),
        }
    }

    /// Validates a [`Seat`] against the catalog's permissions, availability and effort options.
    pub fn validate_seat(&self, seat: &Seat) -> Result<&ParticipantOption, SeatRejection> {
        if !self
            .participants
            .iter()
            .any(|entry| entry.account == seat.account)
        {
            return Err(SeatRejection::UnknownAccount);
        }
        let Some(entry) = self.find(&seat.account, seat.model.as_deref()) else {
            return Err(SeatRejection::UnknownModel);
        };
        if entry.permission == ModelPermission::Blocked {
            return Err(SeatRejection::ModelBlocked);
        }
        if !entry.availability.is_available() {
            return Err(SeatRejection::Unavailable(entry.availability.clone()));
        }
        if let Some(effort) = seat.effort {
            if !entry.takes_effort() {
                return Err(SeatRejection::EffortNotSupported);
            }
            let Some(option) = entry
                .efforts
                .iter()
                .find(|option| option.effort == Some(effort))
            else {
                return Err(SeatRejection::UnknownEffort);
            };
            if option.permission == ModelPermission::Blocked {
                return Err(SeatRejection::EffortBlocked);
            }
            if option.unavailable {
                return Err(SeatRejection::EffortUnavailable);
            }
        }
        Ok(entry)
    }
}

#[allow(clippy::too_many_arguments)]
fn build_model_participant(
    account: &str,
    program: &str,
    pinned: bool,
    reservation: Option<&roomia_core::pin::Reservation>,
    row: &PermissionRow,
    account_efforts: &[EffortOption],
    opencode_state: Option<&OpenCodeAvailability>,
    now: DateTime<Utc>,
) -> ParticipantOption {
    let (availability, opencode_provider) = resolve_availability(
        program,
        Some(&row.id),
        row.unavailable,
        reservation,
        opencode_state,
        now,
    );
    let efforts = if Config::takes_effort(program, Some(&row.id)) {
        account_efforts.to_vec()
    } else {
        Vec::new()
    };
    let default_effort = pick_default_effort(&efforts);
    ParticipantOption {
        account: account.to_owned(),
        program: program.to_owned(),
        model: Some(row.id.clone()),
        label: row.label.clone(),
        permission: row.effective,
        availability,
        efforts,
        default_effort,
        opencode_provider,
        pinned,
    }
}

fn resolve_availability(
    program: &str,
    model: Option<&str>,
    missing_from_catalog: bool,
    reservation: Option<&roomia_core::pin::Reservation>,
    opencode_state: Option<&OpenCodeAvailability>,
    now: DateTime<Utc>,
) -> (Availability, Option<OpenCodeProviderInfo>) {
    let (opencode_availability, opencode_info) = if program == "opencode" {
        let (avail, info) = resolve_opencode(model, opencode_state, now);
        (Some(avail), Some(info))
    } else {
        (None, None)
    };

    let availability = if let Some(res) = reservation {
        Availability::Reserved {
            room: res.room.clone(),
            reason: res.reason.clone(),
        }
    } else if missing_from_catalog {
        Availability::MissingFromCatalog
    } else {
        opencode_availability.unwrap_or(Availability::Available)
    };

    (availability, opencode_info)
}

fn resolve_opencode(
    model: Option<&str>,
    state: Option<&OpenCodeAvailability>,
    now: DateTime<Utc>,
) -> (Availability, OpenCodeProviderInfo) {
    if let Some(provider_name) = model.and_then(quota::model_provider) {
        let status = state.and_then(|avail| {
            avail
                .providers
                .iter()
                .find(|provider| provider.name == provider_name)
        });
        let zero_cost = model.is_some_and(|id| {
            id.ends_with(":free")
                || status
                    .is_some_and(|provider| provider.zero_cost_models.iter().any(|free| free == id))
        });
        let info = OpenCodeProviderInfo {
            name: Some(provider_name.to_owned()),
            class: status.map(|provider| provider.class),
            last_try_failed: status.is_some_and(|provider| provider.last_try_failed),
            zero_cost,
        };
        let availability = match status {
            None => Availability::Available,
            Some(provider) => match &provider.state {
                ProviderState::Until(until) if *until > now => Availability::CooldownUntil {
                    provider: Some(provider.name.clone()),
                    until: *until,
                },
                ProviderState::Unavailable => Availability::ProviderUnavailable {
                    provider: provider.name.clone(),
                },
                ProviderState::Until(_) | ProviderState::Available if provider.last_try_failed => {
                    Availability::Degraded {
                        provider: provider.name.clone(),
                    }
                }
                ProviderState::Until(_) | ProviderState::Available => Availability::Available,
            },
        };
        return (availability, info);
    }

    let info = OpenCodeProviderInfo {
        name: None,
        class: Some(ProviderClass::Free),
        last_try_failed: false,
        zero_cost: true,
    };
    let availability = match state.and_then(|avail| avail.free_allowance.as_ref()) {
        None | Some(FreeAllowance::Open) => Availability::Available,
        Some(FreeAllowance::Until(until)) if *until > now => Availability::CooldownUntil {
            provider: None,
            until: *until,
        },
        Some(FreeAllowance::Until(_)) => Availability::Available,
        Some(FreeAllowance::Unreadable(error)) => Availability::QuotaUnreadable {
            error: error.clone(),
        },
    };
    (availability, info)
}

fn pick_default_effort(efforts: &[EffortOption]) -> Option<Effort> {
    let direct: Vec<&str> = efforts
        .iter()
        .filter(|option| option.is_selectable() && option.permission == ModelPermission::Direct)
        .map(|option| option.id.as_str())
        .collect();
    if let Some(best) = fit_effort(None, &direct)
        && let Ok(effort) = best.parse()
    {
        return Some(effort);
    }
    let allowed: Vec<&str> = efforts
        .iter()
        .filter(|option| option.is_selectable())
        .map(|option| option.id.as_str())
        .collect();
    fit_effort(None, &allowed).and_then(|best| best.parse().ok())
}

/// Reads cached OpenCode availability from disk for each OpenCode account in `catalogs`, without
/// spawning any CLI. Call off the UI thread.
pub fn load_opencode_availability(
    room: Option<&Path>,
    catalogs: &BTreeMap<String, AccountCatalog>,
    now: DateTime<Utc>,
) -> BTreeMap<String, OpenCodeAvailability> {
    if cfg!(test) {
        return BTreeMap::new();
    }
    let registered = accounts::all();
    let mut by_account = BTreeMap::new();
    for (account, catalog) in catalogs {
        if catalog.program != "opencode" {
            continue;
        }
        let config_dir = registered
            .iter()
            .find(|entry| entry.name == *account)
            .map(|entry| entry.dir.clone());
        let config = Config {
            instance: Some(account.clone()),
            config_dir,
            ..Config::default()
        };
        let free_allowance = Some(quota::free_allowance(&config, now));
        let providers = room
            .map(|dir| {
                quota::opencode_providers(&config, dir, now)
                    .iter()
                    .map(OpenCodeProviderAvailability::from)
                    .collect()
            })
            .unwrap_or_default();
        by_account.insert(
            account.clone(),
            OpenCodeAvailability {
                free_allowance,
                providers,
            },
        );
    }
    by_account
}

/// Loads the meeting participant catalog from cached Settings catalogs, room pins and OpenCode
/// provider caches without spawning any CLI. Call off the UI thread.
pub fn load(room: Option<&Path>, settings: &Settings, now: DateTime<Utc>) -> ParticipantCatalog {
    let catalogs = settings_models::cached_catalogs(room, settings);
    let pin_state = settings_models::load_pin_state(room);
    let opencode = load_opencode_availability(room, &catalogs, now);
    ParticipantCatalog::build(&catalogs, settings, &pin_state, &opencode, now)
}

#[cfg(test)]
mod tests {
    use chrono::{TimeDelta, TimeZone};
    use roomia_core::{pin::Reservation, settings::AccountPermissions};

    use super::*;
    use crate::state::settings_models::CatalogEntry;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 29, 20, 0, 0).unwrap()
    }

    fn catalog(program: &str, models: &[(&str, &str)], efforts: &[&str]) -> AccountCatalog {
        AccountCatalog {
            program: program.to_owned(),
            models: models
                .iter()
                .map(|(id, label)| CatalogEntry {
                    id: (*id).to_owned(),
                    label: (*label).to_owned(),
                })
                .collect(),
            efforts: efforts.iter().map(|e| (*e).to_owned()).collect(),
            updated_at: Some(now()),
            attempted_at: Some(now()),
            error: None,
            refreshed: true,
        }
    }

    #[test]
    fn combines_permissions_and_filters_blocked_models_and_efforts() {
        let catalogs = BTreeMap::from([
            (
                "claude".to_owned(),
                catalog(
                    "claude",
                    &[
                        ("claude-sonnet-5-6", "Claude Sonnet 5.6"),
                        ("claude-opus-5-6", "Claude Opus 5.6"),
                    ],
                    &["low", "medium", "high"],
                ),
            ),
            (
                "codex".to_owned(),
                catalog(
                    "codex",
                    &[("gpt-6.3-astra", "GPT-6.3 Astra")],
                    &["low", "medium", "high"],
                ),
            ),
        ]);
        let mut settings = Settings::default();
        settings.model_permissions.insert(
            "claude".to_owned(),
            AccountPermissions {
                models: BTreeMap::from([
                    ("claude-opus-5-6".to_owned(), ModelPermission::Blocked),
                    ("claude-retired".to_owned(), ModelPermission::Direct),
                ]),
                efforts: BTreeMap::from([
                    ("medium".to_owned(), ModelPermission::Blocked),
                    ("high".to_owned(), ModelPermission::Direct),
                ]),
            },
        );

        let built = ParticipantCatalog::build(
            &catalogs,
            &settings,
            &PinState::default(),
            &BTreeMap::new(),
            now(),
        );

        assert_eq!(built.accounts(), vec!["claude", "codex"]);

        let sonnet = built.find("claude", Some("claude-sonnet-5-6")).unwrap();
        assert_eq!(sonnet.permission, ModelPermission::Direct);
        assert!(sonnet.is_selectable());
        // `medium` is blocked, `high` is explicitly Direct, so `high` becomes the default effort.
        assert_eq!(sonnet.default_effort, Some(Effort::High));
        assert_eq!(
            sonnet.effective_permission(Some(Effort::High)),
            ModelPermission::Direct
        );
        assert_eq!(
            sonnet.effective_permission(Some(Effort::Low)),
            ModelPermission::Ask
        );
        assert_eq!(
            sonnet.effective_permission(Some(Effort::Medium)),
            ModelPermission::Blocked
        );

        let opus = built.find("claude", Some("claude-opus-5-6")).unwrap();
        assert_eq!(opus.permission, ModelPermission::Blocked);
        assert!(!opus.is_selectable());

        let retired = built.find("claude", Some("claude-retired")).unwrap();
        assert_eq!(retired.availability, Availability::MissingFromCatalog);
        assert!(!retired.is_selectable());

        let selectable_ids: Vec<_> = built
            .selectable()
            .filter_map(|p| p.model.as_deref())
            .collect();
        assert_eq!(selectable_ids, vec!["claude-sonnet-5-6", "gpt-6.3-astra"]);
    }

    #[test]
    fn enforces_per_model_effort_support_for_copilot_and_agy() {
        let catalogs = BTreeMap::from([
            (
                "agy".to_owned(),
                catalog(
                    "agy",
                    &[("gemini-4-neon-high", "Gemini 4 Neon (high)")],
                    &[],
                ),
            ),
            (
                "copilot".to_owned(),
                catalog(
                    "copilot",
                    &[("auto", "Auto"), ("gpt-6.3-astra", "GPT-6.3 Astra")],
                    &["low", "medium", "high", "xhigh"],
                ),
            ),
        ]);
        let built = ParticipantCatalog::build(
            &catalogs,
            &Settings::default(),
            &PinState::default(),
            &BTreeMap::new(),
            now(),
        );

        let agy = built.find("agy", Some("gemini-4-neon-high")).unwrap();
        assert!(!agy.takes_effort());
        assert_eq!(agy.default_effort, None);
        assert_eq!(
            agy.to_seat(Some(Effort::High)),
            Seat {
                account: "agy".into(),
                model: Some("gemini-4-neon-high".into()),
                effort: None,
            }
        );

        let copilot_auto = built.find("copilot", Some("auto")).unwrap();
        assert!(!copilot_auto.takes_effort());
        assert_eq!(copilot_auto.default_effort, None);

        let copilot_explicit = built.find("copilot", Some("gpt-6.3-astra")).unwrap();
        assert!(copilot_explicit.takes_effort());
        assert_eq!(copilot_explicit.default_effort, Some(Effort::Medium));
    }

    #[test]
    fn maps_opencode_zen_and_provider_availability() {
        let t = now();
        let future = t + TimeDelta::minutes(45);
        let past = t - TimeDelta::minutes(10);
        let catalogs = BTreeMap::from([(
            "opencode".to_owned(),
            catalog(
                "opencode",
                &[
                    ("opencode/deepseek-v4.1-flash-free", "DeepSeek V4.1 Flash"),
                    ("groq/llama-3.3-70b", "Llama 3.3 70B"),
                    ("nvidia/nemotron", "Nemotron"),
                    ("google/gemini-2.5-flash", "Gemini 2.5 Flash"),
                    ("openrouter/model:free", "OpenRouter Free"),
                ],
                &[],
            ),
        )]);
        let opencode = BTreeMap::from([(
            "opencode".to_owned(),
            OpenCodeAvailability {
                free_allowance: Some(FreeAllowance::Until(future)),
                providers: vec![
                    OpenCodeProviderAvailability {
                        name: "groq".into(),
                        state: ProviderState::Until(future),
                        class: ProviderClass::FreeTier,
                        last_try_failed: true,
                        zero_cost_models: vec!["groq/llama-3.3-70b".into()],
                    },
                    OpenCodeProviderAvailability {
                        name: "nvidia".into(),
                        state: ProviderState::Unavailable,
                        class: ProviderClass::FreeTier,
                        last_try_failed: true,
                        zero_cost_models: Vec::new(),
                    },
                    OpenCodeProviderAvailability {
                        name: "google".into(),
                        state: ProviderState::Until(past),
                        class: ProviderClass::FreeTier,
                        last_try_failed: true,
                        zero_cost_models: Vec::new(),
                    },
                ],
            },
        )]);

        let built = ParticipantCatalog::build(
            &catalogs,
            &Settings::default(),
            &PinState::default(),
            &opencode,
            t,
        );

        let zen = built
            .find("opencode", Some("opencode/deepseek-v4.1-flash-free"))
            .unwrap();
        assert_eq!(
            zen.availability,
            Availability::CooldownUntil {
                provider: None,
                until: future,
            }
        );
        assert!(!zen.is_selectable());
        assert_eq!(
            zen.opencode_provider
                .as_ref()
                .and_then(|p| p.name.as_deref()),
            None
        );

        let groq = built.find("opencode", Some("groq/llama-3.3-70b")).unwrap();
        assert_eq!(
            groq.availability,
            Availability::CooldownUntil {
                provider: Some("groq".into()),
                until: future,
            }
        );
        assert!(!groq.is_selectable());
        assert!(groq.opencode_provider.as_ref().unwrap().zero_cost);

        let nvidia = built.find("opencode", Some("nvidia/nemotron")).unwrap();
        assert_eq!(
            nvidia.availability,
            Availability::ProviderUnavailable {
                provider: "nvidia".into(),
            }
        );
        assert!(!nvidia.is_selectable());

        // Expired cooldown with last_try_failed stays selectable as Degraded.
        let google = built
            .find("opencode", Some("google/gemini-2.5-flash"))
            .unwrap();
        assert_eq!(
            google.availability,
            Availability::Degraded {
                provider: "google".into(),
            }
        );
        assert!(google.is_selectable());

        // Unknown provider defaults to Available, and `:free` marks zero_cost.
        let openrouter = built
            .find("opencode", Some("openrouter/model:free"))
            .unwrap();
        assert_eq!(openrouter.availability, Availability::Available);
        assert!(openrouter.is_selectable());
        assert!(openrouter.opencode_provider.as_ref().unwrap().zero_cost);
    }

    #[test]
    fn reservation_blocks_non_stale_accounts_and_keeps_stale_ones_selectable() {
        let catalogs = BTreeMap::from([
            (
                "claude".to_owned(),
                catalog("claude", &[("claude-sonnet-5-6", "Sonnet")], &["medium"]),
            ),
            (
                "codex".to_owned(),
                catalog("codex", &[("gpt-6.3-astra", "Astra")], &["medium"]),
            ),
        ]);
        let mut pin_state = PinState::default();
        pin_state.pinned.insert("claude".into());
        pin_state.reservations.insert(
            "codex".into(),
            Reservation {
                room: PathBuf::from("/rooms/other"),
                reason: "reserved for room other".into(),
                stale: false,
            },
        );

        let built = ParticipantCatalog::build(
            &catalogs,
            &Settings::default(),
            &pin_state,
            &BTreeMap::new(),
            now(),
        );
        let claude = built.find("claude", Some("claude-sonnet-5-6")).unwrap();
        assert!(claude.pinned);
        assert!(claude.is_selectable());

        let codex = built.find("codex", Some("gpt-6.3-astra")).unwrap();
        assert_eq!(
            codex.availability,
            Availability::Reserved {
                room: PathBuf::from("/rooms/other"),
                reason: "reserved for room other".into(),
            }
        );
        assert!(!codex.is_selectable());

        // Stale reservations do not hold.
        pin_state.reservations.get_mut("codex").unwrap().stale = true;
        let rebuilt = ParticipantCatalog::build(
            &catalogs,
            &Settings::default(),
            &pin_state,
            &BTreeMap::new(),
            now(),
        );
        assert!(
            rebuilt
                .find("codex", Some("gpt-6.3-astra"))
                .unwrap()
                .is_selectable()
        );
    }

    #[test]
    fn validate_seat_reports_specific_rejection_reasons() {
        let catalogs = BTreeMap::from([
            (
                "claude".to_owned(),
                catalog(
                    "claude",
                    &[("claude-sonnet-5-6", "Sonnet"), ("claude-opus-5-6", "Opus")],
                    &["low", "medium"],
                ),
            ),
            (
                "opencode".to_owned(),
                catalog("opencode", &[("opencode/free", "Free")], &[]),
            ),
        ]);
        let mut settings = Settings::default();
        settings.model_permissions.insert(
            "claude".to_owned(),
            AccountPermissions {
                models: BTreeMap::from([("claude-opus-5-6".to_owned(), ModelPermission::Blocked)]),
                efforts: BTreeMap::from([("low".to_owned(), ModelPermission::Blocked)]),
            },
        );
        let built = ParticipantCatalog::build(
            &catalogs,
            &settings,
            &PinState::default(),
            &BTreeMap::new(),
            now(),
        );

        assert_eq!(
            built.validate_seat(&Seat {
                account: "missing".into(),
                model: None,
                effort: None,
            }),
            Err(SeatRejection::UnknownAccount)
        );
        assert_eq!(
            built.validate_seat(&Seat {
                account: "claude".into(),
                model: Some("claude-unknown".into()),
                effort: None,
            }),
            Err(SeatRejection::UnknownModel)
        );
        assert_eq!(
            built.validate_seat(&Seat {
                account: "claude".into(),
                model: Some("claude-opus-5-6".into()),
                effort: None,
            }),
            Err(SeatRejection::ModelBlocked)
        );
        assert_eq!(
            built.validate_seat(&Seat {
                account: "claude".into(),
                model: Some("claude-sonnet-5-6".into()),
                effort: Some(Effort::Low),
            }),
            Err(SeatRejection::EffortBlocked)
        );
        assert_eq!(
            built.validate_seat(&Seat {
                account: "claude".into(),
                model: Some("claude-sonnet-5-6".into()),
                effort: Some(Effort::Max),
            }),
            Err(SeatRejection::UnknownEffort)
        );
        assert_eq!(
            built.validate_seat(&Seat {
                account: "opencode".into(),
                model: Some("opencode/free".into()),
                effort: Some(Effort::Medium),
            }),
            Err(SeatRejection::EffortNotSupported)
        );
        assert!(
            built
                .validate_seat(&Seat {
                    account: "claude".into(),
                    model: Some("claude-sonnet-5-6".into()),
                    effort: Some(Effort::Medium),
                })
                .is_ok()
        );
    }

    #[test]
    fn account_without_loaded_models_keeps_default_entry() {
        let catalogs = BTreeMap::from([(
            "codex".to_owned(),
            AccountCatalog {
                program: "codex".into(),
                models: Vec::new(),
                efforts: vec!["medium".into()],
                updated_at: None,
                attempted_at: None,
                error: None,
                refreshed: false,
            },
        )]);
        let built = ParticipantCatalog::build(
            &catalogs,
            &Settings::default(),
            &PinState::default(),
            &BTreeMap::new(),
            now(),
        );
        let entry = built.find("codex", None).unwrap();
        assert_eq!(entry.model, None);
        assert_eq!(entry.permission, ModelPermission::Direct);
        assert_eq!(entry.default_effort, Some(Effort::Medium));
        assert!(entry.is_selectable());
    }
}
