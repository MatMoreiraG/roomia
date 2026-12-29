use std::{
    env,
    io::{self, IsTerminal},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use chrono::Utc;
use roomia_core::{
    call_policy::RoomPolicy,
    jobs::Reviewer,
    leader_switch,
    registry::RoomPaths,
    room::Room,
    room_data, trust,
    view::{Mode as ViewMode, Options as ViewOptions, RoomEntry, RoomView, RoomsIndex},
};

use super::{
    args::{DeleteArgs, LeaderSwitchAction},
    common::{human_command, reviewer},
};
use crate::profiles;
#[cfg(any(target_os = "macos", all(target_os = "linux", target_env = "gnu")))]
use crate::providers;

/// `roomia rooms rename NAME`. The core journal moves the project folder and repairs the stores
/// it covers; the saved leader sessions are staged before it and moved once it commits. A saved
/// leader folder outside the project (the shell's folder) is kept as it is.
#[cfg(any(target_os = "macos", all(target_os = "linux", target_env = "gnu")))]
fn rename_room(room: &Room, name: &str) -> Result<()> {
    use roomia_core::{leaders, room_locator};

    let id = match room.id()? {
        Some(id) => id,
        None => room.enroll()?,
    };
    let location = room_locator::locate(
        &id,
        room_locator::Candidates {
            room: Some(room.path()),
            workspace: None,
        },
    )?;
    anyhow::ensure!(
        !location.moved(),
        "room {id} was moved outside Roomia from {} to {}; run `roomia rooms relink` in its new folder",
        location.recorded_room.display(),
        location.room.display()
    );
    let leaders_dir = leaders::directory()?;
    let room_id = id.to_string();
    let blocking = leaders::blocking_for(
        &leaders_dir,
        room.path(),
        Some(&room_id),
        &RoomPaths::read(),
    );
    if !blocking.is_empty() {
        let list: Vec<String> = blocking
            .iter()
            .map(|leader| format!("PID {} ({})", leader.pid, leader.program))
            .collect();
        anyhow::bail!(
            "rename deferred while a leader of this room runs: {}; end it, then rename",
            list.join(", ")
        );
    }
    // Records of leaders that already exited would defer the move; remove them as `lead` does.
    leaders::sweep(&leaders_dir);
    let target = location
        .workspace
        .parent()
        .context("the project folder has no parent")?
        .join(name);
    let new_room = match location.room.strip_prefix(&location.workspace) {
        Ok(relative) if relative.as_os_str().is_empty() => target.clone(),
        Ok(relative) => target.join(relative),
        Err(_) => location.room.clone(),
    };
    let (history, staged) = leaders::stage_history_move(
        &leaders_dir,
        room.path(),
        &new_room,
        Some(&room_id),
        Some(&location.workspace),
        Some(&target),
    )?;
    let outcome = room_locator::rename_with(
        room,
        name,
        Some(&providers::claude_code::job_channel::ClaudeChannelRename),
    )?;
    println!("Renamed workspace to {}", outcome.workspace.display());
    println!(
        "Retained worktree records repaired: {}",
        outcome.repaired_worktrees
    );
    match leaders::commit_history_move(&leaders_dir, &history, &staged) {
        Ok(()) => println!("Saved leader sessions moved: {}", staged.len()),
        Err(error) => eprintln!(
            "The room was renamed, but its saved leader sessions stayed under key {}: {error:#}",
            history.old_key
        ),
    }
    Ok(())
}

/// `roomia rooms relink`: verify the room at its current folder by its marker and directory
/// identity, adopt a move made outside Roomia when it can be verified, then move saved leader
/// sessions still kept under an earlier name.
fn relink_room(room: &Room, workspace: Option<&Path>) -> Result<()> {
    use roomia_core::room_locator;

    let id = room
        .id()?
        .context("this room has no identity marker, so there is nothing to relink")?;
    // Enrolling adopts a room whose recorded folder is gone when discovery verifies the move;
    // otherwise it refuses, keeping a copy or a room with a live job untouched.
    room.enroll()?;
    let location = room_locator::locate(
        &id,
        room_locator::Candidates {
            room: Some(room.path()),
            workspace,
        },
    )?;
    anyhow::ensure!(
        !location.moved(),
        "room {id} was moved outside Roomia: recorded at {} (project {}), found at {} (project {}), \
         but the move could not be verified. Move the folders back, then use `roomia rooms rename \
         NAME`, which renames the project inside the same parent folder",
        location.recorded_room.display(),
        location.recorded_workspace.display(),
        location.room.display(),
        location.workspace.display()
    );
    println!(
        "Room {id} is registered at {} (project {})",
        location.room.display(),
        location.workspace.display()
    );
    println!(
        "Saved leader sessions moved: {}",
        repair_leader_history(room)?
    );
    Ok(())
}

/// Move the room's saved leader sessions from its original and recorded keys to its current one.
fn repair_leader_history(room: &Room) -> Result<usize> {
    roomia_core::leaders::repair_history_located(
        &roomia_core::leaders::directory()?,
        room,
        &RoomPaths::read(),
    )
}

pub(crate) fn status_command(json: bool, all: bool, room_path: &Path) -> Result<()> {
    anyhow::ensure!(
        room_path.join("sessions.json").is_file(),
        "there is no room here: run `roomia init` to create one"
    );
    let room = Room::open(room_path)?;
    let view = RoomView::build(
        &room,
        &ViewOptions {
            mode: ViewMode::ReadOnly,
            now: Utc::now(),
            progress_bytes: if json { 65_536 } else { 0 },
        },
    )?;
    if json {
        // The same discovery as `rooms prune` and the app: moved rooms show where they are.
        let rooms = RoomsIndex::read_located(all, &RoomPaths::read())?;
        let mut room_json = serde_json::json!(view);
        // #178: the pins this room sees, so another room's reservation is in the JSON too.
        room_json["reservations"] = serde_json::json!(
            roomia_core::pin::reservations(&room)
                .into_iter()
                .map(|(agent, reservation)| serde_json::json!({
                    "agent": agent,
                    "reserved": reservation.reason,
                    "room": reservation.room,
                    "stale": reservation.stale,
                }))
                .collect::<Vec<_>>()
        );
        room_json["mail"] = serde_json::json!(roomia_core::leader_mail::watermark(room.path())?);
        if all
            && let Ok(queue) = &view.merge_queue
            && !queue.acknowledged_outside.is_empty()
        {
            // `status --all` keeps the acknowledged landings (each carries `acknowledged`).
            let mut list = room_json["merge_queue"]["landed_outside"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            list.extend(
                queue
                    .acknowledged_outside
                    .iter()
                    .map(|entry| serde_json::json!(entry)),
            );
            room_json["merge_queue"]["landed_outside"] = list.into();
        }
        println!(
            "{}",
            serde_json::json!({ "room": room_json, "rooms": rooms })
        );
    } else {
        println!(
            "{} ({}/{} chairs busy)",
            view.project, view.chairs.busy, view.chairs.total
        );
        if let Some(usage) = view.leader_usage {
            println!("{}", usage.session_summary());
            println!(
                "Leader tokens, sessions active today (UTC): {}",
                usage.today.summary()
            );
            println!(
                "Leader tokens, sessions active in 7 days: {}",
                usage.week.summary()
            );
        }
        for (agent, reservation) in roomia_core::pin::reservations(&room) {
            println!("{agent}: {}", reservation.reason);
        }
        for agent in roomia_core::pin::pinned_agents(&room) {
            println!("{agent}: reserved for this room.");
        }
        if let Ok(queue) = &view.merge_queue
            && queue.job_records > 0
        {
            let share = queue
                .landed_outside_share
                .map_or("n/a".to_owned(), |share| format!("{share:.1}%"));
            println!(
                "Landed outside the queue: {} of {} job records ({share})",
                queue.landed_outside_count, queue.job_records
            );
        }
        for (id, reason) in view.outside_plan_reasons {
            println!("Job {id} is outside a plan. {reason}");
        }
    }
    Ok(())
}

#[cfg(any(target_os = "macos", all(target_os = "linux", target_env = "gnu")))]
pub(crate) fn rooms_rename(name: String, room_path: &Path) -> Result<()> {
    human_command()?;
    rename_room(&Room::open(room_path)?, &name)?;
    Ok(())
}

#[cfg(any(target_os = "macos", all(target_os = "linux", target_env = "gnu")))]
pub(crate) fn rooms_recover_rename(operation: String) -> Result<()> {
    human_command()?;
    let outcome = roomia_core::room_locator::recover_rename_with(
        &operation,
        Some(&providers::claude_code::job_channel::ClaudeChannelRename),
    )?;
    println!(
        "Recovered workspace rename to {}",
        outcome.workspace.display()
    );
    println!(
        "Retained worktree records repaired: {}",
        outcome.repaired_worktrees
    );
    // The interrupted process may have died before moving the saved leader sessions.
    let room = [".roomia", "room"]
        .into_iter()
        .map(|name| outcome.workspace.join(name))
        .chain([outcome.workspace.clone()])
        .find_map(|path| Room::open(path).ok());
    if let Some(room) = room {
        println!(
            "Saved leader sessions moved: {}",
            repair_leader_history(&room)?
        );
    }
    Ok(())
}

pub(crate) fn rooms_relink(workspace: Option<PathBuf>, room_path: &Path) -> Result<()> {
    human_command()?;
    relink_room(&Room::open(room_path)?, workspace.as_deref())?;
    Ok(())
}

/// The room in `dir`, `dir/room` or `dir/.roomia`: the first holding a `sessions.json`, as the
/// app's Open room finds it.
pub(crate) fn room_in(dir: &Path) -> Result<Room> {
    let dir = roomia_platform::fs::canonicalize(dir)
        .with_context(|| format!("could not open folder {}", dir.display()))?;
    let found = [dir.clone(), dir.join("room"), dir.join(".roomia")]
        .into_iter()
        .find(|candidate| candidate.join("sessions.json").is_file())
        .with_context(|| format!("no room in {}", dir.display()))?;
    Room::open(found)
}

/// `roomia rooms add DIR`: the app's Open room.
pub(crate) fn rooms_add(dir: &Path) -> Result<()> {
    human_command()?;
    let room = room_in(dir)?;
    roomia_core::registry::register_room(room.path(), Utc::now())?;
    println!("Added {} to the rooms list", room.path().display());
    Ok(())
}

/// `roomia rooms delete DIR`: the app's Delete dialog, one flag per checkbox, refused for the
/// same reasons. --forget-only removes the list entry at once. The other parts are all checked
/// first, and removed only with --yes. The path checks are core's `room_data`.
pub(crate) fn rooms_delete(dir: &Path, parts: &DeleteArgs) -> Result<()> {
    human_command()?;
    // The app's order: data first and the list entry last, so a failure leaves the room listed.
    let chosen: Vec<RoomPart> = [
        (parts.sessions, RoomPart::Sessions),
        (parts.jobs, RoomPart::Jobs),
        (parts.vault, RoomPart::Vault),
        (parts.settings, RoomPart::Settings),
        (parts.list_entry, RoomPart::ListEntry),
    ]
    .into_iter()
    .filter_map(|(picked, part)| picked.then_some(part))
    .collect();
    anyhow::ensure!(
        parts.forget_only || !chosen.is_empty(),
        "nothing chosen: pass --forget-only to only remove the room from the list, or name each \
         part to remove with --list-entry, --settings, --sessions, --jobs or --vault"
    );
    let room = room_in(dir)?;
    ensure_room_idle(&room)?;
    ensure_room_not_moved(&room)?;
    let path = room.path().display();
    if parts.forget_only {
        if roomia_core::registry::forget_room(&room)? {
            println!("Removed {path} from the rooms list; its folder and data stay");
        } else {
            println!("{path} was not in the rooms list");
        }
        return Ok(());
    }
    let project = room_data::project_of(&room).map_err(anyhow::Error::msg)?;
    // Every chosen part passes its checks before any is removed.
    let mut planned = Vec::new();
    for part in &chosen {
        planned.extend(part.plan(&room, &project)?);
    }
    if !parts.yes {
        println!("Would remove from the room {path}:");
        for line in planned {
            println!("  {line}");
        }
        println!("Nothing was changed. Run again with --yes to remove it.");
        return Ok(());
    }
    for part in chosen {
        println!("{}", part.remove(&room, &project)?);
    }
    Ok(())
}

/// One part of a room that `roomia rooms delete` can remove.
#[derive(Clone, Copy)]
enum RoomPart {
    Sessions,
    Jobs,
    Vault,
    Settings,
    ListEntry,
}

impl RoomPart {
    fn flag(self) -> &'static str {
        match self {
            Self::Sessions => "--sessions",
            Self::Jobs => "--jobs",
            Self::Vault => "--vault",
            Self::Settings => "--settings",
            Self::ListEntry => "--list-entry",
        }
    }

    /// What removing this part takes away, one line each, after its checks. Changes nothing in
    /// the room or the project.
    fn plan(self, room: &Room, project: &Path) -> Result<Vec<String>> {
        use roomia_core::leaders;

        let flag = self.flag();
        let lines = match self {
            Self::Sessions => {
                let id = room.id()?.map(|id| id.to_string());
                let saved = leaders::sessions_for_located(
                    &leaders::directory()?,
                    room.path(),
                    id.as_deref(),
                    &RoomPaths::read(),
                );
                let line = format!("saved leader sessions ({}) and history", saved.len());
                vec![line]
            }
            Self::Jobs => entry_lines(room_data::jobs_targets(room, project))?,
            Self::Vault => entry_lines(room_data::vault_targets(room, project))?,
            Self::Settings => {
                let mut lines = entry_lines(room_data::settings_targets(room, project))?;
                for line in &mut lines {
                    if line.ends_with("room.toml") {
                        line.push_str(" (all but where the project is)");
                    }
                }
                if trust::entries()?.contains(project) {
                    lines.push(format!("the trust record of {}", project.display()));
                }
                lines
            }
            Self::ListEntry => vec!["the room's entry in the rooms list".to_owned()],
        };
        if lines.is_empty() {
            return Ok(vec![format!("{flag}: nothing to remove")]);
        }
        Ok(lines
            .into_iter()
            .map(|line| format!("{flag}: {line}"))
            .collect())
    }

    /// Removes this part and says what went.
    fn remove(self, room: &Room, project: &Path) -> Result<String> {
        use roomia_core::leaders;

        Ok(match self {
            Self::Sessions => {
                let dir = leaders::directory()?;
                let removed = leaders::forget_history_located(&dir, room, &RoomPaths::read())?;
                format!("{removed} saved leader session(s) removed")
            }
            Self::Jobs => {
                let removed = room_data::remove_jobs(room, project).map_err(anyhow::Error::msg)?;
                format!("Job records removed; {removed} kept checkout(s) removed")
            }
            Self::Vault => {
                room_data::remove_vault(room, project).map_err(anyhow::Error::msg)?;
                "Vault notes, memory graph, minutes and deliverables removed".to_owned()
            }
            Self::Settings => {
                room_data::reset_settings(room, project).map_err(anyhow::Error::msg)?;
                "Settings reset; trust record and usage history removed".to_owned()
            }
            Self::ListEntry => {
                if roomia_core::registry::forget_room(room)? {
                    "Removed from the rooms list".to_owned()
                } else {
                    "It was not in the rooms list".to_owned()
                }
            }
        })
    }
}

/// The paths a `room_data` check found, for printing. A link says that only it goes.
fn entry_lines(targets: Result<Vec<PathBuf>, String>) -> Result<Vec<String>> {
    Ok(targets
        .map_err(anyhow::Error::msg)?
        .into_iter()
        .map(|target| {
            if target.is_symlink() {
                format!("{} (a link; what it points to stays)", target.display())
            } else {
                target.display().to_string()
            }
        })
        .collect())
}

/// Refuses while a leader of the room runs, or one of its jobs runs, waits or is queued.
fn ensure_room_idle(room: &Room) -> Result<()> {
    use roomia_core::leaders;

    let id = room.id()?.map(|id| id.to_string());
    let blocking = leaders::blocking_for(
        &leaders::directory()?,
        room.path(),
        id.as_deref(),
        &RoomPaths::read(),
    );
    if !blocking.is_empty() {
        let list: Vec<String> = blocking
            .iter()
            .map(|leader| format!("PID {} ({})", leader.pid, leader.program))
            .collect();
        anyhow::bail!(
            "a leader of this room runs: {}; end it first",
            list.join(", ")
        );
    }
    if room.path().join("jobs").is_dir() {
        let pending = roomia_core::view::job_history(room, Utc::now())?
            .iter()
            .filter(|job| job.status.pending())
            .count();
        anyhow::ensure!(
            pending == 0,
            "{pending} job(s) of this room run, wait or are queued; let them finish or cancel them first"
        );
    }
    Ok(())
}

/// Refuses a room whose project folder is gone, or that moved since it was recorded.
fn ensure_room_not_moved(room: &Room) -> Result<()> {
    use roomia_core::room_locator;

    let workspace = room.workspace();
    let workspace = roomia_platform::fs::canonicalize(&workspace)
        .with_context(|| format!("could not resolve project folder {}", workspace.display()))?;
    if let Some(id) = room.id()? {
        let location = room_locator::locate(
            &id,
            room_locator::Candidates {
                room: Some(room.path()),
                workspace: Some(&workspace),
            },
        )?;
        anyhow::ensure!(
            !location.moved(),
            "the room or project moved; run `roomia rooms relink` first"
        );
    }
    Ok(())
}

/// `roomia rooms`: one line per room of the index — name, chairs busy of total, the
/// five-hour token spend and the agents seated, if any.
pub(crate) fn rooms_list(json: bool, all: bool) -> Result<()> {
    // The same discovery as `status --json` and the app: moved rooms show where they are.
    let index = RoomsIndex::read_located(all, &RoomPaths::read())?;
    if json {
        println!("{}", serde_json::to_string(&index)?);
        return Ok(());
    }
    for entry in &index.rooms {
        let total = if entry.exists {
            Room::open(&entry.room)
                .ok()
                .and_then(|room| RoomPolicy::load(room.path()).ok())
                .map(|policy| policy.chairs)
        } else {
            None
        };
        let chairs = format!(
            "{}/{} chairs",
            entry.chairs_busy,
            total.map_or_else(|| "?".to_owned(), |total| total.to_string())
        );
        let agents = if entry.agents.is_empty() {
            String::new()
        } else {
            format!("  {}", entry.agents.join(", "))
        };
        println!(
            "{}  {chairs}  {} tok{agents}",
            room_name(entry),
            entry.spend_short()
        );
    }
    Ok(())
}

/// The room's name for the listing: its project, or the folder around a bare `.roomia`/`room`
/// directory (which `project_name` would report as `.roomia` or `room`).
fn room_name(entry: &RoomEntry) -> String {
    if let Some(project) = &entry.project
        && !matches!(project.as_str(), ".roomia" | "room")
    {
        return project.clone();
    }
    let folder = match entry.room.file_name().and_then(|name| name.to_str()) {
        Some(".roomia" | "room") => entry.room.parent().unwrap_or(&entry.room),
        _ => &entry.room,
    };
    folder
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| entry.room.display().to_string())
}

