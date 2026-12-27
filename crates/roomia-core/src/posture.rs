//! The leader's posture: what the room's setup says about how the leader should work right now,
//! and the short briefing that tells it. The setup is every installed account, whether it is free,
//! its windows (5 h, weekly, monthly) with usage, thresholds and reset, and above all the leader's own
//! account. Every rule lives in [`assess`]; `posture` in `~/.config/roomia/settings.json`
//! and `room.toml` tune the thresholds, force a mode or replace an advice text. The room wins
//! per field.
//!
//! The per-action cost estimate (`action_cost`) takes the same [`Setup`]. [`assess`] and
//! [`briefing`] are pure, so they can run at any time.

use std::{
    fmt::Write,
    fs,
    path::{Path, PathBuf},
};

use chrono::{DateTime, Local, TimeDelta, Utc};
use serde::Serialize;

use crate::{
    call_policy::field,
    quota::{Quota, Reading, Window},
    settings::{self, SettingsFile},
};

/// How much the leader should do itself, from its own quota.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// The leader's own quota is tight: only dispatch, check and commit.
    Conserve,
    /// Weigh every action: delegate unless doing it costs about the same as explaining it.
    Balanced,
    /// The leader's spare quota resets soon: it may do more itself.
    Spend,
    /// No reading of the leader's quota: act as in `Conserve` until one arrives.
    Unknown,
}

impl Mode {
    const ALL: [Self; 4] = [Self::Conserve, Self::Balanced, Self::Spend, Self::Unknown];

    /// The mode's name as written in `[posture] mode` and shown in the briefing.
    pub fn name(self) -> &'static str {
        match self {
            Self::Conserve => "conserve",
            Self::Balanced => "balanced",
            Self::Spend => "spend",
            Self::Unknown => "unknown",
        }
    }

    /// The advice in a few words, for the reminder.
    fn hint(self) -> &'static str {
        match self {
            Self::Conserve => "dispatch, check and commit only",
            Self::Balanced => "delegate unless briefing costs as much as doing it",
            Self::Spend => "do more yourself before the reset",
            Self::Unknown => "act as conserve until a reading arrives",
        }
    }

    fn advice(self) -> &'static str {
        match self {
            Self::Conserve => {
                "Your quota is tight: only dispatch, check results and commit; delegate all reading, coding and review."
            }
            Self::Balanced => {
                "Use route with your session length before long work. Compare doing it with briefing a delegate and budget for verification."
            }
            Self::Spend => {
                "Your spare quota resets soon and is lost unused: do more yourself, still delegating what others fit better."
            }
            Self::Unknown => {
                "Confirm your quota before long work. Reserve quota for verification while your headroom is uncertain."
            }
        }
    }
}

/// One account the room can call, or the leader's own.
#[derive(Clone, Debug)]
pub struct Account {
    /// `quota.agent` is the account's id, which costs and jobs record.
    pub quota: Quota,
    /// The name the user gave the account (`crate::names`), the id when none. It never changes
    /// with the role.
    pub name: String,
    pub agents: Vec<String>,
    pub config_dir: Option<PathBuf>,
    /// Free or local: using it spends no provider quota.
    pub free: bool,
    pub leader: bool,
    /// The primary of several accounts of one service (the built-in agent): marked in the briefing.
    pub primary: bool,
}

impl Account {
    /// The account's own name with its marks, such as `claude2 (leader)`.
    pub fn label(&self) -> String {
        let marks: Vec<_> = [(self.primary, "primary"), (self.leader, "leader")]
            .into_iter()
            .filter_map(|(on, mark)| on.then_some(mark))
            .collect();
        if marks.is_empty() {
            self.name.clone()
        } else {
            format!("{} ({})", self.name, marks.join(", "))
        }
    }
}

/// Everything posture reads: the accounts the room can call, the leader and its recent readings.
#[derive(Clone, Debug, Default)]
pub struct Setup {
    pub accounts: Vec<Account>,
    /// The leader's adapter, when known; used for the advice on how to get a reading.
    pub leader_adapter: Option<String>,
    /// A problem with the explicitly selected leader account.
    pub leader_issue: Option<String>,
    /// Cheap local-model readiness snapshot, present only when local is in the room.
    pub local_status: Option<crate::adapters::local::LocalStatus>,
    /// Cheap backlog worker snapshot.
    pub worker_status: Option<crate::worker::Status>,
    /// Earlier readings of the leader's own windows, for its burn rate (`crate::burn`).
    pub leader_readings: Vec<crate::burn::Sample>,
    /// The selected leader's recorded usage in this room for the delegation estimate.
    pub leader_usage: Option<crate::leader_usage::RoomUsage>,
    pub quota_history: crate::action_cost::QuotaHistory,
    /// The OpenCode providers of each OpenCode account (by `quota.agent`). An account with
    /// providers is avoided only when its Free window and every provider are limited.
    pub providers: std::collections::BTreeMap<String, Vec<crate::quota::ProviderStatus>>,
}

impl Setup {
    /// The account marked as the leader, if one of the setup's accounts is.
    pub fn leader(&self) -> Option<&Account> {
        self.accounts.iter().find(|account| account.leader)
    }
}

/// The leader's adapter from the MCP client name sent at initialize.
pub fn leader_adapter(client: &str) -> Option<&'static str> {
    let client = client.to_ascii_lowercase();
    [
        ("claude", "claude"),
        ("codex", "codex"),
        ("gemini", "agy"),
        ("antigravity", "agy"),
        ("agy", "agy"),
        ("opencode", "opencode"),
        ("copilot", "copilot"),
        ("cursor", "cursor"),
        ("devin", "devin"),
    ]
    .into_iter()
    .find_map(|(word, adapter)| client.contains(word).then_some(adapter))
}

/// Whether an account spends no provider quota: a local model, a free plan or a free model.
pub fn is_free(adapter: &str, plan: Option<&str>, model: Option<&str>) -> bool {
    match adapter {
        "local" => true,
        // Cursor and Devin show no plan or balance; their free plans' limits are unknown.
        "copilot" | "cursor" | "devin" => false,
        // OpenCode reports the free allowance even when the selected model is paid.
        "opencode" => model.is_some_and(|model| {
            model
                .split('#')
                .next()
                .is_some_and(|name| name.ends_with("-free"))
        }),
        _ => matches!(plan, Some("free" | "local")),
    }
}

