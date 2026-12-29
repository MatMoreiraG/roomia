//! Starting a room's leader in the app's terminal, and ending it. No GPUI types.
//!
//! The app runs `roomia --room ROOM lead ACCOUNT` on a PTY in the room's project folder, with
//! `ROOMIA_APP=1` and a status record path for that run. A shell (`/bin/sh`, on Windows
//! `cmd.exe`) stays its parent so `lead` sees a user terminal.

use std::{
    collections::BTreeSet,
    env,
    ffi::OsString,
    io,
    net::TcpListener,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

use roomia_platform::fs as platform_fs;
use roomia_term::{
    Program, Session, SpawnOptions, Updates, emulator::Answers, pty::GridSize,
    settings::TermSettings,
};

use roomia_core::{
    accounts::LEAD_SERVICES,
    adapter::Config,
    leader_switch,
    leaders::{self, Grace},
    registry::RoomPaths,
    room::Room,
    wake_opencode,
};

use super::room::Leader;

/// A private status record location owned by one terminal run.
pub struct StatusRecord {
    pub path: PathBuf,
    pub started: SystemTime,
    _directory: tempfile::TempDir,
}

/// In-memory connection material for the private server of one app-launched OpenCode leader.
/// Only the endpoint is later persisted in the wake registration.
/// No `Debug`, so the password cannot reach a log.
#[derive(Clone)]
pub struct OpenCodeWake {
    pub endpoint: String,
    pub password: String,
    /// Where `roomia lead` writes why it runs without the server.
    pub status: PathBuf,
}

/// Wake setup prepared before the leader terminal starts.
pub enum WakeSetup {
    Other,
    OpenCode(OpenCodeWake),
    Unavailable(String),
}

impl StatusRecord {
    fn new(leaders_dir: &Path) -> io::Result<Self> {
        platform_fs::create_private_dir(leaders_dir)?;
        let mut builder = tempfile::Builder::new();
        builder.prefix("app-status-").rand_bytes(16);
        if let Some(permissions) = platform_fs::private_dir_permissions() {
            builder.permissions(permissions);
        }
        let directory = builder.tempdir_in(leaders_dir)?;
        Ok(Self {
            path: directory.path().join("status.json"),
            started: SystemTime::now(),
            _directory: directory,
        })
    }

    fn opencode_wake_status(&self) -> PathBuf {
        self._directory.path().join("opencode-wake-status")
    }
}

/// An account the user can start as the room's leader.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartChoice {
    /// The name `roomia lead` takes, as the user named it.
    pub account: String,
    /// The program behind it (`claude`, `codex`...), for its hue.
    pub program: String,
    /// The room's configured model for this account, if it has one.
    pub model: Option<String>,
    /// The room's own leader (`[posture] leader`).
    pub configured: bool,
}

/// The model and effort the user picked for a Start button. `None` is the CLI's own default.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LeadPick {
    pub model: Option<String>,
    pub effort: Option<String>,
}

impl LeadPick {
    /// Whether `roomia lead` can hand `program` a model for one session. OpenCode's terminal UI
    /// has no `--model`.
    pub fn takes_model(program: &str) -> bool {
        matches!(program, "claude" | "codex" | "copilot" | "agy" | "devin")
    }

    /// The same for an effort with `model`. Antigravity and Devin name it in the model id.
    pub fn takes_effort(program: &str, model: Option<&str>) -> bool {
        matches!(program, "claude" | "codex" | "copilot") && Config::takes_effort(program, model)
    }

    /// `args` (`roomia lead` arguments after the account) with the CLI's own flags for this
    /// pick, first among what follows `--`. They hold for this session only: nothing is written
    /// to the CLI's settings.
    pub fn add_to(&self, program: &str, mut args: Vec<String>) -> Vec<String> {
        let mut flags: Vec<String> = Vec::new();
        let model = self.model.as_deref().filter(|_| Self::takes_model(program));
        if let Some(model) = model {
            flags.extend(["--model".into(), model.into()]);
        }
        if let Some(effort) = &self.effort
            && Self::takes_effort(program, model)
        {
            match program {
                "codex" => {
                    flags.extend(["-c".into(), format!("model_reasoning_effort=\"{effort}\"")])
                }
                "copilot" => flags.extend(["--reasoning-effort".into(), effort.clone()]),
                _ => flags.extend(["--effort".into(), effort.clone()]),
            }
        }
        if flags.is_empty() {
            return args;
        }
        let at = match args.iter().position(|arg| arg == "--") {
            Some(separator) => separator + 1,
            None => {
                args.push("--".into());
                args.len()
            }
        };
        args.splice(at..at, flags);
        args
    }
}

