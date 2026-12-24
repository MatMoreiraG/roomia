//! `roomia lead ACCOUNT`: an interactive leader session on any account, with roomia's MCP server
//! for the room and the user's global instructions.
//!
//! Each CLI takes the MCP server its own way; its module under `providers/` passes it on
//! (`providers/claude_code/lead.rs`, `providers/codex/lead.rs`, ...).
//!
//! A Claude or Codex account runs in its interactive config directory (its first alias, else
//! `~/.SERVICE-NAME`), never in the directory roomia's jobs use, so nothing done there reaches the
//! jobs. The primary runs in the CLI's own default directory; the other CLIs have only their
//! primary and keep their own environment, sign-in variables included. `ROOMIA_LEADER` tells the
//! MCP server and the status line which account leads; it is also put in the server's own
//! environment, since a CLI may start MCP servers with only a few of its variables.

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use roomia_core::{
    adapter::SecretEnv,
    instances::LEADER_VAR,
    leaders, quota,
    registry::RoomPaths,
    room::Room,
    statusline,
    vault::{LeaderNote, LeaderSections, Vault},
};
use serde_json::{Value, json};

use crate::{account, mcp, providers, providers::claude_code::job_channel::Channel};

/// The CLIs `roomia lead` can start, by their built-in agent name.
pub const LEADERS: [&str; 6] = roomia_core::accounts::LEAD_SERVICES;

#[derive(Debug)]
pub struct Lead {
    pub name: String,
    pub service: String,
    /// Config directory for the session; `None` runs the primary in the CLI's default.
    pub dir: Option<PathBuf>,
    /// Sign-in variables of a token or key account (never printed or stored).
    pub(crate) env: SecretEnv,
}

/// The account `name` leads as: a built-in agent name ([`LEADERS`]) is that CLI's primary,
/// anything else a registered account.
pub fn resolve(name: &str) -> Result<Lead> {
    let names = roomia_core::names::Names::load();
    let name = names.id(name);
    if LEADERS.contains(&name) {
        return Ok(Lead {
            name: name.into(),
            service: name.into(),
            dir: None,
            env: SecretEnv::default(),
        });
    }
    let account = account::find(name)?.with_context(|| {
        format!(
            "no account named {name}; see `roomia account list` or lead with {}",
            LEADERS.join(", ")
        )
    })?;
    ensure!(
        LEADERS.contains(&account.service.as_str()),
        "roomia lead supports {} accounts, not {}",
        LEADERS.join(", "),
        account.service
    );
    let dir = account
        .interactive_dir()
        .context("HOME is not set; add a directory with `roomia account alias`")?;
    let variable = quota::dir_variable(&account.service);
    let env = if account.auth == "login" {
        Vec::new()
    } else {
        account::env(&account)?
            .into_iter()
            .filter(|(key, _)| Some(key.as_str()) != variable)
            .collect()
    };
    Ok(Lead {
        name: account.name,
        service: account.service,
        dir: Some(dir),
        env: SecretEnv(env),
    })
}

/// roomia's MCP server for the room, as each CLI's module passes it on.
pub(crate) struct McpServer {
    /// roomia's executable.
    pub exe: String,
    pub room: String,
    /// `["--room", ROOM, "mcp"]`.
    pub args: Value,
    /// The server's own environment: the leader's name, since a CLI may start MCP servers with
    /// only a few of its variables.
    pub env: Value,
}

/// The CLI for `lead` with its config directory and environment, running in `cwd` (a folder
/// from [`verified_cwd`]), before any arguments.
pub(crate) fn base_command(lead: &Lead, cwd: &Path) -> Command {
    let mut cmd = base(lead);
    cmd.current_dir(cwd);
    cmd
}

