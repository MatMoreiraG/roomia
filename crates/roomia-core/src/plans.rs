//! Subscription plan labels and free/paid models per account, from the room's provider research
//! (`deliverables/provider-tiers.md`). The labels are what the app shows after an account name.
//! Accounts of the `claude` program are only suspected to be Pro; they show Pro anyway.
//!
//! A label can be overridden in `settings.json` with `plan_labels.<account>` (see
//! [`plan_label_in`]); the file is read as plain JSON, so no settings schema entry is needed.

use crate::settings::SettingsFile;

/// Whether `name` is `claude` or `claude` followed only by digits (`claude2`, `claude7`).
fn is_claude_name(name: &str) -> bool {
    name.strip_prefix("claude")
        .is_some_and(|rest| rest.bytes().all(|byte| byte.is_ascii_digit()))
}

/// The plan label for an account, `None` for an account the table does not know. A registered
/// account such as `claude4` takes the label of its program when `program` is given.
pub fn plan_label(account: &str, program: Option<&str>) -> Option<String> {
    let label = |name: &str| match name {
        name if is_claude_name(name) => Some("Pro"),
        "codex" => Some("Plus"),
        "agy" => Some("AI Pro"),
        "opencode" | "copilot" | "cursor" | "devin" | "local" => Some("Free"),
        _ => None,
    };
    program
        .and_then(label)
        .or_else(|| label(account))
        .map(str::to_owned)
}

/// Like [`plan_label`], but a non-empty `plan_labels.<account>` text in `settings.json` wins.
pub fn plan_label_in(
    settings: &SettingsFile,
    account: &str,
    program: Option<&str>,
) -> Option<String> {
    settings
        .explicit(&format!("plan_labels.{account}"))
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .or_else(|| plan_label(account, program))
}

pub(crate) const CODEX_INCLUDED: [&str; 7] = [
    "gpt-6.1-sol",
    "gpt-6-sol",
    "gpt-6-luna",
    "gpt-6-astra",
    "gpt-5.6-sol",
    "gpt-5.6-luna",
    "gpt-5.5",
];

pub(crate) const OPENCODE_FREE: [&str; 7] = [
    "deepseek-v4.1-flash-free",
    "big-pickle",
    "jev-1.13-free",
    "tinsel-alpha-free",
    "tidepool-alpha-free",
    "seaglass-alpha-free",
    "iceman-free",
];

pub(crate) const DEVIN_FREE: [&str; 2] = ["swe-2-flash", "swe-2-flash-medium"];

/// The models known to be free on the Free plan for `agent`; empty when the research lists none.
pub fn free_models(agent: &str) -> &'static [&'static str] {
    match agent {
        "devin" => &DEVIN_FREE,
        _ => &[],
    }
}

/// Whether `model` is free for `agent`: `Some(true)` free or included in the plan, `Some(false)`
/// paid, `None` when the research does not list it (unknown is not free). `agent` may be an
/// account name such as `claude2`.
pub fn model_is_free(agent: &str, model: &str) -> Option<bool> {
    let model = model.trim();
    let starts = |prefixes: &[&str]| prefixes.iter().any(|prefix| model.starts_with(prefix));
    match agent {
        name if is_claude_name(name) => {
            let name = model.strip_prefix("claude-").unwrap_or(model);
            if name.starts_with("fable") {
                Some(false)
            } else if ["sonnet", "opus", "haiku"]
                .iter()
                .any(|family| name.starts_with(family))
            {
                Some(true)
            } else {
                None
            }
        }
        "codex" => {
            if model.contains("ultrafast") {
                Some(false)
            } else {
                CODEX_INCLUDED.contains(&model).then_some(true)
            }
        }
        "agy" => {
            if starts(&["gemini-4-hydrogen"]) {
                Some(true)
            } else if starts(&[
                "gemini-4-neon",
                "gemini-4-carbon",
                "gemini-pro-orchestrator",
                "claude-sonnet-5-5",
                "claude-opus-5-5",
            ]) {
                Some(false)
            } else {
                None
            }
        }
        "opencode" => {
            // The provider charges for the base model. Keep the variant on the actual call.
            let model = model.split_once('#').map_or(model, |(base, _)| base);
            let name = model.strip_prefix("opencode/").unwrap_or(model);
            // A provider-prefixed model runs on the user's own key, so the free list does not
            // apply to it.
            if name.contains('/') {
                None
            } else {
                Some(OPENCODE_FREE.contains(&name))
            }
        }
        "copilot" => Some(model == "auto"),
        "cursor" => {
            if model == "auto" || starts(&["claude-", "gpt-", "gemini-"]) {
                Some(false)
            } else if starts(&["composer-2.5", "cursor-grok-4."]) {
                Some(true)
            } else {
                None
            }
        }
        "devin" => {
            if DEVIN_FREE.contains(&model) {
                Some(true)
            } else if model == "adaptive" || starts(&["swe-2", "deepseek-", "claude-", "gpt-"]) {
                Some(false)
            } else {
                None
            }
        }
        "local" => Some(true),
        _ => None,
    }
}

