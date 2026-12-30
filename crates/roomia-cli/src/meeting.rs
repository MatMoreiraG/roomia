//! `roomia meeting`: the meetings of a room.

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
}

/// The `meeting` command with its actions.
pub fn command() -> clap::Command {
    Action::augment_subcommands(
        clap::Command::new(NAME)
            .about("Ask the leader for a meeting's guests, return them, or run a guest's turn")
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
    };
    println!("{done}");
    Ok(())
}