/// [`base_command`] without a folder: the CLI runs where roomia runs.
fn base(lead: &Lead) -> Command {
    let service = lead.service.as_str();
    let program = env::var(format!("ROOMIA_ACCOUNT_CLI_{}", service.to_uppercase()))
        .unwrap_or_else(|_| match service {
            "devin" => roomia_core::adapters::devin::CLI.to_owned(),
            _ => service.to_owned(),
        });
    let mut cmd = Command::new(program);
    // Only Claude and Codex have accounts in their own config dir; the others keep theirs.
    if let Some(variable) = quota::dir_variable(service) {
        for variable in account::AUTH_VARS {
            cmd.env_remove(variable);
        }
        match lead
            .dir
            .clone()
            .or_else(|| quota::primary_override(service))
        {
            Some(dir) => cmd.env(variable, dir),
            None => cmd.env_remove(variable),
        };
    }
    for (key, value) in &lead.env.0 {
        cmd.env(key, value);
    }
    cmd.env(LEADER_VAR, &lead.name);
    cmd
}

/// `run` is this leader run's id; `None` for an entry that outlives the run (Claude's channel
/// entry, agy's config file).
fn mcp_server(lead: &Lead, room: &Path, exe: &Path, run: Option<&str>) -> McpServer {
    let mut env = json!({LEADER_VAR: lead.name});
    if let Some(run) = run {
        env[leaders::RUN_VAR] = json!(run);
    }
    let room_text = room.display().to_string();
    McpServer {
        exe: exe.display().to_string(),
        args: json!(["--room", room_text, "mcp"]),
        room: room_text,
        env,
    }
}

/// Resume a session instead of starting a new one (`roomia lead --resume [ID] [--fork]`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Resume {
    /// The session to resume; `None` asks the program to show its own list, where it has one.
    pub session: Option<String>,
    /// Resume a copy under a new id, leaving the original as it is.
    pub fork: bool,
}

/// What a launch adds for its session, from the program's module (`providers/<program>/lead.rs`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionArgs {
    /// Words before every other argument (Codex's `resume` or `fork` subcommand).
    pub subcommand: Vec<String>,
    /// Words before the user's extra arguments.
    pub args: Vec<String>,
    /// The session id the leader will run, when roomia knows it.
    pub id: Option<String>,
}

/// The session arguments for `service`: a new session (with an id roomia picks, where the program
/// takes one) or `resume`. Refuses what the program cannot do (`leaders::support`).
pub fn session_args(
    service: &str,
    resume: Option<&Resume>,
    extra: &[String],
) -> Result<SessionArgs> {
    match service {
        "claude" => providers::claude_code::lead::session(resume, extra),
        "codex" => providers::codex::lead::session(resume),
        "opencode" => providers::opencode::lead::session(resume),
        "copilot" => providers::copilot::lead::session(resume, extra),
        "agy" => providers::agy::lead::session(resume),
        "devin" => providers::devin::lead::session(resume, extra),
        other => bail!("roomia lead cannot start {other}"),
    }
}

/// Builds a leader command with the caller's inherited cwd for provider tests.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn command(
    lead: &Lead,
    room: &Path,
    exe: &Path,
    home: &Path,
    extra: &[String],
    channel: impl Into<Channel>,
    session: &SessionArgs,
    run: &str,
    context: Option<&Path>,
) -> Result<Command> {
    configure(
        base(lead),
        lead,
        room,
        exe,
        home,
        extra,
        channel.into(),
        session,
        run,
        context,
    )
}

/// The interactive CLI command for `lead` in the verified `cwd`, with `exe` as roomia's
/// MCP server. For Claude Code, `channel` is the result of `job_channel::prepare`. `context` is
/// the leader's startup context directory (kept for the whole run), which some providers fill
/// for this launch only.
#[allow(clippy::too_many_arguments)]
pub fn command_in(
    lead: &Lead,
    room: &Path,
    cwd: &Path,
    exe: &Path,
    home: &Path,
    extra: &[String],
    channel: impl Into<Channel>,
    session: &SessionArgs,
    run: &str,
    context: Option<&Path>,
) -> Result<Command> {
    configure(
        base_command(lead, cwd),
        lead,
        room,
        exe,
        home,
        extra,
        channel.into(),
        session,
        run,
        context,
    )
}

