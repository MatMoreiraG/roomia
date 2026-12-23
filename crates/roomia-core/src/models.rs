//! The models the Settings "Default model" dropdown knows for an account, and what is known about
//! the account's access to each ([`ModelState`]).
//!
//! Roomia refreshes the CLI catalogs at most once an hour. Picker lookups use the resulting
//! snapshot (keeping the last good list when a refresh fails) or the static tables when data is
//! unavailable.

use roomia_platform::fs::FileLock as _;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{
    adapter::{self, Config, Effort},
    adapters::{codex, cursor, devin, opencode},
    plans::{self, CODEX_INCLUDED, OPENCODE_FREE},
    quota::cache_dir,
};

/// How often a CLI model catalog is refreshed.
pub const CATALOG_REFRESH_INTERVAL: TimeDelta = TimeDelta::hours(1);

/// What is known about the account's access to a model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelState {
    /// In the list the account's own CLI gave (cursor, devin, opencode), on a known plan.
    Available,
    /// The plan refuses it ([`plans::refused_on_plan`]); shown, not selectable.
    Locked,
    /// Known from a table or a public catalog, or the plan is unknown; selectable.
    Unconfirmed,
}

/// How capable a model is, from its family or tier name. Agy's Gemini 4 tiers map as Carbon =
/// Opus-class, Neon = Sonnet-class, Hydrogen = Haiku-class. Not [`crate::route::Tier`], which is
/// how hard a task is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelTier {
    Opus,
    Sonnet,
    Haiku,
}

impl ModelTier {
    pub fn label(self) -> &'static str {
        match self {
            Self::Opus => "Opus-class",
            Self::Sonnet => "Sonnet-class",
            Self::Haiku => "Haiku-class",
        }
    }
}

/// One entry of the dropdown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelChoice {
    /// What `call_defaults.<account>.model` stores.
    pub id: String,
    pub label: String,
    /// `Some(true)` free or included in the plan, `Some(false)` paid, `None` not in the research
    /// (see [`plans::model_is_free`]). Cost information only: [`Self::state`] says what can be
    /// picked.
    pub free: Option<bool>,
    pub tier: Option<ModelTier>,
    pub state: ModelState,
    /// Why a locked model cannot be picked, short enough for its row.
    pub reason: Option<&'static str>,
    /// Selecting this model requires an effort-specific id.
    pub effort_in_id: bool,
    /// Effort label and exact callable id when the model id carries the effort.
    pub variants: Vec<(String, String)>,
}

/// The kind of a plan the research knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanKind {
    Free,
    Paid,
}

/// The kind of a plan label such as the one shown after an account name (`Pro`, `AI Pro`,
/// `Free`). `None` for a label this table does not know, such as `AI Plus`.
pub fn plan_kind(plan: &str) -> Option<PlanKind> {
    match plan.trim().to_ascii_lowercase().as_str() {
        "free" => Some(PlanKind::Free),
        "pro" | "plus" | "max" | "ai pro" | "ai ultra" | "ultra" => Some(PlanKind::Paid),
        _ => None,
    }
}

/// The program behind an account name: `claude2` is `claude`. Registered accounts with other names
/// need their service from the account registry instead.
pub fn program_of(account: &str) -> &str {
    account.trim_end_matches(|c: char| c.is_ascii_digit())
}

/// Models agy reported on the paid plan (`swarm models`), plus the Hydrogen model that the free
/// plan has. A Gemini 4 tier is listed by its base name and takes its effort from [`AGY_TIERS`].
/// The Claude ids keep the one effort that was seen: others are not confirmed.
const AGY: [&str; 6] = [
    "gemini-4-carbon",
    "gemini-4-neon",
    "gemini-4-hydrogen",
    "claude-opus-5-5-high",
    "claude-sonnet-5-5-medium",
    "gemini-pro-orchestrator",
];

/// Every effort roomia passes on to claude and codex.
const ALL_EFFORTS: [&str; 5] = [
    Effort::Low.name(),
    Effort::Medium.name(),
    Effort::High.name(),
    Effort::Xhigh.name(),
    Effort::Max.name(),
];

/// Without `max`: what copilot takes for an explicit model (it runs `max` as `xhigh`), and agy's
/// Neon and Hydrogen.
const UP_TO_XHIGH: [&str; 4] = [
    Effort::Low.name(),
    Effort::Medium.name(),
    Effort::High.name(),
    Effort::Xhigh.name(),
];

/// Agy's Gemini 4 tiers and the efforts each one takes. The effort is not a flag: the model agy
/// is called with is `<base>-<effort>`.
const AGY_TIERS: [(&str, &[&str]); 3] = [
    (
        "gemini-4-carbon",
        &[
            Effort::Low.name(),
            Effort::Medium.name(),
            Effort::High.name(),
        ],
    ),
    ("gemini-4-neon", &UP_TO_XHIGH),
    ("gemini-4-hydrogen", &UP_TO_XHIGH),
];

fn agy_tier(base: &str) -> Option<&'static [&'static str]> {
    AGY_TIERS
        .iter()
        .find(|(name, _)| *name == base)
        .map(|(_, efforts)| *efforts)
}

/// `gemini-4-carbon-medium` -> (`gemini-4-carbon`, `medium`) for a known tier and effort.
pub fn split_agy_model(id: &str) -> Option<(&str, &str)> {
    Catalog::cached("agy", &Config::default()).split_agy_model(id)
}

/// The inverse of [`split_agy_model`].
pub fn compose_agy_model(base: &str, effort: &str) -> Option<String> {
    Catalog::cached("agy", &Config::default()).compose_agy_model(base, effort)
}

/// Efforts from the cached catalog for the primary account, or the built-in table.
pub fn efforts_for(program: &str, model: &str) -> Vec<String> {
    let program = program_of(program.trim());
    Catalog::cached(program, &Config::default()).efforts_for(program, model)
}

fn fallback_efforts(program: &str, model: &str) -> &'static [&'static str] {
    match program {
        "claude" => {
            let name = model.strip_prefix("claude-").unwrap_or(model);
            let known = ["opus", "sonnet", "haiku", "fable"]
                .iter()
                .any(|family| name.starts_with(family));
            if model.is_empty() || known {
                &ALL_EFFORTS
            } else {
                &[]
            }
        }
        "codex" if model.is_empty() || model.starts_with("gpt-") => &ALL_EFFORTS,
        "copilot" if !model.is_empty() && model != "auto" => &UP_TO_XHIGH,
        "agy" => agy_tier(model)
            .or_else(|| {
                let (base, effort) = model.rsplit_once('-')?;
                agy_tier(base).filter(|efforts| efforts.contains(&effort))
            })
            .unwrap_or_default(),
        _ => &[],
    }
}

/// Whether the model has no effort setting, listed or typed.
pub fn takes_no_effort(program: &str, model: &str) -> bool {
    let program = program_of(program.trim());
    Catalog::cached(program, &Config::default()).takes_no_effort(program, model)
}

