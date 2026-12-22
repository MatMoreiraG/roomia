use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use chrono::Utc;

use crate::{
    adapter::{
        self, Adapter, Config, Effort, Turn, Usage, command, json_lines, spawn_checked, turn,
    },
    quota::{
        Quota,
        copilot::{self as ledger, CopilotSettings},
    },
    room::Room,
    route::Settings,
};

const ERROR_PREFIX: &str = "Copilot reported an error";

// A provider refusal can arrive after edits. LimitReached is reserved for
// Roomia's own pre-call checks, which are always safe to retry.
#[derive(Debug)]
pub(crate) struct QuotaRefused(pub(crate) String);

impl std::fmt::Display for QuotaRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "copilot: AI credits are spent ({}). Check quota for the monthly reset or choose another agent.",
            self.0
        )
    }
}

impl std::error::Error for QuotaRefused {}

#[derive(Default)]
pub struct Copilot(pub Config);

pub(crate) fn leader_session_exists(store: Option<&Path>, id: &str) -> std::io::Result<bool> {
    use std::path::Component;

    let mut components = Path::new(id).components();
    match (store, components.next(), components.next()) {
        (Some(store), Some(Component::Normal(id)), None) => {
            store.join(id).join("events.jsonl").try_exists()
        }
        _ => Ok(true),
    }
}

impl Adapter for Copilot {
    fn name(&self) -> &str {
        "copilot"
    }

    fn call(&self, room: &Room, prompt: &str) -> Result<Turn> {
        adapter::call(
            self.name(),
            room,
            &self.0,
            prompt,
            |room, config, role, session, prompt| {
                // A resumed session's record file also holds the earlier turns; count from here.
                let from = session
                    .resume
                    .as_deref()
                    .map_or(0, |id| session_file_len(&config.home, id));
                let cmd = headless_cmd(config, room, session.resume.as_deref(), prompt, role);
                let cmd = adapter::role_command(cmd, self.name(), config, room, role, || {
                    state_dirs(&config.home)
                })?;
                let output = spawn_checked(
                    cmd,
                    config.process_limits().for_cli(),
                    |line| {
                        if let Ok(event) = serde_json::from_slice::<serde_json::Value>(line)
                            && let Some(id) = event["data"]["sessionId"]
                                .as_str()
                                .or_else(|| event["sessionId"].as_str())
                        {
                            session.set_observed(id);
                        }
                        Ok(())
                    },
                    || Ok(()),
                );
                // Timeouts and cancellations still leave measurable session records.
                let output = output.inspect_err(|_| {
                    record_session_usage(&config.home, session, from);
                })?;
                let mut parsed = parse(&output.stdout);
                if let Ok(reply) = &parsed {
                    session.set_observed(&reply.session_id);
                }
                let usage = record_session_usage(&config.home, session, from);
                if let Ok(reply) = &mut parsed {
                    reply.usage = usage;
                }
                // The result event only says "CLI exited with code N"; the reason is on stderr.
                let stderr_line = stderr_error(&output.stderr);
                if let Some(line) = &stderr_line
                    && (!output.status.success() || parsed.is_err())
                    && !parsed.as_ref().is_err_and(|error| {
                        let message = error.to_string();
                        message.starts_with(ERROR_PREFIX)
                            && !message.contains("CLI exited with code")
                    })
                {
                    parsed = Err(anyhow!("{ERROR_PREFIX}: {line}"));
                }
                let limit_text = (parsed.is_err() || !output.status.success())
                    .then(|| {
                        let reported = parsed.as_ref().err().map(ToString::to_string);
                        let stderr = String::from_utf8_lossy(&output.stderr);
                        format!("{} {stderr}", reported.unwrap_or_default())
                    })
                    .filter(|text| ledger::is_limit_text(text));
                let mut entry = ledger_entry(&output.stdout, config, limit_text.is_some());
                entry.exit_code = i64::from(output.status.code().unwrap_or(-1));
                if entry.session.is_empty() {
                    entry.session = session.observed.clone().unwrap_or_default();
                }
                ledger::record(&entry);
                if limit_text.is_some() {
                    let reason = stderr_line
                        .or_else(|| parsed.as_ref().err().map(ToString::to_string))
                        .unwrap_or_else(|| "limit error".into());
                    return Err(QuotaRefused(reason).into());
                }
                output.check_exit("copilot", &parsed, ERROR_PREFIX)?;
                parsed
            },
        )
    }

