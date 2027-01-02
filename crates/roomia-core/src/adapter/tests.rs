use super::test_support::*;
use super::*;
use crate::adapter::{Config, Usage, turn};
use serde_json::Value;
use serde_json::json;
use std::ffi::OsStr;
use std::time::Duration;

#[test]
fn an_unapproved_job_at_the_ask_level_is_not_started() {
    let quota = Quota {
        agent: "claude2".into(),
        windows: Vec::new(),
        limits: quota::Limits::default(),
        plan: None,
        error: None,
    };
    let ask = || {
        Some(quota::AskCrossing {
            window: "5 h".into(),
            percent: Some(72.0),
            details: "reached: 5 h 72% (ask 70, cap 85)".into(),
        })
    };
    assert!(unattended_ask(&quota, None, false).is_ok());
    assert!(unattended_ask(&quota, ask(), true).is_ok());
    let error = unattended_ask(&quota, ask(), false).unwrap_err();
    assert!(error.is::<quota::LimitReached>());
    let text = error.to_string();
    assert!(text.contains("claude2: quota ask level reached"), "{text}");
    assert!(
        text.contains("Not started") && text.contains("backlog"),
        "{text}"
    );
}

#[test]
fn report_failure_still_records_session_and_cost() -> Result<()> {
    let temp = tempfile::tempdir()?;
    init_git_repo(temp.path())?;
    let room = Room::init(temp.path())?;
    let config = Config {
        home: temp.path().to_path_buf(),
        ..Config::default()
    };
    let outcome = call(
        "codex",
        &room,
        &config,
        "do work",
        |run_room, _, _, _, _| {
            // Break the worktree's `.git` pointer so `worktree.report(before)` fails.
            fs::write(
                run_room.workspace().join(".git"),
                "gitdir: /nonexistent/path\n",
            )?;
            turn(
                Some("sess-w6"),
                Some("done"),
                Usage {
                    input_tokens: 500,
                    cached_tokens: 100,
                    output_tokens: 50,
                },
            )
        },
    );
    assert!(outcome.is_err(), "broken worktree report must return Err");
    assert_eq!(room.session("codex").as_deref(), Some("sess-w6"));
    let costs = fs::read_to_string(room.path().join("costs.log"))?;
    assert!(
        costs.contains("sess-w6"),
        "costs.log missing session: {costs}"
    );
    assert!(costs.contains("500"), "costs.log missing usage: {costs}");
    Ok(())
}

fn guest_config(temp: &tempfile::TempDir, worktree: Option<bool>) -> Config {
    Config {
        home: temp.path().to_path_buf(),
        role: Some("junior".into()),
        meeting_guest: true,
        worktree,
        ..Config::default()
    }
}

/// Asserts the call is refused for want of an isolated checkout, before its agent runs.
fn assert_needs_checkout(room: &Room, config: &Config) {
    let mut ran = false;
    let result = call("codex", room, config, "Edit", |_, _, _, _, _| {
        ran = true;
        turn(Some("sess-refused"), Some("done"), Usage::default())
    });
    assert!(!ran, "the agent ran: {config:?}");
    let error = format!("{:#}", result.unwrap_err());
    assert!(
        error.contains("a meeting guest needs an isolated checkout"),
        "{error}"
    );
}

#[test]
fn only_a_guests_edit_is_refused_without_an_isolated_checkout() -> Result<()> {
    // Worktrees are unavailable: the workspace is not a Git checkout.
    let temp = tempfile::tempdir()?;
    let room = Room::init(temp.path())?;
    for worktree in [None, Some(true), Some(false)] {
        assert_needs_checkout(&room, &guest_config(&temp, worktree));
    }
    // Worktrees are available and turned off for the call.
    let (git_temp, git_room, _) = git_room()?;
    assert_needs_checkout(&git_room, &guest_config(&git_temp, Some(false)));

    // A guest that only speaks and a call that is no guest's keep the shared checkout.
    for (meeting_guest, read_only) in [(true, true), (false, false)] {
        let config = Config {
            meeting_guest,
            read_only,
            ..guest_config(&temp, None)
        };
        let mut workspace = None;
        call("codex", &room, &config, "Work", |run_room, _, _, _, _| {
            workspace = Some(run_room.workspace());
            turn(Some("sess-shared"), Some("done"), Usage::default())
        })?;
        assert_eq!(workspace, Some(room.workspace()));
    }
    Ok(())
}