/// Keep `current` if valid, then prefer medium, low, or the first reported effort.
pub fn fit_effort<'a, T: AsRef<str>>(current: Option<&str>, valid: &'a [T]) -> Option<&'a str> {
    let find = |wanted: &str| {
        valid
            .iter()
            .map(AsRef::as_ref)
            .find(|effort| *effort == wanted)
    };
    current
        .and_then(find)
        .or_else(|| find(Effort::Medium.name()))
        .or_else(|| find(Effort::Low.name()))
        .or_else(|| valid.first().map(AsRef::as_ref))
}

const CLAUDE: [&str; 4] = [
    "claude-opus-5-5",
    "claude-sonnet-5-5",
    "claude-haiku-5-5",
    "claude-fable-5-2",
];

/// The fallback when the CLI list is not available (not installed, logged out, never cached).
fn fallback(program: &str) -> Vec<String> {
    let own = |ids: &[&str]| ids.iter().map(|id| (*id).to_owned()).collect();
    match program {
        "claude" => own(&CLAUDE),
        "codex" => own(&CODEX_INCLUDED),
        "agy" => own(&AGY),
        "opencode" => OPENCODE_FREE
            .iter()
            .map(|id| format!("opencode/{id}"))
            .collect(),
        "copilot" => own(&["auto"]),
        "cursor" => own(&["auto", "composer-2.5"]),
        "devin" => own(&["swe-2-flash", "swe-2-flash-medium", "swe-2", "adaptive"]),
        _ => Vec::new(),
    }
}

/// Whether the list is the one the account's own CLI gives, so that a model in it is available.
/// Codex's is a public catalog, not what the plan includes.
fn lists_the_account(program: &str) -> bool {
    matches!(program, "cursor" | "devin" | "opencode")
}

/// Whether a list the caller read overrides the fallback: only for agents whose CLI or cache
/// gives a real list.
pub fn has_real_list(program: &str) -> bool {
    matches!(program, "agy" | "codex" | "cursor" | "devin" | "opencode")
}

fn tier_of(id: &str) -> Option<ModelTier> {
    let id = id.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|word| id.contains(word));
    if has(&["carbon", "opus"]) {
        Some(ModelTier::Opus)
    } else if has(&["neon", "sonnet"]) {
        Some(ModelTier::Sonnet)
    } else if has(&["hydrogen", "haiku"]) {
        Some(ModelTier::Haiku)
    } else {
        None
    }
}

/// Words of a model id whose spelling is not just a capital first letter.
const SPELLINGS: [(&str, &str); 6] = [
    ("deepseek", "DeepSeek"),
    ("glm", "GLM"),
    ("gpt", "GPT"),
    ("mimo", "MiMo"),
    ("minimax", "MiniMax"),
    ("swe", "SWE"),
];

/// The part of a model id after its provider prefix: `opencode/big-pickle` -> `big-pickle`.
pub fn last_segment(id: &str) -> &str {
    id.rsplit(['/', '\\'])
        .find(|segment| !segment.is_empty())
        .unwrap_or(id)
}

fn word(part: &str) -> String {
    let lower = part.to_ascii_lowercase();
    if let Some((_, spelled)) = SPELLINGS.iter().find(|(from, _)| *from == lower) {
        return (*spelled).to_owned();
    }
    let mut chars = part.chars();
    match chars.next() {
        // `v4.1` and `o3` are written that way.
        Some('v' | 'o') if chars.clone().next().is_some_and(|c| c.is_ascii_digit()) => {
            part.to_owned()
        }
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// The short name of a model id, for what the user reads: `claude-opus-5-5` -> `Opus 5.5`,
/// `gemini-4-carbon-high` -> `Gemini 4 Carbon (high)`, `opencode/deepseek-v4.1-flash-free` ->
/// `DeepSeek v4.1 Flash`. Storage, logs and job records keep the id. Never empty; text that
/// already has spaces is a name, not an id, and is kept.
pub fn display_name(id: &str) -> String {
    let id = id.trim();
    if id.is_empty() {
        return "unknown".to_owned();
    }
    if id.contains(char::is_whitespace) {
        return id.to_owned();
    }
    let name = last_segment(id);
    // A context window such as `[1m]` stays after the name.
    let (name, window) = name.split_at(name.find('[').unwrap_or(name.len()));
    let lower = name.to_ascii_lowercase();
    let name = ["-free", ":free"]
        .iter()
        .find_map(|suffix| lower.strip_suffix(suffix))
        .map_or(name, |rest| &name[..rest.len()]);
    let mut parts: Vec<&str> = name.split('-').filter(|part| !part.is_empty()).collect();
    let family = parts.first().map(|part| part.to_ascii_lowercase());
    let family = family.as_deref().unwrap_or_default();
    if family == "claude" && parts.len() > 1 {
        parts.remove(0);
    }
    let mut words: Vec<String> = Vec::new();
    let mut after_number = false;
    let mut effort = None;
    for part in parts {
        // Short numbers next to each other are a version; a long one is a date.
        let number = part.len() <= 2 && part.chars().all(|c| c.is_ascii_digit());
        if number
            && after_number
            && let Some(last) = words.last_mut()
        {
            last.push('.');
            last.push_str(part);
            continue;
        }
        after_number = number;
        // Elsewhere `max` is part of the model's name (`gpt-5.1-codex-max`).
        let is_effort = matches!(part, "low" | "medium" | "high" | "xhigh")
            || (part == "max" && matches!(family, "claude" | "gemini" | "swe"));
        if is_effort && !words.is_empty() {
            effort = Some(part);
        } else {
            words.push(word(part));
        }
    }
    if words.is_empty() {
        return id.to_owned();
    }
    let mut label = words.join(" ");
    if let Some(effort) = effort {
        label.push_str(&format!(" ({effort})"));
    }
    if !window.is_empty() {
        label.push_str(&format!(" {window}"));
    }
    label
}

fn choice(program: &str, plan: &str, id: &str, confirmed: bool) -> ModelChoice {
    let (state, reason) = if plans::refused_on_plan(plan, program, id) {
        (ModelState::Locked, Some("not in the Free plan"))
    } else if confirmed {
        (ModelState::Available, None)
    } else {
        (ModelState::Unconfirmed, None)
    };
    // The effort has its own dropdown, so agy's labels leave it out.
    let name = if program == "agy" {
        ALL_EFFORTS
            .iter()
            .find_map(|effort| id.strip_suffix(effort)?.strip_suffix('-'))
            .unwrap_or(id)
    } else {
        id
    };
    ModelChoice {
        id: id.to_owned(),
        label: display_name(name),
        effort_in_id: program == "agy" && agy_tier(id).is_some(),
        variants: if program == "agy" {
            agy_tier(id)
                .into_iter()
                .flatten()
                .map(|effort| ((*effort).to_owned(), format!("{id}-{effort}")))
                .collect()
        } else {
            Vec::new()
        },
        free: plans::model_is_free(program, id),
        tier: tier_of(id),
        state,
        reason,
    }
}

/// Models known for the program behind `agent`, from the primary cache or the fallback table.
pub fn models_for(agent: &str, plan: &str) -> Vec<ModelChoice> {
    let program = program_of(agent.trim());
    Catalog::cached(program, &Config::default()).choices(program, plan)
}

/// Like [`models_for`], with the ids of an available CLI list.
pub fn models_for_listed(agent: &str, plan: &str, listed: &[String]) -> Vec<ModelChoice> {
    let program = program_of(agent.trim());
    let plan = plan.trim();
    let live = has_real_list(program) && listed.iter().any(|id| !id.trim().is_empty());
    let confirmed = live && lists_the_account(program) && plan_kind(plan).is_some();
    let ids = if live {
        listed.to_vec()
    } else {
        fallback(program)
    };
    let mut seen = Vec::new();
    let mut models = Vec::new();
    for id in &ids {
        let id = id.trim();
        if id.is_empty() || seen.contains(&id) {
            continue;
        }
        seen.push(id);
        models.push(choice(program, plan, id, confirmed));
    }
    models
}

/// A snapshot of the models and efforts reported by a CLI.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct Catalog {
    entries: Vec<CatalogModel>,
}

/// One account's catalog together with its freshness and the last refresh error, if any.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CatalogSnapshot {
    pub catalog: Catalog,
    /// Timestamp of the last successful refresh.
    pub updated_at: Option<DateTime<Utc>>,
    /// Timestamp of the last refresh attempt (success or failure), used for the hourly throttle.
    pub attempted_at: Option<DateTime<Utc>>,
    /// Error text from the latest failed or empty refresh attempt.
    pub error: Option<String>,
    /// True only when the latest refresh for this agent succeeded with a non-empty list.
    pub refreshed: bool,
}

