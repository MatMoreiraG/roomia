//! Call approval requests (#94). A leader's call that needs the user's yes, such as one that
//! takes an account past its quota ask level, files a request under `call-approvals/` in the
//! room and waits up to [`WAIT`] for the answer. The app lists the pending requests of every room
//! and writes the user's answer into the same file; `roomia approvals` does the same from the
//! user's own terminal (#348) and refuses a called job or a leader session ([`ensure_user`]). No
//! flag of the call answers it. With no answer the request expires; what that means is the card
//! kind's `approvals.*` setting in settings.json ([`crate::settings::ApprovalTimeout`]), `deny` for the
//! quota ask and role cards and `allow` for the model, effort and caps cards (the effort and
//! caps cards follow `approvals.call_default`). The conversation card (#249) denies by default,
//! like the quota ask and role cards. The cap is never asked about; it stays a hard stop
//! checked before any request is filed.
//!
//! One JSON file per request. Its state moves once, from pending to approved, denied or expired,
//! under the folder lock, so an answer and the expiry cannot both win. A pending request past its
//! deadline reads as expired even when nobody wrote that, so a request left by a call that crashed
//! is harmless: no one waits on it, the app no longer shows it and a late answer does not land.
//!
//! `kind` says what is asked: a call past the quota ask level, or a call that asks for a role
//! above the agent's highest one (#98), a call that asks for an effort above the account's
//! default effort, a call that asks for a timeout above the role's default time limit (#218), or
//! a call that overrides `call_defaults`, or a follow-up turn past a conversation's round-trip
//! limit (#249). All use the same files, dialog and wait. A kind written
//! by a newer roomia reads as [`Kind::Other`], so an older app still shows and answers it.

use roomia_platform::fs::FileLock as _;
use std::{
    fs, io,
    path::{Path, PathBuf},
    thread,
    time::Duration,
};

use anyhow::{Context, Result};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

use crate::{
    instances::LEADER_VAR,
    leaders::{RUN_VAR, new_run_id},
    names::Names,
    room::atomic_write,
    settings::ApprovalTimeout,
    state::UnlockOnDrop,
};

/// The folder under the room that holds the requests.
pub const DIR: &str = "call-approvals";
/// How long a call waits for the answer. Fixed on purpose: it is not a setting.
pub const WAIT: TimeDelta = TimeDelta::seconds(60);
const POLL: Duration = Duration::from_millis(500);
/// Requests filed longer ago than this are removed when a new one is filed.
const KEEP: TimeDelta = TimeDelta::days(1);
const TASK_CHARS: usize = 200;

/// What the user is asked to approve.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    /// The call takes an account past its quota ask level.
    QuotaAsk,
    /// The call asks for a role above the agent's highest role.
    Role,
    /// The call asks for an effort above the account's default effort in `call_defaults`.
    /// The no-answer outcome is the `approvals.call_default` setting (`allow` by default), the
    /// same as for the model card; explicit deny cancels the call.
    Effort,
    /// The call asks for a timeout above the role's default time limit (`caps_reason`).
    /// The no-answer outcome is the `approvals.call_default` setting (`allow` by default), the
    /// same as for the model and effort cards; explicit deny cancels the call.
    Caps,
    /// The call overrides the account's default model or effort (`call_defaults`).
    /// The no-answer outcome is the `approvals.call_default` setting (`allow` by default);
    /// explicit deny cancels the call.
    CallDefault,
    /// A follow-up turn of a conversation past its round-trip limit, with
    /// `conversation_on_limit = "ask"` (#249). The no-answer outcome is the `approvals.conversation`
    /// setting (`deny` by default); an explicit deny refuses the turn and the conversation stays open.
    ConversationLimit,
    /// A kind this build does not know, written by a newer roomia.
    #[serde(other)]
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Pending,
    Approved,
    Denied,
    Expired,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Approve,
    Deny,
}

