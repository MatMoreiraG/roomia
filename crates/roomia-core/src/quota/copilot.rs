//! Copilot quota in AI credits.
//!
//! The live counters come from `gh api copilot_internal/user` (undocumented, uses the user's gh login; only the plan
//! and quota fields are kept, cached outside the room). Without them the quota is an estimate from our own ledger,
//! `$XDG_STATE_HOME/roomia/copilot.jsonl`, which stores the CLI's `totalNanoAiu` for every call.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use anyhow::{Result, ensure};
use chrono::{DateTime, Datelike, NaiveDate, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Credits, Quota, Reading, Window, cache_dir, quota};

/// Two big jobs a day, about 4.8 credits each.
pub const DEFAULT_PACE_CREDITS: f64 = 9.6;
/// Monthly AI credits per plan (GitHub docs and the live API, 2026-12). Business and Enterprise need `monthly_cap`.
const PLANS: [(&str, f64); 4] = [
    ("free", 200.0),
    ("pro", 1500.0),
    ("pro+", 7000.0),
    ("max", 20000.0),
];
const PLAN_NAMES: [&str; 8] = [
    "auto",
    "free",
    "pro",
    "pro+",
    "max",
    "business",
    "enterprise",
    "custom",
];
const CACHE_FILE: &str = "copilot-quota.json";
const REFRESH_SECONDS: i64 = 300;
const NANO: f64 = 1e9;
pub const WINDOW: &str = "Month";

/// `[copilot]` keys in routing.toml. They only change preference and the displayed quota, never permissions.
#[derive(Clone, Debug, PartialEq)]
pub struct CopilotSettings {
    pub plan: String,
    pub monthly_cap: Option<f64>,
    pub pace_credits: f64,
    pub overage: bool,
}

impl Default for CopilotSettings {
    fn default() -> Self {
        Self {
            plan: "auto".into(),
            monthly_cap: None,
            pace_credits: DEFAULT_PACE_CREDITS,
            overage: false,
        }
    }
}

impl CopilotSettings {
    pub(crate) fn take(table: &mut toml::Table) -> Result<Self> {
        use crate::call_policy::field;
        let mut settings = Self::default();
        if let Some(plan) = field::<String>(table, "plan")? {
            let plan = plan.to_lowercase();
            ensure!(
                PLAN_NAMES.contains(&plan.as_str()),
                "plan must be one of {}",
                PLAN_NAMES.join(", ")
            );
            settings.plan = plan;
        }
        settings.monthly_cap = field(table, "monthly_cap")?;
        ensure!(
            settings
                .monthly_cap
                .is_none_or(|cap| cap.is_finite() && cap > 0.0),
            "monthly_cap must be a positive number of AI credits"
        );
        ensure!(
            settings.plan != "custom" || settings.monthly_cap.is_some(),
            "plan = \"custom\" needs monthly_cap"
        );
        if let Some(pace) = field(table, "pace_credits")? {
            ensure!(
                f64::is_finite(pace) && pace >= 0.0,
                "pace_credits must be zero or more credits per day"
            );
            settings.pace_credits = pace;
        }
        settings.overage = field(table, "overage")?.unwrap_or(false);
        Ok(settings)
    }
}

/// One line of the ledger: one CLI call.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub time: DateTime<Utc>,
    pub session: String,
    pub model: String,
    pub premium_requests: f64,
    pub nano_aiu: u64,
    pub api_ms: u64,
    pub exit_code: i64,
    pub limit_hit: bool,
}

impl Entry {
    pub fn credits(&self) -> f64 {
        self.nano_aiu as f64 / NANO
    }
}

fn ledger_path() -> Option<PathBuf> {
    Some(crate::state::base().ok()?.join("copilot.jsonl"))
}

/// Appends a call to the ledger. Bookkeeping never fails a call.
pub fn record(entry: &Entry) {
    let Some(path) = ledger_path() else { return };
    let Ok(mut line) = serde_json::to_vec(entry) else {
        return;
    };
    line.push(b'\n');
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(&line);
    }
}

