//! What the centre shows for the selected room, built from core's read-only `RoomView`.

use std::{
    fmt::Display,
    path::{Path, PathBuf},
};

use chrono::{DateTime, Local, TimeZone, Utc};
use roomia_core::{
    adapter::Effort,
    adapters::opencode::ProviderClass,
    instances::Agent,
    jobs::Status,
    leader_usage::RoomUsage,
    leaders::LastSession,
    quota::{FreeAllowance, Limit, ProviderState, Reading, Window},
    settings::LeaderViewMode,
    view::{AccountQuota, Conversation, JobView, LeaderView, LocalView, RoomView},
};

use super::{jobs::title, merge::MergeSummary};

mod words {
    use roomia_i18n::t;

    pub fn working() -> &'static str {
        t("room_state.working", "working")
    }
    pub fn waiting() -> &'static str {
        t("room_state.waiting", "waiting")
    }
    pub fn queued() -> &'static str {
        t("room_state.queued", "queued")
    }
    pub fn handoff() -> &'static str {
        t("room_state.handoff", "handoff")
    }
    pub fn review() -> &'static str {
        t("room_state.review", "waiting for leader review")
    }
    pub fn merging() -> &'static str {
        t("room_state.merging", "merging")
    }
    pub fn testing() -> &'static str {
        t("room_state.testing", "testing")
    }
    pub fn provider_tokens(tokens: u64) -> String {
        t("room_state.provider_tokens", "{tokens} tokens today")
            .replace("{tokens}", &tokens.to_string())
    }
    pub fn quota_unavailable() -> &'static str {
        t("room_state.quota_unavailable", "Quota unavailable")
    }
    pub fn not_available_until(time: &str) -> String {
        t(
            "room_state.not_available_until",
            "Not available until {time}",
        )
        .replace("{time}", time)
    }
    pub fn not_available() -> &'static str {
        t("room_state.not_available", "Not available")
    }
    pub fn available() -> &'static str {
        t("room_state.available", "Available")
    }
    pub fn available_tokens_today(tokens: &str) -> String {
        t(
            "room_state.available_tokens_today",
            "Available · {tokens} tokens today",
        )
        .replace("{tokens}", tokens)
    }
    pub fn last_try_failed_tokens_today(tokens: &str) -> String {
        t(
            "room_state.last_try_failed_tokens_today",
            "Last try failed · {tokens} tokens today",
        )
        .replace("{tokens}", tokens)
    }
    pub fn not_available_reason(reason: &str) -> String {
        t("room_state.not_available_reason", "Not available: {reason}").replace("{reason}", reason)
    }
    pub fn quota_resets(time: &str) -> String {
        t("room_state.quota_resets", "resets {time}").replace("{time}", time)
    }
    pub fn quota_credits(used: f64, cap: f64) -> String {
        t("room_state.quota_credits", "{used}/{cap} credits")
            .replace("{used}", &format!("{used:.1}"))
            .replace("{cap}", &format!("{cap:.0}"))
    }
    pub fn unreadable(error: &str) -> String {
        t("room_state.unreadable", "unreadable: {error}").replace("{error}", error)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct RoomDetails {
    pub room: PathBuf,
    pub name: String,
    pub workspace: PathBuf,
    pub trusted: bool,
    pub profile: Option<String>,
    pub leader: Leader,
    /// The leader's own recorded tokens in this room, when any were recorded.
    pub leader_usage: Option<RoomUsage>,
    pub chairs_total: usize,
    pub chairs_busy: usize,
    /// Finished job results nobody has seen. Spend notices live in the event log, not here.
    pub unread: usize,
    /// One slot per chair, then any seated job whose chair is beyond the configured count.
    pub chairs: Vec<Chair>,
    /// Jobs that are not finished: seated, queued, handed off or waiting to merge.
    pub jobs: Vec<JobLine>,
    pub quotas: Vec<QuotaRow>,
    /// Job tokens per free agent (`free_tokens`); filled by `read::room`.
    pub free_tokens: Vec<(String, u64)>,
    /// Seconds since the newest quota reading of any account, when there is one.
    pub quota_age_seconds: Option<i64>,
    /// Accounts core could not read (for example a config folder that is gone), with the reason.
    /// The rest of the room is still shown.
    pub account_issues: Vec<(String, String)>,
    /// Accounts the Start control offers (`leader::lead_choices`); filled by `read::room`.
    pub lead_choices: Vec<super::leader::StartChoice>,
    /// Leaders of this room that run outside this window (`existing::read`); filled by
    /// `read::room`.
    pub existing: Vec<super::existing::ExistingLeader>,
    pub last_session: Option<LastSession>,
    pub merge: MergeSummary,
    /// The room's `[leader] view` override of the general setting; filled by `read::room`.
    pub leader_view: Option<LeaderViewMode>,
    /// Why the latest read failed, when these details are from an earlier one
    /// (`Details::after_read`).
    pub load_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Leader {
    /// `[posture] leader` names this account.
    Configured { account: String, program: String },
    /// No leader is configured for the room.
    None,
    /// The leader setting could not be read.
    Problem(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Chair {
    pub number: usize,
    pub job: Option<JobLine>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobState {
    Working,
    Waiting,
    Queued,
    Handoff,
    Review,
    Merging,
    /// A finished job still shown in its chair: done, failed, timeout, limit hit or blocked.
    Finished(Status),
}

impl JobState {
    pub fn of(status: Status) -> Option<Self> {
        Some(match status {
            Status::Running => Self::Working,
            Status::Waiting => Self::Waiting,
            Status::Queued => Self::Queued,
            Status::Handoff => Self::Handoff,
            Status::Review => Self::Review,
            Status::Merging => Self::Merging,
            _ => return None,
        })
    }

    /// The job status this state came from, the inverse of [`JobState::of`].
    pub fn status(self) -> Status {
        match self {
            Self::Working => Status::Running,
            Self::Waiting => Status::Waiting,
            Self::Queued => Status::Queued,
            Self::Handoff => Status::Handoff,
            Self::Review => Status::Review,
            Self::Merging => Status::Merging,
            Self::Finished(status) => status,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Working => words::working(),
            Self::Waiting => words::waiting(),
            Self::Queued => words::queued(),
            Self::Handoff => words::handoff(),
            Self::Review => words::review(),
            Self::Merging => words::merging(),
            Self::Finished(status) => super::jobs::result_label(status),
        }
    }

    pub fn seated(self) -> bool {
        matches!(self, Self::Working | Self::Waiting)
    }

    /// Whether a job in this state, with this phase text, holds its chair: running, waiting, or
    /// in the merge queue, or blocked or parked waiting for `roomia merge retry`, until its
    /// work is accepted or refused. As core's `holds_merge_chair`, a merging record without
    /// phase text is an older one whose chair was already released. Core also needs a
    /// resumable session for a blocked job; the app cannot see it, and the job line is
    /// dropped from the chair once the user or leader dismisses it (see `JobLine::holds_chair`).
    pub fn holds_chair(self, phase: Option<&str>) -> bool {
        self.seated()
            || self == Self::Review
            || (self == Self::Merging && phase.is_some())
            || self == Self::Finished(Status::Blocked)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct JobLine {
    pub id: String,
    pub chair: Option<usize>,
    /// Account or instance name, as the user named it.
    pub agent: String,
    /// The program behind the agent (`claude`, `codex`...), for its hue.
    pub program: String,
    pub model: Option<String>,
    pub effort: Option<Effort>,
    pub role: Option<String>,
    pub state: JobState,
    pub task: String,
    pub title: String,
    pub folder: PathBuf,
    /// Live time for a running job, the final duration for a finished one.
    pub elapsed_seconds: i64,
    pub estimate_minutes: Option<f64>,
    pub progress: Option<String>,
    pub finished: Option<DateTime<Utc>>,
    /// The user cleared this finished job from its chair (`roomia job dismiss`).
    pub chair_freed: bool,
    /// Core's phase text of a running or merging job: `queued behind JOBID`, `testing
    /// crates/x`, `fixing round 2 (120k tokens)`, `merging`.
    pub phase: Option<String>,
    /// Multi-turn conversation holding the job's chair between turns (#249).
    pub conversation: Option<Conversation>,
}

impl JobLine {
    /// Whether this job holds its chair now (see [`JobState::holds_chair`]), blocked and open
    /// conversation ones included. A dismissed job never does (issue 102).
    pub fn holds_chair(&self) -> bool {
        self.chair.is_some()
            && !self.chair_freed
            && (self.state.holds_chair(self.phase.as_deref()) || self.conversation.is_some())
    }

    /// Whether this job holds its chair while the check gate tests its work.
    pub fn testing(&self) -> bool {
        self.holds_chair()
            && self.state == JobState::Merging
            && self
                .phase
                .as_deref()
                .is_some_and(|phase| phase.starts_with("testing"))
    }

    /// What the chair tile shows as the job's state: `testing` in the check gate, the phase
    /// text of any other merging job, else
    /// the state's word.
    pub fn state_text(&self) -> &str {
        match (&self.state, &self.phase) {
            (JobState::Merging, Some(phase)) if phase.starts_with("testing") => words::testing(),
            (JobState::Merging, Some(phase)) if !phase.trim().is_empty() => phase,
            _ => self.state.label(),
        }
    }

    fn from_view(job: &JobView, state: JobState, workspace: &Path, now: DateTime<Utc>) -> Self {
        Self {
            state,
            id: job.id.clone(),
            chair: job.chair,
            agent: job.account.clone().unwrap_or_else(|| job.agent.clone()),
            program: program_of(&job.agent).to_owned(),
            model: job.model.clone(),
            effort: job.effort,
            role: job.role.clone(),
            task: job.task.clone(),
            title: title(&job.full_task),
            folder: job.checkout.as_deref().unwrap_or(workspace).to_owned(),
            elapsed_seconds: job.elapsed(now),
            estimate_minutes: job.estimate_minutes,
            progress: job.progress.clone(),
            finished: job.finished,
            chair_freed: job.chair_freed,
            phase: job.phase.clone(),
            conversation: job.conversation,
        }
    }
}

/// Fills the chairs: a running, waiting or merging job on a chair wins; otherwise the chair keeps the
/// most recently finished job (by finish time) whose record names that chair, unless the user
/// freed the chair from it; otherwise it is free. Jobs holding a chair beyond the configured
/// count get a slot of their own after the others. `finished` may hold any jobs; those not
/// finished are ignored.
fn assign_chairs(chairs_total: usize, live: &[JobLine], finished: &[JobLine]) -> Vec<Chair> {
    // A seated job wins over a merging one should both name the same chair.
    // A blocked job is a finished result that still holds its chair; it yields to a live job.
    let seated = |number: usize| {
        let on = |job: &&JobLine| job.holds_chair() && job.chair == Some(number);
        live.iter()
            .filter(on)
            .find(|job| job.state.seated())
            .or_else(|| live.iter().find(on))
            .or_else(|| {
                finished.iter().filter(on).max_by(|a, b| {
                    a.conversation
                        .is_some()
                        .cmp(&b.conversation.is_some())
                        .then_with(|| a.finished.cmp(&b.finished))
                        .then_with(|| a.id.cmp(&b.id))
                })
            })
    };
    // A freed result does not bring back an older one, as core's `chair_results` does for a
    // dismissed one.
    let last_result = |number: usize| {
        finished
            .iter()
            .filter(|job| matches!(job.state, JobState::Finished(_)) && job.chair == Some(number))
            .max_by(|a, b| a.finished.cmp(&b.finished).then_with(|| a.id.cmp(&b.id)))
            .filter(|job| !job.chair_freed)
    };
    let mut chairs: Vec<Chair> = (1..=chairs_total)
        .map(|number| Chair {
            number,
            job: seated(number).or_else(|| last_result(number)).cloned(),
        })
        .collect();
    chairs.extend(
        live.iter()
            .filter(|job| job.holds_chair())
            .filter_map(|job| {
                let number = job.chair.filter(|&chair| chair > chairs_total)?;
                Some(Chair {
                    number,
                    job: Some(job.clone()),
                })
            }),
    );
    chairs
}

/// Chairs held by a running, waiting or merging job; a finished job left in its chair does not
/// count.
fn busy_chairs(chairs: &[Chair]) -> usize {
    chairs
        .iter()
        .filter(|chair| chair.job.as_ref().is_some_and(JobLine::holds_chair))
        .count()
}

#[derive(Clone, Debug, PartialEq)]
pub struct QuotaRow {
    /// The account ID used by the refresh command, before display names are applied.
    pub account_id: String,
    pub detail: Option<String>,
    /// The name shown, which a `[names]` entry may have changed (`copilot` shown as `work`).
    pub account: String,
    /// The program, from the account's real agent name: what the rows are grouped by.
    pub program: String,
    pub status: QuotaStatus,
}

#[derive(Clone, Debug, PartialEq)]
pub enum QuotaStatus {
    Windows(Vec<QuotaWindow>),
    Error(String),
    /// A text-only line with no bar and no percentage: OpenCode and the local agent.
    Availability(Availability),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Availability {
    pub available: bool,
    /// `Available`, `Not available until Sun 03:04` or `Not available: on battery`.
    pub text: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct QuotaWindow {
    pub name: String,
    pub used_percent: Option<f32>,
    pub label: String,
    pub reset: Option<String>,
    pub resets_at: Option<DateTime<Utc>>,
    pub stale: bool,
    pub credits: Option<String>,
    pub age: Option<String>,
    /// From this usage a leader's call waits for the user's approval in this app.
    pub ask: Option<u8>,
    pub cap: Option<u8>,
    pub level: QuotaLevel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuotaLevel {
    Good,
    /// 50% used or more.
    Yellow,
    /// 80% used or more.
    Orange,
    /// 95% used or more, or the room's cap reached.
    AtCap,
}

impl QuotaRow {
    /// `local` is the room's local readiness; without it the local agent has no row.
    fn from_accounts(
        accounts: &[AccountQuota],
        now: &DateTime<impl TimeZone<Offset: Display>>,
        local: Option<&LocalView>,
    ) -> Vec<Self> {
        let mut rows: Vec<_> = accounts
            .iter()
            .flat_map(|account| {
                if account.adapter == Agent::Local {
                    return local
                        .map(|local| Self::of(account, QuotaStatus::local(local)))
                        .into_iter()
                        .collect::<Vec<_>>();
                }
                Self::from_account(account, now)
                    .into_iter()
                    .chain(Self::providers(account, now))
                    .collect()
            })
            .collect();
        rows.sort_by_key(|row| !row.status.has_reading());
        rows
    }

    fn from_account(
        account: &AccountQuota,
        now: &DateTime<impl TimeZone<Offset: Display>>,
    ) -> Option<Self> {
        let quota = &account.quota;
        if let Some(allowance) = &account.free_allowance {
            return Some(Self {
                account_id: quota.agent.clone(),
                detail: match allowance {
                    FreeAllowance::Until(until) if *until > now.to_utc() => Some(
                        until
                            .with_timezone(&now.timezone())
                            .format("%Y-%m-%d %H:%M %:z")
                            .to_string(),
                    ),
                    FreeAllowance::Unreadable(error) => Some(error.clone()),
                    _ => None,
                },
                account: "Zen".into(),
                program: "opencode".into(),
                status: QuotaStatus::opencode(allowance, now),
            });
        }
        // The local agent's row comes from the room's local readiness (`from_accounts`).
        if account.account == "local"
            || quota.agent == "local"
            || account.adapter == Agent::Local
            || (quota.windows.is_empty() && quota.error.is_none())
        {
            return None;
        }
        let has_reading = quota
            .windows
            .iter()
            .any(|window| window.used != Reading::Unknown);
        let status = if let Some(error) = &quota.error
            && !has_reading
        {
            let first_line = error.lines().map(str::trim).find(|line| !line.is_empty());
            QuotaStatus::Error(first_line.unwrap_or(words::quota_unavailable()).to_owned())
        } else {
            QuotaStatus::Windows(
                quota
                    .windows
                    .iter()
                    .map(|window| QuotaWindow::from_window(window, quota.limit_for(window), now))
                    .collect(),
            )
        };
        Some(Self::of(account, status))
    }

    /// One availability row for each usable provider in the OpenCode catalog.
    fn providers(
        account: &AccountQuota,
        now: &DateTime<impl TimeZone<Offset: Display>>,
    ) -> Vec<Self> {
        account
            .providers
            .iter()
            .map(|provider| {
                let mut row = Self::provider(
                    &provider.name,
                    provider.class,
                    &provider.state,
                    provider.tokens,
                    provider.last_try_failed,
                    now,
                );
                row.account_id = account.quota.agent.clone();
                row.detail = Some(words::provider_tokens(provider.tokens));
                row
            })
            .collect()
    }

    fn provider(
        name: &str,
        class: ProviderClass,
        state: &ProviderState,
        tokens: u64,
        last_try_failed: bool,
        now: &DateTime<impl TimeZone<Offset: Display>>,
    ) -> Self {
        // Display only: the tile is narrow, so a free tier reads as free.
        let class = match class {
            ProviderClass::FreeTier => ProviderClass::Free,
            _ => class,
        }
        .label();
        let shown = match name {
            "cloudflare-workers-ai" => "Cloudflare AI".to_owned(),
            _ => capitalize(name),
        };
        let (available, text) = match state {
            ProviderState::Until(until) if *until > now.to_utc() => {
                (false, words::not_available_until(&short_time(*until, now)))
            }
            ProviderState::Unavailable => (false, words::not_available().to_owned()),
            ProviderState::Until(_) | ProviderState::Available if last_try_failed => (
                true,
                words::last_try_failed_tokens_today(&short_tokens(tokens)),
            ),
            ProviderState::Until(_) | ProviderState::Available => {
                (true, words::available_tokens_today(&short_tokens(tokens)))
            }
        };
        Self {
            account_id: "opencode".into(),
            detail: None,
            account: format!("{shown} · {class}"),
            program: "opencode".into(),
            status: QuotaStatus::Availability(Availability { available, text }),
        }
    }

    fn of(account: &AccountQuota, status: QuotaStatus) -> Self {
        Self {
            account_id: account.quota.agent.clone(),
            detail: account.quota.error.clone(),
            account: account.account.clone(),
            program: program_of(&account.quota.agent).to_owned(),
            status,
        }
    }
}

fn short_tokens(tokens: u64) -> String {
    for (unit, suffix) in [(1_000_000_000, "B"), (1_000_000, "M"), (1_000, "K")] {
        if tokens >= unit {
            let number = format!("{:.1}", tokens as f64 / unit as f64);
            return format!("{}{suffix}", number.trim_end_matches(".0"));
        }
    }
    tokens.to_string()
}

/// Words in the local helper's status text that stop the local agent, as short reasons.
///
/// Contract: English `socket=on|off`, `lid=open|closed`, `server=running|stopped`, `gpu=NN°C`;
/// `socket=off` means battery, `lid=closed` means shut lid, and `gpu` at or above the limit
/// means too hot. `server=stopped` names no reason: the server starts on demand. Standalone
/// `on battery`, `lid closed` and `too hot` between `,` `;` `:` or a line break count too. The
/// limit is the helper's default. Legacy Portuguese `tomada=off`,
/// `tampa=closed|fechada|fechado` and `servidor=parado|rodando` mean the same.
pub fn local_reasons(raw: &str) -> Vec<&'static str> {
    const TOO_HOT_C: u32 = 87;
    const ENGLISH: [&str; 3] = ["on battery", "lid closed", "too hot"];
    let mut reasons = Vec::new();
    for word in raw.split_whitespace() {
        let word = word.trim_matches(|ch| ch == '(' || ch == ')');
        match word.split_once('=') {
            // English `socket=off`; legacy `tomada=off`.
            Some(("socket" | "tomada", "off")) => reasons.push("on battery"),
            // English `lid=closed`; legacy `tampa=closed|fechada|fechado`.
            Some(("lid" | "tampa", "closed" | "fechada" | "fechado")) => reasons.push("lid closed"),
            // English `server=running|stopped`; legacy `servidor=rodando|parado`. Neither names a
            // reason: a stopped server starts on demand.
            Some(("server" | "servidor", "running" | "stopped" | "rodando" | "parado")) => {}
            // English and legacy `gpu=NN°C`.
            Some(("gpu", value))
                if value
                    .trim_end_matches("°C")
                    .parse::<u32>()
                    .is_ok_and(|degrees| degrees >= TOO_HOT_C) =>
            {
                reasons.push("too hot");
            }
            _ => {}
        }
    }
    // Whole phrases only, so core's generic `on battery / lid closed / hot` names none of them.
    for phrase in raw.split([',', ';', ':', '\n']) {
        let phrase = phrase
            .trim()
            .trim_matches(|ch| ch == '(' || ch == ')' || ch == '.')
            .trim()
            .to_lowercase();
        if let Some(reason) = ENGLISH.iter().find(|reason| **reason == phrase)
            && !reasons.contains(reason)
        {
            reasons.push(*reason);
        }
    }
    reasons
}

impl QuotaStatus {
    /// OpenCode's free plan has no number, only a time when the credits come back.
    fn opencode(allowance: &FreeAllowance, now: &DateTime<impl TimeZone<Offset: Display>>) -> Self {
        let (available, text) = match allowance {
            FreeAllowance::Until(until) if *until > now.to_utc() => {
                (false, words::not_available_until(&short_time(*until, now)))
            }
            FreeAllowance::Until(_) | FreeAllowance::Open => (true, words::available().to_owned()),
            FreeAllowance::Unreadable(error) => {
                let line = error.lines().map(str::trim).find(|line| !line.is_empty());
                return Self::Error(line.unwrap_or(words::quota_unavailable()).to_owned());
            }
        };
        Self::Availability(Availability { available, text })
    }

    /// The local agent is available when core says it can take a call. Otherwise roomia's own
    /// setup check gives the first failing line (no server, no `local` provider in OpenCode, on
    /// battery), and a helper's words are read for the failing conditions they name.
    fn local(local: &LocalView) -> Self {
        let ready = local.ready;
        let reasons = local_reasons(&local.reason);
        let own_reason = local.setup.as_ref().and_then(|setup| setup.reason());
        let text = if ready {
            words::available().to_owned()
        } else if let Some(line) = own_reason {
            words::not_available_reason(line)
        } else if reasons.is_empty() {
            words::not_available().to_owned()
        } else {
            words::not_available_reason(&reasons.join(", "))
        };
        Self::Availability(Availability {
            available: ready,
            text,
        })
    }

    fn has_reading(&self) -> bool {
        matches!(self, Self::Windows(windows) if windows.iter().any(|window| window.used_percent.is_some()))
    }
}

impl QuotaWindow {
    fn from_window(
        window: &Window,
        limit: Option<&Limit>,
        now: &DateTime<impl TimeZone<Offset: Display>>,
    ) -> Self {
        let (used_percent, label) = match window.used {
            Reading::Exact(value) => (Some(value), format!("{value:.0}%")),
            Reading::Estimate(value) => (Some(value), format!("~{value:.0}%")),
            // Core checks the high end of a range against the thresholds.
            Reading::Range(low, high) => (
                Some(high),
                format!("~{:.0}–{:.0}%", low.floor(), high.ceil()),
            ),
            Reading::Limited => (Some(100.0), "100%".to_owned()),
            Reading::Unknown => (None, "—".to_owned()),
        };
        let cap = limit.map(|limit| limit.cap);
        let level = if window.used == Reading::Limited
            || limit.is_some_and(|limit| limit.reached(window.used))
            || used_percent.is_some_and(|used| used >= 95.0)
        {
            QuotaLevel::AtCap
        } else if used_percent.is_some_and(|used| used >= 80.0) {
            QuotaLevel::Orange
        } else if used_percent.is_some_and(|used| used >= 50.0) {
            QuotaLevel::Yellow
        } else {
            QuotaLevel::Good
        };
        let reset = window
            .resets_at
            .map(|reset| words::quota_resets(&reset_text(reset, now)));
        Self {
            name: window.name.clone(),
            used_percent,
            label,
            reset,
            resets_at: window.resets_at,
            stale: window.display_stale(now.to_utc()),
            credits: window
                .credits
                .map(|credits| words::quota_credits(credits.used, credits.cap)),
            age: window.short_age(now.to_utc()),
            ask: limit.and_then(|limit| limit.ask),
            cap,
            level,
        }
    }
}

/// A quota reset in `now`'s time zone: the usual `short_time` (a clock time today, a weekday and
/// time on another day), and a date once the reset is 6 days or more away, so a monthly window
/// never reads as tomorrow.
fn reset_text(reset: DateTime<Utc>, now: &DateTime<impl TimeZone<Offset: Display>>) -> String {
    if reset - now.to_utc() >= chrono::TimeDelta::days(6) {
        reset
            .with_timezone(&now.timezone())
            .format("%b %-d")
            .to_string()
    } else {
        short_time(reset, now)
    }
}

/// `03:04` for a time today, `Sun 03:04` for any other day, in `now`'s time zone.
fn short_time(time: DateTime<Utc>, now: &DateTime<impl TimeZone<Offset: Display>>) -> String {
    let time = time.with_timezone(&now.timezone());
    let format = if time.date_naive() == now.date_naive() {
        "%H:%M"
    } else {
        "%a %H:%M"
    };
    time.format(format).to_string()
}

/// One program in the quota list. `boxed` is false when it has a single block, so the view draws
/// that block alone and does not repeat the program name. OpenCode always has a program heading.
#[derive(Clone, Debug, PartialEq)]
pub struct QuotaProgram {
    pub name: String,
    pub boxed: bool,
    pub blocks: Vec<QuotaBlock>,
}

/// An account, or one model pool of an account, with its windows or its error.
#[derive(Clone, Debug, PartialEq)]
pub struct QuotaBlock {
    pub account_id: String,
    pub detail: Option<String>,
    /// The provider behind this account (`agy`, `claude`, `codex`, `opencode`...).
    pub provider: String,
    /// The account name, without any model pool suffix (`agy`, `claude2`, `work`, `Zen`...).
    pub account: String,
    /// The model family/pool inside the account (`Claude`, `Gemini`), when windows split by pool.
    pub pool: Option<String>,
    pub title: String,
    pub status: QuotaStatus,
}

/// `claude2` shown as `Claude2`: only the first letter changes, the rest stays as it is.
pub fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// Splits `5 h Gemini` into (`5 h`, `Gemini`) and `Weekly Claude` into (`Weekly`, `Claude`).
/// Any other name has no family and is returned as it is.
fn split_family(name: &str) -> (&str, Option<&str>) {
    for short in ["5 h", "Weekly"] {
        if let Some(family) = name
            .strip_prefix(short)
            .and_then(|rest| rest.strip_prefix(' '))
            .map(str::trim)
            .filter(|family| !family.is_empty())
        {
            return (short, Some(family));
        }
    }
    (name, None)
}

/// Display title for one quota block: `account · pool` when the block is a model pool inside an
/// account, else the account name as it is.
fn block_title(account: &str, pool: Option<&str>) -> String {
    match pool {
        Some(pool) => format!("{account} · {pool}"),
        None => account.to_owned(),
    }
}

/// Groups the rows by program, then by account, then by model family. Programs and accounts come
/// out alphabetically; inside an account, windows without a family come first, then the families
/// alphabetically. OpenCode puts Zen first and is always boxed.
pub fn group_quotas(rows: &[QuotaRow]) -> Vec<QuotaProgram> {
    let mut sorted: Vec<&QuotaRow> = rows.iter().collect();
    sorted.sort_by(|a, b| {
        let follows_zen = |row: &QuotaRow| row.program == "opencode" && row.account != "Zen";
        fn owner(row: &QuotaRow) -> &str {
            if row.program == "opencode" {
                row.account_id.as_str()
            } else {
                ""
            }
        }
        (&a.program, owner(a), follows_zen(a), &a.account).cmp(&(
            &b.program,
            owner(b),
            follows_zen(b),
            &b.account,
        ))
    });
    let mut programs: Vec<QuotaProgram> = Vec::new();
    for row in &sorted {
        let program = row.program.as_str();
        let blocks = row_blocks(row);
        match programs.last_mut() {
            Some(last)
                if last.name == program
                    && (program != "opencode" || last.blocks[0].account_id == row.account_id) =>
            {
                last.blocks.extend(blocks)
            }
            _ => programs.push(QuotaProgram {
                name: program.to_owned(),
                boxed: false,
                blocks,
            }),
        }
    }
    for program in &mut programs {
        program.boxed = program.name == "opencode" || program.blocks.len() > 1;
    }
    programs
}

/// The blocks of one account: one when its windows carry no model pool (or it has an error or
/// availability line), else one per pool. Each block keeps its provider, account and pool
/// separate and formats pooled titles as `account · pool`.
fn row_blocks(row: &QuotaRow) -> Vec<QuotaBlock> {
    let QuotaStatus::Windows(windows) = &row.status else {
        return vec![QuotaBlock {
            account_id: row.account_id.clone(),
            detail: row.detail.clone(),
            provider: row.program.clone(),
            account: row.account.clone(),
            pool: None,
            title: row.account.clone(),
            status: row.status.clone(),
        }];
    };
    let mut families: Vec<(Option<String>, Vec<QuotaWindow>)> = Vec::new();
    for window in windows {
        let (short, family) = split_family(&window.name);
        let mut window = window.clone();
        window.name = short.to_owned();
        let family = family.map(str::to_owned);
        match families.iter_mut().find(|(known, _)| *known == family) {
            Some((_, group)) => group.push(window),
            None => families.push((family, vec![window])),
        }
    }
    if families.is_empty() {
        return vec![QuotaBlock {
            account_id: row.account_id.clone(),
            detail: row.detail.clone(),
            provider: row.program.clone(),
            account: row.account.clone(),
            pool: None,
            title: row.account.clone(),
            status: QuotaStatus::Windows(Vec::new()),
        }];
    }
    families.sort_by(|a, b| a.0.cmp(&b.0));
    families
        .into_iter()
        .map(|(pool, group)| {
            let title = block_title(&row.account, pool.as_deref());
            QuotaBlock {
                account_id: row.account_id.clone(),
                detail: row.detail.clone(),
                provider: row.program.clone(),
                account: row.account.clone(),
                pool,
                title,
                status: QuotaStatus::Windows(group),
            }
        })
        .collect()
}

impl RoomDetails {
    pub fn from_view(view: &RoomView, now: DateTime<Utc>) -> Self {
        let profile = view.profile.as_ref().map(|profile| match profile {
            Ok(profile) => profile.label.clone(),
            Err(error) => words::unreadable(error),
        });
        let leader = match (&view.leader, &view.leader_issue) {
            (_, Some(issue)) => Leader::Problem(issue.clone()),
            (
                Some(LeaderView {
                    account, adapter, ..
                }),
                None,
            ) => Leader::Configured {
                account: account.clone(),
                program: adapter.clone(),
            },
            (None, None) => Leader::None,
        };
        let merge = MergeSummary::build(&view.merge_queue, &view.room, &view.jobs);
        let mut details = Self::new_with_merge(
            view.room.clone(),
            view.project.clone(),
            view.workspace.clone(),
            view.trusted,
            profile,
            leader,
            view.chairs.total,
            &view.jobs,
            &view.chair_results,
            merge,
            now,
        );
        details.account_issues = view
            .account_issues
            .iter()
            .map(|issue| (issue.account.clone(), issue.error.clone()))
            .collect();
        details.quotas = QuotaRow::from_accounts(
            &view.quotas,
            &now.with_timezone(&Local),
            view.local.as_ref(),
        );
        details.quota_age_seconds = newest_quota_age(&view.quotas, now);
        details.unread = view.unread.len();
        details.leader_usage = view.leader_usage;
        details
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        room: PathBuf,
        name: String,
        workspace: PathBuf,
        trusted: bool,
        profile: Option<String>,
        leader: Leader,
        chairs_total: usize,
        jobs: &[JobView],
        chair_results: &[JobView],
        now: DateTime<Utc>,
    ) -> Self {
        Self::new_with_merge(
            room,
            name,
            workspace,
            trusted,
            profile,
            leader,
            chairs_total,
            jobs,
            chair_results,
            MergeSummary::default(),
            now,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn new_with_merge(
        room: PathBuf,
        name: String,
        workspace: PathBuf,
        trusted: bool,
        profile: Option<String>,
        leader: Leader,
        chairs_total: usize,
        jobs: &[JobView],
        chair_results: &[JobView],
        merge: MergeSummary,
        now: DateTime<Utc>,
    ) -> Self {
        let gate_start = |job: &JobView| -> Option<DateTime<Utc>> {
            if job.status != Status::Merging
                || !job
                    .phase
                    .as_deref()
                    .is_some_and(|phase| phase.starts_with("testing"))
            {
                return None;
            }
            merge
                .entries
                .iter()
                .find(|entry| entry.state.is_head() && entry.id == job.id)
                .and_then(|entry| entry.since)
        };
        // Core's visible list keeps a finished job while it is its chair's latest assignment;
        // `chair_results` adds the latest finish of every chair. Both are only candidates.
        let finished: Vec<JobLine> = jobs
            .iter()
            .chain(chair_results)
            .filter(|job| JobState::of(job.status).is_none())
            .map(|job| JobLine::from_view(job, JobState::Finished(job.status), &workspace, now))
            .collect();
        // A queued job shows no elapsed time, so the oldest one is put first here; the stable
        // sort below keeps that order.
        let mut by_age: Vec<&JobView> = jobs.iter().collect();
        by_age.sort_by(|a, b| a.started.cmp(&b.started).then_with(|| a.id.cmp(&b.id)));
        let mut jobs: Vec<JobLine> = by_age
            .into_iter()
            .filter_map(|job| {
                let state = JobState::of(job.status)?;
                let mut line = JobLine::from_view(job, state, &workspace, now);
                if let Some(since) = gate_start(job) {
                    line.elapsed_seconds = (now - since).num_seconds().max(0);
                }
                Some(line)
            })
            .collect();
        jobs.sort_by(|a, b| {
            b.state
                .seated()
                .cmp(&a.state.seated())
                .then(a.chair.cmp(&b.chair))
                .then(b.elapsed_seconds.cmp(&a.elapsed_seconds))
        });

        let chairs = assign_chairs(chairs_total, &jobs, &finished);
        let chairs_busy = busy_chairs(&chairs);
        Self {
            room,
            name,
            workspace,
            trusted,
            profile,
            leader,
            leader_usage: None,
            chairs_total,
            chairs_busy,
            unread: 0,
            chairs,
            jobs,
            quotas: Vec::new(),
            free_tokens: Vec::new(),
            quota_age_seconds: None,
            account_issues: Vec::new(),
            lead_choices: Vec::new(),
            existing: Vec::new(),
            last_session: None,
            merge,
            leader_view: None,
            load_error: None,
        }
    }

    /// Whether this read shows job `id` in another state than `status`, read from its record. A
    /// job it does not show, as one another job replaced on its chair, is never behind.
    pub fn shows_other_state(&self, id: &str, status: Status) -> bool {
        let state = JobState::of(status).unwrap_or(JobState::Finished(status));
        self.chairs
            .iter()
            .filter_map(|chair| chair.job.as_ref())
            .chain(&self.jobs)
            .any(|job| job.id == id && job.state != state)
    }

    /// Whether two reads show the same state. The fields that only move with the clock — a job
    /// line's `elapsed_seconds` (in `jobs` and inside the chairs), `quota_age_seconds` and a
    /// quota window's `age` — are left out: they tick on every read and repaint, they do not
    /// reload.
    pub fn same_state(&self, other: &Self) -> bool {
        self.clock_free() == other.clock_free()
    }

    /// `self` with the clock-tick fields cleared, for [`RoomDetails::same_state`].
    fn clock_free(&self) -> Self {
        let mut details = self.clone();
        details.quota_age_seconds = None;
        for job in &mut details.jobs {
            job.elapsed_seconds = 0;
        }
        for chair in &mut details.chairs {
            if let Some(job) = &mut chair.job {
                job.elapsed_seconds = 0;
            }
        }
        for row in &mut details.quotas {
            if let QuotaStatus::Windows(windows) = &mut row.status {
                for window in windows {
                    window.age = None;
                }
            }
        }
        details
    }
}

/// The program behind an instance name: `claude2` is `claude`, `codex-review` is `codex`. Names
/// that do not start with a known program are returned as they are.
pub fn program_of(agent: &str) -> &str {
    const PROGRAMS: [&str; 9] = [
        "claude", "codex", "opencode", "copilot", "local", "agy", "gemini", "cursor", "devin",
    ];
    PROGRAMS
        .into_iter()
        .find(|program| agent.starts_with(program))
        .unwrap_or(agent)
}

/// `02:14`, `1:02:14` past an hour.
pub fn clock(seconds: i64) -> String {
    let seconds = seconds.max(0);
    let (h, m, s) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

/// Seconds since the newest reading among all the accounts' windows.
pub fn newest_quota_age(quotas: &[AccountQuota], now: DateTime<Utc>) -> Option<i64> {
    quotas
        .iter()
        .flat_map(|account| &account.quota.windows)
        .filter_map(|window| window.read_at)
        .max()
        .map(|read_at| (now - read_at).num_seconds().max(0))
}

/// A path for display, with the home folder shown as `~`.
pub fn short_path(path: &Path, home: Option<&Path>) -> String {
    if let Some(home) = home
        && let Ok(rest) = path.strip_prefix(home)
    {
        return if rest.as_os_str().is_empty() {
            "~".into()
        } else {
            format!("~/{}", rest.display())
        };
    }
    path.display().to_string()
}

/// The line and the tooltip of a chair's job. A job in its own checkout shows the title alone;
/// the tooltip always has the whole folder.
pub fn chair_job_text(
    title: &str,
    folder: &Path,
    workspace: &Path,
    home: Option<&Path>,
    folder_chars: usize,
) -> (String, String) {
    let tooltip = format!("{title}\n{}", folder.display());
    if folder != workspace {
        return (title.to_owned(), tooltip);
    }
    let path = short_path(folder, home).replace(['\r', '\n'], " ");
    let short = match path.char_indices().nth_back(folder_chars.saturating_sub(1)) {
        Some((i, ch)) if i > 0 => format!("…{}", &path[i + ch.len_utf8()..]),
        _ => path,
    };
    (format!("{title} · {short}"), tooltip)
}

/// `text` with the paths inside the job's checkout shown relative to it. A job that runs in the
/// workspace keeps its text as it is.
pub fn without_checkout(
    text: &str,
    folder: &Path,
    workspace: &Path,
    home: Option<&Path>,
) -> String {
    if folder == workspace {
        return text.to_owned();
    }
    [folder.display().to_string(), short_path(folder, home)]
        .iter()
        .fold(text.to_owned(), |text, path| {
            text.replace(&format!("{path}/"), "").replace(path, ".")
        })
}

#[cfg(test)]
mod tests {
    use chrono::TimeDelta;
    use roomia_core::{
        names::Names,
        quota::{Credits, Limits, Quota},
    };

    use super::*;

    fn job(
        id: &str,
        status: Status,
        chair: Option<usize>,
        minutes: i64,
        now: DateTime<Utc>,
    ) -> JobView {
        JobView {
            id: id.into(),
            chair,
            label: String::new(),
            agent: "codex2".into(),
            account: Some("work".into()),
            model: Some("gpt".into()),
            model_reason: None,
            effort: None,
            role: None,
            status,
            phase: None,
            waiting_on: None,
            task: format!("task {id}"),
            full_task: format!("task {id}"),
            checkout: None,
            started: now - TimeDelta::minutes(minutes),
            finished: None,
            merge_started: None,
            estimate_minutes: Some(5.0),
            handoff: false,
            unread: false,
            chair_freed: false,
            stale: false,
            progress: None,
            error: None,
            warnings: Vec::new(),
            message: None,
            quota_attempts: Vec::new(),
            landed_outside: None,
            shell_deviations: None,
            access: None,
            file_wait: None,
            parents: Vec::new(),
            conversation: None,
            prompt_parts: None,
        }
    }

    fn details(chairs: usize, jobs: &[JobView], now: DateTime<Utc>) -> RoomDetails {
        RoomDetails::new(
            "/w/p/.roomia".into(),
            "p".into(),
            "/w/p".into(),
            true,
            None,
            Leader::None,
            chairs,
            jobs,
            &[],
            now,
        )
    }

    #[test]
    fn keeps_unfinished_jobs_seated_first() {
        let now = Utc::now();
        let jobs = [
            job("queued", Status::Queued, None, 1, now),
            job("done", Status::Done, Some(1), 9, now),
            job("second", Status::Running, Some(2), 3, now),
            job("first", Status::Waiting, Some(1), 2, now),
            job("merge", Status::Merging, None, 4, now),
            job("failed", Status::Failed, None, 4, now),
        ];
        let room = details(3, &jobs, now);
        let ids: Vec<_> = room.jobs.iter().map(|job| job.id.as_str()).collect();
        assert_eq!(ids, ["first", "second", "merge", "queued"]);
        let first = &room.jobs[0];
        assert_eq!(first.agent, "work");
        assert_eq!(first.program, "codex");
        assert_eq!(first.state.label(), "waiting");
        assert_eq!(room.jobs[1].elapsed_seconds, 180);
    }

    /// Issue 224: two reads of an unchanged room differ only in the clock-tick fields — a
    /// running job's elapsed seconds, `quota_age_seconds`, a window's `age` — and `same_state`
    /// must not count them, while a real change still counts.
    #[test]
    fn same_state_ignores_the_clock_fields() {
        let now = Utc::now();
        let jobs = [job("run", Status::Running, Some(1), 10, now)];
        let mut a = details(1, &jobs, now);
        let mut b = details(1, &jobs, now + TimeDelta::seconds(90));
        assert_ne!(a, b);
        assert!(a.same_state(&b));

        let window = |age: &str| QuotaWindow {
            name: "5 h".into(),
            used_percent: Some(40.0),
            label: "40%".into(),
            reset: None,
            resets_at: None,
            stale: false,
            credits: None,
            age: Some(age.into()),
            ask: None,
            cap: None,
            level: QuotaLevel::Good,
        };
        a.quotas.push(QuotaRow {
            account_id: "work".into(),
            detail: None,
            account: "work".into(),
            program: "codex".into(),
            status: QuotaStatus::Windows(vec![window("1m ago")]),
        });
        a.quota_age_seconds = Some(60);
        b.quotas.push(QuotaRow {
            account_id: "work".into(),
            detail: None,
            account: "work".into(),
            program: "codex".into(),
            status: QuotaStatus::Windows(vec![window("2m ago")]),
        });
        b.quota_age_seconds = Some(150);
        assert!(a.same_state(&b));

        b.unread = 1;
        assert!(!a.same_state(&b));
    }

    #[test]
    fn fills_chair_slots_from_seated_jobs() {
        let now = Utc::now();
        let mut jobs = [
            job("a", Status::Running, Some(2), 1, now),
            job("b", Status::Running, Some(5), 1, now),
            job("q", Status::Queued, Some(1), 1, now),
        ];
        jobs[0].checkout = Some("/state/a/checkout".into());
        let room = details(3, &jobs, now);
        let slots: Vec<_> = room
            .chairs
            .iter()
            .map(|chair| (chair.number, chair.job.as_ref().map(|job| job.id.as_str())))
            .collect();
        // A queued job does not hold a chair; a job seated beyond the count still shows.
        assert_eq!(
            slots,
            [(1, None), (2, Some("a")), (3, None), (5, Some("b"))]
        );
        assert_eq!(room.chairs_busy, 2);
        assert_eq!(
            room.chairs[1].job.as_ref().unwrap().folder.as_path(),
            Path::new("/state/a/checkout")
        );
        assert_eq!(room.chairs[3].job.as_ref().unwrap().folder, room.workspace);
        assert_eq!(details(0, &[], now).chairs, []);
    }

    fn finished(id: &str, status: Status, chair: usize, ago: i64, now: DateTime<Utc>) -> JobView {
        let mut job = job(id, status, Some(chair), ago + 10, now);
        job.finished = Some(now - TimeDelta::minutes(ago));
        job
    }

    fn slots(room: &RoomDetails) -> Vec<(usize, Option<&str>)> {
        room.chairs
            .iter()
            .map(|chair| (chair.number, chair.job.as_ref().map(|job| job.id.as_str())))
            .collect()
    }

    #[test]
    fn a_job_record_ahead_of_the_room_read_shows_by_job_id() {
        let now = Utc::now();
        let running = details(2, &[job("a", Status::Running, Some(1), 2, now)], now);
        assert!(!running.shows_other_state("a", Status::Running));
        assert!(running.shows_other_state("a", Status::Done));
        assert!(running.shows_other_state("a", Status::Merging));
        assert!(!running.shows_other_state("b", Status::Done));

        let done = details(2, &[finished("a", Status::Done, 1, 1, now)], now);
        assert!(!done.shows_other_state("a", Status::Done));
        assert!(done.shows_other_state("a", Status::Running));

        // Once another job takes the chair, the old one's end changes nothing shown.
        let replaced = details(
            2,
            &[
                finished("a", Status::Done, 1, 1, now),
                job("b", Status::Running, Some(1), 0, now),
            ],
            now,
        );
        assert!(!replaced.shows_other_state("a", Status::Failed));
        assert!(replaced.shows_other_state("b", Status::Done));
    }

    #[test]
    fn a_running_job_beats_a_finished_one_on_its_chair() {
        let now = Utc::now();
        let jobs = [job("live", Status::Running, Some(1), 2, now)];
        let results = [finished("old", Status::Done, 1, 5, now)];
        let room = RoomDetails::new(
            "/w/p/.roomia".into(),
            "p".into(),
            "/w/p".into(),
            true,
            None,
            Leader::None,
            2,
            &jobs,
            &results,
            now,
        );
        assert_eq!(slots(&room), [(1, Some("live")), (2, None)]);
        assert_eq!(
            room.chairs[0].job.as_ref().unwrap().state,
            JobState::Working
        );
    }

    #[test]
    fn a_chair_keeps_its_latest_finished_job_and_ignores_other_chairs() {
        let now = Utc::now();
        // Core's visible list still holds one finished job; the results add the others.
        let jobs = [finished("visible", Status::Done, 1, 30, now)];
        let results = [
            finished("newest", Status::LimitHit, 1, 3, now),
            finished("older", Status::Failed, 1, 9, now),
            finished("far", Status::Done, 7, 1, now),
            job("merging", Status::Merging, Some(2), 1, now),
        ];
        let room = RoomDetails::new(
            "/w/p/.roomia".into(),
            "p".into(),
            "/w/p".into(),
            true,
            None,
            Leader::None,
            2,
            &jobs,
            &results,
            now,
        );
        // A finished job beyond the chair count gets no slot; a merging job is not a result.
        assert_eq!(slots(&room), [(1, Some("newest")), (2, None)]);
        let shown = room.chairs[0].job.as_ref().unwrap();
        assert_eq!(shown.state, JobState::Finished(Status::LimitHit));
        assert_eq!(shown.state.label(), "limit hit");
        // The final duration, not time since the start.
        assert_eq!(shown.elapsed_seconds, 600);
        // Finished jobs are not part of the unfinished list.
        assert!(room.jobs.is_empty());
    }

    #[test]
    fn a_blocked_job_holds_its_chair_until_dismissed_and_tests_on_retry() {
        let now = Utc::now();
        let build = |jobs: &[JobView], results: &[JobView]| {
            RoomDetails::new(
                "/w/p/.roomia".into(),
                "p".into(),
                "/w/p".into(),
                true,
                None,
                Leader::None,
                2,
                jobs,
                results,
                now,
            )
        };
        let blocked = finished("held", Status::Blocked, 1, 3, now);
        let room = build(&[], std::slice::from_ref(&blocked));
        assert_eq!(slots(&room), [(1, Some("held")), (2, None)]);
        let shown = room.chairs[0].job.as_ref().unwrap();
        assert!(shown.holds_chair());
        assert_eq!(shown.state_text(), "blocked");
        assert_eq!(room.chairs_busy, 1);
        // The retry's gate run shows the same chair as testing.
        let mut retry = job("held", Status::Merging, Some(1), 3, now);
        retry.phase = Some("testing crates/core".into());
        let room = build(&[retry], std::slice::from_ref(&blocked));
        let shown = room.chairs[0].job.as_ref().unwrap();
        assert!(shown.testing());
        assert_eq!(shown.state_text(), "testing");
        // Once the user frees the chair, it shows free and no longer counts as busy.
        let mut freed = blocked;
        freed.chair_freed = true;
        let room = build(&[], &[freed]);
        assert_eq!(slots(&room), [(1, None), (2, None)]);
        assert_eq!(room.chairs_busy, 0);
    }

    #[test]
    fn a_freed_chair_shows_free_and_does_not_bring_back_an_older_result() {
        let now = Utc::now();
        let mut freed = finished("freed", Status::Done, 1, 3, now);
        freed.chair_freed = true;
        // Core's visible list keeps the freed job (the leader may not have read it yet).
        let jobs = [freed.clone()];
        let results = [finished("older", Status::Failed, 1, 9, now)];
        let room = RoomDetails::new(
            "/w/p/.roomia".into(),
            "p".into(),
            "/w/p".into(),
            true,
            None,
            Leader::None,
            1,
            &jobs,
            &results,
            now,
        );
        assert_eq!(slots(&room), [(1, None)]);
        // A later job on the chair shows again.
        let later = [freed, finished("later", Status::Done, 1, 1, now)];
        let room = details(1, &later, now);
        assert_eq!(slots(&room), [(1, Some("later"))]);
    }

    #[test]
    fn a_merging_job_keeps_its_chair_and_shows_its_phase() {
        let now = Utc::now();
        let mut testing = job("testing", Status::Merging, Some(1), 9, now);
        testing.phase = Some("testing crates/x".into());
        let mut far = job("far", Status::Merging, Some(4), 9, now);
        far.phase = Some("fixing round 2 (120k tokens)".into());
        // An older merging record without phase text: its chair was already released.
        let old = job("old", Status::Merging, Some(2), 9, now);
        let jobs = [testing, far, old];
        let results = [finished("done", Status::Done, 1, 20, now)];
        let room = RoomDetails::new(
            "/w/p/.roomia".into(),
            "p".into(),
            "/w/p".into(),
            true,
            None,
            Leader::None,
            2,
            &jobs,
            &results,
            now,
        );
        assert_eq!(
            slots(&room),
            [(1, Some("testing")), (2, None), (4, Some("far"))]
        );
        assert_eq!(room.chairs_busy, 2);
        let shown = room.chairs[0].job.as_ref().unwrap();
        assert_eq!(shown.state, JobState::Merging);
        assert_eq!(shown.agent, "work");
        assert_eq!(shown.state_text(), "testing");
        assert!(shown.testing());
        assert_eq!(
            room.chairs[2].job.as_ref().unwrap().state_text(),
            "fixing round 2 (120k tokens)"
        );
        // Without phase text the tile keeps the state's word.
        let old = room.jobs.iter().find(|job| job.id == "old").unwrap();
        assert_eq!(old.state_text(), "merging");
    }

    #[test]
    fn a_testing_job_counts_from_the_gate_start() {
        let now = Utc::now();
        let mut testing = job("gate", Status::Merging, Some(1), 40, now);
        testing.phase = Some("testing crates/x".into());
        testing.merge_started = Some(now - TimeDelta::minutes(2));
        let merge = MergeSummary::build(
            &Ok(super::super::merge::tests::queue(
                &[(
                    "gate",
                    "/w/p/.roomia",
                    roomia_core::view::QueuedState::Testing,
                )],
                &[],
            )),
            Path::new("/w/p/.roomia"),
            std::slice::from_ref(&testing),
        );
        let room = RoomDetails::new_with_merge(
            "/w/p/.roomia".into(),
            "p".into(),
            "/w/p".into(),
            true,
            None,
            Leader::None,
            2,
            std::slice::from_ref(&testing),
            &[],
            merge,
            now,
        );
        let shown = room.chairs[0].job.as_ref().unwrap();
        assert_eq!(shown.state_text(), "testing");
        assert!((shown.elapsed_seconds - 120).abs() <= 1);
        assert_eq!(clock(shown.elapsed_seconds), "02:00");
    }

    /// Issue 102: a dismissed job holds no chair card, whatever its state.
    #[test]
    fn a_dismissed_job_holds_no_chair_card() {
        let now = Utc::now();
        let mut merging = job("merging", Status::Merging, Some(1), 9, now);
        merging.phase = Some("merging".into());
        merging.chair_freed = true;
        let mut done = finished("done", Status::Done, 2, 1, now);
        done.chair_freed = true;
        let room = details(2, &[merging, done], now);
        assert_eq!(slots(&room), [(1, None), (2, None)]);
        assert_eq!(room.chairs_busy, 0);
    }

    #[test]
    fn job_state_maps_back_to_its_status() {
        for status in [
            Status::Running,
            Status::Waiting,
            Status::Queued,
            Status::Handoff,
            Status::Review,
            Status::Merging,
        ] {
            assert_eq!(JobState::of(status).unwrap().status(), status);
        }
        assert_eq!(JobState::Finished(Status::Failed).status(), Status::Failed);
    }

    #[test]
    fn busy_chairs_count_jobs_waiting_for_leader_review() {
        let now = Utc::now();
        let jobs = [
            job("run", Status::Running, Some(1), 2, now),
            job("wait", Status::Waiting, Some(2), 2, now),
            job("review", Status::Review, Some(5), 2, now),
        ];
        let results = [
            finished("done", Status::Done, 3, 4, now),
            finished("blocked", Status::Blocked, 4, 4, now),
        ];
        let room = RoomDetails::new(
            "/w/p/.roomia".into(),
            "p".into(),
            "/w/p".into(),
            true,
            None,
            Leader::None,
            5,
            &jobs,
            &results,
            now,
        );
        assert_eq!(
            slots(&room),
            [
                (1, Some("run")),
                (2, Some("wait")),
                (3, Some("done")),
                (4, Some("blocked")),
                (5, Some("review"))
            ]
        );
        // Running, waiting and review hold a chair, and so does a blocked job (issue 251).
        assert_eq!(room.chairs_busy, 4);
        assert_eq!(
            room.chairs[4].job.as_ref().unwrap().state_text(),
            "waiting for leader review"
        );
    }

    #[test]
    fn names_programs_and_formats_time_and_paths() {
        assert_eq!(program_of("claude3"), "claude");
        assert_eq!(program_of("codex-review"), "codex");
        assert_eq!(program_of("mystery"), "mystery");
        assert_eq!(clock(134), "02:14");
        assert_eq!(clock(3734), "1:02:14");
        assert_eq!(clock(-5), "00:00");
        let home = Path::new("/home/u");
        assert_eq!(
            short_path(Path::new("/home/u/lab/x"), Some(home)),
            "~/lab/x"
        );
        assert_eq!(short_path(home, Some(home)), "~");
        assert_eq!(short_path(Path::new("/srv/x"), Some(home)), "/srv/x");
        assert_eq!(short_path(Path::new("/srv/x"), None), "/srv/x");
    }

    #[test]
    fn chair_job_titles_and_paths() {
        let home = Path::new("/home/u");
        let folder = Path::new("/home/u/project");
        let empty = title("\t\n \n");
        assert_eq!(
            chair_job_text(&empty, folder, folder, Some(home), 24).0,
            "Untitled job · ~/project"
        );
        assert_eq!(
            title("\n  Update\t the   tests  \nDetails"),
            "Update the tests"
        );

        let long = "é".repeat(200);
        let task = format!("\n{long}\nDetails");
        let title = title(&task);
        let checkout = Path::new("/home/u/.local/share/roomia/worktrees/abc/écheckout");
        let (line, tooltip) = chair_job_text(&title, checkout, checkout, Some(home), 13);
        assert_eq!(line, format!("{long} · …bc/écheckout"));
        assert_eq!(tooltip, format!("{long}\n{}", checkout.display()));
        let (line, tooltip) = chair_job_text(&title, checkout, folder, Some(home), 13);
        assert_eq!(line, long);
        assert_eq!(tooltip, format!("{long}\n{}", checkout.display()));

        let text = format!("Read {0}/src/a.rs in {0}", checkout.display());
        assert_eq!(
            without_checkout(&text, checkout, folder, Some(home)),
            "Read src/a.rs in ."
        );
        assert_eq!(
            without_checkout(
                "~/.local/share/roomia/worktrees/abc/écheckout/a.rs",
                checkout,
                folder,
                Some(home)
            ),
            "a.rs"
        );
        assert_eq!(
            without_checkout(&text, checkout, checkout, Some(home)),
            text
        );
    }

    fn quota_window(used: Reading) -> Window {
        Window {
            name: "5 h".into(),
            used,
            resets_at: None,
            read_at: None,
            credits: None,
        }
    }

    #[test]
    fn quota_readings_keep_their_value_and_label() {
        let now = Utc::now();
        for (used, percent, label, level) in [
            (Reading::Exact(42.0), Some(42.0), "42%", QuotaLevel::Good),
            (
                Reading::Range(4.5, 12.5),
                Some(12.5),
                "~4–13%",
                QuotaLevel::Good,
            ),
            (
                Reading::Estimate(60.6),
                Some(60.6),
                "~61%",
                QuotaLevel::Yellow,
            ),
            (Reading::Limited, Some(100.0), "100%", QuotaLevel::AtCap),
            (Reading::Unknown, None, "—", QuotaLevel::Good),
            (
                Reading::Exact(112.0),
                Some(112.0),
                "112%",
                QuotaLevel::AtCap,
            ),
        ] {
            let window = QuotaWindow::from_window(&quota_window(used), None, &now);
            assert_eq!(
                (window.used_percent, window.label.as_str(), window.level),
                (percent, label, level)
            );
            assert_eq!((window.cap, window.reset), (None, None));
        }
    }

    #[test]
    fn quota_details_retain_the_reset_and_use_the_display_stale_threshold() {
        let now = Utc::now();
        let mut window = quota_window(Reading::Estimate(42.0));
        window.resets_at = Some(now + TimeDelta::days(7));
        window.read_at = Some(now - roomia_core::quota::DISPLAY_STALE);
        let view = QuotaWindow::from_window(&window, None, &now);
        assert_eq!(view.resets_at, window.resets_at);
        assert!(!view.stale);
        let later = QuotaWindow::from_window(&window, None, &(now + TimeDelta::seconds(1)));
        assert!(later.stale);
    }

    #[test]
    fn quota_resets_use_the_local_day_and_clock() {
        let now = DateTime::parse_from_rfc3339("2026-12-02T20:00:00-05:00").unwrap();
        let mut window = quota_window(Reading::Exact(42.0));
        for (utc, label) in [
            ("2026-12-03T01:48:00Z", "resets 20:48"),
            ("2026-12-03T10:14:00Z", "resets Thu 05:14"),
        ] {
            window.resets_at = Some(utc.parse().unwrap());
            let view = QuotaWindow::from_window(&window, None, &now);
            assert_eq!(view.reset.as_deref(), Some(label));
        }
    }

    #[test]
    fn capitalize_changes_only_the_first_letter() {
        assert_eq!(capitalize("claude2"), "Claude2");
        assert_eq!(capitalize("5 h"), "5 h");
        assert_eq!(capitalize("weekly"), "Weekly");
        assert_eq!(capitalize(""), "");
    }

    #[test]
    fn a_quota_window_shows_how_old_its_reading_is() {
        let now = Utc::now();
        let mut window = quota_window(Reading::Exact(42.0));
        window.read_at = Some(now - TimeDelta::minutes(1));
        let view = QuotaWindow::from_window(&window, None, &now);
        assert_eq!(view.age.as_deref(), Some("1m ago"));
    }

    #[test]
    fn quota_mark_uses_window_percentages() {
        let now = Utc::now();
        let mut limit = Limit {
            ask: Some(70),
            cap: 85,
            key: String::new(),
            path: PathBuf::new(),
            until: None,
            routing_cap: None,
        };
        for (used, level) in [
            (Reading::Exact(49.0), QuotaLevel::Good),
            (Reading::Exact(50.0), QuotaLevel::Yellow),
            (Reading::Exact(79.0), QuotaLevel::Yellow),
            (Reading::Exact(80.0), QuotaLevel::Orange),
            (Reading::Exact(84.0), QuotaLevel::Orange),
            (Reading::Exact(95.0), QuotaLevel::AtCap),
            // The high end of a range decides, and the cap (85 here) turns it red early.
            (Reading::Range(68.0, 85.0), QuotaLevel::AtCap),
            (Reading::Unknown, QuotaLevel::Good),
        ] {
            let view = QuotaWindow::from_window(&quota_window(used), Some(&limit), &now);
            assert_eq!(
                (view.ask, view.cap, view.level),
                (Some(70), Some(85), level)
            );
        }
        limit.cap = 0;
        let view = QuotaWindow::from_window(&quota_window(Reading::Exact(0.0)), Some(&limit), &now);
        assert_eq!((view.cap, view.level), (Some(0), QuotaLevel::AtCap));
    }

    fn monthly_account() -> AccountQuota {
        let names = Names::from_pairs([("copilot", "work")]);
        let mut month = quota_window(Reading::Exact(34.0));
        month.name = "Month".into();
        month.credits = Some(Credits {
            used: 17.0,
            cap: 50.0,
        });
        AccountQuota::with_names(
            roomia_core::instances::AccountQuota {
                adapter: Agent::Copilot,
                quota: Quota {
                    agent: "copilot".into(),
                    windows: vec![month],
                    limits: Limits::default(),
                    plan: None,
                    error: None,
                },
                agents: vec!["copilot".into()],
                free_allowance: None,
                providers: Vec::new(),
            },
            &names,
        )
    }

    #[test]
    fn account_quota_uses_the_mapped_name_and_keeps_monthly_credits() {
        let row = QuotaRow::from_account(&monthly_account(), &Utc::now()).unwrap();
        assert_eq!(row.account, "work");
        let QuotaStatus::Windows(windows) = row.status else {
            panic!("expected the monthly window");
        };
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].name, "Month");
        assert_eq!(windows[0].credits.as_deref(), Some("17.0/50 credits"));
    }

    fn account_quota(
        account: &str,
        adapter: Agent,
        used: &[Reading],
        error: Option<&str>,
    ) -> AccountQuota {
        AccountQuota::with_names(
            roomia_core::instances::AccountQuota {
                adapter,
                quota: Quota {
                    agent: account.into(),
                    windows: used.iter().copied().map(quota_window).collect(),
                    limits: Limits::default(),
                    plan: None,
                    error: error.map(str::to_owned),
                },
                agents: vec![account.into()],
                free_allowance: None,
                providers: Vec::new(),
            },
            &Names::from_pairs([]),
        )
    }

    #[test]
    fn hides_local_accounts_by_name_and_program_and_drops_empty_rows_without_errors() {
        let now = Utc::now();
        for account in [
            account_quota("local", Agent::Codex, &[Reading::Exact(30.0)], None),
            account_quota(
                "private",
                Agent::Local,
                &[Reading::Unknown],
                Some("Could not read quota"),
            ),
            account_quota("empty", Agent::Codex, &[], None),
        ] {
            assert!(QuotaRow::from_account(&account, &now).is_none());
        }
        let mut renamed = account_quota("local", Agent::Codex, &[Reading::Exact(30.0)], None);
        renamed.account = "work".into();
        assert!(QuotaRow::from_account(&renamed, &now).is_none());
    }

    fn local_view(ready: bool, reason: &str) -> LocalView {
        LocalView {
            ready,
            reason: reason.into(),
            busy: false,
            slots_processing: None,
            server_online: false,
            setup: None,
        }
    }

    fn opencode_account(allowance: FreeAllowance) -> AccountQuota {
        let mut account = account_quota(
            "opencode",
            Agent::Opencode,
            &[Reading::Unknown],
            Some("OpenCode free allowance unknown: no sample verified"),
        );
        account.free_allowance = Some(allowance);
        account
    }

    fn availability(row: &QuotaRow) -> (bool, &str) {
        let QuotaStatus::Availability(status) = &row.status else {
            panic!("expected an availability line, got {:?}", row.status);
        };
        (status.available, &status.text)
    }

    #[test]
    fn reset_text_reads_by_distance_in_a_fixed_zone() {
        let zone = chrono::FixedOffset::west_opt(3 * 3600).unwrap();
        let now = zone.with_ymd_and_hms(2026, 12, 2, 9, 0, 0).unwrap();
        let text = |after: TimeDelta| reset_text((now + after).to_utc(), &now);
        assert_eq!(text(TimeDelta::hours(8)), "17:00");
        assert_eq!(text(TimeDelta::days(3)), "Sat 09:00");
        let monthly = text(TimeDelta::days(21));
        assert_eq!(monthly, "Dec 23");
        assert!(!monthly.contains(':'));
    }

    #[test]
    fn opencode_waits_for_a_future_limit_and_ignores_a_past_one() {
        let now = Local.with_ymd_and_hms(2026, 12, 6, 12, 0, 0).unwrap();
        let later = now + TimeDelta::hours(3);
        let other_day = Local.with_ymd_and_hms(2026, 12, 13, 3, 4, 0).unwrap();
        let past = now - TimeDelta::minutes(1);
        let line = |available: bool, text: &str| {
            QuotaStatus::Availability(Availability {
                available,
                text: text.into(),
            })
        };
        for (allowance, expected) in [
            (FreeAllowance::Open, line(true, "Available")),
            (
                FreeAllowance::Until(later.to_utc()),
                line(false, "Not available until 15:00"),
            ),
            (
                FreeAllowance::Until(other_day.to_utc()),
                line(
                    false,
                    &format!("Not available until {}", other_day.format("%a 03:04")),
                ),
            ),
            (FreeAllowance::Until(past.to_utc()), line(true, "Available")),
            // An error only when the cache is unreadable.
            (
                FreeAllowance::Unreadable("cache broken\nmore".into()),
                QuotaStatus::Error("cache broken".into()),
            ),
        ] {
            let account = opencode_account(allowance);
            let row = QuotaRow::from_account(&account, &now).unwrap();
            assert_eq!(row.account, "Zen");
            assert_eq!(row.status, expected);
        }
    }

    #[test]
    fn local_reasons_name_each_failing_condition() {
        assert_eq!(
            local_reasons("servidor=parado tomada=on tampa=open gpu=45°C"),
            Vec::<&str>::new()
        );
        assert_eq!(
            local_reasons("servidor=parado tomada=off tampa=open gpu=0°C"),
            ["on battery"]
        );
        assert_eq!(
            local_reasons("servidor=rodando tomada=on tampa=closed gpu=60°C vram=1 MiB"),
            ["lid closed"]
        );
        assert_eq!(
            local_reasons("servidor=rodando tomada=on tampa=open gpu=87°C"),
            ["too hot"]
        );
        assert_eq!(
            local_reasons("llm-local: agora não (tomada=off tampa=closed gpu=90°C)"),
            ["on battery", "lid closed", "too hot"]
        );
        assert!(local_reasons("local model unavailable: on battery / lid closed / hot").is_empty());
        // Core's own reason and a helper that prints English words.
        assert_eq!(local_reasons("on battery"), ["on battery"]);
        assert_eq!(
            local_reasons("not now: lid closed, too hot."),
            ["lid closed", "too hot"]
        );
        assert_eq!(local_reasons("tomada=off; on battery"), ["on battery"]);
        // One English line and one legacy Portuguese line name the same reasons.
        let english = local_reasons("server=stopped socket=off lid=closed gpu=0°C");
        let portuguese = local_reasons("servidor=parado tomada=off tampa=closed gpu=0°C");
        assert_eq!(english, ["on battery", "lid closed"]);
        assert_eq!(portuguese, ["on battery", "lid closed"]);
        assert_eq!(english, portuguese);
        assert!(local_reasons("no local server found (tried LM Studio on :1234)").is_empty());
    }

    #[test]
    fn local_row_follows_readiness_and_a_stopped_server_does_not_block() {
        let account = account_quota("local", Agent::Local, &[], None);
        let rows = |local: Option<&LocalView>| {
            QuotaRow::from_accounts(std::slice::from_ref(&account), &Utc::now(), local)
        };
        assert!(rows(None).is_empty());
        let ready = local_view(true, "server offline, starts on demand");
        assert_eq!(availability(&rows(Some(&ready))[0]), (true, "Available"));
        for (reason, text) in [
            (
                "servidor=parado tomada=off tampa=open gpu=0°C",
                "Not available: on battery",
            ),
            (
                "servidor=parado tomada=on tampa=closed gpu=0°C",
                "Not available: lid closed",
            ),
            (
                "servidor=rodando tomada=on tampa=open gpu=90°C",
                "Not available: too hot",
            ),
            (
                "local model unavailable: on battery / lid closed / hot",
                "Not available",
            ),
        ] {
            let blocked = local_view(false, reason);
            assert_eq!(availability(&rows(Some(&blocked))[0]), (false, text));
        }
        // The setup check's first failing line comes before the reason's words.
        use roomia_core::adapters::local::{LocalSetup, SetupCheck};
        let check = |ok: bool, line: &str| SetupCheck {
            ok,
            line: line.into(),
        };
        let provider = "OpenCode has no `local` provider; see docs/local-models.md";
        let mut view = local_view(false, provider);
        view.setup = Some(LocalSetup {
            server: check(true, "LM Studio at http://127.0.0.1:1234"),
            opencode: check(false, provider),
            power: check(false, "on battery"),
        });
        assert_eq!(
            availability(&rows(Some(&view))[0]),
            (false, format!("Not available: {provider}").as_str())
        );
    }

    #[test]
    fn availability_rows_sit_alphabetically_with_the_others() {
        let status = |text: &str| {
            QuotaStatus::Availability(Availability {
                available: true,
                text: text.into(),
            })
        };
        let mut rows: Vec<QuotaRow> = ["local", "devin", "cursor", "copilot"]
            .into_iter()
            .map(|account| QuotaRow {
                account_id: account.into(),
                detail: None,
                account: account.into(),
                program: account.into(),
                status: status("Available"),
            })
            .collect();
        rows.extend([
            QuotaRow::from_account(&opencode_account(FreeAllowance::Open), &Utc::now()).unwrap(),
            windows_row("codex", &["5 h"]),
            windows_row("claude2", &["5 h"]),
            windows_row("agy", &["5 h"]),
            windows_row("claude", &["5 h"]),
        ]);
        let error = QuotaStatus::Error("No login".into());
        let with_error = vec![
            QuotaRow {
                account_id: "codex".into(),
                detail: None,
                account: "codex".into(),
                program: "codex".into(),
                status: error.clone(),
            },
            windows_row("claude2", &["5 h"]),
            windows_row("agy", &["5 h Claude", "5 h Gemini"]),
            windows_row("claude", &["5 h"]),
        ];
        // Rows, program names, some programs' boxes, and one program's first block.
        for (rows, expected, boxed, (program, title, status)) in [
            (
                rows,
                vec![
                    "agy", "claude", "codex", "copilot", "cursor", "devin", "local", "opencode",
                ],
                vec![(7, true)],
                (7, "Zen", None),
            ),
            // Errors stay in their account.
            (
                with_error,
                vec!["agy", "claude", "codex"],
                vec![(0, true), (1, true), (2, false)],
                (2, "codex", Some(error)),
            ),
        ] {
            let tree = group_quotas(&rows);
            let names: Vec<_> = tree.iter().map(|p| p.name.as_str()).collect();
            assert_eq!(names, expected);
            for (index, is_boxed) in boxed {
                assert_eq!(tree[index].boxed, is_boxed, "{}", tree[index].name);
            }
            let block = &tree[program].blocks[0];
            assert_eq!(block.title, title);
            if let Some(status) = status {
                assert_eq!(block.status, status);
            }
        }
    }

    #[test]
    fn opencode_keeps_each_accounts_providers_together() {
        let now = Utc::now();
        let zen = QuotaRow::from_account(&opencode_account(FreeAllowance::Open), &now).unwrap();
        let mut second = zen.clone();
        second.account_id = "opencode2".into();
        let groups = group_quotas(&[zen, second]);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].blocks[0].account_id, "opencode");
        assert_eq!(groups[1].blocks[0].account_id, "opencode2");
    }

    #[test]
    fn opencode_groups_zen_first_and_providers_by_name() {
        let now = Utc.with_ymd_and_hms(2026, 12, 13, 12, 0, 0).unwrap();
        let rows = [
            QuotaRow::provider(
                "groq",
                ProviderClass::FreeTier,
                &ProviderState::Available,
                4_200_000,
                false,
                &now,
            ),
            QuotaRow::provider(
                "cloudflare-workers-ai",
                ProviderClass::FreeTier,
                &ProviderState::Until(now + TimeDelta::hours(2)),
                0,
                false,
                &now,
            ),
            QuotaRow::from_account(&opencode_account(FreeAllowance::Open), &now).unwrap(),
            QuotaRow::provider(
                "google",
                ProviderClass::FreeTier,
                &ProviderState::Unavailable,
                0,
                false,
                &now,
            ),
        ];
        let programs = group_quotas(&rows);
        assert_eq!(programs.len(), 1);
        let program = &programs[0];
        assert_eq!(capitalize(&program.name), "Opencode");
        assert!(program.boxed);
        let blocks: Vec<_> = program
            .blocks
            .iter()
            .map(|block| {
                let QuotaStatus::Availability(status) = &block.status else {
                    panic!("expected OpenCode availability");
                };
                (block.title.as_str(), status.available, status.text.as_str())
            })
            .collect();
        assert_eq!(
            blocks,
            [
                ("Zen", true, "Available"),
                ("Cloudflare AI · Free", false, "Not available until 14:00"),
                ("Google · Free", false, "Not available"),
                ("Groq · Free", true, "Available · 4.2M tokens today"),
            ]
        );
    }

    #[test]
    fn a_provider_row_says_the_last_try_failed() {
        let now = Utc::now();
        let row = QuotaRow::provider(
            "groq",
            ProviderClass::FreeTier,
            &ProviderState::Available,
            0,
            true,
            &now,
        );
        assert_eq!(
            availability(&row),
            (true, "Last try failed · 0 tokens today")
        );
    }

    #[test]
    fn puts_readable_accounts_first_and_preserves_order_within_each_group() {
        let accounts = [
            account_quota(
                "unknown",
                Agent::Claude,
                &[Reading::Unknown, Reading::Unknown],
                None,
            ),
            account_quota(
                "zeta",
                Agent::Claude,
                &[Reading::Unknown, Reading::Exact(20.0)],
                None,
            ),
            account_quota(
                "error",
                Agent::Codex,
                &[Reading::Unknown],
                Some("Unavailable"),
            ),
            account_quota(
                "alpha",
                Agent::Agy,
                &[Reading::Limited],
                Some("Quota exhausted"),
            ),
            account_quota("empty-error", Agent::Codex, &[], Some("Unavailable")),
            account_quota("empty", Agent::Codex, &[], None),
        ];
        let rows = QuotaRow::from_accounts(&accounts, &Utc::now(), None);
        let names: Vec<_> = rows.iter().map(|row| row.account.as_str()).collect();
        assert_eq!(names, ["zeta", "alpha", "unknown", "error", "empty-error"]);
    }

    #[test]
    fn quota_age_counts_from_the_newest_reading() {
        let now = Utc::now();
        let mut account = monthly_account();
        assert_eq!(newest_quota_age(std::slice::from_ref(&account), now), None);
        let mut older = quota_window(Reading::Exact(10.0));
        older.read_at = Some(now - TimeDelta::seconds(500));
        let mut newer = quota_window(Reading::Exact(20.0));
        newer.read_at = Some(now - TimeDelta::seconds(90));
        account.quota.windows = vec![older, newer];
        assert_eq!(newest_quota_age(&[account], now), Some(90));
    }

    #[test]
    fn account_quota_without_readable_windows_shows_the_first_error_line() {
        for used in [&[][..], &[Reading::Unknown][..]] {
            let account = account_quota(
                "work",
                Agent::Copilot,
                used,
                Some("\n  Quota cache unavailable\nMore details"),
            );
            let row = QuotaRow::from_account(&account, &Utc::now()).unwrap();
            assert_eq!(
                row.status,
                QuotaStatus::Error("Quota cache unavailable".into())
            );
        }
    }

    #[test]
    fn gemini_limited_windows_take_priority_over_an_error() {
        let account = account_quota(
            "agy",
            Agent::Agy,
            &[Reading::Limited, Reading::Unknown],
            Some("Quota exhausted"),
        );
        let row = QuotaRow::from_account(&account, &Utc::now()).unwrap();
        let QuotaStatus::Windows(windows) = row.status else {
            panic!("expected Gemini's quota windows");
        };
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].used_percent, Some(100.0));
        assert_eq!(windows[0].label, "100%");
        assert_eq!(windows[0].level, QuotaLevel::AtCap);
    }

    fn named_window(name: &str, percent: f32) -> QuotaWindow {
        let mut window =
            QuotaWindow::from_window(&quota_window(Reading::Exact(percent)), None, &Utc::now());
        window.name = name.into();
        window
    }

    fn windows_row(account: &str, names: &[&str]) -> QuotaRow {
        QuotaRow {
            account_id: account.into(),
            detail: None,
            account: account.into(),
            program: program_of(account).to_owned(),
            status: QuotaStatus::Windows(
                names.iter().map(|name| named_window(name, 10.0)).collect(),
            ),
        }
    }

    #[test]
    fn a_renamed_account_stays_in_its_program() {
        // `[names]` shows `claude2` as `work`; the row still groups under claude.
        let mut renamed = windows_row("claude2", &["5 h"]);
        renamed.account = "work".into();
        let tree = group_quotas(&[windows_row("claude", &["5 h"]), renamed]);
        assert_eq!(tree.len(), 1);
        assert_eq!(tree[0].name, "claude");
        let titles: Vec<_> = tree[0].blocks.iter().map(|b| b.title.as_str()).collect();
        assert_eq!(titles, ["claude", "work"]);
        // And the row built from an account takes the program from the real agent name.
        let row = QuotaRow::from_account(&monthly_account(), &Utc::now()).unwrap();
        assert_eq!(
            (row.account.as_str(), row.program.as_str()),
            ("work", "copilot")
        );
    }

    fn block_shape(program: &QuotaProgram) -> Vec<(&str, Vec<&str>)> {
        program
            .blocks
            .iter()
            .map(|block| {
                let QuotaStatus::Windows(windows) = &block.status else {
                    return (block.title.as_str(), Vec::new());
                };
                (
                    block.title.as_str(),
                    windows.iter().map(|w| w.name.as_str()).collect(),
                )
            })
            .collect()
    }

    #[test]
    fn several_accounts_of_one_program_share_a_program_block() {
        let both = ["5 h", "Weekly"];
        let unchanged = ["5 h", "Weekly", "Month", "Usage", "Free", "Weekly  "];
        // Rows, the one program's name, whether it is boxed, and its blocks.
        for (rows, name, boxed, shape) in [
            (
                vec![windows_row("codex", &both)],
                "codex",
                false,
                vec![("codex", both.to_vec())],
            ),
            (
                vec![
                    windows_row("claude3", &both),
                    windows_row("claude", &both),
                    windows_row("claude2", &both),
                ],
                "claude",
                true,
                vec![
                    ("claude", both.to_vec()),
                    ("claude2", both.to_vec()),
                    ("claude3", both.to_vec()),
                ],
            ),
            // Families become blocks with short window names, keeping the account name.
            (
                vec![windows_row(
                    "agy",
                    &["5 h Gemini", "Weekly Gemini", "5 h Claude", "Weekly Claude"],
                )],
                "agy",
                true,
                vec![
                    ("agy · Claude", both.to_vec()),
                    ("agy · Gemini", both.to_vec()),
                ],
            ),
            // Names without a family suffix are unchanged.
            (
                vec![windows_row("copilot", &unchanged)],
                "copilot",
                false,
                vec![("copilot", unchanged.to_vec())],
            ),
            // With other accounts, pooled titles use the same `account · pool` form.
            (
                vec![
                    windows_row("agy2", &["5 h Claude", "5 h Gemini"]),
                    windows_row("agy", &["5 h"]),
                ],
                "agy",
                true,
                vec![
                    ("agy", vec!["5 h"]),
                    ("agy2 · Claude", vec!["5 h"]),
                    ("agy2 · Gemini", vec!["5 h"]),
                ],
            ),
        ] {
            let tree = group_quotas(&rows);
            assert_eq!(tree.len(), 1, "{name}");
            assert_eq!(tree[0].name, name);
            assert_eq!(tree[0].boxed, boxed, "{name}");
            assert_eq!(block_shape(&tree[0]), shape);
        }
        assert_eq!(split_family("5 h Gemini"), ("5 h", Some("Gemini")));
        assert_eq!(split_family("Premium requests"), ("Premium requests", None));
    }

    #[test]
    fn standalone_agy_pools_keep_provider_account_and_pool_distinct_from_native_claude() {
        let rows = [
            windows_row("claude", &["5 h", "Weekly"]),
            windows_row("claude2", &["5 h", "Weekly"]),
            windows_row(
                "agy",
                &["5 h Gemini", "Weekly Gemini", "5 h Claude", "Weekly Claude"],
            ),
        ];
        let tree = group_quotas(&rows);
        let identities: Vec<_> = tree
            .iter()
            .flat_map(|program| &program.blocks)
            .map(|block| {
                (
                    block.provider.as_str(),
                    block.account.as_str(),
                    block.pool.as_deref(),
                    block.title.as_str(),
                )
            })
            .collect();
        assert_eq!(
            identities,
            [
                ("agy", "agy", Some("Claude"), "agy · Claude"),
                ("agy", "agy", Some("Gemini"), "agy · Gemini"),
                ("claude", "claude", None, "claude"),
                ("claude", "claude2", None, "claude2"),
            ]
        );

        // Even a single-pool agy reading or a renamed agy account keeps provider, account and pool.
        let mut renamed = windows_row("agy", &["5 h Gemini", "Weekly Gemini"]);
        renamed.account = "work".into();
        let single_pool = group_quotas(&[renamed]);
        assert_eq!(single_pool.len(), 1);
        assert_eq!(single_pool[0].blocks.len(), 1);
        let block = &single_pool[0].blocks[0];
        assert_eq!(
            (
                block.provider.as_str(),
                block.account.as_str(),
                block.pool.as_deref(),
                block.title.as_str(),
            ),
            ("agy", "work", Some("Gemini"), "work · Gemini")
        );
    }
}
