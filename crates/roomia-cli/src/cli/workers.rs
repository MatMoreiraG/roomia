use std::{io, path::Path};

use anyhow::Result;
use roomia_core::{instances as core_instances, room::Room, route::Settings, worker};

#[cfg(test)]
use super::test_support::with_test_home;
use super::{args::MailAction, common::human_command};

#[cfg(target_os = "linux")]
use {
    super::call::route_task,
    crate::{calls, instances::InstanceLogin, profiles},
    anyhow::Context,
    roomia_core::{call_policy::RoomPolicy, jobs::Jobs, roles},
    std::time::Duration,
};

#[cfg(not(target_os = "linux"))]
pub(crate) fn worker_command(
    _once: bool,
    _max_hours: Option<f64>,
    _room_path: &Path,
) -> Result<()> {
    anyhow::bail!("roomia worker runs backlog jobs only on Linux")
}

#[cfg(target_os = "linux")]
pub(crate) fn worker_command(once: bool, max_hours: Option<f64>, room_path: &Path) -> Result<()> {
    human_command()?;
    let room = Room::open(room_path)?;
    profiles::ensure_room_valid(&room)?;
    let max_duration = max_hours
        .map(|hours| Duration::try_from_secs_f64(hours * 3600.0))
        .transpose()
        .context("--max-hours must be finite and nonnegative")?;
    use roomia_core::platform::linux::{install_worker_shutdown, worker_stop_requested};
    install_worker_shutdown()?;
    worker::run(
        &room,
        once,
        max_duration,
        worker_stop_requested,
        |agent, prompt, access| {
            let policy = RoomPolicy::load(room.path())?;
            // C11: through the one door, the worker gets the same job record, lock
            // and quota check as the leader's calls.
            if policy.runner()? == roomia_core::call_policy::Runner::Detached {
                return calls::worker_call(&room, agent, prompt, access);
            }
            let settings = Settings::load(room.path())?;
            let names = if agent == "auto" {
                route_task(&room, prompt, None, None, &settings)?
                    .ranked
                    .into_iter()
                    .map(|candidate| candidate.agent)
                    .collect()
            } else {
                vec![agent.to_owned()]
            };
            let general = roomia_core::settings::SettingsFile::load_default()
                .map(|file| file.settings().clone())
                .unwrap_or_default();
            let mut candidates = resolve_worker_candidates(&room, &settings, names)?
                .into_iter()
                .peekable();
            while let Some((name, instance)) = candidates.next() {
                let (mut config, _) =
                    calls::config(&name, &Default::default(), &settings, &policy, &general);
                instance.configure(&mut config);
                instance.bind_login(&mut config)?;
                // A junior or senior task declares its file access in its headers (#227).
                let role = settings
                    .authorize_role(
                        &roles::Policy::load(&room)?,
                        instance.name(),
                        instance.adapter().name(),
                        config.role.as_deref(),
                    )?
                    .role;
                roomia_core::access::require(role, access.as_ref())?;
                let adapter = instance.adapter().adapter(config.clone());
                // The declaration goes on the job record, so the job is made here.
                let result = match &access {
                    Some(access) => Jobs::new(&room).run_sync_with(
                        adapter.name(),
                        &config,
                        prompt,
                        |_| adapter.call(&room, prompt),
                        |turn| turn.result(adapter.name(), &config),
                        roomia_core::jobs::Submission {
                            access: Some(access.clone()),
                            ..Default::default()
                        },
                    ),
                    None => adapter.call(&room, prompt),
                };
                if candidates.peek().is_none()
                    || !result
                        .as_ref()
                        .is_err_and(|error| error.is::<roomia_core::quota::LimitReached>())
                {
                    return Ok((adapter.name().to_owned(), result));
                }
            }
            anyhow::bail!("no agent to call")
        },
    )?;
    Ok(())
}

#[cfg(any(target_os = "linux", test))]
fn resolve_worker_candidates(
    room: &Room,
    settings: &Settings,
    names: Vec<String>,
) -> Result<Vec<(String, core_instances::Instance)>> {
    let mut reserved = None;
    let candidates = names
        .into_iter()
        .map(|name| {
            let instance = core_instances::Instance::resolve(room, settings, &name)?;
            Ok((name, instance))
        })
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .filter(
            |(_, instance)| match roomia_core::pin::reserved_elsewhere(room, instance.name()) {
                Some(reservation) => {
                    let _ = reserved.get_or_insert(reservation);
                    false
                }
                None => true,
            },
        )
        .collect::<Vec<_>>();
    if candidates.is_empty()
        && let Some(reservation) = reserved
    {
        anyhow::bail!("{}", reservation.reason);
    }
    Ok(candidates)
}

