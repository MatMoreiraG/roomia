//! Claude Code's channel for finished-job notices: `roomia mcp --claude-channel`, started by
//! `roomia lead` for a Claude Code leader, sends `notifications/claude/channel` events listing
//! background jobs that finished.

use std::{
    collections::HashSet,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};
use roomia_core::{
    jobs::Jobs,
    room::Room,
    view::{self, Mode, Options},
};
use serde_json::{Value, json};

const POLL_INTERVAL: Duration = Duration::from_millis(250);
const BATCH_WINDOW: Duration = Duration::from_millis(750);

/// The hidden `roomia mcp` option that turns the channel on.
pub(crate) const FLAG: &str = "--claude-channel";

#[derive(clap::Args, Debug)]
pub(crate) struct Flags {
    #[arg(long, hide = true)]
    pub(crate) claude_channel: bool,
}

/// Only Claude Code takes the channel.
pub(crate) fn client_takes_it(client: Option<&str>) -> bool {
    client == Some("claude-code")
}

/// The server capability that declares the channel.
pub(crate) fn capability() -> Value {
    json!({"claude/channel": {}})
}

/// The leader instruction when the channel is on.
pub(crate) const INSTRUCTION: &str = "\nWhen Claude Code loads Roomia as a channel, its events list finished background job IDs and statuses. Read a result with job_result using the selector 'id <job ID>'.";

pub(crate) fn watch(
    room: &Room,
    closed: &AtomicBool,
    started: DateTime<Utc>,
    write: &impl Fn(Option<Value>),
) {
    let jobs = Jobs::new(room);
    let mut notified = HashSet::new();
    let mut first_scan = true;
    let mut deadline = None;
    while !closed.load(Ordering::Relaxed) {
        let unread = view::unread_jobs(
            room,
            &Options {
                now: Utc::now(),
                mode: Mode::ReadOnly,
                progress_bytes: 0,
            },
        );
        if let Ok(unread) = unread {
            if first_scan {
                // A dead runner has no recorded finish time. The read-only view uses the
                // scan time for its projection, so ignore dead runners from before startup.
                notified.extend(
                    unread
                        .iter()
                        .filter(|job| job.stale && !job.handoff)
                        .map(|job| job.id.clone()),
                );
                first_scan = false;
            }
            let ready = unread
                .into_iter()
                .filter(|job| {
                    job.finished.is_some_and(|finished| finished > started)
                        && !notified.contains(&job.id)
                        && !jobs.actively_waited_on(&job.id)
                })
                .collect::<Vec<_>>();
            if !ready.is_empty() {
                deadline.get_or_insert_with(|| Instant::now() + BATCH_WINDOW);
            }
            if deadline.is_some_and(|time| Instant::now() >= time) {
                deadline = None;
                // Use the latest view so jobs read or dismissed during the batch disappear.
                if !ready.is_empty() && !closed.load(Ordering::Relaxed) {
                    let mut content = String::from("Background jobs finished:");
                    for job in ready {
                        let status = json!(job.status);
                        let status = status.as_str().expect("job status is a string");
                        content.push_str(&format!("\n{}: {}", job.id, status.replace('_', " ")));
                        notified.insert(job.id);
                    }
                    write(Some(json!({
                        "jsonrpc": "2.0",
                        "method": "notifications/claude/channel",
                        "params": {"content": content},
                    })));
                }
            }
        }
        thread::park_timeout(POLL_INTERVAL);
    }
}
