//! `roomia meeting`: list, show, create, set up, run and decide the meetings of a room.
//!
//! What the app's buttons do for the person, setting a meeting up, starting it and deciding, runs
//! only from the person's own terminal.

mod checks;
mod conduct;
mod guest;
mod propose;

use std::{
    env,
    io::{self, BufRead, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use chrono::Utc;
use clap::Subcommand;
use roomia_core::{
    adapter::{self, Effort},
    call_policy::RoomPolicy,
    instances::{self, Instance},
    leader_input::{MAX_TEXT_BYTES, Target},
    leaders,
    meeting::{
        Actor, Approval, Guest, Limits, MAX_GUESTS, Meeting, Seat, Setup, Status, edits,
        permissions::shell_note, plan, validate::Participant,
    },
    posture::Rules,
    registry::RoomPaths,
    roles::Policy,
    room::Room,
    route::Settings as Routing,
    settings::SettingsFile,
    trust,
};

use crate::{cli::common::user_command, human_command, plain_line};

pub const NAME: &str = "meeting";

#[derive(Debug, Subcommand)]
pub enum Action {
    /// List the room's meetings, oldest first, as a JSON array.
    List,
    /// Show one meeting as JSON.
    Show {
        /// Meeting id.
        meeting: String,
    },
    /// Create a draft meeting with a topic. It starts nothing.
    Create {
        /// Meeting title.
        title: String,
        /// What the meeting is about.
        #[arg(long)]
        topic: String,
    },
    /// Seat a guest in a draft or proposed meeting. Only the user, from their own terminal.
    AddGuest {
        /// Meeting id.
        meeting: String,
        /// Account the guest runs on.
        #[arg(long)]
        account: String,
        /// Model; the account's default without it.
        #[arg(long)]
        model: Option<String>,
        /// Effort; the account's default without it.
        #[arg(long)]
        effort: Option<Effort>,
        /// Short role name of the guest.
        #[arg(long)]
        role: String,
        /// What the guest is to do.
        #[arg(long)]
        instructions: String,
        /// Let the guest ask to edit files. Each edit still waits for review-edit.
        #[arg(long)]
        can_edit: bool,
    },
    /// Remove a guest from a draft or proposed meeting. Only the user, from their own terminal.
    RemoveGuest {
        /// Meeting id.
        meeting: String,
        /// Seat of the guest.
        seat: u8,
    },
    /// Set the limits of a draft or proposed meeting. A limit left out is removed. Only the
    /// user, from their own terminal.
    SetLimits {
        /// Meeting id.
        meeting: String,
        /// Most rounds.
        #[arg(long)]
        rounds: Option<u32>,
        /// Most minutes running.
        #[arg(long)]
        minutes: Option<u32>,
    },
    /// Start a draft or proposed meeting; `conduct` then runs it. Only the user, from their own
    /// terminal.
    Start {
        /// Meeting id.
        meeting: String,
    },
    /// Send a priority message to a running meeting. Only the user, from their own terminal.
    Send {
        /// Meeting id.
        meeting: String,
        /// The message.
        message: String,
    },
    /// End a running meeting where it stands. Only the user, from their own terminal.
    End {
        /// Meeting id.
        meeting: String,
    },
    /// Resume a meeting that ended incomplete. A limit left out stays as it was. Only the user,
    /// from their own terminal.
    Resume {
        /// Meeting id.
        meeting: String,
        /// New limit of rounds.
        #[arg(long)]
        rounds: Option<u32>,
        /// New limit of minutes running.
        #[arg(long)]
        minutes: Option<u32>,
    },
    /// Approve the plan of a concluded meeting. It starts no job. Only the user, from their own
    /// terminal.
    ApprovePlan {
        /// Meeting id.
        meeting: String,
        /// Version of the plan that was read, as `show` prints it.
        version: u32,
    },
    /// Reject the plan of a concluded meeting. Only the user, from their own terminal.
    RejectPlan {
        /// Meeting id.
        meeting: String,
        /// Version of the plan that was read, as `show` prints it.
        version: u32,
    },
    /// Show the diff of a guest's edit, then ask to approve or reject it. Only the user, from
    /// their own terminal.
    ReviewEdit {
        /// Meeting id.
        meeting: String,
        /// Id of the edit request, as `show` prints it under `edits`.
        request: String,
    },
    /// Ask the room's running leader to suggest the guests of a draft left to the leader. It
    /// starts nothing.
    RequestProposal {
        /// Meeting id.
        meeting: String,
    },
    /// For the leader: return the guests asked for, as one JSON object on stdin. The person
    /// reviews them and starts the meeting.
    ReturnProposal {
        /// Meeting id, as in the request.
        meeting: String,
        /// Request id, as in the request.
        request: String,
    },
    /// Give a guest of a running meeting its turn, read-only, and record the reply. The guest
    /// goes on in the session of its earlier turns.
    GuestTurn {
        /// Meeting id.
        meeting: String,
        /// Seat of the guest that has the floor.
        seat: u8,
    },
    /// Run a started meeting until the leader concludes it: give each guest its turn, skip one
    /// that fails, and ask the running leader for every decision. Inside the leader's own session
    /// it prints the next question and stops. Run it again to go on where the meeting stands.
    Conduct {
        /// Meeting id.
        meeting: String,
    },
    /// Advance a meeting once. Returns JSON with outcome progress, pending, stopped, unsupported
    /// or replaced; a pending state tells sending (busy) from ambiguous.
    /// Forward a pending question to the specified leader session only when text is present.
    /// Run again after progress or after the leader answers with decide or report-check.
    ConductStep {
        /// Meeting id.
        meeting: String,
        /// Running leader's program.
        #[arg(long)]
        target: String,
        /// Exact provider session id of that leader.
        #[arg(long)]
        session: String,
    },
    /// For the leader: answer a question of `conduct` or `conduct-step`, as one JSON object on stdin.
    Decide {
        /// Meeting id, as in the question.
        meeting: String,
        /// Request id, as in the question.
        request: String,
    },
    /// For the leader: report the result of a guest's command request, as one JSON object on stdin.
    ReportCheck {
        /// Meeting id, as in the request.
        meeting: String,
        /// Request id, as in the request.
        request: String,
    },
}

impl Action {
    /// Whether the command decides or grants something for the person, so that only their own
    /// terminal may run it, not the leader or an agent.
    fn is_the_persons(&self) -> bool {
        matches!(
            self,
            Self::AddGuest { .. }
                | Self::RemoveGuest { .. }
                | Self::SetLimits { .. }
                | Self::Start { .. }
                | Self::Send { .. }
                | Self::End { .. }
                | Self::Resume { .. }
                | Self::ApprovePlan { .. }
                | Self::RejectPlan { .. }
                | Self::ReviewEdit { .. }
        )
    }
}

/// The `meeting` command with its actions.
pub fn command() -> clap::Command {
    Action::augment_subcommands(
        clap::Command::new(NAME)
            .about("Set up, start and decide meetings, and choose guests and conduct rounds")
            .subcommand_required(true)
            .arg_required_else_help(true),
    )
}

pub fn run(action: Action, room_path: &Path) -> Result<()> {
    human_command()?;
    if action.is_the_persons() {
        user_command()?;
    }
    let room = Room::open(room_path)?;
    let done = match action {
        Action::List => list_command(room.path())?,
        Action::Show { meeting } => show_command(room.path(), &meeting)?,
        Action::Create { title, topic } => create_command(room.path(), &title, &topic)?,
        Action::AddGuest {
            meeting,
            account,
            model,
            effort,
            role,
            instructions,
            can_edit,
        } => {
            let guest = Guest {
                // The free seat is chosen as the guest is saved.
                seat: 0,
                runs_on: Seat {
                    account,
                    model,
                    effort,
                },
                role,
                instructions,
                can_edit,
            };
            add_guest_command(&room, &meeting, guest)?
        }
        Action::RemoveGuest { meeting, seat } => remove_guest_command(room.path(), &meeting, seat)?,
        Action::SetLimits {
            meeting,
            rounds,
            minutes,
        } => set_limits_command(room.path(), &meeting, Limits { rounds, minutes })?,
        Action::Start { meeting } => start_command(&room, &meeting)?,
        Action::Send { meeting, message } => send_command(room.path(), &meeting, &message)?,
        Action::End { meeting } => end_command(room.path(), &meeting)?,
        Action::Resume {
            meeting,
            rounds,
            minutes,
        } => resume_command(room.path(), &meeting, Limits { rounds, minutes })?,
        Action::ApprovePlan { meeting, version } => {
            answer_plan_command(room.path(), &meeting, version, true)?
        }
        Action::RejectPlan { meeting, version } => {
            answer_plan_command(room.path(), &meeting, version, false)?
        }
        Action::ReviewEdit { meeting, request } => review_edit_command(
            &room,
            &meeting,
            &request,
            &mut io::stdin().lock(),
            &mut io::stdout(),
        )?,
        Action::RequestProposal { meeting } => propose::request_command(&room, &meeting)?,
        Action::ReturnProposal { meeting, request } => {
            propose::return_command(&room, &meeting, &request)?
        }
        Action::GuestTurn { meeting, seat } => guest::turn_command(&room, &meeting, seat)
            .map_err(|error| anyhow!(plain_text(&format!("{error:#}"))))?,
        Action::Conduct { meeting } => conduct::conduct_command(&room, &meeting)?,
        Action::ConductStep {
            meeting,
            target,
            session,
        } => conduct::step_command(&room, &meeting, &target, &session)?,
        Action::Decide { meeting, request } => conduct::decide_command(&room, &meeting, &request)?,
        Action::ReportCheck { meeting, request } => {
            checks::report_command(&room, &meeting, &request)?
        }
    };
    println!("{}", plain_text(&done));
    Ok(())
}

/// MCP `meeting_answer`: the leader's answer to a question it got by mail. It records what
/// `decide`, `report-check` and `return-proposal` record, by the kind of the request.
pub(crate) fn answer(room: &Room, request: &str, answer: &str) -> Result<String> {
    answer_from(room, request, &propose::calling_leader(room)?, answer)
}

/// [`answer`] of the leader session `from`.
fn answer_from(room: &Room, request: &str, from: &Target, answer: &str) -> Result<String> {
    ensure!(answer.len() <= MAX_TEXT_BYTES, "the answer is too long");
    // A request id is `KIND.MEETING.` and numbers; a meeting id has no dot.
    let mut parts = request.split('.');
    let kind = parts.next().unwrap_or_default();
    let meeting = parts.next().unwrap_or_default();
    match kind {
        "conduct" => {
            conduct::record_decision(room.path(), meeting, request, from, answer)?;
        }
        "check" => {
            checks::record_report(room.path(), meeting, request, from, answer)?;
        }
        "proposal" => {
            propose::record_proposal(room, meeting, request, from, answer)?;
        }
        _ => bail!("{request} is not a meeting request"),
    }
    Ok(format!(
        "Recorded in meeting {meeting}. Do not repeat the answer in the chat."
    ))
}

/// Agents' words reach the terminal: [`plain_line`] for each part between line breaks and tabs,
/// which stay.
fn plain_text(text: &str) -> String {
    let line = |line: &str| {
        line.split('\t')
            .map(plain_line)
            .collect::<Vec<_>>()
            .join("\t")
    };
    text.split('\n').map(line).collect::<Vec<_>>().join("\n")
}

/// The room's meetings oldest first, as JSON. Unreadable files are reported by `Meeting::list`.
fn list_command(room: &Path) -> Result<String> {
    let listing = Meeting::list(room)?;
    let routing = Routing::load(room).ok();
    let rows = listing
        .meetings
        .iter()
        .map(|meeting| meeting_output(room, routing.as_ref(), meeting))
        .collect::<Result<Vec<_>>>()?;
    Ok(serde_json::to_string_pretty(&rows)?)
}

/// One meeting as JSON.
fn show_command(room: &Path, meeting: &str) -> Result<String> {
    let meeting = Meeting::load(room, meeting)?;
    let shown = meeting_output(room, Routing::load(room).ok().as_ref(), &meeting)?;
    Ok(serde_json::to_string_pretty(&shown)?)
}

fn meeting_output(
    room: &Path,
    routing: Option<&Routing>,
    meeting: &Meeting,
) -> Result<serde_json::Value> {
    // Keep the note out of stored meetings. Older records remain readable even
    // when an account or its routing configuration has since disappeared.
    let mut shown = serde_json::to_value(meeting)?;
    if let Some(routing) = routing
        && let Some(rows) = shown["setup"]["guests"].as_array_mut()
    {
        for (row, guest) in rows.iter_mut().zip(&meeting.setup().guests) {
            if let Ok(instance) = Instance::resolve_at(room, routing, &guest.runs_on.account)
                && let Some(note) = shell_note(instance.adapter())
            {
                row["shell_note"] = note.into();
            }
        }
    }
    Ok(shown)
}

/// Saves a draft and returns its id. It never starts the meeting.
fn create_command(room: &Path, title: &str, topic: &str) -> Result<String> {
    let title = title.trim();
    let topic = topic.trim();
    ensure!(!title.is_empty(), "a meeting needs a title");
    ensure!(!topic.is_empty(), "a meeting needs a topic");
    let meeting = Meeting::create(room, title, topic, Utc::now())?;
    Ok(meeting.id().to_owned())
}

/// Saves what `change` does to the setup of a meeting that has not started.
fn change_setup<R>(
    room: &Path,
    meeting: &str,
    change: impl FnOnce(&mut Setup) -> Result<R>,
) -> Result<R> {
    let (_, done) = Meeting::update(room, meeting, Utc::now(), |meeting| {
        let mut setup = meeting.setup().clone();
        let done = change(&mut setup)?;
        meeting.set_setup(setup)?;
        Ok(done)
    })?;
    Ok(done)
}

/// A guest's edits need a checkout of their own, as the app requires for "Can edit files".
fn ensure_edit_checkout(room: &Room) -> Result<()> {
    ensure!(
        RoomPolicy::load(room.path())?.worktrees(),
        "a guest cannot edit files: the room's jobs get no checkout of their own"
    );
    if let Some(reason) = adapter::isolated_checkout_unavailable(room)? {
        bail!("a guest cannot edit files: {reason}");
    }
    Ok(())
}

/// Seats `guest` in the first free seat.
fn add_guest_command(room: &Room, meeting: &str, guest: Guest) -> Result<String> {
    ensure!(
        !guest.instructions.trim().is_empty(),
        "a guest needs instructions"
    );
    // Start checks the guest again. Refusing here names the problem while it is being chosen.
    let routing = Routing::load(room.path())?;
    let instance = Instance::resolve(room, &routing, &guest.runs_on.account)?;
    guest.permissions(instance.adapter(), &routing, &Policy::load(room)?)?;
    if guest.can_edit {
        ensure_edit_checkout(room)?;
    }
    let seat = change_setup(room.path(), meeting, |setup| {
        ensure!(
            setup.guests.len() < MAX_GUESTS,
            "at most {MAX_GUESTS} guests"
        );
        let seat = (1..=u8::MAX)
            .find(|seat| setup.guests.iter().all(|other| other.seat != *seat))
            .context("no free seat")?;
        setup.guests.push(Guest { seat, ..guest });
        Ok(seat)
    })?;
    let mut message = format!("Added guest {seat} to meeting {meeting}.");
    if let Some(note) = shell_note(instance.adapter()) {
        message.push('\n');
        message.push_str(note);
    }
    Ok(message)
}

fn remove_guest_command(room: &Path, meeting: &str, seat: u8) -> Result<String> {
    change_setup(room, meeting, |setup| {
        let before = setup.guests.len();
        setup.guests.retain(|guest| guest.seat != seat);
        ensure!(setup.guests.len() < before, "no guest {seat}");
        Ok(())
    })?;
    Ok(format!("Removed guest {seat} from meeting {meeting}."))
}

fn set_limits_command(room: &Path, meeting: &str, limits: Limits) -> Result<String> {
    change_setup(room, meeting, |setup| {
        setup.limits = limits;
        Ok(())
    })?;
    Ok(format!("Set the limits of meeting {meeting}."))
}

/// The leader's seat as the app fills it in: the account the room configures, else that of a
/// leader now running in the room.
fn room_leader(room: &Room, routing: &Routing) -> Result<Seat> {
    let home = env::var_os("HOME").map(PathBuf::from);
    // An unreadable trust state counts as untrusted.
    let rules = if trust::is_trusted(room).unwrap_or(false) {
        Rules::load(home.as_deref(), room.path())
    } else {
        Rules::load_untrusted(home.as_deref(), room.path())
    };
    let account = match instances::configured_leader(room.path(), routing, &rules)? {
        Some(leader) => leader.account_name().to_owned(),
        None => {
            let room_id = room.id().ok().flatten().map(|id| id.to_string());
            leaders::running_for_located(
                &leaders::directory()?,
                room.path(),
                room_id.as_deref(),
                &RoomPaths::read(),
            )
            .into_iter()
            .next()
            .context("the meeting has no leader: configure the room's leader or start one")?
            .record
            .account
        }
    };
    Ok(Seat {
        account,
        model: None,
        effort: None,
    })
}

/// Starts the meeting with the checks of the app's Start button.
fn start_command(room: &Room, meeting: &str) -> Result<String> {
    let draft = Meeting::load(room.path(), meeting)?;
    let routing = Routing::load(room.path())?;
    let file = SettingsFile::load_default()?;
    let guests = &draft.setup().guests;
    // A guest without an entry is refused by the start checks.
    let participants: Vec<Participant> = guests
        .iter()
        .filter_map(|guest| {
            let seat = &guest.runs_on;
            propose::participant(room, &routing, &file, &seat.account, seat.model.clone())
        })
        .collect();
    if guests.iter().any(|guest| guest.can_edit) {
        ensure_edit_checkout(room)?;
    }
    let leader = match draft.leader() {
        Some(_) => None,
        None => Some(room_leader(room, &routing)?),
    };
    start_meeting(
        room.path(),
        meeting,
        leader,
        &participants,
        &routing,
        &Policy::load(room)?,
    )?;
    Ok(format!(
        "Started meeting {meeting}. Run it with: roomia meeting conduct {meeting}"
    ))
}

/// Refuses a running meeting: [`Meeting::update_running`] takes one for a retry that worked.
fn ensure_not_running(room: &Path, meeting: &str) -> Result<()> {
    ensure!(
        Meeting::load(room, meeting)?.status() != Status::Running,
        "the meeting is already running"
    );
    Ok(())
}

/// `leader` is set on a meeting that has none yet.
fn start_meeting(
    room: &Path,
    meeting: &str,
    leader: Option<Seat>,
    participants: &[Participant],
    routing: &Routing,
    policy: &Policy,
) -> Result<()> {
    ensure_not_running(room, meeting)?;
    let now = Utc::now();
    Meeting::update_running(room, meeting, now, |meeting| {
        if let Some(leader) = leader {
            meeting.set_leader(leader)?;
        }
        meeting.start_checked(Actor::Person, participants, routing, policy, now)?;
        Ok(())
    })?;
    Ok(())
}

fn send_command(room: &Path, meeting: &str, message: &str) -> Result<String> {
    let now = Utc::now();
    let event = format!("priority-{}", now.timestamp_micros());
    Meeting::update(room, meeting, now, |meeting| {
        meeting.record_priority_input(Actor::Person, &event, message, now)
    })?;
    Ok(format!("Sent to meeting {meeting}."))
}

fn end_command(room: &Path, meeting: &str) -> Result<String> {
    let now = Utc::now();
    let (_, incomplete) = Meeting::update(room, meeting, now, |meeting| {
        meeting.conclude_rounds(Actor::Person, now)
    })?;
    Ok(if incomplete {
        format!("Ended meeting {meeting} as incomplete; it can be resumed.")
    } else {
        format!("Ended meeting {meeting}.")
    })
}

/// A limit that `limits` leaves out stays as it was.
fn resume_command(room: &Path, meeting: &str, limits: Limits) -> Result<String> {
    ensure_not_running(room, meeting)?;
    let now = Utc::now();
    Meeting::update_running(room, meeting, now, |meeting| {
        let kept = meeting.setup().limits;
        let limits = Limits {
            rounds: limits.rounds.or(kept.rounds),
            minutes: limits.minutes.or(kept.minutes),
        };
        meeting.resume(Actor::Person, limits, now)
    })?;
    Ok(format!(
        "Resumed meeting {meeting}. Run it with: roomia meeting conduct {meeting}"
    ))
}

fn answer_plan_command(room: &Path, meeting: &str, version: u32, approve: bool) -> Result<String> {
    plan::answer(room, meeting, Actor::Person, version, approve, Utc::now())?;
    let done = if approve { "Approved" } else { "Rejected" };
    Ok(format!(
        "{done} plan version {version} of meeting {meeting}."
    ))
}

/// The person's answer to the edit `request`, if the meeting has one.
fn edit_answer(meeting: &Meeting, request: &str) -> Option<Approval> {
    meeting
        .edit_requests()
        .iter()
        .find(|edit| edit.id == request)
        .and_then(|edit| edit.review.as_ref())
        .map(|review| review.approval)
}

/// Shows the diff of a guest's edit on `output` and records the answer read from `input`, which
/// so is an answer to exactly that diff.
fn review_edit_command(
    room: &Room,
    meeting: &str,
    request: &str,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Result<String> {
    let mut stored = Meeting::load(room.path(), meeting)?;
    // An interrupted answer may be saved on the job alone. When it cannot be read back, a new
    // review tells why.
    if edit_answer(&stored, request) == Some(Approval::Pending)
        && let Ok(recovered) = edits::recover(room, meeting, request)
    {
        stored = recovered;
    }
    match edit_answer(&stored, request) {
        Some(Approval::Approved) => return Ok(format!("{request} is already approved.")),
        Some(Approval::Rejected) => return Ok(format!("{request} is already rejected.")),
        Some(Approval::Pending) | None => {}
    }

    let shown = edits::review(room, meeting, request)?;
    let edit = shown.request();
    let revision = edit.review.as_ref().context("missing edit review")?;
    let text = format!(
        "Guest {}, turn {}: {}\nFiles: {}\n{} -> {}\n\n{}",
        edit.seat,
        edit.turn,
        edit.task,
        edit.access.edit.join(", "),
        revision.base,
        revision.commit,
        shown.diff()
    );
    writeln!(output, "{}", plain_text(&text))?;
    write!(
        output,
        "Type approve or reject; anything else leaves the edit pending: "
    )?;
    output.flush()?;
    let mut reply = String::new();
    input.read_line(&mut reply)?;
    let (approve, done) = match reply.trim() {
        "approve" => (true, "Approved"),
        "reject" => (false, "Rejected"),
        _ => return Ok(format!("{request} is left pending.")),
    };
    // An approval hands the job to the merge runner, which this executable starts.
    let program = approve.then(env::current_exe).transpose()?;
    edits::answer(
        room,
        meeting,
        Actor::Person,
        &shown,
        approve,
        program.as_deref(),
    )?;
    Ok(format!("{done} {request}."))
}

#[cfg(test)]
mod tests {
    use clap::FromArgMatches;
    use serde_json::Value;

    use super::*;

    fn parse(args: &[&str]) -> Action {
        let matches = command()
            .try_get_matches_from(["roomia"].iter().chain(args))
            .expect("valid command");
        Action::from_arg_matches(&matches).expect("action")
    }

    fn guest(account: &str) -> Guest {
        Guest {
            seat: 0,
            runs_on: Seat {
                account: account.into(),
                model: None,
                effort: None,
            },
            role: "Critic".into(),
            instructions: "Find a failure mode.".into(),
            can_edit: false,
        }
    }

    /// Starts a draft of one codex guest.
    fn start(room: &Room, meeting: &str) -> Result<()> {
        let participant = Participant {
            account: "codex".into(),
            model: None,
            adapter: roomia_core::instances::Agent::Codex,
            unavailable: None,
            efforts: Vec::new(),
        };
        let routing = Routing::parse_at("[codex]\nconversation = true", Path::new("."))?;
        let leader = Seat {
            account: "claude".into(),
            model: None,
            effort: None,
        };
        start_meeting(
            room.path(),
            meeting,
            Some(leader),
            &[participant],
            &routing,
            &Policy::load(room)?,
        )
    }

    /// The child has no terminal, like an agent's shell, and no roomia variable.
    #[test]
    fn the_persons_commands_refuse_everything_but_their_terminal() {
        crate::with_test_home(
            "meeting::tests::the_persons_commands_refuse_everything_but_their_terminal",
            |home| {
                let room = Room::init(home.join("room")).unwrap();
                let id = create_command(room.path(), "Atlas", "Ship?").unwrap();
                let id = id.as_str();
                let draft = Meeting::load(room.path(), id).unwrap();
                let commands: [&[&str]; 10] = [
                    &[
                        "add-guest",
                        id,
                        "--account",
                        "codex",
                        "--role",
                        "Critic",
                        "--instructions",
                        "Speak.",
                    ],
                    &["remove-guest", id, "1"],
                    &["set-limits", id, "--rounds", "2"],
                    &["start", id],
                    &["send", id, "Hold on."],
                    &["end", id],
                    &["resume", id],
                    &["approve-plan", id, "1"],
                    &["reject-plan", id, "1"],
                    &["review-edit", id, "e1"],
                ];
                for args in commands {
                    let error = run(parse(args), room.path()).unwrap_err();
                    assert!(
                        format!("{error:#}").contains("only the user"),
                        "{args:?}: {error:#}"
                    );
                }
                assert_eq!(Meeting::load(room.path(), id).unwrap(), draft);
                run(parse(&["list"]), room.path()).unwrap();
            },
        );
    }

    #[test]
    fn a_draft_takes_guests_and_limits() -> Result<()> {
        let (_state_dir, _state) = crate::temp_state();
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path().join("room"))?;
        let id = create_command(room.path(), "Atlas", "Ship?")?;
        let seats = || -> Result<Vec<u8>> {
            let meeting = Meeting::load(room.path(), &id)?;
            Ok(meeting.setup().guests.iter().map(|g| g.seat).collect())
        };

        for _ in 0..MAX_GUESTS {
            add_guest_command(&room, &id, guest("codex"))?;
        }
        assert_eq!(seats()?, [1, 2, 3]);
        let shown: Value = serde_json::from_str(&show_command(room.path(), &id)?)?;
        assert_eq!(
            shown["setup"]["guests"][0]["shell_note"],
            shell_note(instances::Agent::Codex).unwrap()
        );
        let listed: Value = serde_json::from_str(&list_command(room.path())?)?;
        assert_eq!(listed[0]["setup"]["guests"], shown["setup"]["guests"]);
        assert!(add_guest_command(&room, &id, guest("codex")).is_err());
        remove_guest_command(room.path(), &id, 2)?;
        assert!(remove_guest_command(room.path(), &id, 2).is_err());
        add_guest_command(&room, &id, guest("codex"))?;
        assert_eq!(seats()?, [1, 3, 2]);
        remove_guest_command(room.path(), &id, 3)?;

        let mut silent = guest("codex");
        silent.instructions = " ".into();
        assert!(add_guest_command(&room, &id, silent).is_err());
        // Cursor cannot turn its shell off, and this room is no Git checkout to edit in.
        assert!(add_guest_command(&room, &id, guest("cursor")).is_err());
        let mut editor = guest("codex");
        editor.can_edit = true;
        assert!(add_guest_command(&room, &id, editor).is_err());
        assert_eq!(seats()?, [1, 2]);

        let limits = Limits {
            rounds: Some(2),
            minutes: Some(30),
        };
        set_limits_command(room.path(), &id, limits)?;
        assert_eq!(Meeting::load(room.path(), &id)?.setup().limits, limits);
        let none = Limits {
            rounds: Some(0),
            minutes: None,
        };
        assert!(set_limits_command(room.path(), &id, none).is_err());
        Ok(())
    }

    #[test]
    fn a_meeting_is_started_told_ended_and_resumed() -> Result<()> {
        let (_state_dir, _state) = crate::temp_state();
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path().join("room"))?;
        let path = room.path();
        let id = create_command(path, "Atlas", "Ship?")?;
        assert!(start(&room, &id).is_err(), "there is no guest");
        add_guest_command(&room, &id, guest("codex"))?;
        assert!(send_command(path, &id, "Early.").is_err());

        start(&room, &id)?;
        assert_eq!(Meeting::load(path, &id)?.status(), Status::Running);
        assert!(start(&room, &id).is_err());
        assert!(add_guest_command(&room, &id, guest("codex")).is_err());

        send_command(path, &id, "Mind macOS.")?;
        let meeting = Meeting::load(path, &id)?;
        assert_eq!(meeting.priority_inputs()[0].text, "Mind macOS.");
        assert!(meeting.person_joined());

        end_command(path, &id)?;
        assert!(Meeting::load(path, &id)?.incomplete());
        assert!(end_command(path, &id).is_err());

        let rounds = Limits {
            rounds: Some(3),
            minutes: None,
        };
        resume_command(path, &id, rounds)?;
        let meeting = Meeting::load(path, &id)?;
        assert_eq!(meeting.status(), Status::Running);
        assert_eq!(meeting.setup().limits, rounds);
        assert!(resume_command(path, &id, Limits::default()).is_err());

        assert!(
            review_edit_command(&room, &id, "none", &mut io::empty(), &mut io::sink()).is_err()
        );
        Ok(())
    }

    #[test]
    fn a_plan_is_answered_by_its_version() -> Result<()> {
        let (_state_dir, _state) = crate::temp_state();
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path().join("room"))?;
        let path = room.path();
        for approve in [true, false] {
            let id = create_command(path, "Atlas", "Ship?")?;
            add_guest_command(&room, &id, guest("codex"))?;
            start(&room, &id)?;
            let now = Utc::now();
            Meeting::update(path, &id, now, |meeting| meeting.conclude(false, now))?;
            let (_, version) = plan::save(path, &id, "Ship", Vec::new(), now)?;

            assert!(answer_plan_command(path, &id, version + 1, approve).is_err());
            answer_plan_command(path, &id, version, approve)?;
            let expected = if approve {
                Approval::Approved
            } else {
                Approval::Rejected
            };
            let meeting = Meeting::load(path, &id)?;
            assert_eq!(meeting.plan().map(|plan| plan.approval), Some(expected));
            assert!(answer_plan_command(path, &id, version, !approve).is_err());
        }
        Ok(())
    }

    #[test]
    fn create_saves_a_draft_with_a_topic_and_starts_nothing() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = dir.path();

        let id = create_command(room, "  Atlas  ", "  What ships first?  ")?;
        let meeting = Meeting::load(room, &id)?;
        assert_eq!(meeting.status(), Status::Draft);
        assert_eq!(meeting.title(), "Atlas");
        assert_eq!(meeting.topic(), "What ships first?");
        assert_eq!(meeting.round(), 0);
        assert!(meeting.turns().is_empty());

        assert!(create_command(room, "Atlas", "   ").is_err());
        assert!(create_command(room, "   ", "Topic").is_err());
        assert_eq!(Meeting::list(room)?.meetings.len(), 1);
        Ok(())
    }

    #[test]
    fn list_is_empty_for_a_room_without_meetings_and_oldest_first_after() -> Result<()> {
        let empty = tempfile::tempdir()?;
        assert_eq!(list_command(empty.path())?, "[]");

        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let now = Utc::now();
        let first = Meeting::create(room, "First", "Topic one", now)?;
        let second = Meeting::create(
            room,
            "Second",
            "Topic two",
            now + chrono::TimeDelta::seconds(1),
        )?;

        let listed: Value = serde_json::from_str(&list_command(room)?)?;
        let listed = listed.as_array().expect("list is a JSON array");
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0]["id"], first.id());
        assert_eq!(listed[0]["status"], "draft");
        assert_eq!(listed[0]["title"], "First");
        assert_eq!(listed[0]["topic"], "Topic one");
        assert_eq!(listed[1]["id"], second.id());
        assert_eq!(listed[1]["topic"], "Topic two");
        Ok(())
    }

    #[test]
    fn show_prints_one_meeting_and_refuses_an_unknown_id() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let meeting = Meeting::create(room, "Atlas", "What ships first?", Utc::now())?;

        let shown: Value = serde_json::from_str(&show_command(room, meeting.id())?)?;
        assert_eq!(shown["id"], meeting.id());
        assert_eq!(shown["status"], "draft");
        assert_eq!(shown["title"], "Atlas");
        assert_eq!(shown["topic"], "What ships first?");

        let missing = show_command(room, "20990101-000000-0").unwrap_err();
        assert!(format!("{missing:#}").contains("no meeting"));
        assert!(show_command(room, "../atlas").is_err());
        Ok(())
    }

    #[test]
    fn printed_text_keeps_lines_and_tabs_but_no_control_characters() {
        assert_eq!(plain_text("a\n\tb\u{1b}[2J\r\u{202e}"), "a\n\tb [2J  ");
    }

    #[test]
    fn conduct_step_requires_a_target_and_session() {
        use clap::FromArgMatches;

        let command = command();
        for flag in ["--target", "--session"] {
            assert!(
                command
                    .clone()
                    .try_get_matches_from(["roomia", "conduct-step", "m", flag, "x"])
                    .is_err()
            );
        }
        let matches = command
            .try_get_matches_from([
                "roomia",
                "conduct-step",
                "m",
                "--target",
                "claude",
                "--session",
                "s",
            ])
            .expect("valid conduct step");
        assert!(matches!(
            Action::from_arg_matches(&matches).expect("conduct step"),
            Action::ConductStep { meeting, target, session }
                if meeting == "m" && target == "claude" && session == "s"
        ));
    }

    #[test]
    fn command_requires_a_topic_for_create() {
        use clap::FromArgMatches;

        let command = command();
        assert!(
            command
                .clone()
                .try_get_matches_from(["roomia", "list"])
                .is_ok()
        );
        assert!(
            command
                .clone()
                .try_get_matches_from(["roomia", "show", "20990101-000000-0"])
                .is_ok()
        );
        assert!(
            command
                .clone()
                .try_get_matches_from(["roomia", "create", "Atlas"])
                .is_err()
        );
        let matches = command
            .try_get_matches_from(["roomia", "create", "Atlas", "--topic", "Ship it"])
            .expect("valid create command");
        assert!(matches!(
            Action::from_arg_matches(&matches).expect("create action"),
            Action::Create { title, topic } if title == "Atlas" && topic == "Ship it"
        ));
    }
}
