use super::{CallMetrics, Config, Usage};
use crate::call_policy::Continue;
use crate::call_policy::OnMaxContext;
use crate::call_policy::SessionOptions;
use crate::jobs::FreshSession;
use crate::jobs::Jobs;
use crate::room::CostEntry;
use crate::room::Room;
use crate::room::atomic_write;
use crate::worker_folders;
use anyhow::Result;
use roomia_platform::fs::FileLock as _;
use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

/// Result of checking whether a `continue` call exceeds `max_context` and starts a fresh session
/// instead of resuming the previous one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MaxContextFresh {
    pub fresh: FreshSession,
    pub compaction_unavailable: bool,
}

impl MaxContextFresh {
    pub fn warning(self) -> String {
        fresh_session_warning(self.fresh, self.compaction_unavailable)
    }

    /// Why a `continue` naming a job is refused until the caller says which way to go on (#375).
    pub fn refusal(self) -> String {
        let FreshSession {
            last_context,
            max_context,
        } = self.fresh;
        let compaction = if self.compaction_unavailable {
            "Requested CLI compaction is unavailable at this limit. "
        } else {
            ""
        };
        format!(
            "{compaction}The last context of this session ({last_context} tokens) exceeds max_context ({max_context}); no job was started. Pass `max_context: <number>` of at least {last_context} (CLI --max-context) to keep the session, or `fresh: true` (CLI --fresh) to start again with a summary."
        )
    }
}

/// Warning emitted when a `continue` call starts a fresh session because the previous session's
/// last context passed `max_context`.
pub fn fresh_session_warning(fresh: FreshSession, compaction_unavailable: bool) -> String {
    let FreshSession {
        last_context,
        max_context,
    } = fresh;
    if compaction_unavailable {
        format!(
            "Requested CLI compaction is unavailable at this limit. Started a fresh session with a summary because the last context ({last_context} tokens) exceeded max_context ({max_context}). To keep the session, raise max_context or use a larger preset."
        )
    } else {
        format!(
            "Started a fresh session with a summary because the last context ({last_context} tokens) exceeded max_context ({max_context}). To keep the session, raise max_context, use a larger preset, or set on_max_context = \"compact\"."
        )
    }
}

pub(super) fn can_compact(room: &Room, adapter: &str, max_context: u64, config: &Config) -> bool {
    adapter == "codex"
        || adapter == "claude"
            && crate::adapters::claude::supports_compact(room, max_context, config)
}

pub(crate) fn check_max_context(
    last_context: Option<u64>,
    options: &SessionOptions,
    compact_available: bool,
) -> Option<MaxContextFresh> {
    if options.max_context == 0 {
        return None;
    }
    let last_context = last_context.filter(|&size| size > options.max_context)?;
    let compaction_unavailable = match options.on_max_context {
        OnMaxContext::Compact if compact_available => return None,
        OnMaxContext::Compact => true,
        OnMaxContext::FreshSummary => false,
    };
    Some(MaxContextFresh {
        fresh: FreshSession {
            last_context,
            max_context: options.max_context,
        },
        compaction_unavailable,
    })
}

pub(super) fn resolve_resume_session(
    jobs: &Jobs,
    agent: &str,
    adapter: &str,
    config: &Config,
    costs: &[CostEntry],
) -> Result<Option<String>> {
    match &config.sessions.continuation {
        Continue::Latest(false) => Ok(None),
        Continue::Latest(true) => {
            let dir = config.account_dir(adapter);
            let account = config.account_name(adapter);
            let last_cost = costs
                .iter()
                .rev()
                .find(|entry| {
                    config.cost_agent(adapter, entry)
                        && jobs.cost_matches_account(entry.job.as_deref(), dir.as_deref())
                })
                .map(|entry| (entry.time, entry.session.clone()));
            Ok(jobs
                .latest_session(agent, Some(account), dir.as_deref(), costs)?
                .into_iter()
                .chain(last_cost)
                .max()
                .map(|(_, id)| id))
        }
        Continue::Job(id) => {
            let past = jobs.session_job_with_costs(id, Some(agent), costs)?;
            anyhow::ensure!(
                config.matches_account(adapter, &past),
                "{} belongs to a different account",
                past.label
            );
            Ok(Some(past.session))
        }
    }
}

