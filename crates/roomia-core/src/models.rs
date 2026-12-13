//! The models the Settings "Default model" dropdown knows for an account, and what is known about
//! the account's access to each ([`ModelState`]).
//!
//! Built from what the room already knows, never from a model call:
//!
//! - the static tables in [`crate::plans`] (`model_is_free` and the lists behind it) and the ids seen
//!   in agy's `swarm models` readings (`tests/fixtures/agy-quota-paid.json`), for agents with no
//!   list the CLI can print for free (claude, agy, copilot, and the fallback of the others);
//! - a list the caller read at no cost (`listed`: codex's `models_cache.json`, `agent --list-models`,
//!   `devin models`, `opencode models`, each cached), for codex, cursor, devin and opencode.
//!
//! [`models_for`] is pure. An unknown agent gives an empty list, and the app then shows the
//! free-text field it had before. An unknown plan keeps every model, all unconfirmed.

use crate::{
    adapter::{Config, Effort},
    plans::{self, CODEX_INCLUDED, OPENCODE_FREE},
};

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
    /// Agy's Gemini 4 tiers: [`Self::id`] is the base model, and the id saved and called is
    /// `<id>-<effort>` ([`compose_agy_model`]).
    pub effort_in_id: bool,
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

fn agy_tier(base: &str) -> Option<(&'static str, &'static [&'static str])> {
    AGY_TIERS.into_iter().find(|(name, _)| *name == base)
}

/// `gemini-4-carbon-medium` -> (`gemini-4-carbon`, `medium`). `None` for any other id, including
/// a tier with an effort it does not take.
pub fn split_agy_model(id: &str) -> Option<(&'static str, &'static str)> {
    let (base, effort) = id.trim().rsplit_once('-')?;
    let (base, efforts) = agy_tier(base)?;
    let effort = efforts.iter().find(|known| **known == effort)?;
    Some((base, effort))
}

/// The inverse of [`split_agy_model`]: `None` when `base` is not a tier or does not take
/// `effort`.
pub fn compose_agy_model(base: &str, effort: &str) -> Option<String> {
    let (base, efforts) = agy_tier(base)?;
    efforts
        .contains(&effort)
        .then(|| format!("{base}-{effort}"))
}

/// The efforts `program` (or an account name) takes with `model`; an empty `model` is the CLI's
/// default. Empty when there is nothing to choose from: the model takes none
/// ([`takes_no_effort`]), or roomia does not know it, and then any text stays valid.
pub fn efforts_for(program: &str, model: &str) -> Vec<&'static str> {
    let model = model.trim();
    let efforts: &[&str] = match program_of(program.trim()) {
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
        "agy" => {
            let base = split_agy_model(model).map_or(model, |(base, _)| base);
            agy_tier(base).map_or(&[], |(_, efforts)| efforts)
        }
        _ => &[],
    };
    efforts.to_vec()
}

/// Whether `program` has no effort to set for `model`, listed or typed.
pub fn takes_no_effort(program: &str, model: &str) -> bool {
    let program = program_of(program.trim());
    let model = Some(model.trim()).filter(|model| !model.is_empty());
    // The orchestrator picks for itself. `takes_effort` covers the rest, agy's ids that carry
    // the effort in the name included.
    (program == "agy" && model == Some("gemini-pro-orchestrator"))
        || !Config::takes_effort(program, model)
}

/// The effort to use with a model that takes `valid`: `current` if it is one of them, else
/// `medium`, else the highest one below `medium`. `None` when `valid` is empty.
pub fn fit_effort(current: Option<&str>, valid: &[&'static str]) -> Option<&'static str> {
    let find = |wanted: &str| valid.iter().copied().find(|effort| *effort == wanted);
    current
        .and_then(find)
        .or_else(|| find(Effort::Medium.name()))
        .or_else(|| find(Effort::Low.name()))
        .or_else(|| valid.first().copied())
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
fn has_real_list(program: &str) -> bool {
    matches!(program, "codex" | "cursor" | "devin" | "opencode")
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
        free: plans::model_is_free(program, id),
        tier: tier_of(id),
        state,
        reason,
    }
}

/// Every model known for `agent`, best first, with its state on `plan`. `agent` is a program or an
/// account name (`claude2`); `plan` is the label shown next to the account name, empty when
/// there is none. Empty for an unknown agent.
pub fn models_for(agent: &str, plan: &str) -> Vec<ModelChoice> {
    models_for_listed(agent, plan, &[])
}

/// Like [`models_for`], with the ids a free list gave (codex's catalog, `agent --list-models`,
/// `devin models`, `opencode models`). A non-empty list replaces the fallback table for those
/// four agents; for the others it is ignored.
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

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(models: &[ModelChoice]) -> Vec<&str> {
        models.iter().map(|model| model.id.as_str()).collect()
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
        assert_eq!(fit_effort(Some("high"), &[]), None);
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
