use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
};

const FREE_TIER_PROVIDERS: &[&str] = &["groq", "cloudflare-workers-ai", "google", "nvidia"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderClass {
    Free,
    FreeTier,
    Paid,
}

impl ProviderClass {
    pub fn label(self) -> &'static str {
        match self {
            Self::Free => "Free",
            Self::FreeTier => "FreeTier",
            Self::Paid => "Paid",
        }
    }

    pub fn counts_as_free(self) -> bool {
        self != Self::Paid
    }
}

#[derive(Clone, Copy)]
enum Override {
    Free,
    Paid,
}

#[derive(Default)]
pub(crate) struct ProviderOverrides {
    providers: BTreeMap<String, Override>,
}

pub(crate) fn config_dir(home: &Path) -> PathBuf {
    env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home.join(".config"))
        .join("roomia")
}

impl ProviderOverrides {
    pub(crate) fn load(home: &Path) -> Self {
        fs::read_to_string(config_dir(home).join("opencode-providers.toml"))
            .ok()
            .map_or_else(Self::default, |text| Self::parse(&text))
    }

    fn parse(text: &str) -> Self {
        let Ok(document) = text.parse::<toml_edit::DocumentMut>() else {
            return Self::default();
        };
        let Some(table) = document
            .get("providers")
            .and_then(toml_edit::Item::as_table_like)
        else {
            return Self::default();
        };
        let providers = table
            .iter()
            .map(|(provider, item)| {
                let value = match item.as_str()? {
                    "free" => Override::Free,
                    "paid" => Override::Paid,
                    _ => return None,
                };
                Some((provider.to_owned(), value))
            })
            .collect::<Option<BTreeMap<_, _>>>();
        Self {
            providers: providers.unwrap_or_default(),
        }
    }

    pub(crate) fn provider(&self, provider: &str) -> ProviderClass {
        self.provider_with_catalog(provider, None)
    }

    pub(crate) fn provider_with_catalog(
        &self,
        provider: &str,
        catalog_class: Option<ProviderClass>,
    ) -> ProviderClass {
        match self.providers.get(provider) {
            Some(Override::Free) => ProviderClass::Free,
            Some(Override::Paid) => ProviderClass::Paid,
            None => catalog_class.unwrap_or_else(|| {
                if FREE_TIER_PROVIDERS.contains(&provider) {
                    ProviderClass::FreeTier
                } else {
                    ProviderClass::Paid
                }
            }),
        }
    }

    pub(crate) fn model(&self, model: &str, zero_cost: bool) -> ProviderClass {
        if model.ends_with(":free") || zero_cost {
            ProviderClass::Free
        } else if let Some((provider, _)) = model.split_once('/') {
            self.provider(provider)
        } else {
            ProviderClass::Paid
        }
    }
}

pub(crate) const CAPACITY_SAMPLES: usize = 10;

pub(crate) fn median(samples: &[u64]) -> Option<u64> {
    let mut sorted: Vec<_> = samples
        .iter()
        .rev()
        .take(CAPACITY_SAMPLES)
        .copied()
        .collect();
    sorted.sort_unstable();
    let middle = sorted.len() / 2;
    let upper = *sorted.get(middle)?;
    if sorted.len().is_multiple_of(2) {
        let lower = sorted[middle - 1];
        Some(lower + (upper - lower) / 2)
    } else {
        Some(upper)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_rules_check_free_models_before_provider_defaults() {
        use ProviderClass::*;
        let rules = ProviderOverrides::default();
        assert_eq!(rules.model("openrouter/model:free", false), Free);
        assert_eq!(rules.model("openai/zero", true), Free);
        for provider in FREE_TIER_PROVIDERS {
            assert_eq!(rules.model(&format!("{provider}/model"), false), FreeTier);
        }
        for model in [
            "openai/gpt",
            "anthropic/claude",
            "unknown/model",
            "unqualified",
        ] {
            assert_eq!(rules.model(model, false), Paid);
        }
    }

    #[test]
    fn provider_overrides_accept_toml_and_fall_back_for_a_malformed_file() {
        use ProviderClass::*;
        let rules = ProviderOverrides::parse(
            "[providers]\n\"groq\" = \"paid\" # owner has a subscription\ncustom = 'free'\n",
        );
        assert_eq!(rules.model("groq/llama", false), Paid);
        assert_eq!(rules.model("groq/llama:free", false), Free);
        assert_eq!(rules.model("custom/model", false), Free);
        assert_eq!(rules.model("google/gemini", false), FreeTier);
        assert_eq!(rules.provider_with_catalog("groq", Some(FreeTier)), Paid);
        assert_eq!(rules.provider_with_catalog("custom", Some(FreeTier)), Free);
        for text in [
            "",
            "[providers",
            "providers = 'free'",
            "[providers]\ngroq = 'paid'\ngoogle = 0",
        ] {
            assert_eq!(
                ProviderOverrides::parse(text).model("groq/llama", false),
                FreeTier
            );
        }
    }

    #[test]
    fn median_uses_the_last_ten_samples_and_handles_even_counts() {
        assert_eq!(median(&[]), None);
        assert_eq!(median(&[0]), Some(0));
        assert_eq!(median(&[9, 1, 5]), Some(5));
        assert_eq!(median(&[6, 2]), Some(4));
        assert_eq!(median(&[u64::MAX, u64::MAX]), Some(u64::MAX));
        assert_eq!(median(&[100, 200, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10]), Some(5));
    }
}
