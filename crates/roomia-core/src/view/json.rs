//! JSON formatting shared by room status consumers.

use chrono::{DateTime, Local, Utc};
use serde::{Serialize, Serializer};
use serde_json::{Map, Value, json};

use super::{AccountQuota, JobView, RoomView};
use crate::{
    instances, posture,
    quota::{Quota, Reading, Window},
};

pub fn status_fields(view: &RoomView, compact: bool, now: DateTime<Utc>) -> Map<String, Value> {
    let jobs: Vec<_> = view
        .jobs
        .iter()
        .filter(|job| !compact || job.status.pending() || job.holds_conversation_chair())
        .map(job_entry)
        .collect();
    let profile = view.profile.as_ref().map(|profile| match profile {
        Ok(profile) => json!(profile),
        Err(error) => json!({"error": error}),
    });
    let merge_queue = match &view.merge_queue {
        Ok(queue) => json!(queue),
        Err(error) => json!({"error": error}),
    };
    let mut fields = Map::from_iter([
        ("workspace".into(), json!(view.workspace)),
        ("installed_agents".into(), json!(view.installed_agents)),
        ("sessions".into(), json!(view.sessions)),
        ("chairs".into(), json!(view.chairs.total)),
        ("profile".into(), json!(profile)),
        ("jobs".into(), json!(jobs)),
        ("merge_queue".into(), merge_queue),
        ("quotas".into(), json!(quotas_json(&view.quotas, now))),
        ("local".into(), json!(view.local)),
        ("worker".into(), json!(view.worker)),
    ]);
    if !view.outside_plan_reasons.is_empty() {
        fields.insert(
            "outside_plan_reasons".into(),
            json!(view.outside_plan_reasons),
        );
    }
    fields
}

pub fn job_entry(job: &JobView) -> Value {
    let mut entry = json!({
        "id": job.id, "chair": job.chair, "label": job.label,
        "agent": job.agent, "status": job.status, "waiting_on": job.waiting_on, "task": job.task,
    });
    if let Some(phase) = &job.phase {
        entry["phase"] = json!(phase);
    }
    if let Some(wait) = &job.file_wait {
        entry["waiting_on_files"] = json!(wait.paths);
        entry["waiting_on_job"] = json!(wait.job);
    }
    if !job.parents.is_empty() {
        entry["parents"] = json!(job.parents);
    }
    if let Some(access) = job.access.as_ref().filter(|access| !access.is_empty()) {
        entry["access"] = json!(access);
    }
    if let Some(conversation) = &job.conversation {
        entry["conversation"] = json!(conversation);
    }
    entry
}

/// Unread finishes older than this carry `"old": true` in the briefing.
const OLD_UNREAD: chrono::TimeDelta = chrono::TimeDelta::days(1);

/// A briefing entry for an unread result. Results nobody has read for more than a day stay
/// listed and are marked `"old": true` instead of being dropped.
pub fn unread_entry(job: &JobView, now: DateTime<Utc>) -> Value {
    let mut entry = job_entry(job);
    if job
        .finished
        .is_some_and(|finished| now - finished > OLD_UNREAD)
    {
        entry["old"] = json!(true);
    }
    // C13: a job stopped at a limit carries the full ask to the leader.
    if let Some(message) = &job.message {
        entry["message"] = json!(message);
    }
    entry
}

pub fn quotas_json(quotas: &[AccountQuota], now: DateTime<Utc>) -> Vec<Value> {
    quotas
        .iter()
        .map(|group| {
            let mut shown = group.quota.clone();
            shown.windows = instances::account_windows(&group.quota, &group.providers, now);
            let mut value = quota_json(&shown, now);
            value["account"] = json!(group.account);
            value["agent"] = json!(group.account);
            value["agents"] = json!(group.agents);
            value
        })
        .collect()
}

pub fn quota_json(quota: &Quota, now: DateTime<Utc>) -> Value {
    let windows = quota
        .windows
        .iter()
        .map(|window| {
            let mut display = quota.display(window, now);
            let age = window.read_at.map(|time| (now - time).num_seconds().max(0));
            if let Some(reset) = window.resets_at
                && !matches!(window.used, Reading::Limited)
                && window.credits.is_none()
            {
                display.push_str(&format!(
                    " · resets {} local",
                    posture::reset_time(reset, now)
                ));
            }
            let stale = window.display_stale(now);
            if stale {
                display.push_str(" · stale reading");
            }
            let mut value = window_json(quota, window);
            value["resets_at_local"] =
                json!(window.resets_at.map(|time| time.with_timezone(&Local)));
            value["resets_in"] = json!(
                window
                    .resets_at
                    .map(|time| (time - now).num_seconds().max(0))
            );
            value["display"] = json!(display);
            value["age_seconds"] = json!(age);
            value["stale"] = json!(stale);
            value["note"] = json!(window.note(&quota.agent, now));
            value
        })
        .collect();
    quota_fields(quota, windows)
}

fn window_json(quota: &Quota, window: &Window) -> Value {
    let used = match window.used {
        Reading::Exact(value) => json!({"kind": "exact", "used_percent": value}),
        Reading::Range(low, high) => {
            json!({"kind": "range", "used_percent_low": low, "used_percent_high": high, "estimate": true})
        }
        Reading::Estimate(value) => {
            json!({"kind": "estimate", "used_percent": value, "estimate": true})
        }
        Reading::Limited => json!({"kind": "limited", "used_percent": 100.0}),
        Reading::Unknown => json!({"kind": "unknown"}),
    };
    let mut value = json!({
        "name": window.name, "used": used, "resets_at": window.resets_at, "read_at": window.read_at,
    });
    if let Some(credits) = window.credits {
        value["credits"] = json!({"used": credits.used, "cap": credits.cap});
    }
    if let Some(limit) = quota.limit_for(window) {
        value["limit"] = json!(limit);
        value["share_used_percent"] = json!(limit.share_used(window.used));
        value["limit_reached"] = limit.reached(window.used).into();
    }
    value
}

fn quota_fields(quota: &Quota, windows: Vec<Value>) -> Value {
    json!({"account": quota.agent, "agent": quota.agent, "windows": windows, "plan": quota.plan, "error": quota.error})
}

pub(super) fn quota_ser<S: Serializer>(quota: &Quota, serializer: S) -> Result<S::Ok, S::Error> {
    let windows = quota
        .windows
        .iter()
        .map(|window| window_json(quota, window))
        .collect();
    quota_fields(quota, windows).serialize(serializer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quota::{ProviderState, ProviderStatus};

    #[test]
    fn quotas_json_lists_every_opencode_provider_window() {
        let group = AccountQuota {
            account: "opencode".into(),
            agents: vec!["opencode".into()],
            adapter: crate::instances::Agent::Opencode,
            quota: Quota {
                agent: "opencode".into(),
                windows: vec![Window {
                    name: "Free (cheapllm)".into(),
                    used: Reading::Unknown,
                    resets_at: None,
                    read_at: None,
                    credits: None,
                }],
                limits: Default::default(),
                plan: None,
                error: None,
            },
            free_allowance: None,
            providers: vec![
                ProviderStatus::for_test("cheapllm", ProviderState::Available),
                ProviderStatus::for_test("otherllm", ProviderState::Unavailable),
            ],
        };
        let value = quotas_json(&[group], Utc::now());
        let names: Vec<_> = value[0]["windows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|window| window["name"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(names, ["Free (cheapllm)", "Free (otherllm)"]);
    }
}