    fn interactive_cmd(&self, room: &Room) -> Option<Command> {
        let id = room.session(self.name())?;
        let mut cmd = command(self.name(), &room.workspace());
        cmd.args(&self.0.args).args(["--resume", &id]);
        Some(cmd)
    }

    fn quota(&self, room: &Room) -> Quota {
        let settings = Settings::load(room.path())
            .map(|settings| settings.copilot().clone())
            .unwrap_or_default();
        ledger::read(&settings, &self.0.home, Utc::now())
    }
}

fn headless_cmd(
    config: &Config,
    room: &Room,
    session: Option<&str>,
    prompt: &str,
    role: &crate::roles::Resolved,
) -> Command {
    let mut cmd = command("copilot", &room.workspace());
    cmd.args([
        "-p",
        prompt,
        "--output-format",
        "json",
        "--no-ask-user",
        "--allow-all-tools",
    ]);
    let model = config.effective_model("copilot");
    if let Some(model) = &model {
        cmd.args(["--model", model]);
    }
    // The CLI rejects --reasoning-effort for the default "auto" model, so only send it with an explicit model.
    let explicit_model = model.as_deref().is_some_and(|m| m != "auto");
    if let Some(effort) = config.effort.filter(|_| explicit_model) {
        let level = match effort {
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::Xhigh | Effort::Max | Effort::Ultra => "xhigh",
        };
        cmd.args(["--reasoning-effort", level]);
    }
    if let Some(id) = session {
        cmd.args(["--resume", id]);
    }
    cmd.args(&config.args);
    if !role.capabilities.unrestricted_shell() {
        cmd.args(["--deny-tool", "shell"]);
    }
    if role.capabilities.scope() == crate::roles::EditScope::ReadOnly {
        cmd.arg("--deny-tool=write");
    }
    cmd
}

fn record_session_usage(home: &Path, session: &mut adapter::SessionRun, from: u64) -> Usage {
    let resume = session.resume.as_deref();
    let Some(id) = session.observed.as_deref().or(resume) else {
        return Usage::default();
    };
    let offset = if resume == Some(id) { from } else { 0 };
    let usage = session_usage(home, id, offset);
    if usage != Usage::default() {
        session.measured = Some(adapter::MeasuredUsage {
            usage,
            metrics: Default::default(),
            totals: None,
        });
    }
    usage
}

/// The CLI's state folder: `COPILOT_HOME` when the user set it, else `~/.copilot`.
fn state_dir(home: &Path) -> PathBuf {
    crate::platform::user_folder(home, "COPILOT_HOME")
        .map(|dir| roomia_platform::fs::canonicalize(&dir).unwrap_or(dir))
        .unwrap_or_else(|| home.join(".copilot"))
}

fn session_file(home: &Path, id: &str) -> PathBuf {
    state_dir(home)
        .join("session-state")
        .join(id)
        .join("events.jsonl")
}

fn session_file_len(home: &Path, id: &str) -> u64 {
    fs::metadata(session_file(home, id)).map_or(0, |metadata| metadata.len())
}

/// Token counts of one call. The headless stream has none, but Copilot writes a
/// `session.usage_record` per model call into its own session folder. Only those numbers are read,
/// from byte `from` on. Input includes the cached part, as in the other adapters.
fn session_usage(home: &Path, id: &str, from: u64) -> Usage {
    if id.is_empty() || id.contains(['/', '\\']) || id.contains("..") {
        return Usage::default();
    }
    let Ok(bytes) = fs::read(session_file(home, id)) else {
        return Usage::default();
    };
    let start = usize::try_from(from).map_or(bytes.len(), |from| from.min(bytes.len()));
    let mut total = Usage::default();
    for event in json_lines(&bytes[start..]) {
        if event["type"].as_str() != Some("session.usage_record") {
            continue;
        }
        let usage = &event["data"]["usage"];
        total.add(Usage {
            input_tokens: usage["inputTokens"].as_u64().unwrap_or(0),
            cached_tokens: usage["cacheReadTokens"].as_u64().unwrap_or(0),
            output_tokens: usage["outputTokens"].as_u64().unwrap_or(0),
        });
    }
    total
}

