//! `roomia lead` for agy: before starting agy, keep roomia registered in
//! `~/.gemini/config/mcp_config.json`.

use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::SystemTime,
};

use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::lead::{McpServer, Resume, SessionArgs};

/// Where agy reads its MCP servers (`crates/NOTES.md`, Gemini CLI and Antigravity).
const MCP_CONFIG: &str = ".gemini/config/mcp_config.json";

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

/// Keep roomia registered for this room before agy starts.
pub(crate) fn setup(home: &Path, server: &McpServer) -> Result<()> {
    let file = home.join(MCP_CONFIG);
    let text = match fs::read_to_string(&file) {
        Ok(text) if text.trim().is_empty() => None,
        Ok(text) => Some(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(error).with_context(|| format!("could not read {}", file.display()));
        }
    };
    let mut config = match text {
        Some(text) => serde_json::from_str::<Value>(&text)
            .with_context(|| format!("{} is not valid JSON", file.display()))?,
        None => json!({}),
    };
    let config_object = config
        .as_object_mut()
        .with_context(|| format!("{} must contain a JSON object", file.display()))?;
    let servers = config_object
        .entry("mcpServers")
        .or_insert_with(|| json!({}));
    let servers = servers
        .as_object_mut()
        .with_context(|| format!("{} has a non-object mcpServers value", file.display()))?;
    let entry = json!({
        "command": server.exe, "args": server.args, "env": server.env, "timeoutSeconds": 660,
    });

    if let Some(existing) = servers.get("roomia") {
        if existing.get("args") != Some(&server.args) {
            eprintln!(
                "roomia: replacing agy MCP server for a different room in {}",
                file.display()
            );
        }
        if existing == &entry {
            return Ok(());
        }
    }
    servers.insert("roomia".into(), entry);

    let parent = file
        .parent()
        .with_context(|| format!("{} has no parent directory", file.display()))?;
    fs::create_dir_all(parent).with_context(|| format!("could not create {}", parent.display()))?;
    let mut contents = serde_json::to_vec_pretty(&config)?;
    contents.push(b'\n');
    let mut temporary = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("could not create a temporary file in {}", parent.display()))?;
    temporary
        .write_all(&contents)
        .with_context(|| format!("could not write {}", file.display()))?;
    temporary
        .persist(&file)
        .with_context(|| format!("could not atomically write {}", file.display()))?;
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