pub struct Switching {
    pub to: StartChoice,
    pub id: String,
    pub since: Instant,
    pub phase: SwitchPhase,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwitchPhase {
    Waiting,
    TimedOut,
    Ending,
    Failed,
    Cancelled,
}

pub enum SwitchEvent {
    Poll {
        ready: bool,
        now: Instant,
        timeout: Duration,
    },
    Cancel,
    SwitchNow,
}

impl Switching {
    pub fn requested(to: StartChoice, id: String, since: Instant) -> Self {
        Self {
            to,
            id,
            since,
            phase: SwitchPhase::Waiting,
        }
    }

    pub fn transition(&self, event: SwitchEvent) -> SwitchPhase {
        use SwitchPhase::*;

        match (self.phase, event) {
            (Ending | Cancelled, _) => self.phase,
            (_, SwitchEvent::Cancel) => Cancelled,
            (_, SwitchEvent::SwitchNow) => Ending,
            (
                Waiting,
                SwitchEvent::Poll {
                    ready,
                    now,
                    timeout,
                },
            ) => {
                if now.saturating_duration_since(self.since) >= timeout {
                    TimedOut
                } else if ready {
                    Ending
                } else {
                    Waiting
                }
            }
            (phase, SwitchEvent::Poll { .. }) => phase,
        }
    }
}

pub fn handoff_args(program: &str) -> Vec<String> {
    const PROMPT: &str =
        "Take over as leader: read .roomia/deliverables/handoff-leader.md, then room_status.";
    let args: &[&str] = match program {
        "claude" => &["--", "--", PROMPT],
        "codex" => &["--", PROMPT],
        "opencode" => &["--", "--prompt", PROMPT],
        "copilot" => &["--", "--interactive", PROMPT],
        "agy" => &["--", "--prompt-interactive", PROMPT],
        _ => &[],
    };
    args.iter().map(|arg| (*arg).to_owned()).collect()
}

/// End the recorded CLI the same way as an external leader, then reap its app-owned terminal.
pub fn end_for_switch(room: &Path, pid: u32, hangup: Duration) -> Result<(), String> {
    let own = super::existing::own_processes(&[pid]);
    let mut ended_record = None;
    if let Ok(dir) = leaders::directory()
        && let Some(found) = super::existing::running(&dir, room, &RoomPaths::read())
            .into_iter()
            .find(|found| own.contains(&found.record.pid))
    {
        // The app owns the terminal and can clean up its remaining processes itself.
        super::existing::end_for_resume(
            &found.record,
            Grace {
                hangup,
                ..Grace::default()
            },
        )?;
        ended_record = Some(found.record);
    }
    let left = end_all(&[pid], hangup);
    if left.is_empty() {
        if let Some(record) = &ended_record {
            super::wake::revoke_record_on_disk(room, record);
        } else {
            super::wake::reconcile_room_on_disk(room);
        }
        Ok(())
    } else {
        Err(format!("Leader processes are still running: {left:?}"))
    }
}

pub fn clear_stale_switch(path: &Path, started: chrono::DateTime<chrono::Utc>, paths: &RoomPaths) {
    if let Ok(room) = Room::open(path)
        && let Some(request) = leader_switch::pending(&room)
        && request.requested_at < started
        && let Ok(dir) = leaders::directory()
        && super::existing::running(&dir, room.path(), paths).is_empty()
        && let Err(error) = leader_switch::cancel_if_current(&room, &request.id)
    {
        eprintln!("Could not clear a stale leader switch: {error:#}");
    }
}

/// The accounts the room's data supports as leader, without duplicates: the room's configured
/// leader first, then the primary of each CLI `roomia lead` can start that is installed for the
/// room (`installed`, built-in names), then the registered accounts of those CLIs
/// (`registered`, name and service). Core has no single "accounts that can lead" call yet (app
/// plan, section 5, item 7); this is built from what it does read.
pub fn lead_choices(
    leader: &Leader,
    installed: &[String],
    registered: &[(String, String)],
) -> Vec<StartChoice> {
    let mut choices: Vec<StartChoice> = Vec::new();
    let mut add = |account: &str, program: &str, configured: bool| {
        if !choices.iter().any(|choice| choice.account == account) {
            choices.push(StartChoice {
                account: account.to_owned(),
                program: program.to_owned(),
                model: None,
                configured,
            });
        }
    };
    if let Leader::Configured { account, program } = leader {
        add(account, program, true);
    }
    for service in LEAD_SERVICES {
        if installed.iter().any(|name| name == service) {
            add(service, service, false);
        }
    }
    for (name, service) in registered {
        if LEAD_SERVICES.contains(&service.as_str()) {
            add(name, service, false);
        }
    }
    choices
}

/// The `roomia` the app runs: `explicit` (`--roomia`), else the one next to the app's own
/// executable, else the first on `PATH`.
pub fn find_roomia(explicit: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(path) = explicit {
        return if is_executable(path) {
            Ok(path.to_owned())
        } else {
            Err(format!(
                "--roomia {} is not an executable file",
                path.display()
            ))
        };
    }
    let name = platform_fs::executable_name("roomia");
    let beside = env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(name.as_ref())));
    let on_path: Vec<PathBuf> = env::var_os("PATH")
        .map(|path| {
            env::split_paths(&path)
                .map(|dir| dir.join(name.as_ref()))
                .collect()
        })
        .unwrap_or_default();
    beside
        .into_iter()
        .chain(on_path)
        .find(|path| is_executable(path))
        .ok_or_else(|| {
            "roomia was not found next to the app or on PATH; start the app with --roomia FILE"
                .to_owned()
        })
}