/// The writable state of a Copilot call; every other agent's sandbox hides it.
pub(crate) fn state_dirs(home: &Path) -> Result<Vec<PathBuf>> {
    let home = roomia_platform::fs::canonicalize(home).context("could not resolve Copilot home")?;
    let path = state_dir(&home);
    match fs::symlink_metadata(&path) {
        Ok(metadata) => ensure!(
            metadata.is_dir(),
            "Copilot sandbox path must be a directory: {}",
            path.display()
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(&path)?;
        }
        Err(error) => return Err(error.into()),
    }
    // Copilot imports the newest `pkg/<platform>/<version>/index.js` it finds: made empty here so
    // the sandbox binds it read-only before an agent could make one (see `STATE_CODE`).
    crate::platform::make_missing(&path, &["pkg"])?;
    Ok(vec![roomia_platform::fs::canonicalize(&path)?])
}

pub fn quota(room: &Room) -> Quota {
    let settings = Settings::load(room.path())
        .map(|settings| settings.copilot().clone())
        .unwrap_or_default();
    quota_with(&settings)
}

pub fn quota_with(settings: &CopilotSettings) -> Quota {
    ledger::read(settings, &Config::default().home, Utc::now())
}

/// The last `Error:` line the CLI printed on stderr, without colors.
fn stderr_error(stderr: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(stderr);
    let mut plain = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            plain.push(c);
        } else if chars.clone().next() == Some('[') {
            // Skip a color sequence: ESC [ ... letter.
            chars.next();
            for next in chars.by_ref() {
                if next.is_ascii_alphabetic() {
                    break;
                }
            }
        }
    }
    let line = plain
        .lines()
        .rev()
        .find_map(|line| line.trim().strip_prefix("Error:"))?
        .trim();
    (!line.is_empty()).then(|| line.chars().take(400).collect())
}

/// One ledger line from the CLI's final `result` event, falling back to the last usage checkpoint.
fn ledger_entry(stdout: &[u8], config: &Config, limit_hit: bool) -> ledger::Entry {
    let mut entry = ledger::Entry {
        time: Utc::now(),
        model: config
            .effective_model("copilot")
            .unwrap_or_else(|| "auto".into()),
        limit_hit,
        ..ledger::Entry::default()
    };
    let (mut checkpoint_premium, mut checkpoint_nano) = (None, None);
    for event in json_lines(stdout) {
        match event["type"].as_str() {
            Some("session.start") => {
                if let Some(id) = event["data"]["sessionId"].as_str() {
                    id.clone_into(&mut entry.session);
                }
            }
            Some("session.usage_checkpoint") => {
                checkpoint_premium = event["data"]["totalPremiumRequests"]
                    .as_f64()
                    .or(checkpoint_premium);
                checkpoint_nano =
                    ledger::find_number(&event, &["totalNanoAiu"]).or(checkpoint_nano);
            }
            Some("result") => {
                if let (true, Some(id)) = (entry.session.is_empty(), event["sessionId"].as_str()) {
                    id.clone_into(&mut entry.session);
                }
                entry.premium_requests = event["usage"]["premiumRequests"]
                    .as_f64()
                    .unwrap_or_default();
                entry.nano_aiu =
                    ledger::find_number(&event, &["totalNanoAiu"]).map_or(0, |value| value as u64);
                entry.api_ms =
                    ledger::find_number(&event, &["totalApiDurationMs", "apiDurationMs"])
                        .map_or(0, |value| value as u64);
            }
            _ => {}
        }
    }
    if entry.premium_requests == 0.0 {
        entry.premium_requests = checkpoint_premium.unwrap_or_default();
    }
    if entry.nano_aiu == 0 {
        entry.nano_aiu = checkpoint_nano.map_or(0, |value| value as u64);
    }
    entry
}