impl CatalogSnapshot {
    /// True when no refresh attempt has happened within [`CATALOG_REFRESH_INTERVAL`].
    pub fn is_stale(&self, now: DateTime<Utc>) -> bool {
        !self
            .attempted_at
            .or(self.updated_at)
            .is_some_and(|at| at <= now && now - at < CATALOG_REFRESH_INTERVAL)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct CatalogModel {
    pub id: String,
    pub label: Option<String>,
    pub efforts: Vec<String>,
    pub variants: Vec<(String, String)>,
    #[serde(default)]
    pub requires_variant: bool,
    #[serde(default)]
    pub hidden: bool,
}

impl Catalog {
    pub(crate) fn from_entries(entries: Vec<CatalogModel>) -> Option<Self> {
        (!entries.is_empty()).then_some(Self { entries })
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Refresh a supported account's picker catalog if the cached attempt is an hour old.
    pub fn load(program: &str, config: &Config) -> Self {
        Self::load_snapshot(program, config).catalog
    }

    /// Read the account catalog without running a CLI.
    pub fn cached(program: &str, config: &Config) -> Self {
        if cfg!(test) {
            return Self::default();
        }
        Self::cached_snapshot(program, config).catalog
    }

    /// Refresh a supported account's picker catalog if the cached attempt is an hour old,
    /// returning the last good list along with its update timestamp and any refresh error.
    pub fn load_snapshot(program: &str, config: &Config) -> CatalogSnapshot {
        match program {
            "agy" | "codex" => {
                let mut cmd = catalog_command(program, config);
                let parse = if program == "agy" {
                    cmd.arg("models");
                    parse_agy
                } else {
                    cmd.args(["debug", "models"]);
                    codex::parse_debug_models
                };
                // Codex runs in its account folder: in the sandbox, like a call.
                let dir = (program == "codex")
                    .then(|| catalog_dir(program, config))
                    .flatten();
                update_cache::<CatalogCache<Self>>(&catalog_path(program, config), |cache| {
                    cache.refresh_result(Utc::now(), || {
                        let (cmd, _sandbox) =
                            adapter::account_sandbox(cmd, program, dir.as_deref(), None)
                                .map_err(|error| format!("{error:#}"))?;
                        capture_catalog_result(cmd, parse, CATALOG_TIMEOUT)
                    })
                })
                .into_snapshot(Clone::clone)
            }
            "cursor" => {
                let path = cache_dir(&config.home).join("cursor-models.json");
                let mut cmd = Command::new(cursor::CLI);
                cmd.arg("--list-models")
                    .env("NO_COLOR", "1")
                    .env_remove("CURSOR_API_KEY");
                crate::adapter::restrict_for(&mut cmd, "cursor");
                update_cache::<CatalogCache<Vec<String>>>(&path, |cache| {
                    cache.refresh_result(Utc::now(), || {
                        capture_catalog_result(cmd, parse_cursor, CATALOG_TIMEOUT)
                    })
                })
                .into_snapshot(|ids| catalog_from_ids(ids))
            }
            "devin" => {
                let catalog = devin::picker_catalog(&config.home, true).unwrap_or_default();
                let meta: CatalogMeta =
                    read_cache(&cache_dir(&config.home).join("devin-models.json"));
                meta.into_snapshot(catalog)
            }
            "opencode" => {
                let catalog = opencode::picker_catalog(config, true).unwrap_or_default();
                let path = account_cache(&config.home, config.config_dir.as_deref())
                    .join("opencode-models.json");
                let meta: OpencodeCatalogMeta = read_cache(&path);
                meta.picker.into_snapshot(catalog)
            }
            _ => CatalogSnapshot::default(),
        }
    }

    /// Read the account's cached catalog snapshot without running a CLI.
    pub fn cached_snapshot(program: &str, config: &Config) -> CatalogSnapshot {
        match program {
            "agy" | "codex" => read_cache::<CatalogCache<Self>>(&catalog_path(program, config))
                .into_snapshot(Clone::clone),
            "cursor" => {
                let path = cache_dir(&config.home).join("cursor-models.json");
                read_cache::<CatalogCache<Vec<String>>>(&path)
                    .into_snapshot(|ids| catalog_from_ids(ids))
            }
            "devin" => {
                let catalog = devin::picker_catalog(&config.home, false).unwrap_or_default();
                let meta: CatalogMeta =
                    read_cache(&cache_dir(&config.home).join("devin-models.json"));
                meta.into_snapshot(catalog)
            }
            "opencode" => {
                let catalog = opencode::picker_catalog(config, false).unwrap_or_default();
                let path = account_cache(&config.home, config.config_dir.as_deref())
                    .join("opencode-models.json");
                let meta: OpencodeCatalogMeta = read_cache(&path);
                meta.picker.into_snapshot(catalog)
            }
            _ => CatalogSnapshot::default(),
        }
    }

    pub fn choices(&self, program: &str, plan: &str) -> Vec<ModelChoice> {
        if self.entries.iter().all(|entry| entry.hidden) {
            return models_for_listed(program, plan, &[]);
        }
        let confirmed = lists_the_account(program) && plan_kind(plan).is_some();
        self.entries
            .iter()
            .filter(|entry| !entry.hidden)
            .map(|entry| {
                let mut choice = choice(program, plan, &entry.id, confirmed);
                if let Some(label) = &entry.label {
                    choice.label.clone_from(label);
                }
                choice.variants.clone_from(&entry.variants);
                choice.effort_in_id = entry.requires_variant;
                choice
            })
            .collect()
    }

    fn find(&self, model: &str) -> Option<&CatalogModel> {
        self.entries
            .iter()
            .find(|entry| entry.id == model || entry.variants.iter().any(|(_, id)| id == model))
    }

    pub fn reported_efforts(&self, model: &str) -> Option<&[String]> {
        self.find(model).map(|entry| entry.efforts.as_slice())
    }

    fn accepts_agy_effort(&self, base: &str, effort: &str) -> bool {
        self.entries
            .iter()
            .find(|entry| entry.id == base)
            .map_or_else(
                || agy_tier(base).is_some_and(|efforts| efforts.contains(&effort)),
                |entry| entry.efforts.iter().any(|known| known == effort),
            )
    }

    fn split_agy_model<'a>(&self, id: &'a str) -> Option<(&'a str, &'a str)> {
        let (base, effort) = id.trim().rsplit_once('-')?;
        self.accepts_agy_effort(base, effort)
            .then_some((base, effort))
    }

    fn compose_agy_model(&self, base: &str, effort: &str) -> Option<String> {
        self.accepts_agy_effort(base, effort)
            .then(|| format!("{base}-{effort}"))
    }

    pub fn efforts_for(&self, program: &str, model: &str) -> Vec<String> {
        let model = model.trim();
        if let Some(entry) = self.find(model) {
            return entry.efforts.clone();
        }
        if program == "agy"
            && let Some((base, _)) = model.rsplit_once('-')
            && self
                .find(base)
                .is_some_and(|entry| !entry.variants.is_empty())
        {
            return Vec::new();
        }
        fallback_efforts(program, model)
            .iter()
            .map(|effort| (*effort).to_owned())
            .collect()
    }

    pub fn takes_no_effort(&self, program: &str, model: &str) -> bool {
        let model = model.trim();
        if let Some(entry) = self.find(model) {
            return entry.efforts.is_empty();
        }
        (program == "agy" && model == "gemini-pro-orchestrator")
            || !Config::takes_effort(program, Some(model).filter(|model| !model.is_empty()))
    }
}

pub(crate) fn model_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':' | '@'))
}

