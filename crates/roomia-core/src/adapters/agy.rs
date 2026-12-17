use std::{path::Path, process::Command};

use anyhow::{Result, ensure};
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{Value, json};

use crate::{
    adapter::{self, Adapter, Config, Turn, Usage, command, json_lines, spawn, tokens, turn},
    platform::{SandboxHome, SandboxMode},
    quota::{Quota, read_agy, record_agy},
    room::Room,
};

#[derive(Default)]
pub struct Agy(pub Config);

pub(crate) fn leader_session_exists(store: Option<&Path>, id: &str) -> std::io::Result<bool> {
    use std::path::Component;

    let mut components = Path::new(id).components();
    match (store, components.next(), components.next()) {
        (Some(store), Some(Component::Normal(_)), None) => {
            store.join(format!("{id}.db")).try_exists()
        }
        _ => Ok(true),
    }
}

/// Agy models such as `gemini-4-hydrogen-high` carry their effort in the name; agy refuses
/// `--effort` next to one, so the name wins and the flag is dropped.
pub(crate) fn model_names_effort(model: Option<&str>) -> bool {
    model.is_some_and(|model| {
        ["-low", "-medium", "-high", "-xhigh", "-max"]
            .iter()
            .any(|suffix| model.ends_with(suffix))
            || crate::models::split_agy_model(model).is_some()
    })
}

impl Agy {
    fn headless_cmd(
        &self,
        room: &Room,
        session: Option<&str>,
        prompt: &str,
        role: Option<&crate::roles::Resolved>,
    ) -> Command {
        let mut cmd = command(self.name(), &room.workspace());
        if let Some(dir) = room.notes_dir() {
            cmd.arg("--add-dir").arg(dir);
        }
        adapter::add_draft_dir(&mut cmd, room, role);
        if let Some(id) = session {
            cmd.args(["--conversation", id]);
        }
        cmd.args(&self.0.args);
        self.0.model_arg(&mut cmd, "--model");
        if Config::takes_effort("agy", self.0.model.as_deref()) {
            self.0.effort_arg(&mut cmd);
        }
        if let Some(role) = role {
            // The call refuses a tool role outside the sandbox, so the flag only ever runs inside it.
            if role.role > crate::roles::Role::Viewer {
                cmd.arg("--dangerously-skip-permissions");
            }
            let mut denied = Vec::new();
            if role.capabilities.shell != ["*"] {
                denied.push("command(*)");
            }
            if !role.capabilities.delegate {
                denied.push("mcp(roomia/call_agent)");
            }
            if !denied.is_empty() {
                let settings = json!({"permissions":{"deny": denied}}).to_string();
                cmd.args(["--settings", &settings]);
            }
        }
        cmd.args(["--output-format", "stream-json", "-p", prompt]);
        cmd
    }
}

/// The role alone decides the permission flag and the deny rules, so configured args may set neither.
fn check_args(args: &[String]) -> Result<()> {
    for arg in args {
        let flag = arg
            .trim_start_matches('-')
            .split('=')
            .next()
            .unwrap_or_default();
        ensure!(
            !arg.starts_with('-') || !matches!(flag, "dangerously-skip-permissions" | "settings"),
            "agy args cannot set {arg}: roomia sets permissions from the role"
        );
    }
    Ok(())
}

/// A role above intern runs agy with `--dangerously-skip-permissions`, which makes its deny
/// rules unreliable. So it only runs inside the sandbox, and never as junior (no shell is
/// promised there, and only the deny list would enforce it).
pub(crate) fn check_tool_role(
    role: crate::roles::Role,
    sandbox: SandboxMode,
    home: SandboxHome,
) -> Result<()> {
    use crate::roles::Role;
    ensure!(
        role != Role::Contributor,
        "agy cannot run as junior: junior has no shell, and agy needs --dangerously-skip-permissions \
         to use tools headless, which does not guarantee its deny rules; use intern or senior"
    );
    ensure!(
        role == Role::Viewer
            || (sandbox == SandboxMode::Required
                && matches!(home, SandboxHome::HideSecrets | SandboxHome::Private)),
        "agy as {} skips its permission prompts, so it needs the sandbox on and the sandbox home \
         set to hide-secrets or private. For text only, use role: intern and put the input in the prompt",
        role.name()
    );
    Ok(())
}

