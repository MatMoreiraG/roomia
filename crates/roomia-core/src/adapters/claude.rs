use std::{
    collections::HashSet,
    env, fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use anyhow::{Result, bail, ensure};
use chrono::{DateTime, Local, Utc};
use serde_json::{Map, Value, json};

use crate::{
    adapter::{
        self, Adapter, CallMetrics, Config, MeasuredUsage, ProcessLimits, SessionRun, StreamLine,
        Turn, Usage, command, json_lines, spawn, tokens, turn,
    },
    platform,
    quota::{Quota, claude_cache_dir, claude_info, read_claude_account, write_claude_cache},
    roles::{CARGO_VERIFICATION_COMMANDS, EditScope},
    room::Room,
    settings::BuildScratch,
};

/// The footer sentence about where to build, from the Performance setting and the build
/// variables of the toolchains found in the checkout.
fn build_footer(scratch: BuildScratch, vars: &[&str]) -> String {
    let names = vars
        .iter()
        .map(|var| format!("`{var}`"))
        .collect::<Vec<_>>()
        .join(", ");
    match (scratch, vars.is_empty()) {
        (BuildScratch::Disk, true) => "Build in the checkout's own default folders, with no \
             target-dir or cache-dir option: they are disk backed and removed with the \
             worktree. Never build under /tmp or /var/tmp, because those are RAM backed in the \
             sandbox. "
            .to_owned(),
        (BuildScratch::Disk, false) => format!(
            "Build in the checkout's own default folders, with no target-dir or cache-dir \
             option, and leave {names} unset: the defaults are disk backed and removed with \
             the worktree. Never build under /tmp or /var/tmp, because those are RAM backed in \
             the sandbox. "
        ),
        (BuildScratch::Ram(_), true) => String::new(),
        (BuildScratch::Ram(mb), false) => format!(
            "{names} {} already set to a size-capped RAM folder ({mb} MB) in the sandbox: \
             leave {}, and pass no target-dir or cache-dir option. ",
            if vars.len() == 1 { "is" } else { "are" },
            if vars.len() == 1 { "it" } else { "them" },
        ),
    }
}

#[derive(Default)]
pub struct Claude(pub Config);

pub(crate) fn leader_session_exists(
    transcript: Option<&Path>,
    projects: Option<&Path>,
    id: &str,
) -> std::io::Result<bool> {
    if let Some(transcript) = transcript {
        return transcript.try_exists();
    }
    let Some(projects) = projects else {
        return Ok(true);
    };
    // Only UUIDs are file names. Let Claude resolve other names itself.
    if id.len() != 36 || !id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
        return Ok(true);
    }
    let file = format!("{id}.jsonl");
    // The CLI encodes project paths. Search its project directories without assuming that encoding.
    let entries = match fs::read_dir(projects) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() && entry.path().join(&file).try_exists()? {
            return Ok(true);
        }
    }
    Ok(false)
}

impl Claude {
    fn headless_cmd(
        &self,
        room: &Room,
        session: &SessionRun,
        prompt: &str,
        role: Option<&crate::roles::Resolved>,
        sandboxed: bool,
    ) -> Command {
        let mut cmd = claude_command(room);
        // A called agent neither reads nor writes the person's auto-memory. The leader is not
        // started here.
        cmd.env("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1");
        let mut prompt = prompt.to_owned();
        if let Some(id) = &session.resume {
            cmd.args(["--resume", id]);
        }
        cmd.args(self.0.worker_args());
        cmd.args(&self.0.args);
        adapter::add_draft_dir(&mut cmd, room, role);
        self.0.model_arg(&mut cmd, "--model");
        self.0.effort_arg(&mut cmd);
        if let Some(limit) = session.compact {
            cmd.args(["--autocompact", &limit.to_string()]);
        }
        if let Some(role) = role {
            if sandboxed && role.preapproves_cargo() {
                let allowed = ["", "CARGO_TARGET_DIR=* ", "RUSTFLAGS=* "]
                    .into_iter()
                    .flat_map(|prefix| {
                        CARGO_VERIFICATION_COMMANDS
                            .map(|command| format!("Bash({prefix}{command} *)"))
                    })
                    .collect::<Vec<_>>();
                cmd.args(["--allowedTools", &allowed.join(",")]);
                prompt.push_str(&format!(
                    "\n\nIn Claude print mode, run {} as plain Bash commands, one per tool call. \
                     The working directory is already the checkout root. Use Cargo's \
                     `--manifest-path` option for nested workspaces. \
                     Use no `cd` or `&&`. If you need an environment-variable prefix, use a single \
                     `CARGO_TARGET_DIR=value` or `RUSTFLAGS=value` assignment. {}\
                     `cargo fmt` takes no target dir.",
                    CARGO_VERIFICATION_COMMANDS
                        .map(|command| format!("`{command}`"))
                        .join(", "),
                    build_footer(
                        BuildScratch::load(&self.0.home),
                        &platform::build_vars(&room.workspace())
                            .iter()
                            .map(|(var, _)| *var)
                            .collect::<Vec<_>>(),
                    ),
                ));
            }
            let mut denied = vec![];
            if role.capabilities.scope() == EditScope::ReadOnly {
                denied.extend(["Edit", "Write", "NotebookEdit"]);
            }
            if !role.capabilities.unrestricted_shell() {
                // Claude's built-in read-only rules apply even with an explicit allowlist.
                denied.extend(["Bash", "Monitor"]);
            }
            if !role.capabilities.delegate {
                denied.extend(["Agent", "Task", "mcp__roomia__call_agent"]);
            }
            if !denied.is_empty() {
                cmd.args(["--disallowedTools", &denied.join(",")]);
            }
        }
        Self::print_args(&mut cmd, &prompt);
        cmd
    }

    fn print_args(cmd: &mut Command, prompt: &str) {
        cmd.args(["--output-format", "stream-json", "--verbose", "-p", prompt]);
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn clean_cmd(&self, workspace: &Path, prompt: &str) -> Command {
        let mut cmd = command(self.name(), workspace);
        cmd.args([
            "--safe-mode",
            "--strict-mcp-config",
            "--disable-slash-commands",
            "--setting-sources",
            "",
            "--no-session-persistence",
            "--dangerously-skip-permissions",
            "--disallowedTools",
            "Agent,Task",
        ]);
        self.0.model_arg(&mut cmd, "--model");
        self.0.effort_arg(&mut cmd);
        Self::print_args(&mut cmd, prompt);
        cmd
    }
}

/// Writable state for a sandboxed Claude call: its login and the cache folder where Claude Code
/// creates the temporary directory its shell commands use (#81).
pub(crate) fn state_dirs(home: &Path) -> Result<Vec<PathBuf>> {
    state_dirs_with(home, env::var_os("XDG_CACHE_HOME").map(PathBuf::from))
}

fn state_dirs_with(home: &Path, xdg_cache: Option<PathBuf>) -> Result<Vec<PathBuf>> {
    reserve_global_file(home)?;
    let mut dirs = crate::platform::native_state("claude", home)?;
    dirs.push(cache_tmp_dir_with(home, xdg_cache)?);
    Ok(dirs)
}

/// Makes a missing `~/.claude.json` as `{}`. Without it, Claude takes the older `.config.json`
/// in its folder as its global file, even the empty one the sandbox reserves there.
fn reserve_global_file(home: &Path) -> Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    match roomia_platform::fs::create_private(&mut options).open(home.join(".claude.json")) {
        Ok(mut file) => Ok(std::io::Write::write_all(&mut file, b"{}\n")?),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn cache_tmp_dir(home: &Path) -> Result<PathBuf> {
    cache_tmp_dir_with(home, env::var_os("XDG_CACHE_HOME").map(PathBuf::from))
}

/// `<cache>/claude-tmp`, created when missing. Claude Code makes its per-checkout temporary
/// directory below this before running a shell command, even in a read-only root.
fn cache_tmp_dir_with(home: &Path, xdg_cache: Option<PathBuf>) -> Result<PathBuf> {
    let cache = xdg_cache
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home.join(".cache"));
    let dir = cache.join("claude-tmp");
    match fs::symlink_metadata(&dir) {
        Ok(metadata) => ensure!(
            metadata.is_dir(),
            "Claude cache path must be a directory: {}",
            dir.display()
        ),
        Err(error) if error.kind() == ErrorKind::NotFound => fs::create_dir_all(&dir)?,
        Err(error) => return Err(error.into()),
    }
    Ok(roomia_platform::fs::canonicalize(&dir)?)
}

impl Adapter for Claude {
    fn name(&self) -> &str {
        "claude"
    }