fn parse_agy(text: &str) -> Option<Catalog> {
    let mut entries: Vec<CatalogModel> = Vec::new();
    for line in text
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.is_empty())
    {
        if line == "Fetching available models..." {
            continue;
        }
        let (id, label) = line.split_once('\t')?;
        if !model_id(id) || label.trim().is_empty() {
            return None;
        }
        // Gemini tiers spell the effort in both the UID and the trailing parenthesized label.
        // Claude UIDs and orchestrators stay standalone, as in the built-in list.
        let variant = id.rsplit_once('-').filter(|(base, effort)| {
            base.starts_with("gemini-")
                && !base.starts_with("gemini-pro-orchestrator")
                && (ALL_EFFORTS.contains(effort)
                    || label.rsplit_once(" (").is_some_and(|(_, suffix)| {
                        suffix
                            .strip_suffix(')')
                            .is_some_and(|name| name.eq_ignore_ascii_case(effort))
                    }))
        });
        if let Some((base, effort)) = variant {
            let entry = catalog_entry(&mut entries, base);
            if !entry.efforts.iter().any(|known| known == effort) {
                entry.label = Some(
                    label
                        .rsplit_once(" (")
                        .map_or_else(|| display_name(base), |(name, _)| name.to_owned()),
                );
                entry.requires_variant = true;
                entry.efforts.push(effort.to_owned());
                entry.variants.push((effort.to_owned(), id.to_owned()));
            }
        } else {
            catalog_entry(&mut entries, id).label = Some(label.to_owned());
        }
    }
    Catalog::from_entries(entries)
}

pub(crate) fn catalog_entry<'a>(
    entries: &'a mut Vec<CatalogModel>,
    id: &str,
) -> &'a mut CatalogModel {
    let index = entries
        .iter()
        .position(|entry| entry.id == id)
        .unwrap_or_else(|| {
            entries.push(CatalogModel {
                id: id.to_owned(),
                ..CatalogModel::default()
            });
            entries.len() - 1
        });
    &mut entries[index]
}

fn catalog_path(program: &str, config: &Config) -> PathBuf {
    let account = config.config_dir.as_deref().filter(|_| program == "codex");
    account_cache(&config.home, account).join(format!("{program}-models.json"))
}

pub(crate) fn account_cache(home: &Path, account: Option<&Path>) -> PathBuf {
    let cache = cache_dir(home);
    account.map_or_else(
        || cache.clone(),
        |dir| cache.join("accounts").join(crate::state::path_digest(dir)),
    )
}

/// The folder a catalog command runs its CLI in.
fn catalog_dir(program: &str, config: &Config) -> Option<PathBuf> {
    if program == "codex" {
        config
            .config_dir
            .clone()
            .or_else(|| crate::quota::primary_dir(program))
    } else {
        config.config_dir.clone()
    }
}

pub(crate) fn catalog_command(program: &str, config: &Config) -> Command {
    let mut cmd = adapter::login_check_command(program.as_ref());
    // Use only the account directory. Config::env may carry sign-in variables for calls.
    Config {
        config_dir: catalog_dir(program, config),
        ..Config::default()
    }
    .env_args(&mut cmd, program);
    if program == "codex" {
        cmd.current_dir(std::env::temp_dir());
    }
    cmd.env("NO_COLOR", "1");
    cmd
}

pub(crate) const CATALOG_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) fn capture_catalog<T>(
    cmd: Command,
    parse: impl FnOnce(&str) -> Option<T>,
    timeout: Duration,
) -> Option<T> {
    capture_catalog_result(cmd, parse, timeout).ok()
}