fn is_executable(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|meta| platform_fs::is_executable(path, &meta))
}

/// What the app runs for a room's leader.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Launch {
    pub roomia: PathBuf,
    /// The room folder, passed as `--room`.
    pub room: PathBuf,
    /// The room's project folder: the working directory.
    pub workspace: PathBuf,
    pub account: String,
    /// `roomia lead` arguments after the account (`--resume ID`, `--fork`).
    pub args: Vec<String>,
}

impl Launch {
    /// Prepare a saved session launch on a background thread.
    pub fn resume_last(
        roomia: PathBuf,
        saved: &roomia_core::leaders::LastSession,
    ) -> anyhow::Result<Self> {
        use roomia_core::{accounts, leaders};

        let dir = leaders::directory()?;
        saved.check_resume(&dir)?;
        let args = super::existing::lead_args(&saved.resume_choice(), false)
            .ok_or_else(|| anyhow::anyhow!("This program cannot resume the saved session."))?;
        if !accounts::LEAD_SERVICES.contains(&saved.account.as_str()) {
            anyhow::ensure!(
                accounts::find(&saved.account)?
                    .is_some_and(|account| account.service == saved.program),
                "Account {} is unavailable for {}.",
                saved.account,
                saved.program
            );
        }
        Ok(Self {
            roomia,
            room: saved.room.clone(),
            workspace: saved.workspace.clone(),
            account: saved.account.clone(),
            args,
        })
    }

    /// The program of the leader's terminal: `ROOMIA --room ROOM lead ACCOUNT ARGS` under a
    /// shell that stays its parent. See [`Launch::sh_program`] and [`Launch::cmd_program`].
    pub fn program(&self) -> Program {
        if cfg!(windows) {
            self.cmd_program().0
        } else {
            self.sh_program()
        }
    }