pub(crate) fn rooms_prune(confirm: bool) -> Result<()> {
    if confirm {
        human_command()?;
    }
    let pruned = roomia_core::registry::prune_missing(confirm)?;
    if pruned.missing.is_empty() {
        println!("No registry entries with missing room folders.");
    }
    for room in &pruned.missing {
        let action = if confirm {
            "Removed registry entry for"
        } else {
            "Would remove registry entry for"
        };
        println!("{action} {}", room.display());
    }
    for (recorded, current) in &pruned.moved {
        println!(
            "Kept {}: the room is now at {}",
            recorded.display(),
            current.display()
        );
    }
    for room in &pruned.pending {
        println!(
            "Kept {}: an interrupted rename fences it; `roomia status` in the room names the operation to recover",
            room.display()
        );
    }
    if !confirm && !pruned.missing.is_empty() {
        println!("Run `roomia rooms prune --confirm` to remove these entries.");
    }
    Ok(())
}

pub(crate) fn leader_switch_command(action: LeaderSwitchAction, room_path: &Path) -> Result<()> {
    let room = Room::open(room_path)?;
    match action {
        LeaderSwitchAction::Request { account } => {
            human_command()?;
            println!("{}", leader_switch::request(&room, &account)?);
        }
        LeaderSwitchAction::Status => {
            let status = leader_switch::pending(&room).map(|request| {
                serde_json::json!({
                    "id": request.id,
                    "to": request.to,
                    "requested_at": request.requested_at,
                    "ready": leader_switch::ready(&room, &request.id),
                })
            });
            println!("{}", serde_json::to_string(&status)?);
        }
        LeaderSwitchAction::Cancel => {
            human_command()?;
            leader_switch::cancel(&room)?;
        }
    }
    Ok(())
}