/// The thresholds behind every rule, in percent of the account's share of a window.
#[derive(Clone, Debug, PartialEq)]
pub struct Rules {
    /// Force a mode instead of computing it.
    pub mode: Option<Mode>,
    /// The leader's account name, when detection picks the wrong one.
    pub leader: Option<String>,
    /// The leader is tight once any window reaches this.
    pub tight_used: f32,
    /// The leader is tight once a long window is this many points ahead of an even pace.
    pub ahead_of_pace: f32,
    /// Quota left that counts as spare when the window ends within `spare_within`.
    pub spare_left: f32,
    /// The last part of a window, as a fraction of its length, where spare quota should be used.
    pub spare_within: f64,
    /// Other accounts at or above this are listed to avoid.
    pub avoid_used: f32,
    /// A leader reading older than this is stale for posture and is shown with its age.
    pub stale_minutes: i64,
    /// Repeat the posture on a tool reply once it has not been shown for this long; 0 only on a
    /// change of mode.
    pub remind_minutes: i64,
    texts: [Option<String>; 4],
}

impl Default for Rules {
    fn default() -> Self {
        Self {
            mode: None,
            leader: None,
            tight_used: 80.0,
            ahead_of_pace: 20.0,
            spare_left: 30.0,
            spare_within: 0.15,
            avoid_used: 90.0,
            stale_minutes: 30,
            remind_minutes: 0,
            texts: Default::default(),
        }
    }
}

/// The roomia config folder for `home`: `$XDG_CONFIG_HOME/roomia` when it is set and not empty
/// (as in `quota::config_root`), else `home/.config/roomia`.
fn config_dir(home: &Path, xdg: Option<PathBuf>) -> PathBuf {
    xdg.filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| home.join(".config"))
        .join("roomia")
}

impl Rules {
    /// `posture` from `settings.json`, then from `room.toml` (the room wins per field).
    /// The user settings are read from `$XDG_CONFIG_HOME/roomia`, else `HOME/.config/roomia`, like
    /// every other roomia config reader.
    pub fn load(home: Option<&Path>, room: &Path) -> Self {
        let dir = home
            .map(|home| config_dir(home, std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from)));
        Self::load_from(dir.as_deref(), room)
    }

    /// `posture` from `settings.json` only.
    pub fn load_user(home: Option<&Path>) -> Self {
        let dir = home
            .map(|home| config_dir(home, std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from)));
        Self::from_dir(dir.as_deref())
    }

    /// `load` for a room that is not trusted: the room's `[posture]` numbers still apply, but
    /// its advice strings — room-authored text — do not.
    pub fn load_untrusted(home: Option<&Path>, room: &Path) -> Self {
        let mut rules = Self::load(home, room);
        rules.texts = Self::load_user(home).texts;
        rules
    }

    fn load_from(dir: Option<&Path>, room: &Path) -> Self {
        let mut rules = Self::from_dir(dir);
        if let Ok(text) = fs::read_to_string(room.join("room.toml")) {
            rules.apply(&text);
        }
        rules
    }

    fn from_dir(dir: Option<&Path>) -> Self {
        let mut rules = Self::default();
        if let Some(dir) = dir
            && let Ok(file) = SettingsFile::load(&dir.join(settings::FILE_NAME))
            && let Some(table) = file.section_toml("posture")
        {
            rules.apply_table(table);
        }
        rules
    }

    /// Applies a `[posture]` table from TOML text over the settings already loaded.
    pub fn apply(&mut self, text: &str) {
        let Ok(mut root) = toml::from_str::<toml::Table>(text) else {
            return;
        };
        let Some(toml::Value::Table(table)) = root.remove("posture") else {
            return;
        };
        self.apply_table(table);
    }

    fn apply_table(&mut self, mut table: toml::Table) {
        if let Ok(Some(mode)) = field::<String>(&mut table, "mode") {
            // `auto` clears a forced mode; an unknown name (a typo) keeps the one already set.
            if mode == "auto" {
                self.mode = None;
            } else if let Some(known) = Mode::ALL.into_iter().find(|known| known.name() == mode) {
                self.mode = Some(known);
            }
        }
        if let Ok(Some(leader)) = field::<String>(&mut table, "leader") {
            self.leader = Some(leader).filter(|name| !name.is_empty());
        }
        let mut percent = |key: &str, value: &mut f32| {
            if let Ok(Some(number)) = field::<f64>(&mut table, key)
                && (0.0..=100.0).contains(&number)
            {
                *value = number as f32;
            }
        };
        percent("tight_used", &mut self.tight_used);
        percent("ahead_of_pace", &mut self.ahead_of_pace);
        percent("spare_left", &mut self.spare_left);
        percent("avoid_used", &mut self.avoid_used);
        if let Ok(Some(value)) = field::<f64>(&mut table, "spare_within")
            && (0.0..=1.0).contains(&value)
        {
            self.spare_within = value;
        }
        for (key, minutes) in [
            ("stale_minutes", &mut self.stale_minutes),
            ("remind_minutes", &mut self.remind_minutes),
        ] {
            if let Ok(Some(value)) = field::<i64>(&mut table, key)
                && value >= 0
            {
                *minutes = value;
            }
        }
        for (mode, text) in Mode::ALL.into_iter().zip(&mut self.texts) {
            if let Ok(Some(value)) = field::<String>(&mut table, mode.name()) {
                *text = Some(value).filter(|value| !value.trim().is_empty());
            }
        }
    }

    /// The advice text for `mode`, the user's own text when one is set, else the default.
    pub fn advice(&self, mode: Mode) -> &str {
        self.custom_advice(mode).unwrap_or(mode.advice())
    }

    fn custom_advice(&self, mode: Mode) -> Option<&str> {
        let index = Mode::ALL.iter().position(|known| *known == mode).unwrap();
        self.texts[index].as_deref()
    }
}

/// The leader's mode, why it holds, what to use first and what to avoid.
#[derive(Clone, Debug, Serialize)]
pub struct Posture {
    pub mode: Mode,
    /// Why this mode, from the leader's windows.
    pub reason: String,
    pub advice: String,
    /// Spend these first: free accounts, and paid quota that resets soon unused.
    pub use_first: Vec<String>,
    /// At or near their limit.
    pub avoid: Vec<String>,
}

/// How full a window is, in percent of the account's share of it.
struct Load {
    used: f32,
    left: f32,
    until_reset: Option<TimeDelta>,
    /// The part of the window already gone, 0 to 1, when its length and reset are known.
    elapsed: Option<f64>,
}