#[test]
fn isolated_checkout_unavailable_gives_the_reason_only_without_one() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let room = Room::init(temp.path())?;
    assert_eq!(
        isolated_checkout_unavailable(&room)?,
        Some("workspace is not a Git checkout root")
    );

    let (_git_temp, git_room, _) = git_room()?;
    assert_eq!(isolated_checkout_unavailable(&git_room)?, None);
    Ok(())
}

#[test]
fn a_guests_edit_is_refused_on_retry_and_resume_once_worktrees_are_unavailable() -> Result<()> {
    let (temp, room, project) = git_room()?;
    let first = guest_config(&temp, None);
    let mut workspace = None;
    call("codex", &room, &first, "Edit", |run_room, _, _, _, _| {
        workspace = Some(run_room.workspace());
        turn(Some("sess-guest"), Some("done"), Usage::default())
    })?;
    assert_ne!(workspace.context("the guest ran")?, room.workspace());
    let id = only_job(&room)?["id"].as_str().context("id")?.to_owned();

    git_out(&project, &["checkout", "-q", "--detach"])?;
    assert_needs_checkout(&room, &first);
    for meeting_guest in [true, false] {
        let mut resumed = Config {
            meeting_guest,
            ..first.clone()
        };
        resumed.sessions.continuation = Continue::Job(id.clone());
        assert_needs_checkout(&room, &resumed);
    }
    Ok(())
}

/// Asserts the job ended `stopped_at_limit` with `kind`, its work saved on its branch and in
/// its patch, and returns the record.
fn assert_stopped(room: &Room, project: &Path, kind: &str, files: &[&str]) -> Result<Value> {
    let job = only_job(room)?;
    let id = job["id"].as_str().context("id")?;
    assert_eq!(job["status"], "stopped_at_limit", "{job:#}");
    assert_eq!(job["stop"]["kind"], kind, "{job:#}");
    assert!(job.get("violation").is_none(), "{job:#}");
    let work = &job["work"];
    assert_eq!(work["files"], json!(files), "{job:#}");
    let branch = format!("roomia/job/{id}");
    assert_eq!(work["branch"], branch.as_str());
    assert_eq!(
        git_out(project, &["rev-parse", &format!("refs/heads/{branch}")])?,
        work["commit"].as_str().context("commit")?
    );
    assert!(
        Path::new(work["patch"].as_str().context("patch")?).is_file(),
        "{job:#}"
    );
    // The checkout is kept, and its recovery steps are not pasted into the job text.
    assert!(Path::new(work["worktree"].as_str().context("worktree")?).is_dir());
    assert!(job.get("workspace_warning").is_none(), "{job:#}");
    assert!(
        !job["error"]
            .as_str()
            .unwrap_or_default()
            .contains("Job worktree retained at"),
        "{job:#}"
    );
    // Never merged: the room branch did not move.
    assert_eq!(git_out(project, &["log", "--format=%s", "-1"])?, "base");
    Ok(job)
}

fn checkout_files(root: &Path) -> Result<Vec<String>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(root)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if !name.starts_with('.') {
            files.push(name);
        }
    }
    files.sort();
    Ok(files)
}

// C13: a job stopped at a limit is saved and recorded, not failed.

#[test]
fn hard_cap_is_a_stop_not_a_violation() -> Result<()> {
    let (temp, room, project) = git_room()?;
    let error = call(
        "codex",
        &room,
        &checkout_config(&temp),
        "Do the task",
        |run_room, _, _, _, _| {
            for name in ["a.rs", "b.rs"] {
                fs::write(run_room.workspace().join(name), "work\n")?;
            }
            turn(
                Some("sess-cap"),
                Some("half done"),
                Usage {
                    input_tokens: 900_000_000,
                    ..Usage::default()
                },
            )
        },
    )
    .err()
    .context("the call passed its hard cap")?;
    assert!(error.is::<roles::HardCapReached>(), "{error:#}");
    assert!(!format!("{error:#}").contains("Job worktree retained at"));

    let job = assert_stopped(&room, &project, "hard_token_cap", &["a.rs", "b.rs"])?;
    assert_eq!(job["stop"]["before_or_after"], "after");
    assert!(
        job["stop"]["limit"]
            .as_str()
            .is_some_and(|limit| limit.contains("hard token cap")),
        "{job:#}"
    );
    assert!(job["work"]["tokens"].as_u64() >= Some(900_000_000));
    assert_eq!(job["work"]["depth"], 1);
    assert_eq!(job["partial_work"], true);
    // The session is marked interrupted: a later `continue` does not resume it blindly.
    let marker = fs::read_to_string(room.path().join(".codex.interrupted"))?;
    assert!(marker.contains("sess-cap"), "{marker}");
    // A sync call answers the leader directly. Run in the background (what the detached
    // runner records), the stop is logged as an event that carries the leader's ask.
    let id = job["id"].as_str().unwrap();
    assert!(crate::events::load(room.path()).is_empty());
    let record = room.path().join(format!("jobs/{id}.json"));
    let mut background = job.clone();
    background["background"] = true.into();
    fs::write(&record, serde_json::to_vec(&background)?)?;
    Jobs::new(&room).sync_events(true)?;
    let event = crate::events::load(room.path())
        .into_iter()
        .find(|event| event.kind == crate::events::Kind::StoppedAtLimit)
        .context("stopped_at_limit event")?;
    assert_eq!(
        event.line,
        format!("{id}: stopped at limit (saved: roomia/job/{id})")
    );
    let text = event.text.context("event text")?;
    assert!(text.contains("was stopped at a limit"), "{text}");
    assert!(text.contains("Changed: 2 files, +2 -0."), "{text}");
    Ok(())
}

