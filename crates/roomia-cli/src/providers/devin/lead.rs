//! `roomia lead` for Devin: runs the CLI in-process and leaves permission mode to the user's own
//! settings.
//!
//! Devin CLI v3000.3+ reads MCP servers from dedicated `mcp_config.json` files managed by
//! `devin mcp add` rather than from `--config PATH`, so roomia does not edit the user's config.

use std::process::Command;

use anyhow::{Result, bail, ensure};

use crate::lead::{Resume, SessionArgs};

pub(crate) fn configure(cmd: &mut Command) {
    cmd.args(["--process-model", "in-process"]);
}

/// Options of the user's extra arguments that choose the session themselves.
const SESSION_OPTIONS: &[&str] = &["-r", "--resume", "-c", "--continue"];

/// The session part of a Devin launch (`roomia_core::adapters::devin::LEAD_SESSIONS`): nothing for
/// a new session (Devin has no option to pick its id); `--resume ID` to resume; no fork.
pub(crate) fn session(resume: Option<&Resume>, extra: &[String]) -> Result<SessionArgs> {
    let Some(resume) = resume else {
        return Ok(SessionArgs::default());
    };
    if resume.fork {
        bail!("Devin has no option to branch a session");
    }
    // After `--` come positional arguments, not options.
    let chosen = extra.iter().take_while(|arg| *arg != "--").any(|arg| {
        SESSION_OPTIONS
            .iter()
            .any(|option| arg == option || arg.starts_with(&format!("{option}=")))
    });
    ensure!(
        !chosen,
        "--resume cannot be combined with Devin's own session options after --"
    );
    let Some(id) = resume.session.clone() else {
        bail!("Devin needs the session id to resume (roomia lead devin --resume ID)");
    };
    Ok(SessionArgs {
        args: vec!["--resume".into(), id.clone()],
        id: Some(id),
        ..SessionArgs::default()
    })
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use roomia_core::{adapters::devin::CLI, instances::LEADER_VAR};

    use super::*;
    use crate::lead::{
        Lead, command,
        test_support::{args, envs, started},
    };

    #[test]
    fn devin_leads_in_process_without_dangerous_and_keeps_its_own_environment() {
        let home = tempfile::tempdir().unwrap();
        let lead = Lead {
            name: "devin".into(),
            service: "devin".into(),
            dir: None,
            env: Vec::new(),
        };
        let cmd = started(command(
            &lead,
            Path::new("/r/.roomia"),
            Path::new("/bin/roomia"),
            home.path(),
            &["--model".into(), "swe-2-flash".into()],
            false,
            &SessionArgs::default(),
            "run1",
        ));
        assert_eq!(cmd.get_program(), CLI);
        let passed = args(&cmd);
        assert_eq!(
            passed,
            ["--process-model", "in-process", "--model", "swe-2-flash"]
        );
        assert!(
            !passed
                .iter()
                .any(|arg| arg == "--permission-mode" || arg == "dangerous"),
            "{passed:?}"
        );
        let envs = envs(&cmd);
        assert!(envs.contains(&(LEADER_VAR.into(), Some("devin".into()))));
        for other in ["CLAUDE_CONFIG_DIR", "CODEX_HOME", "MCP_TOOL_TIMEOUT"] {
            assert!(
                !envs.iter().any(|(key, _)| key == other),
                "unexpected env {other}"
            );
        }
    }

    #[test]
    fn session_resumes_by_id_and_refuses_fork_and_missing_id() {
        let fresh = session(None, &[]).unwrap();
        assert!(fresh.subcommand.is_empty());
        assert!(fresh.args.is_empty());
        assert_eq!(fresh.id, None);

        let resume = Resume {
            session: Some("marked-article".into()),
            fork: false,
        };
        let resumed = session(Some(&resume), &[]).unwrap();
        assert!(resumed.subcommand.is_empty());
        assert_eq!(resumed.args, ["--resume", "marked-article"]);
        assert_eq!(resumed.id.as_deref(), Some("marked-article"));

        let missing_id = Resume {
            session: None,
            fork: false,
        };
        assert!(session(Some(&missing_id), &[]).is_err());

        for fork_session in [Some("marked-article".into()), None] {
            let err = session(
                Some(&Resume {
                    session: fork_session,
                    fork: true,
                }),
                &[],
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains("no option to branch"), "{err}");
        }
    }

    #[test]
    fn session_options_after_double_dash_are_not_options() {
        let extra = |args: &[&str]| args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
        let resume = Resume {
            session: Some("abc".into()),
            ..Resume::default()
        };
        let resumed = session(Some(&resume), &extra(&["--", "--resume=x"])).unwrap();
        assert_eq!(resumed.args, ["--resume", "abc"]);
        let resumed = session(Some(&resume), &extra(&["--", "-c"])).unwrap();
        assert_eq!(resumed.args, ["--resume", "abc"]);

        for flag in ["-r", "--resume", "--resume=x", "-c", "--continue"] {
            assert!(
                session(Some(&resume), &extra(&[flag, "--"])).is_err(),
                "expected error for {flag}"
            );
        }
    }
}