fn length(window: &Window) -> Option<TimeDelta> {
    if window.is_five_hour() {
        Some(TimeDelta::hours(5))
    } else if window.is_weekly() {
        Some(TimeDelta::days(7))
    } else if window.name == "Month" {
        Some(TimeDelta::days(30))
    } else {
        None
    }
}

fn load(quota: &Quota, window: &Window, now: DateTime<Utc>) -> Option<Load> {
    let share = quota
        .limit_for(window)
        .map_or(100.0, |limit| f32::from(limit.cap));
    let used = if share == 0.0 {
        100.0
    } else {
        let used = match window.used {
            Reading::Exact(value) | Reading::Estimate(value) | Reading::Range(_, value) => value,
            Reading::Limited => 100.0,
            Reading::Unknown => return None,
        };
        // Not capped at 100, so 100.6 shows as 101 here as in the quota display.
        (100.0 * used / share).max(0.0)
    };
    let until_reset = window
        .resets_at
        .map(|reset| reset - now)
        .filter(|until| *until > TimeDelta::zero());
    let elapsed = length(window).zip(until_reset).map(|(length, until)| {
        (1.0 - until.num_seconds() as f64 / length.num_seconds() as f64).clamp(0.0, 1.0)
    });
    Some(Load {
        used,
        left: (100.0 - used).max(0.0),
        until_reset,
        elapsed,
    })
}

fn short(window: &Window) -> String {
    match window.name.as_str() {
        "5 h" => "5h".into(),
        "Weekly" => "week".into(),
        name if name.starts_with("5 h ") => format!("5h {}", &name[4..]),
        name if name.starts_with("Weekly ") => format!("week {}", &name[7..]),
        name => name.to_lowercase(),
    }
}

fn duration(delta: TimeDelta) -> String {
    let minutes = delta.num_minutes().max(1);
    if minutes < 60 {
        format!("{minutes} min")
    } else if minutes < 48 * 60 {
        format!("{} h", (minutes + 30) / 60)
    } else {
        format!("{} d", (minutes + 12 * 60) / (24 * 60))
    }
}

/// The windows of the account that hold quota left that will be lost at a reset coming soon.
fn spare(account: &Account, rules: &Rules, now: DateTime<Utc>) -> Option<String> {
    account.quota.windows.iter().find_map(|window| {
        let load = load(&account.quota, window, now)?;
        let length = length(window)?;
        let until = load.until_reset?;
        (load.left >= rules.spare_left
            && until.num_seconds() as f64 <= rules.spare_within * length.num_seconds() as f64)
            .then(|| {
                format!(
                    "{} {:.0}% left, resets in {}",
                    short(window),
                    load.left,
                    duration(until)
                )
            })
    })
}

fn full(account: &Account, rules: &Rules, now: DateTime<Utc>) -> Option<String> {
    full_in(account, rules, now, |_| true)
}

/// `full`, looking only at the windows `only` accepts.
fn full_in(
    account: &Account,
    rules: &Rules,
    now: DateTime<Utc>,
    only: impl Fn(&Window) -> bool,
) -> Option<String> {
    account
        .quota
        .windows
        .iter()
        .filter(|w| only(w))
        .find_map(|window| {
            let load = load(&account.quota, window, now)?;
            let limit = account.quota.limit_for(window);
            let reached = limit.is_some_and(|limit| limit.reached(window.used));
            let threshold = if window.is_five_hour() {
                rules.avoid_used
            } else {
                rules.avoid_used.max(95.0)
            };
            (reached || load.used >= threshold).then(|| {
                let what = if reached || window.used == Reading::Limited {
                    if account.free && window.used == Reading::Limited {
                        "free allowance limit".to_owned()
                    } else {
                        format!("{} limit", short(window))
                    }
                } else {
                    format!("{} {:.0}%", short(window), load.used)
                };
                match load.until_reset {
                    Some(until) => format!("{what}, resets in {}", duration(until)),
                    None => what,
                }
            })
        })
}

/// One limited provider with when it returns, for the briefing.
fn provider_limit(provider: &crate::quota::ProviderStatus, now: DateTime<Utc>) -> String {
    match provider.state {
        crate::quota::ProviderState::Until(until) if until > now => {
            format!("{} (resets in {})", provider.name, duration(until - now))
        }
        _ => format!("{} (limit)", provider.name),
    }
}

/// The leader's mode and why, from its own windows.
fn leader_mode(leader: Option<&Account>, rules: &Rules, now: DateTime<Utc>) -> (Mode, String) {
    let Some(leader) = leader else {
        return (Mode::Unknown, "no account matches the leader".into());
    };
    let mut loads = Vec::new();
    let mut uncertain = None;
    for window in &leader.quota.windows {
        let zero_share = leader
            .quota
            .limit_for(window)
            .is_some_and(|limit| limit.cap == 0);
        let stale = window.read_at.is_some_and(|at| {
            at > now
                || TimeDelta::try_minutes(rules.stale_minutes).is_some_and(|age| now - at > age)
        });
        let expired = window.resets_at.is_some_and(|reset| reset <= now);
        if !zero_share
            && (stale || expired || window.read_at.is_none() || window.used == Reading::Unknown)
        {
            uncertain.get_or_insert_with(|| {
                let reason = if expired {
                    "expired"
                } else if stale {
                    "stale"
                } else {
                    "unavailable"
                };
                format!("{} quota reading {reason}", short(window))
            });
        } else if let Some(load) = load(&leader.quota, window, now) {
            loads.push((window, load));
        }
    }
    if loads.is_empty() {
        return if let Some(reason) = uncertain {
            (Mode::Unknown, reason)
        } else if leader.free {
            (Mode::Balanced, "your account is free".into())
        } else {
            (Mode::Unknown, "no reading of your quota".into())
        };
    }
    for (window, load) in &loads {
        if load.used >= rules.tight_used {
            return (
                Mode::Conserve,
                format!("{} {:.0}% used", short(window), load.used),
            );
        }
    }
    for (window, load) in &loads {
        if let Some(elapsed) = load.elapsed
            && length(window).is_some_and(|length| length >= TimeDelta::days(1))
            && load.used - (elapsed * 100.0) as f32 >= rules.ahead_of_pace
        {
            return (
                Mode::Conserve,
                format!(
                    "{} {:.0}% used with {:.0}% of it gone",
                    short(window),
                    load.used,
                    elapsed * 100.0
                ),
            );
        }
    }
    if let Some(reason) = uncertain {
        return (Mode::Unknown, reason);
    }
    if let Some(spare) = spare(leader, rules, now) {
        return (Mode::Spend, spare);
    }
    (Mode::Balanced, "your quota has room".into())
}