#[allow(clippy::too_many_arguments)]
fn configure(
    mut cmd: Command,
    lead: &Lead,
    room: &Path,
    exe: &Path,
    home: &Path,
    extra: &[String],
    channel: Channel,
    session: &SessionArgs,
    run: &str,
    context: Option<&Path>,
) -> Result<Command> {
    let service = lead.service.as_str();
    cmd.args(&session.subcommand);
    let with_session: Vec<String> = session.args.iter().chain(extra).cloned().collect();
    let extra = with_session.as_slice();
    let server = mcp_server(lead, room, exe, Some(run));
    match service {
        "claude" => {
            providers::claude_code::lead::configure(&mut cmd, &server, lead, home, extra, channel);
            return Ok(cmd);
        }
        "codex" => providers::codex::lead::configure(&mut cmd, &server, lead),
        "opencode" => providers::opencode::lead::configure(&mut cmd, &server)?,
        "copilot" => providers::copilot::lead::configure(&mut cmd, &server),
        "agy" => providers::agy::lead::setup(base(lead), &server)?,
        "devin" => {
            // Devin reads MCP servers from `mcp_config.json` under XDG_CONFIG_HOME; this launch
            // gets a scratch config home that links the user's entries and adds roomia's.
            let dir = context.context("the leader's startup context directory is missing")?;
            let source = env::var_os("XDG_CONFIG_HOME")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".config"));
            providers::devin::lead::configure(&mut cmd, &server, dir, &source)?;
        }
        other => bail!("roomia lead cannot start {other}"),
    }
    cmd.args(extra);
    Ok(cmd)
}

pub fn run(
    room: &Room,
    name: &str,
    extra: &[String],
    no_job_notifications: bool,
    resume: Option<&Resume>,
) -> Result<()> {
    let lead = resolve(name)?;
    let session = session_args(&lead.service, resume, extra)?;
    let home = PathBuf::from(env::var_os("HOME").context("HOME is not set")?);
    if let Some(dir) = &lead.dir {
        roomia_core::platform::os::fs::create_private_dir(dir)
            .with_context(|| format!("could not create {}", dir.display()))?;
    }
    if let Some(note) = providers::codex::lead::instructions_note(&lead, &home) {
        eprintln!("{note}");
    }
    let exe = env::current_exe()?;
    let ambient = env::current_dir().ok();
    let cwd = verified_cwd(room, resume, ambient.as_deref())?;
    let room_id = room.id().ok().flatten().map(|id| id.to_string());
    let wanted = !no_job_notifications
        && statusline::Config::load(Some(&home), room.path()).on_finish_channel;
    // Claude Code finds a channel only in a plugin or its own MCP config, so the plugin or the
    // entry is set up (or a leftover one removed) before the launch; `Off` falls back to a launch
    // without notices.
    let channel = if lead.service == "claude" {
        providers::claude_code::job_channel::prepare(
            &base_command(&lead, &cwd),
            &mcp_server(&lead, room.path(), &exe, None),
            wanted,
            &home,
        )
    } else {
        Channel::Off
    };
    let run = leaders::new_run_id();
    let context = matches!(lead.service.as_str(), "agy" | "copilot" | "devin")
        .then(|| tempfile::Builder::new().prefix("roomia-leader-").tempdir())
        .transpose()
        .context("could not create the leader's startup context directory")?;
    let mut agy_extra = Vec::new();
    let extra = if let Some(dir) = context.as_ref().filter(|_| lead.service == "agy") {
        providers::agy::lead::write_startup_rules(
            dir.path(),
            &mcp::startup_sections_for(room, Some(lead.service.as_str())),
        )
        .context("could not write Antigravity startup rules")?;
        agy_extra.extend(["--add-dir".to_owned(), dir.path().display().to_string()]);
        agy_extra.extend_from_slice(extra);
        &agy_extra
    } else {
        extra
    };
    let mut cmd = command_in(
        &lead,
        room.path(),
        &cwd,
        &exe,
        &home,
        extra,
        channel,
        &session,
        &run,
        context.as_ref().map(|dir| dir.path()),
    )?;
    if let Some(dir) = context.as_ref().filter(|_| lead.service == "copilot") {
        providers::copilot::lead::startup_context(
            &mut cmd,
            dir.path(),
            &mcp::startup_sections_for(room, Some(lead.service.as_str())).concat(),
        )
        .context("could not write Copilot startup instructions")?;
    }
    let store = match lead.service.as_str() {
        "claude" => Some(providers::claude_code::lead::session_store(&cmd, &home)),
        "copilot" => Some(providers::copilot::lead::session_store(&home, extra)),
        "agy" => Some(providers::agy::lead::session_store(&home)),
        _ => None,
    };
    let code = run_recorded(
        cmd,
        &lead,
        room.path(),
        room_id.as_deref(),
        &cwd,
        &session,
        resume,
        store,
        &run,
    )?;
    // Devin's launch ran with a scratch XDG config home; hand back what the session changed
    // before the folder is dropped. On failure keep the folder so nothing is lost silently.
    let mut keep_context = false;
    if lead.service == "devin"
        && let Some(dir) = &context
        && let Err(error) = providers::devin::lead::write_back(dir.path())
    {
        eprintln!("roomia: could not write the Devin leader's config changes back: {error:#}");
        eprintln!(
            "roomia: the scratch config home is kept at {}",
            dir.path().display()
        );
        keep_context = true;
    }
    if keep_context {
        if let Some(dir) = context {
            let _ = dir.keep();
        }
    } else {
        drop(context);
    }
    std::process::exit(code)
}