#[test]
fn hard_cap_error_names_the_interns_kept_deliverable() -> Result<()> {
    let (temp, _, project) = git_room()?;
    let room = Room::init_with_workspace(project.join(".roomia"), Some(&project))?;
    let config = Config {
        role: Some("intern".into()),
        ..checkout_config(&temp)
    };
    let report = room.deliverables().join("report.md");
    let error = call(
        "codex",
        &room,
        &config,
        "Review the project and write a report",
        |_, _, _, _, _| {
            fs::write(&report, "Study results\n")?;
            // Windows needs write access to change a file's times.
            fs::OpenOptions::new()
                .write(true)
                .open(&report)?
                .set_modified(SystemTime::now() - Duration::from_secs(60))?;
            turn(
                Some("sess-cap"),
                Some("Report written"),
                Usage {
                    input_tokens: 360_001,
                    ..Usage::default()
                },
            )
        },
    )
    .err()
    .context("the intern passed its hard cap")?;

    assert!(error.is::<roles::HardCapReached>(), "{error:#}");
    let job = only_job(&room)?;
    assert_eq!(job["status"], "stopped_at_limit", "{job:#}");
    assert_eq!(job["stop"]["kind"], "hard_token_cap", "{job:#}");
    assert_eq!(job["partial_work"], true, "{job:#}");
    assert_eq!(
        job["error"],
        "Job stopped at the hard token cap with deliverables kept on disk (.roomia/deliverables/report.md): intern role hard token cap exceeded: 360001 > 360000"
    );
    let result = Jobs::new(&room).result(job["id"].as_str().context("id")?);
    let message = result.unwrap_err().to_string();
    assert!(
        message.contains("Deliverables kept on disk: .roomia/deliverables/report.md."),
        "{message}"
    );
    assert_eq!(fs::read_to_string(report)?, "Study results\n");
    Ok(())
}

#[test]
fn share_reached_ends_stopped_at_limit() -> Result<()> {
    let (temp, room, project) = git_room()?;
    let error = call(
        "codex",
        &room,
        &checkout_config(&temp),
        "Do the task",
        |run_room, _, _, _, _| {
            fs::write(run_room.workspace().join("guard.rs"), "work\n")?;
            Err(crate::share_watch::ShareReached(
                "codex is rising about 9.3 points a minute and would cross its cap before \
                 the next reading: 5h window 85% cap"
                    .into(),
                true,
            )
            .into())
        },
    )
    .err()
    .context("the cap guard stopped the call")?;
    assert!(error.is::<crate::share_watch::ShareReached>(), "{error:#}");
    let job = assert_stopped(&room, &project, "cap_guard", &["guard.rs"])?;
    assert_eq!(job["stop"]["before_or_after"], "before");
    assert_eq!(job["stop"]["limit"], "codex 5h window 85% cap");
    assert!(
        job["stop"]["reading"]
            .as_str()
            .is_some_and(|reading| reading.starts_with("codex is rising")),
        "{job:#}"
    );
    assert!(job.get("limit_hit").is_none(), "{job:#}");
    Ok(())
}

