use std::{
    collections::{HashMap, HashSet},
    env,
    io::{BufRead, Write},
    sync::{
        Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
#[cfg(test)]
use chrono::Local;
use chrono::{DateTime, Utc};
#[cfg(test)]
use roomia_core::merge_queue;
use roomia_core::{
    action_cost,
    adapter::Effort,
    call_policy::{CALL_PRESETS, CallPreset, RoomPolicy, parse_duration},
    events, instances,
    jobs::{Brief, JobPolls, Jobs, Reviewer, Status},
    leader_mail::{self, Listen, WAIT_TIMEOUT},
    leader_switch,
    names::Names,
    posture::{self, Mode},
    quota::{Quota, Reading},
    roles,
    room::Room,
    route::{Settings, Tier},
    statusline::Config as StatuslineConfig,
    trust,
    view::{
        AccountQuota, Mode as ViewMode, Options as ViewOptions, RoomView, json as view_json,
        unread_jobs,
    },
    worker,
};
use serde_json::{Map, Value, json};

use crate::{
    agent_roles, briefing, calls, can_delegate, handoff, human_command,
    instances::{refresh_accounts, refresh_quotas},
    lesson_log, manual, menu, open_command,
    providers::claude_code::job_channel,
    route_task, shell_quote, vault,
};

mod elicitation;
pub(crate) mod server_log;
use elicitation::Elicitation;

/// Lock a mutex even after a request thread panicked while holding it: the guarded data are
/// simple maps and flags, and one failed request must not end the server for every later one.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Run one request; a panic in it becomes an internal error reply to that request (when it has
/// an id) instead of ending the server, which Claude Code shows as "failed to connect" until
/// the user runs /mcp. The panic hook has already logged it to `mcp.log`.
fn guarded(request_id: Option<Value>, send: &impl Fn(Option<Value>) -> bool, run: impl FnOnce()) {
    let Err(panic) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)) else {
        return;
    };
    let message = panic
        .downcast_ref::<&str>()
        .map(|text| (*text).to_owned())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".into());
    if let Some(id) = request_id.filter(|id| id.is_string() || id.is_number()) {
        send(Some(rpc_error(
            &id,
            -32603,
            &format!("Internal error: {message}"),
        )));
    }
}

pub(crate) const INSTRUCTIONS: &str = "You lead this room. Start with room_status(compact=true). Delegate with call_agent. Write prompts and ask for reports in English. If the user prefers to run Gemini themselves, use gemini_handoff and show its message verbatim.\nReport jobs by chair. Add job IDs only to disambiguate. Say 'queued' for jobs waiting for a chair.\nUse the agent cards when delegating. Log fit and quality with agent_lesson.\nNever ask a called agent to run the test suite or clippy because the merge queue runs them and sends failures back.\nRequest only roles listed for the agent; called agents commit or push only if the room allows. The leader commits after review.\nRun readmail when a channel notice, awaitmail, or roomia mail await says `mail N`. Without a mail channel, run roomia mail await in a background shell while jobs run. Start it again after reading mail or after a timeout if jobs are still running.\nWrite .roomia/deliverables/handoff-leader.md when the user changes leader, in the shape leader.md gives; if asked whether it is current, report and offer.\nAfter writing the requested handoff, call handoff_done.\nTaking over: read .roomia/deliverables/handoff-leader.md, verify its state, then read your own account's memory; move what the project needs to board, issues or code.\nNever read or copy any CLI's stored credentials (agy, codex, claude).";
/// What stands in for room text in the instructions while the room is not trusted.
const UNTRUSTED_ROOM: &str =
    "This room is not trusted, so its board and notes were not loaded; `roomia trust` loads them.";
const VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const DEFAULT_MINUTES: usize = 20;
pub(crate) const CLIENT_CALL_LIMIT: &str = "ROOMIA_CLIENT_CALL_SECONDS";
const DEFAULT_INBOX_EVENTS: u64 = 20;
const MAX_INBOX_EVENTS: u64 = 100;

#[derive(Default)]
struct Connection {
    /// A client deadline rules out waiting for a job. The 30-second awaitmail still fits.
    client_call_seconds: Option<u64>,
    called_agent: bool,
    claude_channel: bool,
    polls: Mutex<JobPolls>,
    elicitation: Elicitation,
    asked_trust: Mutex<bool>,
    sent_trust_notice: AtomicBool,
    /// The MCP client name from initialize, which tells the leader's adapter.
    client: Mutex<Option<String>>,
    /// The posture the leader last saw on this connection, and when.
    shown: Mutex<Option<(Mode, DateTime<Utc>)>>,
    /// The event seqs the last inbox footer on this connection counted.
    footer_shown: Mutex<Vec<u64>>,
    /// Serialize replies.
    replies: Mutex<()>,
    /// Set by initialize: only a client that connected properly leads and gets reminders.
    initialized: AtomicBool,
    closed: AtomicBool,
    /// Names this leader session in `card-reads.json`.
    session: String,
}

impl Connection {
    fn claude_channel(&self) -> bool {
        self.claude_channel && job_channel::client_takes_it(self.client().as_deref())
    }

    fn client(&self) -> Option<String> {
        lock(&self.client).clone()
    }

    fn shown(&self, mode: Mode) {
        *lock(&self.shown) = Some((mode, Utc::now()));
    }

    fn brief(&self, room: &Room) -> Option<String> {
        let (posture, text) = briefing::brief(room, self.client().as_deref()).ok()?;
        self.shown(posture.mode);
        Some(text)
    }

    /// One line on the leader's posture for a tool reply, when it changed since the leader last
    /// saw it or has not been shown for a while. Called agents do not lead and get none, nor does
    /// a raw client that never initialized.
    fn reminder(&self, room: &Room) -> Option<String> {
        if self.called_agent || !self.initialized.load(Ordering::Relaxed) {
            return None;
        }
        let (posture, rules) = briefing::posture(room, self.client().as_deref()).ok()?;
        let mut shown = lock(&self.shown);
        let now = Utc::now();
        let line = posture::reminder(&posture, *shown, &rules, now)?;
        *shown = Some((posture.mode, now));
        Some(line)
    }

    /// The inbox footer: unread events past the leader's cursor, on a tool reply when they
    /// differ from those of the last footer on this connection, leaving out the job results this
    /// reply delivers (`id X` selectors). Called agents do not lead and get none.
    fn inbox(&self, room: &Room, delivered: &[String]) -> Option<String> {
        if self.called_agent {
            return None;
        }
        let jobs = Jobs::new(room);
        // `[merge] unanswered_review`, for leaders with no channel watch; a failure leaves the
        // reviews waiting.
        let _ = jobs.answer_unanswered(room, Utc::now(), None);
        let mut inbox = jobs.inbox(false).ok()?;
        inbox.unread.retain(|event| {
            event.job.as_ref().is_none_or(|id| {
                !delivered
                    .iter()
                    .any(|selector| selector.strip_prefix("id ") == Some(id))
            })
        });
        let footer = inbox.footer(Utc::now())?;
        let unread: Vec<u64> = inbox.unread.iter().map(|event| event.seq).collect();
        let mut shown = lock(&self.footer_shown);
        if *shown == unread {
            return None;
        }
        *shown = unread;
        Some(footer)
    }

    fn ask(&self, message: &str, write: &impl Fn(Option<Value>)) -> Option<bool> {
        if self.called_agent {
            return None;
        }
        self.elicitation.ask(message, write)
    }

    fn approve(
        &self,
        room: &Room,
        request: &roomia_core::call_approval::Request,
        write: &impl Fn(Option<Value>),
    ) -> Result<roomia_core::call_approval::State> {
        let message = crate::approval_card(
            room.path(),
            request,
            &Names::load(),
            &roomia_core::settings::Approvals::default(),
        );
        self.elicitation
            .approve(room.path(), request, &message, write)
    }

    fn ensure_trust(&self, room: &Room, write: &impl Fn(Option<Value>)) -> Result<bool> {
        let mut asked = lock(&self.asked_trust);
        if trust::is_trusted(room)? {
            return Ok(true);
        }
        if !*asked {
            *asked = true;
            let workspace = roomia_core::platform::os::fs::canonicalize(room.workspace())?;
            if self.ask(&trust::question(&workspace), write) == Some(true) {
                trust::set(&workspace, true)?;
                return trust::is_trusted(room);
            }
        }
        Ok(false)
    }
}

pub fn serve(
    room: &Room,
    mut input: impl BufRead,
    output: impl Write + Send,
    claude_channel: bool,
) -> Result<()> {
    // First, before this server starts a thread: each tools/call gets its own.
    roomia_platform::memory::limit_allocator();
    let mut line = Vec::new();
    let called_agent = env::var_os("ROOMIA_ROLE").is_some();
    let home = env::var_os("HOME").map(std::path::PathBuf::from);
    let connection = Connection {
        client_call_seconds: env::var(CLIENT_CALL_LIMIT)
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|seconds| *seconds > WAIT_TIMEOUT.as_secs()),
        called_agent,
        claude_channel: claude_channel
            && !called_agent
            && StatuslineConfig::load(home.as_deref(), room.path()).on_finish_channel,
        session: format!(
            "{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ),
        ..Connection::default()
    };
    // Leader servers only: a called agent's room may be read-only and its servers come and go.
    let log = (!called_agent).then(|| room.path());
    if let Some(log) = log {
        server_log::started(log);
        server_log::log_panics(log);
    }
    let writer = Mutex::new(Ok(output));
    // Returns whether the response reached the output; a failed write poisons the writer.
    let send = |response: Option<Value>| -> bool {
        let Some(response) = response else {
            return true;
        };
        let mut writer = lock(&writer);
        match writer.as_mut() {
            Ok(output) => match write_response(output, &response) {
                Ok(()) => true,
                Err(error) => {
                    // The server keeps reading; a client that stopped reading ends with stdin.
                    if let Some(log) = log {
                        server_log::line(log, &format!("stdout write failed: {error:#}"));
                    }
                    *writer = Err(error);
                    false
                }
            },
            Err(_) => false,
        }
    };
    let write = |response: Option<Value>| {
        send(response);
    };
    let read = thread::scope(|scope| -> Result<()> {
        let mut channel = None;
        let read = (|| {
            while input.read_until(b'\n', &mut line)? != 0 {
                match serde_json::from_slice::<Value>(&line) {
                    Ok(request) if request["method"] == "tools/call" => {
                        let send = &send;
                        let connection = &connection;
                        scope.spawn(move || {
                            let id = request.get("id").cloned();
                            guarded(id, send, || dispatch(room, request, connection, send));
                        });
                    }
                    Ok(request)
                        if request["method"] == "notifications/initialized"
                            && request["jsonrpc"] == "2.0"
                            && request.get("id").is_none()
                            && connection.initialized.load(Ordering::Relaxed)
                            && connection.claude_channel()
                            && channel.is_none() =>
                    {
                        let (connection, send) = (&connection, &send);
                        channel = Some(scope.spawn(move || {
                            // A panic in one poll must not end job notices for the session.
                            while !connection.closed.load(Ordering::Relaxed) {
                                guarded(None, send, || {
                                    job_channel::watch(room, &connection.closed, send);
                                });
                                thread::park_timeout(Duration::from_secs(5));
                            }
                        }));
                    }
                    Ok(reply)
                        if reply.get("method").is_none()
                            && (reply.get("result").is_some() || reply.get("error").is_some()) =>
                    {
                        connection.elicitation.response(reply);
                    }
                    Ok(request) => {
                        let id = request.get("id").cloned();
                        guarded(id, &send, || dispatch(room, request, &connection, &send));
                    }
                    Err(_) => write(Some(rpc_error(&Value::Null, -32700, "Parse error"))),
                }
                line.clear();
            }
            Ok(())
        })();
        connection.closed.store(true, Ordering::Relaxed);
        if let Some(channel) = channel {
            channel.thread().unpark();
        }
        connection.elicitation.close();
        read
    });
    if let Some(log) = log {
        server_log::ended(log, &read);
    }
    read?;
    writer
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner)
        .map(|_| ())
}

fn write_response(output: &mut impl Write, response: &Value) -> Result<()> {
    serde_json::to_writer(&mut *output, response)?;
    output.write_all(b"\n")?;
    output.flush()?;
    Ok(())
}

fn rpc_error(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn dispatch(
    room: &Room,
    request: Value,
    connection: &Connection,
    send: &impl Fn(Option<Value>) -> bool,
) {
    let write = |response: Option<Value>| {
        send(response);
    };
    let write = &write;
    let method = request["method"].as_str();
    let id = request.get("id");
    if request["jsonrpc"] != "2.0"
        || method.is_none()
        || id.is_some_and(|id| !(id.is_string() || id.is_number() || id.is_null()))
    {
        write(Some(rpc_error(&Value::Null, -32600, "Invalid Request")));
        return;
    }
    let (Some(id), Some(method)) = (id, method) else {
        return;
    };
    let params = &request["params"];
    // Job results this reply carries; they count as read only once the write succeeds.
    let mut delivered: Vec<String> = Vec::new();
    // The last event seq an inbox reply carries; the cursor moves there once it is written.
    let mut inbox_through = None;
    // Provisional-result mail this reply carries; marked read only once the write succeeds.
    let mut unread_mail = None;
    let tool_reply = (method == "tools/call").then(|| gated_call(room, params, connection, write));
    let _replies = lock(&connection.replies);
    let result = match method {
        "initialize" => {
            let requested = params["protocolVersion"].as_str();
            let version = requested
                .filter(|version| VERSIONS.contains(version))
                .unwrap_or(VERSIONS[0]);
            connection.elicitation.initialize(version, params);
            *lock(&connection.client) = params["clientInfo"]["name"].as_str().map(str::to_owned);
            connection.initialized.store(true, Ordering::Relaxed);
            let mut capabilities = json!({"tools": {}, "prompts": {}});
            if connection.claude_channel() {
                capabilities["experimental"] = job_channel::capability();
            }
            json!({
                "protocolVersion": version,
                "capabilities": capabilities,
                "instructions": instructions(room, connection),
                "serverInfo": {"name": "roomia", "version": env!("CARGO_PKG_VERSION")}
            })
        }
        "notifications/initialized" => return,
        "ping" => json!({}),
        "tools/list" => json!({"tools": tools(room)}),
        "prompts/list" => json!({"prompts": prompts()}),
        "prompts/get" => match prompt(room, params, connection) {
            Ok(result) => result,
            Err(message) => return write(Some(rpc_error(id, -32602, &message))),
        },
        "tools/call" => {
            let (mut reply, mail) = tool_reply.expect("tool ran before locking replies");
            unread_mail = mail;
            if params["name"] == "job_result" {
                delivered = match &reply {
                    // Not the result: marking it read could swallow the landing notice.
                    Ok(value) if value["provisional"] == true => None,
                    Ok(value) => value["id"].as_str().map(|id| format!("id {id}")),
                    Err(_) => params["arguments"]
                        .get("id")
                        .and_then(|id| job_selector(id).ok()),
                }
                .into_iter()
                .collect();
            }
            let is_status = params["name"] == "room_status";
            let has_sections = is_status
                && params["arguments"]
                    .get("sections")
                    .is_some_and(|value| !value.is_null());
            let is_inbox = params["name"] == "inbox";
            if is_inbox && let Ok(reply) = &reply {
                inbox_through = reply["through_seq"].as_u64();
            }
            let reminder = if is_status {
                if !has_sections && let Ok(Value::Object(status)) = &mut reply {
                    status.insert(
                        "briefing".into(),
                        connection.brief(room).unwrap_or_default().into(),
                    );
                }
                // The leader card is a soft notice here, never a refusal.
                (!connection.called_agent)
                    .then(|| {
                        roomia_core::card_reads::leader_notice(
                            room.path(),
                            &connection.session,
                            Utc::now(),
                        )
                    })
                    .flatten()
            } else {
                connection.reminder(room)
            };
            // Like the posture line: a field on an object, else at the end of the text.
            let mut mail_text = unread_mail.as_ref().map(|mail| mail.text.as_str());
            if let (Some(text), Ok(Value::Object(object))) = (mail_text, &mut reply) {
                object.insert("unread_mail".into(), text.into());
                mail_text = None;
            }
            let (mut text, is_error) = reply_text(
                reply,
                reminder,
                (!is_inbox)
                    .then(|| connection.inbox(room, &delivered))
                    .flatten(),
                lesson_log::notices(room.path()),
            );
            if let Some(mail) = mail_text {
                text.push_str("\n\n");
                text.push_str(mail);
            }
            // Text and result are moved in, as `json!` would copy them: a review diff is large.
            let mut result =
                json!({"content": [{"type": "text", "text": null}], "isError": is_error});
            result["content"][0]["text"] = text.into();
            result
        }
        _ => return write(Some(rpc_error(id, -32601, "Method not found"))),
    };
    let mut response = json!({"jsonrpc": "2.0", "id": id, "result": null});
    response["result"] = result;
    if send(Some(response)) {
        let jobs = Jobs::new(room);
        for selector in &delivered {
            let _ = jobs.mark_selected_seen(selector);
        }
        if let Some(seq) = inbox_through {
            let _ = events::advance(room.path(), seq);
        }
        if let Some(mail) = &unread_mail {
            let _ = leader_mail::mark_read(room.path(), mail);
        }
    }
}

const ON_FINISH: &str = "\nOn your next interaction, report unread finishes together. Run awaitmail to wait for mail. The merge queue runs the checks.";

const OWN_ACCOUNT_WARNING: &str = "this call spends the leader's own quota";

/// Warning attached when a leader calls the account it runs on; calling one's own account no
/// longer requires a `reason`.
/// `called` may be the name the user chose for the account; `own_agents` are ids.
fn own_account_warning(
    own_agents: &[String],
    settings: &Settings,
    names: &Names,
    called: &str,
) -> Option<&'static str> {
    let id = instances::id(settings, names, called);
    own_agents
        .iter()
        .any(|agent| agent == id)
        .then_some(OWN_ACCOUNT_WARNING)
}