    fn call(&self, room: &Room, prompt: &str) -> Result<Turn> {
        adapter::call(
            self.name(),
            room,
            &self.0,
            prompt,
            |room, config, role, session, prompt| {
                let cache = claude_cache_dir(&config.home, config.config_dir.as_deref());
                let sandboxed = adapter::sandbox_required(self.name(), config, room, role)?;
                let cmd =
                    Self(config.clone()).headless_cmd(room, session, prompt, Some(role), sandboxed);
                let cmd = adapter::role_command_with(
                    cmd,
                    self.name(),
                    config,
                    room,
                    role,
                    || state_dirs(&config.home),
                    || Ok(vec![cache_tmp_dir(&config.home)?]),
                )?;
                let limits = config.process_limits().for_cli();
                run_headless(cmd, limits, session, |session, event, measured| {
                    if session.bookkeeping_error.is_none() {
                        session.bookkeeping_error = cache_rate_event(&cache, event).err();
                    }
                    if let Some(measured) = measured {
                        role.check_usage(measured.usage)?;
                    }
                    Ok(())
                })
            },
        )
        .map_err(crate::adapters::opencode::limit_first)
    }

    fn interactive_cmd(&self, room: &Room) -> Option<Command> {
        let id = self.0.interactive_session(room, self.name())?;
        let mut cmd = claude_command(room);
        cmd.args(&self.0.args).args(["--resume", &id]);
        Some(cmd)
    }

    fn quota(&self, room: &Room) -> Quota {
        read_claude_account(
            &self.0.home,
            room.path(),
            self.0.config_dir.as_deref(),
            Utc::now(),
        )
    }
}

/// One-word prompt for the bare call that only makes the provider send a rate-limit event.
const REFRESH_PROMPT: &str = "ok";

/// The cheapest bare call: no tools, MCP servers, user settings, slash commands or saved session.
fn refresh_cmd(config: &Config) -> Command {
    let mut cmd = roomia_platform::cli::command("claude");
    for (key, _) in env::vars_os() {
        if claude_session_var(&key) {
            cmd.env_remove(key);
        }
    }
    config.env_args(&mut cmd, "claude");
    cmd.args(["--model", "haiku", "--tools", "", "--strict-mcp-config"]);
    cmd.args(["--setting-sources", "project", "--disable-slash-commands"]);
    cmd.args(["--no-session-persistence"]);
    cmd.args(["--system-prompt", "Reply with one word."]);
    cmd.args(["--output-format", "stream-json", "--verbose"]);
    cmd.args(["-p", REFRESH_PROMPT]);
    cmd
}

/// Make the account's provider send a fresh rate-limit event and cache it. The call runs in an
/// empty temporary directory and only starts the CLI; no stored credential is read here.
pub fn refresh_quota(config: &Config) -> Result<()> {
    let mut cmd = refresh_cmd(config);
    let _probe = adapter::probe_directory(&mut cmd)?;
    let cache = claude_cache_dir(&config.home, config.config_dir.as_deref());
    let mut seen = false;
    let mut rejected_five_hour = None;
    let mut error = None;
    let output = spawn(cmd, Duration::from_secs(60), |line| {
        if let Ok(event) = serde_json::from_slice(line) {
            seen |= claude_info(&event).is_some();
            if let Some(state) = five_hour_limit_state(&event) {
                rejected_five_hour = state;
            }
            if error.is_none() {
                error = cache_rate_event(&cache, &event).err();
            }
        }
        Ok(())
    })?;
    if !output.status.success()
        && let Some(resets_at) = rejected_five_hour
    {
        return Err(QuotaRefused::five_hour(resets_at).into());
    }
    output.ensure_success("Claude")?;
    if let Some(error) = error {
        return Err(error);
    }
    ensure!(seen, "the provider sent no rate-limit event");
    Ok(())
}

pub(crate) fn supports_compact(room: &Room, limit: u64, config: &Config) -> bool {
    if limit < 100_000 {
        return false;
    }
    let mut cmd = claude_command(room);
    config.env_args(&mut cmd, "claude");
    cmd.arg("--help");
    spawn(cmd, Duration::from_secs(3), |_| Ok(())).is_ok_and(|output| {
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("--autocompact")
    })
}

/// A variable of the Claude Code session roomia runs in (`CLAUDECODE`, `CLAUDE_CODE_*`), which a
/// child Claude must not inherit; where Git Bash is (`CLAUDE_CODE_GIT_BASH_PATH`) is the user's
/// setting and stays. Windows ignores case in variable names.
pub(crate) fn claude_session_var(key: &std::ffi::OsStr) -> bool {
    let key = key.to_string_lossy();
    let key = if cfg!(windows) {
        key.to_ascii_uppercase()
    } else {
        key.into_owned()
    };
    key == "CLAUDECODE" || key.starts_with("CLAUDE_CODE_") && key != "CLAUDE_CODE_GIT_BASH_PATH"
}

fn claude_command(room: &Room) -> Command {
    let mut cmd = command("claude", &room.workspace());
    if let Some(dir) = room.notes_dir() {
        cmd.arg("--add-dir").arg(dir);
    }
    for (key, _) in env::vars_os() {
        if claude_session_var(&key) {
            cmd.env_remove(key);
        }
    }
    cmd
}

fn fields(value: &Value, keys: &[&str]) -> Map<String, Value> {
    keys.iter()
        .filter_map(|key| {
            let field = value.get(key)?;
            (!field.is_object() && !field.is_array()).then(|| ((*key).into(), field.clone()))
        })
        .collect()
}

fn cache_rate_event(cache: &Path, event: &Value) -> Result<()> {
    let Some(info) = claude_info(event) else {
        return Ok(());
    };
    let mut clean = fields(
        info,
        &[
            "status",
            "resetsAt",
            "rateLimitType",
            "overageStatus",
            "overageResetsAt",
            "isUsingOverage",
            "utilization",
        ],
    );
    let mut unified = Map::new();
    for key in ["five_hour", "seven_day"] {
        let window = &info["unifiedWindows"][key];
        if window.is_object() {
            unified.insert(
                key.into(),
                Value::Object(fields(window, &["utilization", "resetsAt", "status"])),
            );
        }
    }
    clean.insert("unifiedWindows".into(), Value::Object(unified));
    let event = json!({
        "type": "rate_limit_event",
        "rate_limit_info": clean,
        "read_at": Utc::now(),
    });
    write_claude_cache(cache, &event)
}

pub(crate) fn result_text(event: &Value) -> Option<&str> {
    (event["type"] == "result" && event["is_error"].as_bool() != Some(true))
        .then(|| event["result"].as_str())
        .flatten()
}

pub(crate) fn assistant_text(event: &Value) -> impl Iterator<Item = &str> {
    event["message"]["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|block| event["type"] == "assistant" && block["type"] == "text")
        .filter_map(|block| block["text"].as_str())
}

/// The commands of the Bash tool calls in one stream-json `assistant` event (#247).
fn bash_commands(event: &Value) -> impl Iterator<Item = &str> {
    event["message"]["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|block| {
            event["type"] == "assistant" && block["type"] == "tool_use" && block["name"] == "Bash"
        })
        .filter_map(|block| block["input"]["command"].as_str())
}

fn parse(bytes: &[u8]) -> Result<Turn> {
    parse_with_reply(bytes, None)
}

/// `reply` stands in for the `result` event of a CLI that was stopped before it printed one.
fn parse_with_reply(bytes: &[u8], reply: Option<&str>) -> Result<Turn> {
    parse_observed(bytes, reply, None)
}

pub(crate) fn parse_observed(
    bytes: &[u8],
    reply: Option<&str>,
    mut details: Option<(&mut crate::clean_call::Report, &Path)>,
) -> Result<Turn> {
    let mut session = None;
    let mut result = None;
    let mut requests = Requests::default();
    let mut shell = Vec::new();
    for event in json_lines(bytes) {
        requests.observe(&event);
        if let Some((report, cache)) = &mut details {
            report.usage = requests.result.unwrap_or(requests.assistant);
            if let Some(info) = claude_info(&event) {
                let _ = cache_rate_event(cache, &event);
                if info["status"] == "rejected" || requests.rejected_five_hour.is_some() {
                    report.provider_error = Some("quota rejected".into());
                }
            }
        }
        shell.extend(bash_commands(&event).map(str::to_owned));
        match event["type"].as_str() {
            Some("system") if event["subtype"] == "init" => {
                session = event["session_id"].as_str().map(str::to_owned);
            }
            Some("assistant") if !event["parent_tool_use_id"].is_string() => {
                if let Some((report, _)) = &mut details
                    && let Some(model) = event["message"]["model"].as_str()
                    && model != "<synthetic>"
                {
                    report.model = Some(model.to_owned());
                }
            }
            Some("result") => {
                if let Some((report, _)) = &mut details {
                    use crate::clean_call::AgentFailure;
                    if report.model.is_none()
                        && let Some(models) = event["modelUsage"].as_object()
                        && models.len() == 1
                    {
                        report.model = models.keys().next().cloned();
                    }
                    match event["subtype"].as_str() {
                        Some("error_max_turns" | "error_max_budget_usd") => {
                            report.failure = Some(AgentFailure::BudgetExhausted)
                        }
                        Some("error_max_structured_output_retries") => {
                            report.failure = Some(AgentFailure::InvalidSubmission)
                        }
                        Some("error_timeout") => report.failure = Some(AgentFailure::Timeout),
                        Some("success") | None if event["is_error"] != true => {
                            report.completed = true
                        }
                        _ => {
                            report
                                .provider_error
                                .get_or_insert_with(|| event["result"].to_string());
                        }
                    }
                }
                result = Some(event);
            }
            _ => {}
        }
    }
    let result = result
        .or_else(|| reply.map(|text| json!({"type": "result", "result": text})))
        .ok_or_else(|| anyhow::anyhow!("Claude did not return a result"))?;
    if result["is_error"].as_bool() == Some(true) {
        match result["result"].as_str().map(str::trim) {
            Some(text) if !text.is_empty() => bail!("Claude reported a failed turn: {text}"),
            _ => bail!("Claude reported a failed turn"),
        }
    }
    let mut reply = turn(
        session.as_deref().or_else(|| result["session_id"].as_str()),
        result_text(&result),
        requests.result.unwrap_or(requests.assistant),
    )?;
    reply.add_verification_denials(denied_verification(&result).into_iter().map(str::to_owned));
    reply.metrics = requests.metrics;
    reply.shell_commands = Some(shell);
    Ok(reply)
}

fn denied_verification(result: &Value) -> Vec<&'static str> {
    let denials = result["permission_denials"]
        .as_array()
        .into_iter()
        .flatten();
    let commands: Vec<_> = denials
        .filter(|denial| denial["tool_name"] == "Bash")
        .filter_map(|denial| denial["tool_input"]["command"].as_str())
        .flat_map(|command| command.split(['\n', ';', '&', '|']))
        .collect();
    CARGO_VERIFICATION_COMMANDS
        .into_iter()
        .filter(|prefix| {
            let mut expected = prefix.split_whitespace();
            let cargo = expected.next();
            let subcommand = expected.next();
            commands.iter().any(|command| {
                let mut words = command.split_whitespace().skip_while(|word| {
                    word.split_once('=').is_some_and(|(name, _)| {
                        !name.is_empty()
                            && name
                                .bytes()
                                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                    })
                });
                words.next() == cargo && words.next() == subcommand
            })
        })
        .collect()
}

