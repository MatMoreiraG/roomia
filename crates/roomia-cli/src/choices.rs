use anyhow::{Context, Result, bail};
use roomia_core::{
    adapter::{Config, Effort},
    adapters::{codex, cursor, devin, opencode::DEFAULT_FREE_MODEL},
    models::Catalog,
    route::Settings,
};

use crate::Agent;
use roomia_core::instances::Instance;

pub struct Choices<'a> {
    adapter: Agent,
    configured: Option<&'a [String]>,
    catalog: Option<Vec<codex::Model>>,
    reported: Catalog,
}

impl<'a> Choices<'a> {
    pub fn load(instance: &Instance, settings: &'a Settings) -> Self {
        let catalog = match instance.adapter() {
            Agent::Codex => instance
                .quota_key()
                .1
                .as_deref()
                .and_then(codex::model_catalog),
            // `agent --list-models`, cached for a day; no effort levels. Unit tests never run
            // the real CLI.
            Agent::Cursor if !cfg!(test) => cursor::models(&Config::default().home).map(|ids| {
                ids.into_iter()
                    .map(|slug| codex::Model {
                        slug,
                        supported_reasoning_levels: Vec::new(),
                    })
                    .collect()
            }),
            // `devin models`, cached for a day; family slugs, aliases and UIDs, no effort.
            Agent::Devin if !cfg!(test) => devin::models(&Config::default().home).map(|ids| {
                ids.into_iter()
                    .map(|slug| codex::Model {
                        slug,
                        supported_reasoning_levels: Vec::new(),
                    })
                    .collect()
            }),
            _ => None,
        };
        let reported = if instance.adapter() == Agent::Codex && !cfg!(test) {
            let mut config = Config::default();
            instance.configure(&mut config);
            Catalog::cached("codex", &config)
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

    pub fn model_warning(
        &self,
        agent: &str,
        model: Option<&str>,
        allow_unknown: bool,
    ) -> Result<Option<String>> {
        let Some(model) = model else { return Ok(None) };
        if self.configured.is_none() && self.reported.reported_efforts(model).is_some() {
            return Ok(None);
        }
        let Some(models) = self.models() else {
            return Ok(Some(format!(
                "{agent}: no model list available to verify {model:?}."
            )));
        };
        if models.contains(&model) {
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
        bail!(
            "{agent}: unsupported model {model:?} (allowed: {}).{hint}",
            models.join(", ")
        );
    }

    fn model_base<'m>(&self, model: &'m str) -> &'m str {
        if matches!(self.adapter, Agent::Opencode | Agent::Local) {
            return model.split_once('#').map_or(model, |(base, _)| base);
        }
        model
    }

    pub fn efforts(&self, model: Option<&str>, max: Effort) -> Vec<Effort> {
        let model = model.map(|model| self.model_base(model));
        // Cursor and Devin (v1) pick a model id only; neither has an effort setting.
        if matches!(self.adapter, Agent::Cursor | Agent::Devin)
            || (self.adapter == Agent::Copilot && matches!(model, None | Some("auto")))
            || (self.adapter == Agent::Opencode && matches!(model, None | Some(DEFAULT_FREE_MODEL)))
        {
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
            let model = model.unwrap_or("the default model");
            format!("{agent}: unsupported effort {requested:?} for {model} with role {role} (allowed: {values}){why}")
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