impl Adapter for Agy {
    fn name(&self) -> &str {
        "agy"
    }

    fn call(&self, room: &Room, prompt: &str) -> Result<Turn> {
        let mut usage = None;
        let mut refused = None;
        let result = adapter::call(
            self.name(),
            room,
            &self.0,
            prompt,
            |room, config, role, session, prompt| {
                check_args(&config.args)?;
                let cmd = Self(config.clone()).headless_cmd(
                    room,
                    session.resume.as_deref(),
                    prompt,
                    Some(role),
                );
                let cmd = adapter::role_command(cmd, self.name(), config, room, role, || {
                    crate::platform::native_state(self.name(), &config.home)
                })?;
                let output = spawn(cmd, config.process_limits().for_cli(), |line| {
                    if let Ok(event) = serde_json::from_slice(line) {
                        observe(session, &event);
                    }
                    Ok(())
                });
                usage = session
                    .measured
                    .map(|sample| sample.usage)
                    .or_else(|| crate::jobs::cli_progress().spawned.then(Usage::default));
                let output = output?;
                let now = Utc::now();
                let stdout = String::from_utf8_lossy(&output.stdout);
                let stderr = String::from_utf8_lossy(&output.stderr);
                // A successful reply can quote an error as ordinary conversation text.
                let parsed = output
                    .status
                    .success()
                    .then(|| parse(&output.stdout, role.role));
                if let Some(Ok(turn)) = parsed {
                    usage = Some(turn.usage);
                    return Ok(turn);
                }
                // A tool's output may itself quote a 429. Only inspect diagnostics and the final envelope.
                let diagnostics = stdout
                    .lines()
                    .filter(|line| {
                        serde_json::from_str::<Value>(line)
                            .ok()
                            .is_none_or(|event| event["event"] != "step_update")
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let message = format!("{stderr}\n{diagnostics}");
                if is_429(&message) {
                    let reset = quota_reset(&message, now);
                    refused = Some(reset);
                    return Err(QuotaRefused(reset).into());
                }
                output.ensure_success("agy")?;
                parsed.expect("successful status")
            },
        );
        if let Some(usage) = usage
            && let Err(error) = record_agy(
                &self.0.home,
                room.path(),
                usage,
                refused,
                self.0.model.as_deref(),
            )
        {
            eprintln!("warning: agy quota not recorded or refreshed: {error:#}");
        }
        result
    }

    fn interactive_cmd(&self, room: &Room) -> Option<Command> {
        let id = room.session(self.name())?;
        let mut cmd = command(self.name(), &room.workspace());
        if let Some(dir) = room.notes_dir() {
            cmd.arg("--add-dir").arg(dir);
        }
        cmd.args(&self.0.args).args(["--conversation", &id]);
        Some(cmd)
    }

    fn quota(&self, room: &Room) -> Quota {
        read_agy(&self.0.home, room.path(), Utc::now())
    }
}

#[derive(Debug)]
pub(crate) struct QuotaRefused(Option<DateTime<Utc>>);

impl std::fmt::Display for QuotaRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(reset) = self.0 {
            return write!(f, "agy quota exhausted until {reset}");
        }
        f.write_str("agy quota exhausted (429)")
    }
}

impl std::error::Error for QuotaRefused {}

// Streaming reports the conversation at init and nests the final JSON envelope
// under result. Keep accepting the single envelope from older recordings.
fn envelope(event: &Value) -> &Value {
    if event["event"] == "result" {
        &event["result"]
    } else {
        event
    }
}

fn counts(usage: &Value) -> Usage {
    Usage {
        input_tokens: tokens(usage, "input_tokens"),
        cached_tokens: tokens(usage, "cache_read_tokens"),
        output_tokens: tokens(usage, "output_tokens"),
    }
}