#[derive(Debug)]
pub struct QuotaRefused {
    resets_at: DateTime<Utc>,
    notes: Vec<String>,
}

impl QuotaRefused {
    fn five_hour(resets_at: DateTime<Utc>) -> Self {
        Self {
            resets_at,
            notes: Vec::new(),
        }
    }

    pub(crate) fn with_notes(&self, mut notes: Vec<String>) -> Self {
        notes.extend(self.notes.iter().cloned());
        Self {
            resets_at: self.resets_at,
            notes,
        }
    }
}

impl std::fmt::Display for QuotaRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Claude account limit reached, resets at {}",
            self.resets_at.with_timezone(&Local).format("%H:%M")
        )?;
        for note in &self.notes {
            write!(f, "\n{note}")?;
        }
        Ok(())
    }
}

impl std::error::Error for QuotaRefused {}

fn five_hour_limit_state(event: &Value) -> Option<Option<DateTime<Utc>>> {
    let info = claude_info(event)?;
    let window = &info["unifiedWindows"]["five_hour"];
    let is_five_hour = info["rateLimitType"] == "five_hour";
    if !window.is_object() && !is_five_hour {
        return None;
    }
    let status = window["status"]
        .as_str()
        .or_else(|| is_five_hour.then(|| info["status"].as_str()).flatten())?;
    if status != "rejected" {
        return Some(None);
    }
    let utilization = window["utilization"]
        .as_f64()
        .or_else(|| is_five_hour.then(|| info["utilization"].as_f64()).flatten())?;
    if utilization < 1.0 {
        return None;
    }
    let resets_at = crate::quota::timestamp(&window["resetsAt"]).or_else(|| {
        is_five_hour
            .then(|| crate::quota::timestamp(&info["resetsAt"]))
            .flatten()
    })?;
    Some(Some(resets_at))
}

/// Run a headless Claude command and turn its stream into the reply. The `result` event ends the
/// call: a CLI still running `RESULT_EXIT_GRACE` after it (a background task it started, say)
/// is stopped and the job finishes with that result, not as a timeout (T45, job `eytp1`).
/// While a user's `Stop` hook runs, Claude Code holds the `result` event back and prints only
/// heartbeats. When one shows the hook past `stop_hook_grace` after a final reply, the CLI is
/// stopped and the job finishes with that reply and a warning (#372). The heartbeat itself is the
/// clock: silence proves nothing, since a hook that ended may have sent the agent back to work.
/// `on_event` sees each event with the usage measured so far.
fn run_headless(
    cmd: Command,
    limits: ProcessLimits,
    session: &mut SessionRun,
    mut on_event: impl FnMut(&mut SessionRun, &Value, Option<MeasuredUsage>) -> Result<()>,
) -> Result<Turn> {
    let mut requests = Requests::default();
    let mut last = LastMessage::default();
    let mut result_seen = false;
    let output = adapter::spawn_until_final(cmd, limits, |line| {
        let Ok(event) = serde_json::from_slice::<Value>(line) else {
            return Ok(StreamLine::Output);
        };
        session.observe(&event, "session_id");
        requests.observe(&event);
        last.observe(&event);
        on_event(session, &event, requests.measurement())?;
        if event["type"] == "result" {
            result_seen = true;
            return Ok(StreamLine::Final);
        }
        let Some(hook) = hook_heartbeat(&event) else {
            return Ok(StreamLine::Output);
        };
        let overdue = hook == "Stop"
            && event["elapsed_time_seconds"]
                .as_f64()
                .is_some_and(|ran| ran >= limits.stop_hook_grace.as_secs_f64());
        Ok(if overdue && !result_seen && last.reply().is_some() {
            StreamLine::Stop
        } else {
            StreamLine::Quiet
        })
    });
    session.measured = requests.measurement();
    let (output, stopped) = output?;
    if stopped
        && !result_seen
        && let Some(text) = last.reply()
    {
        let turn = parse_with_reply(&output.stdout, Some(text))?;
        if let Some((jobs, job)) = &session.save_to
            && let Err(error) = jobs.append_warning(job, STOP_HOOK_CUT.to_owned())
        {
            session.bookkeeping_error.get_or_insert(error);
        }
        return Ok(turn);
    }
    finish_output(&output, requests.rejected_five_hour, stopped)
}

