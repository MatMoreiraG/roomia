use std::{
    io::{self, IsTerminal},
    path::{Path, PathBuf},
};

use anyhow::Result;
use roomia_core::{jobs::Jobs, room::Room};

use super::{
    accounts::*,
    approvals::approvals_command,
    args::*,
    call::*,
    common::{human_command, reviewer, user_command},
    jobs::*,
    rooms::*,
    settings::*,
    vault::*,
    workers::*,
};
use crate::{
    account, app_parity, blame_cmd, calls, desktop, jobs_history, manual, menu, plugin, preflight,
    project_cmd, sandbox_cmd, scores_cmd,
};

pub(crate) fn run(
    command: Action,
    cwd: PathBuf,
    room_path: &Path,
    explicit_room: Option<&Path>,
) -> Result<()> {
    match command {
        Action::Status { json, all } => status_command(json, all, room_path)?,
        #[cfg(any(target_os = "macos", all(target_os = "linux", target_env = "gnu")))]
        Action::Rooms {
            action: Some(RoomsAction::Rename { name }),
            ..
        } => rooms_rename(name, room_path)?,
        #[cfg(any(target_os = "macos", all(target_os = "linux", target_env = "gnu")))]
        Action::Rooms {
            action: Some(RoomsAction::RecoverRename { operation }),
            ..
        } => rooms_recover_rename(operation)?,
        Action::Rooms {
            action: Some(RoomsAction::Relink { workspace }),
            ..
        } => rooms_relink(workspace, room_path)?,
        Action::Rooms {
            action: Some(RoomsAction::Add { dir }),
            ..
        } => rooms_add(&dir)?,
        Action::Rooms {
            action: Some(RoomsAction::Delete { dir, parts }),
            ..
        } => rooms_delete(&dir, &parts)?,
        Action::Rooms {
            action: Some(RoomsAction::Hide { dir }),
            ..
        } => {
            user_command()?;
            app_parity::set_room_hidden(&dir, true)?;
        }
        Action::Rooms {
            action: Some(RoomsAction::Show { dir }),
            ..
        } => {
            user_command()?;
            app_parity::set_room_hidden(&dir, false)?;
        }
        Action::Rooms {
            action: Some(RoomsAction::Prune { confirm }),
            ..
        } => rooms_prune(confirm)?,
        Action::Rooms {
            action: None,
            json,
            all,
        } => rooms_list(json, all)?,
        Action::Handoff {
            command: HandoffAction::Gemini { task },
        } => handoff_gemini(task, room_path)?,
        Action::LeaderSwitch { action } => leader_switch_command(action, room_path)?,
        Action::Statusline {
            standalone,
            no_color,
        } => statusline_command(standalone, no_color, room_path, explicit_room)?,
        Action::Room { action } => room_setting_command(action, room_path)?,
        Action::Profile { action } => profile_command(action, &cwd, room_path)?,
        Action::Settings { action } => settings_command(action)?,
        Action::Theme { action } => theme_command(action)?,
        Action::Hardware { action } => hardware_command(action)?,
        Action::Setup {
            name,
            yes,
            ask,
            no_default,
        } => setup_command(name, yes, ask, no_default, &cwd)?,
        Action::Init {
            workspace,
            profile,
            temporary,
        } => init_command(workspace, temporary, profile, cwd, room_path)?,
        Action::Account { action } => account_command(action, room_path)?,
        Action::Lead {
            account,
            no_job_notifications,
            resume,
            fork,
            take_over,
            args,
        } => lead_command(
            account,
            no_job_notifications,
            resume,
            fork,
            take_over,
            args,
            room_path,
        )?,
        Action::Leader {
            action: LeaderAction::Stop { pid },
        } => {
            user_command()?;
            desktop::leader_stop(&Room::open(room_path)?, pid)?;
        }
        Action::Leader {
            action: LeaderAction::Switch { account },
        } => {
            user_command()?;
            app_parity::leader_switch(&Room::open(room_path)?, &account)?;
        }
        Action::Update {
            action: UpdateAction::Check,
        } => println!(
            "{}",
            desktop::update_report(&roomia_core::updates::Curl, &desktop::BUILD)?
        ),
        Action::Crash {
            action: CrashAction::List,
        } => println!("{}", desktop::crash_list()?),
        Action::Crash {
            action: CrashAction::Show { name },
        } => println!("{}", desktop::crash_show(name.as_deref())?),
        Action::Login { agent, yes } => login_command(agent, yes, room_path)?,
        Action::Agents {
            manual: Some(name),
            json,
        } => {
            let room = Room::open(room_path)?;
            refresh_model_list(&room, &name);
            let value = manual::read(&room, (!name.is_empty()).then_some(name.as_str()))?;
            if json || !io::stdout().is_terminal() {
                println!("{}", serde_json::to_string_pretty(&value)?);
            } else {
                println!("{}", manual_text(&value));
            }
        }
        Action::Lessons { action } => lessons_command(action, room_path)?,
        Action::Lesson { agent, lesson } => lesson_command(agent, lesson, room_path)?,
        Action::Agents { manual: None, json } => {
            let value = agent_roles(&Room::open(room_path)?)?;
            if json || !io::stdout().is_terminal() {
                println!("{}", serde_json::to_string_pretty(&value)?);
            } else {
                println!("{}", agents_text(&value));
            }
        }
        Action::Trust { path, list: false } => trust_command(path, explicit_room)?,
        Action::Trust { list: true, .. } => trust_list()?,
        Action::Untrust { path } => untrust_command(path, explicit_room)?,
        Action::Sandbox { action } => sandbox_cmd::run(action, room_path)?,
        Action::Doctor => preflight::doctor(room_path)?,
        Action::Approvals { action } => approvals_command(action, room_path, explicit_room)?,
        Action::Limits {
            action:
                Some(LimitsAction::Set {
                    account,
                    five_hour,
                    weekly,
                    five_hour_ask,
                    weekly_ask,
                    room,
                    until,
                }),
        } => limits_set(
            account,
            five_hour,
            weekly,
            five_hour_ask,
            weekly_ask,
            room,
            until,
            room_path,
        )?,
        Action::Limits {
            action: Some(LimitsAction::Clear { account, room }),
        } => limits_clear(account, room, room_path)?,
        Action::Limits { action: None } => limits_show(room_path, explicit_room)?,
        Action::Pin { agent, remove } => pin_command(agent, remove, room_path)?,
        Action::Call {
            agent,
            task,
            brief,
            model,
            category,
            level,
            score,
            menu_page,
            model_reason,
            role_reason,
            caps_reason,
            allow_unknown_model,
            role,
            effort,
            preset,
            max_context,
            fresh,
            estimate,
            override_quota_prediction,
            read_only,
            worktree,
            no_report,
            timeout,
            paths,
            edit,
            moved,
            read,
            expected_shell,
            shell_free,
            background,
            continuation,
            conversation,
            conversation_reason,
            from_saved,
            worker,
            session_hours,
            plan,
            reason,
            dry_run,
        } => call_command(
            agent,
            (task.unwrap_or_default(), brief.into()),
            model,
            menu::Ask {
                category,
                level,
                score,
                page: menu_page,
                ..Default::default()
            },
            model_reason,
            role_reason,
            caps_reason,
            allow_unknown_model,
            role,
            effort,
            preset,
            (max_context, fresh),
            estimate,
            override_quota_prediction,
            read_only,
            worktree,
            no_report,
            timeout,
            paths,
            (edit, moved, read),
            (expected_shell, shell_free),
            background,
            continuation,
            conversation,
            conversation_reason,
            from_saved,
            worker,
            session_hours,
            plan,
            reason,
            dry_run,
            room_path,
        )?,
        Action::Estimates { action: None } => estimates_table(room_path)?,
        Action::Estimates {
            action: Some(EstimatesAction::Backtest),
        } => estimates_backtest(room_path)?,
        Action::Cost {
            since,
            by,
            all_rooms,
        } => cost_command(since, by, all_rooms, room_path)?,
        Action::Jobs { json, history, .. } if history.history => {
            jobs_history::run(&history, json, room_path)?
        }
        Action::Jobs {
            json,
            wait_finish,
            action: Some(jobs_action),
            ..
        } => {
            // `--provisional` and `--timeout` require `--wait-finish`, so this covers them.
            anyhow::ensure!(
                wait_finish.is_none(),
                "--wait-finish cannot be used with a jobs subcommand"
            );
            jobs_action_command(jobs_action, json, room_path)?
        }
        Action::Jobs {
            json,
            wait_finish,
            provisional,
            timeout,
            action: None,
            ..
        } => jobs_command(json, wait_finish, provisional, timeout, room_path)?,
        Action::Blame { file } => blame_cmd::run(&file, room_path)?,
        Action::Job { id, all: true, .. } => cancel_all_jobs(&id, room_path)?,
        Action::Job {
            id,
            target,
            more,
            timeout,
            until,
            recover,
            json,
            follow,
            raw,
            ..
        } => job_command(
            id,
            target,
            more,
            timeout,
            until,
            (recover, json, follow, raw),
            room_path,
        )?,
        Action::JobRun { id } => calls::run_job(&Room::open(room_path)?, &id)?,
        Action::Tests {
            action: TestsAction::Detect { write },
        } => print!(
            "{}",
            roomia_core::test_runner::detect_config(&Room::open(room_path)?, write)?
        ),
        Action::Languages { action } => languages_command(action, room_path)?,
        Action::Plugin { action } => plugin::run(action, room_path),
        Action::Project { action } => project_cmd::run(action, room_path)?,
        Action::Check { dir, base } => check_command(dir, base, room_path)?,
        Action::Inbox { clear } => inbox_command(clear, room_path)?,
        Action::Worktrees {
            action: Some(WorktreesAction::Remove { id, yes }),
            ..
        } => calls::remove_worktree(&Room::open(room_path)?, &id, yes)?,
        Action::Worktrees {
            clean,
            action: None,
        } => calls::worktrees(&Room::open(room_path)?, clean)?,
        Action::Merge {
            action: MergeAction::Review { id },
        } => {
            use std::io::Write;

            human_command()?;
            let room = Room::open(room_path)?;
            let review = Jobs::new(&room).show_diff(&room, &id)?;
            let mut out = io::stdout().lock();
            writeln!(
                out,
                "Commit {}\n",
                review["commit"].as_str().unwrap_or_default()
            )?;
            writeln!(out, "{}", review["diff"].as_str().unwrap_or_default())?;
            let jobs = Jobs::new(&room);
            let selector = format!("id {}", review["id"].as_str().unwrap_or_default());
            let (units, choice) = if review["waiting"] == true {
                let commit = review["commit"].as_str().unwrap_or_default();
                (
                    jobs.review_units(&room, &selector, commit),
                    "`merge approve --drop N,N` can leave out",
                )
            } else {
                (
                    jobs.landed_units(&room, &selector),
                    "`merge revert --only N,N` can take back",
                )
            };
            match units {
                Ok(units) if !units.is_empty() => {
                    writeln!(out, "Changes {choice}:")?;
                    for unit in units {
                        writeln!(out, "  {}  {}", unit.id, unit.label())?;
                    }
                    writeln!(out)?;
                }
                Ok(_) => {}
                Err(error) => writeln!(out, "Changes cannot be listed: {error:#}\n")?,
            }
            let auto = &review["auto_review"];
            if let Some(cleared) = auto["cleared"].as_bool() {
                writeln!(
                    out,
                    "Automatic reviewer ({}): {}: {}",
                    auto["reviewer"].as_str().unwrap_or("not called"),
                    if cleared {
                        "no problem found"
                    } else {
                        "escalated"
                    },
                    auto["reason"].as_str().unwrap_or_default()
                )?;
            }
            let kind = if review["waiting"] == true {
                "Approval"
            } else {
                "Review"
            };
            writeln!(
                out,
                "{kind} receipt {}",
                review["receipt"].as_str().unwrap_or_default()
            )?;
            out.flush()?;
        }
        Action::Merge {
            action: MergeAction::MarkReviewed { id, receipt },
        } => {
            human_command()?;
            let room = Room::open(room_path)?;
            println!(
                "{}",
                Jobs::new(&room).mark_reviewed(&room, &id, reviewer(), &receipt)?
            );
        }
        Action::Merge {
            action:
                MergeAction::Approve {
                    id,
                    receipt,
                    reason,
                    dropped,
                },
        } => {
            human_command()?;
            let room = Room::open(room_path)?;
            println!(
                "{}",
                calls::approve_review(&room, reviewer(), &id, &receipt, &reason, &dropped)?
            );
        }
        Action::Merge {
            action: MergeAction::SendBack { id, note, line },
        } => {
            human_command()?;
            let room = Room::open(room_path)?;
            let note =
                calls::send_back_note(&room, &id, note.as_deref().unwrap_or_default(), &line)?;
            println!("{}", calls::send_back_review(&room, &id, &note)?);
        }
        Action::Merge {
            action: MergeAction::Reject { id, reason },
        } => {
            human_command()?;
            let room = Room::open(room_path)?;
            println!(
                "{}",
                Jobs::new(&room).reject_review_by(&room, reviewer(), &id, &reason)?
            );
        }
        Action::Merge {
            action: MergeAction::AskLeader { id, reason },
        } => {
            user_command()?;
            let room = Room::open(room_path)?;
            println!(
                "{}",
                Jobs::new(&room).ask_leader_review(&room, &id, &reason)?
            );
        }
        Action::Merge {
            action: MergeAction::AiReview { agent, apply, ids },
        } => {
            human_command()?;
            let room = Room::open(room_path)?;
            let jobs = Jobs::new(&room);
            if apply {
                let done = jobs.bulk_review(&room, &agent, &ids)?;
                for failure in &done.failed {
                    println!("{}", failure.replace('\n', " "));
                }
                println!(
                    "Review done: {} reviewed, {} failed",
                    done.reviewed.len(),
                    done.failed.len()
                );
            } else {
                let plan = jobs.bulk_review_plan(&room, &agent)?;
                println!("{}", serde_json::to_string(&plan)?);
            }
        }
        Action::Merge {
            action: MergeAction::NextStep { id, step },
        } => {
            user_command()?;
            let room = Room::open(room_path)?;
            println!("{}", Jobs::new(&room).choose_next_step(&room, &id, step)?);
        }
        Action::Merge {
            action: MergeAction::Revert { id, only },
        } => {
            // Choosing the changes is the user's action; the whole job is also the leader's.
            if only.is_some() {
                user_command()?;
            } else {
                human_command()?;
            }
            println!(
                "{}",
                calls::revert_job(&Room::open(room_path)?, reviewer(), &id, only.as_deref())?
            );
        }
        Action::Merge {
            action: MergeAction::Retry { id },
        } => println!("{}", calls::retry_merge(&Room::open(room_path)?, &id)?),
        Action::Merge {
            action: MergeAction::Close { id, reason },
        } => {
            human_command()?;
            println!(
                "{}",
                calls::close_merge(&Room::open(room_path)?, &id, &reason)?
            );
        }
        Action::Merge {
            action: MergeAction::Ack { id, note, job },
        } => {
            human_command()?;
            println!(
                "{}",
                calls::acknowledge_outside(&Room::open(room_path)?, &id, &note, job.as_deref())?
            );
        }
        Action::Merge {
            action: MergeAction::Salvage { id },
        } => println!("{}", calls::salvage(&Room::open(room_path)?, &id)?),
        Action::Route {
            task,
            kind,
            session_hours,
        } => route_command(task, kind, session_hours, room_path)?,
        Action::Plan { action } => plan_command(action, room_path)?,
        Action::Vault { action } => vault_command(action, &cwd, room_path)?,
        Action::Note { action } => note_command(action, &cwd, room_path)?,
        Action::Session {
            action:
                SessionAction::Note {
                    asked,
                    done,
                    went_wrong,
                    learned,
                    decisions,
                    left,
                },
        } => session_note(asked, done, went_wrong, learned, decisions, left, room_path)?,
        Action::Worker {
            action: Some(WorkerAction::Login { account }),
            ..
        } => {
            human_command()?;
            account::worker_login(&account)?;
        }
        Action::Worker {
            action: Some(WorkerAction::Logins),
            ..
        } => account::worker_logins()?,
        Action::Worker {
            action: Some(WorkerAction::Reset { name }),
            ..
        } => {
            human_command()?;
            account::worker_reset(&name)?;
        }
        Action::Worker {
            action: None,
            once,
            max_hours,
        } => worker_command(once, max_hours, room_path)?,
        Action::Backlog {
            command:
                BacklogAction::Add {
                    task,
                    agent,
                    verify,
                    repeat,
                    edit,
                    moved,
                    read,
                },
        } => backlog_add(task, agent, verify, repeat, (edit, moved, read), room_path)?,
        Action::Backlog {
            command:
                BacklogAction::AddDoc {
                    modules,
                    missing,
                    limit,
                },
        } => backlog_add_doc(modules, missing, limit, room_path)?,
        Action::Backlog {
            command: BacklogAction::List,
        } => backlog_list(room_path)?,
        Action::Local {
            command: LocalAction::Busy,
        } => local_busy(room_path)?,
        Action::Mail { command } => mail_command(command, room_path)?,
        Action::Backlog {
            command: BacklogAction::Approve { file },
        } => backlog_approve(file, room_path)?,
        Action::Quota {
            agent,
            refresh,
            force,
            clear_provider,
        } => quota_command(agent, refresh, force, clear_provider, room_path)?,
        Action::Scores(args) => scores_cmd::run(&args, room_path)?,
        Action::Briefing { leader } => briefing_command(leader, room_path)?,
        Action::Open { agent, run } => open_command_run(agent, run, room_path)?,
        Action::Mcp {
            channel,
            print_instructions,
        } => mcp_command(channel, print_instructions, room_path)?,
    }
    Ok(())
}