/// Leader instructions with the configured reporting rule and the live posture briefing.
fn instructions(room: &Room, connection: &Connection) -> String {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let config = roomia_core::statusline::Config::load(home.as_deref(), room.path());
    let mut text = INSTRUCTIONS.to_owned();
    if connection.claude_channel() {
        text.push_str(job_channel::INSTRUCTION);
    } else if config.on_finish_report {
        text.push_str("\nRoomia cannot wake an idle leader.");
    }
    if config.on_finish_report {
        text.push_str(ON_FINISH);
    }
    if !connection.called_agent {
        let program = leader_program(room, connection.client().as_deref());
        let cards = manual::startup_cards(room, program.as_deref());
        // The startup cards count as a read of each agent at session start (issues 142, 256).
        let reads = cards
            .iter()
            .filter_map(|section| {
                let name = card_name(section)?;
                let body = card_body(section)?;
                Some((name.to_owned(), roomia_core::card_reads::hash_card(body)))
            })
            .collect::<Vec<_>>();
        let _ = roomia_core::card_reads::record(
            room.path(),
            &connection.session,
            reads
                .iter()
                .map(|(name, hash)| (name.as_str(), hash.as_str())),
            Utc::now(),
        );
        for card in cards {
            text.push_str(&card);
        }
    }
    // Room-authored text stays out until the room is trusted; an unreadable trust state counts
    // as untrusted.
    if !trust::is_trusted(room).unwrap_or(false) {
        text.push_str("\n\n");
        text.push_str(UNTRUSTED_ROOM);
    }
    // A setup that cannot be read must not keep the leader from connecting.
    if let Some(briefing) = connection.brief(room) {
        text.push_str("\n\n");
        text.push_str(&briefing);
    }
    text
}

/// The agent a startup card section is about (`leader` for the leader card).
fn card_name(card: &str) -> Option<&str> {
    if card.contains("<roomia-leader-card>") {
        return Some("leader");
    }
    let rest = card.split_once("<roomia-agent-card name=\"")?.1;
    Some(rest.split_once('"')?.0)
}

/// The card text inside a startup card section, without its wrapper tags.
fn card_body(section: &str) -> Option<&str> {
    if let Some((_, rest)) = section.split_once("<roomia-leader-card>\n") {
        return rest.strip_suffix("</roomia-leader-card>");
    }
    let (_, rest) = section.split_once("<roomia-agent-card name=\"")?;
    let (_, body) = rest.split_once(">\n")?;
    body.strip_suffix("\n</roomia-agent-card>")
}

/// The program (`claude`, `codex`, ...) of the leader this server or command serves, resolved
/// from `ROOMIA_LEADER`, the room's configured leader or the MCP client's adapter. `None` when
/// no leader resolves; the leader card then carries no wake instruction.
fn leader_program(room: &Room, client: Option<&str>) -> Option<String> {
    let settings = Settings::load(room.path()).ok()?;
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let rules = if trust::is_trusted(room).unwrap_or(false) {
        posture::Rules::load(home.as_deref(), room.path())
    } else {
        posture::Rules::load_untrusted(home.as_deref(), room.path())
    };
    instances::leader(
        room.path(),
        &settings,
        &rules,
        client.and_then(posture::leader_adapter),
    )
    .ok()
    .flatten()
    .map(|leader| leader.adapter().name().to_owned())
}

pub(crate) fn startup_sections(room: &Room) -> Vec<String> {
    startup_sections_for(room, leader_program(room, None).as_deref())
}

/// Startup sections for the leader `program` names; `None` adds no wake instruction. `roomia
/// lead` passes its own service, since `ROOMIA_LEADER` is only set in the CLI's environment.
pub(crate) fn startup_sections_for(room: &Room, program: Option<&str>) -> Vec<String> {
    let mut sections = vec![INSTRUCTIONS.to_owned()];
    sections.extend(manual::startup_cards(room, program));
    if !trust::is_trusted(room).unwrap_or(false) {
        sections.push(format!("\n\n{UNTRUSTED_ROOM}"));
    }
    sections
}

/// A tool reply as MCP text, with the posture reminder when one is due: a `posture` field on an
/// object, else a last line.
fn reply_text(
    reply: Result<Value>,
    reminder: Option<String>,
    inbox: Option<String>,
    lesson_notices: Vec<String>,
) -> (String, bool) {
    let (mut text, is_error) = match reply {
        Ok(Value::Object(mut object)) => {
            if let Some(line) = reminder {
                object.insert("posture".into(), line.into());
            }
            if let Some(line) = inbox {
                object.insert("inbox".into(), line.into());
            }
            if !lesson_notices.is_empty() {
                object.insert("lesson_notices".into(), json!(lesson_notices));
            }
            return (Value::Object(object).to_string(), false);
        }
        Ok(Value::String(text)) => (text, false),
        Ok(value) => (value.to_string(), false),
        Err(error) => (format!("{error:#}"), true),
    };
    if let Some(line) = reminder {
        text.push_str(&format!("\n\n{line}"));
    }
    if let Some(line) = inbox {
        text.push_str(&format!("\ninbox: {line}"));
    }
    for notice in lesson_notices {
        text.push('\n');
        text.push_str(&notice);
    }
    (text, is_error)
}

fn clipped(text: &str, limit: usize) -> Option<String> {
    let count = text.chars().count();
    if count <= limit {
        return None;
    }
    let tail_chars = limit / 4;
    let head = text.char_indices().nth(limit - tail_chars)?.0;
    let tail = text.char_indices().rev().nth(tail_chars - 1)?.0;
    Some(format!(
        "{}\n[… {} characters omitted …]\n{}",
        &text[..head],
        count - limit,
        &text[tail..]
    ))
}

const RETAINED_WORKTREE_PREFIX: &str = "Job worktree retained at ";

fn parse_retained_path(line: &str) -> Option<(&str, &str)> {
    let rest = line.strip_prefix(RETAINED_WORKTREE_PREFIX)?;
    if let Some(after_quote) = rest.strip_prefix('\'') {
        let mut i = 0;
        let bytes = after_quote.as_bytes();
        while i < bytes.len() {
            if bytes[i] == b'\'' {
                if after_quote[i..].starts_with("'\\''") {
                    i += 4;
                    continue;
                }
                let path = &after_quote[..i];
                let tail = &after_quote[i + 1..];
                return (!path.is_empty()).then_some((path, tail));
            }
            i += 1;
        }
        return None;
    }
    let end = rest
        .find(" on ")
        .or_else(|| rest.find(|ch: char| ch.is_whitespace()))
        .unwrap_or(rest.len());
    let path = rest[..end].trim_end_matches('.');
    let tail = &rest[path.len()..];
    (!path.is_empty()).then_some((path, tail))
}

fn recovery_key(block: &str) -> Option<(String, String)> {
    let block = block.trim();
    let (first, rest) = block.split_once('\n').unwrap_or((block, ""));
    let (path, first_tail) = parse_retained_path(first)?;
    let advice = if rest.is_empty() {
        first_tail.trim().to_owned()
    } else {
        format!("{}\n{}", first_tail.trim(), rest.trim())
    };
    Some((path.to_owned(), advice))
}

fn error_contains_recovery(error: &str, block: &str) -> bool {
    let block = block.trim();
    if block.is_empty() {
        return false;
    }
    let mut offset = 0;
    while let Some(rel) = error[offset..].find(block) {
        let start = offset + rel;
        let end = start + block.len();
        let boundary_before = start == 0 || error.as_bytes()[start - 1] == b'\n';
        let boundary_after =
            end == error.len() || error[end..].starts_with('\n') || error[end..].starts_with(": ");
        if boundary_before && boundary_after {
            return true;
        }
        offset = error[start..]
            .chars()
            .next()
            .map_or(error.len(), |ch| start + ch.len_utf8());
    }
    false
}

fn strip_line_aligned_block(text: &str, block: &str) -> String {
    let block = block.trim();
    if block.is_empty() {
        return text.to_owned();
    }
    let mut out = text.to_owned();
    let mut search_from = 0;
    while let Some(rel) = out[search_from..].find(block) {
        let start = search_from + rel;
        let end = start + block.len();
        let at_line_start = start == 0 || out.as_bytes()[start - 1] == b'\n';
        let at_line_end = end == out.len() || out.as_bytes()[end] == b'\n';
        if at_line_start && at_line_end {
            let remove_start = if start > 0 && end == out.len() {
                start - 1
            } else {
                start
            };
            let remove_end = if end < out.len() && out.as_bytes()[end] == b'\n' {
                end + 1
            } else {
                end
            };
            out.replace_range(remove_start..remove_end, "");
            search_from = remove_start;
        } else {
            search_from = out[start..]
                .chars()
                .next()
                .map_or(out.len(), |ch| start + ch.len_utf8());
        }
    }
    out
}

fn retained_blocks(text: &str) -> Vec<&str> {
    let mut starts = Vec::new();
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        if line.starts_with(RETAINED_WORKTREE_PREFIX) {
            starts.push(offset);
        }
        offset += line.len();
    }
    let mut blocks = Vec::with_capacity(starts.len());
    for (index, &start) in starts.iter().enumerate() {
        let end = starts.get(index + 1).copied().unwrap_or(text.len());
        let block = text[start..end].trim_end_matches('\n');
        if !block.is_empty() {
            blocks.push(block);
        }
    }
    blocks
}

