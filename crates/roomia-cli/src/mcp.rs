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

mod call_agent;
mod connection;
mod elicitation;
mod handlers;
mod instructions;
mod reply;
pub(crate) mod server_log;
mod status;
mod tool_calls;
mod tools;
use call_agent::*;
use connection::*;
use elicitation::Elicitation;
use handlers::*;
use instructions::*;
use reply::*;
use status::*;
use tool_calls::*;

pub(crate) use instructions::{startup_sections, startup_sections_for};
pub(crate) use status::check_quota;
pub(crate) use tools::tools;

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

#[cfg(test)]
mod status_tests;

#[cfg(test)]
mod tests {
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

    use super::*;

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
}