pub(crate) fn backlog_add(
    task: String,
    agent: Option<String>,
    verify: Option<String>,
    repeat: bool,
    (edit, moved, read): (Vec<String>, Vec<String>, Vec<String>),
    room_path: &Path,
) -> Result<()> {
    human_command()?;
    let room = Room::open(room_path)?;
    if let Some(agent) = agent.as_deref().filter(|agent| *agent != "auto") {
        core_instances::Instance::resolve(&room, &Settings::load(room.path())?, agent)?;
    }
    let workspace = room.workspace();
    // The worker checks the role when the task runs; only then is it known.
    let access = roomia_core::access::JobAccess::declare(workspace.as_path(), edit, moved, read)?
        .unwrap_or_default();
    let path = worker::add_declared(
        &room,
        &task,
        agent.as_deref(),
        verify.as_deref(),
        repeat,
        &access,
    )?;
    println!("{}", path.display());
    Ok(())
}

pub(crate) fn backlog_add_doc(
    modules: Vec<String>,
    missing: bool,
    limit: u32,
    room_path: &Path,
) -> Result<()> {
    // The prompt and verify command are fixed; only a checked module path varies.
    let room = Room::open(room_path)?;
    if missing {
        anyhow::ensure!(limit >= 1, "--limit must be at least 1");
        let mut pending = worker::undocumented(&room)?;
        if pending.is_empty() {
            println!("every module has a draft");
            return Ok(());
        }
        let limit = usize::try_from(limit).unwrap_or(usize::MAX);
        let rest = if pending.len() > limit {
            pending.split_off(limit)
        } else {
            Vec::new()
        };
        for module in &pending {
            println!("{}", worker::add_doc(&room, module)?.display());
        }
        if !rest.is_empty() {
            println!("{} more without a draft", rest.len());
        }
        return Ok(());
    }
    for module in &modules {
        println!("{}", worker::add_doc(&room, module)?.display());
    }
    Ok(())
}

pub(crate) fn backlog_list(room_path: &Path) -> Result<()> {
    let room = Room::open(room_path)?;
    for (path, approved) in worker::list(&room)? {
        let mut status = if approved {
            "approved".to_owned()
        } else {
            "pending approval".to_owned()
        };
        if let Some(waiting) = worker::waiting(&room, &path)? {
            status.push_str(&format!(" — {waiting}"));
        }
        println!(
            "{} — {status}",
            path.file_name().unwrap_or_default().to_string_lossy()
        );
    }
    Ok(())
}

pub(crate) fn local_busy(room_path: &Path) -> Result<()> {
    let busy = roomia_core::adapters::local::busy(&Room::open(room_path)?)?;
    if busy.is_busy() {
        println!("busy: {busy}");
    } else {
        println!("idle: {busy}");
        std::process::exit(1);
    }
    Ok(())
}

pub(crate) fn mail_command(command: MailAction, room_path: &Path) -> Result<()> {
    human_command()?;
    let room = Room::open(room_path)?;
    match command {
        MailAction::Await => {
            use roomia_core::leader_mail::{Listen, WAIT_TIMEOUT, listen};

            match listen(room.path(), WAIT_TIMEOUT)? {
                Listen::Mail(number) => {
                    println!("mail {number}");
                }
                Listen::Timeout => {
                    println!("no mail");
                    std::process::exit(1);
                }
                Listen::Busy => {
                    eprintln!("another mail waiter is already listening");
                    std::process::exit(2);
                }
            }
        }
        MailAction::Read => {
            println!("{}", roomia_core::leader_mail::read_text(room.path())?);
        }
        MailAction::Status { json } => {
            let watermark = roomia_core::leader_mail::watermark(room.path())?;
            if json {
                println!("{}", serde_json::to_string(&watermark)?);
            } else {
                match watermark.unread {
                    Some(seq) => println!("unread: {seq}"),
                    None => println!("unread: none"),
                }
                println!("acknowledged: {}", watermark.acknowledged);
            }
        }
    }
    Ok(())
}

pub(crate) fn backlog_approve(file: String, room_path: &Path) -> Result<()> {
    human_command()?;
    worker::approve(&Room::open(room_path)?, &file, io::stdout().lock())?;
    Ok(())
}

#[cfg(test)]
#[test]
fn worker_candidates_skip_or_refuse_pinned_agents() {
    with_test_home(
        "cli::workers::worker_candidates_skip_or_refuse_pinned_agents",
        |home| {
            let owner = Room::init(home.join("owner")).unwrap();
            let other = Room::init(home.join("other")).unwrap();
            let settings = Settings::load(other.path()).unwrap();

            roomia_core::pin::set_pin(&owner, "codex").unwrap();

            let kept =
                resolve_worker_candidates(&other, &settings, vec!["codex".into(), "claude".into()])
                    .unwrap();
            assert_eq!(kept.len(), 1);
            assert_eq!(kept[0].1.name(), "claude");

            roomia_core::pin::set_pin(&owner, "claude").unwrap();
            let expected = roomia_core::pin::reserved_elsewhere(&other, "codex")
                .unwrap()
                .reason;
            let Err(err) =
                resolve_worker_candidates(&other, &settings, vec!["codex".into(), "claude".into()])
            else {
                panic!("expected reserved candidates to be refused");
            };
            assert_eq!(err.to_string(), expected);
        },
    );
}