/// The folder a leader of `room` starts in (`leaders::resolve_leader_cwd`): a resumed session's
/// saved folder, moved with the room's verified workspace; else `ambient` (the shell's folder)
/// when it exists; else the verified workspace root. A room whose configured workspace is not
/// its verified binding is refused.
pub fn verified_cwd(
    room: &Room,
    resume: Option<&Resume>,
    ambient: Option<&Path>,
) -> Result<PathBuf> {
    let paths = RoomPaths::read();
    let root = leaders::resolve_leader_cwd(room, None, Some(&paths))?;
    let room_id = room.id().ok().flatten().map(|id| id.to_string());
    if let Some(id) = resume.and_then(|resume| resume.session.as_deref())
        && let Ok(dir) = leaders::directory()
        && let Some(saved) =
            leaders::sessions_for_located(&dir, room.path(), room_id.as_deref(), &paths)
                .into_iter()
                .find(|saved| saved.session.as_deref() == Some(id))
    {
        return leaders::resolve_leader_cwd(room, Some(&saved.workspace), Some(&paths))
            .with_context(|| format!("cannot resume session {id} in its starting folder"));
    }
    Ok(ambient
        .and_then(|ambient| leaders::resolve_leader_cwd(room, Some(ambient), Some(&paths)).ok())
        .unwrap_or(root))
}