pub(crate) fn init_command(
    workspace: Option<PathBuf>,
    temporary: bool,
    profile: Option<String>,
    cwd: PathBuf,
    room_path: &Path,
) -> Result<()> {
    human_command()?;
    let existing = room_path.join("sessions.json").try_exists()?;
    let configured = existing
        || room_path.join("room.toml").try_exists()?
        || room_path.join("routing.toml").try_exists()?;
    // A new `.roomia` room works on the project folder that holds it, not on itself.
    let workspace = workspace.or_else(|| {
        (room_path.file_name().is_some_and(|name| name == ".roomia")
            && !room_path.join("room.toml").try_exists().unwrap_or(true))
        .then(|| room_path.parent().map(Path::to_owned))
        .flatten()
        .map(|dir| {
            if dir.as_os_str().is_empty() {
                cwd.clone()
            } else {
                dir
            }
        })
    });
    // roomia never runs `git init`; stop before any room file is written.
    roomia_core::workspace::require_git_repository(
        &cwd.join(workspace.as_deref().unwrap_or(room_path)),
    )?;
    let room = if configured {
        // An existing room keeps its files; only missing ones are added, as before.
        if let Some(name) = &profile {
            anyhow::bail!(
                "{} already holds a room configuration; `roomia init {name}` only \
                 creates a new room",
                room_path.display()
            );
        }
        Room::init_with_workspace(room_path, workspace.as_deref())?
    } else {
        let first_run = profile.is_none()
            && env::var_os("ROOMIA_ROLE").is_none()
            && io::stdin().is_terminal()
            && roomia_core::profile::setup::first_run()?;
        let name = if first_run {
            // The first room on this machine: answer the install questions first.
            profiles::setup(
                &profiles::SetupOptions {
                    name: None,
                    make_default: None,
                },
                &mut io::stdin().lock(),
                &mut io::stdout(),
                true,
                &cwd,
            )?
        } else {
            profile.map_or_else(roomia_core::profile::default_name, Ok)?
        };
        let path = cwd.join(room_path);
        let agents_from = workspace.as_ref().map_or(&path, |dir| dir);
        let rendered = profiles::render_for_init(&name, &path, &cwd.join(agents_from))?;
        let room = Room::init_from_profile(room_path, workspace.as_deref(), &rendered)?;
        println!(
            "created a room at {} with profile {name}",
            room.path().display()
        );
        room
    };
    // The vault needs git; a room without it still works, so a failure is only reported.
    if let Err(error) = roomia_core::vault::Vault::init(room.path(), &room.workspace()) {
        eprintln!("could not create the room vault: {error:#}; run `roomia vault init` later");
    }
    if temporary {
        roomia_core::registry::mark_temporary(&room)?;
    }
    let _ = roomia_core::registry::register_room(room.path(), Utc::now());
    if !trust::is_trusted(&room)? {
        if !existing && env::var_os("ROOMIA_ROLE").is_none() && io::stdin().is_terminal() {
            use io::Write;
            eprint!("{} [y/N] ", trust::question(&room.workspace()));
            io::stderr().flush()?;
            let mut answer = String::new();
            io::stdin().read_line(&mut answer)?;
            if matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
                trust::set(&room.workspace(), true)?;
            }
        }
        if !trust::is_trusted(&room)? {
            eprintln!("{}", cli_trust_notice(&room));
        }
    }
    Ok(())
}

/// The untrusted notice, worded to whoever reads it: the user in their own terminal, else the
/// agent that has to ask them.
pub(crate) fn cli_trust_notice(room: &Room) -> String {
    if reviewer() == Reviewer::User {
        trust::user_notice(room)
    } else {
        trust::notice(room)
    }
}