/// What a call files: who it would launch and why it needs the user's yes.
#[derive(Clone, Debug)]
pub struct New<'a> {
    pub kind: Kind,
    /// The agent the call launches (an instance such as `claude2`).
    pub agent: &'a str,
    /// The account the call uses.
    pub account: &'a str,
    /// Why it is asked, such as `reached: 5 h 72% (ask 70, cap 85)`.
    pub detail: String,
    /// The usage that triggered the request, when the kind has one.
    pub percent: Option<f32>,
    /// The role the call asks for, for [`Kind::Role`].
    pub role: Option<&'a str>,
    /// Why the leader needs this override, for [`Kind::CallDefault`], [`Kind::Effort`],
    /// [`Kind::Caps`], [`Kind::Role`] and [`Kind::ConversationLimit`].
    pub reason: Option<&'a str>,
    pub task: &'a str,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub id: String,
    pub kind: Kind,
    pub agent: String,
    pub account: String,
    pub detail: String,
    #[serde(default)]
    pub percent: Option<f32>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::roles::deserialize_name"
    )]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The task's first line, shortened.
    #[serde(default)]
    pub task: String,
    pub created: DateTime<Utc>,
    pub expires: DateTime<Utc>,
    pub state: State,
    /// Who answered (`app` or `cli`), when someone did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_at: Option<DateTime<Utc>>,
}

impl Request {
    fn new(new: New, now: DateTime<Utc>, wait: TimeDelta) -> Self {
        Self {
            id: new_run_id(),
            kind: new.kind,
            agent: new.agent.to_owned(),
            account: new.account.to_owned(),
            detail: if new.kind == Kind::Role {
                role_detail(&new.detail).into_owned()
            } else {
                new.detail
            },
            percent: new.percent,
            role: new.role.map(crate::roles::current_name).map(str::to_owned),
            reason: new.reason.map(str::to_owned),
            task: first_line(new.task),
            created: now,
            expires: now + wait,
            state: State::Pending,
            answered_by: None,
            answered_at: None,
        }
    }

    fn from_bytes(data: &[u8]) -> serde_json::Result<Self> {
        let mut request: Self = serde_json::from_slice(data)?;
        if request.kind == Kind::Role
            && let std::borrow::Cow::Owned(detail) = role_detail(&request.detail)
        {
            request.detail = detail;
        }
        Ok(request)
    }

    /// The state as of `now`: a pending request past its deadline is expired.
    pub fn state_at(&self, now: DateTime<Utc>) -> State {
        if self.state == State::Pending && now >= self.expires {
            State::Expired
        } else {
            self.state
        }
    }

    /// Records the user's answer. It lands only on a request still pending at `now`; any other
    /// request keeps (or, past its deadline, takes) its final state. Returns the state after.
    pub fn answer(&mut self, answer: Answer, by: &str, now: DateTime<Utc>) -> State {
        if self.state_at(now) == State::Pending {
            self.state = match answer {
                Answer::Approve => State::Approved,
                Answer::Deny => State::Denied,
            };
            self.answered_by = Some(by.to_owned());
            self.answered_at = Some(now);
        } else {
            self.state = self.state_at(now);
        }
        self.state
    }

    /// The waiting call gives up: a request still pending becomes expired. Returns the state after.
    pub fn expire(&mut self) -> State {
        if self.state == State::Pending {
            self.state = State::Expired;
        }
        self.state
    }

    /// Seconds left to answer, zero once the deadline passed.
    pub fn seconds_left(&self, now: DateTime<Utc>) -> i64 {
        (self.expires - now).num_seconds().max(0)
    }