const STOP_HOOK_CUT: &str = "A Stop hook of this Claude account was still running after the \
     agent's final reply, so roomia cut it off and finished the job with that reply. Whatever the \
     hook had left to do was not done.";

/// The hook event (`Stop`, say) whose heartbeat this is. Claude Code prints one every 30 s while
/// a hook runs: a `tool_progress` line whose tool use id is `hook-<event>-<uuid>-heartbeat-<n>`.
/// The heartbeat of a real tool has the id of its tool call.
fn hook_heartbeat(event: &Value) -> Option<&str> {
    (event["type"] == "tool_progress"
        && event["heartbeat"] == true
        && event["tool_use_id"]
            .as_str()
            .is_some_and(|id| id.starts_with("hook-")))
    .then(|| event["tool_name"].as_str().unwrap_or_default())
}

/// The agent's last message, to tell a final reply from one that goes on with a tool call.
/// Claude Code prints each content block as an `assistant` event of its own, with the id of
/// the message.
#[derive(Default)]
struct LastMessage {
    id: Option<String>,
    text: String,
    pending: HashSet<String>,
}

impl LastMessage {
    fn observe(&mut self, event: &Value) {
        // A subagent's messages carry the id of the tool call that started it.
        if event["parent_tool_use_id"].is_string() {
            return;
        }
        let message = &event["message"];
        let blocks = message["content"].as_array().into_iter().flatten();
        if event["type"] == "assistant" {
            let id = message["id"].as_str();
            if id.is_none() || id != self.id.as_deref() {
                self.id = id.map(str::to_owned);
                self.text.clear();
            }
            // The CLI writes synthetic messages itself, for an API error say.
            if message["model"] != "<synthetic>" {
                for text in assistant_text(event) {
                    if !self.text.is_empty() {
                        self.text.push_str("\n\n");
                    }
                    self.text.push_str(text);
                }
            }
            for block in blocks.filter(|block| block["type"] == "tool_use") {
                let id = block["id"].as_str().unwrap_or_default();
                self.pending.insert(id.to_owned());
            }
        } else if event["type"] == "user" {
            // A tool result or a hook's feedback: the agent has to answer it.
            self.id = None;
            self.text.clear();
            for block in blocks.filter(|block| block["type"] == "tool_result") {
                let id = block["tool_use_id"].as_str().unwrap_or_default();
                self.pending.remove(id);
            }
        }
    }

    /// The text of the last message if it is a final reply.
    fn reply(&self) -> Option<&str> {
        let complete = self.pending.is_empty() && !self.text.trim().is_empty();
        complete.then_some(self.text.as_str())
    }
}

/// `stopped_after_result`: roomia stopped the CLI after its `result` event, so its exit status
/// says nothing about the turn; the result event decides.
fn finish_output(
    output: &adapter::Output,
    rejected_five_hour: Option<DateTime<Utc>>,
    stopped_after_result: bool,
) -> Result<Turn> {
    let parsed = parse(&output.stdout);
    if (parsed.is_err() || (!stopped_after_result && !output.status.success()))
        && let Some(resets_at) = rejected_five_hour
    {
        return Err(QuotaRefused::five_hour(resets_at).into());
    }
    if !stopped_after_result {
        output.check_exit("Claude", &parsed, "Claude reported a failed turn")?;
    }
    parsed
}

#[derive(Default)]
struct Requests {
    messages: HashSet<String>,
    metrics: CallMetrics,
    assistant: Usage,
    result: Option<Usage>,
    rejected_five_hour: Option<DateTime<Utc>>,
}

impl Requests {
    fn observe(&mut self, event: &Value) {
        if let Some(state) = five_hour_limit_state(event) {
            self.rejected_five_hour = state;
        }
        if event["type"] == "result" {
            let usage = &event["usage"];
            if usage.is_object() {
                self.result = Some(counts(usage));
            }
            if self.metrics.steps.is_none()
                && let Some(iterations) = usage["iterations"].as_array()
            {
                for usage in iterations
                    .iter()
                    .filter(|usage| usage["input_tokens"].is_u64())
                {
                    self.metrics.request(Some(counts(usage).input_tokens));
                }
            }
            return;
        }
        let message = &event["message"];
        let usage = &message["usage"];
        if event["type"] == "assistant"
            && usage["input_tokens"].is_u64()
            && message["model"] != "<synthetic>"
            && message["id"]
                .as_str()
                .is_none_or(|id| self.messages.insert(id.to_owned()))
        {
            let usage = counts(usage);
            self.metrics.request(Some(usage.input_tokens));
            self.assistant.add(usage);
        }
    }

    fn measurement(&self) -> Option<MeasuredUsage> {
        (self.result.is_some() || self.metrics.steps.is_some()).then(|| MeasuredUsage {
            usage: self.result.unwrap_or(self.assistant),
            metrics: self.metrics,
            totals: None,
        })
    }
}

fn counts(usage: &Value) -> Usage {
    let cached = tokens(usage, "cache_read_input_tokens");
    Usage {
        input_tokens: tokens(usage, "input_tokens")
            .saturating_add(tokens(usage, "cache_creation_input_tokens"))
            .saturating_add(cached),
        cached_tokens: cached,
        output_tokens: tokens(usage, "output_tokens"),
    }
}