/// Start the leader's CLI as a child, record it for the room (`roomia_core::leaders`) while it
/// runs, and remove the record when it exits. The CLI gets the terminal as before: it is in this
/// process's group, so the terminal's Ctrl+C and Ctrl+\ reach it directly (this process ignores
/// them), and a hangup or `SIGTERM` sent to this process is passed on to it. Returns the exit code
/// to leave with. `cwd` is the folder `cmd` runs in ([`verified_cwd`]); `room_id` is the room's
/// identity, kept in the record so it still names the room after a move.
#[allow(clippy::too_many_arguments)]
fn run_recorded(
    mut cmd: Command,
    lead: &Lead,
    room: &Path,
    room_id: Option<&str>,
    cwd: &Path,
    session: &SessionArgs,
    resume: Option<&Resume>,
    session_store: Option<PathBuf>,
    run: &str,
) -> Result<i32> {
    let run = run.to_owned();
    let workspace = cwd.to_owned();
    cmd.current_dir(&workspace);
    let dir = leaders::directory();
    if let Ok(dir) = &dir {
        leaders::sweep(dir);
    }
    cmd.env(leaders::RUN_VAR, &run);
    signals::install();
    let agy_before = if lead.service == "agy" && session.id.is_none() {
        session_store
            .as_deref()
            .map(providers::agy::lead::snapshot_conversations)
    } else {
        None
    };
    let mut child = cmd
        .spawn()
        .with_context(|| format!("could not start {}", lead.service))?;
    let pid = child.id();
    signals::forward_to(pid);
    let birth = leaders::birth(pid);
    let mut record = leaders::Record {
        room: room.to_owned(),
        account: lead.name.clone(),
        program: lead.service.clone(),
        pid,
        birth,
        wrapper: std::process::id(),
        run: run.clone(),
        session: session.id.clone(),
        transcript: None,
        workspace: workspace.clone(),
        started: chrono::Utc::now(),
        resumed: resume.and_then(|resume| resume.session.clone()),
        fork: resume.is_some_and(|resume| resume.fork),
        picked: resume.is_some_and(|resume| resume.session.is_none() && !resume.fork),
        room_id: room_id.map(str::to_owned),
    };
    // Written once the CLI shows the run id, so a reader can check it at once.
    leaders::wait_started(pid, birth, &run, Duration::from_secs(2));
    let path = match &dir {
        Ok(dir) => {
            if let Err(error) = leaders::remember_start(
                dir,
                &record,
                session_store.as_ref().map(|store| workspace.join(store)),
            ) {
                eprintln!("roomia: could not save the last leader session: {error:#}");
            }
            leaders::write(dir, &record)
                .map_err(|error| eprintln!("roomia: could not record the leader: {error:#}"))
                .ok()
        }
        Err(error) => {
            eprintln!("roomia: could not record the leader: {error:#}");
            None
        }
    };
    let status = child.wait();
    if record.session.is_none()
        && let (Some(store), Some(before)) = (session_store.as_deref(), agy_before.as_ref())
    {
        record.session = providers::agy::lead::detect_session_id(store, before);
    }
    if let Ok(dir) = &dir
        && let Err(error) = leaders::remember_exit(dir, &record)
    {
        eprintln!("roomia: could not update the last leader session: {error:#}");
    }
    if let Some(path) = path {
        let _ = fs::remove_file(path);
    }
    write_skeleton(room, room_id, lead, &run, record.started);
    let status = status.with_context(|| format!("waiting for {}", lead.service))?;
    Ok(signals::exit_code(status))
}

/// `roomia session note`: the leader's session note in the room's vault. The leader and the
/// run's start come from the running leader's record when `ROOMIA_LEADER_RUN` names one in this
/// room, else from `ROOMIA_LEADER`. Without a run id the note lists the jobs with no
/// `parent_session` since the previous note. Returns the note's path.
pub fn session_note(room: &Room, sections: LeaderSections) -> Result<String> {
    ensure!(
        env::var_os("ROOMIA_JOB").is_none(),
        "only the leader writes session notes; a job reports in its final reply"
    );
    ensure!(
        !sections.is_empty(),
        "give at least one section (--asked, --done, --went-wrong, --learned, --decisions, --left)"
    );
    let vault = Vault::at(room.path(), &room.workspace());
    ensure!(
        vault.exists(),
        "this room has no vault yet; `roomia vault init` creates it"
    );
    let run = env::var(leaders::RUN_VAR)
        .ok()
        .filter(|run| !run.trim().is_empty());
    let room_id = room.id().ok().flatten().map(|id| id.to_string());
    let record = run.as_deref().and_then(|run| {
        leaders::find_run_located(
            &leaders::directory().ok()?,
            room.path(),
            room_id.as_deref(),
            run,
            &RoomPaths::read(),
        )
        .map(|found| found.record)
    });
    let leader = record
        .as_ref()
        .map(|record| record.account.clone())
        .or_else(|| {
            env::var(LEADER_VAR)
                .ok()
                .filter(|name| !name.trim().is_empty())
        })
        .unwrap_or_else(|| "leader".to_owned());
    let path = vault.leader_note(&LeaderNote {
        leader: &leader,
        run: run.as_deref(),
        started: record.map(|record| record.started),
        sections,
    })?;
    Ok(vault.root().join(path).display().to_string())
}