fn read_ledger() -> Vec<Entry> {
    let Some(text) = ledger_path().and_then(|path| fs::read_to_string(path).ok()) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// Finds a number under any of `keys`, at any depth.
pub fn find_number(value: &Value, keys: &[&str]) -> Option<f64> {
    match value {
        Value::Object(fields) => keys
            .iter()
            .find_map(|key| fields.get(*key).and_then(Value::as_f64))
            .or_else(|| fields.values().find_map(|value| find_number(value, keys))),
        Value::Array(items) => items.iter().find_map(|value| find_number(value, keys)),
        _ => None,
    }
}

/// Whether the CLI's error text says the allowance is spent (not a plain failure).
pub fn is_limit_text(text: &str) -> bool {
    let text = text.to_lowercase();
    let spent = ["allowance", "quota", "credit", "premium request"]
        .iter()
        .any(|word| text.contains(word));
    (text.contains("exceed") && spent)
        || (spent
            && ["out of", "no remaining", "insufficient", "ran out"]
                .iter()
                .any(|word| text.contains(word)))
        || text.contains("usage limit")
        || text.contains("monthly limit")
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Snapshot {
    sku: String,
    entitlement: f64,
    remaining: f64,
    unlimited: bool,
    overage_permitted: bool,
    overage_count: f64,
    reset: Option<DateTime<Utc>>,
}

#[derive(Default, Serialize, Deserialize)]
struct Cache {
    attempted_at: Option<DateTime<Utc>>,
    read_at: Option<DateTime<Utc>>,
    snapshot: Option<Snapshot>,
}

/// Keeps only plan and quota fields: `premium_interactions` when it has quota, else `chat`.
fn snapshot_from(value: &Value) -> Option<Snapshot> {
    let snapshots = value.get("quota_snapshots")?;
    let premium = &snapshots["premium_interactions"];
    let pick = if premium["has_quota"].as_bool() == Some(true) {
        premium
    } else {
        &snapshots["chat"]
    };
    if !pick.is_object() {
        return None;
    }
    let sku = value["access_type_sku"]
        .as_str()
        .or_else(|| value["copilot_plan"].as_str())
        .unwrap_or("unknown")
        .to_lowercase();
    let reset = value["quota_reset_date"].as_str().and_then(|text| {
        DateTime::parse_from_rfc3339(text)
            .ok()
            .map(|time| time.to_utc())
            .or_else(|| {
                NaiveDate::parse_from_str(text, "%Y-%m-%d")
                    .ok()
                    .map(|date| Utc.from_utc_datetime(&date.and_hms_opt(0, 0, 0).unwrap()))
            })
    });
    Some(Snapshot {
        sku,
        entitlement: pick["entitlement"].as_f64().unwrap_or(0.0),
        remaining: pick["remaining"].as_f64().unwrap_or(0.0),
        unlimited: pick["unlimited"].as_bool().unwrap_or(false),
        overage_permitted: pick["overage_permitted"].as_bool().unwrap_or(false),
        overage_count: pick["overage_count"].as_f64().unwrap_or(0.0),
        reset,
    })
}

fn fetch_gh() -> Option<Value> {
    let mut cmd = Command::new("gh");
    cmd.args(["api", "copilot_internal/user"]);
    let output = crate::adapter::capture(cmd, Duration::from_secs(15)).ok()?;
    if !output.status.success() {
        return None;
    }
    serde_json::from_slice(&output.stdout).ok()
}

/// Reads the cached snapshot and refreshes it at most once every few minutes (a failed attempt counts too).
fn load_snapshot(path: &Path, now: DateTime<Utc>, fetch: impl FnOnce() -> Option<Value>) -> Cache {
    let mut cache: Cache = fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let recent = cache
        .attempted_at
        .is_some_and(|at| (0..REFRESH_SECONDS).contains(&(now - at).num_seconds()));
    if recent {
        return cache;
    }
    cache.attempted_at = Some(now);
    if let Some(snapshot) = fetch().as_ref().and_then(snapshot_from) {
        cache.snapshot = Some(snapshot);
        cache.read_at = Some(now);
    }
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(bytes) = serde_json::to_vec(&cache) {
        let _ = crate::room::atomic_write(path, &bytes);
    }
    cache
}

fn month_start(time: DateTime<Utc>) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(time.year(), time.month(), 1, 0, 0, 0)
        .unwrap()
}

fn next_month_start(time: DateTime<Utc>) -> DateTime<Utc> {
    let (year, month) = if time.month() == 12 {
        (time.year() + 1, 1)
    } else {
        (time.year(), time.month() + 1)
    };
    Utc.with_ymd_and_hms(year, month, 1, 0, 0, 0).unwrap()
}

fn plan_label(sku: &str) -> String {
    if sku.contains("free") {
        "free".into()
    } else {
        sku.into()
    }
}

/// Credits left per day until the reset, for the routing preference.
pub fn pace(window: &Window, now: DateTime<Utc>) -> Option<f64> {
    let credits = window.credits?;
    let days = (window.resets_at? - now).as_seconds_f64() / 86400.0;
    Some((credits.cap - credits.used).max(0.0) / days.max(1.0))
}

/// Reads the quota now. Tests call [`build`] with their own inputs.
pub fn read(settings: &CopilotSettings, home: &Path, now: DateTime<Utc>) -> Quota {
    let cache = load_snapshot(&cache_dir(home).join(CACHE_FILE), now, fetch_gh);
    build(settings, &read_ledger(), &cache, now)
}

fn build(settings: &CopilotSettings, ledger: &[Entry], cache: &Cache, now: DateTime<Utc>) -> Quota {
    let period = month_start(now);
    if let Some(snapshot) = &cache.snapshot
        && let Some(read_at) = cache.read_at
        && snapshot.reset.is_none_or(|reset| reset > now)
    {
        return live(settings, ledger, snapshot, read_at, now);
    }
    estimate(settings, ledger, period, now)
}

fn live(
    settings: &CopilotSettings,
    ledger: &[Entry],
    snapshot: &Snapshot,
    read_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Quota {
    let plan = Some(plan_label(&snapshot.sku));
    if snapshot.unlimited || snapshot.entitlement <= 0.0 {
        return quota(
            "copilot",
            Vec::new(),
            plan,
            Some(if snapshot.unlimited {
                "unlimited"
            } else {
                "no AI credit allowance on this plan"
            }),
        );
    }
    let reset = snapshot.reset.unwrap_or_else(|| next_month_start(now));
    let overage = settings.overage || snapshot.overage_permitted;
    let cap = snapshot.entitlement;
    let mut used = (cap - snapshot.remaining).max(0.0);
    if overage {
        used = used.max(cap + snapshot.overage_count);
    }
    // The counter lags about a minute and is cached for a few minutes: add the calls made since the reading.
    let since: Vec<_> = ledger.iter().filter(|entry| entry.time > read_at).collect();
    let extra: f64 = since.iter().map(|entry| entry.credits()).sum();
    used += extra;
    let hit = since.iter().any(|entry| entry.limit_hit);
    let percent = (used / cap * 100.0) as f32;
    let reading = if hit || (!overage && used >= cap) {
        Reading::Limited
    } else if since.is_empty() && (now - read_at).num_seconds() < REFRESH_SECONDS {
        Reading::Exact(percent)
    } else {
        Reading::Estimate(percent)
    };
    quota(
        "copilot",
        vec![Window {
            name: WINDOW.into(),
            used: reading,
            resets_at: Some(reset),
            read_at: Some(read_at),
            credits: Some(Credits { cap, used }),
        }],
        plan,
        None,
    )
}

/// The next plan allowance above `cap`, if any.
fn next_allowance(cap: f64) -> Option<(&'static str, f64)> {
    PLANS.into_iter().find(|(_, allowance)| *allowance > cap)
}

/// Cap learned from the last limit error of a past month: the credits used up to that call.
fn learned_cap(ledger: &[Entry], period: DateTime<Utc>) -> Option<f64> {
    let hit = ledger
        .iter()
        .filter(|entry| entry.limit_hit && entry.time < period)
        .max_by_key(|entry| entry.time)?;
    let start = month_start(hit.time);
    let sum: f64 = ledger
        .iter()
        .filter(|entry| entry.time >= start && entry.time <= hit.time)
        .map(Entry::credits)
        .sum();
    (sum > 0.0).then_some(sum)
}

fn estimate(
    settings: &CopilotSettings,
    ledger: &[Entry],
    period: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Quota {
    let month: Vec<_> = ledger.iter().filter(|entry| entry.time >= period).collect();
    let used: f64 = month.iter().map(|entry| entry.credits()).sum();
    let hit = month.iter().any(|entry| entry.limit_hit);
    let read_at = month.iter().map(|entry| entry.time).max();
    let reset = next_month_start(now);
    let mut label = settings.plan.clone();
    let mut note = String::from("estimate from the local ledger; gh quota unavailable");
    let mut cap = settings.monthly_cap;
    if let Some((_, table)) = PLANS.iter().find(|(name, _)| *name == settings.plan) {
        cap = cap.or(Some(*table));
    } else if settings.plan == "auto" && cap.is_none() {
        let learned = learned_cap(ledger, period);
        let mut value = learned.unwrap_or(PLANS[0].1);
        label = "free".into();
        if learned.is_some() {
            note.push_str(&format!("; cap {value:.0} learned from a past limit error"));
        } else {
            note.push_str("; default Free cap 200 credits");
        }
        // A call that pushed the month past the cap means a bigger plan.
        while used > value
            && let Some((name, allowance)) = next_allowance(value)
        {
            value = allowance;
            label = name.into();
            note = format!(
                "looks like {}: {allowance:.0} credits/month ({note})",
                name.replace("pro+", "Pro+").replace("pro", "Pro")
            );
        }
        cap = Some(value);
    }
    let plan = Some(label);
    let Some(cap) = cap else {
        return quota(
            "copilot",
            Vec::new(),
            plan,
            Some(&format!(
                "{used:.1} credits used this month; set monthly_cap for a percentage ({note})"
            )),
        );
    };
    let percent = (used / cap * 100.0) as f32;
    let reading = if hit || (!settings.overage && used >= cap) {
        Reading::Limited
    } else {
        Reading::Estimate(percent)
    };
    quota(
        "copilot",
        vec![Window {
            name: WINDOW.into(),
            used: reading,
            resets_at: Some(reset),
            read_at,
            credits: Some(Credits { cap, used }),
        }],
        plan,
        Some(&note),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn at(day: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, day, 12, 0, 0).unwrap()
    }

    fn entry(time: DateTime<Utc>, credits: f64, limit_hit: bool) -> Entry {
        Entry {
            time,
            nano_aiu: (credits * NANO) as u64,
            limit_hit,
            ..Entry::default()
        }
    }

    fn free_account() -> Value {
        json!({
            "access_type_sku": "free_limited_copilot",
            "quota_reset_date": "2027-01-01",
            "login": "must-not-be-kept",
            "quota_snapshots": {
                "chat": {"entitlement": 200, "remaining": 150.5, "overage_permitted": false,
                    "overage_count": 0, "unlimited": false, "has_quota": true},
                "completions": {"entitlement": 0, "unlimited": true},
                "premium_interactions": {"entitlement": 0, "remaining": 0, "has_quota": false}
            }
        })
    }

    #[test]
    fn picks_chat_without_premium_quota_and_keeps_only_quota_fields() {
        let snapshot = snapshot_from(&free_account()).unwrap();
        assert_eq!(snapshot.sku, "free_limited_copilot");
        assert_eq!((snapshot.entitlement, snapshot.remaining), (200.0, 150.5));
        assert_eq!(
            snapshot.reset,
            Some(month_start(at(1)) + chrono::Months::new(1))
        );
        assert!(
            !serde_json::to_string(&snapshot)
                .unwrap()
                .contains("must-not")
        );
        let mut paid = free_account();
        paid["quota_snapshots"]["premium_interactions"] = json!({
            "entitlement": 1500, "remaining": 1000, "has_quota": true, "unlimited": false
        });
        let snapshot = snapshot_from(&paid).unwrap();
        assert_eq!((snapshot.entitlement, snapshot.remaining), (1500.0, 1000.0));
    }

    #[test]
    fn live_counters_win_over_the_ledger_and_calls_after_the_reading_add_up() {
        let settings = CopilotSettings::default();
        let snapshot = snapshot_from(&free_account()).unwrap();
        let cache = Cache {
            attempted_at: Some(at(10)),
            read_at: Some(at(10)),
            snapshot: Some(snapshot),
        };
        // The ledger holds far more than the account says: the account wins.
        let ledger = [entry(at(9), 300.0, false)];
        let quota = build(&settings, &ledger, &cache, at(10));
        assert_eq!(quota.plan.as_deref(), Some("free"));
        let window = &quota.windows[0];
        assert_eq!(window.used, Reading::Exact(24.75));
        assert_eq!(
            window.credits,
            Some(Credits {
                cap: 200.0,
                used: 49.5
            })
        );
        let ledger = [entry(at(10) + chrono::Duration::minutes(1), 5.0, false)];
        let window = &build(&settings, &ledger, &cache, at(10)).windows[0];
        assert_eq!(window.used, Reading::Estimate(27.25));
        let pace = pace(window, at(10)).unwrap();
        assert!((pace - 145.5 / 21.0).abs() < 0.2, "{pace}");
    }

    #[test]
    fn overage_counts_past_one_hundred_percent_and_only_a_limit_error_limits() {
        let mut account = free_account();
        account["quota_snapshots"]["chat"]["remaining"] = json!(0);
        account["quota_snapshots"]["chat"]["overage_permitted"] = json!(true);
        account["quota_snapshots"]["chat"]["overage_count"] = json!(10);
        let cache = Cache {
            attempted_at: Some(at(10)),
            read_at: Some(at(10)),
            snapshot: snapshot_from(&account),
        };
        let quota = build(&CopilotSettings::default(), &[], &cache, at(10));
        assert_eq!(quota.windows[0].used, Reading::Exact(105.0));
        assert_eq!(pace(&quota.windows[0], at(10)), Some(0.0));
        let ledger = [entry(at(10) + chrono::Duration::minutes(1), 1.0, true)];
        let quota = build(&CopilotSettings::default(), &ledger, &cache, at(10));
        assert_eq!(quota.windows[0].used, Reading::Limited);
        // Without overage, an exhausted counter is spent.
        account["quota_snapshots"]["chat"]["overage_permitted"] = json!(false);
        let cache = Cache {
            snapshot: snapshot_from(&account),
            ..cache
        };
        let quota = build(&CopilotSettings::default(), &[], &cache, at(10));
        assert_eq!(quota.windows[0].used, Reading::Limited);
    }

    #[test]
    fn ledger_estimate_learns_a_bigger_plan_and_a_past_cap() {
        let settings = CopilotSettings::default();
        let cache = Cache::default();
        let window = |ledger: &[Entry]| build(&settings, ledger, &cache, at(10));
        let quota = window(&[entry(at(2), 50.0, false)]);
        assert_eq!(quota.windows[0].used, Reading::Estimate(25.0));
        assert!(quota.error.unwrap().contains("default Free cap"));
        let quota = window(&[entry(at(2), 150.0, false), entry(at(3), 100.0, false)]);
        assert_eq!(quota.plan.as_deref(), Some("pro"));
        assert_eq!(quota.windows[0].credits.unwrap().cap, 1500.0);
        assert!(quota.error.unwrap().starts_with("looks like Pro: 1500"));
        // Last month ended with a limit error after 120 credits: that is the cap now.
        let november = Utc.with_ymd_and_hms(2026, 11, 20, 0, 0, 0).unwrap();
        let ledger = [
            entry(november, 100.0, false),
            entry(november + chrono::Duration::hours(1), 20.0, true),
            entry(at(2), 60.0, false),
        ];
        let quota = window(&ledger);
        assert_eq!(quota.windows[0].credits.unwrap().cap, 120.0);
        assert_eq!(quota.windows[0].used, Reading::Estimate(50.0));
        // This month's limit error limits until the reset.
        let ledger = [entry(at(2), 60.0, true)];
        assert_eq!(window(&ledger).windows[0].used, Reading::Limited);
    }

    #[test]
    fn settings_override_the_plan_table_and_overage_keeps_counting() {
        let settings = CopilotSettings {
            plan: "pro".into(),
            ..CopilotSettings::default()
        };
        let cache = Cache::default();
        let quota = build(&settings, &[entry(at(2), 300.0, false)], &cache, at(10));
        assert_eq!(quota.windows[0].credits.unwrap().cap, 1500.0);
        let settings = CopilotSettings {
            monthly_cap: Some(100.0),
            overage: true,
            ..settings
        };
        let quota = build(&settings, &[entry(at(2), 101.0, false)], &cache, at(10));
        assert_eq!(quota.windows[0].used, Reading::Estimate(101.0));
        let spent = CopilotSettings {
            overage: false,
            ..settings
        };
        let quota = build(&spent, &[entry(at(2), 101.0, false)], &cache, at(10));
        assert_eq!(quota.windows[0].used, Reading::Limited);
    }

    #[test]
    fn snapshot_cache_is_refreshed_at_most_every_few_minutes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/copilot-quota.json");
        let calls = std::cell::Cell::new(0);
        let fetch = || {
            calls.set(calls.get() + 1);
            Some(free_account())
        };
        let first = load_snapshot(&path, at(10), fetch);
        assert!(first.snapshot.is_some());
        load_snapshot(&path, at(10) + chrono::Duration::minutes(2), fetch);
        assert_eq!(calls.get(), 1);
        load_snapshot(&path, at(10) + chrono::Duration::minutes(6), || {
            calls.set(calls.get() + 1);
            None
        });
        assert_eq!(calls.get(), 2);
        // A failed fetch keeps the old reading and is not retried at once.
        let kept = load_snapshot(&path, at(10) + chrono::Duration::minutes(7), || {
            panic!("retried")
        });
        assert!(kept.snapshot.is_some());
    }

    #[test]
    fn recognises_limit_errors_and_nano_totals() {
        assert!(is_limit_text(
            "You have exceeded your premium request allowance"
        ));
        assert!(is_limit_text("Error: out of AI credits for this month"));
        assert!(!is_limit_text("Model unavailable"));
        assert!(!is_limit_text("Reasoning effort is not supported"));
        let event = json!({"type": "result", "usage": {"totalNanoAiu": 4760000000_u64}});
        assert_eq!(find_number(&event, &["totalNanoAiu"]), Some(4.76e9));
    }

    #[test]
    fn parses_settings_and_rejects_bad_values() {
        let parse = |text: &str| {
            let mut table: toml::Table = toml::from_str(text).unwrap();
            CopilotSettings::take(&mut table)
        };
        let settings =
            parse("plan = 'Pro+'\nmonthly_cap = 50\npace_credits = 4\noverage = true").unwrap();
        assert_eq!(
            settings,
            CopilotSettings {
                plan: "pro+".into(),
                monthly_cap: Some(50.0),
                pace_credits: 4.0,
                overage: true
            }
        );
        assert_eq!(parse("").unwrap(), CopilotSettings::default());
        for bad in [
            "plan = 'gold'",
            "monthly_cap = 0",
            "pace_credits = -1",
            "plan = 'custom'",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }
}
