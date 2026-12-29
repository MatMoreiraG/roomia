use std::cmp::Reverse;

use anyhow::{Context, Result, bail};
use roomia_core::{
    adapter::{Config, Effort},
    adapters::{codex, cursor, devin, opencode},
    models::{Catalog, has_real_list},
    route::Settings,
};

use crate::Agent;
use roomia_core::instances::Instance;

/// Most model names put in a text the leader reads; some catalogs have thousands.
const MAX_LISTED: usize = 20;

pub struct Choices<'a> {
    adapter: Agent,
    configured: Option<&'a [String]>,
    catalog: Option<Vec<codex::Model>>,
    reported: Catalog,
}

fn plain_models(ids: Vec<String>) -> Vec<codex::Model> {
    ids.into_iter()
        .map(|slug| codex::Model {
            slug,
            supported_reasoning_levels: Vec::new(),
        })
        .collect()
}

impl<'a> Choices<'a> {
    pub fn load(instance: &Instance, settings: &'a Settings) -> Self {
        let mut config = Config::default();
        instance.configure(&mut config);
        let catalog = match instance.adapter() {
            Agent::Codex => instance
                .quota_key()
                .1
                .as_deref()
                .and_then(codex::model_catalog),
            // `agent --list-models`, cached for a day; no effort levels. Unit tests never run
            // the real CLI.
            Agent::Cursor if !cfg!(test) => cursor::models(&config.home).map(plain_models),
            // `devin models`, cached for a day; family slugs, aliases and UIDs, no effort.
            Agent::Devin if !cfg!(test) => devin::models(&config.home).map(plain_models),
            // Cached `/api/model` or `opencode models` list; never runs the CLI.
            Agent::Opencode if !cfg!(test) => opencode::cached_models(&config).map(plain_models),
            _ => None,
        };
        let reported =
            if matches!(instance.adapter(), Agent::Codex | Agent::Opencode) && !cfg!(test) {
                Catalog::cached(instance.adapter().name(), &config)
            } else {
                Catalog::default()
            };
        Self {
            adapter: instance.adapter(),
            configured: settings.models(instance.name()),
            catalog,
            reported,
        }
    }