/// Whether `session` was saved under another login folder than the one this call uses, so the CLI
/// cannot find it.
pub(super) fn login_changed(
    jobs: &Jobs,
    adapter: &str,
    config: &Config,
    session: &str,
) -> Result<bool> {
    Ok(worker_folders::supports(adapter)
        && jobs.session_login(session)?.as_deref() != config.worker_login())
}

/// Why a `continue` call starts a fresh session instead of resuming.
enum FreshStart {
    LoginChanged,
    MaxContext(MaxContextFresh),
}

/// Check whether a `continue` call for `adapter` with `config` will start a fresh session because
/// the target session was saved under another login folder, or because its last context passed
/// `max_context`.
pub fn max_context_fresh_warning(
    room: &Room,
    jobs: &Jobs,
    adapter: &str,
    config: &Config,
) -> Option<String> {
    Some(match fresh_start(room, jobs, adapter, config)? {
        FreshStart::LoginChanged => worker_folders::LOGIN_CHANGED.into(),
        FreshStart::MaxContext(fresh) => fresh.warning(),
    })
}

/// The refusal for a session over `max_context` (#375). `None` when the call resumes it, or starts
/// fresh for a reason that no limit changes.
pub fn max_context_refusal(
    room: &Room,
    jobs: &Jobs,
    adapter: &str,
    config: &Config,
) -> Option<String> {
    match fresh_start(room, jobs, adapter, config)? {
        FreshStart::LoginChanged => None,
        FreshStart::MaxContext(fresh) => Some(fresh.refusal()),
    }
}

fn fresh_start(room: &Room, jobs: &Jobs, adapter: &str, config: &Config) -> Option<FreshStart> {
    let options = &config.sessions;
    if options.continuation == Continue::Latest(false) {
        return None;
    }
    let costs = room.costs().ok()?;
    let agent = config.agent(adapter);
    let resume = resolve_resume_session(jobs, agent, adapter, config, &costs).ok()??;
    if login_changed(jobs, adapter, config, &resume).ok()? {
        return Some(FreshStart::LoginChanged);
    }
    context_limit(room, jobs, adapter, config, &costs, &resume).map(FreshStart::MaxContext)
}

pub(super) fn context_limit(
    room: &Room,
    jobs: &Jobs,
    adapter: &str,
    config: &Config,
    costs: &[CostEntry],
    resume: &str,
) -> Option<MaxContextFresh> {
    let options = &config.sessions;
    if options.max_context == 0 {
        return None;
    }
    let account_dir = config.account_dir(adapter);
    let last_context = costs
        .iter()
        .rev()
        .filter(|entry| {
            config.cost_agent(adapter, entry)
                && entry.session == resume
                && jobs.cost_matches_account(entry.job.as_deref(), account_dir.as_deref())
        })
        .find_map(|entry| entry.metrics.context_end);
    let compact_available = options.on_max_context == OnMaxContext::Compact
        && can_compact(room, adapter, options.max_context, config);
    check_max_context(last_context, options, compact_available)
}

#[derive(Default)]
pub(crate) struct SessionRun {
    pub resume: Option<String>,
    pub compact: Option<u64>,
    pub(crate) observed: Option<String>,
    /// Job to save the session on as soon as the CLI reports it, so a call that times out or is
    /// killed can still be continued.
    pub(crate) save_to: Option<(Jobs, String)>,
    pub(crate) measured: Option<MeasuredUsage>,
    pub(crate) bookkeeping_error: Option<anyhow::Error>,
}

#[derive(Clone, Copy)]
pub(crate) struct MeasuredUsage {
    pub usage: Usage,
    pub totals: Option<Usage>,
    pub metrics: CallMetrics,
}

impl SessionRun {
    pub(crate) fn observe(&mut self, event: &Value, key: &str) {
        if let Some(id) = event[key].as_str().filter(|id| !id.is_empty()) {
            self.set_observed(id);
        }
    }

