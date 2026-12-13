//! Tokens spent in a room by free agents, for the right corner of the tab bar. The plan is the
//! same label the screen shows next to an account name (`plan_label`, with the `plan_labels`
//! override from `settings.json`), falling back to the quota reading (`Quota::plan`); the tokens
//! come from core's cost history, the same one `roomia cost` reads. Computed in `read::room` on a
//! background thread.

use std::collections::{BTreeMap, BTreeSet};

use roomia_core::{plans, room::CostEntry, view::AccountQuota};

use super::plan_label;

/// Plans that cost nothing: `free` in any case, or `local`.
pub fn is_free_plan(plan: Option<&str>) -> bool {
    plan.is_some_and(|plan| {
        let plan = plan.trim();
        plan.eq_ignore_ascii_case("free") || plan.eq_ignore_ascii_case("local")
    })
}

/// Every name (shown, agent ids, quota id) of the accounts on a free plan, by the label the
/// screen shows.
pub fn free_names(quotas: &[AccountQuota]) -> BTreeSet<String> {
    free_names_with(quotas, plan_label::plan_label)
}

/// [`free_names`] with the label lookup given, so tests need no `settings.json`.
fn free_names_with(
    quotas: &[AccountQuota],
    label: impl Fn(&str, Option<&str>) -> Option<String>,
) -> BTreeSet<String> {
    quotas
        .iter()
        .filter(|account| {
            let program = Some(account.quota.agent.as_str());
            let shown = label(&account.account, program).or_else(|| {
                account
                    .agents
                    .iter()
                    .find_map(|agent| label(agent, program))
            });
            is_free_plan(shown.as_deref().or(account.quota.plan.as_deref()))
        })
        .flat_map(|account| {
            [account.account.clone(), account.quota.agent.clone()]
                .into_iter()
                .chain(account.agents.iter().cloned())
        })
        .collect()
}

/// `input + output` tokens of job entries per free agent, largest first. An entry belongs to
/// its account when it has one, else to its agent. An entry whose model is known to be paid
/// (`model_is_free` is `Some(false)`) is left out even on a free account.
pub fn by_agent(costs: &[CostEntry], free: &BTreeSet<String>) -> Vec<(String, u64)> {
    let mut totals = BTreeMap::<String, u64>::new();
    for entry in costs.iter().filter(|entry| entry.job.is_some()) {
        let name = entry.account.as_ref().unwrap_or(&entry.agent);
        let paid_model = entry
            .model
            .as_deref()
            .is_some_and(|model| plans::model_is_free(&entry.agent, model) == Some(false));
        if !paid_model && (free.contains(name) || free.contains(&entry.agent)) {
            let sum = entry.input_tokens.saturating_add(entry.output_tokens);
            let total = totals.entry(name.clone()).or_default();
            *total = total.saturating_add(sum);
        }
    }
    let mut totals: Vec<_> = totals.into_iter().collect();
    totals.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    totals
}

/// `999`, `1.2k`, `18.4M`.
pub fn format_tokens(tokens: u64) -> String {
    match tokens {
        0..1_000 => tokens.to_string(),
        1_000..1_000_000 => format!("{:.1}k", tokens as f64 / 1e3),
        _ => format!("{:.1}M", tokens as f64 / 1e6),
    }
}

/// The tab bar text, or `None` when no free agent ran a job.
pub fn label(by_agent: &[(String, u64)]) -> Option<String> {
    if by_agent.is_empty() {
        return None;
    }
    let total = by_agent
        .iter()
        .fold(0u64, |sum, (_, n)| sum.saturating_add(*n));
    Some(format!("free {} tokens", format_tokens(total)))
}