/// Every rule in one place: the leader's mode, then what to use first and what to avoid.
pub fn assess(setup: &Setup, rules: &Rules, now: DateTime<Utc>) -> Posture {
    let (computed, reason) = match &setup.leader_issue {
        Some(issue) => (Mode::Unknown, issue.clone()),
        None => leader_mode(setup.leader(), rules, now),
    };
    let (mode, reason) = match rules.mode {
        Some(mode) if mode != computed => (
            mode,
            format!("set in [posture]; computed {}", computed.name()),
        ),
        _ => (computed, reason),
    };
    let mut use_first = Vec::new();
    let mut avoid = Vec::new();
    for account in setup.accounts.iter().filter(|account| !account.leader) {
        let name = &account.name;
        if name.eq_ignore_ascii_case("local")
            && setup
                .local_status
                .as_ref()
                .is_some_and(|status| !status.ready)
        {
            continue;
        }
        let providers = setup
            .providers
            .get(&account.quota.agent)
            .map_or(&[][..], Vec::as_slice);
        if !providers.is_empty() {
            // OpenCode is available while one provider is: a limit marks that provider only, so
            // the account is avoided only when every provider row is limited.
            let limited: Vec<_> = providers
                .iter()
                .filter(|provider| !provider.availability(now).0)
                .map(|provider| provider_limit(provider, now))
                .collect();
            if limited.len() == providers.len() {
                avoid.push(format!(
                    "{name} (every provider limited: {})",
                    limited.join(", ")
                ));
            } else if account.free {
                let note = if limited.is_empty() {
                    String::new()
                } else {
                    format!("; {}", limited.join(", "))
                };
                use_first.push(format!("{name} (free{note})"));
            }
            continue;
        }
        if let Some(full) = full(account, rules, now) {
            avoid.push(format!("{name} ({full})"));
        } else if account.free {
            use_first.push(format!("{name} (free)"));
        } else if let Some(spare) = spare(account, rules, now) {
            use_first.push(format!("{name} ({spare})"));
        }
    }
    Posture {
        mode,
        reason,
        advice: rules.advice(mode).to_owned(),
        use_first,
        avoid,
    }
}

/// One line reminding the leader of its posture, for a tool reply: when it was never shown on
/// this connection, when the mode changed since it was last shown (`shown`), or once it has not
/// been shown for `remind_minutes`. `None` otherwise.
pub fn reminder(
    posture: &Posture,
    shown: Option<(Mode, DateTime<Utc>)>,
    rules: &Rules,
    now: DateTime<Utc>,
) -> Option<String> {
    let mode = posture.mode.name();
    let lead = match shown {
        None => format!("Posture {mode}"),
        Some((before, _)) if before != posture.mode => {
            format!("Posture now {mode}, was {}", before.name())
        }
        Some((_, at))
            if rules.remind_minutes > 0 && (now - at).num_minutes() >= rules.remind_minutes =>
        {
            format!("Posture still {mode}")
        }
        Some(_) => return None,
    };
    let advice = rules.custom_advice(posture.mode).map_or_else(
        || posture.mode.hint().to_owned(),
        |text| text.split_whitespace().collect::<Vec<_>>().join(" "),
    );
    let end = if advice.ends_with(['.', '!', '?']) {
        ""
    } else {
        "."
    };
    Some(format!("{lead} ({}): {advice}{end}", posture.reason))
}

/// A reset time in local time, shown as a clock time, a weekday or a date by how far off it is.
pub fn reset_time(reset: DateTime<Utc>, now: DateTime<Utc>) -> String {
    reset_time_in(reset, now, &Local)
}

/// `reset_time` in a given time zone: a bare time only for a reset under 20 hours away, a weekday
/// and time under 6 days, and a date (`Jan 1`) beyond that, so a monthly reset never reads as
/// tomorrow.
pub fn reset_time_in<Tz>(reset: DateTime<Utc>, now: DateTime<Utc>, zone: &Tz) -> String
where
    Tz: chrono::TimeZone,
    Tz::Offset: std::fmt::Display,
{
    let local = reset.with_timezone(zone);
    if reset - now < TimeDelta::hours(20) {
        local.format("%H:%M").to_string()
    } else if reset - now < TimeDelta::days(6) {
        local.format("%a %H:%M").to_string()
    } else {
        local.format("%b %-d").to_string()
    }
}

/// Window usage, configured thresholds, and reset times.
fn windows(account: &Account, now: DateTime<Utc>) -> String {
    // An OpenCode `Free` window with no reading says unknown (`?`): its provider may still be
    // out of credits, so it is not collapsed to `free`.
    if account.free
        && !account
            .quota
            .windows
            .iter()
            .any(|w| w.name == "Free" || w.name.starts_with("Free ("))
        && account
            .quota
            .windows
            .iter()
            .all(|w| w.used == Reading::Unknown && tokens_today(w).is_none())
    {
        return "free".into();
    }
    let parts: Vec<_> = account
        .quota
        .windows
        .iter()
        .map(|window| {
            let mut text = if let Some((label, tokens)) = tokens_today(window) {
                format!("{} {tokens} today", label.to_lowercase())
            } else {
                account.quota.limit_for(window).map_or_else(
                    || format!("{} {}", short(window), used(window)),
                    |limit| match limit.room_source() {
                        Some(source) => format!("{} [{source}]", limit.display(window)),
                        None => limit.display(window),
                    },
                )
            };
            if let Some(reset) = window.resets_at.filter(|reset| *reset > now) {
                let _ = write!(text, " →{}", reset_time(reset, now));
            }
            text
        })
        .collect();
    let mut parts = parts;
    if let Some(warning) = account.quota.limits.warning() {
        parts.push(format!("Warning: {warning}"));
    }
    if parts.is_empty() {
        "no reading".into()
    } else {
        parts.join(", ")
    }
}

/// A provider window that carries its tokens today in the name (`Free (nvidia) 1.2M today`), as
/// `briefing_window` builds it: the label and the tokens. OpenCode gives no reading to print.
fn tokens_today(window: &Window) -> Option<(&str, &str)> {
    if window.used != Reading::Unknown {
        return None;
    }
    let (label, tokens) = window.name.strip_suffix(" today")?.rsplit_once(' ')?;
    (!tokens.is_empty()).then_some((label, tokens))
}

