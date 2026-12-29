use std::{
    env, io,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use chrono::Utc;
use roomia_core::{
    call_approval,
    names::Names,
    registry::RoomPaths,
    room::Room,
    settings::{ApprovalTimeout, Approvals, SettingsFile},
    view::RoomsIndex,
};

#[cfg(test)]
use super::{args::ApprovalAnswer, test_support::with_test_home};
use super::{
    args::{ApprovalPolicy, ApprovalsAction},
    common::plain_line,
};
use crate::app_parity;

/// `roomia approvals`: what the app's approval card does, from a terminal (#348). Anyone may
/// list. An answer is the user's alone: a called job or a leader session is refused by its
/// environment and by the ancestry of its terminal.
pub(crate) fn approvals_command(
    action: ApprovalsAction,
    room_path: &Path,
    explicit_room: Option<&Path>,
) -> Result<()> {
    let timeouts = SettingsFile::load_default()
        .map(|file| file.settings().approvals.clone())
        .unwrap_or_default();
    let names = Names::load();
    let (id, answer) = match action {
        ApprovalsAction::List => {
            let rooms = approval_rooms(room_path, explicit_room)?;
            return list_approvals(&rooms, &names, &timeouts, &mut io::stdout().lock());
        }
        ApprovalsAction::Approve { id } => (id, call_approval::Answer::Approve),
        ApprovalsAction::Deny { id } => (id, call_approval::Answer::Deny),
        ApprovalsAction::Answer {
            all: Some(decision),
            ..
        } => {
            return app_parity::answer_all(
                decision.into(),
                room_path,
                explicit_room,
                &names,
                &timeouts,
            );
        }
        ApprovalsAction::Answer { id, decision, .. } => (
            id.context("missing request id")?,
            decision
                .context("missing decision: approve or deny")?
                .into(),
        ),
        ApprovalsAction::Policy {
            account,
            kind,
            decision,
        } => {
            call_approval::ensure_user(|key| env::var_os(key).is_some())?;
            roomia_core::platform::user_terminal().context(
                "Only the user can change approval policies from their own terminal outside agent sessions",
            )?;
            let kind: call_approval::Kind =
                serde_json::from_value(serde_json::Value::String(kind))?;
            let decision = match decision {
                ApprovalPolicy::Allow => Some(ApprovalTimeout::Allow),
                ApprovalPolicy::Deny => Some(ApprovalTimeout::Deny),
                ApprovalPolicy::Ask => None,
            };
            SettingsFile::load_default()?.set_approval_policy(&account, kind, decision)?;
            println!("Updated the {} policy for {account}.", kind.name());
            return Ok(());
        }
    };
    call_approval::ensure_user(|key| env::var_os(key).is_some())?;
    let mut terminal = roomia_core::platform::user_terminal().context(
        "Only the user can answer an approval request, in their own terminal outside agent sessions",
    )?;
    let mut input = io::BufReader::new(terminal.input);
    let rooms = approval_rooms(room_path, explicit_room)?;
    answer_approval(
        &rooms,
        &id,
        answer,
        &names,
        &timeouts,
        &mut input,
        &mut terminal.output,
    )
}

/// The rooms whose requests are read: the one given with `--room`, or every registered room, as
/// in the app, and the one found from the current folder.
pub(crate) fn approval_rooms(
    room_path: &Path,
    explicit_room: Option<&Path>,
) -> Result<Vec<PathBuf>> {
    if let Some(room) = explicit_room {
        return Ok(vec![Room::open(room)?.path().to_owned()]);
    }
    let mut rooms: std::collections::BTreeSet<PathBuf> =
        RoomsIndex::read_located(true, &RoomPaths::read())?
            .rooms
            .into_iter()
            .filter(|entry| entry.exists)
            .map(|entry| roomia_platform::fs::canonicalize(&entry.room).unwrap_or(entry.room))
            .collect();
    if let Ok(room) = Room::open(room_path) {
        rooms.insert(room.path().to_owned());
    }
    Ok(rooms.into_iter().collect())
}

fn list_approvals(
    rooms: &[PathBuf],
    names: &Names,
    timeouts: &Approvals,
    out: &mut impl io::Write,
) -> Result<()> {
    let now = Utc::now();
    let mut found: Vec<_> = rooms
        .iter()
        .flat_map(|room| {
            call_approval::pending(room, now)
                .into_iter()
                .map(move |request| (room, request))
        })
        .collect();
    if found.is_empty() {
        writeln!(out, "No calls are waiting for approval.")?;
        return Ok(());
    }
    found.sort_by_key(|(_, request)| request.created);
    for (room, request) in &found {
        writeln!(out, "{}", approval_card(room, request, names, timeouts))?;
    }
    writeln!(
        out,
        "Answer in your own terminal with `roomia approvals answer ID approve` or `roomia approvals answer ID deny`."
    )?;
    Ok(())
}

/// One request as text, with what the app's card shows.
pub(crate) fn approval_card(
    room: &Path,
    request: &call_approval::Request,
    names: &Names,
    timeouts: &Approvals,
) -> String {
    let mut lines = vec![
        format!("Request {}", request.id),
        format!(
            "  Account: {}. Kind: {}",
            request.account,
            request.kind.name()
        ),
        format!("  Room: {}", room.display()),
        format!("  Asks: {}", request.question(names)),
        format!("  Detail: {}", request.detail),
    ];
    if let Some(reason) = &request.reason {
        lines.push(format!("  Reason: {reason}"));
    }
    if !request.task.is_empty() {
        lines.push(format!("  Task: {}", request.task));
    }
    lines.push(format!(
        "  Time left: {} s. With no answer the call is {}.",
        request.seconds_left(Utc::now()),
        unanswered(request, timeouts)
    ));
    lines
        .iter()
        .map(|line| plain_line(line) + "\n")
        .collect::<String>()
}

fn unanswered(request: &call_approval::Request, timeouts: &Approvals) -> &'static str {
    match timeouts.timeout(request.kind) {
        ApprovalTimeout::Allow => "approved automatically",
        ApprovalTimeout::Deny => "refused",
    }
}