    /// What the user is asked, in the words of the app's card, with accounts shown by `names`.
    pub fn question(&self, names: &Names) -> String {
        let account = names.show(&self.account);
        let role = self.role.as_deref().unwrap_or("unknown");
        let why = match (self.kind, self.percent) {
            (Kind::QuotaAsk, Some(percent)) => {
                format!("This uses account {account} at {percent:.0}%, past its quota ask level.")
            }
            (Kind::QuotaAsk, None) => {
                format!("This uses account {account} past its quota ask level.")
            }
            (Kind::Role, _) => {
                format!("It asks for the {role} role, above this agent's highest role.")
            }
            (Kind::Effort, _) => {
                format!("This asks for an effort above account {account}'s default effort.")
            }
            (Kind::Caps, _) => {
                format!("This asks for a time limit above the {role} role's default.")
            }
            (Kind::CallDefault, _) => {
                format!("This overrides account {account}'s default model or effort.")
            }
            (Kind::ConversationLimit, _) => {
                "This sends another turn past the round-trip limit of an open conversation."
                    .to_owned()
            }
            (Kind::Other, _) => format!("This uses account {account}."),
        };
        format!(
            "The leader wants to launch agent {}. {why}",
            names.show(&self.agent)
        )
    }
}

/// Refuses to answer a request from a called job or a leader session, which carry one of these
/// variables. `present` says whether a variable is set. A caller can unset its own variables, so
/// `roomia approvals` also checks the terminal and its ancestry
/// ([`crate::platform::user_terminal`]).
pub fn ensure_user(present: impl Fn(&str) -> bool) -> Result<()> {
    for key in [LEADER_VAR, RUN_VAR, "ROOMIA_ROLE", "ROOMIA_JOB"] {
        anyhow::ensure!(
            !present(key),
            "Only the user can answer an approval request. {key} is set, so this command runs \
             inside a called job or a leader session."
        );
    }
    Ok(())
}

/// A call the user did not approve. The text says whether the user denied it or nobody answered,
/// and tells the leader not to repeat the same call.
#[derive(Debug)]
pub struct Refused(pub String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// The refusal for a request that ended in `state`, or `None` when it was approved. `timeout` is
/// the card kind's `approvals.*` setting: with [`ApprovalTimeout::Allow`] an expired (or still
/// pending) request counts as approved; with `Deny` it is refused like an explicit denial.
pub fn refusal(request: &Request, state: State, timeout: ApprovalTimeout) -> Option<Refused> {
    if state == State::Approved
        || (timeout == ApprovalTimeout::Allow && matches!(state, State::Expired | State::Pending))
    {
        return None;
    }
    let outcome = match state {
        State::Approved => return None,
        State::Denied => "the user DENIED it".to_owned(),
        State::Expired | State::Pending => format!(
            "NOBODY ANSWERED the approval request within {} s (the user answers in the Roomia app \
             or with `roomia approvals` in their own terminal), so it counts as denied",
            WAIT.num_seconds()
        ),
    };
    let (why, instead) = match request.kind {
        Kind::QuotaAsk => (
            format!(
                "it would use account {} past its quota ask level ({})",
                request.account, request.detail
            ),
            "Choose another agent or account.",
        ),
        // Roomia never picks another role or agent by itself: the leader decides.
        Kind::Role => (
            format!(
                "it asked for role {} ({})",
                request.role.as_deref().unwrap_or("unknown"),
                role_detail(&request.detail)
            ),
            "Choose a role within the agent's highest role, or another agent.",
        ),
        Kind::Effort => (
            format!(
                "it asked for an effort above account {}'s default ({})",
                request.account, request.detail
            ),
            "Call again with the account's default effort, or choose another account.",
        ),
        Kind::Caps => (
            format!(
                "it asked for a time limit above the role's default ({})",
                request.detail
            ),
            "Call again within the role's time limit, or choose a role with a higher limit.",
        ),
        Kind::CallDefault => (
            format!(
                "it overrode account {}'s call_defaults ({})",
                request.account, request.detail
            ),
            "Call again with the account's default model and effort, or choose another account.",
        ),
        Kind::ConversationLimit => (
            format!(
                "it sends a follow-up turn past its conversation's round-trip limit ({})",
                request.detail
            ),
            "Start a new conversation, or send the turn to another job; the conversation stays open at its limit.",
        ),
        Kind::Other => (request.detail.clone(), "Choose another agent or account."),
    };
    Some(Refused(format!(
        "Call to {} refused and not started: {outcome}; {why}. Do not repeat the same call. \
         {instead}",
        request.agent
    )))
}

fn role_detail(detail: &str) -> std::borrow::Cow<'_, str> {
    // The highest role in an existing request is the final word of this generated message.
    if let Some((prefix, name)) = detail.rsplit_once("highest role, ") {
        let canonical = crate::roles::current_name(name);
        if canonical != name {
            return format!("{prefix}highest role, {canonical}").into();
        }
    }
    detail.into()
}