/// On exit: a skeleton session note when the run left none (`Vault::leader_exit`). Only warns on
/// failure, since the leader's CLI has already finished. A room that moved while the leader ran is
/// found by its id or its old path in the room registry.
fn write_skeleton(
    room: &Path,
    room_id: Option<&str>,
    lead: &Lead,
    run: &str,
    started: chrono::DateTime<chrono::Utc>,
) {
    let opened = Room::open(room).ok().or_else(|| {
        let location = leaders::locate_room(room, room_id, &RoomPaths::read())?;
        Room::open_located(&location).ok()
    });
    let Some(room) = opened else {
        return;
    };
    let vault = Vault::at(room.path(), &room.workspace());
    if !vault.exists() {
        return;
    }
    if let Err(error) = vault.leader_exit(&lead.name, run, Some(started)) {
        eprintln!("roomia: could not write the leader session note: {error:#}");
    }
}

/// The parent's signal handling while the CLI runs.
mod signals {
    use std::process::ExitStatus;

    use roomia_core::platform::os::process;

    /// Ignore SIGINT and SIGQUIT and forward SIGHUP and SIGTERM to the CLI (see
    /// `process::install_forwarding`).
    pub(super) fn install() {
        // Windows has no such signals: the platform reports Unsupported and nothing is set up.
        let _ = process::install_forwarding();
    }

    pub(super) fn forward_to(pid: u32) {
        let _ = process::forward_stop_to(pid);
    }