/// Session support of `roomia lead claude` (`leaders::support`). Checked against Claude Code
/// 2.1.337's `--help`, its CLI reference and status line docs: `--session-id <uuid>` sets the id
/// at start, `--resume <id>` resumes, `--fork-session` with `--resume` branches; the binary
/// refuses `--session-id` with `--resume` unless `--fork-session` is also given. The status line
/// input carries `session_id`, so `/clear` and `/resume` inside the session are reported when
/// roomia's status line is set up.
pub const LEAD_SESSIONS: crate::leaders::SessionSupport = crate::leaders::SessionSupport {
    sets_session_id: true,
    resume_by_id: true,
    resume_picker: false,
    fork_by_id: true,
    fork_picker: false,
    checked: "Claude Code 2.1.337 --help and docs",
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        quota::{Reading, read_claude_cached},
        roles::{Assignment, Policy},
    };

    #[cfg(target_os = "linux")]
    #[test]
    fn claude_sandbox_binds_its_cache_temp_dir_writable_and_other_agents_do_not() -> Result<()> {
        use crate::platform::{HomeMounts, SandboxHome, SandboxPolicy};
        use std::ffi::OsStr;

        let fixture = tempfile::tempdir()?;
        let home = fixture.path().join("home");
        fs::create_dir(&home)?;
        let room = Room::init(fixture.path().join("project"))?;
        let workspace = roomia_platform::fs::canonicalize(room.workspace())?;
        let routing = room.path().join("routing.toml");
        let role = role(&room, "claude", Some("senior"))?;
        let mounts = |dirs: &[PathBuf]| {
            crate::platform::linux::sandbox_command(
                room.path(),
                &workspace,
                SandboxPolicy {
                    routing: &routing,
                    role: Some(&role),
                    hooks: None,
                    native: true,
                    keyring: false,
                    cli: None,
                },
                HomeMounts {
                    home: &home,
                    mode: SandboxHome::HideSecrets,
                    hide: &[],
                },
                dirs,
            )
        };

        let global = home.join(".claude.json");
        let _ = fs::remove_file(&global);
        let claude = state_dirs_with(&home, None)?;
        let tmp = cache_tmp_dir_with(&home, None)?;
        assert!(claude.contains(&tmp));
        // A missing global file is made, so Claude never takes `.claude/.config.json` for it; an
        // existing one is left as it is.
        assert_eq!(fs::read_to_string(&global)?, "{}\n");
        assert!(claude.contains(&roomia_platform::fs::canonicalize(&global)?));
        fs::write(&global, "{\"theme\":\"dark\"}")?;
        state_dirs_with(&home, None)?;
        assert_eq!(fs::read_to_string(&global)?, "{\"theme\":\"dark\"}");
        let wrapper = mounts(&claude)?;
        let args: Vec<_> = wrapper.get_args().collect();
        assert!(
            args.windows(3)
                .any(|mount| mount == [OsStr::new("--bind"), tmp.as_os_str(), tmp.as_os_str()]),
            "{args:?}"
        );

        let other = crate::platform::native_state("codex", &home)?;
        let wrapper = mounts(&other)?;
        let args: Vec<_> = wrapper.get_args().collect();
        assert!(
            args.windows(2)
                .any(|mount| mount == [OsStr::new("--tmpfs"), tmp.as_os_str()]),
            "{args:?}"
        );
        assert!(
            !args
                .windows(2)
                .any(|mount| mount == [OsStr::new("--bind"), tmp.as_os_str()]),
            "{args:?}"
        );

        // XDG_CACHE_HOME, when absolute, chooses the folder instead of ~/.cache.
        let xdg = fixture.path().join("xdg-cache");
        assert_eq!(
            cache_tmp_dir_with(&home, Some(xdg.clone()))?,
            roomia_platform::fs::canonicalize(xdg.join("claude-tmp"))?
        );
        Ok(())
    }

    /// A claude role as a call gets it, with the senior role switched on whatever the
    /// platform's default, and routing.toml raising the ceiling to senior (no agent is senior
    /// by default).
    fn role(room: &Room, agent: &str, name: Option<&str>) -> Result<crate::roles::Resolved> {
        let mut policy = Policy::load(room)?;
        policy.senior = true;
        policy.trusted = true;
        let senior = Assignment::take(&mut toml::from_str("role = 'senior'")?)?;
        policy.resolve(room, agent, "claude", &senior, name, false)
    }

    #[test]
    fn roles_without_a_shell_do_not_expose_bash() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        for name in ["intern", "junior"] {
            let role = role(&room, "claude", Some(name))?;
            let cmd = Claude::default().headless_cmd(
                &room,
                &SessionRun::default(),
                "prompt",
                Some(&role),
                true,
            );
            let args: Vec<_> = cmd.get_args().map(|arg| arg.to_str().unwrap()).collect();
            assert!(!args.contains(&"--allowedTools"), "{name}");
            assert!(
                args.windows(2).any(|pair| pair[0] == "--disallowedTools"
                    && pair[1].split(',').any(|tool| tool == "Bash")),
                "{name}"
            );
        }
        Ok(())
    }

    #[test]
    fn workspace_seniors_get_only_the_cargo_verification_allowlist() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        for agent in ["claude", "claude2"] {
            let role = role(&room, agent, Some("senior"))?;
            let cmd = Claude::default().headless_cmd(
                &room,
                &SessionRun::default(),
                "prompt",
                Some(&role),
                true,
            );
            let args: Vec<_> = cmd.get_args().map(|arg| arg.to_str().unwrap()).collect();
            let optional = Claude::default().headless_cmd(
                &room,
                &SessionRun::default(),
                "prompt",
                Some(&role),
                false,
            );
            assert!(!optional.get_args().any(|arg| arg == "--allowedTools"));
            let allowed = args
                .windows(2)
                .find(|pair| pair[0] == "--allowedTools")
                .unwrap()[1];
            assert_eq!(
                allowed.split(',').take(4).collect::<Vec<_>>(),
                [
                    "Bash(cargo test *)",
                    "Bash(cargo build *)",
                    "Bash(cargo clippy *)",
                    "Bash(cargo fmt *)"
                ]
            );
            assert!(args.windows(2).any(|pair| {
                pair == ["--disallowedTools", "Agent,Task,mcp__roomia__call_agent"]
            }));
            let prompt = args.last().unwrap();
            assert!(prompt.contains("one per tool call"));
            assert!(prompt.contains("Use no `cd` or `&&`."));
            assert!(prompt.contains("`cargo fmt` takes no target dir."));
            assert!(!prompt.contains("/var/tmp/<name>"));
            assert!(!prompt.contains("/var/tmp/roomia-job-target"));
            assert_eq!(cmd.get_current_dir(), Some(room.workspace().as_path()));
        }
        Ok(())
    }

    #[test]
    fn the_footer_names_where_to_build_for_each_scratch_setting() {
        let disk = build_footer(BuildScratch::Disk, &["CARGO_TARGET_DIR", "GOCACHE"]);
        assert!(disk.contains("checkout's own default folders"));
        assert!(disk.contains("leave `CARGO_TARGET_DIR`, `GOCACHE` unset"));
        assert!(disk.contains("Never build under /tmp or /var/tmp"));
        assert!(!disk.contains("already set"));
        let none = build_footer(BuildScratch::Disk, &[]);
        assert!(none.contains("checkout's own default folders"));
        assert!(!none.contains("unset"));

        let ram = build_footer(BuildScratch::Ram(2048), &["CARGO_TARGET_DIR", "GOCACHE"]);
        assert!(ram.contains("`CARGO_TARGET_DIR`, `GOCACHE` are already set"));
        assert!(ram.contains("2048 MB"));
        assert!(ram.contains("leave them"));
        assert!(!ram.contains("default folders"));
        assert!(build_footer(BuildScratch::Ram(1), &["CCACHE_DIR"]).contains("is already set"));
        assert_eq!(build_footer(BuildScratch::Ram(1), &[]), "");
    }

    #[test]
    fn cargo_allowlist_includes_only_supported_environment_prefixes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let role = role(&room, "claude", Some("senior"))?;
        let cmd = Claude::default().headless_cmd(
            &room,
            &SessionRun::default(),
            "prompt",
            Some(&role),
            true,
        );
        let args: Vec<_> = cmd.get_args().map(|arg| arg.to_str().unwrap()).collect();
        let allowed = args
            .windows(2)
            .find(|pair| pair[0] == "--allowedTools")
            .unwrap()[1];
        assert_eq!(
            allowed.split(',').skip(4).collect::<Vec<_>>(),
            [
                "Bash(CARGO_TARGET_DIR=* cargo test *)",
                "Bash(CARGO_TARGET_DIR=* cargo build *)",
                "Bash(CARGO_TARGET_DIR=* cargo clippy *)",
                "Bash(CARGO_TARGET_DIR=* cargo fmt *)",
                "Bash(RUSTFLAGS=* cargo test *)",
                "Bash(RUSTFLAGS=* cargo build *)",
                "Bash(RUSTFLAGS=* cargo clippy *)",
                "Bash(RUSTFLAGS=* cargo fmt *)",
            ]
        );
        assert!(
            args.last()
                .unwrap()
                .contains("`CARGO_TARGET_DIR=value` or `RUSTFLAGS=value`")
        );
        Ok(())
    }

    #[test]
    fn read_only_senior_denies_edit_tools_and_keeps_bash() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let mut role = role(&room, "claude", None)?;
        assert_eq!(role.name, "senior");
        role.capabilities.restrict_to_read_only();
        let cmd = Claude::default().headless_cmd(
            &room,
            &SessionRun::default(),
            "prompt",
            Some(&role),
            true,
        );
        let args: Vec<_> = cmd.get_args().map(|arg| arg.to_str().unwrap()).collect();
        let denied = args
            .windows(2)
            .find(|pair| pair[0] == "--disallowedTools")
            .unwrap()[1]
            .split(',')
            .collect::<Vec<_>>();
        assert!(
            ["Edit", "Write", "NotebookEdit"]
                .iter()
                .all(|tool| denied.contains(tool))
        );
        assert!(!denied.contains(&"Bash"));
        assert!(!args.contains(&"--allowedTools"));
        Ok(())
    }

    #[test]
    fn cargo_allowlist_respects_role_restrictions() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        for (name, read_only, shell_disabled) in [
            ("junior", false, true),
            ("intern", false, true),
            ("senior", true, false),
        ] {
            let mut role = role(&room, "claude", Some(name))?;
            if read_only {
                role.capabilities.restrict_to_read_only();
            }
            let cmd = Claude::default().headless_cmd(
                &room,
                &SessionRun::default(),
                "prompt",
                Some(&role),
                true,
            );
            let args: Vec<_> = cmd.get_args().map(|arg| arg.to_str().unwrap()).collect();
            assert!(!args.contains(&"--allowedTools"), "{name}");
            assert_eq!(
                args.windows(2).any(|pair| {
                    pair[0] == "--disallowedTools" && pair[1].split(',').any(|tool| tool == "Bash")
                }),
                shell_disabled,
                "{name}"
            );
        }
        Ok(())
    }

    #[test]
    fn reply_reports_denied_cargo_checks_without_echoing_shell_input() -> Result<()> {
        let result = json!({
            "type": "result",
            "result": "Edited the source.",
            "session_id": "session-1",
            "permission_denials": [
                {"tool_name": "Bash", "tool_input": {"command": "cargo test --workspace"}},
                {"tool_name": "Bash", "tool_input": {"command": "cargo test -p project"}},
                {"tool_name": "Bash", "tool_input": {"command": "cd app && TMPDIR=/var/tmp cargo clippy --all-targets -- -D warnings && cargo fmt"}},
                {"tool_name": "Bash", "tool_input": {"command": "cargo build-other"}},
                {"tool_name": "Bash", "tool_input": {"command": "git init"}},
                {"tool_name": "Write", "tool_input": {"command": "cargo fmt"}},
                {"tool_name": "Bash", "tool_input": {}}
            ]
        });
        let reply = parse(&serde_json::to_vec(&result)?)?;
        assert_eq!(
            reply.text,
            "Claude denied permission for cargo test, cargo clippy, cargo fmt.\nEdited the source."
        );
        let result = reply.result("claude", &Config::default());
        assert_eq!(
            result["verification_denials"],
            json!(["cargo test", "cargo clippy", "cargo fmt"])
        );
        Ok(())
    }

    #[test]
    fn shell_commands_come_from_bash_tool_calls() -> Result<()> {
        let reply = parse(br#"{"type":"system","subtype":"init","session_id":"session-1"}
{"type":"assistant","message":{"id":"msg-1","content":[{"type":"text","text":"Formatting"},{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"cargo fmt --all"}}]}}
{"type":"assistant","message":{"id":"msg-2","content":[{"type":"tool_use","id":"t2","name":"Read","input":{"file_path":"src/lib.rs"}},{"type":"tool_use","id":"t3","name":"Bash","input":{"command":"git push origin main"}}]}}
{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"Bash ok"}]}}
{"type":"result","result":"Done","num_turns":2,"usage":{"input_tokens":4,"output_tokens":8}}
"#)?;
        let ran = reply.shell_commands.unwrap();
        assert_eq!(ran, ["cargo fmt --all", "git push origin main"]);
        let patterns = ["cargo fmt*".to_owned(), "git log*".to_owned()];
        let found = crate::expected_shell::deviations(&patterns, &ran).unwrap();
        assert_eq!(found.count, 1);
        assert_eq!(found.commands, ["git push origin main"]);
        Ok(())
    }

    #[test]
    fn counts_distinct_model_messages_with_cached_and_new_input() -> Result<()> {
        let reply = parse(br#"{"type":"system","subtype":"init","session_id":"session-1"}
{"type":"assistant","message":{"id":"msg-1","usage":{"input_tokens":2,"cache_read_input_tokens":9444,"cache_creation_input_tokens":16763}}}
{"type":"assistant","message":{"id":"msg-1","usage":{"input_tokens":2,"cache_read_input_tokens":9444,"cache_creation_input_tokens":16763}}}
{"type":"assistant","message":{"id":"synthetic","model":"<synthetic>","usage":{"input_tokens":0}}}
{"type":"assistant","message":{"id":"msg-2","usage":{"input_tokens":2,"cache_read_input_tokens":17557,"cache_creation_input_tokens":8699}}}
{"type":"result","result":"Done","num_turns":2,"usage":{"input_tokens":4,"cache_read_input_tokens":27001,"cache_creation_input_tokens":25462,"output_tokens":8}}
"#)?;
        assert_eq!(
            reply.metrics,
            CallMetrics {
                context_start: Some(26209),
                context_end: Some(26258),
                steps: Some(2)
            }
        );
        assert_eq!(reply.usage.input_tokens, 52467);
        assert_eq!(reply.usage.cached_tokens, 27001);
        assert_eq!(reply.text, "Done");
        Ok(())
    }

    #[test]
    fn builds_headless_args_with_extra_options_and_effort() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let config = Config {
            args: vec!["--add-dir".into(), "some folder".into()],
            model: Some("provider/model".into()),
            effort: Some(crate::adapter::Effort::Xhigh),
            ..Config::default()
        };
        let session = SessionRun {
            resume: Some("session".into()),
            ..SessionRun::default()
        };
        let cmd = Claude(config).headless_cmd(&room, &session, "prompt", None, true);
        let args: Vec<_> = cmd.get_args().collect();
        let expected = &[
            "--add-dir",
            "some folder",
            "--model",
            "provider/model",
            "--effort",
            "xhigh",
            "--output-format",
            "stream-json",
            "--verbose",
            "-p",
            "prompt",
        ];
        assert_eq!(&args[args.len() - expected.len()..], expected);
        Ok(())
    }

    #[test]
    fn called_agents_leave_out_the_users_claude_md_and_auto_memory() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let home = dir.path().join("home");
        let user = home.join(".claude");
        fs::create_dir_all(&user)?;
        let mut config = Config {
            home,
            config_dir: Some(user.clone()),
            worker: Some(crate::worker_folders::WorkerCall::default()),
            ..Config::default()
        };
        crate::worker_folders::prepare(&mut config, "claude", &room.workspace(), true)?;
        let cmd = Claude(config).headless_cmd(&room, &SessionRun::default(), "prompt", None, true);
        assert!(cmd.get_envs().any(|(key, value)| {
            key == "CLAUDE_CODE_DISABLE_AUTO_MEMORY" && value == Some("1".as_ref())
        }));
        let args: Vec<_> = cmd.get_args().map(|arg| arg.to_str().unwrap()).collect();
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--setting-sources", "user,project,local"])
        );
        assert_eq!(args.iter().filter(|arg| **arg == "--settings").count(), 1);
        let at = args.iter().position(|arg| *arg == "--settings").unwrap();
        let settings: Value = serde_json::from_str(args[at + 1])?;
        let memory = user.join("CLAUDE.md").display().to_string();
        assert_eq!(
            settings["claudeMdExcludes"][0],
            memory.replace('\\', "/").as_str()
        );
        Ok(())
    }

    #[test]
    fn worker_options_come_before_the_routing_args() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let config = Config {
            args: vec!["--routing".into()],
            worker: Some(crate::worker_folders::WorkerCall {
                args: vec!["--worker".into()],
                ..Default::default()
            }),
            ..Config::default()
        };
        let cmd = Claude(config).headless_cmd(&room, &SessionRun::default(), "prompt", None, true);
        let args: Vec<_> = cmd.get_args().map(|arg| arg.to_str().unwrap()).collect();
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--worker", "--routing"])
        );
        Ok(())
    }

    #[test]
    fn refresh_call_is_bare() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            config_dir: Some(dir.path().join("account")),
            ..Config::default()
        };
        let mut cmd = refresh_cmd(&config);
        let probe = adapter::probe_directory(&mut cmd).unwrap();
        let args: Vec<_> = cmd.get_args().map(|arg| arg.to_str().unwrap()).collect();
        for pair in [
            ["--model", "haiku"],
            ["--tools", ""],
            ["--setting-sources", "project"],
            ["-p", "ok"],
        ] {
            assert!(args.windows(2).any(|found| found == pair), "{pair:?}");
        }
        for flag in [
            "--strict-mcp-config",
            "--no-session-persistence",
            "--disable-slash-commands",
        ] {
            assert!(args.contains(&flag), "{flag}");
        }
        assert!(!args.contains(&"--mcp-config") && !args.contains(&"--add-dir"));
        assert_eq!(args.iter().filter(|arg| **arg == "-p").count(), 1);
        assert_eq!(args.last(), Some(&"ok"));
        assert_eq!(cmd.get_current_dir(), Some(probe.path()));
        let account = Some(dir.path().join("account").into_os_string());
        assert!(
            cmd.get_envs()
                .any(|(key, value)| key == "CLAUDE_CONFIG_DIR" && value == account.as_deref())
        );
    }

    #[test]
    fn parses_result_and_caches_rate_event() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let cache = dir.path().join("cache");
        let bytes = br#"
{"type":"system","subtype":"init","session_id":"session-1"}
{"type":"rate_limit_event","rate_limit_info":{"rateLimitType":"five_hour","utilization":0.42}}
{"type":"result","result":"Done","usage":{"input_tokens":10,"cache_read_input_tokens":4,"output_tokens":5}}
"#;
        for event in json_lines(bytes) {
            cache_rate_event(&cache, &event)?;
        }
        let reply = parse(bytes)?;
        assert_eq!(reply.session_id, "session-1");
        assert_eq!(reply.text, "Done");
        assert_eq!(
            reply.usage,
            Usage {
                input_tokens: 14,
                cached_tokens: 4,
                output_tokens: 5
            }
        );
        let quota = read_claude_cached(&cache, room.path(), Utc::now());
        assert_eq!(quota.windows[0].used, Reading::Exact(42.0));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn rejected_five_hour_rate_limit_reports_account_limit_and_marks_partial_work() -> Result<()> {
        use std::os::unix::process::ExitStatusExt;

        let resets_at = 1_796_529_000_i64;
        let expected_reset = DateTime::<Utc>::from_timestamp(resets_at, 0)
            .unwrap()
            .with_timezone(&Local)
            .format("%H:%M")
            .to_string();
        let expected_msg = format!("account limit reached, resets at {expected_reset}");

        let nonzero = |stdout: &[u8]| adapter::Output {
            status: std::process::ExitStatus::from_raw(1 << 8),
            stdout: stdout.to_vec(),
            stderr: Vec::new(),
        };

        for sample in [
            json!({
                "type": "rate_limit_event",
                "rate_limit_info": {
                    "status": "rejected",
                    "rateLimitType": "five_hour",
                    "utilization": 1.0,
                    "resetsAt": resets_at,
                }
            }),
            json!({
                "type": "rate_limit_event",
                "rate_limit_info": {
                    "status": "rejected",
                    "resetsAt": resets_at,
                    "rateLimitType": "five_hour",
                    "overageStatus": "rejected",
                    "unifiedWindows": {
                        "five_hour": {
                            "utilization": 1.02,
                            "resetsAt": resets_at,
                            "status": "rejected",
                        },
                        "seven_day": {
                            "utilization": 0.25,
                            "resetsAt": 1_797_062_400_i64,
                            "status": "allowed",
                        }
                    }
                }
            }),
        ] {
            let line = format!("{sample}\n");
            let mut requests = Requests::default();
            for event in json_lines(line.as_bytes()) {
                requests.observe(&event);
            }
            let error = finish_output(
                &nonzero(line.as_bytes()),
                requests.rejected_five_hour,
                false,
            )
            .unwrap_err();
            assert!(error.is::<QuotaRefused>(), "{error:#}");
            assert!(
                error.to_string().contains(&expected_msg),
                "unexpected message: {error:#}"
            );
        }

        // Allowed events (even with overageStatus "rejected") or utilization < 1 keep normal exit reporting.
        for non_limit in [
            json!({
                "type": "rate_limit_event",
                "rate_limit_info": {
                    "status": "allowed",
                    "rateLimitType": "five_hour",
                    "overageStatus": "rejected",
                    "unifiedWindows": {
                        "five_hour": {"utilization": 0.42, "resetsAt": resets_at, "status": "allowed"}
                    }
                }
            }),
            json!({
                "type": "rate_limit_event",
                "rate_limit_info": {
                    "status": "rejected",
                    "rateLimitType": "five_hour",
                    "utilization": 0.95,
                    "resetsAt": resets_at,
                }
            }),
        ] {
            let line = format!("{non_limit}\n");
            let mut requests = Requests::default();
            for event in json_lines(line.as_bytes()) {
                requests.observe(&event);
            }
            let error = finish_output(
                &nonzero(b"plain stderr failure\n"),
                requests.rejected_five_hour,
                false,
            )
            .unwrap_err();
            assert!(!error.is::<QuotaRefused>(), "{error:#}");
        }

        // Retained worktree + job recording marks the job limit_hit and partial_work with the limit message first.
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let jobs = crate::jobs::Jobs::new(&room);
        let retained = "Job worktree retained at '/var/tmp/wt/checkout' on 'roomia/job/work'.";
        let err = jobs
            .run_sync(
                "claude",
                &Config::default(),
                "implement feature",
                |id| {
                    jobs.record_call(
                        id,
                        Some("session-1"),
                        Some("src/lib.rs".into()),
                        Some(retained.into()),
                        None,
                    )?;
                    let raw: anyhow::Error = QuotaRefused::five_hour(
                        DateTime::<Utc>::from_timestamp(resets_at, 0).unwrap(),
                    )
                    .into();
                    Err::<Turn, _>(crate::adapters::opencode::limit_first(
                        raw.context(
                            "The job changed or created these files before it failed: src/lib.rs",
                        )
                        .context(retained),
                    ))
                },
                |_| json!({}),
            )
            .unwrap_err();
        let rendered = format!("{err:#}");
        assert!(
            rendered.lines().next().unwrap().contains(&expected_msg),
            "{rendered}"
        );
        let status = jobs.status(None)?["jobs"][0].clone();
        let id = status["id"].as_str().unwrap();
        assert_eq!(status["status"], "limit_hit");
        assert_eq!(status["limit_hit"], true);
        assert_eq!(status["partial_work"], true);
        assert_eq!(status["workspace_warning"], retained);
        assert_eq!(status["changes"], "src/lib.rs");

        let failure = jobs.result_with_note(id, None)?;
        assert_eq!(failure["status"], "limit_hit");
        assert_eq!(failure["limit_hit"], true);
        assert_eq!(failure["partial_work"], true);
        assert_eq!(failure["workspace_warning"], retained);
        assert_eq!(failure["changes"], "src/lib.rs");
        assert!(
            failure["error"].as_str().unwrap().contains(&expected_msg),
            "{failure}"
        );
        Ok(())
    }

    /// One job whose Claude CLI is the shell `script`, run through `run_headless` with an idle
    /// limit of `idle` and an exit grace of `grace`. Returns the job's result, its log and how
    /// long the CLI ran.
    #[cfg(target_os = "linux")]
    fn fake_claude_job(
        script: &str,
        idle: Duration,
        grace: Duration,
    ) -> Result<(Value, String, Duration)> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let jobs = crate::jobs::Jobs::new(&room);
        let mut id = String::new();
        let mut elapsed = Duration::ZERO;
        let _ = jobs.run_sync(
            "claude",
            &Config::default(),
            "fake job",
            |job| {
                id = job.to_owned();
                let mut cmd = roomia_platform::shell::posix();
                cmd.args(["-c", script]);
                let limits = ProcessLimits::from(Duration::from_secs(60))
                    .with_grace(idle, grace)
                    .for_cli();
                let mut session = SessionRun {
                    save_to: Some((crate::jobs::Jobs::new(&room), job.to_owned())),
                    ..SessionRun::default()
                };
                let started = std::time::Instant::now();
                let turn = run_headless(cmd, limits, &mut session, |_, _, _| Ok(()));
                elapsed = started.elapsed();
                turn
            },
            |turn| {
                json!({
                    "text": turn.text,
                    "session_id": turn.session_id,
                    "input_tokens": turn.usage.input_tokens,
                    "output_tokens": turn.usage.output_tokens,
                })
            },
        );
        let mut result = jobs.result_with_note(&id, None)?;
        result["status"] = jobs.status(Some(&format!("id {id}")))?["status"].clone();
        let log = fs::read_to_string(jobs.path(&id, "log")?).unwrap_or_default();
        Ok((result, log, elapsed))
    }

    #[cfg(target_os = "linux")]
    const STOPPED: &str = "stopped its process group and kept the result";

    #[cfg(target_os = "linux")]
    #[test]
    fn a_result_ends_the_job_even_when_the_cli_lingers() -> Result<()> {
        let short = Duration::from_millis(300);
        let long = Duration::from_secs(20);
        let init = r#"printf '%s\n' '{"type":"system","subtype":"init","session_id":"s-1"}'"#;
        let success = r#"printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"The answer.","session_id":"s-1","usage":{"input_tokens":5,"output_tokens":2}}'"#;

        // `result: success`, then a long sleep (a background build): done with the text, soon
        // after the grace, not at the idle timeout.
        let (result, log, elapsed) =
            fake_claude_job(&format!("{init}; {success}; /bin/sleep 30"), long, short)?;
        assert_eq!(result["status"], "done", "{result}");
        assert_eq!(result["text"], "The answer.");
        assert_eq!(result["session_id"], "s-1");
        assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
        assert_eq!(log.matches(STOPPED).count(), 1, "{log}");

        // The CLI exits but leaves a background child holding its output open.
        let (result, log, elapsed) = fake_claude_job(
            &format!("{init}; {success}; /bin/sleep 30 & exit 0"),
            long,
            short,
        )?;
        assert_eq!(result["status"], "done", "{result}");
        assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
        assert!(log.contains(STOPPED), "{log}");

        // An idle limit shorter than the grace still finishes with the result, not `timeout`.
        let (result, log, _) =
            fake_claude_job(&format!("{init}; {success}; /bin/sleep 30"), short, long)?;
        assert_eq!(result["status"], "done", "{result}");
        assert!(log.contains(STOPPED), "{log}");

        // A failed result: `failed` with the result's error text.
        let error = r#"printf '%s\n' '{"type":"result","subtype":"error_during_execution","is_error":true,"result":"API Error: overloaded","session_id":"s-1"}'"#;
        let (result, _, elapsed) =
            fake_claude_job(&format!("{init}; {error}; /bin/sleep 30"), long, short)?;
        assert_eq!(result["status"], "failed", "{result}");
        assert!(
            result["error"]
                .as_str()
                .is_some_and(|text| text.contains("API Error: overloaded")),
            "{result}"
        );
        assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");

        // A CLI that exits normally after its result: unchanged, and no stop line in the log.
        let (result, log, _) = fake_claude_job(&format!("{init}; {success}"), long, short)?;
        assert_eq!(result["status"], "done", "{result}");
        assert_eq!(result["text"], "The answer.");
        assert!(!log.contains(STOPPED), "{log}");

        // No result and then silence: still a timeout.
        let (result, log, _) = fake_claude_job(&format!("{init}; /bin/sleep 30"), short, short)?;
        assert_eq!(result["status"], "timeout", "{result}");
        assert!(!log.contains(STOPPED), "{log}");
        Ok(())
    }

    /// A shell command that prints `event` as one stream line.
    #[cfg(target_os = "linux")]
    fn print_line(event: Value) -> String {
        format!("printf '%s\\n' '{event}'")
    }

    #[cfg(target_os = "linux")]
    fn heartbeat(id: &str, tool: &str, elapsed: u64) -> String {
        print_line(json!({
            "type": "tool_progress",
            "tool_use_id": id,
            "tool_name": tool,
            "parent_tool_use_id": "u-1",
            "elapsed_time_seconds": elapsed,
            "heartbeat": true,
        }))
    }

    #[cfg(target_os = "linux")]
    fn message(id: &str, block: Value) -> String {
        print_line(json!({
            "type": "assistant",
            "message": {
                "id": id,
                "content": [block],
                "usage": {"input_tokens": 5, "output_tokens": 2},
            },
        }))
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_stop_hook_that_keeps_running_does_not_hold_the_job() -> Result<()> {
        let grace = Duration::from_secs(3);
        let long = Duration::from_secs(20);
        let init = print_line(json!({"type": "system", "subtype": "init", "session_id": "s-1"}));
        let bash = message(
            "m-1",
            json!({"type": "tool_use", "id": "t-1", "name": "Bash", "input": {"command": "ls"}}),
        );
        let bash_done = print_line(json!({
            "type": "user",
            "message": {"content": [{"type": "tool_result", "tool_use_id": "t-1", "content": "ok"}]},
        }));
        let answer = message("m-2", json!({"type": "text", "text": "The answer."}));
        let early = heartbeat("hook-Stop-u-1-heartbeat-0", "Stop", 1);
        let late = heartbeat("hook-Stop-u-1-heartbeat-1", "Stop", 30);
        let endless = |line: &str| format!("while :; do {line}; /bin/sleep 0.1; done");

        // A final reply, then only Stop heartbeats: done with the reply, its usage and a warning.
        let (result, log, elapsed) = fake_claude_job(
            &format!(
                "{init}; {bash}; {bash_done}; {answer}; {early}; {}",
                endless(&late)
            ),
            long,
            grace,
        )?;
        assert_eq!(result["status"], "done", "{result}");
        assert_eq!(result["text"], "The answer.");
        assert_eq!(result["session_id"], "s-1");
        assert_eq!(result["input_tokens"], 10);
        assert_eq!(result["output_tokens"], 4);
        assert_eq!(result["warnings"], json!([STOP_HOOK_CUT]));
        assert!(elapsed < Duration::from_secs(10), "{elapsed:?}");
        assert!(log.contains("a Stop hook was still running"), "{log}");

        // A tool call is pending, so there is no final reply. The heartbeats are not output
        // either: the idle limit ends the job.
        let idle = Duration::from_secs(1);
        let (result, _, elapsed) =
            fake_claude_job(&format!("{init}; {bash}; {}", endless(&late)), idle, grace)?;
        assert_eq!(result["status"], "timeout", "{result}");
        assert!(result.get("warnings").is_none(), "{result}");
        assert!(elapsed < Duration::from_secs(10), "{elapsed:?}");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_stop_hook_that_ends_may_send_the_agent_back_to_work() -> Result<()> {
        let init = print_line(json!({"type": "system", "subtype": "init", "session_id": "s-1"}));
        let first = message("m-1", json!({"type": "text", "text": "Too early."}));
        let hook = heartbeat("hook-Stop-u-1-heartbeat-0", "Stop", 0);
        let second = message("m-2", json!({"type": "text", "text": "The answer."}));
        let result = print_line(json!({
            "type": "result",
            "is_error": false,
            "result": "The answer.",
            "session_id": "s-1",
            "usage": {"input_tokens": 10, "output_tokens": 4},
        }));
        // The agent stays silent for longer than the grace after the hook ended.
        let (result, log, _) = fake_claude_job(
            &format!("{init}; {first}; {hook}; /bin/sleep 1; {second}; {hook}; {result}"),
            Duration::from_secs(20),
            Duration::from_millis(500),
        )?;
        assert_eq!(result["status"], "done", "{result}");
        assert_eq!(result["text"], "The answer.");
        assert!(result.get("warnings").is_none(), "{result}");
        assert!(!log.contains("a Stop hook was still running"), "{log}");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn heartbeats_of_a_tool_still_count_as_output() -> Result<()> {
        let init = print_line(json!({"type": "system", "subtype": "init", "session_id": "s-1"}));
        let bash = message(
            "m-1",
            json!({"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "x"}}),
        );
        let beat = heartbeat("toolu_1", "Bash", 30);
        let result = print_line(json!({
            "type": "result", "is_error": false, "result": "The answer.", "session_id": "s-1",
        }));
        // Three seconds of heartbeats, twice the idle limit.
        let beats = format!("for i in 1 2 3 4 5 6; do {beat}; /bin/sleep 0.5; done");
        let (result, _, _) = fake_claude_job(
            &format!("{init}; {bash}; {beats}; {result}"),
            Duration::from_millis(1500),
            Duration::from_millis(300),
        )?;
        assert_eq!(result["status"], "done", "{result}");
        assert_eq!(result["text"], "The answer.");
        assert!(result.get("warnings").is_none(), "{result}");
        Ok(())
    }
}
