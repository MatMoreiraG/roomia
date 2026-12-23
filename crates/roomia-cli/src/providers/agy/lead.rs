//! `roomia lead` for agy: before starting agy, keep roomia registered through `agy mcp add`.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::SystemTime,
};

use anyhow::{Context, Result, ensure};

use crate::{
    lead::{McpServer, Resume, SessionArgs},
    mcp::CLIENT_CALL_LIMIT,
};

/// How long agy lets one MCP tool call run.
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

/// Register roomia for this room with `agy mcp add` before agy starts. agy writes its own config
/// (`~/.gemini/config/mcp_config.json`); roomia never opens that file, which may hold other
/// servers' keys. `mcp add` has no timeout option, so agy keeps its three-minute limit on a tool
/// call ([Antigravity MCP](https://antigravity.google/docs/mcp)) and roomia's server is told it.
pub(crate) fn register(mut agy: Command, server: &McpServer) -> Result<()> {
    agy.args(["mcp", "add"]);
    for (key, value) in server.env.as_object().into_iter().flatten() {
        let value = value.as_str().context("MCP server variables are strings")?;
        agy.arg("-e").arg(format!("{key}={value}"));
    }
    agy.arg("-e")
        .arg(format!("{CLIENT_CALL_LIMIT}={TOOL_CALL_SECONDS}"));
    agy.args(["roomia", "--", &server.exe]);
    for arg in server.args.as_array().into_iter().flatten() {
        agy.arg(arg.as_str().context("MCP server arguments are strings")?);
    }
    let output = agy
        .stdin(Stdio::null())
        .output()
        .context("could not run agy mcp add")?;
    ensure!(
        output.status.success(),
        "agy mcp add failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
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
    fn detects_new_conversations() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let before = snapshot_conversations(dir.path());
        fs::write(dir.path().join("new.db"), b"")?;
        assert_eq!(
            detect_session_id(dir.path(), &before).as_deref(),
            Some("new")
        );
        Ok(())
    }

    #[test]
    fn detects_a_modified_conversation_without_new_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("existing.db");
        fs::write(&db, b"")?;
        let before = snapshot_conversations(dir.path());
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(dir.path().join("existing.db-wal"), b"")?;
        assert_eq!(
            detect_session_id(dir.path(), &before).as_deref(),
            Some("existing")
        );
        Ok(())
    }

    #[test]
    fn unchanged_or_missing_store_has_no_detected_conversation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join("existing.db"), b"")?;
        let before = snapshot_conversations(dir.path());
        assert_eq!(detect_session_id(dir.path(), &before), None);

        let missing = dir.path().join("missing");
        assert_eq!(snapshot_conversations(&missing), BTreeMap::new());
        assert_eq!(detect_session_id(&missing, &before), None);
        Ok(())
    }
}