fn parse(bytes: &[u8]) -> Result<Turn> {
    let mut session = None;
    let mut text = Vec::new();
    let mut premium = None;
    let mut result_premium = None;
    for event in json_lines(bytes) {
        match event["type"].as_str() {
            Some("session.start") => {
                session = event["data"]["sessionId"].as_str().map(str::to_owned);
            }
            Some("assistant.message") => {
                let tool_requests = event["data"]["toolRequests"].as_array();
                if tool_requests.is_none_or(|tools| tools.is_empty())
                    && let Some(content) = event["data"]["content"].as_str()
                {
                    text.push(content.to_owned());
                }
                if event["data"]["phase"].as_str() == Some("final_answer")
                    && let Some(content) = event["data"]["content"].as_str()
                {
                    text.clear();
                    text.push(content.to_owned());
                }
            }
            Some("session.usage_checkpoint") => {
                if let Some(total) = event["data"]["totalPremiumRequests"].as_u64() {
                    premium = Some(total);
                }
            }
            Some("model.call_final_result")
                if event["data"]["result"]
                    .as_str()
                    .is_some_and(|result| result != "success") =>
            {
                let message = event["data"]["error"]
                    .as_str()
                    .or_else(|| event["data"]["result"].as_str())
                    .unwrap_or("model call failed");
                bail!("{ERROR_PREFIX}: {message}");
            }
            Some("result") => {
                session = session.or_else(|| event["sessionId"].as_str().map(str::to_owned));
                result_premium = event["usage"]["premiumRequests"].as_u64();
                if event["exitCode"].as_i64().is_some_and(|code| code != 0) {
                    bail!("{ERROR_PREFIX}: CLI exited with code {}", event["exitCode"]);
                }
            }
            _ => {}
        }
    }
    let premium = result_premium.or(premium).unwrap_or(0);
    let text = (!text.is_empty()).then(|| text.join("\n"));
    let mut reply = turn(session.as_deref(), text.as_deref(), Usage::default())?;
    let nano = ledger_entry(bytes, &Config::default(), false).nano_aiu;
    reply.cost_note = Some(format!(
        "premium requests: {premium}, AI credits: {:.2}",
        nano as f64 / 1e9
    ));
    Ok(reply)
}