fn dedupe_recovery_field(
    text: &str,
    error: Option<&str>,
    seen_keys: &mut HashSet<(String, String)>,
    seen_blocks: &mut Vec<String>,
) -> Option<String> {
    let mut out = text.to_owned();
    for block in seen_blocks.iter() {
        out = strip_line_aligned_block(&out, block);
    }
    let blocks: Vec<String> = retained_blocks(&out)
        .into_iter()
        .map(str::to_owned)
        .collect();
    for block in blocks {
        let Some(key) = recovery_key(&block) else {
            continue;
        };
        let duplicate = seen_keys.contains(&key)
            || error.is_some_and(|err| error_contains_recovery(err, &block));
        if duplicate {
            out = strip_line_aligned_block(&out, &block);
            if seen_keys.insert(key) {
                seen_blocks.push(block);
            }
        } else {
            seen_keys.insert(key);
            seen_blocks.push(block);
        }
    }
    let trimmed = out.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Emits one retained-worktree recovery block per `(path, advice)` across structured fields
/// (`merge.recovery`, `workspace_warning`, `warning`, `warnings`) while leaving `error` untouched.
fn dedupe_worktree_recovery(object: &mut Map<String, Value>) {
    let error = object
        .get("error")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mut seen_keys = HashSet::new();
    let mut seen_blocks = Vec::new();

    if let Some(merge) = object.get_mut("merge").and_then(Value::as_object_mut)
        && let Some(recovery) = merge.get("recovery").and_then(Value::as_str)
    {
        match dedupe_recovery_field(recovery, error.as_deref(), &mut seen_keys, &mut seen_blocks) {
            Some(cleaned) => {
                merge.insert("recovery".into(), cleaned.into());
            }
            None => {
                merge.remove("recovery");
            }
        }
    }

    for field in ["workspace_warning", "warning"] {
        if let Some(text) = object.get(field).and_then(Value::as_str) {
            match dedupe_recovery_field(text, error.as_deref(), &mut seen_keys, &mut seen_blocks) {
                Some(cleaned) => {
                    object.insert(field.into(), cleaned.into());
                }
                None => {
                    object.remove(field);
                }
            }
        }
    }

    if let Some(items) = object.get_mut("warnings").and_then(Value::as_array_mut) {
        let mut kept = Vec::with_capacity(items.len());
        for item in items.drain(..) {
            if let Some(text) = item.as_str() {
                if let Some(cleaned) =
                    dedupe_recovery_field(text, error.as_deref(), &mut seen_keys, &mut seen_blocks)
                {
                    kept.push(cleaned.into());
                }
            } else {
                kept.push(item);
            }
        }
        if kept.is_empty() {
            object.remove("warnings");
        } else {
            *items = kept;
        }
    }
}

fn job_reply(reply: Result<Value>, full: bool) -> Result<Value> {
    let mut value = reply.map_err(|error| {
        if full {
            return error;
        }
        let message = format!("{error:#}");
        match clipped(&message, 2000) {
            Some(message) => anyhow::anyhow!("{message}\nFull details are in the job record."),
            None => error,
        }
    })?;
    if let Some(object) = value.as_object_mut() {
        dedupe_worktree_recovery(object);
        if let Some(warning) = object.get("warning").and_then(Value::as_str)
            && object
                .get("warnings")
                .and_then(Value::as_array)
                .is_some_and(|items| {
                    items
                        .iter()
                        .all(|item| item.as_str().is_some_and(|item| warning.contains(item)))
                })
        {
            object.remove("warnings");
        }
        if !full {
            // The merge queue already caps its excerpt.
            // `diff` is only in a provisional result.
            for (key, limit) in [
                ("text", 4000),
                ("diff", 8000),
                ("warning", 1200),
                ("error", 2000),
            ] {
                if let Some(text) = object.get(key).and_then(Value::as_str)
                    && let Some(preview) = clipped(text, limit)
                {
                    object.insert(key.into(), preview.into());
                    object.insert(
                        "full_result".into(),
                        "Use job_result with full=true.".into(),
                    );
                }
            }
        }
    }
    Ok(value)
}

/// The `inbox` reply: up to `limit` rows, grouping unread spend rises by account within the page.
/// The cursor moves to `through_seq` once the reply is written.
fn inbox_reply(inbox: roomia_core::jobs::Inbox, limit: usize) -> Result<Value> {
    let mut spend_rows = HashMap::<String, usize>::new();
    let mut rows: Vec<(events::Event, usize)> = Vec::new();
    let mut more = false;
    for event in inbox.unread {
        let account = (event.kind == events::Kind::Spend)
            .then_some(event.agent.as_ref())
            .flatten();
        if let Some(&index) = account.and_then(|account| spend_rows.get(account)) {
            let (latest, count) = &mut rows[index];
            *latest = event;
            *count += 1;
            continue;
        }
        if rows.len() == limit {
            // Stop at the first event needing another row, so no job is skipped.
            more = true;
            break;
        }
        if let Some(account) = account {
            spend_rows.insert(account.clone(), rows.len());
        }
        rows.push((event, 1));
    }
    rows.sort_by_key(|(event, _)| event.seq);
    let through = match rows.last() {
        Some((event, _)) if more => event.seq,
        _ => inbox.last_seq,
    };
    let events = rows
        .into_iter()
        .map(|(mut event, count)| {
            if count > 1 {
                event.line.push_str(&format!(" ({count} rises)"));
            }
            let mut value = serde_json::to_value(event)?;
            if let Some(object) = value.as_object_mut() {
                object.remove("key");
            }
            Ok(value)
        })
        .collect::<Result<Vec<_>>>()?;
    let mut reply = json!({"events": events, "through_seq": through});
    if !inbox.already_delivered.is_empty() {
        reply["already_delivered"] = json!(inbox.already_delivered);
    }
    if more {
        reply["more"] = true.into();
        reply["note"] = "More events are unread: call inbox again.".into();
    }
    Ok(reply)
}

fn job_selector(value: &Value) -> Result<String> {
    if let Some(chair) = value.as_u64() {
        return Ok(chair.to_string());
    }
    value
        .as_str()
        .map(str::to_owned)
        .context("job selector must be a chair number or a string")
}

fn prompts() -> Vec<Value> {
    vec![
        json!({
            "name": "lead",
            "title": "Lead the room",
            "description": "The leader playbook: how to run this room and delegate to agents.",
            "arguments": []
        }),
        json!({
            "name": "handoff",
            "title": "Hand a task to Gemini",
            "description": "Have the user run a task in Gemini themselves via gemini_handoff.",
            "arguments": [{"name": "task", "description": "What Gemini should do.", "required": false}]
        }),
    ]
}

fn prompt(room: &Room, params: &Value, connection: &Connection) -> Result<Value, String> {
    let text = match params["name"].as_str() {
        Some("lead") => instructions(room, connection),
        Some("handoff") => {
            let task_arg = match params.get("arguments") {
                None => None,
                Some(Value::Object(args)) => args.get("task"),
                Some(_) => return Err("arguments must be an object".into()),
            };
            let task = match task_arg {
                None => None,
                Some(Value::String(task)) if task.trim().is_empty() => {
                    return Err("handoff task must not be empty".into());
                }
                Some(Value::String(task)) => Some(task.as_str()),
                Some(_) => return Err("task must be a string".into()),
            };
            let mut text = String::from(
                "The user wants to run this task in Gemini themselves. Call gemini_handoff with the task, then show its returned message to the user verbatim. Roomia tracks the handoff until the result file appears; read it with job_result.",
            );
            match task {
                Some(task) => text.push_str(&format!("\n\nTask:\n{task}")),
                None => text.push_str(
                    "\n\nAsk the user for the task first if the conversation does not already say what it is.",
                ),
            }
            text
        }
        Some(name) => return Err(format!("Unknown prompt: {name}")),
        None => return Err("expected a prompt name".into()),
    };
    Ok(json!({
        "messages": [{"role": "user", "content": {"type": "text", "text": text}}]
    }))
}

pub(crate) fn tools(room: &Room) -> Vec<Value> {
    let settings = Settings::load(room.path()).unwrap_or_default();
    let mut names: Vec<String> = instances::names(&settings).map(str::to_owned).collect();
    names.extend(
        crate::account::all()
            .into_iter()
            .filter(|account| !account.scoped && settings.adapter(&account.name).is_none())
            .map(|account| account.name),
    );
    // The names the user chose come first; the ids stay valid so older replies still work.
    let shown = Names::load();
    let renamed: Vec<String> = names
        .iter()
        .map(|id| shown.show(id).to_owned())
        .filter(|name| !names.contains(name))
        .collect();
    names.splice(0..0, renamed);
    let agent = json!({"type": "string", "enum": names});
    names.insert(0, "auto".into());
    let call_agent = json!({"type": "string", "enum": names, "default": "auto"});
    let tier = json!({"type": "string", "enum": Tier::ALL.map(Tier::as_str)});
    let role = json!({"type": "string", "enum": roles::Role::ALL.map(roles::Role::name), "description": "An intern reads the workspace and writes its own report. A junior can also edit its own copy and has no shell. A senior can also build and test. Omit the role for the agent's default. Above the agent's highest role (room_status max_role) unless the user set a standing policy, the call waits up to 60 s for the user's approval in the leader terminal, the Roomia app or another user terminal with `roomia approvals answer`. A denial refuses it, so do not repeat it; with no answer it is refused. A disabled role is refused outright."});
    let string = json!({"type": "string"});
    let kind = json!({"type": "string", "description": "Kind of work such as review or explain; auto routing uses only agents that list it in routes."});
    let job = json!({"type": ["string", "integer"], "description": "Chair number such as 3, finished chair such as 3F or 3X, or a job ID."});
    let effort = json!({"type": "string", "description": "Reasoning effort. See agent_manual for the agent’s supported values."});
    let preset = json!({"type": "string", "enum": CALL_PRESETS.map(|preset| preset.name), "description": "Sets max_context, reply lines, effort and timeout together. An effort or timeout passed with it wins; an effort the agent does not support is left out."});
    let max_context = json!({"type": "integer", "minimum": 0, "description": "Context token limit for this call only; 0 means no limit."});
    let fresh = json!({"type": "boolean", "description": "With continue naming a job over max_context, start again with a summary."});
    let session = json!({"type": "number", "exclusiveMinimum": 0, "description": "Hours you expect your session to go on."});
    let reason = json!({"type": "string", "description": "One or two lines explaining why you are delegating or why you need this model. Kept with the job."});
    let tool = |name: &str, description: &str, properties: Value, required: &[&str]| {
        json!({
            "name": name,
            "description": description,
            "inputSchema": {"type": "object", "properties": properties, "required": required}
        })
    };
    let role_reason = json!({"type": "string", "description": "One or two lines explaining why a role above the agent's highest role is needed. Opens a 60 s approval request unless the user set a standing policy. The user answers it in the leader terminal, the Roomia app or another user terminal with `roomia approvals answer`; refused without it."});
    let effort_reason = json!({"type": "string", "description": "Another way to give model_reason; either one covers the model and the effort. Prefer model_reason."});
    let caps_reason = json!({"type": "string", "description": "One or two lines explaining why a timeout longer than the role's default time limit (15m for intern, 60m for junior and senior) is needed. Opens a 60 s approval request unless the user set a standing policy. The user answers it in the Roomia app or with `roomia approvals` in the user's own terminal (never yours; cancelled if denied; with no answer it is refused); refused without it."});
    let conversation_reason = json!({"type": "string", "description": "One or two lines explaining why a follow-up turn past the conversation's round-trip limit is needed. Only for a conversation whose conversation_on_limit is ask: it opens a 60 s approval request unless the user set a standing policy. The user answers it in the Roomia app or with `roomia approvals` in the user's own terminal (never yours; cancelled if denied; with no answer it is refused); refused without it."});
    let call_reason = json!({"type": "string", "description": "Optional. Why you are making the call. Kept with the job."});
    let model_reason = json!({"type": "string", "description": "One or two lines explaining why this model and effort are needed. Required when the call names a model or an effort (a preset's effort included) that the user did not mark direct for the account; refused without it. With it the call starts at once and nobody is asked. A blocked model or effort is refused with or without it. Kept with the job."});
    let mut call = tool(
        "call_agent",
        "Delegate a task to an agent, which does the work (route only previews the pick; job_result reads a finished job). Never ask a called agent to run the test suite or clippy because the merge queue runs them and sends failures back. Calls start fresh by default. Set continue to true for the latest session, or pass a job ID or prefix. Set from_saved to a stopped job's ID to start from its saved work. Use plan_dispatch to start ready tasks from a plan. Use gemini_handoff if the user prefers to run Gemini themselves. A call without a model starts nothing and returns a menu of models to pick from. A junior or senior call must declare the files the job may edit, move or read with access ({edit, move, read} arrays of workspace paths; a call that only reads declares read), or it is refused before any spend; continue with a job ID and from_saved take that job's declaration, and intern calls need none. The receipt and room_status show it. Returns a short receipt with a one-line cost_summary and any warnings; pass full_estimate or dry_run for the full cost_estimate.",
        json!({"agent": call_agent, "task": string, "role": role, "model": string, "model_reason": model_reason, "role_reason": role_reason, "effort_reason": effort_reason, "caps_reason": caps_reason, "conversation_reason": conversation_reason, "allow_unknown_model": {"type": "boolean", "description": "Use a model missing from the provider cache. Room-configured model lists still apply."}, "effort": effort, "preset": preset, "max_context": max_context, "fresh": fresh, "estimate": {"type": "number", "exclusiveMinimum": 0, "description": "Estimated job duration in minutes."}, "override_quota_prediction": {"type": "boolean", "description": "Override the 5 h sizing prediction. The cap still applies."}, "worktree": {"type": "boolean", "description": "Override the room's Git worktree setting for this call."}, "read_only": {"type": "boolean", "description": "Forbid workspace and room writes while keeping the role's shell permissions. Also applies automatically when kind is review."}, "report": {"type": "boolean", "description": "Default true: the final reply is the agent's report (Done, Left...), filed as the job's vault note. Pass false when a program parses the reply, such as 'reply with only the block'."}, "tier": tier, "kind": kind, "timeout": {"type": "string", "description": "Stop the call after this long without CLI output, such as 10m or 2h. Longer than the role's default time limit (15m for intern, 60m for junior and senior) needs caps_reason."}, "background": {"type": "boolean", "description": "Default true: the call returns once the job starts or is queued, with its ID and chair. Pass false to wait for the result in the foreground. Clients with a tool call deadline such as agy always run jobs in the background."}, "continue": {"type": ["boolean", "string"], "description": "Resume an agent session only; the checkout still starts from the room branch."}, "conversation": {"type": "boolean", "description": "Read-only call that keeps its chair for follow-up turns (#249). Alone it opens a conversation on the new job; with continue naming a job it sends the next turn to that job's open conversation, which must be read-only; at its round-trip limit it needs conversation_reason when the conversation's on_limit is ask, and a cancel limit ends the conversation."}, "from_saved": {"type": "string", "description": "Job ID or prefix of a job stopped at a limit: this call's checkout starts from that job's saved commit. Combine with continue to resume its session, or start fresh on any agent. Refused before any spend when the job has no saved work."}, "worker": {"type": "string", "description": "For Claude and Codex calls: the worker folder (instructions, permissions, MCP servers, skills) the agent runs with, by name. Looked up in the room's .roomia/workers, then in workers of roomia's config folder; default is used when omitted. Refused before any spend when unknown. Takes effect once the account's worker login is signed in; the job's worker field says what was used."}, "session_hours": session, "reason": call_reason, "paths": {"type": "array", "items": string}, "access": {"type": "object", "description": "Required for a junior or senior call (the role it ends up with, the default included), optional for intern. Declared file access for the job: workspace paths (a trailing / marks a folder) the job may edit, move or rename, or only read. At most 200 entries across the three lists; a path in both move and edit counts as move, and edits of Cargo.lock, crates/NOTES.md, docs/themes.md or a mod.rs are recorded as shared.", "properties": {"edit": {"type": "array", "items": string}, "move": {"type": "array", "items": string}, "read": {"type": "array", "items": string}}}, "expected_shell": {"type": "array", "items": string, "description": "For a senior call: the shell commands the agent is expected to run, as prefixes with a trailing * such as \"cargo fmt*\" or \"git log*\". A senior call with neither expected_shell nor shell_free runs as junior when the agent accepts junior (role_downgraded says so). Commands outside the list are recorded as shell_deviations where the agent's output shows them; nothing is stopped. Intern and junior calls ignore it."}, "shell_free": {"type": "string", "description": "Instead of expected_shell: a one-line reason for open investigation with no list. Keeps the call senior and is kept with the job."}, "dry_run": {"type": "boolean", "description": "Check the call without starting it: role, model, effort, quota caps, preflight (agent installed, logged in, quota readable, room checkout clean), unread lock and paths. Returns role_check (accepted, the role refusal, or why a senior call without expected_shell runs as junior), all refusals, required approvals and the capability contract. Codex includes shell_enforced_off. No job, no approval card, no spend."}, "full_estimate": {"type": "boolean", "description": "Include the full multi-line cost_estimate text in the reply; by default only a one-line cost_summary is returned."}}),
        // `task` or `goal` is needed; `tool_call_agent` checks it, as a top-level `anyOf` is
        // refused by some model APIs.
        &[],
    );
    // Added one by one: in the `json!` above they pass the macro recursion limit.
    let properties = &mut call["inputSchema"]["properties"];
    properties["task"] = json!({"type": "string", "description": "The task in free text, passed to the agent as written. Required unless goal is given."});
    properties["goal"] = json!({"type": "string", "description": "Optional. What the job must achieve. Each of goal, decided, limits, where and done is added to the prompt under its own label, after task; send only what you know."});
    properties["decided"] = json!({"type": "array", "items": string, "description": "Optional. What is already decided, with rejected alternatives, author and reason when known."});
    properties["limits"] =
        json!({"type": "string", "description": "Optional. Restrictions on this job."});
    properties["where"] = json!({"type": "string", "description": "Optional. The files or places that matter and why."});
    properties["done"] = json!({"type": "string", "description": "Optional. What must be true when the job is finished."});
    properties["category"] = json!({"type": "string", "enum": ["build", "analyze", "document", "plan"], "description": "Kind of task, for the menu."});
    properties["level"] = json!({"type": "integer", "enum": [1, 2, 3], "description": "Size for a skilled person: 15 minutes, an hour, four hours."});
    properties["menu"] = json!({"type": "string", "description": "Menu id, with pick."});
    properties["pick"] = json!({"type": "integer", "minimum": 1, "description": "Row of that menu to start; send the same task."});
    properties["menu_page"] =
        json!({"type": "integer", "minimum": 1, "description": "Page of the menu."});
    vec![
        tool(
            "room_status",
            "Read room state; pass compact for a short view or sections (jobs, chairs, unread, queue) for only those sections plus cap alerts and actionable warnings.",
            json!({
                "n": {"type": "integer", "minimum": 0, "default": DEFAULT_MINUTES},
                "compact": {"type": "boolean", "default": false},
                "sections": {
                    "type": "array",
                    "items": {"type": "string", "enum": ["jobs", "chairs", "unread", "queue"]},
                    "description": "Return only the named sections plus cap alerts and actionable warnings, omitting quota windows and role tables."
                }
            }),
            &[],
        ),
        call,
        tool(
            "agent_manual",
            "Read the agent manual index or a card. Use agent leader for the leader's dispatch rules.",
            json!({"agent": string}),
            &[],
        ),
        tool(
            "agent_lesson",
            "Add one sentence about an agent's fit or quality to this room's lesson log. Job measurements are filled in from the latest completed job or a selected job.",
            json!({"agent": agent, "lesson": string, "job": {"type": "string", "description": "Job ID or prefix."}}),
            &["agent", "lesson"],
        ),
        tool(
            "agent_lesson_review",
            "List an agent's lessons by recurrence alongside its current card. Archive and reset the log if it is over the room's line limit.",
            json!({"agent": agent}),
            &["agent"],
        ),
        tool(
            "backlog_approve",
            "Ask the user to approve the current contents of a queued backlog file. Use all for every currently queued file.",
            json!({"file": string}),
            &["file"],
        ),
        tool(
            "cost",
            "Show recorded model usage grouped by job or agent.",
            json!({"since": string, "by": {"type": "string", "enum": ["job", "agent"], "default": "job"}}),
            &[],
        ),
        tool(
            "gemini_handoff",
            "Prepare a manual Gemini task. Show the returned message to the user verbatim.",
            json!({"task": string}),
            &["task"],
        ),
        tool(
            "job_status",
            "Read job status and recent output.",
            json!({"id": job}),
            &[],
        ),
        tool(
            "job_result",
            "Read a finished job's reply, usage, and cost comparison. Before a writing job lands, gives its reply and diff marked provisional (not tested). Use full for the complete reply and diagnostics. Use note to explain an overrun.",
            json!({"id": job, "note": string, "full": {"type": "boolean", "default": false}}),
            &["id"],
        ),
        tool(
            "job_review_diff",
            "Leader only. Read the full diff of the commit waiting for your review, or of a landed job. The response contains the receipt required by job_review_approve and job_mark_reviewed.",
            json!({"id": job}),
            &["id"],
        ),
        tool(
            "job_mark_reviewed",
            "Leader only. Mark a job you reviewed, before or after it landed, with the receipt from job_review_diff. It approves and lands nothing; the user's own mark is separate.",
            json!({"id": job, "receipt": string}),
            &["id", "receipt"],
        ),
        tool(
            "job_review_approve",
            "Leader only. Approve the commit from job_review_diff with its receipt and your reason. The approved job enters the merge queue and the call returns at once; a notice follows when it lands or stops.",
            json!({"id": job, "receipt": string, "reason": string}),
            &["id", "receipt", "reason"],
        ),
        tool(
            "job_review_send_back",
            "Leader only. Resume a job waiting for review in the same checkout and session with your note, in its chair if that is free. The call returns at once; a notice follows when the job is back in review or stops.",
            json!({"id": job, "note": string}),
            &["id", "note"],
        ),
        tool(
            "job_review_reject",
            "Leader only. Reject the changes with a reason, free the chair and leave saved work. The reply's next_steps lists what to do next.",
            json!({"id": job, "reason": string}),
            &["id", "reason"],
        ),
        tool(
            "inbox",
            "Leader only. Read the room's events you have not received yet: jobs that finished, were blocked, failed or were cancelled, handoffs, and spend warnings. Spend warnings are grouped by account within each page. Each event is delivered once, across restarts too; jobs whose result you already read are listed by ID only. Read a job's full result with job_result.",
            json!({"limit": {"type": "integer", "minimum": 1, "maximum": MAX_INBOX_EVENTS, "default": DEFAULT_INBOX_EVENTS}}),
            &[],
        ),
        tool(
            "readmail",
            "Leader only. Read your unread mail: the job, spend and other notices roomia put in your mailbox, in order, then they count as read. Replies `no mail` when there is none. Run it when a notice says `mail N`. While mail is unread, every other tool except job_cancel returns the mail first instead of running; mail that only holds provisional results comes with the reply of a call that does run.",
            json!({}),
            &[],
        ),
        tool(
            "awaitmail",
            "Leader only. Wait up to 30 seconds for unread mail. Returns `mail N` immediately if mail is pending, or `no mail` on timeout. Run readmail to read it.",
            json!({}),
            &[],
        ),
        tool(
            "job_cancel",
            "Cancel a queued or running job.",
            json!({"id": job}),
            &["id"],
        ),
        tool(
            "job_salvage",
            "Leader only. Save the work of a job that failed, timed out or hit a limit: seal its kept checkout and send it through the merge queue and its tests like a finished job. Its partial reply becomes the job's reply. To let the agent finish instead, call_agent with continue set to the job ID.",
            json!({"id": job}),
            &["id"],
        ),
        tool(
            "merge_close",
            "Leader only. Close a parked or blocked job as accepted without landing anything, with the reason recorded in its merge outcome. For a job whose branch adds nothing or whose work is not wanted.",
            json!({"id": job, "reason": {"type": "string", "description": "Why nothing needs to land."}}),
            &["id", "reason"],
        ),
        tool(
            "merge_ack",
            "Leader only. Acknowledge a job whose work landed outside the merge queue (room_status merge_queue.landed_outside), with a short note. The app and room_status stop listing it; roomia status --all still does. Set job to the ID of a job you fixed by hand (the landing must be a hand landing): it is closed as accepted, frees its chair, shows once in unread results, and its note gets your note and the hand-made diff.",
            json!({"id": job, "note": {"type": "string", "description": "Short note: why the landing is fine."}, "job": job}),
            &["id", "note"],
        ),
        tool(
            "job_continue",
            "Leader only. Resume the session of a job that failed, timed out or hit a limit, telling the agent where it was cut off, so it finishes instead of starting over. Runs as call_agent with continue set to the job ID (same checks, quota and chairs); other call_agent arguments such as background or effort pass through. A job in its own checkout starts from the room branch: for a job stopped at a limit pass from_saved set to its ID, otherwise job_salvage first if the agent should see its earlier edits.",
            json!({"id": job, "task": {"type": "string", "description": "Extra instructions after the cut-off note."}, "from_saved": {"type": "string", "description": "Start the checkout from this job's saved work (usually the same ID)."}, "background": {"type": "boolean", "description": "As in call_agent, return once the job starts by default. Pass false to wait unless the client requires background calls."}, "effort": string, "preset": preset, "max_context": max_context, "fresh": fresh, "plan": string, "reason": string, "access": {"type": "object", "description": "As in call_agent. Omit to keep the job's own declaration; a junior or senior job that declared none needs it.", "properties": {"edit": {"type": "array", "items": string}, "move": {"type": "array", "items": string}, "read": {"type": "array", "items": string}}}, "dry_run": {"type": "boolean"}}),
            &["id"],
        ),
        tool(
            "job_dismiss",
            "Leader only. Clear a finished job from unread results. In auto mode, the job line follows its usual timer. \
             Set dismiss = \"leader\" under [statusline] to remove the job line immediately.",
            json!({"id": job}),
            &["id"],
        ),
        json!({
            "name": "handoff_done",
            "description": "Leader only. Mark the requested leader handoff ready after writing it and clearing unread finished jobs.",
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false},
        }),
        tool(
            "route",
            "Preview which agent would take a task without calling any; use call_agent to actually delegate. Each ranked agent carries a defaults object: the model and effort a call gets by default, the agent's default and highest role, and that role's token and time budget.",
            json!({"task": string, "tier": tier, "kind": kind, "session_hours": session, "reason": reason}),
            &["task"],
        ),
        tool(
            "plan",
            "Propose a split of a goal over files or folders into tasks that touch different paths, with an agent and estimate each (no model call, nothing dispatched; advisory, so ask again or link a direct call to a task). With id instead, show where that plan's tasks stand.",
            json!({"goal": string, "paths": {"type": "array", "items": string, "minItems": 1, "maxItems": roomia_core::plan::MAX_PATHS}, "tier": tier, "kind": kind, "max_tasks": {"type": "integer", "minimum": 1, "maximum": roomia_core::plan::MAX_TASKS, "description": "Default: the room's chairs."}, "id": string}),
            &[],
        ),
        tool(
            "plan_dispatch",
            "Start a plan's ready tasks as background jobs, each in its own checkout landing through the merge queue. Call again after earlier tasks land to start the ones ordered after them.",
            json!({"id": string, "tasks": {"type": "array", "items": {"type": "integer", "minimum": 1}, "description": "Only these task numbers."}, "agents": {"type": "object", "additionalProperties": agent, "description": "Task number to agent, replacing the proposal."}}),
            &["id"],
        ),
        tool(
            "quota",
            "Read quota usage and reset times.",
            json!({"agent": agent, "refresh": {"type": "boolean", "description": "Refresh readings 30 minutes old or more. A Claude account gets a minimal paid call (one word, no context), which spends tokens; a Codex account is asked through its CLI app-server, which spends none. Use only when a stale reading matters. Not supported for other agents except agy, which refreshes on its own."}}),
            &[],
        ),
        tool(
            "append_minutes",
            "Append an entry to the room minutes.",
            json!({"author": string, "text": string}),
            &["author", "text"],
        ),
        tool(
            "write_board",
            "Replace the room board.",
            json!({"text": string}),
            &["text"],
        ),
        tool(
            "open_command",
            "Get the shell command to resume an agent interactively. For Claude and Codex use call_agent with continue set to the job ID.",
            json!({"agent": agent}),
            &["agent"],
        ),
        tool(
            "profile_change",
            "Leader only. Change a room setting that the room's profile marks 'leader may change' (room_status profile.leader_may_change). The change is logged with what, when, why and who, and the room still follows its profile. A fixed setting is refused with the reason; quota, trust and commit or push permission are never changeable.",
            json!({"setting": {"type": "string", "description": "Such as room.chairs or routing.claude.weight."}, "value": {"description": "The new value: a number, boolean, string or array."}, "reason": {"type": "string", "description": "Why, in one line. Kept in the change log."}}),
            &["setting", "value", "reason"],
        ),
        tool(
            "session_note",
            "Leader only. Write this leader session's note in the room's vault: what happened since the previous note. Roomia adds the number, dates, leader, run and the jobs this run dispatched. Give at least one section. Returns the note's path.",
            json!({"asked": {"type": "string", "description": "What the person asked."}, "done": {"type": "string", "description": "What was done and why."}, "went_wrong": {"type": "string", "description": "What went wrong, the leader's own mistakes included."}, "learned": {"type": "string", "description": "What was learned."}, "decisions": {"type": "string", "description": "Decisions taken, with the alternative rejected."}, "left": {"type": "string", "description": "What is left pending."}}),
            &[],
        ),
        tool(
            "vault_find",
            "Find the vault notes a term names or contains (a note, path, alias or word). Returns at most 600 bytes of pointers.",
            json!({"term": {"type": "string", "description": "What to look up."}}),
            &["term"],
        ),
        tool(
            "vault_log",
            "List the sessions in the vault's log, newest first, optionally filtered.",
            json!({"agent": {"type": "string", "description": "Agent id, account or leader of the session."}, "about": {"type": "string", "description": "A note name or any form of it (path, alias, term)."}, "outcome": string, "since": {"type": "string", "description": "YYYY-MM-DD; sessions started on or after it."}}),
            &[],
        ),
    ]
}