    /// Windows has no POSIX shell to count on, and `roomia lead` needs a parent attached to the
    /// terminal's console, so `cmd.exe` is that parent. `cmd.exe` reads its command line with its
    /// own rules, so nothing the user chose goes on it: the line holds only `!VARIABLE!` names,
    /// expanded (`/v:on`) after `cmd.exe` has parsed the line, and each variable holds one
    /// argument, quoted for `roomia`. Returns the program and those variables.
    fn cmd_program(&self) -> (Program, Vec<(OsString, OsString)>) {
        let system = env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
        let values = [
            self.roomia.as_os_str(),
            "--room".as_ref(),
            self.room.as_os_str(),
            "lead".as_ref(),
            self.account.as_ref(),
        ]
        .into_iter()
        .chain(self.args.iter().map(AsRef::as_ref));
        let mut args: Vec<OsString> = vec!["/d".into(), "/v:on".into(), "/c".into()];
        let mut variables = Vec::new();
        for (index, value) in values.enumerate() {
            let name = format!("ROOMIA_APP_ARG{index}");
            args.push(format!("!{name}!").into());
            variables.push((
                name.into(),
                quoted_argument(&value.to_string_lossy()).into(),
            ));
        }
        let program = PathBuf::from(system).join("System32").join("cmd.exe");
        (
            Program::Exec {
                program: program.into_os_string(),
                args,
            },
            variables,
        )
    }

    /// `/bin/sh -c 'trap : INT; ...; exit $?' ROOMIA ROOM ACCOUNT [ARGS]`, running `ROOMIA --room
    /// ROOM lead ACCOUNT ARGS`. The paths, the name and the arguments go in as arguments, never
    /// into the script, so nothing needs quoting.
    fn sh_program(&self) -> Program {
        let script = Program::shell_script(
            r#"roomia=$0 room=$1 account=$2
shift 2
"$roomia" --room "$room" lead "$account" "$@""#,
        );
        Program::Exec {
            program: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                script.into(),
                self.roomia.clone().into_os_string(),
                self.room.clone().into_os_string(),
                OsString::from(&self.account),
            ]
            .into_iter()
            .chain(self.args.iter().map(OsString::from))
            .collect(),
        }
    }

    /// The command as the user would type it, for display.
    pub fn display(&self) -> String {
        let mut line = format!(
            "roomia --room {} lead {}",
            self.room.display(),
            self.account
        );
        for arg in &self.args {
            line.push(' ');
            line.push_str(arg);
        }
        line
    }

    fn options(
        &self,
        answers: Answers,
        settings: TermSettings,
        status: &StatusRecord,
        opencode: Option<&OpenCodeWake>,
    ) -> SpawnOptions {
        let mut env = vec![
            ("ROOMIA_APP".into(), "1".into()),
            (
                "ROOMIA_APP_RECORD".into(),
                status.path.as_os_str().to_owned(),
            ),
        ];
        if let Some(opencode) = opencode {
            let port = opencode.endpoint.rsplit(':').next().unwrap_or_default();
            env.extend([
                (wake_opencode::PORT_ENV.into(), port.into()),
                (
                    wake_opencode::HANDOFF_PASSWORD_ENV.into(),
                    OsString::from(&opencode.password),
                ),
                (
                    wake_opencode::STATUS_ENV.into(),
                    opencode.status.as_os_str().to_owned(),
                ),
            ]);
        }
        if cfg!(windows) {
            env.extend(self.cmd_program().1);
        }
        SpawnOptions {
            cwd: Some(self.workspace.clone()),
            env,
            answers,
            settings,
            size: GridSize::new(120, 36),
            ..SpawnOptions::default()
        }
    }

    #[cfg(test)]
    pub fn spawn(
        &self,
        answers: Answers,
        leaders_dir: &Path,
    ) -> io::Result<(Session, Updates, StatusRecord)> {
        let (session, updates, status, _) =
            self.spawn_with(answers, TermSettings::default(), leaders_dir, "other")?;
        Ok((session, updates, status))
    }

    /// Like [`Launch::spawn`], with the terminal's scrollback and other tunables.
    pub fn spawn_with(
        &self,
        answers: Answers,
        settings: TermSettings,
        leaders_dir: &Path,
        program: &str,
    ) -> io::Result<(Session, Updates, StatusRecord, WakeSetup)> {
        if !self.workspace.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("the project folder {} is gone", self.workspace.display()),
            ));
        }
        let status = StatusRecord::new(leaders_dir)?;
        let setup = if program == "opencode" {
            match TcpListener::bind(("127.0.0.1", 0)).and_then(|listener| listener.local_addr()) {
                Ok(address) => WakeSetup::OpenCode(OpenCodeWake {
                    endpoint: format!("http://127.0.0.1:{}", address.port()),
                    password: wake_opencode::new_password(),
                    status: status.opencode_wake_status(),
                }),
                Err(error) => WakeSetup::Unavailable(format!(
                    "OpenCode wake unavailable: could not reserve a loopback port: {error}"
                )),
            }
        } else {
            WakeSetup::Other
        };
        let opencode = match &setup {
            WakeSetup::OpenCode(opencode) => Some(opencode),
            _ => None,
        };
        let (session, updates) = Session::spawn(
            &self.program(),
            &self.options(answers, settings, &status, opencode),
        )?;
        Ok((session, updates, status, setup))
    }
}

