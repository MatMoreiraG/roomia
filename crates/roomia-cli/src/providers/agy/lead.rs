//! `roomia lead` for agy: before starting agy, keep roomia registered with `agy mcp add`.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::SystemTime,
};

use anyhow::Result;
use roomia_core::{instances::LEADER_VAR, leaders::RUN_VAR};
use serde_json::Value;

use crate::{
    lead::{McpServer, Resume, SessionArgs},
    mcp::CLIENT_CALL_LIMIT,
};

/// agy stops a tool call after three minutes and `mcp add` has no timeout option.
const TOOL_CALL_SECONDS: u64 = 180;

pub(crate) fn session_store(home: &Path) -> PathBuf {
    home.join(".gemini/antigravity-cli/conversations")
}

pub(crate) fn snapshot_conversations(store: &Path) -> BTreeMap<String, SystemTime> {
    let Ok(entries) = fs::read_dir(store) else {
        return BTreeMap::new();
    };
    let mut conversations = BTreeMap::new();
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Some(id) = name.strip_suffix(".db") else {
            continue;
        };
        let db_modified = entry
            .metadata()
            .ok()
            .and_then(|metadata| metadata.modified().ok());
        let wal_modified = fs::metadata(store.join(format!("{id}.db-wal")))
            .ok()
            .and_then(|metadata| metadata.modified().ok());
        if let Some(modified) = db_modified.into_iter().chain(wal_modified).max() {
            conversations.insert(id.to_owned(), modified);
        }
    }
    conversations
}

/// Each card has its own always-on rule so it fits within agy's per-file limit.
pub(crate) fn write_startup_rules(dir: &Path, sections: &[String]) -> Result<()> {
    let rules = dir.join(".agents/rules");
    fs::create_dir_all(&rules)?;
    for (index, section) in sections.iter().enumerate() {
        let contents = format!(
            "---\ntrigger: always_on\ndescription: Roomia startup instructions\n---\n{section}\n"
        );
        fs::write(rules.join(format!("roomia-{index:03}.md")), contents)?;
    }
    Ok(())
}

pub(crate) fn detect_session_id(
    store: &Path,
    before: &BTreeMap<String, SystemTime>,
) -> Option<String> {
    let current = snapshot_conversations(store);
    let newest_new = current
        .iter()
        .filter(|(id, _)| !before.contains_key(id.as_str()))
        .max_by(|(left_id, left_time), (right_id, right_time)| {
            left_time
                .cmp(right_time)
                .then_with(|| left_id.cmp(right_id))
        })
        .map(|(id, _)| id.clone());
    newest_new.or_else(|| {
        current
            .into_iter()
            .filter(|(id, modified)| before.get(id).is_some_and(|previous| modified > previous))
            .max_by_key(|(id, modified)| (*modified, id.clone()))
            .map(|(id, _)| id)
    })
}

/// Keep roomia registered for this room before agy starts, with `agy mcp add` (add or update).
/// agy writes its own MCP config; roomia never opens it, since it can hold other servers' keys.
/// `agy` is the agy command with no arguments yet.
pub(crate) fn setup(mut agy: Command, server: &McpServer) -> Result<()> {
    let args = add_args(server);
    agy.args(&args).stdin(Stdio::null()).stdout(Stdio::null());
    // agy's stderr goes straight to the terminal; roomia does not capture it.
    let failure = match agy.status() {
        Ok(status) if status.success() => return Ok(()),
        Ok(status) => status.to_string(),
        Err(error) => error.to_string(),
    };
    let program = agy.get_program().to_string_lossy().into_owned();
    anyhow::bail!(
        "could not register roomia with agy: `agy mcp add` failed ({failure}). \
         Fix the problem, or run it by hand:\n  {}",
        shown_command(&program, &args)
    )
}

