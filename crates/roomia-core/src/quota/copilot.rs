//! Copilot quota in AI credits.
//!
//! The live counters come from `gh api copilot_internal/user` (undocumented, uses the user's gh login; only the plan
//! and quota fields are kept, cached outside the room). Without them the quota is an estimate from our own ledger,
//! `$XDG_STATE_HOME/roomia/copilot.jsonl`, which stores the CLI's `totalNanoAiu` for every call.

use std::{fs, io::Write, path::Path, process::Command, time::Duration};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Datelike, NaiveDate, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Credits, Quota, Reading, Window, cache_dir, quota};
use crate::{adapter, instances::LoginState};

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
const MIN_MODEL_SAMPLES: usize = 10;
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

const LEDGER: &str = "copilot.jsonl";

/// Appends a call to the ledger. Bookkeeping never fails a call.
pub fn record(entry: &Entry) {
    let Ok(base) = crate::state::base() else {
        return;
    };
    let Ok(mut line) = serde_json::to_vec(entry) else {
        return;
    };
    line.push(b'\n');
    if let Ok(mut file) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(base.join(LEDGER))
    {
        let _ = file.write_all(&line);
    }
}

fn read_ledger() -> Vec<Entry> {
    let Some(text) = crate::state::base_path()
        .ok()
        .and_then(|base| fs::read_to_string(base.join(LEDGER)).ok())
    else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

struct CallEstimate {
    low: f64,
    high: f64,
    samples: usize,
    matching: usize,
}

fn call_estimate(ledger: &[Entry], model: &str) -> CallEstimate {
    let measured = ledger
        .iter()
        .filter(|entry| entry.exit_code == 0 && !entry.limit_hit && entry.nano_aiu > 0);
    let mut matching: Vec<_> = measured
        .clone()
        .filter(|entry| entry.model == model)
        .map(Entry::credits)
        .collect();
    let same_model = matching.len();
    let (low, high, samples) = if same_model >= MIN_MODEL_SAMPLES {
        matching.sort_unstable_by(f64::total_cmp);
        let low = matching[same_model.div_ceil(10) - 1];
        let high = matching[(same_model * 9).div_ceil(10) - 1];
        (low, high, same_model)
    } else {
        let mut all: Vec<_> = measured.map(Entry::credits).collect();
        all.sort_unstable_by(f64::total_cmp);
        // Small or pooled samples get a broad planning range, not a fitted percentile.
        match (all.first(), all.last()) {
            (Some(low), Some(high)) => (low / 2.0, high * 2.0, all.len()),
            _ => (0.0, f64::INFINITY, 0),
        }
    };
    CallEstimate {
        low: (low * 10.0).floor() / 10.0,
        high: (high * 10.0).ceil() / 10.0,
        samples,
        matching: same_model,
    }
}

/// Estimated low and high credits for a completed call. The ledger records billed AI credits
/// separately from premium requests and API duration. It has no prompt lengths, so prompt size
/// cannot refine the estimate yet. An infinite high end means there are no usable samples.
pub fn estimate_call_credits(model: &str, _prompt_chars: usize) -> (f64, f64) {
    let estimate = call_estimate(&read_ledger(), model);
    (estimate.low, estimate.high)
}

/// Checks the estimate's high end against the remaining credits and explains the result.
pub fn fits(remaining: f64, model: &str, _prompt_chars: usize) -> (bool, String) {
    call_estimate(&read_ledger(), model).fits(remaining)
}

impl CallEstimate {
    fn fits(&self, remaining: f64) -> (bool, String) {
        if self.samples == 0 {
            return (
                false,
                "Insufficient data to assess Copilot fit (0 billed calls)".into(),
            );
        }
        if !remaining.is_finite() || remaining < 0.0 {
            return (false, "Copilot credits remaining are unknown".into());
        }
        let fits = self.high <= remaining;
        let result = if fits {
            "fits estimate"
        } else {
            "exceeds remaining at high end"
        };
        let evidence = if self.matching >= MIN_MODEL_SAMPLES {
            format!("p10–p90 from {} calls for this model", self.matching)
        } else {
            format!(
                "insufficient data for this model, {} of {} calls match, widened observed range",
                self.matching, self.samples
            )
        };
        (
            fits,
            format!(
                "Copilot {:.1}–{:.1} credits estimated, {remaining:.2} left ({result}, {evidence})",
                self.low, self.high
            ),
        )
    }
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
    #[serde(default)]
    verified: bool,
}

#[derive(Default, Serialize, Deserialize)]
struct Cache {
    attempted_at: Option<DateTime<Utc>>,
    read_at: Option<DateTime<Utc>>,
    snapshot: Option<Snapshot>,
    unverified: Option<String>,
}

/// Keeps only plan and quota fields: `premium_interactions` when it has quota, else `chat`.
fn snapshot_from(value: &Value) -> Result<Snapshot> {
    let snapshots = value["quota_snapshots"]
        .as_object()
        .context("missing or invalid quota_snapshots")?;
    let name = if let Some(premium) = snapshots.get("premium_interactions")
        && premium["has_quota"]
            .as_bool()
            .context("missing or invalid quota_snapshots.premium_interactions.has_quota")?
    {
        "premium_interactions"
    } else {
        "chat"
    };
    let missing = |field| format!("missing or invalid quota_snapshots.{name}.{field}");
    let pick = snapshots
        .get(name)
        .and_then(Value::as_object)
        .with_context(|| format!("missing or invalid quota_snapshots.{name}"))?;
    let flag = |field| {
        pick.get(field)
            .and_then(Value::as_bool)
            .with_context(|| missing(field))
    };
    let number = |field| pick.get(field).and_then(Value::as_f64);
    let entitlement = number("entitlement")
        .filter(|cap| *cap >= 0.0)
        .with_context(|| missing("entitlement"))?;
    let has_quota = flag("has_quota")?;
    let unlimited = flag("unlimited")?;
    ensure!(
        unlimited || has_quota || entitlement == 0.0,
        "inconsistent quota_snapshots.{name}.has_quota and entitlement"
    );
    ensure!(
        flag("token_based_billing")?,
        "quota_snapshots.{name} has no AI credit counter"
    );
    let remaining = number("quota_remaining")
        .filter(|remaining| *remaining <= entitlement)
        .or_else(|| {
            let percent = number("percent_remaining").filter(|p| (0.0..=100.0).contains(p))?;
            Some(entitlement * (percent / 100.0))
        })
        .with_context(|| missing("quota_remaining and percent_remaining"))?;
    let overage_permitted = flag("overage_permitted")?;
    let overage_count = number("overage_count")
        .filter(|count| *count >= 0.0)
        .with_context(|| missing("overage_count"))?;
    let sku = value["access_type_sku"]
        .as_str()
        .or_else(|| value["copilot_plan"].as_str())
        .filter(|sku| !sku.is_empty())
        .context("missing or invalid access_type_sku and copilot_plan")?
        .to_lowercase();
    let reset = value["quota_reset_date"]
        .as_str()
        .and_then(|text| {
            DateTime::parse_from_rfc3339(text)
                .ok()
                .map(|time| time.to_utc())
                .or_else(|| {
                    NaiveDate::parse_from_str(text, "%Y-%m-%d")
                        .ok()
                        .map(|date| Utc.from_utc_datetime(&date.and_hms_opt(0, 0, 0).unwrap()))
                })
        })
        .context("missing or invalid quota_reset_date")?;
    Ok(Snapshot {
        sku,
        entitlement,
        remaining,
        unlimited,
        overage_permitted,
        overage_count,
        reset: Some(reset),
        verified: true,
    })
}

enum GhFailure {
    AuthRequired,
    Unavailable,
}

fn fetch_gh(mut cmd: Command, timeout: Duration) -> Result<serde_json::Result<Value>, GhFailure> {
    cmd.args([
        "api",
        "copilot_internal/user",
        "--jq",
        "{access_type_sku, copilot_plan, quota_reset_date, quota_snapshots}",
    ]);
    let output = adapter::capture(cmd, timeout).map_err(|_| GhFailure::Unavailable)?;
    match output.status.code() {
        Some(0) => Ok(serde_json::from_slice(&output.stdout)),
        Some(4) => Err(GhFailure::AuthRequired),
        // An expired login may be reported by the quota endpoint as HTTP 401.
        Some(1)
            if String::from_utf8_lossy(&output.stderr).lines().any(|line| {
                line.starts_with("gh: ") && line.trim_end().ends_with(" (HTTP 401)")
            }) =>
        {
            Err(GhFailure::AuthRequired)
        }
        _ => Err(GhFailure::Unavailable),
    }
}

/// Checks a fresh quota reading so a stale snapshot cannot stand in for a login.
pub(crate) fn login_state(
    program: &Path,
    workspace: &Path,
    dir: Option<&Path>,
    timeout: Duration,
) -> LoginState {
    let mut cmd = adapter::login_check_command(program.as_os_str());
    cmd.current_dir(workspace).env("GH_PROMPT_DISABLED", "1");
    // `gh` is a system helper: what it runs comes from the same folders, never PATH.
    if let Ok(path) = std::env::join_paths(roomia_platform::programs::helper_dirs()) {
        cmd.env("PATH", path);
    }
    if let Some(dir) = dir {
        cmd.env("GH_CONFIG_DIR", dir);
    }
    match fetch_gh(cmd, timeout) {
        Ok(Ok(value)) if snapshot_from(&value).is_ok() => LoginState::LoggedIn,
        Err(GhFailure::AuthRequired) => LoginState::LoggedOut,
        _ => LoginState::Unknown,
    }
}

/// Reads the cached snapshot and refreshes it at most once every few minutes (a failed attempt counts too).
fn load_snapshot(
    path: &Path,
    now: DateTime<Utc>,
    fetch: impl FnOnce() -> Option<serde_json::Result<Value>>,
) -> Cache {
    let mut cache = read_cache(path);
    let recent = cache
        .attempted_at
        .is_some_and(|at| (0..REFRESH_SECONDS).contains(&(now - at).num_seconds()));
    if recent {
        return cache;
    }
    cache.attempted_at = Some(now);
    if let Some(response) = fetch() {
        match response
            .context("invalid JSON response")
            .and_then(|value| snapshot_from(&value))
        {
            Ok(snapshot) => {
                cache.snapshot = Some(snapshot);
                cache.read_at = Some(now);
                cache.unverified = None;
            }
            Err(error) => {
                cache.snapshot = None;
                cache.read_at = Some(now);
                cache.unverified = Some(error.to_string());
            }
        }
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
    let cache = load_snapshot(&cache_dir(home).join(CACHE_FILE), now, || {
        let mut gh = roomia_platform::programs::command("gh");
        crate::adapter::restrict_for(&mut gh, "copilot");
        fetch_gh(gh, Duration::from_secs(15)).ok()
    });
    build(settings, &read_ledger(), &cache, now)
}

/// Read the last live snapshot and ledger without attempting a refresh.
pub fn read_cached(settings: &CopilotSettings, home: &Path, now: DateTime<Utc>) -> Quota {
    let cache = read_cache(&cache_dir(home).join(CACHE_FILE));
    build(settings, &read_ledger(), &cache, now)
}

fn read_cache(path: &Path) -> Cache {
    crate::state::read_json(path).unwrap_or_default()
}

fn build(settings: &CopilotSettings, ledger: &[Entry], cache: &Cache, now: DateTime<Utc>) -> Quota {
    let unverified = cache.unverified.as_deref().or_else(|| {
        cache
            .snapshot
            .as_ref()
            .is_some_and(|snapshot| !snapshot.verified)
            .then_some("cached counter predates field verification")
    });
    if let Some(reason) = unverified {
        return quota(
            "copilot",
            vec![Window {
                name: WINDOW.into(),
                used: Reading::Unknown,
                resets_at: None,
                read_at: cache.read_at,
                credits: None,
            }],
            None,
            Some(&format!("{WINDOW} counter unverified: {reason}")),
        );
    }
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
    if overage && snapshot.overage_count > 0.0 {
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
        (!since.is_empty()).then_some("Month includes calls from the shared local ledger"),
    )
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
    // The ledger has no account identifiers. Even a past limit cannot identify an account's cap.
    let plan = (settings.plan != "auto").then(|| settings.plan.clone());
    let cap = settings.monthly_cap.or_else(|| {
        PLANS
            .iter()
            .find(|(name, _)| *name == settings.plan)
            .map(|(_, cap)| *cap)
    });
    let note = if cap.is_some() {
        "gh quota unavailable; estimate from the shared local ledger and configured cap".into()
    } else {
        format!(
            "gh quota unavailable; account cap unknown ({used:.1} credits in the shared local ledger this month)"
        )
    };
    let reading = if hit || (!settings.overage && cap.is_some_and(|cap| used >= cap)) {
        Reading::Limited
    } else {
        cap.map_or(Reading::Unknown, |cap| {
            Reading::Estimate((used / cap * 100.0) as f32)
        })
    };
    quota(
        "copilot",
        vec![Window {
            name: WINDOW.into(),
            used: reading,
            resets_at: Some(reset),
            read_at,
            credits: cap.map(|cap| Credits { cap, used }),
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
                "chat": {"entitlement": 200, "quota_remaining": 150.5, "overage_permitted": false,
                    "overage_count": 0, "unlimited": false, "has_quota": true, "token_based_billing": true},
                "completions": {"entitlement": 0, "unlimited": true},
                "premium_interactions": {"entitlement": 0, "remaining": 0, "has_quota": false}
            }
        })
    }

    fn live_sample() -> Value {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.roomia/deliverables/quota-honesty/copilot-live-sample.json");
        match fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap(),
            // The room fixture is gitignored. Keep the relevant captured values for clean checkouts.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let mut value = free_account();
                value["quota_snapshots"]["chat"] = json!({
                    "entitlement": 200, "quota_remaining": 175.9, "percent_remaining": 87.9,
                    "remaining": 175, "credits_used": 24, "overage_permitted": false,
                    "overage_count": 0, "unlimited": false, "has_quota": true, "token_based_billing": true
                });
                value
            }
            Err(error) => panic!("could not read the captured Copilot quota: {error}"),
        }
    }

    #[test]
    fn live_sample_prefers_fractional_counter_then_percent() {
        let mut response = live_sample();
        let snapshot = snapshot_from(&response).unwrap();
        assert_eq!((snapshot.entitlement, snapshot.remaining), (200.0, 175.9));
        let report = live(&CopilotSettings::default(), &[], &snapshot, at(3), at(3));
        let window = &report.windows[0];
        assert_eq!(report.plan.as_deref(), Some("free"));
        assert_eq!(window.used, Reading::Exact(12.05));
        assert!(window.label("copilot", at(3)).contains("24.1/200 credits"));

        response["quota_snapshots"]["chat"]
            .as_object_mut()
            .unwrap()
            .remove("quota_remaining");
        let percentage = snapshot_from(&response).unwrap();
        assert!((percentage.remaining - 175.8).abs() < 1e-10);
    }

    #[test]
    fn missing_renamed_or_invalid_fields_are_unverified() {
        for field in [
            "entitlement",
            "unlimited",
            "has_quota",
            "token_based_billing",
            "overage_permitted",
            "overage_count",
        ] {
            let mut response = live_sample();
            response["quota_snapshots"]["chat"][field] = Value::Null;
            assert!(
                snapshot_from(&response)
                    .unwrap_err()
                    .to_string()
                    .contains(field)
            );
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CACHE_FILE);
        let saved = load_snapshot(&path, at(3), || Some(Ok(live_sample())));
        assert!(saved.snapshot.is_some());
        let read_at = at(3) + chrono::Duration::minutes(6);
        let mut renamed = live_sample();
        let chat = renamed["quota_snapshots"]["chat"].as_object_mut().unwrap();
        let remaining = chat.remove("quota_remaining").unwrap();
        chat.insert("remaining_credits".into(), remaining);
        chat.remove("percent_remaining");
        let invalid = load_snapshot(&path, read_at, || Some(Ok(renamed)));
        let reused = load_snapshot(&path, read_at, || panic!("retried"));
        for cache in [invalid, reused] {
            let quota = build(
                &CopilotSettings::default(),
                &[entry(at(2), 20.0, false)],
                &cache,
                read_at,
            );
            assert_eq!(quota.windows[0].used, Reading::Unknown);
            assert!(quota.windows[0].credits.is_none());
            assert!(quota.error.unwrap().contains(
                "Month counter unverified: missing or invalid quota_snapshots.chat.quota_remaining"
            ));
        }
        let refreshed = load_snapshot(&path, read_at + chrono::Duration::minutes(6), || {
            Some(Ok(live_sample()))
        });
        assert!(refreshed.unverified.is_none());
        assert!(refreshed.snapshot.is_some());
    }

    #[test]
    fn old_cached_counter_is_unverified_until_refreshed() {
        let mut old = serde_json::to_value(snapshot_from(&free_account()).unwrap()).unwrap();
        old.as_object_mut().unwrap().remove("verified");
        let cache = Cache {
            snapshot: Some(serde_json::from_value(old).unwrap()),
            read_at: Some(at(10)),
            ..Cache::default()
        };
        let quota = build(&CopilotSettings::default(), &[], &cache, at(10));
        assert_eq!(quota.windows[0].used, Reading::Unknown);
        assert!(quota.error.unwrap().contains("unverified"));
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
            "entitlement": 1500, "quota_remaining": 1000, "has_quota": true,
            "unlimited": false, "overage_permitted": false, "overage_count": 0,
            "token_based_billing": true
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
            ..Cache::default()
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
        account["quota_snapshots"]["chat"]["overage_permitted"] = json!(true);
        let cache = Cache {
            read_at: Some(at(10)),
            snapshot: Some(snapshot_from(&account).unwrap()),
            ..Cache::default()
        };
        let quota = build(&CopilotSettings::default(), &[], &cache, at(10));
        assert_eq!(quota.windows[0].used, Reading::Exact(24.75));
        account["quota_snapshots"]["chat"]["quota_remaining"] = json!(0);
        account["quota_snapshots"]["chat"]["overage_count"] = json!(10);
        let cache = Cache {
            snapshot: Some(snapshot_from(&account).unwrap()),
            ..cache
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
            snapshot: Some(snapshot_from(&account).unwrap()),
            ..cache
        };
        let quota = build(&CopilotSettings::default(), &[], &cache, at(10));
        assert_eq!(quota.windows[0].used, Reading::Limited);
    }

    #[test]
    fn shared_ledger_cannot_infer_a_plan_or_learn_a_cap() {
        let settings = CopilotSettings::default();
        let cache = Cache::default();
        let window = |ledger: &[Entry]| build(&settings, ledger, &cache, at(10));
        // Two Free accounts could each have spent these amounts.
        let quota = window(&[entry(at(2), 150.0, false), entry(at(3), 100.0, false)]);
        assert_eq!(quota.plan, None);
        assert_eq!(quota.windows[0].credits, None);
        assert_eq!(quota.windows[0].used, Reading::Unknown);
        assert!(
            quota
                .error
                .unwrap()
                .contains("250.0 credits in the shared local ledger")
        );
        // A past limit after 120 credits gives no way to attribute those credits to one account.
        let november = Utc.with_ymd_and_hms(2026, 11, 20, 0, 0, 0).unwrap();
        let ledger = [
            entry(november, 100.0, false),
            entry(november + chrono::Duration::hours(1), 20.0, true),
            entry(at(2), 60.0, false),
        ];
        let quota = window(&ledger);
        assert_eq!(quota.windows[0].credits, None);
        assert_eq!(quota.windows[0].used, Reading::Unknown);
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
    fn three_billed_calls_produce_a_wide_range_and_a_fit_reason() {
        assert_eq!(estimate_call_credits("auto", 10), (0.0, f64::INFINITY));
        let (fit, reason) = fits(175.9, "auto", 10);
        assert!(!fit);
        assert!(reason.contains("0 billed calls"));

        for (nano_aiu, api_ms) in [
            (1_145_674_000, 55_659),
            (2_529_748_000, 126_694),
            (2_628_980_000, 186_779),
        ] {
            record(&Entry {
                time: at(3),
                model: "auto".into(),
                premium_requests: 1.0,
                nano_aiu,
                api_ms,
                ..Entry::default()
            });
        }
        record(&Entry {
            time: at(3),
            model: "auto".into(),
            premium_requests: 1.0,
            api_ms: 4,
            ..Entry::default()
        });
        record(&Entry {
            exit_code: 1,
            ..entry(at(3), 100.0, false)
        });
        assert_eq!(estimate_call_credits("auto", 50_000), (0.5, 5.3));
        assert_eq!(estimate_call_credits("unseen-model", 10), (0.5, 5.3));
        let (fit, reason) = fits(5.3, "auto", 50_000);
        assert!(fit);
        assert!(reason.contains("insufficient data"));
        assert!(reason.contains("3 of 3 calls match"));
        let (fit, reason) = fits(5.29, "unseen-model", 10);
        assert!(!fit);
        assert!(reason.contains("0 of 3 calls match"));
        assert_eq!(reason.lines().count(), 1);
    }

    #[test]
    fn enough_measurements_use_the_requested_models_percentiles() {
        let mut ledger: Vec<_> = (1..=10)
            .map(|credits| Entry {
                model: "requested".into(),
                ..entry(at(3), f64::from(credits), false)
            })
            .collect();
        ledger.push(entry(at(3), 100.0, false));
        let estimate = call_estimate(&ledger, "requested");
        assert_eq!((estimate.low, estimate.high), (1.0, 9.0));
        let (fit, reason) = estimate.fits(9.0);
        assert!(fit);
        assert!(reason.contains("p10–p90 from 10 calls"));
    }

    #[test]
    fn snapshot_cache_is_refreshed_at_most_every_few_minutes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/copilot-quota.json");
        let calls = std::cell::Cell::new(0);
        let fetch = || {
            calls.set(calls.get() + 1);
            Some(Ok(free_account()))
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