    /// Where [`Self::models`] comes from: the room's `models` list, the provider's cached
    /// catalog, or nothing (any model name is passed on unchecked).
    pub fn model_source(&self) -> &'static str {
        if self.configured.is_some() {
            "room"
        } else if self.catalog.is_some() {
            "catalog"
        } else {
            "none"
        }
    }

    pub fn models(&self) -> Option<Vec<&str>> {
        if let Some(models) = self.configured {
            return Some(models.iter().map(String::as_str).collect());
        }
        self.catalog
            .as_ref()
            .map(|models| models.iter().map(|model| model.slug.as_str()).collect())
    }

    /// At most [`MAX_LISTED`] of [`Self::models`], in catalog order, with `keep` among them
    /// when it is in the list: what a leader reads. Checks use the full list.
    pub fn listed_models(&self, keep: Option<&str>) -> Option<Vec<&str>> {
        let mut models = self.models()?;
        let late = keep
            .and_then(|keep| models.iter().position(|&model| model == keep))
            .filter(|&at| at >= MAX_LISTED)
            .map(|at| models[at]);
        models.truncate(MAX_LISTED - usize::from(late.is_some()));
        models.extend(late);
        Some(models)
    }

    pub fn model_warning(
        &self,
        agent: &str,
        model: Option<&str>,
        allow_unknown: bool,
    ) -> Result<Option<String>> {
        let Some(model) = model else { return Ok(None) };
        if self.adapter != Agent::Opencode
            && self.configured.is_none()
            && self.reported.reported_efforts(model).is_some()
        {
            return Ok(None);
        }
        let Some(mut models) = self.models() else {
            // A program that never publishes a list has nothing missing to report.
            return Ok(has_real_list(self.adapter.name())
                .then(|| format!("{agent}: no model list available to verify {model:?}.")));
        };
        if models.contains(&model) {
            return Ok(None);
        }
        if self.adapter == Agent::Opencode
            && self.configured.is_none()
            && let Some((base, variant)) = model.split_once('#')
            && !variant.is_empty()
            && models.contains(&base)
            && self
                .reported
                .reported_efforts(base)
                .is_none_or(|efforts| efforts.iter().any(|effort| effort == variant))
        {
            return Ok(None);
        }
        if self.configured.is_none() && allow_unknown {
            return Ok(Some(format!(
                "{agent}: {model:?} is absent from the cached model list (override used)."
            )));
        }
        let hint = if self.configured.is_none() {
            " Use allow_unknown_model (CLI --allow-unknown-model) for a model missing from the cache."
        } else {
            ""
        };
        let more = models.len().saturating_sub(MAX_LISTED);
        if more > 0 {
            // Stable: names sharing as long a prefix keep their catalog order.
            models.sort_by_key(|name| {
                Reverse(
                    name.chars()
                        .zip(model.chars())
                        .take_while(|(a, b)| a == b)
                        .count(),
                )
            });
            models.truncate(MAX_LISTED);
        }
        let mut allowed = models.join(", ");
        if more > 0 {
            allowed = format!("{allowed}, and {more} more");
        }
        bail!("{agent}: unsupported model {model:?} (allowed: {allowed}).{hint}");
    }

    pub fn efforts(&self, model: Option<&str>, max: Effort) -> Vec<Effort> {
        if !Config::takes_effort(self.adapter.name(), model) {
            return Vec::new();
        }
        let levels = model.and_then(|slug| {
            self.catalog
                .as_ref()?
                .iter()
                .find(|model| model.slug == slug)
        });
        let reported = model.and_then(|model| self.reported.reported_efforts(model));
        let allowed = |effort: Effort| {
            effort.allowed_by(self.adapter.name(), max)
                && if let Some(levels) = reported {
                    levels.iter().any(|level| level == effort.name())
                } else if let Some(model) =
                    levels.filter(|model| !model.supported_reasoning_levels.is_empty())
                {
                    model
                        .supported_reasoning_levels
                        .iter()
                        .any(|level| level.effort == effort.name())
                } else {
                    effort != Effort::Ultra
                }
        };
        Effort::ALL
            .into_iter()
            .chain([Effort::Ultra])
            .filter(|&effort| allowed(effort))
            .collect()
    }

    pub fn effort(
        &self,
        agent: &str,
        model: Option<&str>,
        role: &str,
        max: Effort,
        requested: &str,
    ) -> Result<Effort> {
        let allowed = self.efforts(model, max);
        allowed.iter().copied().find(|effort| effort.name() == requested).with_context(|| {
            let values = if allowed.is_empty() {
                "none; omit effort".into()
            } else {
                allowed.iter().map(|effort| effort.name()).collect::<Vec<_>>().join(", ")
            };
            let why = allowed
                .is_empty()
                .then(|| roomia_core::agent_limits::effort_lock(self.adapter.name(), None, model))
                .flatten()
                .map(|limit| format!(" {}", limit.reason))
                .unwrap_or_default();
            let model = model.unwrap_or("the CLI's own model");
            format!("{agent}: unsupported effort {requested:?} for {model} with role {role} (allowed: {values}){why}")
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog_of(count: usize) -> Choices<'static> {
        Choices {
            adapter: Agent::Devin,
            configured: None,
            reported: Catalog::default(),
            catalog: Some(
                (0..count)
                    .map(|n| codex::Model {
                        slug: format!("m-{n:04}"),
                        supported_reasoning_levels: Vec::new(),
                    })
                    .collect(),
            ),
        }
    }

    #[test]
    fn a_list_of_twenty_stays_whole() {
        let choices = catalog_of(20);
        assert_eq!(choices.listed_models(Some("m-0019")), choices.models());
        let error = choices.model_warning("devin", Some("m-0019x"), false);
        let error = error.unwrap_err().to_string();
        assert!(
            error.contains(&choices.models().unwrap().join(", ")),
            "{error}"
        );
        assert!(!error.contains(" more"), "{error}");
    }

    #[test]
    fn a_long_list_is_shortened_but_still_checked_whole() {
        let choices = catalog_of(1000);
        let listed = choices.listed_models(Some("m-0700")).unwrap();
        assert_eq!(listed.len(), 20);
        assert_eq!(listed[0], "m-0000");
        assert_eq!(listed[18..], ["m-0018", "m-0700"]);
        assert_eq!(choices.listed_models(None).unwrap()[19], "m-0019");

        let error = choices.model_warning("devin", Some("m-0700x"), false);
        let error = error.unwrap_err().to_string();
        assert!(error.contains("(allowed: m-0700, "), "{error}");
        assert!(error.contains(", and 980 more)."), "{error}");
        assert!(error.len() < 500, "{error}");
        assert_eq!(
            choices
                .model_warning("devin", Some("m-0999"), false)
                .unwrap(),
            None
        );
    }

    #[test]
    fn a_missing_list_warns_only_where_one_is_published() {
        for (adapter, warns) in [
            (Agent::Claude, false),
            (Agent::Copilot, false),
            (Agent::Local, false),
            (Agent::Codex, true),
            (Agent::Cursor, true),
            (Agent::Devin, true),
            (Agent::Agy, true),
            (Agent::Opencode, true),
        ] {
            let choices = Choices {
                adapter,
                configured: None,
                catalog: None,
                reported: Catalog::default(),
            };
            let warning = choices
                .model_warning(adapter.name(), Some("some-model"), false)
                .unwrap();
            assert_eq!(warning.is_some(), warns, "{adapter:?}: {warning:?}");
        }
    }

    #[test]
    fn manual_omits_efforts_the_call_would_drop() {
        for (adapter, model) in [
            (Agent::Opencode, "vendor/model#low"),
            (Agent::Agy, "gemini-4-carbon-medium"),
            (Agent::Copilot, "auto"),
            (Agent::Local, "local/local"),
        ] {
            let choices = Choices {
                adapter,
                configured: None,
                catalog: None,
                reported: Catalog::default(),
            };
            assert!(choices.efforts(Some(model), Effort::Max).is_empty());
        }
    }

    #[test]
    fn efforts_intersect_the_model_catalog_and_role_ceiling() {
        let choices = Choices {
            adapter: Agent::Codex,
            configured: None,
            reported: Catalog::default(),
            catalog: Some(vec![codex::Model {
                slug: "test".into(),
                supported_reasoning_levels: ["medium", "high", "ultra"]
                    .map(|effort| codex::ReasoningLevel {
                        effort: effort.into(),
                    })
                    .into(),
            }]),
        };
        let error = choices
            .effort("codex2", Some("test"), "intern", Effort::Medium, "high")
            .unwrap_err();
        assert!(error.to_string().contains(
            "codex2: unsupported effort \"high\" for test with role intern (allowed: medium)"
        ));
        assert_eq!(
            choices
                .effort("codex2", Some("test"), "intern", Effort::Medium, "medium")
                .unwrap(),
            Effort::Medium
        );
        assert_eq!(
            choices.efforts(Some("test"), Effort::Max),
            [Effort::Medium, Effort::High, Effort::Ultra]
        );
        assert_eq!(choices.efforts(None, Effort::Max), Effort::ALL);
        assert!(choices.model_warning("codex2", Some("new"), false).is_err());
        assert!(
            choices
                .model_warning("codex2", Some("new"), true)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn opencode_cached_catalog_validates_models_and_variants() {
        let reported: Catalog = serde_json::from_str(
            r#"{"entries":[
                {"id":"cheapllm/deepseek","label":null,"efforts":["low","high"],
                 "variants":[["low","cheapllm/deepseek#low"],["high","cheapllm/deepseek#high"]],
                 "requires_variant":false,"hidden":false},
                {"id":"opencode/big-pickle","label":null,"efforts":[],
                 "variants":[],"requires_variant":false,"hidden":false},
                {"id":"paid/off","label":null,"efforts":["high"],
                 "variants":[["high","paid/off#high"]],"requires_variant":false,"hidden":true}
            ]}"#,
        )
        .unwrap();
        let choices = Choices {
            adapter: Agent::Opencode,
            configured: None,
            catalog: Some(plain_models(vec![
                "cheapllm/deepseek".into(),
                "opencode/big-pickle".into(),
            ])),
            reported,
        };
        assert_eq!(choices.model_source(), "catalog");
        assert_eq!(
            choices.listed_models(None),
            Some(vec!["cheapllm/deepseek", "opencode/big-pickle"])
        );
        assert_eq!(
            choices
                .model_warning("opencode", Some("cheapllm/deepseek"), false)
                .unwrap(),
            None
        );
        assert_eq!(
            choices
                .model_warning("opencode", Some("cheapllm/deepseek#high"), false)
                .unwrap(),
            None
        );
        for bad in [
            "cheapllm/deepseek#bogus",
            "opencode/big-pickle#high",
            "paid/off",
            "paid/off#high",
            "unknown/model",
        ] {
            assert!(
                choices.model_warning("opencode", Some(bad), false).is_err(),
                "{bad}"
            );
        }

        // Plain `opencode models` cache without picker variants still accepts base#variant.
        let plain = Choices {
            reported: Catalog::default(),
            ..choices
        };
        assert_eq!(
            plain
                .model_warning("opencode", Some("cheapllm/deepseek#high"), false)
                .unwrap(),
            None
        );
        assert!(
            plain
                .model_warning("opencode", Some("cheapllm/deepseek#"), false)
                .is_err()
        );
    }
}