/// The refusal for a job at the quota ask level that no one waits on (backlog, scheduled or
/// queued work), where filing a request would only hold the job for nothing.
pub fn unattended(agent: &str, detail: &str) -> String {
    format!(
        "{agent}: quota ask level {detail}. Not started: approval is asked in the Roomia app only \
         while a leader's call waits for it, and no call is waiting on this job (backlog, \
         scheduled or queued work, or the account passed its ask level after the call was \
         accepted)."
    )
}

fn dir(room: &Path) -> PathBuf {
    room.join(DIR)
}

fn path(room: &Path, id: &str) -> Result<PathBuf> {
    anyhow::ensure!(
        id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "invalid approval request id {id:?}"
    );
    Ok(dir(room).join(format!("{id}.json")))
}

fn lock(room: &Path) -> Result<UnlockOnDrop> {
    let dir = dir(room);
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let file = roomia_platform::fs::open_dir_lock(&dir)
        .with_context(|| format!("opening {}", dir.display()))?;
    file.lock_file()?;
    Ok(UnlockOnDrop(file))
}

fn write(room: &Path, request: &Request) -> Result<()> {
    atomic_write(
        &path(room, &request.id)?,
        &serde_json::to_vec_pretty(request)?,
    )
}

/// Files a pending request and returns it. Old requests are removed first.
pub fn file(room: &Path, new: New) -> Result<Request> {
    file_with_wait(room, new, WAIT)
}

/// Files a pending request with an explicit wait window (used by tests for short timeouts).
pub fn file_with_wait(room: &Path, new: New, wait: TimeDelta) -> Result<Request> {
    let _lock = lock(room)?;
    let now = Utc::now();
    prune(room, now);
    let request = Request::new(new, now, wait);
    write(room, &request)?;
    Ok(request)
}