/// What a tool call shares: the room, its arguments and the connection it came in on, plus the
/// readers for typed arguments.
struct ToolContext<'a, W: Fn(Option<Value>)> {
    room: &'a Room,
    args: &'a Value,
    connection: &'a Connection,
    write: &'a W,
}

impl<W: Fn(Option<Value>)> ToolContext<'_, W> {
    fn string(&self, key: &str) -> Result<&str> {
        self.args[key]
            .as_str()
            .with_context(|| format!("{key} must be a string"))
    }

    fn tier(&self) -> Result<Option<Tier>> {
        self.args
            .get("tier")
            .map(|_| self.string("tier")?.parse::<Tier>())
            .transpose()
    }

    fn kind(&self) -> Result<Option<String>> {
        self.args
            .get("kind")
            .map(|_| self.string("kind").map(str::to_owned))
            .transpose()
    }

    fn job(&self) -> Result<String> {
        job_selector(&self.args["id"])
    }

    fn flag(&self, key: &str) -> Result<bool> {
        self.args
            .get(key)
            .map(|value| {
                value
                    .as_bool()
                    .with_context(|| format!("{key} must be a boolean"))
            })
            .transpose()
            .map(|value| value.unwrap_or(false))
    }

    /// The leader's session-length guess and reason for the call.
    fn ask(&self) -> Result<(action_cost::Ask, Option<String>)> {
        let session_hours = self
            .args
            .get("session_hours")
            .map(|value| {
                value
                    .as_f64()
                    .filter(|hours| hours.is_finite() && *hours > 0.0)
                    .context("session_hours must be a positive number of hours")
            })
            .transpose()?;
        let reason = self
            .args
            .get("reason")
            .map(|_| {
                self.string("reason").map(|reason| {
                    let reason = reason.trim();
                    let lines = reason.lines().take(2).collect::<Vec<_>>().join("\n");
                    lines.chars().take(300).collect::<String>()
                })
            })
            .transpose()?
            .filter(|reason| !reason.is_empty());
        let ask = action_cost::Ask {
            session_hours,
            reasoned: reason.is_some(),
        };
        Ok((ask, reason))
    }
}

/// Runs a tool call under the leader's mail rule. While the leader's mailbox holds unread mail,
/// every tool but readmail and job_cancel returns the mail instead of running; returning it
/// counts as reading it. Mail that only says provisional results are ready is informational: the
/// call runs, and the mail comes back beside its reply, for the caller to mark read once that
/// reply is written. Called agents (ROOMIA_ROLE set, as human_command checks) are not the leader
/// and are not blocked.
fn gated_call(
    room: &Room,
    params: &Value,
    connection: &Connection,
    write: &impl Fn(Option<Value>),
) -> (Result<Value>, Option<leader_mail::Provisional>) {
    let run = || call_tool(room, params, connection, write);
    // A malformed call is left to `call_tool` to refuse, with the mail untouched.
    let gated = params["name"].as_str().filter(|name| {
        !matches!(*name, "readmail" | "job_cancel")
            && params.get("arguments").is_none_or(Value::is_object)
            && env::var_os("ROOMIA_ROLE").is_none()
            && env::var("ROOMIA_MAIL_GATE").as_deref() != Ok("off")
    });
    let Some(name) = gated.filter(|_| leader_mail::has_unread(room.path())) else {
        return (run(), None);
    };
    if let Ok(Some(mail)) = leader_mail::peek_provisional(room.path()) {
        return (run(), Some(mail));
    }
    let refusal = leader_mail::read_text(room.path()).map(|mail| {
        Value::String(format!(
            "Your call to {name} was not run because you had unread mail. \
             Read it above, then call again.\n{mail}"
        ))
    });
    (refusal, None)
}