fn observe(session: &mut adapter::SessionRun, event: &Value) {
    let response = envelope(event);
    session.observe(response, "conversation_id");
    if response["usage"].is_object() {
        session.measured = Some(adapter::MeasuredUsage {
            usage: counts(&response["usage"]),
            metrics: Default::default(),
            totals: None,
        });
    }
}

fn success(response: &Value) -> bool {
    (response["error"].is_null() || response["error"] == "")
        && response["status"]
            .as_str()
            .is_none_or(|status| status.eq_ignore_ascii_case("SUCCESS"))
}

pub(crate) fn event_text(event: &Value) -> Option<&str> {
    let response = envelope(event);
    ((event["event"] == "result" || response["conversation_id"].is_string()) && success(response))
        .then(|| response["response"].as_str())
        .flatten()
}

fn parse(bytes: &[u8], role: crate::roles::Role) -> Result<Turn> {
    let mut initial_id = None;
    let event = json_lines(bytes)
        .inspect(|event| {
            if event["event"] == "init" {
                initial_id = event["conversation_id"].as_str().map(str::to_owned);
            }
        })
        .filter(|event| {
            event["event"] == "result"
                || (event["event"].is_null() && event["conversation_id"].is_string())
        })
        .last()
        .or_else(|| {
            serde_json::from_slice::<Value>(bytes)
                .ok()
                .filter(|event| event["event"].is_null())
        })
        .ok_or_else(|| anyhow::anyhow!("agy did not return a final JSON reply"))?;
    let response = envelope(&event);
    ensure!(success(response), "agy reported a failed turn");
    let text = event_text(&event);
    ensure!(
        role != crate::roles::Role::Viewer || text.is_some_and(|value| !value.trim().is_empty()),
        "agy returned an empty reply. Intern cannot use tools. Retry with role: intern and put the input in the prompt."
    );
    turn(
        response["conversation_id"]
            .as_str()
            .or(initial_id.as_deref()),
        text,
        counts(&response["usage"]),
    )
}

fn is_429(message: &str) -> bool {
    fn status_429(event: &Value) -> bool {
        ["status", "statusCode", "code"]
            .iter()
            .any(|key| event[*key].as_u64() == Some(429) || event[*key].as_str() == Some("429"))
    }
    if json_lines(message.as_bytes()).any(|event| {
        let response = envelope(&event);
        status_429(response)
            || status_429(&response["error"])
            || status_429(&response["error"]["data"])
    }) {
        return true;
    }
    let lower = message.to_ascii_lowercase();
    let status = lower
        .split(|ch: char| !ch.is_ascii_digit())
        .any(|part| part == "429");
    status
        && [
            "quota",
            "resource_exhausted",
            "rate limit",
            "too many requests",
            "http 429",
        ]
        .iter()
        .any(|reason| lower.contains(reason))
}

fn quota_reset(message: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let lower = message.to_ascii_lowercase();
    if let Some((_, suffix)) = lower.split_once("resets in ") {
        let duration = suffix
            .trim_start()
            .split(|ch: char| !ch.is_ascii_alphanumeric())
            .next()?;
        let mut remaining = duration;
        let mut seconds = 0_i64;
        while !remaining.is_empty() {
            let end = remaining.find(|ch: char| !ch.is_ascii_digit())?;
            let amount = remaining[..end].parse::<i64>().ok()?;
            let factor = match remaining.as_bytes()[end] {
                b'd' => 86400,
                b'h' => 3600,
                b'm' => 60,
                b's' => 1,
                _ => return None,
            };
            seconds = seconds.checked_add(amount.checked_mul(factor)?)?;
            remaining = &remaining[end + 1..];
        }
        return now.checked_add_signed(TimeDelta::try_seconds(seconds)?);
    }
    let index = lower.find("resets at ")? + "resets at ".len();
    let reset = message[index..]
        .split_whitespace()
        .next()?
        .trim_end_matches(['.', '"', ',', ')']);
    DateTime::parse_from_rfc3339(reset)
        .ok()
        .map(|time| time.to_utc())
}