#[test]
fn provider_refusal_after_work_is_a_stop_and_before_work_a_limit_hit() -> Result<()> {
    let (temp, room, project) = git_room()?;
    call(
        "codex",
        &room,
        &checkout_config(&temp),
        "Do the task",
        |run_room, _, _, _, _| {
            fs::write(run_room.workspace().join("w.rs"), "work\n")?;
            Err(crate::adapters::devin::QuotaRefused.into())
        },
    )
    .err()
    .context("the provider refused")?;
    let job = assert_stopped(&room, &project, "provider_window", &["w.rs"])?;
    assert_eq!(job["stop"]["account"], "codex");

    // Refused before any work: `limit_hit`, as before C13.
    let (temp, room, _project) = git_room()?;
    call(
        "codex",
        &room,
        &checkout_config(&temp),
        "Do the task",
        |_, _, _, _, _| Err(crate::adapters::devin::QuotaRefused.into()),
    )
    .err()
    .context("the provider refused")?;
    let job = only_job(&room)?;
    assert_eq!(job["status"], "limit_hit", "{job:#}");
    assert!(job.get("stop").is_none() && job.get("work").is_none());
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn cursor_usage_limit_is_a_limit_hit_not_a_plain_failure() -> Result<()> {
    // Cursor needs senior, which is above its built-in junior: the call names it and the
    // user approved it.
    let senior = |temp: &tempfile::TempDir| Config {
        role: Some("senior".into()),
        role_approved: true,
        ..checkout_config(temp)
    };
    let (temp, room, project) = git_room()?;
    call(
        "cursor",
        &room,
        &senior(&temp),
        "Do the task",
        |run_room, _, _, _, _| {
            fs::write(run_room.workspace().join("w.rs"), "work\n")?;
            Err(crate::adapters::cursor::QuotaRefused.into())
        },
    )
    .err()
    .context("the provider refused")?;
    assert_stopped(&room, &project, "provider_window", &["w.rs"])?;

    let (temp, room, _project) = git_room()?;
    call(
        "cursor",
        &room,
        &senior(&temp),
        "Do the task",
        |_, _, _, _, _| Err(crate::adapters::cursor::QuotaRefused.into()),
    )
    .err()
    .context("the provider refused")?;
    let job = only_job(&room)?;
    assert_eq!(job["status"], "limit_hit", "{job:#}");
    assert_eq!(job["limit_hit"], true, "{job:#}");
    Ok(())
}

/// The vypr0 to bz62h failure: a job stopped at the hard cap after writing files, and its
/// continuation started from a clean checkout. With `from_saved` the next job starts from
/// the saved commit and sees every file.
#[test]
fn vypr0_bz62h_continuation_sees_saved_work() -> Result<()> {
    let (temp, room, project) = git_room()?;
    let names = ["f1.rs", "f2.rs", "f3.rs", "f4.rs", "f5.rs"];
    call(
        "codex",
        &room,
        &checkout_config(&temp),
        "Write five files",
        |run_room, _, _, _, _| {
            for name in names {
                fs::write(run_room.workspace().join(name), name)?;
            }
            turn(
                Some("sess-a"),
                Some("ran out"),
                Usage {
                    input_tokens: 900_000_000,
                    ..Usage::default()
                },
            )
        },
    )
    .err()
    .context("job A passed its hard cap")?;
    let parent = assert_stopped(&room, &project, "hard_token_cap", &names)?;
    let parent_id = parent["id"].as_str().unwrap().to_owned();

    // Job B starts from A's saved work in a fresh session.
    let config = Config {
        from_saved: Some(parent_id.clone()),
        ..checkout_config(&temp)
    };
    let (mut seen, mut prompt_seen) = (Vec::new(), String::new());
    call(
        "codex",
        &room,
        &config,
        "Finish it",
        |run_room, _, _, _, prompt| {
            seen = checkout_files(&run_room.workspace())?;
            prompt_seen = prompt.to_owned();
            turn(Some("sess-b"), Some("looked"), Usage::default())
        },
    )?;
    assert_eq!(seen, ["f1.rs", "f2.rs", "f3.rs", "f4.rs", "f5.rs", "seed"]);
    assert!(
        prompt_seen.contains(&format!(
            "Your checkout starts from the saved work of job {parent_id}: f1.rs, f2.rs, \
             f3.rs, f4.rs, f5.rs, +5 -0."
        )),
        "{prompt_seen}"
    );
    let child_id = fs::read_dir(room.path().join("jobs"))?
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            let id = path.file_stem()?.to_str()?.to_owned();
            (path.extension() == Some(OsStr::new("json")) && id != parent_id).then_some(id)
        })
        .next()
        .context("job B")?;
    let child = job_record(&room, &child_id)?;
    assert_eq!(child["from_saved"], parent_id.as_str(), "{child:#}");
    assert_eq!(child["chain"], json!([parent_id]), "{child:#}");

    // Without saved work the call is refused before the agent runs: no clean checkout.
    let mut ran = false;
    let config = Config {
        from_saved: Some(child_id.clone()),
        ..checkout_config(&temp)
    };
    let error = call("codex", &room, &config, "Again", |_, _, _, _, _| {
        ran = true;
        turn(None, Some("x"), Usage::default())
    })
    .err()
    .context("from_saved without saved work")?;
    assert!(!ran);
    assert!(
        format!("{error:#}").contains(&format!("job {child_id} has no saved work")),
        "{error:#}"
    );
    Ok(())
}

