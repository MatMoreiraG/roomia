//! Commands for what only the desktop app did: unset a room setting, hide and show a room,
//! switch the leader, answer every approval and clear a general budget. The callers in
//! `main.rs` check who runs them unless the function here says it does.

use std::{
    env,
    io::{self, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use chrono::Utc;
use roomia_core::{
    call_approval,
    leader_switch,
    names::Names,
    profile::custom::{self, Seen},
    quota::{BudgetsFile, Period},
    registry::RoomPaths,
    room::Room,
    settings::{Approvals, HIDDEN_ROOMS_KEY, SettingsFile},
};

/// `roomia room unset KEY`.
pub fn room_unset(room: &Room, key: &str) -> Result<()> {
    let seen = Seen::read(room.path())?;
    let change = if key.starts_with("routing.") {
        custom::unset_routing(room.path(), key, &seen, "user (cli)")?
    } else {
        custom::unset_room(room.path(), key, &seen, "user (cli)")?
    };
    match change.from {
        Some(from) => println!("{}: {from} -> (not set)", change.setting),
        None => println!("{} was not set", change.setting),
    }
    crate::profiles::after_write(room);
    Ok(())
}

/// `roomia rooms hide DIR` and `rooms show DIR`, the app's `sidebar.hidden_rooms`: a room is
/// hidden under its id, or under its folder when it has none.
pub fn set_room_hidden(dir: &Path, hidden: bool) -> Result<()> {
    let id_of = |room: &Room| {
        RoomPaths::read()
            .current(room.path())
            .map(|location| location.id.to_string())
    };
    let mut file = SettingsFile::load_default()?;
    let mut list = file.settings().sidebar.hidden_rooms.clone();
    let before = list.len();
    if hidden {
        let room = crate::room_in(dir)?;
        let folder = room.path().to_string_lossy().into_owned();
        let id = id_of(&room);
        let listed = list
            .iter()
            .any(|key| *key == folder || Some(key) == id.as_ref());
        if !listed {
            list.push(id.unwrap_or(folder));
        }
    } else {
        // DIR as given too: a hidden room's folder may be gone.
        let mut keys = vec![dir.to_string_lossy().into_owned()];
        if let Ok(room) = crate::room_in(dir) {
            keys.push(room.path().to_string_lossy().into_owned());
            keys.extend(id_of(&room));
        }
        list.retain(|key| !keys.contains(key));
    }
    if list.len() == before {
        let state = if hidden {
            "already hidden"
        } else {
            "not hidden"
        };
        println!("{} is {state}", dir.display());
        return Ok(());
    }
    if list.is_empty() {
        file.unset(HIDDEN_ROOMS_KEY)?;
    } else {
        file.set(HIDDEN_ROOMS_KEY, serde_json::json!(list))?;
    }
    let done = if hidden { "Hid" } else { "Showing" };
    println!("{done} {}", dir.display());
    Ok(())
}

/// `roomia leader switch ACCOUNT`: files the request the app's switcher files. A terminal
/// cannot start the new leader inside the old one's window, so it prints what is left to do.
pub fn leader_switch(room: &Room, account: &str) -> Result<()> {
    let id = leader_switch::request(room, account)?;
    println!("Requested a leader switch to {account} (request {id}).");
    println!(
        "A Claude leader with job notices is told itself; give any other leader this text:\n{}",
        leader_switch::handoff_instruction(account)
    );
    println!(
        "When it has handed off, end it, run `roomia leader-switch cancel` to clear the request, \
         then `roomia lead {account}`."
    );
    Ok(())
}

impl From<crate::ApprovalAnswer> for call_approval::Answer {
    fn from(answer: crate::ApprovalAnswer) -> Self {
        match answer {
            crate::ApprovalAnswer::Approve => Self::Approve,
            crate::ApprovalAnswer::Deny => Self::Deny,
        }
    }
}

/// `roomia approvals answer --all approve|deny`: shows the waiting requests and answers those,
/// none filed later. Approving asks once. Refused outside the user's own terminal.
pub fn answer_all(
    answer: call_approval::Answer,
    room_path: &Path,
    explicit_room: Option<&Path>,
    names: &Names,
    timeouts: &Approvals,
) -> Result<()> {
    call_approval::ensure_user(|key| env::var_os(key).is_some())?;
    let mut terminal = roomia_core::platform::user_terminal().context(
        "Only the user can answer an approval request, in their own terminal outside agent sessions",
    )?;
    let now = Utc::now();
    let mut waiting: Vec<(PathBuf, call_approval::Request)> = Vec::new();
    for room in crate::approval_rooms(room_path, explicit_room)? {
        for request in call_approval::pending(&room, now) {
            waiting.push((room.clone(), request));
        }
    }
    let out = &mut terminal.output;
    if waiting.is_empty() {
        writeln!(out, "No calls are waiting for approval.")?;
        return Ok(());
    }
    waiting.sort_by_key(|(_, request)| request.created);
    for (room, request) in &waiting {
        writeln!(
            out,
            "{}",
            crate::approval_card(room, request, names, timeouts)
        )?;
    }
    let (wanted, verb) = match answer {
        call_approval::Answer::Approve => (call_approval::State::Approved, "Approved"),
        call_approval::Answer::Deny => (call_approval::State::Denied, "Denied"),
    };
    if wanted == call_approval::State::Approved {
        write!(out, "Approve all {} calls above? [y/N] ", waiting.len())?;
        out.flush()?;
        let mut line = String::new();
        io::BufRead::read_line(&mut io::BufReader::new(terminal.input), &mut line)?;
        anyhow::ensure!(
            matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes"),
            "not approved; the requests still wait until their time runs out"
        );
    }
    let mut failed = 0;
    for (room, request) in &waiting {
        match call_approval::answer(room, &request.id, answer, "cli") {
            Ok(state) if state == wanted => writeln!(out, "{verb} request {}.", request.id)?,
            Ok(_) => {
                failed += 1;
                writeln!(
                    out,
                    "Request {} was no longer waiting; this answer was not recorded.",
                    request.id
                )?;
            }
            Err(error) => {
                failed += 1;
                writeln!(out, "Request {}: {error:#}", request.id)?;
            }
        }
    }
    anyhow::ensure!(failed == 0, "{failed} requests were not answered");
    Ok(())
}

/// `roomia limits clear ACCOUNT` without --room: removes the account's caps and ask levels from
/// the general budgets file.
pub fn clear_general_budget(account: &str) -> Result<()> {
    let mut file = BudgetsFile::load_default()?;
    let windows = [Period::FiveHour, Period::Weekly];
    let configured = windows.iter().any(|window| {
        ["ask", "cap"].iter().any(|level| {
            file.configured(account, &format!("{}_{level}", window.key()))
                .is_some()
        })
    });
    if !configured {
        println!("{account} has no general budget");
        return Ok(());
    }
    for window in windows {
        file.unset_budget(account, window)?;
    }
    println!("Removed the general budget of {account}");
    Ok(())
}