/// One `agent: tokens` line per agent, for the hover text.
pub fn breakdown(by_agent: &[(String, u64)]) -> String {
    by_agent
        .iter()
        .map(|(agent, tokens)| format!("{agent}: {}", format_tokens(*tokens)))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn entry(agent: &str, job: Option<&str>, input: u64, output: u64) -> CostEntry {
        serde_json::from_value(serde_json::json!({
            "time": Utc::now(),
            "agent": agent,
            "model": null,
            "effort": null,
            "input_tokens": input,
            "cached_tokens": 5,
            "output_tokens": output,
            "seconds": 1.0,
            "session": "s",
            "job": job,
        }))
        .unwrap()
    }

    fn model_entry(agent: &str, model: Option<&str>) -> CostEntry {
        let mut entry = entry(agent, Some("j"), 100, 10);
        entry.model = model.map(str::to_owned);
        entry
    }

    fn quota(account: &str, agent: &str, plan: Option<&str>) -> AccountQuota {
        AccountQuota::with_names(
            roomia_core::instances::AccountQuota {
                adapter: roomia_core::instances::Agent::Codex,
                quota: roomia_core::quota::Quota {
                    agent: agent.to_owned(),
                    windows: Vec::new(),
                    limits: roomia_core::quota::Limits::default(),
                    plan: plan.map(str::to_owned),
                    error: None,
                },
                agents: vec![account.to_owned()],
                free_allowance: None,
                providers: Vec::new(),
            },
            &roomia_core::names::Names::from_pairs([]),
        )
    }

    fn table(account: &str, program: Option<&str>) -> Option<String> {
        plans::plan_label(account, program)
    }

    #[test]
    fn devin_is_free_by_label_with_empty_quota_plan() {
        let names = free_names_with(&[quota("devin", "devin", None)], table);
        assert!(names.contains("devin"));
    }

    #[test]
    fn paid_accounts_are_not_free() {
        let quotas = [
            quota("claude", "claude", None),
            quota("codex", "codex", None),
        ];
        assert!(free_names_with(&quotas, table).is_empty());
    }

    #[test]
    fn plan_label_override_makes_an_account_free() {
        let over = |account: &str, program: Option<&str>| {
            if account == "claude" {
                Some("Free".to_owned())
            } else {
                table(account, program)
            }
        };
        let names = free_names_with(&[quota("claude", "claude", Some("Pro"))], over);
        assert!(names.contains("claude"));
    }

    #[test]
    fn quota_plan_is_the_fallback() {
        let names = free_names_with(&[quota("mystery", "mystery", Some("free"))], table);
        assert!(names.contains("mystery"));
    }

    #[test]
    fn paid_model_of_a_free_account_is_not_counted() {
        let free = BTreeSet::from(["devin".to_owned()]);
        let costs = [
            model_entry("devin", Some("swe-2-flash-high")),
            model_entry("devin", Some("swe-2-flash")),
            model_entry("devin", None),
        ];
        assert_eq!(by_agent(&costs, &free), vec![("devin".to_owned(), 220)]);
        let only_paid = [model_entry("devin", Some("swe-2-flash-high"))];
        assert!(by_agent(&only_paid, &free).is_empty());
    }

    #[test]
    fn formats_thresholds() {
        assert_eq!(format_tokens(0), "0");
        assert_eq!(format_tokens(999), "999");
        assert_eq!(format_tokens(1_200), "1.2k");
        assert_eq!(format_tokens(18_400_000), "18.4M");
    }

    #[test]
    fn detects_free_plans() {
        assert!(is_free_plan(Some("free")));
        assert!(is_free_plan(Some("Free")));
        assert!(is_free_plan(Some("local")));
        assert!(!is_free_plan(Some("Pro")));
        assert!(!is_free_plan(None));
    }

    #[test]
    fn sums_only_free_agents() {
        let free = BTreeSet::from(["opencode".to_owned()]);
        let costs = [
            entry("opencode", Some("a"), 1_000, 200),
            entry("opencode", Some("b"), 10, 5),
            entry("claude", Some("c"), 9_000, 9_000),
            entry("opencode", None, 777, 777),
        ];
        let totals = by_agent(&costs, &free);
        assert_eq!(totals, vec![("opencode".to_owned(), 1_215)]);
        assert_eq!(label(&totals).as_deref(), Some("free 1.2k tokens"));
        assert_eq!(label(&by_agent(&costs, &BTreeSet::new())), None);
    }
}