#[test]
fn roomia_bookkeeping_during_a_intern_job_keeps_it_done() -> Result<()> {
    for read_only in [false, true] {
        let (temp, _, project) = git_room()?;
        let room = Room::init_with_workspace(project.join(".roomia"), Some(&project))?;
        let config = Config {
            role: Some("intern".into()),
            read_only,
            ..checkout_config(&temp)
        };
        call(
            "codex",
            &room,
            &config,
            "Review the project",
            |room, _, _, _, _| {
                room.append_minutes("roomia", "A different job finished")?;
                room.write_board("Updated by the leader")?;
                room.set_session("claude", "other-session")?;
                crate::events::append(
                    room.path(),
                    [serde_json::from_value(json!({
                        "at": Utc::now(),
                        "kind": "finished",
                        "key": "job:other-job",
                        "line": "A different job finished",
                    }))?],
                )?;
                crate::vault::metrics::record_lookup(
                    room.path(),
                    "other-job",
                    "related note",
                    true,
                )?;
                crate::room::atomic_write(&room.path().join("vault-index.json"), b"{}\n")?;
                turn(Some("sess-intern"), Some("done"), Usage::default())
            },
        )?;
        assert!(room.recent_minutes(1)?.contains("A different job finished"));
        let job = only_job(&room)?;
        assert_eq!(job["status"], "done", "{job:#}");
        assert!(job.get("violation").is_none(), "{job:#}");
        assert!(job.get("changes").is_none(), "{job:#}");
    }
    Ok(())
}

#[test]
fn a_intern_edit_to_minutes_still_fails_after_a_roomia_append() -> Result<()> {
    let (temp, _, project) = git_room()?;
    let room = Room::init_with_workspace(project.join(".roomia"), Some(&project))?;
    let config = Config {
        role: Some("intern".into()),
        read_only: true,
        ..checkout_config(&temp)
    };
    let result = call(
        "codex",
        &room,
        &config,
        "Review the project",
        |room, _, _, _, _| {
            fs::write(room.path().join("minutes.md"), "unauthorized edit")?;
            room.append_minutes("roomia", "A different job finished")?;
            turn(Some("sess-intern"), Some("done"), Usage::default())
        },
    );
    assert!(result.is_err());
    let job = only_job(&room)?;
    assert_eq!(job["status"], "failed", "{job:#}");
    assert!(
        job["violation"]
            .as_str()
            .is_some_and(|text| text.replace('\\', "/").contains(".roomia/minutes.md")),
        "{job:#}"
    );
    Ok(())
}

#[test]
fn scope_violation_still_fails() -> Result<()> {
    let (temp, room, project) = git_room()?;
    let config = Config {
        role: Some("intern".into()),
        ..checkout_config(&temp)
    };
    let error = call(
        "codex",
        &room,
        &config,
        "Do the task",
        |run_room, _, _, _, _| {
            // A intern writes an ordinary source file.
            fs::write(run_room.workspace().join("outside.rs"), "edit\n")?;
            turn(
                Some("sess-intern"),
                Some("done"),
                Usage {
                    input_tokens: 900_000_000,
                    ..Usage::default()
                },
            )
        },
    )
    .err()
    .context("the violation failed the call")?;
    assert!(!error.is::<roles::HardCapReached>(), "{error:#}");
    let job = only_job(&room)?;
    assert_eq!(job["status"], "failed", "{job:#}");
    assert!(
        job["violation"]
            .as_str()
            .is_some_and(|text| text.contains("outside.rs")),
        "{job:#}"
    );
    assert!(
        job.get("stop").is_none() && job.get("work").is_none(),
        "{job:#}"
    );
    assert!(!room.path().join("saved").exists());
    let branches = git_out(&project, &["branch", "--list", "roomia/job/*"])?;
    assert!(branches.is_empty(), "{branches}");
    Ok(())
}