    pub(crate) fn set_observed(&mut self, id: &str) {
        if id.trim().is_empty() || self.observed.as_deref() == Some(id) {
            return;
        }
        self.observed = Some(id.into());
        if let Some((jobs, job)) = &self.save_to {
            // Best effort: the call's own bookkeeping saves it again at the end.
            let _ = jobs.record_session(job, id);
        }
    }
}

pub(super) fn read_interrupted(marker: &Path) -> Result<BTreeSet<String>> {
    Ok(match fs::read(marker) {
        Ok(bytes) if bytes.is_empty() => BTreeSet::new(),
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeSet::new(),
        Err(error) => return Err(error.into()),
    })
}

/// Adds or removes one session in the agent's interrupted marker. Fresh calls of one agent
/// finish concurrently, so the update re-reads the marker under the room lock (the one
/// `Room::set_session` uses) instead of writing back what the call read when it started.
pub(super) fn mark_interrupted(
    room: &Room,
    marker: &Path,
    id: &str,
    interrupted: bool,
) -> Result<()> {
    let lock = roomia_platform::fs::open_dir_lock(room.path())?;
    lock.lock_file()?;
    let mut sessions = read_interrupted(marker)?;
    let changed = if interrupted {
        sessions.insert(id.to_owned())
    } else {
        sessions.remove(id)
    };
    if changed {
        atomic_write(marker, &serde_json::to_vec(&sessions)?)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::test_support::*;
    use crate::adapter::{call, turn};
    use anyhow::Context;
    use serde_json::json;
    use std::thread;

    #[test]
    fn concurrent_calls_keep_each_others_interrupted_sessions() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let marker = room.path().join(".codex.interrupted");
        mark_interrupted(&room, &marker, "old", true)?;
        thread::scope(|scope| {
            for call in 0..8 {
                let (room, marker) = (&room, &marker);
                scope.spawn(move || {
                    mark_interrupted(room, marker, &format!("s{call}"), true).unwrap();
                    if call == 0 {
                        mark_interrupted(room, marker, "old", false).unwrap();
                    }
                });
            }
        });
        let expected: BTreeSet<_> = (0..8).map(|call| format!("s{call}")).collect();
        assert_eq!(read_interrupted(&marker)?, expected);
        Ok(())
    }

    #[test]
    fn a_continuation_starts_fresh_only_over_max_context() -> Result<()> {
        // (context after the first call, over the limit, session of the second reply)
        for (context_end, over, second_session) in
            [(121_425, true, "sess-2"), (119_000, false, "sess-1")]
        {
            let temp = tempfile::tempdir()?;
            let room = Room::init(temp.path())?;
            let jobs = Jobs::new(&room);
            let first_config = Config {
                home: temp.path().to_path_buf(),
                worktree: Some(false),
                ..Config::default()
            };
            call(
                "codex",
                &room,
                &first_config,
                "First task",
                |_, _, _, _, _| {
                    let mut reply = turn(Some("sess-1"), Some("First reply"), Usage::default())?;
                    reply.metrics.context_end = Some(context_end);
                    Ok(reply)
                },
            )?;
            let first_id = room
                .costs()?
                .into_iter()
                .next()
                .and_then(|entry| entry.job)
                .context("first job id")?;
            let saved = jobs.session_job_with_costs(&first_id, None, &room.costs()?)?;
            let second_config = Config {
                sessions: SessionOptions {
                    continuation: Continue::Job(first_id),
                    max_context: 120_000,
                    on_max_context: OnMaxContext::FreshSummary,
                },
                ..first_config
            };
            let eligibility =
                second_config.resume_eligibility(&room, "codex", Some(&saved), None)?;
            assert_eq!(eligibility.is_ok(), !over);
            assert_eq!(
                eligibility
                    .err()
                    .and_then(|reason| reason.context_limit())
                    .map(|limit| limit.fresh.last_context),
                over.then_some(context_end)
            );
            let warning = max_context_fresh_warning(&room, &jobs, "codex", &second_config);
            assert_eq!(warning.is_some(), over, "{warning:?}");
            if let Some(warning) = &warning {
                for part in [
                    "fresh session",
                    "121425",
                    "120000",
                    "max_context",
                    "preset",
                    "on_max_context = \"compact\"",
                ] {
                    assert!(warning.contains(part), "{warning}");
                }
            }

            let mut resumed = Some(String::new());
            call(
                "codex",
                &room,
                &second_config,
                "Follow-up task",
                |_, _, _, session, _| {
                    resumed.clone_from(&session.resume);
                    turn(Some(second_session), Some("Second reply"), Usage::default())
                },
            )?;
            assert_eq!(resumed.as_deref(), (!over).then_some("sess-1"));

            let costs = room.costs()?;
            assert_eq!(costs.len(), 2);
            let second_id = costs[1].job.as_deref().context("second job id")?;
            assert_eq!(costs[1].note, warning);

            let selector = format!("id {second_id}");
            let result = jobs.result(&selector)?;
            let record: Value = serde_json::from_slice(&fs::read(
                room.path().join("jobs").join(format!("{second_id}.json")),
            )?)?;
            if let Some(warning) = &warning {
                let fresh = json!({"last_context": 121_425, "max_context": 120_000});
                assert_eq!(result["warnings"], json!([warning]));
                assert_eq!(result["fresh_session"], fresh);
                assert_eq!(record["fresh_session"], fresh);
                assert_eq!(record["warnings"], json!([warning]));
            } else {
                assert!(result.get("warnings").is_none(), "{result}");
                assert!(result.get("fresh_session").is_none(), "{result}");
                assert!(record.get("fresh_session").is_none(), "{record}");
                assert!(record.get("warnings").is_none(), "{record}");
            }
        }
        Ok(())
    }

    /// #330: a session saved under one login folder is not resumed from another, in either
    /// direction, and the job says so.
    #[test]
    fn a_session_of_another_login_folder_starts_fresh() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        let config = |worker: bool, continuation: Continue| Config {
            home: temp.path().to_path_buf(),
            worktree: Some(false),
            sessions: SessionOptions {
                continuation,
                max_context: 0,
                ..SessionOptions::default()
            },
            ..if worker {
                worker_config(Path::new("/logins/codex"))
            } else {
                Config::default()
            }
        };
        let run = |config: &Config, id: &str| -> Result<(Option<String>, String)> {
            let mut seen = (None, String::new());
            call(
                "codex",
                &room,
                config,
                "Task",
                |_, _, _, session, prompt| {
                    seen = (session.resume.clone(), prompt.to_owned());
                    turn(Some(id), Some("Reply"), Usage::default())
                },
            )?;
            Ok(seen)
        };
        let newest = || -> Result<String> {
            room.costs()?
                .into_iter()
                .next_back()
                .and_then(|entry| entry.job)
                .context("job id")
        };

        run(&config(false, Continue::Latest(false)), "old-1")?;
        let changed = config(true, Continue::Job(newest()?));
        assert_eq!(
            max_context_fresh_warning(&room, &jobs, "codex", &changed).as_deref(),
            Some(worker_folders::LOGIN_CHANGED)
        );
        let (resume, prompt) = run(&changed, "new-1")?;
        assert_eq!(resume, None);
        assert!(prompt.contains("Previous task\nTask"), "{prompt}");
        let result = jobs.result(&format!("id {}", newest()?))?;
        assert_eq!(result["warnings"], json!([worker_folders::LOGIN_CHANGED]));
        assert_eq!(result["worker"]["login"], "worker");

        // The same login folder resumes it.
        let same = config(true, Continue::Job(newest()?));
        assert_eq!(
            max_context_fresh_warning(&room, &jobs, "codex", &same),
            None
        );
        assert_eq!(run(&same, "new-1")?.0.as_deref(), Some("new-1"));

        // Back in the account's own folder, it is out of reach again.
        let back = config(false, Continue::Job(newest()?));
        assert_eq!(run(&back, "old-2")?.0, None);
        Ok(())
    }
}