pub(crate) fn capture_catalog_result<T>(
    cmd: Command,
    parse: impl FnOnce(&str) -> Option<T>,
    timeout: Duration,
) -> Result<T, String> {
    let output =
        adapter::capture_model_catalog(cmd, timeout).map_err(|error| format!("{error:#}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.lines().map(str::trim).find(|line| !line.is_empty());
        return Err(match (detail, output.status.code()) {
            (Some(line), _) => line.to_owned(),
            (None, Some(code)) => format!("exited with status {code}"),
            (None, None) => "command failed".to_owned(),
        });
    }
    let stdout =
        std::str::from_utf8(&output.stdout).map_err(|_| "invalid UTF-8 output".to_owned())?;
    parse(stdout).ok_or_else(|| "returned no models".to_owned())
}

fn parse_cursor(text: &str) -> Option<Vec<String>> {
    let models = cursor::parse_models(text);
    (!models.is_empty()).then_some(models)
}

fn catalog_from_ids(ids: &[String]) -> Catalog {
    let entries = ids
        .iter()
        .map(|id| CatalogModel {
            id: id.clone(),
            ..CatalogModel::default()
        })
        .collect();
    Catalog::from_entries(entries).unwrap_or_default()
}

pub(crate) trait CatalogData {
    fn is_empty_data(&self) -> bool;
}

impl CatalogData for Catalog {
    fn is_empty_data(&self) -> bool {
        self.entries.is_empty()
    }
}

impl<E> CatalogData for Vec<E> {
    fn is_empty_data(&self) -> bool {
        self.is_empty()
    }
}

#[derive(Default, Deserialize)]
struct CatalogMeta {
    read_at: Option<DateTime<Utc>>,
    #[serde(default)]
    updated_at: Option<DateTime<Utc>>,
    #[serde(default)]
    failed: bool,
    #[serde(default)]
    error: Option<String>,
}

impl CatalogMeta {
    fn into_snapshot(self, catalog: Catalog) -> CatalogSnapshot {
        let has_models = !catalog.is_empty();
        let updated_at = self.updated_at.or_else(|| {
            (!self.failed && has_models)
                .then_some(self.read_at)
                .flatten()
        });
        let error = self.failed.then(|| {
            self.error
                .unwrap_or_else(|| "could not read models".to_owned())
        });
        CatalogSnapshot {
            catalog,
            updated_at,
            attempted_at: self.read_at,
            error,
            refreshed: !self.failed && has_models,
        }
    }
}

#[derive(Default, Deserialize)]
struct OpencodeCatalogMeta {
    #[serde(default)]
    picker: CatalogMeta,
}

#[derive(Default, Deserialize, Serialize)]
pub(crate) struct CatalogCache<T> {
    read_at: Option<DateTime<Utc>>,
    #[serde(default)]
    updated_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub models: T,
    #[serde(default)]
    failed: bool,
    #[serde(default)]
    error: Option<String>,
}

impl<T: Default + CatalogData> CatalogCache<T> {
    pub fn refresh(&mut self, now: DateTime<Utc>, fetch: impl FnOnce() -> Option<T>) -> bool {
        self.refresh_result(now, || {
            fetch().ok_or_else(|| "could not read models".to_owned())
        })
    }

    pub fn refresh_result(
        &mut self,
        now: DateTime<Utc>,
        fetch: impl FnOnce() -> Result<T, String>,
    ) -> bool {
        if self
            .read_at
            .is_some_and(|at| at <= now && now - at < CATALOG_REFRESH_INTERVAL)
        {
            return false;
        }
        // Preserve the successful timestamp for cache files written before `updated_at` existed.
        if self.updated_at.is_none() && !self.failed && !self.models.is_empty_data() {
            self.updated_at = self.read_at;
        }
        match fetch() {
            Ok(models) if !models.is_empty_data() => {
                self.models = models;
                self.updated_at = Some(now);
                self.failed = false;
                self.error = None;
            }
            Ok(_) => {
                self.failed = true;
                self.error = Some("returned no models".to_owned());
            }
            Err(error) => {
                self.failed = true;
                self.error = Some(error);
            }
        }
        self.read_at = Some(now);
        true
    }

    /// Returns the last good list whenever one is present, even if a later refresh failed.
    pub fn current(&self) -> Option<&T> {
        (!self.models.is_empty_data()).then_some(&self.models)
    }

    pub fn updated_at(&self) -> Option<DateTime<Utc>> {
        self.updated_at.or_else(|| {
            (!self.failed && !self.models.is_empty_data())
                .then_some(self.read_at)
                .flatten()
        })
    }

    pub fn last_error(&self) -> Option<&str> {
        self.failed
            .then(|| self.error.as_deref().unwrap_or("could not read models"))
    }

    pub(crate) fn into_snapshot(self, to_catalog: impl FnOnce(&T) -> Catalog) -> CatalogSnapshot {
        let catalog = self.current().map(to_catalog).unwrap_or_default();
        let has_models = !catalog.is_empty();
        let updated_at = self.updated_at();
        let error = self.last_error().map(str::to_owned);
        CatalogSnapshot {
            catalog,
            updated_at,
            attempted_at: self.read_at,
            error,
            refreshed: !self.failed && has_models,
        }
    }

    /// A cache filled by a read made elsewhere, so its next refresh is an hour away.
    pub fn fetched(now: DateTime<Utc>, models: T) -> Self {
        let has_models = !models.is_empty_data();
        Self {
            read_at: Some(now),
            updated_at: has_models.then_some(now),
            models,
            failed: !has_models,
            error: (!has_models).then(|| "returned no models".to_owned()),
        }
    }

    pub fn is_unread(&self) -> bool {
        self.read_at.is_none()
    }
}

pub(crate) fn read_cache<T: Default + DeserializeOwned>(path: &Path) -> T {
    crate::state::read_json(path).unwrap_or_default()
}

/// Update the same JSON file atomically, serializing refreshes across Roomia processes.
pub(crate) fn update_cache<T: Default + DeserializeOwned + Serialize>(
    path: &Path,
    update: impl FnOnce(&mut T) -> bool,
) -> T {
    let lock = path.with_extension("lock");
    let guard = path.parent().and_then(|parent| {
        fs::create_dir_all(parent).ok()?;
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(lock)
            .ok()?;
        file.lock_file().ok()?;
        Some(file)
    });
    let mut cache = read_cache(path);
    if guard.is_some()
        && update(&mut cache)
        && let Ok(bytes) = serde_json::to_vec(&cache)
    {
        let _ = crate::room::atomic_write(path, &bytes);
    }
    cache
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(models: &[ModelChoice]) -> Vec<&str> {
        models.iter().map(|model| model.id.as_str()).collect()
    }

    #[test]
    fn agy_groups_gemini_tiers_and_keeps_orchestrator_ids() {
        let catalog = parse_agy(
            "Fetching available models...\n\
             gemini-4-carbon-medium\tGemini 4 Carbon (Medium)\n\
             gemini-4-carbon-low\tGemini 4 Carbon (Low)\n\
             gemini-4-carbon-high\tGemini 4 Carbon (High)\n\
             gemini-4-neon-low\tGemini 4 Neon (Low)\n\
             gemini-4-neon-medium\tGemini 4 Neon (Medium)\n\
             gemini-4-neon-high\tGemini 4 Neon (High)\n\
             gemini-4-neon-xhigh\tGemini 4 Neon (Xhigh)\n\
             gemini-4-hydrogen-low\tGemini 4 Hydrogen (Low)\n\
             gemini-4-hydrogen-medium\tGemini 4 Hydrogen (Medium)\n\
             gemini-4-hydrogen-high\tGemini 4 Hydrogen (High)\n\
             gemini-4-hydrogen-xhigh\tGemini 4 Hydrogen (Xhigh)\n\
             gemini-5-argon-turbo\tGemini 5 Argon (Turbo)\n\
             claude-opus-5-5-high\tClaude Opus 5.5 (High)\n\
             gemini-pro-orchestrator-neon\tGemini Pro Orchestrator Neon\n\
             gemini-pro-orchestrator\tGemini Pro Orchestrator\n\
             gemini-pro-orchestrator-argon\tGemini Pro Orchestrator Argon\n",
        )
        .unwrap();
        let choices = catalog.choices("agy", "AI Pro");
        assert_eq!(
            ids(&choices),
            [
                "gemini-4-carbon",
                "gemini-4-neon",
                "gemini-4-hydrogen",
                "gemini-5-argon",
                "claude-opus-5-5-high",
                "gemini-pro-orchestrator-neon",
                "gemini-pro-orchestrator",
                "gemini-pro-orchestrator-argon"
            ]
        );
        assert_eq!(choices[0].label, "Gemini 4 Carbon");
        assert_eq!(
            choices[3].variants,
            [("turbo".into(), "gemini-5-argon-turbo".into())]
        );
        assert_eq!(
            catalog.efforts_for("agy", "gemini-4-carbon-medium"),
            ["medium", "low", "high"]
        );
        for tier in ["gemini-4-neon", "gemini-4-hydrogen"] {
            assert_eq!(catalog.efforts_for("agy", tier), UP_TO_XHIGH);
        }
        assert_eq!(
            catalog.split_agy_model("gemini-5-argon-turbo"),
            Some(("gemini-5-argon", "turbo"))
        );
        assert_eq!(
            catalog
                .compose_agy_model("gemini-5-argon", "turbo")
                .as_deref(),
            Some("gemini-5-argon-turbo")
        );
        assert_eq!(
            catalog.compose_agy_model("gemini-5-argon-turbo", "turbo"),
            None
        );
        assert!(
            catalog
                .efforts_for("agy", "gemini-4-carbon-xhigh")
                .is_empty()
        );
        assert!(catalog.takes_no_effort("agy", "gemini-pro-orchestrator-neon"));
        assert!(parse_agy("Fetching available models...\ninvalid").is_none());
    }

    #[test]
    fn codex_catalog_keeps_each_models_own_reasoning_levels() {
        let catalog = codex::parse_debug_models(
            r#"{"models": [
          {"slug": "gpt-6.2-sol", "visibility": "list", "supported_reasoning_levels": [
            {"effort": "low", "description": "Fast"}, {"effort": "ultra"}]},
          {"slug": "gpt-6-sol", "visibility": "list", "supported_reasoning_levels": [
            {"effort": "medium"}, {"effort": "high"}]}
        ]}"#,
        )
        .unwrap();
        assert_eq!(
            ids(&catalog.choices("codex", "Plus")),
            ["gpt-6.2-sol", "gpt-6-sol"]
        );
        assert_eq!(
            catalog.efforts_for("codex", "gpt-6.2-sol"),
            ["low", "ultra"]
        );
        assert_eq!(
            catalog.efforts_for("codex", "gpt-6-sol"),
            ["medium", "high"]
        );
        assert_eq!(catalog.efforts_for("codex", "gpt-other"), ALL_EFFORTS);
        assert!(codex::parse_debug_models(r#"{"models":[{"slug":"gpt-6-sol"}]}"#).is_none());
    }

    #[test]
    fn failed_and_empty_catalog_refreshes_keep_previous_list_and_throttle_hourly()
    -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("agy-models.json");
        let now = Utc::now();
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            "printf 'gemini-5-argon-high\\tGemini 5 Argon (High)\\n'; echo 'auth failed' >&2; exit 1",
        ]);
        let cache = update_cache::<CatalogCache<Catalog>>(&path, |cache| {
            cache.refresh_result(now, || {
                capture_catalog_result(cmd, parse_agy, CATALOG_TIMEOUT)
            })
        });
        assert!(cache.current().is_none());
        assert_eq!(cache.updated_at(), None);
        assert_eq!(cache.last_error(), Some("auth failed"));
        let catalog = cache.current().cloned().unwrap_or_default();
        assert_eq!(
            catalog.choices("agy", "AI Pro"),
            models_for("agy", "AI Pro")
        );
        assert_eq!(
            catalog.efforts_for("agy", "gemini-4-carbon"),
            ["low", "medium", "high"]
        );

        // Throttled within an hour.
        let cache = update_cache::<CatalogCache<Catalog>>(&path, |cache| {
            cache.refresh(now + TimeDelta::minutes(59), || panic!("retried too early"))
        });
        assert!(cache.current().is_none());

        // Allowed after an hour; succeeds and records updated_at.
        let ok_at = now + TimeDelta::hours(1);
        let cache = update_cache::<CatalogCache<Catalog>>(&path, |cache| {
            cache.refresh(ok_at, || {
                parse_agy("gemini-5-argon-high\tGemini 5 Argon (High)")
            })
        });
        assert_eq!(
            cache
                .current()
                .unwrap()
                .efforts_for("agy", "gemini-5-argon"),
            ["high"]
        );
        assert_eq!(cache.updated_at(), Some(ok_at));
        assert_eq!(cache.last_error(), None);

        // Subsequent failed refresh keeps the previous good list, keeps updated_at, and stores the
        // error while marking the snapshot as not refreshed.
        let fail_at = ok_at + TimeDelta::hours(1);
        let cache = update_cache::<CatalogCache<Catalog>>(&path, |cache| {
            cache.refresh_result(fail_at, || Err("network down".to_owned()))
        });
        assert_eq!(
            cache.current().unwrap().choices("agy", "AI Pro")[0].id,
            "gemini-5-argon"
        );
        assert_eq!(cache.updated_at(), Some(ok_at));
        assert_eq!(cache.last_error(), Some("network down"));
        let snap = cache.into_snapshot(Clone::clone);
        assert!(!snap.refreshed);
        assert_eq!(snap.updated_at, Some(ok_at));
        assert_eq!(snap.error.as_deref(), Some("network down"));

        // Empty list after another hour also keeps the previous good list and does not count as a
        // successful refresh.
        let empty_at = fail_at + TimeDelta::hours(1);
        let cache = update_cache::<CatalogCache<Catalog>>(&path, |cache| {
            cache.refresh_result(empty_at, || Ok(Catalog::default()))
        });
        assert_eq!(
            cache.current().unwrap().choices("agy", "AI Pro")[0].id,
            "gemini-5-argon"
        );
        assert_eq!(cache.updated_at(), Some(ok_at));
        assert_eq!(cache.last_error(), Some("returned no models"));
        let snap = cache.into_snapshot(Clone::clone);
        assert!(!snap.refreshed);
        assert_eq!(snap.updated_at, Some(ok_at));
        Ok(())
    }

    #[test]
    fn missing_and_timed_out_catalog_commands_return_no_data() {
        let missing = Command::new("/roomia-test-missing-catalog-command");
        assert!(capture_catalog(missing, parse_agy, CATALOG_TIMEOUT).is_none());

        let mut slow = Command::new("sh");
        slow.args([
            "-c",
            "printf 'gemini-4-carbon-medium\\tGemini 4 Carbon (Medium)\\n'; exec sleep 30",
        ]);
        assert!(capture_catalog(slow, parse_agy, Duration::from_millis(50)).is_none());
    }

    #[test]
    fn agy_ai_pro_lists_every_tier_with_carbon_as_opus_class() {
        let models = models_for("agy", "AI Pro");
        let carbon = models
            .iter()
            .find(|model| model.id == "gemini-4-carbon")
            .expect("carbon is listed");
        assert_eq!(carbon.tier, Some(ModelTier::Opus));
        assert_eq!(carbon.free, Some(false));
        assert_eq!(carbon.label, "Gemini 4 Carbon");
        assert!(carbon.effort_in_id);
        let labels: Vec<&str> = models.iter().map(|model| model.label.as_str()).collect();
        assert_eq!(
            labels,
            [
                "Gemini 4 Carbon",
                "Gemini 4 Neon",
                "Gemini 4 Hydrogen",
                "Opus 5.5",
                "Sonnet 5.5",
                "Gemini Pro Orchestrator"
            ]
        );
        let tier = |name: &str| {
            models
                .iter()
                .find(|model| model.id.contains(name))
                .and_then(|model| model.tier)
        };
        assert_eq!(tier("neon"), Some(ModelTier::Sonnet));
        assert_eq!(tier("hydrogen"), Some(ModelTier::Haiku));
        assert_eq!(models[0].id, "gemini-4-carbon");
        assert!(ids(&models).contains(&"claude-opus-5-5-high"));
        assert_eq!(models.len(), AGY.len());
    }

    fn state_of(models: &[ModelChoice], id: &str) -> ModelState {
        models.iter().find(|model| model.id == id).expect(id).state
    }

    #[test]
    fn a_cli_list_makes_its_models_available() {
        let listed = vec!["swe-2-flash".to_owned(), "mystery".to_owned()];
        for plan in ["Pro", "Free"] {
            let models = models_for_listed("devin", plan, &listed);
            assert_eq!(state_of(&models, "swe-2-flash"), ModelState::Available);
            // A model the research does not know is not refused, so it is not locked.
            assert_eq!(state_of(&models, "mystery"), ModelState::Available);
            assert!(models.iter().all(|model| model.reason.is_none()));
        }
    }

    #[test]
    fn a_free_plan_locks_the_models_it_refuses_and_keeps_them_listed() {
        let models = models_for("agy", "Free");
        assert_eq!(models.len(), AGY.len());
        for model in &models {
            let locked = plans::refused_on_plan("Free", "agy", &model.id);
            assert_eq!(model.state == ModelState::Locked, locked, "{}", model.id);
            assert_eq!(model.reason.is_some(), locked, "{}", model.id);
        }
        assert_eq!(state_of(&models, "gemini-4-carbon"), ModelState::Locked);
        assert_eq!(
            state_of(&models, "gemini-4-hydrogen"),
            ModelState::Unconfirmed
        );
        // A live list does not beat the plan.
        let listed = vec!["composer-2.5".to_owned(), "gpt-5.3-codex".to_owned()];
        let cursor = models_for_listed("cursor", "Free", &listed);
        assert_eq!(state_of(&cursor, "composer-2.5"), ModelState::Available);
        assert_eq!(state_of(&cursor, "gpt-5.3-codex"), ModelState::Locked);
        // A paid plan locks nothing.
        assert!(
            models_for("agy", "AI Pro")
                .iter()
                .all(|model| model.state == ModelState::Unconfirmed)
        );
    }

    #[test]
    fn tables_and_the_codex_catalog_are_unconfirmed() {
        for agent in ["claude", "agy", "copilot", "cursor", "devin", "opencode"] {
            assert!(
                models_for(agent, "Pro")
                    .iter()
                    .all(|model| model.state == ModelState::Unconfirmed),
                "{agent}"
            );
        }
        let listed = vec!["gpt-6.2-sol".to_owned(), "gpt-6-sol".to_owned()];
        let codex = models_for_listed("codex", "Plus", &listed);
        assert_eq!(ids(&codex), ["gpt-6.2-sol", "gpt-6-sol"]);
        assert!(
            codex
                .iter()
                .all(|model| model.state == ModelState::Unconfirmed)
        );
    }

    #[test]
    fn an_unknown_plan_keeps_every_model_unconfirmed() {
        let listed = vec!["auto".to_owned(), "composer-2.5".to_owned()];
        for plan in ["Mystery", "", "AI Plus"] {
            let agy = models_for("agy", plan);
            assert_eq!(agy.len(), AGY.len(), "{plan}");
            let cursor = models_for_listed("cursor", plan, &listed);
            assert_eq!(ids(&cursor), ["auto", "composer-2.5"], "{plan}");
            assert!(
                agy.iter()
                    .chain(&cursor)
                    .all(|model| model.state == ModelState::Unconfirmed),
                "{plan}"
            );
        }
    }

    #[test]
    fn claude_pro_lists_the_families_and_marks_fable_as_not_included() {
        let models = models_for("claude2", "Pro");
        assert_eq!(
            ids(&models),
            [
                "claude-opus-5-5",
                "claude-sonnet-5-5",
                "claude-haiku-5-5",
                "claude-fable-5-2"
            ]
        );
        assert_eq!(models[0].label, "Opus 5.5");
        assert_eq!(models[0].tier, Some(ModelTier::Opus));
        assert_eq!(models[3].free, Some(false));
        assert_eq!(models[3].tier, None);
    }

    #[test]
    fn codex_plus_lists_the_included_models() {
        let models = models_for("codex", "Plus");
        assert_eq!(models.len(), CODEX_INCLUDED.len());
        assert!(models.iter().all(|model| model.free == Some(true)));
    }

    #[test]
    fn unknown_agents_give_nothing() {
        assert!(models_for("nobody", "Pro").is_empty());
        assert!(models_for("local", "Free").is_empty());
        assert!(models_for("", "Pro").is_empty());
        assert_eq!(plan_kind("AI Plus"), None);
        assert_eq!(plan_kind(" free "), Some(PlanKind::Free));
        assert_eq!(plan_kind("AI PRO"), Some(PlanKind::Paid));
    }

    #[test]
    fn a_cli_list_replaces_the_fallback_for_listing_agents_only() {
        let listed: Vec<String> = ["auto", "composer-2.5", "gpt-5.3-codex", "composer-2.5", " "]
            .map(str::to_owned)
            .to_vec();
        let paid = models_for_listed("cursor", "Pro", &listed);
        assert_eq!(ids(&paid), ["auto", "composer-2.5", "gpt-5.3-codex"]);
        // The free plan lists the same ids; only their state differs.
        assert_eq!(
            ids(&models_for_listed("cursor", "Free", &listed)),
            ids(&paid)
        );
        // Claude has no list to read: the caller's ids are ignored.
        assert_eq!(
            models_for_listed("claude", "Pro", &listed),
            models_for("claude", "Pro")
        );
        // An empty list falls back to the table.
        assert_eq!(
            models_for_listed("cursor", "Pro", &[]),
            models_for("cursor", "Pro")
        );
    }

    #[test]
    fn efforts_follow_the_model() {
        let low_to_high = ["low", "medium", "high"];
        let low_to_xhigh = ["low", "medium", "high", "xhigh"];
        assert_eq!(efforts_for("agy", "gemini-4-carbon"), low_to_high);
        // A full id answers for its tier, and Carbon never has xhigh.
        assert_eq!(efforts_for("agy", "gemini-4-carbon-medium"), low_to_high);
        assert_eq!(efforts_for("agy", "gemini-4-neon"), low_to_xhigh);
        assert_eq!(efforts_for("agy", "gemini-4-hydrogen"), low_to_xhigh);
        for model in [
            "",
            "my-model",
            "gemini-4-carbon-xhigh",
            "claude-opus-5-5-high",
            "gemini-pro-orchestrator",
        ] {
            assert!(efforts_for("agy", model).is_empty(), "{model}");
        }
        for model in ["", "claude-opus-5-5", "claude-fable-5-2", "sonnet"] {
            assert_eq!(efforts_for("claude2", model), ALL_EFFORTS, "{model}");
        }
        assert_eq!(efforts_for("codex", "gpt-6-sol"), ALL_EFFORTS);
        assert_eq!(efforts_for("copilot", "gpt-6-sol"), low_to_xhigh);
        for (program, model) in [
            ("claude", "my-model"),
            ("codex", "my-model"),
            ("copilot", "auto"),
            ("opencode", "opencode/big-pickle"),
            ("cursor", "auto"),
            ("devin", "swe-2"),
            ("nobody", "x"),
        ] {
            assert!(efforts_for(program, model).is_empty(), "{program} {model}");
        }
    }

    #[test]
    fn an_unknown_model_keeps_free_text_and_some_agents_take_no_effort() {
        for (program, model) in [
            ("claude", "my-model"),
            ("agy", "my-model"),
            ("agy", ""),
            ("nobody", "x"),
        ] {
            assert!(!takes_no_effort(program, model), "{program} {model}");
        }
        for (program, model) in [
            ("opencode", ""),
            ("cursor", "auto"),
            ("devin", "swe-2"),
            ("copilot", "auto"),
            ("agy", "claude-opus-5-5-high"),
            ("agy", "gemini-pro-orchestrator"),
        ] {
            assert!(takes_no_effort(program, model), "{program} {model}");
        }
    }

    #[test]
    fn an_agy_id_is_composed_and_split() {
        for (base, efforts) in AGY_TIERS {
            for effort in efforts {
                let id = compose_agy_model(base, effort).expect("a valid pair");
                assert_eq!(id, format!("{base}-{effort}"));
                assert_eq!(split_agy_model(&id), Some((base, *effort)));
            }
        }
        assert_eq!(compose_agy_model("gemini-4-carbon", "xhigh"), None);
        assert_eq!(compose_agy_model("claude-opus-5-5", "high"), None);
        for id in [
            "gemini-4-carbon",
            "gemini-4-carbon-xhigh",
            "gemini-4-neon-max",
            "claude-opus-5-5-high",
            "my-model",
            "",
        ] {
            assert_eq!(split_agy_model(id), None, "{id}");
        }
    }

    #[test]
    fn an_effort_that_is_not_valid_falls_to_medium() {
        let carbon = efforts_for("agy", "gemini-4-carbon");
        assert_eq!(fit_effort(Some("low"), &carbon), Some("low"));
        assert_eq!(fit_effort(Some("high"), &carbon), Some("high"));
        assert_eq!(fit_effort(Some("xhigh"), &carbon), Some("medium"));
        assert_eq!(fit_effort(None, &carbon), Some("medium"));
        assert_eq!(fit_effort(Some("high"), &["low"]), Some("low"));
        assert_eq!(fit_effort::<&str>(Some("high"), &[]), None);
    }

    #[test]
    fn display_names_are_short_and_readable() {
        let table = [
            // claude
            ("claude-opus-5-5", "Opus 5.5"),
            ("claude-sonnet-5-5", "Sonnet 5.5"),
            ("claude-haiku-5-5", "Haiku 5.5"),
            ("claude-fable-5-2", "Fable 5.2"),
            ("claude-opus-5-5[1m]", "Opus 5.5 [1m]"),
            // codex
            ("gpt-6.1-sol", "GPT 6.1 Sol"),
            ("gpt-6-sol", "GPT 6 Sol"),
            ("gpt-6-luna", "GPT 6 Luna"),
            ("gpt-6-astra", "GPT 6 Astra"),
            ("gpt-5.6-sol", "GPT 5.6 Sol"),
            ("gpt-5.6-luna", "GPT 5.6 Luna"),
            ("gpt-5.5", "GPT 5.5"),
            ("gpt-5.1-codex-max", "GPT 5.1 Codex Max"),
            // agy
            ("gemini-4-carbon-high", "Gemini 4 Carbon (high)"),
            ("gemini-4-neon-xhigh", "Gemini 4 Neon (xhigh)"),
            ("gemini-4-hydrogen-high", "Gemini 4 Hydrogen (high)"),
            ("claude-opus-5-5-high", "Opus 5.5 (high)"),
            ("claude-sonnet-5-5-medium", "Sonnet 5.5 (medium)"),
            ("gemini-pro-orchestrator", "Gemini Pro Orchestrator"),
            // cursor and copilot
            ("auto", "Auto"),
            ("composer-2.5", "Composer 2.5"),
            // devin
            ("swe-2-flash", "SWE 2 Flash"),
            ("swe-2-flash-medium", "SWE 2 Flash (medium)"),
            ("swe-2", "SWE 2"),
            ("adaptive", "Adaptive"),
            // opencode
            ("opencode/deepseek-v4.1-flash-free", "DeepSeek v4.1 Flash"),
            ("opencode/big-pickle", "Big Pickle"),
            ("opencode/jev-1.13-free", "Jev 1.13"),
            ("opencode/tinsel-alpha-free", "Tinsel Alpha"),
            ("opencode/tidepool-alpha-free", "Tidepool Alpha"),
            ("opencode/seaglass-alpha-free", "Seaglass Alpha"),
            ("opencode/iceman-free", "Iceman"),
            ("openrouter/moonshot/kimi-k3.1-pro:free", "Kimi K3.1 Pro"),
            // unknown
            ("vendor/mystery_model", "Mystery_model"),
            ("llama3:8b", "Llama3:8b"),
            // not ids, or nothing left to show
            ("Opus (1M context)", "Opus (1M context)"),
            ("-free", "-free"),
            ("/", "/"),
            ("  ", "unknown"),
        ];
        for (id, name) in table {
            assert_eq!(display_name(id), name, "{id}");
        }
    }
}