/// One request, or `None` when its file is gone.
pub fn read(room: &Path, id: &str) -> Result<Option<Request>> {
    let path = path(room, id)?;
    match fs::read(&path) {
        Ok(data) => Request::from_bytes(&data)
            .map(Some)
            .with_context(|| format!("reading {}", path.display())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

fn all(room: &Path) -> Vec<Request> {
    let Ok(entries) = fs::read_dir(dir(room)) else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .filter_map(|path| Request::from_bytes(&fs::read(path).ok()?).ok())
        .collect()
}

/// The requests still waiting for an answer at `now`, oldest first. Unreadable files are
/// skipped. Reads only; the app calls this every second.
pub fn pending(room: &Path, now: DateTime<Utc>) -> Vec<Request> {
    let mut found: Vec<_> = all(room)
        .into_iter()
        .filter(|request| request.state_at(now) == State::Pending)
        .collect();
    found.sort_by_key(|request| request.created);
    found
}

fn prune(room: &Path, now: DateTime<Utc>) {
    for request in all(room) {
        if now - request.created > KEEP
            && let Ok(path) = path(room, &request.id)
        {
            let _ = fs::remove_file(path);
        }
    }
}

fn update(room: &Path, id: &str, change: impl FnOnce(&mut Request) -> State) -> Result<State> {
    let _lock = lock(room)?;
    let mut request = read(room, id)?.context("unknown approval request")?;
    let before = request.clone();
    let state = change(&mut request);
    if request != before {
        write(room, &request)?;
    }
    Ok(state)
}

/// Writes the user's answer (`by` is who answered, `app` or `cli`). Returns the request's state
/// after it: an answer to a request already answered or expired changes nothing.
pub fn answer(room: &Path, id: &str, answer: Answer, by: &str) -> Result<State> {
    update(room, id, |request| request.answer(answer, by, Utc::now()))
}

/// Waits for the answer to a request filed by [`file`], up to its deadline. A request nobody
/// answered by then is marked expired; a file that vanished counts as no answer.
pub fn wait(room: &Path, request: &Request) -> Result<State> {
    wait_until(room, &request.id, request.expires, POLL)
}

fn wait_until(room: &Path, id: &str, deadline: DateTime<Utc>, poll: Duration) -> Result<State> {
    loop {
        let now = Utc::now();
        if now >= deadline {
            return match read(room, id)? {
                Some(_) => update(room, id, Request::expire),
                None => Ok(State::Expired),
            };
        }
        match read(room, id)? {
            None => return Ok(State::Expired),
            Some(request) if request.state != State::Pending => return Ok(request.state),
            Some(_) => {}
        }
        let left = (deadline - now).to_std().unwrap_or_default();
        thread::sleep(poll.min(left));
    }
}

fn first_line(task: &str) -> String {
    let line = task
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    if line.chars().count() <= TASK_CHARS {
        return line.to_owned();
    }
    let mut short: String = line.chars().take(TASK_CHARS - 1).collect();
    short.push('…');
    short
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new() -> New<'static> {
        New {
            kind: Kind::QuotaAsk,
            agent: "claude2",
            account: "claude2",
            detail: "reached: 5 h 72% (ask 70, cap 85)".into(),
            percent: Some(72.0),
            role: None,
            reason: None,
            task: "Fix the parser\nmore lines",
        }
    }

    fn role_request() -> New<'static> {
        New {
            kind: Kind::Role,
            agent: "opencode",
            account: "opencode",
            detail: "above opencode's highest role, junior".into(),
            percent: None,
            role: Some("senior"),
            reason: None,
            task: "Run the tests",
        }
    }

    fn call_default_request() -> New<'static> {
        New {
            kind: Kind::CallDefault,
            agent: "claude2",
            account: "claude2",
            detail: "model opus (default sonnet)".into(),
            percent: None,
            role: None,
            reason: Some("Needs deeper architectural reasoning."),
            task: "Review the concurrency design",
        }
    }

    fn caps_request() -> New<'static> {
        New {
            kind: Kind::Caps,
            agent: "codex",
            account: "codex",
            detail: "timeout 20m (intern limit 15m)".into(),
            percent: None,
            role: Some("intern"),
            reason: Some("The file is large and needs extra read time."),
            task: "Inspect the state machine",
        }
    }

    fn conversation_request() -> New<'static> {
        New {
            kind: Kind::ConversationLimit,
            agent: "codex",
            account: "codex",
            detail: "turn 2, limit 1 round trips".into(),
            percent: None,
            role: None,
            reason: Some("The review needs one more round trip."),
            task: "Check the second file",
        }
    }

    #[test]
    fn a_called_job_or_a_leader_session_cannot_answer() {
        for marker in [
            "ROOMIA_LEADER",
            "ROOMIA_LEADER_RUN",
            "ROOMIA_ROLE",
            "ROOMIA_JOB",
        ] {
            let error = ensure_user(|key| key == marker).unwrap_err().to_string();
            assert!(error.contains("Only the user"), "{error}");
            assert!(error.contains(marker), "{error}");
        }
        assert!(ensure_user(|_| false).is_ok());
    }

    #[test]
    fn the_question_says_what_each_kind_asks() {
        let names = Names::from_pairs([("claude2", "work")]);
        let question = |new: New| Request::new(new, Utc::now(), WAIT).question(&names);
        assert_eq!(
            question(new()),
            "The leader wants to launch agent work. This uses account work at 72%, past its \
             quota ask level."
        );
        for (request, part) in [
            (role_request(), "the senior role"),
            (caps_request(), "above the intern role's default"),
            (call_default_request(), "account work's default model"),
            (conversation_request(), "round-trip limit"),
        ] {
            let text = question(request);
            assert!(text.contains(part), "{text}");
        }
    }

    #[test]
    fn a_conversation_limit_refusal_names_the_limit_and_follows_its_own_setting() -> Result<()> {
        let request = Request::new(conversation_request(), Utc::now(), WAIT);
        let value = serde_json::to_value(&request)?;
        assert_eq!(value["kind"], "conversation-limit");
        let read: Request = serde_json::from_value(value)?;
        assert_eq!(read.kind, Kind::ConversationLimit);
        assert!(refusal(&request, State::Expired, ApprovalTimeout::Allow).is_none());
        let denied = refusal(&request, State::Denied, ApprovalTimeout::Allow)
            .unwrap()
            .to_string();
        assert!(denied.contains("DENIED"), "{denied}");
        assert!(denied.contains("round-trip limit"), "{denied}");
        assert!(denied.contains("limit 1 round trips"), "{denied}");
        assert!(denied.contains("Do not repeat the same call"), "{denied}");
        let silent = refusal(&request, State::Expired, ApprovalTimeout::Deny)
            .unwrap()
            .to_string();
        assert!(silent.contains("NOBODY ANSWERED"), "{silent}");
        Ok(())
    }

    #[test]
    fn a_caps_request_says_the_role_limit_and_follows_call_default_timeout() -> Result<()> {
        let request = Request::new(caps_request(), Utc::now(), WAIT);
        let value = serde_json::to_value(&request)?;
        assert_eq!(value["kind"], "caps");
        assert_eq!(value["role"], "intern");
        let read: Request = serde_json::from_value(value)?;
        assert_eq!(read.kind, Kind::Caps);
        assert!(refusal(&request, State::Expired, ApprovalTimeout::Allow).is_none());
        let silent = refusal(&request, State::Expired, ApprovalTimeout::Deny)
            .unwrap()
            .to_string();
        assert!(silent.contains("NOBODY ANSWERED"), "{silent}");
        let denied = refusal(&request, State::Denied, ApprovalTimeout::Allow)
            .unwrap()
            .to_string();
        assert!(denied.contains("DENIED"), "{denied}");
        assert!(
            denied.contains("time limit above the role's default"),
            "{denied}"
        );
        assert!(
            denied.contains("timeout 20m (intern limit 15m)"),
            "{denied}"
        );
        assert!(denied.contains("Do not repeat the same call"), "{denied}");
        Ok(())
    }

    #[test]
    fn a_call_default_request_auto_approves_on_timeout_and_refuses_on_deny() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let request = file_with_wait(room, call_default_request(), TimeDelta::milliseconds(80))?;
        let value = serde_json::to_value(&request)?;
        assert_eq!(value["kind"], "call-default");
        assert_eq!(value["reason"], "Needs deeper architectural reasoning.");
        let state = wait(room, &request)?;
        assert_eq!(state, State::Expired);
        assert!(refusal(&request, state, ApprovalTimeout::Allow).is_none());
        assert!(refusal(&request, State::Approved, ApprovalTimeout::Allow).is_none());
        // The same expiry refuses when the card's setting is `deny`.
        let denied_timeout = refusal(&request, state, ApprovalTimeout::Deny)
            .unwrap()
            .to_string();
        assert!(
            denied_timeout.contains("NOBODY ANSWERED"),
            "{denied_timeout}"
        );
        let denied = refusal(&request, State::Denied, ApprovalTimeout::Allow)
            .unwrap()
            .to_string();
        assert!(denied.contains("DENIED"), "{denied}");
        assert!(denied.contains("model opus (default sonnet)"), "{denied}");
        assert!(denied.contains("claude2"), "{denied}");
        Ok(())
    }

    #[test]
    fn a_role_request_says_which_role_and_never_suggests_one_by_itself() -> Result<()> {
        let request = Request::new(role_request(), Utc::now(), WAIT);
        let value = serde_json::to_value(&request)?;
        assert_eq!(value["kind"], "role");
        assert_eq!(value["role"], "senior");
        let read: Request = serde_json::from_value(value)?;
        assert_eq!(read.kind, Kind::Role);
        let denied = refusal(&request, State::Denied, ApprovalTimeout::Deny)
            .unwrap()
            .to_string();
        assert!(denied.contains("DENIED"), "{denied}");
        assert!(denied.contains("role senior"), "{denied}");
        assert!(denied.contains("Do not repeat the same call"), "{denied}");
        let silent = refusal(&request, State::Expired, ApprovalTimeout::Deny)
            .unwrap()
            .to_string();
        assert!(silent.contains("NOBODY ANSWERED"), "{silent}");
        // An explicit denial refuses even when the setting would allow an unanswered card.
        assert!(refusal(&request, State::Denied, ApprovalTimeout::Allow).is_some());
        // A quota request leaves the role out of the file.
        let quota = serde_json::to_value(Request::new(new(), Utc::now(), WAIT))?;
        assert!(quota.get("role").is_none());
        Ok(())
    }

    fn time(text: &str) -> DateTime<Utc> {
        text.parse().unwrap()
    }

    #[test]
    fn a_pending_request_moves_once_to_approved_denied_or_expired() {
        let now = time("2026-12-06T12:00:00Z");
        let request = Request::new(new(), now, WAIT);
        assert_eq!(request.state, State::Pending);
        assert_eq!(request.expires - request.created, WAIT);
        assert_eq!(request.task, "Fix the parser");

        let mut approved = request.clone();
        assert_eq!(
            approved.answer(Answer::Approve, "app", now),
            State::Approved
        );
        assert_eq!(approved.answered_by.as_deref(), Some("app"));
        // A later answer or the expiry does not undo it.
        assert_eq!(approved.answer(Answer::Deny, "app", now), State::Approved);
        assert_eq!(approved.expire(), State::Approved);

        let mut denied = request.clone();
        assert_eq!(denied.answer(Answer::Deny, "app", now), State::Denied);
        assert_eq!(denied.answer(Answer::Approve, "app", now), State::Denied);

        let mut expired = request.clone();
        assert_eq!(expired.expire(), State::Expired);
        assert_eq!(expired.answer(Answer::Approve, "app", now), State::Expired);
        assert_eq!(expired.answered_by, None);
    }

    #[test]
    fn a_request_past_its_deadline_reads_as_expired_and_takes_no_answer() {
        let now = time("2026-12-06T12:00:00Z");
        let mut request = Request::new(new(), now, WAIT);
        assert_eq!(
            request.state_at(now + TimeDelta::seconds(59)),
            State::Pending
        );
        assert_eq!(request.seconds_left(now + TimeDelta::seconds(59)), 1);
        let late = now + WAIT;
        assert_eq!(request.state_at(late), State::Expired);
        assert_eq!(request.seconds_left(late + WAIT), 0);
        assert_eq!(request.answer(Answer::Approve, "app", late), State::Expired);
        assert_eq!(request.state, State::Expired);
    }

    #[test]
    fn the_refusal_says_whether_the_user_denied_or_nobody_answered() {
        let request = Request::new(new(), Utc::now(), WAIT);
        assert!(refusal(&request, State::Approved, ApprovalTimeout::Deny).is_none());
        let denied = refusal(&request, State::Denied, ApprovalTimeout::Deny)
            .unwrap()
            .to_string();
        assert!(denied.contains("the user DENIED it"), "{denied}");
        assert!(!denied.contains("NOBODY ANSWERED"), "{denied}");
        let silent = refusal(&request, State::Expired, ApprovalTimeout::Deny)
            .unwrap()
            .to_string();
        assert!(silent.contains("NOBODY ANSWERED"), "{silent}");
        assert!(silent.contains("within 60 s"), "{silent}");
        assert!(!silent.contains("DENIED"), "{silent}");
        for text in [&denied, &silent] {
            assert!(text.contains("Do not repeat the same call"), "{text}");
            assert!(text.contains("Choose another agent or account"), "{text}");
            assert!(
                text.contains("claude2") && text.contains("ask 70"),
                "{text}"
            );
            assert!(!text.contains("--confirm-quota"), "{text}");
        }
    }

    #[test]
    fn the_app_answer_reaches_the_waiting_call() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = dir.path().to_owned();
        let request = file(&room, new())?;
        assert_eq!(pending(&room, Utc::now()), std::slice::from_ref(&request));
        let answering = {
            let (room, id) = (room.clone(), request.id.clone());
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(100));
                answer(&room, &id, Answer::Approve, "app")
            })
        };
        let deadline = Utc::now() + TimeDelta::seconds(10);
        let state = wait_until(&room, &request.id, deadline, Duration::from_millis(20))?;
        assert_eq!(state, State::Approved);
        assert_eq!(answering.join().unwrap()?, State::Approved);
        assert!(pending(&room, Utc::now()).is_empty());
        Ok(())
    }

    #[test]
    fn with_no_answer_the_wait_ends_expired_and_a_late_answer_does_not_land() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let request = file(room, new())?;
        let deadline = Utc::now() + TimeDelta::milliseconds(100);
        let state = wait_until(room, &request.id, deadline, Duration::from_millis(20))?;
        assert_eq!(state, State::Expired);
        assert_eq!(read(room, &request.id)?.unwrap().state, State::Expired);
        assert_eq!(
            answer(room, &request.id, Answer::Approve, "app")?,
            State::Expired
        );
        assert!(pending(room, Utc::now()).is_empty());
        Ok(())
    }

    #[test]
    fn a_denial_ends_the_wait_and_a_vanished_file_counts_as_no_answer() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let request = file(room, new())?;
        assert_eq!(
            answer(room, &request.id, Answer::Deny, "app")?,
            State::Denied
        );
        let deadline = Utc::now() + TimeDelta::seconds(10);
        assert_eq!(
            wait_until(room, &request.id, deadline, Duration::from_millis(20))?,
            State::Denied
        );
        let gone = file(room, new())?;
        fs::remove_file(path(room, &gone.id)?)?;
        assert_eq!(
            wait_until(room, &gone.id, deadline, Duration::from_millis(20))?,
            State::Expired
        );
        Ok(())
    }

    #[test]
    fn a_request_left_by_a_crashed_call_is_not_shown_and_old_ones_are_removed() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let now = Utc::now();
        // Still marked pending, but its call is gone and its deadline passed.
        let stale = Request::new(new(), now - TimeDelta::minutes(5), WAIT);
        let old = Request::new(new(), now - TimeDelta::days(2), WAIT);
        fs::create_dir_all(room.join(DIR))?;
        write(room, &stale)?;
        write(room, &old)?;
        fs::write(room.join(DIR).join("broken.json"), b"{")?;
        assert!(pending(room, now).is_empty());
        let fresh = file(room, new())?;
        assert!(read(room, &old.id)?.is_none());
        assert!(read(room, &stale.id)?.is_some());
        assert_eq!(pending(room, Utc::now()), [fresh]);
        Ok(())
    }

    #[test]
    fn an_unknown_kind_still_reads() -> Result<()> {
        let mut value = serde_json::to_value(Request::new(new(), Utc::now(), WAIT))?;
        assert_eq!(value["kind"], "quota-ask");
        assert_eq!(value["state"], "pending");
        value["kind"] = "role-elevation".into();
        let request: Request = serde_json::from_value(value)?;
        assert_eq!(request.kind, Kind::Other);
        Ok(())
    }

    #[test]
    fn ids_are_checked_before_they_name_a_file() {
        assert!(path(Path::new("/room"), "../../etc/passwd").is_err());
        assert!(read(Path::new("/room"), "x").is_err());
    }
}