    /// The CLI's exit code, or 128 + the signal that ended it.
    pub(super) fn exit_code(status: ExitStatus) -> i32 {
        process::exit_code(&status)
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    pub(crate) fn envs(cmd: &Command) -> Vec<(String, Option<String>)> {
        cmd.get_envs()
            .map(|(key, value)| {
                (
                    key.to_string_lossy().into_owned(),
                    value.map(|value| value.to_string_lossy().into_owned()),
                )
            })
            .collect()
    }

    pub(crate) fn started(command: Result<Command>) -> Command {
        command.unwrap()
    }

    pub(crate) fn args(cmd: &Command) -> Vec<String> {
        cmd.get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resume(session: Option<&str>, fork: bool) -> Resume {
        Resume {
            session: session.map(str::to_owned),
            fork,
        }
    }

    /// What each program's module accepts matches the support table the app reads
    /// (`roomia_core::leaders::support`).
    #[test]
    fn session_arguments_agree_with_the_support_table() {
        for service in LEADERS {
            let support = leaders::support(service);
            let new = session_args(service, None, &[]).unwrap();
            assert_eq!(new.id.is_some(), support.sets_session_id, "{service} new");
            for (session, fork, expected) in [
                (Some("id"), false, support.resume_by_id),
                (None, false, support.resume_picker),
                (Some("id"), true, support.fork_by_id),
                (None, true, support.fork_picker),
            ] {
                assert_eq!(
                    session_args(service, Some(&resume(session, fork)), &[]).is_ok(),
                    expected,
                    "{service} session={session:?} fork={fork}"
                );
            }
        }
    }

    #[test]
    fn claude_sessions_get_an_id_roomia_knows() {
        let new = session_args("claude", None, &[]).unwrap();
        let id = new.id.clone().unwrap();
        assert_eq!(new.args, ["--session-id", id.as_str()]);

        let own = |extra: &[&str]| {
            let extra: Vec<String> = extra.iter().map(|arg| (*arg).to_owned()).collect();
            session_args("claude", None, &extra).unwrap()
        };
        let given = own(&["--session-id", "u-1"]);
        assert!(given.args.is_empty());
        assert_eq!(given.id.as_deref(), Some("u-1"));
        assert_eq!(own(&["-r", "x"]).id, None);
        assert_eq!(own(&["--continue"]).id, None);
        // After `--`, words are the prompt, not options.
        assert!(own(&["--", "--resume"]).id.is_some());

        let resumed = session_args("claude", Some(&resume(Some("s1"), false)), &[]).unwrap();
        assert_eq!(resumed.args, ["--resume", "s1"]);
        assert_eq!(resumed.id.as_deref(), Some("s1"));
        let branch = session_args("claude", Some(&resume(Some("s1"), true)), &[]).unwrap();
        let new_id = branch.id.clone().unwrap();
        assert_ne!(new_id, "s1");
        assert_eq!(
            branch.args,
            [
                "--resume",
                "s1",
                "--fork-session",
                "--session-id",
                new_id.as_str()
            ]
        );
        assert!(
            session_args(
                "claude",
                Some(&resume(Some("s1"), false)),
                &["--continue".into()]
            )
            .is_err()
        );
    }

    #[test]
    fn room_only_move_and_unverified_workspace_enforce_verified_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let room = Room::init(dir.path().join("room")).unwrap();
        let root = roomia_core::platform::os::fs::canonicalize(room.path()).unwrap();
        let inside = root.join("sub");
        fs::create_dir(&inside).unwrap();
        let outside = dir.path().join("elsewhere");
        fs::create_dir(&outside).unwrap();

        // The shell's folder when it exists, inside the workspace or not; else the room.
        assert_eq!(verified_cwd(&room, None, Some(&inside)).unwrap(), inside);
        let outside = roomia_core::platform::os::fs::canonicalize(&outside).unwrap();
        assert_eq!(verified_cwd(&room, None, Some(&outside)).unwrap(), outside);
        let missing = dir.path().join("missing");
        assert_eq!(verified_cwd(&room, None, Some(&missing)).unwrap(), root);
        assert_eq!(verified_cwd(&room, None, None).unwrap(), root);

        let lead = Lead {
            name: "claude".into(),
            service: "claude".into(),
            dir: None,
            env: SecretEnv::default(),
        };
        assert_eq!(
            base_command(&lead, &root).get_current_dir(),
            Some(root.as_path())
        );
        let session = session_args("claude", None, &[]).unwrap();
        let cmd = command_in(
            &lead,
            room.path(),
            &inside,
            Path::new("/opt/bin/roomia"),
            dir.path(),
            &[],
            false,
            &session,
            "run",
            None,
        )
        .unwrap();
        assert_eq!(cmd.get_current_dir(), Some(inside.as_path()));
        let plain = command(
            &lead,
            room.path(),
            Path::new("/opt/bin/roomia"),
            dir.path(),
            &[],
            false,
            &session,
            "run",
            None,
        )
        .unwrap();
        assert_eq!(plain.get_current_dir(), None);
    }

    #[test]
    fn codex_resumes_by_subcommand_and_knows_only_a_named_session() {
        let resumed = session_args("codex", Some(&resume(Some("t1"), false)), &[]).unwrap();
        assert_eq!(resumed.subcommand, ["resume"]);
        assert_eq!(resumed.args, ["t1"]);
        assert_eq!(resumed.id.as_deref(), Some("t1"));
        let picked = session_args("codex", Some(&resume(None, true)), &[]).unwrap();
        assert_eq!(picked.subcommand, ["fork"]);
        assert!(picked.args.is_empty() && picked.id.is_none());
    }

    /// #353: Lead's Debug output redacts sign-in token and API key values like adapter::Config.
    #[test]
    fn lead_debug_redacts_env_values() {
        let secrets = [
            ("CLAUDE_CODE_OAUTH_TOKEN", "oauth-secret-1"),
            ("ANTHROPIC_API_KEY", "anthropic-secret-2"),
            ("OPENAI_API_KEY", "openai-secret-3"),
            ("CODEX_API_KEY", "codex-secret-4"),
        ];
        let lead = Lead {
            name: "claude2".into(),
            service: "claude".into(),
            dir: Some(PathBuf::from("/tmp/claude2")),
            env: SecretEnv(
                secrets
                    .iter()
                    .map(|(key, value)| ((*key).into(), (*value).into()))
                    .collect(),
            ),
        };
        for output in [
            format!("{lead:?}"),
            format!("{lead:#?}"),
            format!("{:?}", lead.env),
            format!("{:#?}", lead.env),
        ] {
            for (key, value) in secrets {
                assert!(output.contains(key), "missing {key} in {output}");
                assert!(!output.contains(value), "leaked {key} value in {output}");
            }
        }
    }
}