fn used(window: &Window) -> String {
    match window.used {
        Reading::Exact(value) => format!("{value:.0}%"),
        Reading::Estimate(value) => format!("~{value:.0}%"),
        Reading::Range(low, high) => format!("~{low:.0}-{high:.0}%"),
        Reading::Limited => "limited".into(),
        Reading::Unknown => "?".into(),
    }
}

/// How the leader gets a reading of its own quota, without anyone reading CLI credentials.
fn reading_tip(adapter: Option<&str>) -> &'static str {
    match adapter {
        Some("claude") => {
            " Set statusLine in the settings.json for this Claude Code session or run `roomia quota --refresh`."
        }
        Some("codex") => " Codex records it in its session files after your next turn.",
        Some("agy") => " Run `roomia quota agy` to check the account's reading.",
        Some("opencode") => {
            " OpenCode reports a usage estimate when Roomia has learned its free allowance."
        }
        Some("copilot") => " Check the GitHub CLI login and the Copilot quota settings.",
        Some("cursor") | Some("devin") => {
            " Run `roomia quota --refresh --force` to read it from the CLI."
        }
        Some(_) => "",
        None => " Set ROOMIA_LEADER in this session or [posture] leader to your account name.",
    }
}

/// The short text the leader reads on connect: its posture, its own windows, the others, what to
/// use first and avoid, in at most seven lines.
pub fn briefing(setup: &Setup, posture: &Posture, rules: &Rules, now: DateTime<Utc>) -> String {
    let mut text = format!(
        "Room briefing {} · posture {} ({}).",
        now.with_timezone(&Local).format("%H:%M"),
        posture.mode.name(),
        posture.reason
    );
    if let Some(leader) = setup.leader() {
        let _ = write!(text, "\n{}: {}", leader.label(), windows(leader, now));
        let oldest = leader
            .quota
            .windows
            .iter()
            .filter(|window| window.used != Reading::Unknown)
            .filter_map(|window| window.read_at)
            .min();
        if let Some(read) = oldest
            && TimeDelta::try_minutes(rules.stale_minutes).is_some_and(|age| now - read > age)
        {
            let _ = write!(text, " (read {} ago)", duration(now - read));
        }
    }
    let _ = write!(text, "\n{}", posture.advice);
    if posture.mode == Mode::Unknown {
        text.push_str(reading_tip(setup.leader_adapter.as_deref()));
    }
    let others: Vec<_> = setup
        .accounts
        .iter()
        .filter(|account| !account.leader)
        .map(|account| format!("{} {}", account.label(), windows(account, now)))
        .collect();
    if !others.is_empty() {
        let _ = write!(text, "\nAgents: {}", others.join(" · "));
    }
    let mut runtime = Vec::new();
    if let Some(local) = &setup.local_status {
        if local.ready {
            runtime.push(format!("Local: {} · busy: {}", local.reason, local.busy));
        } else {
            runtime.push(format!(
                "Local: unavailable — {} · busy: {}",
                local.reason, local.busy
            ));
        }
    }
    if let Some(worker) = &setup.worker_status {
        runtime.push(format!(
            "Worker: {} · queued: {}",
            if worker.running { "running" } else { "idle" },
            worker.queued
        ));
    }
    if !runtime.is_empty() {
        let _ = write!(text, "\n{}", runtime.join(" · "));
    }
    if !posture.use_first.is_empty() {
        let _ = write!(text, "\nUse first: {}", posture.use_first.join(" · "));
    }
    if !posture.avoid.is_empty() {
        let _ = write!(text, "\nAvoid: {}", posture.avoid.join(" · "));
    }
    text.push_str(
        "\nA quota share limits unattended calls (backlog, scheduled or automatic jobs), not watched interactive work; free agents first for simple, well-specified work.",
    );
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quota::{Limit, Limits};

    fn now() -> DateTime<Utc> {
        "2026-12-02T12:00:00Z".parse().unwrap()
    }

    fn reset_text(after: TimeDelta) -> String {
        let zone = chrono::FixedOffset::west_opt(3 * 3600).unwrap();
        reset_time_in(now() + after, now(), &zone)
    }

    #[test]
    fn a_reset_under_a_day_away_is_a_bare_time() {
        assert_eq!(
            reset_text(TimeDelta::hours(20) - TimeDelta::minutes(1)),
            "04:59"
        );
        assert_eq!(reset_text(TimeDelta::hours(3)), "12:00");
    }

    #[test]
    fn a_reset_days_away_carries_a_weekday() {
        // 2026-12-05 12:00 UTC is a Saturday, 09:00 at UTC-3.
        assert_eq!(reset_text(TimeDelta::days(3)), "Sat 09:00");
    }

    #[test]
    fn a_monthly_reset_carries_a_date_never_a_bare_time() {
        // 2026-12-23 12:00 UTC, 21 days out.
        let text = reset_text(TimeDelta::days(21));
        assert_eq!(text, "Dec 23");
        assert!(!text.contains(':'));
        // The Copilot month: Jan 1 00:00 UTC is 21:00 on Dec 31 at UTC-3, and it must say so.
        let zone = chrono::FixedOffset::west_opt(3 * 3600).unwrap();
        let first: DateTime<Utc> = "2027-01-01T00:00:00Z".parse().unwrap();
        assert_eq!(reset_time_in(first, now(), &zone), "Dec 31");
    }

    #[test]
    fn a_free_provider_names_its_tokens_today_instead_of_a_question_mark() {
        let window = |name: &str| Window {
            name: name.into(),
            used: Reading::Unknown,
            resets_at: None,
            read_at: None,
            credits: None,
        };
        let mut account = account("opencode", vec![window("Free (nvidia) 1.2M today")], false);
        account.free = true;
        assert_eq!(windows(&account, now()), "free (nvidia) 1.2M today");
        // A provider with no tokens today keeps the `?`, and the plain `free` does not apply.
        account.quota.windows.push(window("Free (groq)"));
        assert_eq!(
            windows(&account, now()),
            "free (nvidia) 1.2M today, free (groq) ?"
        );
        // With no reading at all, a provider is unknown, never just `free`.
        account.quota.windows = vec![window("Free (groq)")];
        assert_eq!(windows(&account, now()), "free (groq) ?");
    }

    fn window(name: &str, used: f32, resets_in: TimeDelta) -> Window {
        Window {
            name: name.into(),
            used: Reading::Exact(used),
            resets_at: Some(now() + resets_in),
            read_at: Some(now()),
            credits: None,
        }
    }

    fn account(name: &str, windows: Vec<Window>, leader: bool) -> Account {
        Account {
            quota: Quota {
                agent: name.into(),
                windows,
                limits: Limits::default(),
                plan: None,
                error: None,
            },
            name: name.into(),
            agents: vec![name.into()],
            config_dir: None,
            free: false,
            leader,
            primary: false,
        }
    }

    fn leader(five: f32, week: f32, week_resets_in: TimeDelta) -> Account {
        account(
            "claude",
            vec![
                window("5 h", five, TimeDelta::hours(2)),
                window("Weekly", week, week_resets_in),
            ],
            true,
        )
    }

    fn setup(accounts: Vec<Account>) -> Setup {
        Setup {
            accounts,
            leader_adapter: Some("claude".into()),
            ..Setup::default()
        }
    }

    fn mode(accounts: Vec<Account>, rules: &Rules) -> Mode {
        assess(&setup(accounts), rules, now()).mode
    }

    #[test]
    fn the_leaders_own_quota_decides_the_mode() {
        let rules = Rules::default();
        // Half the week gone, 40% used: on pace.
        assert_eq!(
            mode(
                vec![leader(
                    20.0,
                    40.0,
                    TimeDelta::days(3) + TimeDelta::hours(12)
                )],
                &rules
            ),
            Mode::Balanced
        );
        // 5 h window nearly full.
        assert_eq!(
            mode(vec![leader(85.0, 40.0, TimeDelta::days(3))], &rules),
            Mode::Conserve
        );
        // A day into the week with 40% used: 26 points ahead of pace.
        assert_eq!(
            mode(vec![leader(10.0, 40.0, TimeDelta::days(6))], &rules),
            Mode::Conserve
        );
        // 50% left of the week, which resets in 10 h: spend it.
        let posture = assess(
            &setup(vec![leader(10.0, 50.0, TimeDelta::hours(10))]),
            &rules,
            now(),
        );
        assert_eq!(posture.mode, Mode::Spend);
        assert!(posture.reason.contains("week 50% left, resets in 10 h"));
        // No reading, or no leader at all.
        let unknown = account("claude", vec![], true);
        assert_eq!(mode(vec![unknown], &rules), Mode::Unknown);
        assert_eq!(mode(vec![], &rules), Mode::Unknown);
    }

    #[test]
    fn stale_or_expired_headroom_does_not_put_the_leader_in_spend_mode() {
        let mut leader = leader(10.0, 50.0, TimeDelta::hours(10));
        let rules = Rules::default();
        assert_eq!(mode(vec![leader.clone()], &rules), Mode::Spend);

        leader.quota.windows[0].read_at = Some(now() - TimeDelta::minutes(31));
        let posture = assess(&setup(vec![leader.clone()]), &rules, now());
        assert_eq!(posture.mode, Mode::Unknown);
        assert_eq!(posture.reason, "5h quota reading stale");
        assert!(posture.advice.contains("verification"));

        leader.quota.windows[0].read_at = Some(now());
        leader.quota.windows[0].resets_at = Some(now());
        let posture = assess(&setup(vec![leader]), &rules, now());
        assert_eq!(posture.mode, Mode::Unknown);
        assert_eq!(posture.reason, "5h quota reading expired");
    }

    #[test]
    fn a_share_counts_as_the_whole_window() {
        let mut account = leader(70.0, 10.0, TimeDelta::days(3));
        account.quota.limits.windows = vec![(
            crate::quota::limits::Period::FiveHour,
            Limit::routing(
                std::path::Path::new("."),
                "claude",
                crate::quota::limits::Period::FiveHour,
                80,
            ),
        )];
        // 70 of an 80% share is 87.5% of it.
        assert_eq!(mode(vec![account], &Rules::default()), Mode::Conserve);
    }

    #[test]
    fn a_window_past_its_share_shows_the_same_rounded_percent_as_the_quota() {
        // 100.5 is where `round()` and the briefing's `{:.0}` disagree: the quota used to say
        // 101% while the posture said 100%.
        let mut account = leader(100.5, 10.0, TimeDelta::days(3));
        account.quota.windows[0].resets_at = Some(now() + TimeDelta::hours(2));
        assert!(
            account.quota.windows[0]
                .label("claude", now())
                .contains("100%")
        );
        let setup = setup(vec![account]);
        let rules = Rules::default();
        let posture = assess(&setup, &rules, now());
        assert!(posture.reason.contains("5h 100%"), "{}", posture.reason);
    }

    #[test]
    fn the_briefing_says_a_share_binds_unattended_calls_only() {
        let setup = setup(vec![leader(20.0, 40.0, TimeDelta::days(3))]);
        let rules = Rules::default();
        let text = briefing(&setup, &assess(&setup, &rules, now()), &rules, now());
        assert!(
            text.contains("quota share limits unattended calls")
                && text.contains("not watched interactive work"),
            "{text}"
        );
    }

    #[test]
    fn free_and_expiring_agents_come_first_and_full_ones_are_avoided() {
        let mut opencode = account("opencode", vec![], false);
        opencode.free = true;
        let codex = account(
            "codex",
            vec![
                window("5 h", 10.0, TimeDelta::hours(1)),
                window("Weekly", 45.0, TimeDelta::hours(9)),
            ],
            false,
        );
        let claude2 = account(
            "claude2",
            vec![window("5 h", 92.0, TimeDelta::minutes(50))],
            false,
        );
        let busy = account(
            "codex2",
            vec![window("Weekly", 60.0, TimeDelta::days(4))],
            false,
        );
        let setup = setup(vec![
            leader(20.0, 40.0, TimeDelta::days(3) + TimeDelta::hours(12)),
            opencode,
            codex,
            claude2,
            busy,
        ]);
        let posture = assess(&setup, &Rules::default(), now());
        assert_eq!(
            posture.use_first,
            ["opencode (free)", "codex (week 55% left, resets in 9 h)"]
        );
        assert_eq!(posture.avoid, ["claude2 (5h 92%, resets in 50 min)"]);
    }

    #[test]
    fn user_config_tunes_forces_and_rewrites() {
        let mut rules = Rules::default();
        rules.apply(
            "[posture]\nmode = \"conserve\"\ntight_used = 60\nspare_within = 2.0\nbalanced = \"Mine.\"\nleader = \"claude3\"\n",
        );
        assert_eq!(rules.mode, Some(Mode::Conserve));
        assert_eq!(rules.tight_used, 60.0);
        assert_eq!(rules.spare_within, 0.15, "out of range is ignored");
        assert_eq!(rules.advice(Mode::Balanced), "Mine.");
        assert_eq!(rules.leader.as_deref(), Some("claude3"));
        let posture = assess(
            &setup(vec![leader(
                20.0,
                40.0,
                TimeDelta::days(3) + TimeDelta::hours(12),
            )]),
            &rules,
            now(),
        );
        assert_eq!(posture.mode, Mode::Conserve);
        assert!(posture.reason.contains("computed balanced"));
        // A typo keeps the mode already forced; `auto` clears it.
        rules.apply("[posture]\nmode = \"conserv\"\n");
        assert_eq!(rules.mode, Some(Mode::Conserve));
        rules.apply("[posture]\nmode = \"auto\"\n");
        assert_eq!(rules.mode, None);

        // The user files follow XDG_CONFIG_HOME, like every other config reader.
        let home = Path::new("/home/someone");
        assert_eq!(
            config_dir(home, Some("/xdg".into())),
            Path::new("/xdg/roomia")
        );
        assert_eq!(
            config_dir(home, Some(PathBuf::new())),
            Path::new("/home/someone/.config/roomia")
        );
        assert_eq!(
            config_dir(home, None),
            Path::new("/home/someone/.config/roomia")
        );

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        fs::create_dir_all(home.join(".config/roomia")).unwrap();
        fs::write(
            home.join(".config/roomia/settings.json"),
            r#"{"posture": {"tight_used": 70, "avoid_used": 85}}"#,
        )
        .unwrap();
        fs::write(home.join("room.toml"), "[posture]\ntight_used = 75\n").unwrap();
        let rules = Rules::load_from(Some(&config_dir(home, None)), home);
        assert_eq!((rules.tight_used, rules.avoid_used), (75.0, 85.0));
    }

    #[test]
    fn loads_posture_from_settings_json() {
        // Only settings.json.
        let json_only = tempfile::tempdir().unwrap();
        let room = tempfile::tempdir().unwrap();
        let config = json_only.path().join(".config/roomia");
        fs::create_dir_all(&config).unwrap();
        fs::write(
            config.join("settings.json"),
            r#"{"posture": {"mode": "spend", "tight_used": 62.5, "leader": "claude2", "balanced": "From JSON."}}"#,
        )
        .unwrap();
        let rules = Rules::load_from(Some(&config_dir(json_only.path(), None)), room.path());
        assert_eq!(rules.mode, Some(Mode::Spend));
        assert_eq!(rules.tight_used, 62.5);
        assert_eq!(rules.leader.as_deref(), Some("claude2"));
        assert_eq!(rules.advice(Mode::Balanced), "From JSON.");
    }

    #[test]
    fn load_untrusted_keeps_the_rooms_numbers_but_not_its_advice() {
        let room = tempfile::tempdir().unwrap();
        fs::write(
            room.path().join("room.toml"),
            "[posture]\nmode = 'spend'\nbalanced = 'Room text.'\n",
        )
        .unwrap();
        let rules = Rules::load_untrusted(None, room.path());
        assert_eq!(rules.mode, Some(Mode::Spend));
        assert_eq!(rules.advice(Mode::Balanced), Mode::Balanced.advice());
        assert_eq!(
            Rules::load(None, room.path()).advice(Mode::Balanced),
            "Room text."
        );
    }

    #[test]
    fn briefing_distinguishes_unattended_shares_and_free_allowance_limits() {
        let mut opencode = account("opencode", vec![], false);
        opencode.free = true;
        opencode.quota.windows = vec![Window {
            name: "Free".into(),
            used: Reading::Limited,
            resets_at: Some(now() + TimeDelta::hours(2)),
            read_at: Some(now()),
            credits: None,
        }];
        let setup = setup(vec![leader(20.0, 40.0, TimeDelta::days(3)), opencode]);
        let posture = assess(&setup, &Rules::default(), now());
        let text = briefing(&setup, &posture, &Rules::default(), now());
        assert!(
            text.contains("quota share limits unattended calls"),
            "{text}"
        );
        assert!(text.contains("free allowance limit"), "{text}");
        assert!(text.contains("Avoid:"), "{text}");
    }

    #[test]
    fn the_briefing_is_short_and_says_how_to_get_a_reading() {
        let mut opencode = account("opencode", vec![], false);
        opencode.free = true;
        let mut stale = leader(85.0, 40.0, TimeDelta::days(3));
        stale.quota.windows[0].read_at = Some(now() - TimeDelta::hours(2));
        let setup = setup(vec![stale, opencode]);
        let rules = Rules::default();
        let text = briefing(&setup, &assess(&setup, &rules, now()), &rules, now());
        assert!(
            text.contains("posture unknown (5h quota reading stale)"),
            "{text}"
        );
        assert!(text.contains("(read 2 h ago)"), "{text}");
        assert!(text.contains("Agents: opencode free"), "{text}");
        assert!(text.contains("Use first: opencode (free)"), "{text}");
        assert!(text.lines().count() <= 7);
        assert!(text.split_whitespace().count() < 120, "{text}");

        let blind = Setup {
            accounts: vec![account("claude", vec![], true)],
            leader_adapter: Some("claude".into()),
            ..Setup::default()
        };
        let text = briefing(&blind, &assess(&blind, &rules, now()), &rules, now());
        assert!(text.contains("posture unknown"));
        assert!(text.contains("statusLine in the settings.json"));
    }

    #[test]
    fn a_free_leader_without_quota_has_no_need_to_conserve() {
        let mut local = account("local", vec![], true);
        local.free = true;
        let posture = assess(&setup(vec![local]), &Rules::default(), now());
        assert_eq!(posture.mode, Mode::Balanced);
        assert_eq!(posture.reason, "your account is free");
    }

    #[test]
    fn unavailable_local_is_not_first_and_the_briefing_reports_runtime() {
        let mut local = account("local", vec![], false);
        local.free = true;
        let setup = Setup {
            accounts: vec![local],
            local_status: Some(crate::adapters::local::LocalStatus {
                ready: false,
                server_online: false,
                reason: "local model unavailable: on battery".into(),
                busy: crate::adapters::local::Busy::default(),
                setup: None,
            }),
            worker_status: Some(crate::worker::Status {
                running: true,
                queued: 3,
            }),
            ..Setup::default()
        };
        let posture = assess(&setup, &Rules::default(), now());
        assert!(posture.use_first.is_empty());
        let text = briefing(&setup, &posture, &Rules::default(), now());
        assert!(text.contains("Local: unavailable"));
        assert!(text.contains("Worker: running"));
        assert!(text.contains("queued: 3"));
        assert!(!text.contains("Use first: local"));
    }

    #[test]
    fn a_zero_share_blocks_calls_and_posture_without_a_reading() {
        let room = tempfile::tempdir().unwrap();
        let dir = room.path();
        fs::write(dir.join("routing.toml"), "[claude.limits]\nfive_hour = 0").unwrap();
        let settings = crate::route::Settings::load(dir).unwrap();
        let limits = settings.account_limits(dir, "claude", "claude", None, &Default::default());
        let mut lead = account("claude", vec![], true);
        lead.quota = lead.quota.with_limits(limits.clone());
        assert!(lead.quota.check_limits().is_err());
        let mut agent = account("claude2", vec![], false);
        agent.quota = agent.quota.with_limits(limits);
        let posture = assess(&setup(vec![lead, agent]), &Rules::default(), now());
        assert_eq!(posture.mode, Mode::Conserve);
        assert_eq!(posture.avoid, ["claude2 (5h limit)"]);
    }

    #[test]
    fn one_limited_opencode_provider_is_named_not_the_whole_agent() {
        use crate::quota::{ProviderState, ProviderStatus};
        let free_limited = || {
            let mut agent = account(
                "opencode",
                vec![Window {
                    name: "Free".into(),
                    used: Reading::Limited,
                    resets_at: Some(now() + TimeDelta::minutes(30)),
                    read_at: Some(now()),
                    credits: None,
                }],
                false,
            );
            agent.free = true;
            agent
        };
        let status = |name: &str, state| ProviderStatus::for_test(name, state);
        let mut setup = setup(vec![free_limited()]);
        // One provider limited, another available: opencode stays usable and is not avoided.
        let windows = vec![
            status(
                "nvidia",
                ProviderState::Until(now() + TimeDelta::minutes(40)),
            ),
            status("groq", ProviderState::Available),
        ];
        setup.providers.insert("opencode".into(), windows.clone());
        setup.accounts[0].quota.windows = windows.iter().map(|p| p.window(now())).collect();
        let posture = assess(&setup, &Rules::default(), now());
        assert!(posture.avoid.is_empty(), "{:?}", posture.avoid);
        assert_eq!(
            posture.use_first,
            ["opencode (free; nvidia (resets in 40 min))"]
        );
        let text = briefing(&setup, &posture, &Rules::default(), now());
        assert!(!text.contains("\nAvoid:"), "{text}");
        assert!(text.contains("nvidia"), "{text}");

        // Every provider limited: opencode is avoided, with the limited provider named.
        setup.providers.insert(
            "opencode".into(),
            vec![status("nvidia", ProviderState::Unavailable)],
        );
        let posture = assess(&setup, &Rules::default(), now());
        assert_eq!(
            posture.avoid,
            ["opencode (every provider limited: nvidia (limit))"]
        );
        assert!(posture.use_first.is_empty());
    }

    #[test]
    fn reminds_on_a_change_or_after_a_while_in_one_line() {
        // The default (0) repeats only on a change; a repeat needs an explicit interval.
        assert_eq!(Rules::default().remind_minutes, 0);
        let mut rules = Rules::default();
        rules.apply("[posture]\nremind_minutes = 30\n");
        let tight = assess(
            &setup(vec![leader(85.0, 40.0, TimeDelta::days(3))]),
            &rules,
            now(),
        );
        assert_eq!(
            reminder(&tight, None, &rules, now()).as_deref(),
            Some("Posture conserve (5h 85% used): dispatch, check and commit only.")
        );
        let just = Some((Mode::Conserve, now() - TimeDelta::minutes(10)));
        assert_eq!(reminder(&tight, just, &rules, now()), None);
        let changed = Some((Mode::Balanced, now() - TimeDelta::minutes(1)));
        assert_eq!(
            reminder(&tight, changed, &rules, now()).as_deref(),
            Some(
                "Posture now conserve, was balanced (5h 85% used): dispatch, check and commit only."
            )
        );
        let old = Some((Mode::Conserve, now() - TimeDelta::minutes(30)));
        assert!(
            reminder(&tight, old, &rules, now())
                .unwrap()
                .starts_with("Posture still conserve (5h 85% used)")
        );
        let mut quiet = Rules::default();
        quiet.apply("[posture]\nremind_minutes = 0\n");
        assert_eq!(quiet.remind_minutes, 0);
        assert_eq!(reminder(&tight, old, &quiet, now()), None);
        assert!(reminder(&tight, changed, &quiet, now()).is_some());
        quiet.apply("[posture]\nconserve = \"Dispatch long jobs.\\nDo quick checks.\"\n");
        let line = reminder(&tight, changed, &quiet, now()).unwrap();
        assert!(
            line.ends_with("Dispatch long jobs. Do quick checks."),
            "{line}"
        );
    }

    #[test]
    fn accepts_large_posture_intervals_without_panicking() {
        let mut rules = Rules::default();
        rules.apply("[posture]\nstale_minutes = 9223372036854775807\nremind_minutes = 9223372036854775807\n");
        let setup = setup(vec![leader(85.0, 40.0, TimeDelta::days(3))]);
        let posture = assess(&setup, &rules, now());
        let before = now() - TimeDelta::hours(1);
        assert_eq!(
            reminder(&posture, Some((posture.mode, before)), &rules, now()),
            None
        );
        assert!(!briefing(&setup, &posture, &rules, now()).contains("(read "));
    }

    #[test]
    fn detects_the_leader_and_free_accounts() {
        assert_eq!(leader_adapter("claude-code"), Some("claude"));
        assert_eq!(leader_adapter("codex-mcp-client"), Some("codex"));
        assert_eq!(leader_adapter("gemini-cli-mcp-client"), Some("agy"));
        assert_eq!(leader_adapter("some-ide"), None);
        assert!(is_free("local", Some("local"), None));
        assert!(is_free(
            "opencode",
            None,
            Some("opencode/deepseek-v4.1-flash-free")
        ));
        assert!(!is_free("opencode", None, Some("anthropic/claude")));
        assert!(!is_free("opencode", Some("free"), Some("anthropic/claude")));
        assert!(!is_free("opencode", Some("free"), None));
        assert!(is_free(
            "opencode",
            Some("free"),
            Some("provider/model-free#low")
        ));
        assert!(!is_free("copilot", Some("free"), None));
        assert!(!is_free("codex", Some("plus"), None));
    }
}
