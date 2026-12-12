//! The models an account's plan lets it pick, for the Settings "Default model" dropdown.
//!
//! Built from what the room already knows, never from a model call:
//!
//! - the static tables in [`crate::plans`] (`model_is_free` and the lists behind it) and the ids seen
//!   in agy's `swarm models` readings (`tests/fixtures/agy-quota-paid.json`), for agents with no
//!   list the CLI can print for free (claude, agy, copilot, and the fallback of the others);
//! - a list the caller read at no cost (`listed`: codex's `models_cache.json`, `agent --list-models`,
//!   `devin models`, `opencode models`, each cached), for codex, cursor, devin and opencode.
//!
//! [`models_for`] is pure. An unknown agent or plan gives an empty list, and the app then shows the
//! free-text field it had before.

use crate::plans::{self, CODEX_INCLUDED, OPENCODE_FREE};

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
    /// (see [`plans::model_is_free`]).
    pub free: Option<bool>,
    pub tier: Option<ModelTier>,
}

/// What a plan label means for the list: a free plan keeps only models known to be free.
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

/// Ids agy reported on the paid plan (`swarm models`), plus the Hydrogen model that the free plan
/// has. The effort is part of the name. No free command lists them, so other efforts are not
/// guessed: the dropdown's "Other..." takes them.
const AGY: [&str; 6] = [
    "gemini-4-carbon-high",
    "gemini-4-neon-xhigh",
    "gemini-4-hydrogen-high",
    "claude-opus-5-5-high",
    "claude-sonnet-5-5-medium",
    "gemini-pro-orchestrator",
];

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
        if number && after_number {
            if let Some(last) = words.last_mut() {
                last.push('.');
                last.push_str(part);
                continue;
            }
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

fn choice(program: &str, id: &str) -> ModelChoice {
    ModelChoice {
        id: id.to_owned(),
        label: display_name(id),
        free: plans::model_is_free(program, id),
        tier: tier_of(id),
    }
}

/// The models `agent` offers on `plan`, best first. `agent` is a program or an account name
/// (`claude2`); `plan` is the label shown next to the account name. A free plan keeps only models
/// known to be free; a paid plan keeps every known model (`free` tells which ones the plan does
/// not include). Empty for an unknown agent or plan.
pub fn models_for(agent: &str, plan: &str) -> Vec<ModelChoice> {
    models_for_listed(agent, plan, &[])
}

/// Like [`models_for`], with the ids a free list gave (codex's catalog, `agent --list-models`,
/// `devin models`, `opencode models`). A non-empty list replaces the fallback table for those
/// four agents; for the others it is ignored.
pub fn models_for_listed(agent: &str, plan: &str, listed: &[String]) -> Vec<ModelChoice> {
    let program = program_of(agent.trim());
    let Some(kind) = plan_kind(plan) else {
        return Vec::new();
    };
    let ids = if has_real_list(program) && listed.iter().any(|id| !id.trim().is_empty()) {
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
        let model = choice(program, id);
        if kind == PlanKind::Free && model.free != Some(true) {
            continue;
        }
        models.push(model);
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
            .find(|model| model.id == "gemini-4-carbon-high")
            .expect("carbon is listed");
        assert_eq!(carbon.tier, Some(ModelTier::Opus));
        assert_eq!(carbon.free, Some(false));
        assert_eq!(carbon.label, "Gemini 4 Carbon (high)");
        let tier = |name: &str| {
            models
                .iter()
                .find(|model| model.id.contains(name))
                .and_then(|model| model.tier)
        };
        assert_eq!(tier("neon"), Some(ModelTier::Sonnet));
        assert_eq!(tier("hydrogen"), Some(ModelTier::Haiku));
        assert_eq!(models[0].id, "gemini-4-carbon-high");
        assert!(ids(&models).contains(&"claude-opus-5-5-high"));
        assert_eq!(models.len(), AGY.len());
    }

    #[test]
    fn a_free_plan_lists_no_paid_only_model() {
        assert_eq!(ids(&models_for("agy", "Free")), ["gemini-4-hydrogen-high"]);
        assert_eq!(ids(&models_for("copilot", "Free")), ["auto"]);
        assert_eq!(
            ids(&models_for("devin", "Free")),
            ["swe-2-flash", "swe-2-flash-medium"]
        );
        assert_eq!(ids(&models_for("cursor", "Free")), ["composer-2.5"]);
        for agent in [
            "agy", "claude", "codex", "opencode", "copilot", "cursor", "devin",
        ] {
            assert!(
                models_for(agent, "Free")
                    .iter()
                    .all(|model| model.free == Some(true)),
                "{agent}"
            );
        }
        let opencode = models_for("opencode", "Free");
        assert_eq!(opencode.len(), OPENCODE_FREE.len());
        assert!(
            opencode
                .iter()
                .all(|model| model.id.starts_with("opencode/"))
        );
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
    fn unknown_agents_and_plans_give_nothing() {
        assert!(models_for("nobody", "Pro").is_empty());
        assert!(models_for("local", "Free").is_empty());
        assert!(models_for("", "Pro").is_empty());
        assert!(models_for("agy", "Mystery").is_empty());
        assert!(models_for("agy", "").is_empty());
        assert!(models_for("agy", "AI Plus").is_empty());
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
        // `gpt-5.3-codex` is paid on cursor; the free plan keeps only the free one.
        assert_eq!(
            ids(&models_for_listed("cursor", "Free", &listed)),
            ["composer-2.5"]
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
