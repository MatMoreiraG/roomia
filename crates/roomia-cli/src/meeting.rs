//! `roomia meeting`: list, show, create and run the meetings of a room.

mod checks;
mod conduct;
mod guest;
mod propose;

use std::path::Path;

use anyhow::{Result, anyhow, bail, ensure};
use chrono::Utc;
use clap::Subcommand;
use roomia_core::{
    leader_input::{MAX_TEXT_BYTES, Target},
    meeting::Meeting,
    room::Room,
};

use crate::{human_command, plain_line};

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

/// The `meeting` command with its actions.
pub fn command() -> clap::Command {
    Action::augment_subcommands(
        clap::Command::new(NAME)
            .about("Create, list and show meetings, and choose guests and conduct rounds")
            .subcommand_required(true)
            .arg_required_else_help(true),
    )
}

pub fn run(action: Action, room_path: &Path) -> Result<()> {
    human_command()?;
    let room = Room::open(room_path)?;
    let done = match action {
        Action::List => list_command(room.path())?,
        Action::Show { meeting } => show_command(room.path(), &meeting)?,
        Action::Create { title, topic } => create_command(room.path(), &title, &topic)?,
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
    Ok(serde_json::to_string_pretty(&listing.meetings)?)
}

/// One meeting as JSON.
fn show_command(room: &Path, meeting: &str) -> Result<String> {
    let meeting = Meeting::load(room, meeting)?;
    Ok(serde_json::to_string_pretty(&meeting)?)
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

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;
    use roomia_core::meeting::Status;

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