/// Session support of `roomia lead agy` (`leaders::support`). Checked against agy 1.5.25's
/// `--help`: `--conversation ID` (alias `--resume`, `-r`) resumes, `--continue` takes the most
/// recent; no option to set the id at start and no fork option.
pub const LEAD_SESSIONS: crate::leaders::SessionSupport = crate::leaders::SessionSupport {
    sets_session_id: false,
    resume_by_id: true,
    resume_picker: false,
    fork_by_id: false,
    fork_picker: false,
    checked: "agy 1.5.25 --help",
};

#[cfg(test)]
mod tests {
    use super::*;

    /// C13: an agy quota refusal is a limit like the other providers' (`limit_hit` before any
    /// work), and a stop at the provider window once the job did work.
    #[test]
    fn agy_quota_refused_is_a_limit() {
        let error = anyhow::Error::new(QuotaRefused(None)).context("the call failed");
        assert!(crate::jobs::is_limit(&error));
        assert!(crate::jobs::Stop::from_error(&error, "agy", false).is_none());
        let stop = crate::jobs::Stop::from_error(&error, "agy", true).expect("a stop");
        assert_eq!(stop.kind, crate::jobs::StopKind::ProviderWindow);
        assert_eq!(stop.account, "agy");
        assert_eq!(stop.reading, "agy quota exhausted (429)");
    }