fn call_tool(
    room: &Room,
    params: &Value,
    connection: &Connection,
    write: &impl Fn(Option<Value>),
) -> Result<Value> {
    let name = params["name"].as_str().context("expected a tool name")?;
    let empty = json!({});
    let args = params.get("arguments").unwrap_or(&empty);
    ensure!(args.is_object(), "arguments must be an object");
    let cx = &ToolContext {
        room,
        args,
        connection,
        write,
    };

    if name == "job_continue" {
        // One door (C11): continuing is a call_agent call with `continue` set to the job.
        let (id, brief) = Jobs::new(room).continuation(&cx.job()?)?;
        let mut call = args.as_object().cloned().unwrap_or_default();
        call.remove("id");
        let extra = call
            .remove("task")
            .and_then(|task| task.as_str().map(str::trim).map(str::to_owned))
            .filter(|task| !task.is_empty());
        let task = match extra {
            Some(extra) => format!("{brief}\n\n{extra}"),
            None => brief,
        };
        call.insert("agent".into(), "auto".into());
        call.insert("continue".into(), id.clone().into());
        call.insert("task".into(), task.into());
        call.entry("plan").or_insert_with(|| "none".into());
        call.entry("reason")
            .or_insert_with(|| format!("follow-up: {id}").into());
        let params = json!({"name": "call_agent", "arguments": call});
        return call_tool(room, &params, connection, write);
    }
    match name {
        "room_status" => {
            let compact = cx.flag("compact")?;
            let n = match args.get("n") {
                Some(n) => n
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .context("n must be a non-negative integer")?,
                None => DEFAULT_MINUTES,
            };
            let sections = parse_status_sections(args.get("sections"))?;
            connection.ensure_trust(room, write)?;
            room_status(room, compact, n, sections.as_deref())
        }
        "call_agent" => tool_call_agent(cx),
        "backlog_approve" => tool_backlog_approve(cx),
        "cost" => {
            use crate::cost::{By, table};
            use clap::ValueEnum;
            let since = args
                .get("since")
                .map(|_| parse_duration(cx.string("since")?))
                .transpose()?;
            let by = args
                .get("by")
                .map(|_| By::from_str(cx.string("by")?, false).map_err(anyhow::Error::msg))
                .transpose()?
                .unwrap_or(By::Job);
            Ok(table(room, since, by)?.into())
        }
        "gemini_handoff" => {
            can_delegate()?;
            Ok(json!(handoff::gemini(room, cx.string("task")?)?))
        }
        "job_status" => Jobs::new(room).poll_status(
            args.get("id").map(|_| cx.job()).transpose()?.as_deref(),
            RoomPolicy::load(room.path())?.progress_chars,
            &mut lock(&connection.polls),
        ),
        "job_result" => {
            let full = cx.flag("full")?;
            let result = Jobs::new(room).peek_result_with_note(
                &cx.job()?,
                args.get("note").map(|_| cx.string("note")).transpose()?,
            );
            job_reply(result, full)
        }
        "job_review_diff" => {
            human_command()?;
            Jobs::new(room).show_diff(room, &cx.job()?)
        }
        "job_mark_reviewed" => {
            human_command()?;
            Jobs::new(room).mark_reviewed(room, &cx.job()?, Reviewer::Leader, cx.string("receipt")?)
        }
        "job_review_approve" => {
            human_command()?;
            // The merge runs in a process of its own, so neither a client timeout nor a server
            // restart touches it (#326).
            Jobs::new(room).hand_off_approval(
                room,
                &cx.job()?,
                cx.string("receipt")?,
                cx.string("reason")?,
            )
        }
        "job_review_send_back" => {
            human_command()?;
            roomia_core::adapter::hand_off_send_back(room, &cx.job()?, cx.string("note")?)
        }
        "job_review_reject" => {
            human_command()?;
            Jobs::new(room).reject_review(room, &cx.job()?, cx.string("reason")?)
        }
        "job_cancel" => Jobs::new(room).cancel(&cx.job()?),
        "job_salvage" => {
            human_command()?;
            calls::salvage(room, &cx.job()?)
        }
        "merge_close" => {
            human_command()?;
            calls::close_merge(room, &cx.job()?, cx.string("reason")?)
        }
        "merge_ack" => {
            human_command()?;
            let fixed = args.get("job").map(job_selector).transpose()?;
            calls::acknowledge_outside(room, &cx.job()?, cx.string("note")?, fixed.as_deref())
        }
        "inbox" => {
            human_command()?;
            let limit = match args.get("limit") {
                Some(value) => value
                    .as_u64()
                    .filter(|limit| (1..=MAX_INBOX_EVENTS).contains(limit))
                    .with_context(|| {
                        format!("limit must be an integer from 1 to {MAX_INBOX_EVENTS}")
                    })?,
                None => DEFAULT_INBOX_EVENTS,
            };
            let mut reply = inbox_reply(Jobs::new(room).inbox(true)?, limit as usize)?;
            reply["mail"] = json!(leader_mail::watermark(room.path())?);
            Ok(reply)
        }
        "readmail" => {
            human_command()?;
            ensure!(
                args.as_object().is_some_and(|args| args.is_empty()),
                "readmail takes no arguments"
            );
            Ok(Value::String(leader_mail::read_text(room.path())?))
        }
        "awaitmail" => {
            human_command()?;
            ensure!(
                args.as_object().is_some_and(|args| args.is_empty()),
                "awaitmail takes no arguments"
            );
            match leader_mail::listen(room.path(), WAIT_TIMEOUT)? {
                Listen::Mail(number) => Ok(Value::String(format!("mail {number}"))),
                Listen::Timeout => Ok(Value::String("no mail".into())),
                Listen::Busy => bail!("another mail waiter is already listening"),
            }
        }
        "job_dismiss" => {
            human_command()?;
            let mut result = Jobs::new(room).dismiss(&cx.job()?)?;
            let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
            let effective = StatuslineConfig::load(home.as_deref(), room.path()).leader_dismiss;
            result["effective"] = effective.into();
            if !effective {
                result["note"] = "Dismissed from unread results. Set dismiss = \"leader\" under \
                    [statusline] in room.toml to remove the job line immediately."
                    .into();
            }
            Ok(result)
        }
        "handoff_done" => tool_handoff_done(cx),
        "route" => tool_route(cx),
        "plan" => tool_plan(cx),
        "plan_dispatch" => tool_plan_dispatch(cx),
        "agent_lesson" => lesson_log::add(
            room,
            cx.string("agent")?,
            cx.string("lesson")?,
            args.get("job").map(|_| cx.string("job")).transpose()?,
        ),
        "agent_lesson_review" => Ok(serde_json::to_value(lesson_log::review(
            room,
            cx.string("agent")?,
        )?)?),
        "agent_manual" => {
            let agent = args.get("agent").map(|_| cx.string("agent")).transpose()?;
            let card = manual::read(room, agent)?;
            if let Some(agent) = agent
                && !connection.called_agent
            {
                let text = card["card"].as_str().unwrap_or_default();
                let hash = roomia_core::card_reads::hash_card(text);
                let _ = roomia_core::card_reads::record(
                    room.path(),
                    &connection.session,
                    [(agent, hash.as_str())],
                    Utc::now(),
                );
            }
            Ok(card)
        }
        "quota" => tool_quota(cx),
        "append_minutes" => {
            ensure!(
                env::var_os("ROOMIA_ROLE").is_none()
                    || env::var("ROOMIA_ROOM_WRITES").as_deref() == Ok("1"),
                "the current role does not allow room writes"
            );
            let author = cx.string("author")?;
            ensure!(
                !author.contains(['\r', '\n']),
                "author must be on a single line"
            );
            room.append_minutes(author, cx.string("text")?)?;
            Ok(json!({"ok": true}))
        }
        "write_board" => {
            ensure!(
                env::var_os("ROOMIA_ROLE").is_none()
                    || env::var("ROOMIA_ROOM_WRITES").as_deref() == Ok("1"),
                "the current role does not allow room writes"
            );
            room.write_board(cx.string("text")?)?;
            Ok(json!({"ok": true}))
        }
        "open_command" => Ok(json!(open_command(cx.string("agent")?, room)?)),
        "profile_change" => tool_profile_change(cx),
        "session_note" => tool_session_note(cx),
        "vault_find" => Ok(json!(vault::find(room, cx.string("term")?)?)),
        "vault_log" => tool_vault_log(cx),
        _ => bail!("Unknown tool: {name}"),
    }
}

fn tool_call_agent(cx: &ToolContext<impl Fn(Option<Value>)>) -> Result<Value> {
    let (room, args, connection, write) = (cx.room, cx.args, cx.connection, cx.write);
    can_delegate()?;
    let (ask, reason) = cx.ask()?;
    let plan = calls::PlanMembership::from_mcp(&args["plan"], reason.as_deref())?;
    let model = args
        .get("model")
        .map(|_| cx.string("model").map(str::to_owned))
        .transpose()?;
    let model_reason = args
        .get("model_reason")
        .map(|_| cx.string("model_reason").map(str::to_owned))
        .transpose()?;
    let role_reason = args
        .get("role_reason")
        .map(|_| cx.string("role_reason").map(str::to_owned))
        .transpose()?;
    let effort_reason = args
        .get("effort_reason")
        .map(|_| cx.string("effort_reason").map(str::to_owned))
        .transpose()?;
    let caps_reason = args
        .get("caps_reason")
        .map(|_| cx.string("caps_reason").map(str::to_owned))
        .transpose()?;
    let conversation_reason = args
        .get("conversation_reason")
        .map(|_| cx.string("conversation_reason").map(str::to_owned))
        .transpose()?;
    let effort = args
        .get("effort")
        .map(|_| cx.string("effort").map(str::to_owned))
        .transpose()?;
    let estimated_effort = effort
        .as_deref()
        .and_then(|value| value.parse::<Effort>().ok());
    let preset = args
        .get("preset")
        .map(|_| cx.string("preset")?.parse::<CallPreset>())
        .transpose()?;
    let max_context = args
        .get("max_context")
        .map(|value| {
            value
                .as_u64()
                .context("max_context must be a whole number of tokens")
        })
        .transpose()?;
    let fresh = cx.flag("fresh")?;
    let allow_unknown_model = cx.flag("allow_unknown_model")?;
    let name = args.get("agent").map(|_| cx.string("agent")).transpose()?;
    let role = args
        .get("role")
        .map(|_| cx.string("role").map(str::to_owned))
        .transpose()?;
    let timeout = args
        .get("timeout")
        .map(|_| parse_duration(cx.string("timeout")?))
        .transpose()?;
    let estimate = args
        .get("estimate")
        .map(|value| {
            calls::validate_estimate(
                value
                    .as_f64()
                    .context("estimate must be a number of minutes")?,
            )
        })
        .transpose()?;
    let override_quota_prediction = args
        .get("override_quota_prediction")
        .map(|value| {
            value
                .as_bool()
                .context("override_quota_prediction must be a boolean")
        })
        .transpose()?
        .unwrap_or_default();
    let background = args
        .get("background")
        .map(|value| value.as_bool().context("background must be a boolean"))
        .transpose()?;
    let worktree = args
        .get("worktree")
        .map(|value| value.as_bool().context("worktree must be a boolean"))
        .transpose()?;
    let read_only = args
        .get("read_only")
        .map(|value| value.as_bool().context("read_only must be a boolean"))
        .transpose()?
        .unwrap_or_default();
    let report = args
        .get("report")
        .map(|value| value.as_bool().context("report must be a boolean"))
        .transpose()?
        .unwrap_or(true);
    let dry_run = args
        .get("dry_run")
        .map(|value| value.as_bool().context("dry_run must be a boolean"))
        .transpose()?
        .unwrap_or_default();
    let full_estimate = cx.flag("full_estimate")?;
    let continuation = args
        .get("continue")
        .map(|value| {
            serde_json::from_value(value.clone()).context("continue must be a boolean or job ID")
        })
        .transpose()?;
    let conversation = args
        .get("conversation")
        .map(|value| value.as_bool().context("conversation must be a boolean"))
        .transpose()?
        .unwrap_or_default();
    let from_saved = args
        .get("from_saved")
        .map(|value| {
            value
                .as_str()
                .filter(|id| !id.trim().is_empty())
                .map(|id| id.trim().to_owned())
                .context("from_saved must be a job ID")
        })
        .transpose()?;
    let worker = args
        .get("worker")
        .map(|value| {
            value
                .as_str()
                .map(str::to_owned)
                .context("worker must be a worker folder name")
        })
        .transpose()?;
    let number = |key: &str| {
        args.get(key)
            .map(|value| {
                value
                    .as_u64()
                    .and_then(|number| usize::try_from(number).ok())
                    .filter(|number| *number > 0)
                    .with_context(|| format!("{key} must be a number from 1"))
            })
            .transpose()
    };
    let menu = menu::Ask {
        category: args
            .get("category")
            .map(|value| {
                serde_json::from_value(value.clone())
                    .context("category must be build, analyze, document or plan")
            })
            .transpose()?,
        level: args
            .get("level")
            .map(|value| serde_json::from_value(value.clone()).context("level must be 1, 2 or 3"))
            .transpose()?,
        menu: args
            .get("menu")
            .map(|_| cx.string("menu").map(str::to_owned))
            .transpose()?,
        pick: number("pick")?,
        page: number("menu_page")?,
    };
    if !dry_run
        && let (Some(name), Some(role)) = (name.filter(|name| *name != "auto"), role.as_deref())
    {
        let policy = roles::Policy::load(room)?;
        let settings = Settings::load(room.path())?;
        let instance = instances::Instance::resolve(room, &settings, name)?;
        settings.validate_call_role(&policy, instance.name(), role)?;
    }
    let mut extra_warnings = Vec::new();
    if let Some(name) = name.filter(|name| *name != "auto")
        && let Ok((setup, _)) = briefing::estimate_inputs(room, connection.client().as_deref())
    {
        let own = setup
            .leader()
            .map(|leader| leader.agents.as_slice())
            .unwrap_or_default();
        let settings = Settings::load(room.path())?;
        if let Some(warning) = own_account_warning(own, &settings, &Names::load(), name) {
            extra_warnings.push(warning.to_owned());
        }
    }
    let trusted = connection.ensure_trust(room, write)?;
    let estimate_inputs = if matches!(
        continuation,
        Some(roomia_core::call_policy::Continue::Job(_))
    ) {
        None
    } else {
        briefing::estimate_inputs(room, connection.client().as_deref())
            .ok()
            .map(|(setup, costs)| (setup, costs, Utc::now()))
    };
    // Also refuses a field of the wrong type, and ignores the other arguments.
    let brief: Brief = serde_json::from_value(args.clone())
        .context("goal, limits, where and done must be strings, and decided a list of strings")?;
    let task = match args.get("task") {
        None => {
            ensure!(brief.has_goal(), "call_agent needs a task or a goal");
            ""
        }
        Some(_) => cx.string("task")?,
    };
    let paths: Vec<String> = args["paths"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let access = match args.get("access") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let object = value
                .as_object()
                .context("access must be an object with edit, move and read arrays")?;
            let list = |key: &str| -> Result<Vec<String>> {
                match object.get(key) {
                    None | Some(Value::Null) => Ok(Vec::new()),
                    Some(value) => value
                        .as_array()
                        .with_context(|| format!("access.{key} must be an array of paths"))?
                        .iter()
                        .map(|item| {
                            item.as_str()
                                .map(str::to_owned)
                                .with_context(|| format!("access.{key} must be strings"))
                        })
                        .collect(),
                }
            };
            let workspace = room.workspace();
            roomia_core::access::JobAccess::declare(
                workspace.as_path(),
                list("edit")?,
                list("move")?,
                list("read")?,
            )?
        }
    };
    let expected_shell = args
        .get("expected_shell")
        .map(|value| {
            serde_json::from_value::<Vec<String>>(value.clone()).context(
                "expected_shell must be a list of command patterns, such as [\"cargo fmt*\"]",
            )
        })
        .transpose()?
        .unwrap_or_default();
    let shell_free = args
        .get("shell_free")
        .map(|_| cx.string("shell_free").map(str::to_owned))
        .transpose()?;
    let decision = (reason.is_some() || ask.session_hours.is_some()).then(|| {
        briefing::decision(
            estimate_inputs.as_ref().map(|(setup, _, _)| setup),
            ask,
            reason.as_deref(),
        )
    });
    let prompt = |room: &Room, request: &roomia_core::call_approval::Request| {
        connection.approve(room, request, write)
    };
    let full_task = brief.prompt(task);
    let result = calls::call(
        room,
        name.unwrap_or("auto"),
        task,
        calls::Options {
            brief,
            approval_prompt: (!connection.called_agent).then_some(&prompt),
            approvals: Default::default(),
            model,
            // A called agent that delegates is not a leader and gets no menu.
            leader: (!connection.called_agent).then_some(menu),
            exact: false,
            kept: None,
            model_reason,
            role_reason,
            effort_reason,
            caps_reason,
            conversation_reason,
            allow_unknown_model,
            role,
            effort,
            preset,
            max_context,
            fresh,
            estimate,
            override_quota_prediction,
            worktree,
            read_only,
            no_report: !report,
            packet: false,
            tier: cx.tier()?,
            kind: cx.kind()?,
            timeout,
            background: connection.client_call_seconds.map(|_| true).or(background),
            mcp: true,
            interactive: true,
            decision,
            continuation,
            conversation,
            from_saved,
            worker,
            plan,
            paths,
            access,
            dry_run,
            leader_session: (!connection.called_agent).then(|| connection.session.clone()),
            expected_shell,
            shell_free,
            shell_rule: true,
            extra_warnings,
        },
    );
    let result = result.map(|mut result| {
        if menu::is_menu(&result) {
            return result;
        }
        let names = Names::load();
        // A picked or kept model is only in the receipt.
        let model = args["model"]
            .as_str()
            .or_else(|| result["model"].as_str())
            .map(str::to_owned);
        if let Some((setup, costs, now)) = &estimate_inputs
            && let Some(agent) = result["agent"].as_str()
        {
            let settings = Settings::load(room.path()).ok();
            let call_defaults = roomia_core::settings::SettingsFile::load_default()
                .map(|file| file.settings().call_defaults.clone())
                .unwrap_or_default();
            let free = model.as_deref().and_then(|model| {
                (settings.as_ref()?.adapter(agent) == Some("opencode"))
                    .then(|| posture::is_free("opencode", None, Some(model)))
            });
            let model = model
                .as_deref()
                .or_else(|| settings.as_ref()?.default_model(agent, &call_defaults));
            let delegate = action_cost::Delegate {
                agent,
                name: names.show(agent),
                free,
                model,
                effort: estimated_effort
                    .or_else(|| preset?.effort_for(settings.as_ref()?.adapter(agent)?, model))
                    .or_else(|| settings.as_ref()?.effort(agent)),
            };
            let estimate = (dry_run || full_estimate)
                .then(|| action_cost::estimate(setup, costs, [delegate], &full_task, ask, *now));
            let summary = (!dry_run && result.get("cost_summary").is_none())
                .then(|| action_cost::summary(setup, costs, delegate, *now));
            if let Some(estimate) = estimate {
                result["cost_estimate"] = estimate.into();
            }
            if let Some(summary) = summary {
                result["cost_summary"] = summary.into();
            }
        }
        if let Some(agent) = result["agent"].as_str() {
            result["agent"] = names.show(agent).into();
        }
        if let Some(seconds) = connection.client_call_seconds
            && !dry_run
        {
            result["note"] = format!(
                "Runs in the background because this client stops a tool call after {seconds} seconds. \
                 Use awaitmail, then readmail and job_result."
            )
            .into();
        }
        result
    });
    if trusted || connection.sent_trust_notice.swap(true, Ordering::Relaxed) {
        return job_reply(result, false);
    }
    let notice = trust::notice(room);
    let mut result = job_reply(result.with_context(|| notice.clone()), false)?;
    let permissions = agent_roles(room)?;
    result["trust_notice"] = notice.into();
    result["ignored_settings"] = permissions["ignored_settings"].clone();
    Ok(result)
}