/// Session support of `roomia lead copilot` (`leaders::support`). Checked against GitHub
/// Copilot CLI 1.0.118's `--help`: `--session-id <id>` sets the UUID of a new session (or resumes
/// one), `--resume <id>` resumes; no fork option.
pub const LEAD_SESSIONS: crate::leaders::SessionSupport = crate::leaders::SessionSupport {
    sets_session_id: true,
    resume_by_id: true,
    resume_picker: false,
    fork_by_id: false,
    fork_picker: false,
    checked: "Copilot CLI 1.0.118 --help",
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_headless_args_session_model_and_effort() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let config = Config {
            model: Some("gpt-5".into()),
            effort: Some(Effort::Max),
            args: vec!["--fixture".into()],
            ..Config::default()
        };
        let mut policy = crate::roles::Policy::load(&room)?;
        policy.senior = true;
        // Copilot's highest role is junior, which has no shell.
        let junior = policy.resolve(
            &room,
            "copilot",
            "copilot",
            &Default::default(),
            None,
            false,
        )?;
        assert_eq!(junior.name, "junior");
        let cmd = headless_cmd(&config, &room, None, "prompt", &junior);
        let args: Vec<_> = cmd.get_args().collect();
        assert!(args.windows(2).any(|pair| pair == ["--deny-tool", "shell"]));
        // Senior, approved by the user for this call, keeps it.
        let mut role = policy.resolve(
            &room,
            "copilot",
            "copilot",
            &Default::default(),
            Some("senior"),
            true,
        )?;
        let cmd = headless_cmd(&config, &room, Some("session-1"), "prompt", &role);
        let args: Vec<_> = cmd.get_args().collect();
        assert!(args.windows(2).any(|pair| pair == ["-p", "prompt"]));
        assert!(
            args.iter()
                .any(|arg| arg.to_str() == Some("--output-format"))
        );
        assert!(args.iter().any(|arg| arg.to_str() == Some("--no-ask-user")));
        assert!(
            args.iter()
                .any(|arg| arg.to_str() == Some("--allow-all-tools"))
        );
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--resume", "session-1"])
        );
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--reasoning-effort", "xhigh"])
        );
        assert!(args.windows(2).any(|pair| pair == ["--model", "gpt-5"]));
        assert!(!args.iter().any(|arg| *arg == "--deny-tool=write"));

        role.capabilities.restrict_to_read_only();
        let cmd = headless_cmd(&config, &room, None, "prompt", &role);
        let args: Vec<_> = cmd.get_args().collect();
        assert!(args.iter().any(|arg| *arg == "--deny-tool=write"));
        assert!(!args.windows(2).any(|pair| pair == ["--deny-tool", "shell"]));
        Ok(())
    }

    #[test]
    fn parses_reply_and_premium_usage() -> Result<()> {
        let out = br#"{"type":"session.start","data":{"sessionId":"copilot-1"}}
{"type":"assistant.message","data":{"content":"Working","toolRequests":[]}}
{"type":"session.usage_checkpoint","data":{"totalPremiumRequests":3}}
{"type":"assistant.message","data":{"content":"Done","phase":"final_answer","toolRequests":[]}}
{"type":"result","sessionId":"copilot-1","exitCode":0,"usage":{"premiumRequests":1}}
"#;
        let reply = parse(out)?;
        assert_eq!(reply.session_id, "copilot-1");
        assert_eq!(reply.text, "Done");
        assert_eq!(reply.usage, Usage::default());
        assert_eq!(
            reply.cost_note.as_deref(),
            Some("premium requests: 1, AI credits: 0.00")
        );
        Ok(())
    }

    #[test]
    fn ledger_entry_reads_credits_from_the_result_and_the_checkpoint() {
        let config = Config::default();
        let out = br#"{"type":"session.start","data":{"sessionId":"s1"}}
{"type":"session.usage_checkpoint","data":{"totalPremiumRequests":2,"totalNanoAiu":1000000000}}
{"type":"result","sessionId":"s1","exitCode":0,"usage":{"premiumRequests":1,"totalNanoAiu":4760000000,"totalApiDurationMs":390000}}
"#;
        let entry = ledger_entry(out, &config, false);
        assert_eq!(
            (entry.session.as_str(), entry.nano_aiu, entry.api_ms),
            ("s1", 4_760_000_000, 390_000)
        );
        assert_eq!(entry.premium_requests, 1.0);
        assert_eq!(entry.model, "auto");
        // Without totals in the result, the last checkpoint is used.
        let out = br#"{"type":"session.usage_checkpoint","data":{"totalPremiumRequests":2,"totalNanoAiu":1500000000}}
{"type":"result","sessionId":"s2","exitCode":1,"usage":{}}
"#;
        let entry = ledger_entry(out, &config, true);
        assert_eq!(
            (entry.nano_aiu, entry.premium_requests),
            (1_500_000_000, 2.0)
        );
        assert!(entry.limit_hit);
        assert_eq!(entry.session, "s2");
    }

    #[test]
    fn stderr_error_line_replaces_the_generic_exit_code() {
        let stderr = b"\x1b[31mwarning\x1b[0m\n  \x1b[1;31mError:\x1b[0m Reasoning effort is not supported for this model\n";
        assert_eq!(
            stderr_error(stderr).as_deref(),
            Some("Reasoning effort is not supported for this model")
        );
        assert_eq!(stderr_error(b"just logs\n"), None);
        assert_eq!(stderr_error(b"Error:   \n"), None);
    }

    #[test]
    fn monthly_credits_are_a_provider_refusal_even_under_context() {
        let error =
            anyhow::Error::new(QuotaRefused("monthly allowance".into())).context("work retained");
        assert!(adapter::provider_refusal(&error).is_some());
        assert!(!error.is::<crate::quota::LimitReached>());
        assert!(crate::jobs::is_limit(&error));
        assert!(format!("{error:#}").contains("monthly reset"));
    }

    #[test]
    fn reports_model_and_exit_errors() {
        let model = br#"{"type":"model.call_final_result","data":{"result":"error","error":"Model unavailable"}}"#;
        assert!(
            parse(model)
                .unwrap_err()
                .to_string()
                .contains("Model unavailable")
        );
        let exit = br#"{"type":"result","sessionId":"copilot-2","exitCode":7,"usage":{"premiumRequests":0}}"#;
        assert!(
            parse(exit)
                .unwrap_err()
                .to_string()
                .contains("Copilot reported")
        );
    }

    #[test]
    fn interrupted_calls_count_only_new_records_even_before_the_first_event() -> Result<()> {
        let home = tempfile::tempdir()?;
        let record = r#"{"type":"session.usage_record","data":{"usage":{"inputTokens":7}}}"#;
        for id in ["old", "new"] {
            let file = session_file(home.path(), id);
            fs::create_dir_all(file.parent().unwrap())?;
            fs::write(file, format!("{record}\n{record}\n"))?;
        }
        let mut session = adapter::SessionRun {
            resume: Some("old".into()),
            ..Default::default()
        };
        let from = record.len() as u64 + 1;
        record_session_usage(home.path(), &mut session, from);
        assert_eq!(session.measured.unwrap().usage.input_tokens, 7);
        session.set_observed("new");
        record_session_usage(home.path(), &mut session, from);
        assert_eq!(session.measured.unwrap().usage.input_tokens, 14);
        Ok(())
    }

    #[test]
    fn reads_tokens_from_the_session_records_of_this_call_only() -> Result<()> {
        let home = tempfile::tempdir()?;
        let dir = home.path().join(".copilot/session-state/s1");
        fs::create_dir_all(&dir)?;
        let record = |input: u64, cached: u64, output: u64| {
            format!(
                "{{\"type\":\"session.usage_record\",\"data\":{{\"usage\":{{\"inputTokens\":{input},\"cacheReadTokens\":{cached},\"outputTokens\":{output},\"reasoningTokens\":5}}}}}}\n"
            )
        };
        let first = format!(
            "{{\"type\":\"assistant.message\"}}\n{}{}",
            record(100, 40, 10),
            record(200, 90, 20)
        );
        fs::write(dir.join("events.jsonl"), &first)?;
        let all = session_usage(home.path(), "s1", 0);
        assert_eq!(
            all,
            Usage {
                input_tokens: 300,
                cached_tokens: 130,
                output_tokens: 30
            }
        );
        let resumed = session_file_len(home.path(), "s1");
        fs::write(
            dir.join("events.jsonl"),
            format!("{first}{}", record(50, 10, 5)),
        )?;
        assert_eq!(
            session_usage(home.path(), "s1", resumed),
            Usage {
                input_tokens: 50,
                cached_tokens: 10,
                output_tokens: 5
            }
        );
        assert_eq!(session_usage(home.path(), "missing", 0), Usage::default());
        assert_eq!(session_usage(home.path(), "../s1", 0), Usage::default());
        Ok(())
    }

    #[test]
    fn quota_uses_configured_home() -> Result<()> {
        const CHILD: &str = "ROOMIA_COPILOT_HOME_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "adapters::copilot::tests::quota_uses_configured_home",
                ])
                .env(CHILD, "1")
                .env_remove("XDG_CACHE_HOME")
                .output()?;
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "stdout: {stdout}\nstderr: {stderr}"
            );
            return Ok(());
        }
        let home = tempfile::tempdir()?;
        let room_dir = tempfile::tempdir()?;
        let room = Room::init(room_dir.path())?;
        let cache_dir = home.path().join(".cache/roomia");
        fs::create_dir_all(&cache_dir)?;
        let now = Utc::now().to_rfc3339();
        fs::write(
            cache_dir.join("copilot-quota.json"),
            serde_json::json!({
                "attempted_at": now,
                "read_at": now,
                "snapshot": {
                    "sku": "pro",
                    "entitlement": 1500.0,
                    "remaining": 1200.0,
                    "unlimited": false,
                    "overage_permitted": false,
                    "overage_count": 0.0,
                    "reset": null,
                    "verified": true
                },
                "unverified": null
            })
            .to_string(),
        )?;
        let config = Config {
            home: home.path().to_path_buf(),
            ..Config::default()
        };
        let quota = Copilot(config).quota(&room);
        assert_eq!(quota.plan.as_deref(), Some("pro"));
        assert_eq!(quota.windows[0].used, crate::quota::Reading::Exact(20.0));
        Ok(())
    }
}