/// `value` as one argument of a Windows command line, by the rules programs split it with:
/// quoted, with a `"` escaped and the backslashes before a `"` doubled.
fn quoted_argument(value: &str) -> String {
    let mut quoted = String::from("\"");
    let mut backslashes = 0;
    for c in value.chars() {
        if c == '"' {
            quoted.extend(std::iter::repeat_n('\\', backslashes + 1));
        }
        backslashes = if c == '\\' { backslashes + 1 } else { 0 };
        quoted.push(c);
    }
    quoted.extend(std::iter::repeat_n('\\', backslashes));
    quoted.push('"');
    quoted
}

/// End every process the leaders started (see [`roomia_term::reap::end`]). Returns those still
/// running afterwards, which should be none. `grace` (`leader.end_grace_ms`) is how long they get
/// to exit after `SIGHUP` before they are killed.
pub fn end_all(leaders: &[u32], grace: Duration) -> BTreeSet<u32> {
    if leaders.is_empty() {
        return BTreeSet::new();
    }
    roomia_term::reap::end(leaders, grace)
}

/// Stop this room's app terminal, or the oldest recorded leader shown in its pane header.
pub fn end_room_session(
    room: &Path,
    terminal: Option<u32>,
    handoff: Option<&str>,
    hangup: Duration,
) -> Result<(), String> {
    if let Some(id) = handoff
        && let Err(error) =
            Room::open(room).and_then(|room| leader_switch::cancel_if_current(&room, id))
    {
        eprintln!(
            "Could not clear the handoff request for {}: {error:#}",
            room.display()
        );
    }

    if let Some(pid) = terminal {
        let left = end_all(&[pid], hangup);
        return if left.is_empty() {
            super::wake::reconcile_room_on_disk(room);
            Ok(())
        } else {
            Err(format!("Leader processes are still running: {left:?}"))
        };
    }

    let dir = leaders::directory()
        .map_err(|error| format!("Could not find leader records: {error:#}"))?;
    if let Some(other) = super::existing::running(&dir, room, &RoomPaths::read()).first() {
        leaders::end(
            &other.record,
            Grace {
                hangup,
                ..Grace::default()
            },
        )
        .map_err(|error| format!("Could not end the leader: {error:#}"))?;
        super::wake::revoke_record_on_disk(room, &other.record);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::fs;
    #[cfg(target_os = "linux")]
    use std::thread;
    use std::time::{Duration, Instant};

    use super::*;

    /// The resume launch script (issue 221, part 2) passes the room, account and `--resume ID`
    /// through as arguments, also when the paths hold spaces or quotes.
    #[cfg(unix)]
    #[test]
    fn resume_launch_script_passes_arguments_through() {
        let launch = Launch {
            roomia: "/bin/echo".into(),
            room: "/tmp/a room's \"folder\"".into(),
            workspace: "/tmp".into(),
            account: "claude2".into(),
            args: vec!["--resume".into(), "abc 123".into()],
        };
        let Program::Exec { program, args } = launch.program() else {
            panic!("expected Program::Exec");
        };
        let output = std::process::Command::new(program)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "--room /tmp/a room's \"folder\" lead claude2 --resume abc 123\n"
        );
    }

    /// The `cmd.exe` line holds nothing the user chose: each argument waits, quoted, in its own
    /// variable.
    #[test]
    fn windows_launch_keeps_arguments_off_the_cmd_line() {
        let launch = Launch {
            roomia: r"C:\Program Files\roomia.exe".into(),
            room: r"C:\a & b %PATH%\.roomia".into(),
            workspace: r"C:\a & b %PATH%".into(),
            account: "claude2".into(),
            args: vec!["--resume".into(), "say \"hi\" \\".into()],
        };
        let (Program::Exec { program, args }, variables) = launch.cmd_program() else {
            panic!("expected Program::Exec");
        };
        assert!(Path::new(&program).ends_with(Path::new("System32").join("cmd.exe")));
        assert_eq!(args[..3], ["/d", "/v:on", "/c"].map(OsString::from));
        let names: Vec<OsString> = variables
            .iter()
            .map(|(name, _)| format!("!{}!", name.to_string_lossy()).into())
            .collect();
        assert_eq!(args[3..], names);
        let values: Vec<_> = variables
            .iter()
            .map(|(_, value)| value.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            values,
            [
                r#""C:\Program Files\roomia.exe""#,
                r#""--room""#,
                r#""C:\a & b %PATH%\.roomia""#,
                r#""lead""#,
                r#""claude2""#,
                r#""--resume""#,
                r#""say \"hi\" \\""#,
            ]
        );
    }

    /// `cmd.exe` really starts the program with the arguments the variables hold.
    #[cfg(windows)]
    #[test]
    fn windows_launch_runs_through_cmd() {
        let dir = tempfile::tempdir().unwrap();
        let roomia = dir.path().join("a fake.cmd");
        std::fs::write(&roomia, "@echo off\r\necho %*\r\n").unwrap();
        let launch = Launch {
            roomia,
            room: r"C:\a room".into(),
            workspace: dir.path().into(),
            account: "claude2".into(),
            args: vec!["--resume".into(), "abc 123".into()],
        };
        let (Program::Exec { program, args }, variables) = launch.cmd_program() else {
            panic!("expected Program::Exec");
        };
        let output = std::process::Command::new(program)
            .args(args)
            .envs(variables)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            r#""--room" "C:\a room" "lead" "claude2" "--resume" "abc 123""#
        );
    }

    #[test]
    fn a_pick_becomes_the_flags_of_each_cli_after_the_separator() {
        let pick = LeadPick {
            model: Some("m".into()),
            effort: Some("high".into()),
        };
        assert_eq!(
            pick.add_to("claude", Vec::new()),
            ["--", "--model", "m", "--effort", "high"]
        );
        assert_eq!(
            pick.add_to("codex", vec!["--".into(), "hi".into()]),
            [
                "--",
                "--model",
                "m",
                "-c",
                "model_reasoning_effort=\"high\"",
                "hi"
            ]
        );
        assert_eq!(
            pick.add_to("copilot", Vec::new()),
            ["--", "--model", "m", "--reasoning-effort", "high"]
        );
        assert_eq!(pick.add_to("devin", Vec::new()), ["--", "--model", "m"]);
        assert!(pick.add_to("opencode", Vec::new()).is_empty());
        assert!(LeadPick::default().add_to("claude", Vec::new()).is_empty());
        let effort_only = LeadPick {
            model: None,
            ..pick
        };
        assert!(effort_only.add_to("copilot", Vec::new()).is_empty());
    }

    #[test]
    fn takeover_prompt_points_to_the_room_handoff() {
        for program in ["claude", "codex", "opencode", "copilot", "agy"] {
            let args = handoff_args(program);
            assert_eq!(
                args.last().map(String::as_str),
                Some(
                    "Take over as leader: read .roomia/deliverables/handoff-leader.md, then room_status."
                ),
                "{program}"
            );
        }
    }

    fn requested() -> Switching {
        Switching::requested(
            StartChoice {
                account: "next".into(),
                program: "codex".into(),
                model: None,
                configured: false,
            },
            "request".into(),
            Instant::now(),
        )
    }

    fn poll(switch: &Switching, elapsed: u64, ready: bool) -> SwitchPhase {
        switch.transition(SwitchEvent::Poll {
            ready,
            now: switch.since + Duration::from_secs(elapsed),
            timeout: Duration::from_secs(600),
        })
    }

    #[test]
    fn requested_switch_waits_until_ready() {
        let switch = requested();
        assert_eq!(switch.to.account, "next");
        assert_eq!(switch.id, "request");
        assert_eq!(switch.phase, SwitchPhase::Waiting);
        assert_eq!(poll(&switch, 1, false), SwitchPhase::Waiting);
        assert_eq!(poll(&switch, 1, true), SwitchPhase::Ending);
    }

    #[test]
    fn switch_can_be_cancelled_while_waiting() {
        let mut switch = requested();
        switch.phase = switch.transition(SwitchEvent::Cancel);
        assert_eq!(switch.phase, SwitchPhase::Cancelled);
        assert_eq!(poll(&switch, 1, true), SwitchPhase::Cancelled);
    }

    #[test]
    fn timeout_requires_a_user_action_even_if_the_handoff_arrives_later() {
        let mut switch = requested();
        switch.phase = poll(&switch, 600, false);
        assert_eq!(switch.phase, SwitchPhase::TimedOut);
        assert_eq!(poll(&switch, 601, true), SwitchPhase::TimedOut);
        assert_eq!(
            switch.transition(SwitchEvent::Cancel),
            SwitchPhase::Cancelled
        );
        assert_eq!(
            switch.transition(SwitchEvent::SwitchNow),
            SwitchPhase::Ending
        );
    }

    #[test]
    fn switch_now_ends_without_waiting_and_cannot_end_twice() {
        let mut switch = requested();
        switch.phase = switch.transition(SwitchEvent::SwitchNow);
        assert_eq!(switch.phase, SwitchPhase::Ending);
        assert_eq!(
            switch.transition(SwitchEvent::SwitchNow),
            SwitchPhase::Ending
        );
        assert_eq!(switch.transition(SwitchEvent::Cancel), SwitchPhase::Ending);
    }

    #[test]
    fn lists_the_configured_leader_then_other_accounts_that_can_lead() {
        let configured = Leader::Configured {
            account: "work".into(),
            program: "claude".into(),
        };
        let installed = ["codex".to_owned(), "cursor".to_owned(), "claude".to_owned()];
        let registered = [
            ("work".to_owned(), "claude".to_owned()),
            ("spare".to_owned(), "codex".to_owned()),
            ("other".to_owned(), "cursor".to_owned()),
        ];
        let choices = lead_choices(&configured, &installed, &registered);
        let listed: Vec<(&str, &str, bool)> = choices
            .iter()
            .map(|c| (c.account.as_str(), c.program.as_str(), c.configured))
            .collect();
        // Cursor cannot lead; the configured account is not listed twice.
        assert_eq!(
            listed,
            [
                ("work", "claude", true),
                ("claude", "claude", false),
                ("codex", "codex", false),
                ("spare", "codex", false),
            ]
        );
        assert_eq!(
            lead_choices(&Leader::None, &["devin".to_owned()], &[]),
            [StartChoice {
                account: "devin".into(),
                program: "devin".into(),
                model: None,
                configured: false,
            }]
        );
        assert!(lead_choices(&Leader::None, &[], &[]).is_empty());
        let problem = Leader::Problem("gone".into());
        assert_eq!(lead_choices(&problem, &installed, &[]).len(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn finds_an_explicit_roomia_or_refuses_it() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("roomia");
        fs::write(&file, "#!/bin/sh\n").unwrap();
        assert!(find_roomia(Some(&file)).is_err());
        platform_fs::set_mode(&file, 0o755).unwrap();
        assert_eq!(find_roomia(Some(&file)), Ok(file.clone()));
        assert!(find_roomia(Some(&dir.path().join("none"))).is_err());
    }

    /// A stand-in for `roomia`: prints a banner with what it was given, starts a child that
    /// ignores `SIGHUP` (so ending it needs the `SIGKILL` step), and waits like a leader would.
    /// It never starts an agent.
    #[cfg(target_os = "linux")]
    const FAKE_ROOMIA: &str = "#!/bin/sh
echo \"fake leader: $1 $2 $3 $4 in $(pwd)\"
echo \"ROOMIA_APP=$ROOMIA_APP\"
printf '%s\\n' '{}' > \"$ROOMIA_APP_RECORD\"
(trap '' HUP; exec sleep 300) &
echo \"helper $!\"
exec sleep 300
";

    #[cfg(target_os = "linux")]
    fn wait_for(session: &Session, text: &str) -> String {
        let start = Instant::now();
        loop {
            let screen = session.screen_text();
            if screen.contains(text) {
                return screen;
            }
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "timed out waiting for {text:?}; screen:\n{screen}"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(target_os = "linux")]
    fn running(pid: u32) -> bool {
        fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| roomia_term::reap::parse_stat(&stat))
            .is_some_and(|process| !process.zombie)
    }

    /// Start: the fake leader's banner appears in the grid, with the room, the account and the
    /// project folder as working directory. Close: every process it started is gone.
    #[cfg(target_os = "linux")]
    #[test]
    fn starts_a_fake_leader_and_ends_it_without_orphans() {
        let dir = tempfile::tempdir().unwrap();
        let roomia = dir.path().join("bin/roomia");
        fs::create_dir_all(roomia.parent().unwrap()).unwrap();
        crate::state::write_test_script(&roomia, FAKE_ROOMIA);
        // A space in the path checks that nothing is split or quoted wrongly.
        fs::create_dir_all(dir.path().join("my project")).unwrap();
        let workspace = dir.path().join("my project").canonicalize().unwrap();
        let launch = Launch {
            roomia: find_roomia(Some(&roomia)).unwrap(),
            room: workspace.join(".roomia"),
            workspace: workspace.clone(),
            account: "work".into(),
            args: Vec::new(),
        };
        assert_eq!(
            launch.display(),
            format!("roomia --room {}/.roomia lead work", workspace.display())
        );

        let registry = dir.path().join("leaders");
        let (mut session, _updates, status) = launch.spawn(Answers::default(), &registry).unwrap();
        let screen = wait_for(&session, "helper ");
        assert!(screen.contains("ROOMIA_APP=1"), "{screen}");
        assert_eq!(fs::read(&status.path).unwrap(), b"{}\n");
        let next = StatusRecord::new(&registry).unwrap();
        assert_ne!(status.path, next.path);
        assert!(!next.path.exists());
        let banner = format!(
            "fake leader: --room {}/.roomia lead work in {}",
            workspace.display(),
            workspace.display()
        );
        assert!(
            screen.replace('\n', "").contains(&banner),
            "banner missing:\n{screen}"
        );
        let helper: u32 = screen
            .lines()
            .find_map(|line| line.trim().strip_prefix("helper "))
            .and_then(|pid| pid.trim().parse().ok())
            .expect("helper pid");
        let leader = session.pid().unwrap();
        assert!(running(leader) && running(helper));

        let left = end_all(&[leader], Duration::from_millis(1500));
        assert!(left.is_empty(), "still running: {left:?}");
        assert!(!running(helper), "the helper outlived the close");
        assert!(session.exit_status().is_some() || !running(leader));
        drop(session);
        assert!(!running(leader));
        let path = status.path.clone();
        drop(status);
        assert!(!path.parent().unwrap().exists());
    }

    #[test]
    fn a_missing_project_folder_is_reported_before_starting() {
        let dir = tempfile::tempdir().unwrap();
        let launch = Launch {
            roomia: "/bin/true".into(),
            room: dir.path().join("gone/.roomia"),
            workspace: dir.path().join("gone"),
            account: "work".into(),
            args: Vec::new(),
        };
        let Err(error) = launch.spawn(Answers::default(), &dir.path().join("leaders")) else {
            panic!("started in a missing folder");
        };
        assert!(error.to_string().contains("is gone"), "{error}");
    }
}