fn tool_backlog_approve(cx: &ToolContext<impl Fn(Option<Value>)>) -> Result<Value> {
    let (room, connection, write) = (cx.room, cx.connection, cx.write);
    human_command()?;
    let file = cx.string("file")?;
    ensure!(
        connection.ensure_trust(room, write)?,
        "{}",
        trust::notice(room)
    );
    let approved = worker::approve_with(room, file, |preview| {
        let question = format!(
            "Approve these backlog tasks in {}?\n{preview}",
            room.workspace().display()
        );
        match connection.ask(&question, write) {
            Some(answer) => Ok(answer),
            None => bail!(
                "needs approval: run roomia --room {} backlog approve {}",
                shell_quote(&room.path().to_string_lossy()),
                shell_quote(file)
            ),
        }
    })?;
    Ok(json!({"approved": approved}))
}

fn tool_handoff_done(cx: &ToolContext<impl Fn(Option<Value>)>) -> Result<Value> {
    let (room, args) = (cx.room, cx.args);
    human_command()?;
    ensure!(
        args.as_object().is_some_and(|args| args.is_empty()),
        "handoff_done takes no arguments"
    );
    let unread = unread_jobs(
        room,
        &ViewOptions {
            now: Utc::now(),
            mode: ViewMode::ReadOnly,
            progress_bytes: 0,
        },
    )?;
    if !unread.is_empty() {
        let ids = unread
            .iter()
            .map(|job| job.id.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        bail!("Finished jobs are unread ({ids}). Read and dismiss them before handoff_done.");
    }
    leader_switch::mark_ready(room)?;
    Ok(json!({"ok": true}))
}

fn tool_route(cx: &ToolContext<impl Fn(Option<Value>)>) -> Result<Value> {
    let (room, connection) = (cx.room, cx.connection);
    let task = cx.string("task")?;
    let decision = route_task(
        room,
        task,
        cx.tier()?,
        cx.kind()?.as_deref(),
        &Settings::load(room.path())?,
    )?;
    let picks: Vec<_> = decision
        .ranked
        .iter()
        .take(2)
        .map(|candidate| candidate.agent.as_str())
        .collect();
    let (ask, _) = cx.ask()?;
    let estimate = briefing::estimate(room, connection.client().as_deref(), &picks, task, ask);
    let mut value = serde_json::to_value(decision.shown(&Names::load()))?;
    if let Ok(estimate) = estimate {
        value["cost_estimate"] = estimate.into();
    }
    Ok(value)
}

fn tool_plan(cx: &ToolContext<impl Fn(Option<Value>)>) -> Result<Value> {
    let (room, args, connection) = (cx.room, cx.args, cx.connection);
    if args.get("id").is_some() {
        ensure!(
            args.get("goal").is_none() && args.get("paths").is_none(),
            "pass either id (to read a plan) or goal and paths (to propose one)"
        );
        let plan = roomia_core::plan::Plan::load(room.path(), cx.string("id")?)?;
        return crate::plan::status(room, &plan);
    }
    let paths: Vec<String> = args["paths"]
        .as_array()
        .context("paths must be an array of files or folders")?
        .iter()
        .map(|path| {
            path.as_str()
                .map(str::to_owned)
                .context("paths must be strings")
        })
        .collect::<Result<Vec<_>>>()?;
    let max_tasks = args
        .get("max_tasks")
        .map(|value| {
            value
                .as_u64()
                .and_then(|max| usize::try_from(max).ok())
                .context("max_tasks must be a positive integer")
        })
        .transpose()?;
    let client = connection.client();
    let plan = crate::plan::propose(
        room,
        crate::plan::Request {
            goal: cx.string("goal")?,
            paths: &paths,
            tier: cx.tier()?,
            kind: cx.kind()?,
            max_tasks,
            client: client.as_deref(),
        },
    )?;
    crate::plan::proposal_json(room, &plan)
}

fn tool_plan_dispatch(cx: &ToolContext<impl Fn(Option<Value>)>) -> Result<Value> {
    let (room, args, connection, write) = (cx.room, cx.args, cx.connection, cx.write);
    can_delegate()?;
    let tasks = args
        .get("tasks")
        .map(|value| {
            value
                .as_array()
                .context("tasks must be an array of task numbers")?
                .iter()
                .map(|n| {
                    n.as_u64()
                        .and_then(|n| usize::try_from(n).ok())
                        .context("tasks must be task numbers")
                })
                .collect::<Result<Vec<_>>>()
        })
        .transpose()?;
    let agents = args
        .get("agents")
        .map(|value| {
            value
                .as_object()
                .context("agents must map task numbers to agents")?
                .iter()
                .map(|(n, agent)| {
                    Ok((
                        n.parse::<usize>()
                            .with_context(|| format!("invalid task number {n:?}"))?,
                        agent
                            .as_str()
                            .context("agents must map task numbers to agent names")?
                            .to_owned(),
                    ))
                })
                .collect::<Result<_>>()
        })
        .transpose()?
        .unwrap_or_default();
    connection.ensure_trust(room, write)?;
    let prompt = |room: &Room, request: &roomia_core::call_approval::Request| {
        connection.approve(room, request, write)
    };
    crate::plan::dispatch(
        room,
        cx.string("id")?,
        crate::plan::Dispatch {
            tasks,
            agents,
            mcp: true,
            unattended: false,
            approval_prompt: (!connection.called_agent).then_some(&prompt),
        },
    )
}

fn tool_quota(cx: &ToolContext<impl Fn(Option<Value>)>) -> Result<Value> {
    let (room, args) = (cx.room, cx.args);
    let settings = Settings::load(room.path())?;
    let name = args.get("agent").map(|_| cx.string("agent")).transpose()?;
    let agents = instances::quota_instances(room.path(), &settings, name)?;
    refresh_quotas(room.path(), &room.workspace(), &settings, &agents)?;
    let refresh = args
        .get("refresh")
        .map(|value| value.as_bool().context("refresh must be a boolean"))
        .transpose()?
        .unwrap_or(false);
    let refreshed = refresh.then(|| {
        refresh_accounts(
            room.path(),
            &room.workspace(),
            &settings,
            &agents,
            name.is_some(),
            false,
        )
    });
    let now = Utc::now();
    let names = Names::load();
    let quotas: Vec<_> = instances::quotas(room.path(), &settings, &agents)?
        .into_iter()
        .map(|group| AccountQuota::with_names(group, &names))
        .collect();
    let mut reply = json!({"quotas": view_json::quotas_json(&quotas, now)});
    if let Some(lines) = refreshed {
        reply["refresh"] = json!(lines);
    }
    Ok(reply)
}

fn tool_profile_change(cx: &ToolContext<impl Fn(Option<Value>)>) -> Result<Value> {
    let (room, args, connection) = (cx.room, cx.args, cx.connection);
    ensure!(
        env::var_os("ROOMIA_ROLE").is_none(),
        "only the room's leader may change a room setting"
    );
    let by = connection.client().map_or_else(
        || "leader".to_owned(),
        |client| format!("leader ({client})"),
    );
    let value = args.get("value").context("value is required")?;
    let change = roomia_core::profile::leader::change(
        room.path(),
        cx.string("setting")?,
        roomia_core::profile::leader::value_from_json(value)?,
        cx.string("reason")?,
        &by,
    )?;
    Ok(json!({
        "changed": change,
        "log": room.path().join(roomia_core::profile::leader::LOG),
    }))
}

fn tool_session_note(cx: &ToolContext<impl Fn(Option<Value>)>) -> Result<Value> {
    let (room, args) = (cx.room, cx.args);
    ensure!(
        env::var_os("ROOMIA_ROLE").is_none(),
        "only the room's leader writes session notes"
    );
    let section = |key: &str| -> Result<Option<String>> {
        args.get(key)
            .map(|_| cx.string(key).map(str::to_owned))
            .transpose()
    };
    let sections = roomia_core::vault::LeaderSections {
        asked: section("asked")?,
        done: section("done")?,
        went_wrong: section("went_wrong")?,
        learned: section("learned")?,
        decisions: section("decisions")?,
        left: section("left")?,
    };
    Ok(json!({"path": crate::lead::session_note(room, sections)?}))
}

fn tool_vault_log(cx: &ToolContext<impl Fn(Option<Value>)>) -> Result<Value> {
    let (room, args) = (cx.room, cx.args);
    let option = |key: &str| -> Result<Option<String>> {
        args.get(key)
            .map(|_| cx.string(key).map(str::to_owned))
            .transpose()
    };
    let (agent, about, outcome, since) = (
        option("agent")?,
        option("about")?,
        option("outcome")?,
        option("since")?,
    );
    Ok(json!(vault::log(
        room,
        &roomia_core::vault::retrieve::LogFilter {
            agent: agent.as_deref(),
            about: about.as_deref(),
            outcome: outcome.as_deref(),
            since: since.as_deref(),
        },
    )?))
}

/// A call is refused once a 5 h or weekly window reads this much used. Caps in `budgets.toml`
/// are how the owner keeps a reserve; this only stops a window that is already exhausted.
const QUOTA_STOP_PERCENT: f32 = 100.0;

pub(crate) fn check_quota(quota: &Quota) -> Result<()> {
    quota.check_limited()?;
    for window in &quota.windows {
        let used = match window.used {
            Reading::Exact(value) | Reading::Estimate(value) | Reading::Range(value, _) => value,
            Reading::Limited => continue,
            Reading::Unknown => continue,
        };
        if (window.is_five_hour() || window.is_weekly()) && used >= QUOTA_STOP_PERCENT {
            let reset = window
                .resets_at
                .map_or_else(|| "unknown".into(), |time| time.to_rfc3339());
            bail!(
                "{} {} quota is {}; reset time: {reset}",
                quota.agent,
                window.name,
                window.used
            );
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StatusSection {
    Jobs,
    Chairs,
    Unread,
    Queue,
}

impl StatusSection {
    const VALID: &str = "jobs, chairs, unread, queue";

    fn parse(name: &str) -> Result<Self> {
        match name {
            "jobs" => Ok(Self::Jobs),
            "chairs" => Ok(Self::Chairs),
            "unread" => Ok(Self::Unread),
            "queue" => Ok(Self::Queue),
            other => bail!(
                "unknown section {other:?}; valid sections are: {}",
                Self::VALID
            ),
        }
    }
}

fn parse_status_sections(value: Option<&Value>) -> Result<Option<Vec<StatusSection>>> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let items = value.as_array().with_context(|| {
        format!(
            "sections must be an array of section names ({})",
            StatusSection::VALID
        )
    })?;
    items
        .iter()
        .map(|item| {
            let name = item.as_str().with_context(|| {
                format!(
                    "sections must contain only strings ({})",
                    StatusSection::VALID
                )
            })?;
            StatusSection::parse(name)
        })
        .collect::<Result<Vec<_>>>()
        .map(Some)
}

fn reading_upper_used(reading: Reading) -> Option<f32> {
    match reading {
        Reading::Exact(value) | Reading::Estimate(value) | Reading::Range(_, value) => Some(value),
        Reading::Limited => Some(100.0),
        Reading::Unknown => None,
    }
}

fn status_cap_alerts(view: &RoomView, now: DateTime<Utc>) -> Vec<Value> {
    let mut alerts = Vec::new();
    for group in &view.quotas {
        if let Some(error) = group.quota.limits.error() {
            alerts.push(json!({
                "account": group.account,
                "kind": "refused_cap",
                "message": format!("{}: invalid quota limits: {error}", group.account),
            }));
        }
        if let Some(warning) = group.quota.limits.warning() {
            alerts.push(json!({
                "account": group.account,
                "kind": "cap_warning",
                "message": format!("{}: {warning}", group.account),
            }));
        }
        let windows = instances::account_windows(&group.quota, &group.providers, now);
        for window in &windows {
            if window.resets_at.is_some_and(|reset| reset <= now) {
                continue;
            }
            if let Some(limit) = group.quota.limit_for(window) {
                if limit.reached(window.used) {
                    alerts.push(json!({
                        "account": group.account,
                        "window": window.name,
                        "kind": "refused_cap",
                        "cap": limit.cap,
                        "message": format!(
                            "{}: quota cap reached ({})",
                            group.account,
                            limit.display(window)
                        ),
                    }));
                } else if limit.ask.is_some_and(|ask| {
                    reading_upper_used(window.used).is_some_and(|used| used >= f32::from(ask))
                }) {
                    alerts.push(json!({
                        "account": group.account,
                        "window": window.name,
                        "kind": "ask_reached",
                        "ask": limit.ask,
                        "cap": limit.cap,
                        "message": format!(
                            "{}: quota ask level reached ({})",
                            group.account,
                            limit.display(window)
                        ),
                    }));
                }
            } else if matches!(window.used, Reading::Limited)
                || ((window.is_five_hour() || window.is_weekly())
                    && reading_upper_used(window.used)
                        .is_some_and(|used| used >= QUOTA_STOP_PERCENT))
            {
                alerts.push(json!({
                    "account": group.account,
                    "window": window.name,
                    "kind": "refused_cap",
                    "message": format!(
                        "{}: {} quota is {}",
                        group.account, window.name, window.used
                    ),
                }));
            }
        }
    }
    alerts
}

fn status_warnings(room: &Room, view: &RoomView, cap_alerts: &[Value]) -> Vec<String> {
    let mut warnings = Vec::new();
    if !view.trusted {
        warnings.push(trust::notice(room));
    }
    for alert in cap_alerts {
        if alert["kind"] == "refused_cap"
            && let Some(message) = alert["message"].as_str()
        {
            warnings.push(message.to_owned());
        }
    }
    let mut seen = HashSet::new();
    let mut blocked = 0usize;
    let mut failed = 0usize;
    for job in view.jobs.iter().chain(view.unread.iter()) {
        if !seen.insert(job.id.as_str()) {
            continue;
        }
        match job.status {
            Status::Blocked => blocked += 1,
            Status::Failed | Status::Timeout => failed += 1,
            Status::LimitHit | Status::StoppedAtLimit => {
                warnings.push(format!("{}: stopped or refused at limit", job.id));
            }
            _ => {}
        }
        for warning in &job.warnings {
            warnings.push(format!("{}: {warning}", job.id));
        }
        if let Ok(raw) = std::fs::read(room.path().join("jobs").join(format!("{}.json", job.id)))
            && let Ok(record) = serde_json::from_slice::<Value>(&raw)
            && let Some(reason) = record["role_downgraded"].as_str()
        {
            warnings.push(format!("{}: role downgraded ({reason})", job.id));
        }
    }
    if blocked > 0 || failed > 0 {
        let mut parts = Vec::new();
        if blocked > 0 {
            parts.push(format!(
                "{blocked} blocked {}",
                if blocked == 1 { "job" } else { "jobs" }
            ));
        }
        if failed > 0 {
            parts.push(format!(
                "{failed} failed {}",
                if failed == 1 { "job" } else { "jobs" }
            ));
        }
        warnings.push(parts.join(", "));
    }
    if let Some(issue) = &view.leader_issue {
        warnings.push(issue.clone());
    }
    for issue in &view.account_issues {
        warnings.push(format!("{}: {}", issue.account, issue.error));
    }
    warnings
}

fn room_status(
    room: &Room,
    compact: bool,
    n: usize,
    sections: Option<&[StatusSection]>,
) -> Result<Value> {
    let now = Utc::now();
    // Refresh reconciles and reads the jobs under the same lock.
    let view = RoomView::build(
        room,
        &ViewOptions {
            mode: ViewMode::Refresh,
            now,
            progress_bytes: 0,
        },
    )?;
    if let Some(sections) = sections {
        let mut reply = Map::new();
        for section in sections {
            match section {
                StatusSection::Jobs => {
                    let jobs: Vec<_> = view
                        .jobs
                        .iter()
                        .filter(|job| !compact || job.status.pending())
                        .map(view_json::job_entry)
                        .collect();
                    reply.insert("jobs".into(), json!(jobs));
                }
                StatusSection::Chairs => {
                    reply.insert("chairs".into(), json!(view.chairs.total));
                }
                StatusSection::Unread => {
                    let unread: Vec<_> = view
                        .unread
                        .iter()
                        .take(10)
                        .map(|job| view_json::unread_entry(job, now))
                        .collect();
                    reply.insert("unread_jobs".into(), json!(unread));
                }
                StatusSection::Queue => {
                    let merge_queue = match &view.merge_queue {
                        Ok(queue) => json!(queue),
                        Err(error) => json!({"error": error}),
                    };
                    reply.insert("merge_queue".into(), merge_queue);
                }
            }
        }
        let cap_alerts = status_cap_alerts(&view, now);
        let warnings = status_warnings(room, &view, &cap_alerts);
        reply.insert("cap_alerts".into(), json!(cap_alerts));
        reply.insert("warnings".into(), json!(warnings));
        return Ok(Value::Object(reply));
    }
    let mut permissions = agent_roles(room)?;
    permissions
        .as_object_mut()
        .expect("agent status is an object")
        .extend(view_json::status_fields(&view, compact, now));
    if compact {
        permissions["board_path"] = json!(room.path().join("board.md"));
        permissions["minutes_path"] = json!(room.path().join("minutes.md"));
        permissions["unread_jobs"] = json!(
            view.unread
                .iter()
                .take(10)
                .map(|job| view_json::unread_entry(job, now))
                .collect::<Vec<_>>()
        );
    } else {
        permissions["board"] = room.read_board()?.into();
        permissions["minutes"] = room.recent_minutes(n)?.into();
    }
    Ok(permissions)
}

#[cfg(test)]
mod status_tests;

#[cfg(test)]
mod tests {
    #[test]
    fn job_reply_keeps_the_merge_excerpt_and_clips_other_previews() -> Result<()> {
        let excerpt = "é".repeat(merge_queue::EXCERPT_CHARS);
        let original = json!({
            "text": "a".repeat(4001),
            "warning": "b".repeat(1201),
            "error": "c".repeat(2001),
            "worktree_merge_blocked": true,
            "merge": {"state": "tests_failed", "excerpt": excerpt},
        });
        let compact = job_reply(Ok(original.clone()), false)?;
        assert_eq!(compact["merge"]["excerpt"], excerpt);
        for field in ["text", "warning", "error"] {
            assert!(
                compact[field]
                    .as_str()
                    .unwrap()
                    .contains("1 characters omitted")
            );
        }
        assert!(compact["full_result"].is_string());
        assert_eq!(job_reply(Ok(original.clone()), true)?, original);
        Ok(())
    }

    #[test]
    fn job_reply_emits_retained_worktree_recovery_once_and_keeps_failure_reason() -> Result<()> {
        let path = "/tmp/roomia-worktrees/job-a/checkout";
        let recovery = format!(
            "Job worktree retained at '{path}' on 'roomia/job/a'.\n\
             Inspect it with `git -C '{path}' status`."
        );
        let blocked = json!({
            "status": "blocked",
            "error": "tests failed: 2 failures in mcp",
            "warning": format!("Automatic merge blocked: tests failed\n{recovery}"),
            "workspace_warning": recovery,
            "warnings": [recovery, "low quota on codex"],
            "worktree_merge_blocked": true,
            "merge": {
                "state": "tests_failed",
                "reason": "tests failed",
                "recovery": recovery,
            },
        });
        for full in [false, true] {
            let reply = job_reply(Ok(blocked.clone()), full)?;
            let serialized = serde_json::to_string(&reply)?;
            assert_eq!(
                serialized.matches(RETAINED_WORKTREE_PREFIX).count(),
                1,
                "full={full}: {reply:#}"
            );
            assert_eq!(reply["merge"]["recovery"], recovery);
            assert_eq!(reply["warning"], "Automatic merge blocked: tests failed");
            assert!(reply.get("workspace_warning").is_none());
            assert_eq!(reply["warnings"], json!(["low quota on codex"]));
            assert_eq!(reply["error"], "tests failed: 2 failures in mcp");
        }
        Ok(())
    }

    #[test]
    fn job_reply_keeps_distinct_worktrees_and_never_alters_error_text() -> Result<()> {
        let recovery_a = "Job worktree retained at '/tmp/wt/a' on 'roomia/job/a'.\n\
                          Inspect it with `git -C '/tmp/wt/a' status`.";
        let recovery_b = "Job worktree retained at '/tmp/wt/b' on 'roomia/job/b'.\n\
                          Inspect it with `git -C '/tmp/wt/b' status`.";
        let two_worktrees = json!({
            "status": "blocked",
            "error": "merge conflict in Cargo.toml",
            "warning": format!("Automatic merge blocked: conflict\n{recovery_b}"),
            "merge": {
                "state": "conflict",
                "recovery": recovery_a,
            },
        });
        let reply = job_reply(Ok(two_worktrees), false)?;
        let serialized = serde_json::to_string(&reply)?;
        assert_eq!(serialized.matches(RETAINED_WORKTREE_PREFIX).count(), 2);
        assert_eq!(reply["merge"]["recovery"], recovery_a);
        assert!(reply["warning"].as_str().unwrap().contains("/tmp/wt/b"));
        assert_eq!(reply["error"], "merge conflict in Cargo.toml");

        let error_with_recovery = format!("{recovery_a}: codex exited with status 1");
        let failed = json!({
            "status": "failed",
            "error": error_with_recovery,
            "workspace_warning": recovery_a,
        });
        let reply = job_reply(Ok(failed), false)?;
        assert_eq!(reply["error"], error_with_recovery);
        assert!(reply.get("workspace_warning").is_none());
        Ok(())
    }

    #[test]
    fn room_status_includes_the_merge_queue_in_both_modes() {
        crate::with_test_home(
            "mcp::tests::room_status_includes_the_merge_queue_in_both_modes",
            |home| {
                let room = Room::init(home.join("room")).unwrap();
                let connection = Connection {
                    called_agent: true,
                    ..Connection::default()
                };
                for compact in [false, true] {
                    let params = json!({"name": "room_status", "arguments": {"compact": compact}});
                    let status = call_tool(&room, &params, &connection, &|_| {}).unwrap();
                    assert_eq!(
                        status["merge_queue"],
                        json!({
                            "length": 0, "testing": null, "parked": [],
                            "landed_outside_count": 0, "job_records": 0,
                            "landed_outside_share": null,
                        })
                    );
                    assert!(!home.join("state/roomia/workspaces").exists());
                }
            },
        );
    }

    fn finished_fixture(room: &Room, id: &str) {
        use std::fs;
        let jobs = room.path().join("jobs");
        fs::create_dir_all(&jobs).unwrap();
        let now = Utc::now();
        let record = json!({
            "id": id, "agent": "codex", "status": "done", "background": true,
            "started": now - chrono::TimeDelta::minutes(2), "finished": now,
            "result": {"text": "done"}, "pid": 0, "chair": null, "model": null,
            "effort": null, "role": null, "estimate": null, "timeout_seconds": null,
            "hard_timeout_seconds": null, "seen_at": null, "violation": null,
            "task": "t", "session": null, "error": null,
        });
        fs::write(jobs.join(format!("{id}.json")), record.to_string()).unwrap();
        fs::write(jobs.join(format!("{id}.md")), "all done").unwrap();
    }

    fn unread(room: &Room) -> usize {
        Jobs::new(room).overview_with_unread().unwrap().1.len()
    }

    fn ask(room: &Room, tool: &str, arguments: Value, delivered: bool) {
        let connection = Connection::default();
        let request = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": tool, "arguments": arguments},
        });
        dispatch(room, request, &connection, &|_| delivered);
    }

    #[test]
    fn a_result_is_seen_only_after_the_reply_is_written() {
        crate::with_test_home(
            "mcp::tests::a_result_is_seen_only_after_the_reply_is_written",
            |home| {
                let room = Room::init(home.join("room")).unwrap();
                finished_fixture(&room, "dlv1");
                let written = std::cell::Cell::new(false);
                let connection = Connection::default();
                let request = json!({
                    "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                    "params": {"name": "job_result", "arguments": {"id": "id dlv1"}},
                });
                dispatch(&room, request, &connection, &|reply| {
                    // The result is built and being written, yet still unread.
                    assert_eq!(unread(&room), 1);
                    written.set(reply.is_some());
                    true
                });
                assert!(written.get());
                assert_eq!(unread(&room), 0);
            },
        );
    }

    #[test]
    fn a_failed_write_leaves_the_result_unread() {
        crate::with_test_home(
            "mcp::tests::a_failed_write_leaves_the_result_unread",
            |home| {
                let room = Room::init(home.join("room")).unwrap();
                finished_fixture(&room, "dlv2");
                finished_fixture(&room, "dlv3");
                roomia_core::jobs::Jobs::new(&room)
                    .sync_events(true)
                    .unwrap();
                roomia_core::leader_mail::read_text(room.path()).unwrap();
                ask(&room, "job_result", json!({"id": "id dlv2"}), false);
                ask(&room, "job_result", json!({"id": "id dlv3"}), false);
                assert_eq!(unread(&room), 2);
                // A retry after the failure still delivers both.
                ask(&room, "job_result", json!({"id": "id dlv2"}), true);
                ask(&room, "job_result", json!({"id": "id dlv3"}), true);
                assert_eq!(unread(&room), 0);
            },
        );
    }

    #[test]
    fn an_unread_mail_gate_answer_to_a_tool_call_is_sent_as_it_is() {
        crate::with_test_home(
            "mcp::tests::an_unread_mail_gate_answer_to_a_tool_call_is_sent_as_it_is",
            |home| {
                use roomia_core::mailbox::Envelope;
                let room = Room::init(home.join("room")).unwrap();
                // The gate is on unless ROOMIA_MAIL_GATE is off, and with_test_home clears the
                // environment, so it fires here.
                let mailbox = leader_mail::open(room.path()).unwrap();
                assert_eq!(mailbox.deliver(Envelope::new("a job finished")).unwrap(), 1);

                let connection = Connection::default();
                let request = json!({
                    "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                    "params": {
                        "name": "job_status",
                        "arguments": {"id": "id gate1"},
                    },
                });
                let reply = std::cell::RefCell::new(Value::Null);
                dispatch(&room, request, &connection, &|written| {
                    *reply.borrow_mut() = written.unwrap();
                    true
                });
                let text = reply.borrow()["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                assert!(
                    text.starts_with(
                        "Your call to job_status was not run because you had unread mail"
                    ),
                    "{text}"
                );
                assert!(text.contains("a job finished"), "{text}");
                assert_eq!(mailbox.mark().unwrap(), 1);
            },
        );
    }

    #[test]
    fn provisional_mail_is_read_only_after_the_reply_carrying_it_is_written() {
        crate::with_test_home(
            "mcp::tests::provisional_mail_is_read_only_after_the_reply_carrying_it_is_written",
            |home| {
                use roomia_core::mailbox::Envelope;
                let room = Room::init(home.join("room")).unwrap();
                let mailbox = leader_mail::open(room.path()).unwrap();
                let mut mail = Envelope::new("1 provisional result");
                mail.provisional.push("j1 provisional: add docs".into());
                assert_eq!(mailbox.deliver(mail).unwrap(), 1);

                // One call that works and one that fails.
                for (name, arguments, fails) in [
                    ("job_status", json!({}), false),
                    ("job_result", json!({"id": "id none"}), true),
                ] {
                    let request = json!({
                        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                        "params": {"name": name, "arguments": arguments},
                    });
                    let reply = std::cell::RefCell::new(Value::Null);
                    dispatch(&room, request, &Connection::default(), &|written| {
                        *reply.borrow_mut() = written.unwrap();
                        false
                    });
                    let reply = reply.into_inner();
                    let text = reply["result"]["content"][0]["text"].as_str().unwrap();
                    assert_eq!(reply["result"]["isError"], fails, "{text}");
                    assert!(text.contains("j1 provisional: add docs"), "{text}");
                    assert!(!text.contains("was not run"), "{text}");
                    assert_eq!(mailbox.mark().unwrap(), 0);
                }

                // Mail that arrives while the reply is being written is not in it: it stays
                // unread.
                let request = json!({
                    "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                    "params": {"name": "job_status", "arguments": {}},
                });
                dispatch(&room, request, &Connection::default(), &|_| {
                    mailbox.deliver(Envelope::new("a job finished")).unwrap();
                    true
                });
                assert_eq!(mailbox.mark().unwrap(), 1);
                let rest = leader_mail::read_text(room.path()).unwrap();
                assert!(rest.contains("a job finished"), "{rest}");
                assert!(!rest.contains("j1 provisional"), "{rest}");
            },
        );
    }

    #[test]
    fn the_inbox_groups_a_spend_backlog_without_skipping_jobs() {
        let at = Utc::now();
        let rise = roomia_core::spend::Unexplained {
            account: "codex".into(),
            window: "5 h".into(),
            from: at - chrono::Duration::minutes(1),
            to: at,
            before: 10.0,
            after: 14.0,
        };
        let mut spend = events::spend(&[&rise], str::to_owned).remove(0);
        spend.seq = 1;
        let mut job = spend.clone();
        job.kind = events::Kind::Finished;
        job.job = Some("inb1".into());
        job.seq = 2;
        let mut unread = vec![spend.clone(), job.clone()];
        for seq in 3..=200 {
            spend.seq = seq;
            unread.push(spend.clone());
        }
        job.seq = 201;
        job.job = Some("inb2".into());
        unread.push(job);
        let inbox = roomia_core::jobs::Inbox {
            last_seq: 201,
            unread,
            ..Default::default()
        };
        let reply = inbox_reply(inbox, 2).unwrap();
        let rows = reply["events"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["job"], "inb1");
        assert_eq!(rows[1]["seq"], 200);
        assert!(rows[1]["line"].as_str().unwrap().ends_with("(199 rises)"));
        assert_eq!(reply["through_seq"], 200);
        assert_eq!(reply["more"], true);
    }

    #[test]
    fn the_inbox_cursor_moves_only_after_the_reply_is_written() {
        crate::with_test_home(
            "mcp::tests::the_inbox_cursor_moves_only_after_the_reply_is_written",
            |home| {
                let room = Room::init(home.join("room")).unwrap();
                // Written straight to disk, as an older binary would: the inbox logs it.
                finished_fixture(&room, "inb1");
                let footer = Jobs::new(&room).inbox(true).unwrap().footer(Utc::now());
                assert!(footer.unwrap().starts_with("1 unread (inb1 done)"));
                ask(&room, "inbox", json!({}), false);
                assert_eq!(events::cursor(room.path()), 0);
                let connection = Connection::default();
                let request = json!({
                    "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                    "params": {"name": "inbox", "arguments": {}},
                });
                let reply = std::cell::RefCell::new(Value::Null);
                dispatch(&room, request, &connection, &|written| {
                    // The events are built and being written, yet not delivered.
                    assert_eq!(events::cursor(room.path()), 0);
                    *reply.borrow_mut() = written.unwrap();
                    true
                });
                let text = reply.borrow()["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                let reply: Value = serde_json::from_str(&text).unwrap();
                assert_eq!(reply["events"][0]["job"], "inb1");
                assert_eq!(reply["events"][0]["kind"], "finished");
                assert!(reply.get("inbox").is_none());
                assert_eq!(events::cursor(room.path()), 1);
                // Delivered is not read: the result stays unread for job_result.
                assert_eq!(unread(&room), 1);
                let inbox = Jobs::new(&room).inbox(true).unwrap();
                assert!(inbox.unread.is_empty() && inbox.footer(Utc::now()).is_none());
                assert_eq!(events::load(room.path()).len(), 1);
            },
        );
    }

    #[test]
    fn a_reply_that_delivers_a_result_leaves_it_out_of_its_footer() {
        crate::with_test_home(
            "mcp::tests::a_reply_that_delivers_a_result_leaves_it_out_of_its_footer",
            |home| {
                let room = Room::init(home.join("room")).unwrap();
                finished_fixture(&room, "inb4");
                finished_fixture(&room, "inb5");
                let connection = Connection::default();
                let request = json!({
                    "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                    "params": {"name": "job_result", "arguments": {"id": "id inb4"}},
                });
                let footer = std::cell::RefCell::new(Value::Null);
                dispatch(&room, request, &connection, &|written| {
                    let written = written.unwrap();
                    let text = written["result"]["content"][0]["text"].as_str().unwrap();
                    *footer.borrow_mut() =
                        serde_json::from_str::<Value>(text).unwrap()["inbox"].clone();
                    true
                });
                let footer = footer.borrow().as_str().unwrap().to_owned();
                assert!(footer.starts_with("1 unread (inb5 done)"), "{footer}");
            },
        );
    }

    #[test]
    fn a_read_result_leaves_the_inbox_as_already_delivered() {
        crate::with_test_home(
            "mcp::tests::a_read_result_leaves_the_inbox_as_already_delivered",
            |home| {
                let room = Room::init(home.join("room")).unwrap();
                finished_fixture(&room, "inb2");
                finished_fixture(&room, "inb3");
                Jobs::new(&room).sync_events(true).unwrap();
                roomia_core::leader_mail::read_text(room.path()).unwrap();
                ask(&room, "job_result", json!({"id": "id inb2"}), true);
                let inbox = Jobs::new(&room).inbox(true).unwrap();
                assert_eq!(inbox.already_delivered, ["inb2"]);
                assert_eq!(inbox.unread.len(), 1);
                assert_eq!(inbox.unread[0].job.as_deref(), Some("inb3"));
                assert_eq!(inbox.last_seq, 2);
            },
        );
    }

    #[test]
    fn a_closed_pipe_leaves_the_result_unread() {
        struct Closed;
        impl Write for Closed {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
        }
        crate::with_test_home(
            "mcp::tests::a_closed_pipe_leaves_the_result_unread",
            |home| {
                let room = Room::init(home.join("room")).unwrap();
                finished_fixture(&room, "dlv4");
                let input = br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"job_result","arguments":{"id":"id dlv4"}}}
"#;
                let served = serve(&room, &input[..], Closed, false);
                assert!(served.is_err());
                assert_eq!(unread(&room), 1);
            },
        );
    }

    #[test]
    fn a_panicking_request_gets_an_error_reply_and_the_server_goes_on() {
        let replies = std::cell::RefCell::new(Vec::new());
        let send = |reply: Option<Value>| {
            replies.borrow_mut().extend(reply);
            true
        };
        let held = Mutex::new(0);
        guarded(Some(json!(7)), &send, || {
            let _guard = held.lock().unwrap();
            panic!("boom");
        });
        // A notification has no id to answer.
        guarded(None, &send, || panic!("quiet"));
        guarded(Some(json!(8)), &send, || {});
        let replies = replies.into_inner();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0]["id"], 7);
        assert_eq!(replies[0]["error"]["code"], -32603);
        assert_eq!(replies[0]["error"]["message"], "Internal error: boom");
        // The lock the panic poisoned still serves later requests.
        assert!(held.is_poisoned());
        *lock(&held) += 1;
        assert_eq!(*lock(&held), 1);
    }

    #[test]
    fn calling_the_leaders_own_account_warns_without_requiring_a_reason() {
        let own = vec!["claude2".to_owned()];
        let settings = Settings::default();
        let names = Names::default();
        let check =
            |own: &[String], called| super::own_account_warning(own, &settings, &names, called);
        assert_eq!(
            check(&own, "claude2"),
            Some("this call spends the leader's own quota")
        );
        assert_eq!(check(&own, "copilot"), None);
        assert_eq!(check(&[], "claude2"), None);
    }

    #[test]
    fn calling_the_leaders_own_account_by_its_chosen_name_warns() {
        let own = vec!["claude2".to_owned()];
        let names = Names::from_pairs([("claude2", "work")]);
        assert_eq!(
            super::own_account_warning(&own, &Settings::default(), &names, "work"),
            Some("this call spends the leader's own quota")
        );
        // A room instance by that name wins over the account name, as in `call`.
        let settings =
            Settings::parse_at("[work]\nadapter = 'codex'\n", std::path::Path::new(".")).unwrap();
        assert_eq!(
            super::own_account_warning(&own, &settings, &names, "work"),
            None
        );
    }

    use super::*;
    use roomia_core::quota::Window;

    #[test]
    fn posture_replies_are_written_in_the_order_they_are_assessed() {
        crate::with_test_home(
            "mcp::tests::posture_replies_are_written_in_the_order_they_are_assessed",
            |home| check_posture_reply_order(home).unwrap(),
        );
    }

    fn check_posture_reply_order(home: &std::path::Path) -> Result<()> {
        use std::{
            fs,
            sync::mpsc::{self, RecvTimeoutError},
            time::Duration,
        };

        let room = Room::init(home.join("room"))?;
        let connection = Connection::default();
        connection.initialized.store(true, Ordering::Relaxed);
        let config = room.path().join("room.toml");
        fs::write(&config, "[posture]\nmode = 'balanced'\n")?;
        let request = |id| {
            json!({"id": id, "jsonrpc": "2.0", "method": "tools/call", "params": {
                "name": "job_status", "arguments": {}
            }})
        };
        let (entered, waiting) = mpsc::channel();
        let (release, gated) = mpsc::channel();
        let (written, replies) = mpsc::channel();
        thread::scope(|scope| -> Result<()> {
            let first = written.clone();
            let room = &room;
            let connection = &connection;
            scope.spawn(move || {
                dispatch(room, request(1), connection, &|reply| {
                    entered.send(()).unwrap();
                    if gated.recv().is_ok() {
                        first.send(reply.unwrap()).unwrap();
                    }
                    true
                });
            });
            let pending = (|| -> Result<_> {
                waiting.recv_timeout(Duration::from_secs(5))?;
                fs::write(&config, "[posture]\nmode = 'conserve'\n")?;
                scope.spawn(move || {
                    dispatch(room, request(2), connection, &|reply| {
                        written.send(reply.unwrap()).unwrap();
                        true
                    });
                });
                Ok(replies.recv_timeout(Duration::from_millis(100)))
            })();
            let _ = release.send(());
            assert!(matches!(pending?, Err(RecvTimeoutError::Timeout)));
            let first = replies.recv_timeout(Duration::from_secs(5))?;
            let second = replies.recv_timeout(Duration::from_secs(5))?;
            assert_eq!(first["id"], 1);
            assert_eq!(second["id"], 2);
            let content = |reply: Value| -> Result<Value> {
                Ok(serde_json::from_str(
                    reply["result"]["content"][0]["text"].as_str().unwrap(),
                )?)
            };
            assert!(
                content(first)?["posture"]
                    .as_str()
                    .unwrap()
                    .starts_with("Posture balanced")
            );
            assert!(
                content(second)?["posture"]
                    .as_str()
                    .unwrap()
                    .starts_with("Posture now conserve, was balanced")
            );
            Ok(())
        })
    }

    #[test]
    fn the_posture_reminder_is_a_field_on_objects_and_a_last_line_elsewhere() {
        let line = || Some("Posture now conserve, was balanced (5h 85% used): x.".to_owned());
        let (text, error) = reply_text(Ok(json!({"id": "a"})), line(), None, Vec::new());
        assert!(!error);
        assert_eq!(
            serde_json::from_str::<Value>(&text).unwrap()["posture"],
            line().unwrap()
        );
        let (text, _) = reply_text(Ok("table".into()), line(), None, Vec::new());
        assert_eq!(text, format!("table\n\n{}", line().unwrap()));
        let (text, error) = reply_text(
            Err(anyhow::anyhow!("quota reached")),
            line(),
            None,
            Vec::new(),
        );
        assert!(error && text.starts_with("quota reached\n\nPosture now conserve"));
        assert_eq!(
            reply_text(Ok("table".into()), None, None, Vec::new()),
            ("table".into(), false)
        );
    }

    #[test]
    fn quota_json_names_range_units() {
        let now = Utc::now();
        let quota = Quota {
            agent: "agy".into(),
            windows: vec![Window {
                name: "Weekly".into(),
                used: Reading::Range(80.0, 90.0),
                resets_at: None,
                read_at: Some(now),
                credits: None,
            }],
            limits: Default::default(),
            plan: None,
            error: None,
        };
        assert_eq!(
            view_json::quota_json(&quota, now)["windows"][0]["used"],
            json!({"kind": "range", "used_percent_low": 80.0, "used_percent_high": 90.0, "estimate": true})
        );
    }

    #[test]
    fn quota_json_reports_local_reset_and_stale_reading() {
        let now = DateTime::from_timestamp_secs(1_800_000_000).unwrap();
        let reset = now + chrono::TimeDelta::hours(3);
        let quota = Quota {
            agent: "codex".into(),
            windows: vec![Window {
                name: "5 h".into(),
                used: Reading::Exact(70.0),
                resets_at: Some(reset),
                read_at: Some(now - chrono::TimeDelta::hours(2)),
                credits: None,
            }],
            limits: Default::default(),
            plan: None,
            error: None,
        };
        let value = view_json::quota_json(&quota, now);
        let window = &value["windows"][0];
        assert_eq!(window["resets_at"], json!(reset));
        assert_eq!(
            window["resets_at_local"],
            json!(reset.with_timezone(&Local))
        );
        assert_eq!(window["resets_in"], 10_800);
        let display = window["display"].as_str().unwrap();
        assert!(display.contains(&format!("resets {} local", posture::reset_time(reset, now))));
        assert!(display.contains("stale reading"));
        assert_eq!(window["stale"], true);
    }

    #[test]
    fn ninety_second_reading_is_displayed_stale_but_not_warned_for_refresh() {
        let now = DateTime::from_timestamp_secs(1_800_000_000).unwrap();
        let quota = Quota {
            agent: "codex".into(),
            windows: vec![Window {
                name: "5 h".into(),
                used: Reading::Exact(40.0),
                resets_at: Some(now + chrono::TimeDelta::hours(3)),
                read_at: Some(now - chrono::TimeDelta::seconds(90)),
                credits: None,
            }],
            limits: Default::default(),
            plan: None,
            error: None,
        };
        assert!(quota.call_warnings(None, None, now).is_empty());
        let value = view_json::quota_json(&quota, now);
        let window = &value["windows"][0];
        assert_eq!(window["age_seconds"], 90);
        assert_eq!(window["stale"], true);
        assert!(
            window["display"]
                .as_str()
                .unwrap()
                .contains("stale reading")
        );
    }

    #[test]
    fn quota_range_uses_the_low_end() {
        let mut quota = Quota {
            agent: "agy".into(),
            windows: vec![Window {
                name: "Weekly".into(),
                used: Reading::Range(99.9, 100.0),
                resets_at: None,
                read_at: None,
                credits: None,
            }],
            limits: Default::default(),
            plan: None,
            error: None,
        };
        assert!(check_quota(&quota).is_ok());
        quota.windows[0].used = Reading::Range(100.0, 100.0);
        assert!(
            check_quota(&quota)
                .unwrap_err()
                .to_string()
                .contains("reset time: unknown")
        );
        quota.windows[0].used = Reading::Unknown;
        assert!(check_quota(&quota).is_ok());
    }

    #[test]
    fn check_quota_checks_family_five_hour_windows() {
        let quota = Quota {
            agent: "agy".into(),
            windows: vec![Window {
                name: "5 h Gemini".into(),
                used: Reading::Exact(100.0),
                resets_at: None,
                read_at: None,
                credits: None,
            }],
            limits: Default::default(),
            plan: Some("AI Pro or Ultra".into()),
            error: None,
        };
        assert!(
            check_quota(&quota)
                .unwrap_err()
                .to_string()
                .contains("5 h Gemini quota is")
        );
    }
}