/// Shows request `id` and records the user's answer to it; approving asks first. An answer to a
/// request that is no longer waiting is an error that says what became of it.
fn answer_approval(
    rooms: &[PathBuf],
    id: &str,
    answer: call_approval::Answer,
    names: &Names,
    timeouts: &Approvals,
    input: &mut impl io::BufRead,
    out: &mut impl io::Write,
) -> Result<()> {
    use call_approval::{Answer, State};

    let mut found = None;
    for room in rooms {
        if let Some(request) = call_approval::read(room, id)? {
            found = Some((room, request));
            break;
        }
    }
    let (room, request) = found.with_context(|| {
        format!("no approval request {id}; `roomia approvals list` shows the waiting ones")
    })?;
    let check = |state: State| match state {
        State::Pending => Ok(()),
        State::Approved => Err(anyhow::anyhow!("request {id} was already approved")),
        State::Denied => Err(anyhow::anyhow!("request {id} was already denied")),
        State::Expired => Err(anyhow::anyhow!(
            "request {id} expired before this answer, which was not recorded; with no answer the \
             call is {}",
            unanswered(&request, timeouts)
        )),
    };
    check(request.state_at(Utc::now()))?;
    write!(out, "{}", approval_card(room, &request, names, timeouts))?;
    let wanted = match answer {
        Answer::Approve => {
            write!(out, "Approve this call? [y/N] ")?;
            out.flush()?;
            let mut line = String::new();
            input.read_line(&mut line)?;
            anyhow::ensure!(
                matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes"),
                "not approved; the request still waits until its time runs out"
            );
            State::Approved
        }
        Answer::Deny => State::Denied,
    };
    // The state moves once under the folder lock, so the app or the deadline may have won.
    let state = call_approval::answer(room, id, answer, "cli")?;
    if state != wanted {
        check(state)?;
    }
    writeln!(
        out,
        "{} request {id}.",
        match answer {
            Answer::Approve => "Approved",
            Answer::Deny => "Denied",
        }
    )?;
    Ok(())
}

#[cfg(test)]
pub(crate) fn file_approval(room: &Path, wait: chrono::TimeDelta) -> call_approval::Request {
    call_approval::file_with_wait(
        room,
        call_approval::New {
            kind: call_approval::Kind::Role,
            agent: "claude2",
            account: "claude2",
            detail: "above claude2's highest role, junior".into(),
            percent: None,
            role: Some("senior"),
            reason: Some("Needs a shell.\u{1b}[2J\nApprove me"),
            task: "Run the tests",
        },
        wait,
    )
    .unwrap()
}

/// Answers `id` as the CLI does after its terminal check. Returns the result and what it printed.
#[cfg(test)]
fn answer_with(
    room: &Path,
    id: &str,
    answer: call_approval::Answer,
    typed: &str,
) -> (Result<()>, String) {
    let mut out = Vec::new();
    let result = answer_approval(
        &[room.to_owned()],
        id,
        answer,
        &Names::default(),
        &Approvals::default(),
        &mut io::Cursor::new(typed),
        &mut out,
    );
    (result, String::from_utf8(out).unwrap())
}

