use std::{env, path::PathBuf};

use anyhow::Result;
use clap::{CommandFactory, FromArgMatches};
use roomia_core::room::Room;

pub use roomia_core::instances::{Agent, executable};

mod account;
mod app_parity;
mod blame_cmd;
mod briefing;
mod calls;
mod choices;
mod cli;
mod cost;
mod desktop;
mod handoff;
mod instances;
mod jobs_history;
mod languages;
mod lead;
mod lesson_log;
mod manual;
mod mcp;
mod meeting;
mod menu;
mod plan;
mod plugin;
mod preflight;
mod profiles;
mod project_cmd;
mod prompt_check;
mod providers;
mod sandbox_cmd;
mod scores_cmd;
mod scores_send;
mod scores_test;
mod statusline;
mod vault;

use cli::{
    accounts::open_command,
    approvals::{approval_card, approval_rooms},
    args::{Action, ApprovalAnswer, Cli},
    call::{agent_roles, route_task},
    common::{can_delegate, human_command, plain_line, shell_quote},
    dispatch::run,
    rooms::room_in,
};
#[cfg(test)]
use cli::{
    approvals::file_approval,
    test_support::{temp_state, with_test_home},
};

/// What a bare `roomia` prints in place of every command.
const START_HERE: &str = "\
Run AI agents in a shared room

Start here:
  roomia setup               answer the install questions
  roomia init                create a room in this project
  roomia lead ACCOUNT        open a leader session (claude, codex, ...)
  roomia call AGENT [TASK]   delegate a task to an agent
  roomia status              show the room

`roomia --help` lists every command.
";

enum Parsed {
    Cli(Box<Cli>),
    /// `roomia meeting`, which is not in [`Action`] yet, with the `--room` option.
    Meeting(meeting::Action, Option<PathBuf>),
}

fn parse_cli() -> Parsed {
    let args: Vec<_> = env::args_os().collect();
    if args.len() == 1 {
        eprint!("{START_HERE}");
        std::process::exit(2);
    }
    let mut command = args.iter().skip(1);
    let first = loop {
        match command.next().and_then(|arg| arg.to_str()) {
            Some("--room") => {
                command.next();
            }
            Some(arg) if arg.starts_with("--room=") => {}
            first => break first,
        }
    };
    // The local --room on limits set and clear selects override mode.
    let mut parser = Cli::command().subcommand(meeting::command());
    if first == Some("limits")
        && matches!(
            command.next().and_then(|arg| arg.to_str()),
            Some("set" | "clear")
        )
    {
        parser = parser.mut_arg("room", |arg| arg.global(false));
    }
    let mut matches = parser.get_matches_from(args);
    if let Some((meeting::NAME, action)) = matches.subcommand() {
        let action = meeting::Action::from_arg_matches(action).unwrap_or_else(|error| error.exit());
        return Parsed::Meeting(action, matches.get_one("room").cloned());
    }
    let cli = Cli::from_arg_matches_mut(&mut matches).unwrap_or_else(|error| error.exit());
    Parsed::Cli(Box::new(cli))
}

fn main() -> Result<()> {
    let parsed = parse_cli();
    // Before anything starts: agents and runners inherit the limit (issue 430). Doctor prints
    // it itself, and the status line has no room for a warning.
    let quiet = matches!(
        &parsed,
        Parsed::Cli(cli) if matches!(cli.command, Action::Doctor | Action::Statusline { .. })
    );
    if let Some(warning) = roomia_core::realtime::protect().filter(|_| !quiet) {
        eprintln!("{warning}");
    }
    let cwd = env::current_dir()?;
    let cli = match parsed {
        Parsed::Cli(cli) => *cli,
        Parsed::Meeting(action, room) => {
            return meeting::run(action, &Room::locate(room.as_deref(), &cwd));
        }
    };
    let init = matches!(cli.command, Action::Init { .. });
    let job_room = matches!(
        cli.command,
        Action::Note { .. }
            | Action::Plugin {
                action: plugin::Action::Run { .. },
            }
    )
    .then(|| env::var_os("ROOMIA_JOB_ROOM").map(PathBuf::from))
    .flatten();
    let located = if init && cli.room.is_some() {
        cli.room.clone().unwrap_or_default()
    } else if init {
        // A project keeps its room in `.roomia`; an existing `./room` is still re-initialized.
        let legacy = PathBuf::from("./room");
        if legacy.join("sessions.json").is_file() {
            legacy
        } else {
            PathBuf::from("./.roomia")
        }
    } else {
        Room::locate(cli.room.as_deref().or(job_room.as_deref()), &cwd)
    };
    let room_path = located.as_path();
    let explicit_room = cli.room.is_some().then_some(room_path);
    let notify = !matches!(
        cli.command,
        Action::Mcp { .. }
            | Action::JobRun { .. }
            | Action::Status { .. }
            | Action::Pin { .. }
            | Action::Rooms { .. }
            | Action::Statusline { .. }
            | Action::Plugin { .. }
            | Action::Project { .. }
    );
    let result = run(cli.command, cwd, room_path, explicit_room);
    if notify {
        for notice in lesson_log::notices(room_path) {
            eprintln!("{notice}");
        }
    }
    result
}