/// Whether `plan` cannot use `model`: the Free plan and a model the research lists as paid. A
/// model it does not list is not refused. The one rule behind the refusal of `roomia call` and
/// the locked rows of the Default model dropdown.
pub fn refused_on_plan(plan: &str, agent: &str, model: &str) -> bool {
    plan == "Free" && model_is_free(agent, model) == Some(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opencode_variants_keep_the_base_models_plan_check() {
        for (model, free) in [
            ("opencode/deepseek-v4.1-flash-free#low", Some(true)),
            ("opencode/kimi-k3.1-pro#low", Some(false)),
            ("groq/openai/gpt-oss-120b#high", None),
        ] {
            assert_eq!(model_is_free("opencode", model), free);
        }
    }

    #[test]
    fn labels_follow_the_research_table() {
        let expected = [
            ("claude", "Pro"),
            ("claude2", "Pro"),
            ("claude3", "Pro"),
            ("claude7", "Pro"),
            ("codex", "Plus"),
            ("agy", "AI Pro"),
            ("opencode", "Free"),
            ("copilot", "Free"),
            ("cursor", "Free"),
            ("devin", "Free"),
            ("local", "Free"),
        ];
        for (account, label) in expected {
            assert_eq!(plan_label(account, None).as_deref(), Some(label));
        }
        assert_eq!(plan_label("mystery", None), None);
        assert_eq!(plan_label("work", Some("claude")).as_deref(), Some("Pro"));
        assert_eq!(
            plan_label("claude4", Some("codex")).as_deref(),
            Some("Plus")
        );
    }

    #[test]
    fn settings_override_wins_and_blank_is_ignored() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("settings.json");
        std::fs::write(
            &path,
            r#"{"plan_labels": {"claude2": "Max", "codex": "  "}}"#,
        )?;
        let file = SettingsFile::load(&path)?;
        assert_eq!(
            plan_label_in(&file, "claude2", None).as_deref(),
            Some("Max")
        );
        assert_eq!(plan_label_in(&file, "codex", None).as_deref(), Some("Plus"));
        assert_eq!(plan_label_in(&file, "claude", None).as_deref(), Some("Pro"));
        Ok(())
    }

    #[test]
    fn model_tables() {
        assert_eq!(model_is_free("claude2", "claude-opus-5-5"), Some(true));
        assert_eq!(model_is_free("claude7", "claude-opus-5-5"), Some(true));
        assert_eq!(model_is_free("claude7", "claude-fable-5-2"), Some(false));
        assert_eq!(model_is_free("claudex", "claude-opus-5-5"), None);
        assert_eq!(model_is_free("claude", "claude-fable-5-2"), Some(false));
        assert_eq!(model_is_free("claude", "gpt-6"), None);
        assert_eq!(model_is_free("codex", "gpt-6-luna"), Some(true));
        assert_eq!(model_is_free("codex", "gpt-6.2-sol"), None);
        assert_eq!(model_is_free("agy", "gemini-4-hydrogen-high"), Some(true));
        assert_eq!(model_is_free("agy", "gemini-4-neon-high"), Some(false));
        assert_eq!(
            model_is_free("opencode", "opencode/deepseek-v4.1-flash-free"),
            Some(true)
        );
        assert_eq!(model_is_free("opencode", "groq/openai/gpt-oss-120b"), None);
        assert_eq!(
            model_is_free("opencode", "openrouter/~deepseek/deepseek-flash-latest"),
            None
        );
        for model in [
            "groq/openai/gpt-oss-120b",
            "openrouter/~deepseek/deepseek-flash-latest",
        ] {
            assert!(!refused_on_plan("Free", "opencode", model));
        }
        assert_eq!(model_is_free("opencode", "kimi-k3.1-pro"), Some(false));
        assert!(!refused_on_plan(
            "Free",
            "opencode",
            "groq/qwen/qwen3.8-27b"
        ));
        assert_eq!(model_is_free("copilot", "auto"), Some(true));
        assert_eq!(model_is_free("copilot", "gpt-6"), Some(false));
        assert_eq!(model_is_free("cursor", "composer-2.5"), Some(true));
        assert_eq!(model_is_free("cursor", "auto"), Some(false));
        assert_eq!(model_is_free("devin", "swe-2-flash"), Some(true));
        assert_eq!(model_is_free("devin", "swe-2-flash-high"), Some(false));
        assert_eq!(model_is_free("devin", "swe-2-1-high"), Some(false));
        assert_eq!(model_is_free("local", "anything"), Some(true));
        assert_eq!(model_is_free("nobody", "x"), None);
    }

    #[test]
    fn free_models_are_all_free() {
        assert_eq!(free_models("devin"), ["swe-2-flash", "swe-2-flash-medium"]);
        assert!(free_models("claude").is_empty());
        for agent in ["devin", "claude", "opencode", "local"] {
            for model in free_models(agent) {
                assert_eq!(model_is_free(agent, model), Some(true));
            }
        }
    }
}