/// `mcp add --env KEY=value ... roomia -- EXE ARGS...`: agy wants its flags before the name, and
/// `--` before a command whose arguments begin with `-`.
fn add_args(server: &McpServer) -> Vec<String> {
    let mut args = vec!["mcp".to_owned(), "add".to_owned()];
    for (key, value) in server.env.as_object().into_iter().flatten() {
        if let Some(value) = value.as_str() {
            args.push("--env".to_owned());
            args.push(format!("{key}={value}"));
        }
    }
    args.push("--env".to_owned());
    args.push(format!("{CLIENT_CALL_LIMIT}={TOOL_CALL_SECONDS}"));
    args.extend(["roomia".to_owned(), "--".to_owned(), server.exe.clone()]);
    let server_args = server.args.as_array().into_iter().flatten();
    args.extend(server_args.filter_map(Value::as_str).map(str::to_owned));
    args
}

/// The command as typed in a shell. Only roomia's own env values are shown; any other could be
/// a secret.
fn shown_command(program: &str, args: &[String]) -> String {
    let mut words = vec![quoted(program)];
    let mut env_value = false;
    for arg in args {
        let hidden = env_value
            .then(|| arg.split_once('='))
            .flatten()
            .filter(|(key, _)| !matches!(*key, LEADER_VAR | RUN_VAR | CLIENT_CALL_LIMIT));
        match hidden {
            Some((key, _)) => words.push(format!("{key}=<value>")),
            None => words.push(quoted(arg)),
        }
        env_value = arg == "--env";
    }
    words.join(" ")
}

/// `word` as one shell word.
fn quoted(word: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_./=:".contains(c);
    if !word.is_empty() && word.chars().all(plain) {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

/// The session part of an agy launch (`roomia_core::adapters::agy::LEAD_SESSIONS`): nothing for
/// a new session (no option to set its id); `--conversation ID` to resume; no fork.
pub(crate) fn session(resume: Option<&Resume>) -> anyhow::Result<SessionArgs> {
    let Some(resume) = resume else {
        return Ok(SessionArgs::default());
    };
    if resume.fork {
        anyhow::bail!("agy has no option to branch a conversation");
    }
    let Some(id) = resume.session.clone() else {
        anyhow::bail!("agy needs the conversation id to resume (roomia lead agy --resume ID)");
    };
    Ok(SessionArgs {
        args: vec!["--conversation".into(), id.clone()],
        id: Some(id),
        ..SessionArgs::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_each_startup_section_as_an_always_on_rule() -> Result<()> {
        let dir = tempfile::tempdir()?;
        write_startup_rules(dir.path(), &["Leader rules".into(), "Agent rules".into()])?;
        let rules = dir.path().join(".agents/rules");
        for (file, text) in [
            ("roomia-000.md", "Leader rules"),
            ("roomia-001.md", "Agent rules"),
        ] {
            let contents = fs::read_to_string(rules.join(file))?;
            assert!(contents.starts_with("---\ntrigger: always_on\n"));
            assert!(contents.ends_with(&format!("---\n{text}\n")));
        }
        Ok(())
    }

    #[test]
    fn detects_only_new_or_modified_conversations() -> Result<()> {
        for (existing, written, expected) in [
            (None, Some("new.db"), Some("new")),
            (
                Some("existing.db"),
                Some("existing.db-wal"),
                Some("existing"),
            ),
            (Some("existing.db"), None, None),
        ] {
            let dir = tempfile::tempdir()?;
            if let Some(file) = existing {
                fs::write(dir.path().join(file), b"")?;
            }
            let before = snapshot_conversations(dir.path());
            if let Some(file) = written {
                std::thread::sleep(std::time::Duration::from_millis(20));
                fs::write(dir.path().join(file), b"")?;
            }
            assert_eq!(
                detect_session_id(dir.path(), &before).as_deref(),
                expected,
                "{existing:?} then {written:?}"
            );
        }

        // A missing store, compared with a snapshot that had a conversation.
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join("existing.db"), b"")?;
        let before = snapshot_conversations(dir.path());
        let missing = dir.path().join("missing");
        assert_eq!(snapshot_conversations(&missing), BTreeMap::new());
        assert_eq!(detect_session_id(&missing, &before), None);
        Ok(())
    }
}