    #[test]
    fn checks_leader_conversation_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        assert!(!leader_session_exists(Some(dir.path()), "session")?);
        std::fs::write(dir.path().join("session.db"), b"")?;
        assert!(leader_session_exists(Some(dir.path()), "session")?);
        assert!(leader_session_exists(Some(dir.path()), "../escape")?);
        assert!(leader_session_exists(None, "session")?);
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
        let cmd = Agy(config).headless_cmd(&room, Some("session"), "prompt", None);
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
            "-p",
            "prompt",
        ];
        assert_eq!(&args[args.len() - expected.len()..], expected);
        Ok(())
    }

    fn resolved(role: crate::roles::Role, room: &Room) -> Result<crate::roles::Resolved> {
        let capabilities = role.capabilities();
        Ok(crate::roles::Resolved {
            name: role.name().into(),
            role,
            trusted: true,
            senior_enabled: true,
            protection: crate::roles::Protection::new(room, &[], &capabilities)?,
            capabilities,
        })
    }

    #[test]
    fn skip_permissions_only_for_roles_above_intern() -> Result<()> {
        use crate::roles::Role;
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let flag = std::ffi::OsStr::new("--dangerously-skip-permissions");
        let has = |role: Option<Role>| -> Result<bool> {
            let resolved = role.map(|role| resolved(role, &room)).transpose()?;
            let cmd = Agy::default().headless_cmd(&room, None, "prompt", resolved.as_ref());
            Ok(cmd.get_args().any(|arg| arg == flag))
        };
        assert!(has(Some(Role::Operator))?);
        assert!(!has(Some(Role::Viewer))?);
        assert!(!has(None)?);
        Ok(())
    }

    #[test]
    fn a_tool_role_needs_the_sandbox_and_a_hidden_home() {
        use crate::roles::Role;
        let ok = check_tool_role;
        assert!(
            ok(
                Role::Operator,
                SandboxMode::Required,
                SandboxHome::HideSecrets
            )
            .is_ok()
        );
        assert!(ok(Role::Operator, SandboxMode::Required, SandboxHome::Private).is_ok());
        assert!(ok(Role::Operator, SandboxMode::Off, SandboxHome::HideSecrets).is_err());
        assert!(
            ok(
                Role::Operator,
                SandboxMode::BestEffort,
                SandboxHome::Private
            )
            .is_err()
        );
        assert!(ok(Role::Operator, SandboxMode::Required, SandboxHome::Real).is_err());
        assert!(ok(Role::Viewer, SandboxMode::Off, SandboxHome::Real).is_ok());
    }

    #[test]
    fn junior_is_refused_because_it_has_no_shell_to_guarantee() {
        use crate::roles::Role;
        let error = check_tool_role(
            Role::Contributor,
            SandboxMode::Required,
            SandboxHome::Private,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("junior has no shell"));
    }

    #[test]
    fn configured_args_cannot_set_permissions() {
        let check = |arg: &str| check_args(&[arg.to_string()]);
        for bad in [
            "--dangerously-skip-permissions",
            "-settings={}",
            "--settings",
        ] {
            assert!(check(bad).is_err(), "{bad}");
        }
        assert!(check("--sandbox").is_ok());
        assert!(check("settings").is_ok());
    }

    #[test]
    fn drops_effort_when_the_model_name_carries_it() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let config = Config {
            model: Some("gemini-4-hydrogen-high".into()),
            effort: Some(crate::adapter::Effort::High),
            ..Config::default()
        };
        let cmd = Agy(config).headless_cmd(&room, None, "prompt", None);
        let args: Vec<_> = cmd.get_args().collect();
        assert!(args.contains(&std::ffi::OsStr::new("gemini-4-hydrogen-high")));
        assert!(!args.contains(&std::ffi::OsStr::new("--effort")));
        Ok(())
    }

    #[test]
    fn stream_result_can_use_the_init_id_but_cannot_hide_an_error() -> Result<()> {
        use crate::roles::Role;
        let bytes = br#"{"event":"init","conversation_id":"a"}
{"event":"result","result":{"response":"ok"}}"#;
        assert_eq!(parse(bytes, Role::Viewer)?.session_id, "a");
        let error = br#"{"event":"result","result":{"conversation_id":"a","response":"partial","error":{"code":429}}}"#;
        assert!(parse(error, Role::Operator).is_err());
        assert!(event_text(&serde_json::from_slice(error)?).is_none());
        Ok(())
    }

    #[test]
    fn stream_saves_the_id_early_but_only_a_final_answer_can_succeed() -> Result<()> {
        use crate::roles::Role;
        let bytes = br#"{"event":"init","conversation_id":"a"}
{"event":"step_update","step_update":{"text_delta":"partial"}}
{"event":"result","result":{"conversation_id":"a","response":"answer","status":"SUCCESS","usage":{"input_tokens":9}}}"#;
        let mut session = adapter::SessionRun::default();
        let mut events = json_lines(bytes);
        observe(&mut session, &events.next().unwrap());
        assert_eq!(session.observed.as_deref(), Some("a"));
        for event in events {
            observe(&mut session, &event);
        }
        assert_eq!(session.measured.unwrap().usage.input_tokens, 9);
        assert_eq!(parse(bytes, Role::Viewer)?.text, "answer");
        assert!(parse(br#"{"event":"init","conversation_id":"a"}"#, Role::Viewer).is_err());
        let empty = br#"{"event":"result","result":{"conversation_id":"a","response":" "}}"#;
        assert!(
            parse(empty, Role::Viewer)
                .unwrap_err()
                .to_string()
                .contains("put the input in the prompt")
        );
        assert!(parse(empty, Role::Operator).is_err());
        assert!(is_429(
            r#"{"event":"result","result":{"error":{"code":429}}}"#
        ));
        Ok(())
    }

    #[test]
    fn parses_reply_and_quota_error() -> Result<()> {
        let reply = parse(br#"{"conversation_id":"chat-1","status":"SUCCESS","response":"Done","num_turns":2,"usage":{"input_tokens":14,"cache_read_tokens":3,"output_tokens":8}}"#, crate::roles::Role::Viewer)?;
        assert_eq!(reply.session_id, "chat-1");
        assert_eq!(reply.text, "Done");
        assert_eq!(reply.metrics, Default::default());
        // agy's output shows no shell commands: nothing is recorded for its jobs.
        assert_eq!(reply.shell_commands, None);
        assert_eq!(
            reply.usage,
            Usage {
                input_tokens: 14,
                cached_tokens: 3,
                output_tokens: 8
            }
        );
        let now = DateTime::from_timestamp_secs(0).unwrap();
        assert_eq!(
            quota_reset(
                "429 RESOURCE_EXHAUSTED: Quota exhausted. Resets in 163h36m53s.",
                now
            ),
            Some(now + TimeDelta::seconds(163 * 3600 + 36 * 60 + 53))
        );
        Ok(())
    }
}