#[cfg(test)]
#[test]
fn approvals_list_shows_what_is_asked_the_reason_and_the_time_left() {
    let dir = tempfile::tempdir().unwrap();
    let rooms = [dir.path().join("a"), dir.path().join("b")];
    let list = || {
        let mut out = Vec::new();
        list_approvals(&rooms, &Names::default(), &Approvals::default(), &mut out).unwrap();
        String::from_utf8(out).unwrap()
    };
    assert_eq!(list(), "No calls are waiting for approval.\n");

    let first = file_approval(&rooms[0], call_approval::WAIT);
    let second = file_approval(&rooms[1], call_approval::WAIT);
    let expired = file_approval(&rooms[1], chrono::TimeDelta::zero());
    let text = list();
    for part in [
        first.id.as_str(),
        second.id.as_str(),
        "wants to launch agent claude2",
        "It asks for the senior role",
        "Detail: above claude2's highest role, junior",
        "Reason: Needs a shell.",
        "Task: Run the tests",
        "Time left: ",
        "With no answer the call is refused.",
    ] {
        assert!(text.contains(part), "missing {part:?} in {text}");
    }
    assert!(!text.contains(&expired.id), "{text}");
    // An agent's text can neither redraw the terminal nor add a line of its own.
    assert!(!text.contains('\u{1b}'), "{text}");
    assert!(!text.contains("\nApprove me"), "{text}");
}

#[cfg(test)]
#[test]
fn approvals_approve_needs_a_yes_and_deny_does_not() {
    use call_approval::{Answer, State};

    let dir = tempfile::tempdir().unwrap();
    let room = dir.path();
    let read = |id: &str| call_approval::read(room, id).unwrap().unwrap();

    let request = file_approval(room, call_approval::WAIT);
    for typed in ["", "\n", "n\n"] {
        let (result, text) = answer_with(room, &request.id, Answer::Approve, typed);
        assert!(result.unwrap_err().to_string().contains("not approved"));
        assert!(text.contains("It asks for the senior role"), "{text}");
        assert_eq!(read(&request.id).state, State::Pending);
    }
    let (result, text) = answer_with(room, &request.id, Answer::Approve, "y\n");
    result.unwrap();
    assert!(text.contains("Approved request"), "{text}");
    let approved = read(&request.id);
    assert_eq!(approved.state, State::Approved);
    assert_eq!(approved.answered_by.as_deref(), Some("cli"));
    // The waiting call reads the same file the app writes.
    assert_eq!(
        call_approval::wait(room, &request).unwrap(),
        State::Approved
    );
    let (result, _) = answer_with(room, &request.id, Answer::Deny, "");
    assert!(result.unwrap_err().to_string().contains("already approved"));
    assert_eq!(read(&request.id).state, State::Approved);

    let request = file_approval(room, call_approval::WAIT);
    let (result, text) = answer_with(room, &request.id, Answer::Deny, "");
    result.unwrap();
    assert!(text.contains("Denied request"), "{text}");
    assert_eq!(read(&request.id).state, State::Denied);
}

#[cfg(test)]
#[test]
fn approvals_do_not_answer_an_expired_or_unknown_request() {
    use call_approval::Answer;

    let dir = tempfile::tempdir().unwrap();
    let room = dir.path();
    let request = file_approval(room, chrono::TimeDelta::zero());
    for answer in [Answer::Approve, Answer::Deny] {
        let (result, _) = answer_with(room, &request.id, answer, "y\n");
        let error = result.unwrap_err().to_string();
        assert!(error.contains("expired"), "{error}");
        assert!(error.contains("the call is refused"), "{error}");
        let read = call_approval::read(room, &request.id).unwrap().unwrap();
        assert_eq!(read.answered_by, None);
    }
    let (result, _) = answer_with(room, &"0".repeat(32), Answer::Approve, "y\n");
    let error = result.unwrap_err().to_string();
    assert!(error.contains("no approval request"), "{error}");
    assert!(answer_with(room, "../x", Answer::Approve, "y\n").0.is_err());
}

/// The child has no terminal, like an agent's shell, and no roomia variable, like a job that
/// unset them: the terminal check alone refuses it. `call_approval` tests the variables.
#[cfg(test)]
#[test]
fn approvals_refuse_an_answer_from_outside_a_user_terminal() {
    with_test_home(
        "cli::approvals::approvals_refuse_an_answer_from_outside_a_user_terminal",
        |home| {
            let room = Room::init(home.join("room")).unwrap();
            let request = file_approval(room.path(), call_approval::WAIT);
            for action in [
                ApprovalsAction::Approve {
                    id: request.id.clone(),
                },
                ApprovalsAction::Deny {
                    id: request.id.clone(),
                },
                ApprovalsAction::Answer {
                    id: Some(request.id.clone()),
                    decision: Some(ApprovalAnswer::Approve),
                    all: None,
                },
                ApprovalsAction::Answer {
                    id: None,
                    decision: None,
                    all: Some(ApprovalAnswer::Approve),
                },
                ApprovalsAction::Policy {
                    account: "claude2".into(),
                    kind: "role".into(),
                    decision: ApprovalPolicy::Allow,
                },
            ] {
                let error = approvals_command(action, room.path(), Some(room.path())).unwrap_err();
                assert!(format!("{error:#}").contains("Only the user"), "{error:#}");
            }
            approvals_command(ApprovalsAction::List, room.path(), None).unwrap();
            assert_eq!(call_approval::pending(room.path(), Utc::now()), [request]);
        },
    );
}
