//! `roomia meeting`: the meetings of a room.

mod checks;
mod conduct;
mod guest;
mod propose;

use std::path::Path;

use anyhow::Result;
use clap::Subcommand;
use roomia_core::room::Room;

use crate::human_command;

pub const NAME: &str = "meeting";

#[derive(Debug, Subcommand)]
pub enum Action {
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
    /// For the leader: answer a question of `conduct`, as one JSON object on stdin.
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
            .about("Choose a meeting's guests with the leader and conduct its rounds")
            .subcommand_required(true)
            .arg_required_else_help(true),
    )
}

pub fn run(action: Action, room_path: &Path) -> Result<()> {
    human_command()?;
    let room = Room::open(room_path)?;
    let done = match action {
        Action::RequestProposal { meeting } => propose::request_command(&room, &meeting)?,
        Action::ReturnProposal { meeting, request } => {
            propose::return_command(&room, &meeting, &request)?
        }
        Action::GuestTurn { meeting, seat } => guest::turn_command(&room, &meeting, seat)?,
        Action::Conduct { meeting } => conduct::conduct_command(&room, &meeting)?,
        Action::Decide { meeting, request } => conduct::decide_command(&room, &meeting, &request)?,
        Action::ReportCheck { meeting, request } => {
            checks::report_command(&room, &meeting, &request)?
        }
    };
    println!("{done}");
    Ok(())
}
