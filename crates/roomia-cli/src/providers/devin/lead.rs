//! `roomia lead` for Devin: runs the CLI in-process and leaves permission mode to the user's own
//! settings.
//!
//! Devin CLI v3000.3+ reads MCP servers from dedicated `mcp_config.json` files instead of
//! `--config`. For this launch only, roomia points `XDG_CONFIG_HOME` at a scratch folder that
//! links the user's config entries through and adds the roomia server to `devin/mcp_config.json`.
//! When the leader exits, [`write_back`] returns what the session replaced or added (an atomic
//! rename turns a link into a real file) to the user's config home; the roomia entry itself is
//! never written back.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::lead::{McpServer, Resume, SessionArgs};

/// Records what the scratch config home mirrors, so [`write_back`] knows where changes go.
const MANIFEST: &str = ".roomia-lead-mirror.json";

/// Attach roomia's MCP server for this launch: `dir` becomes the child's `XDG_CONFIG_HOME` and
/// `source` the user's real config home it mirrors.
pub(crate) fn configure(
    cmd: &mut Command,
    server: &McpServer,
    dir: &Path,
    source: &Path,
) -> Result<()> {
    cmd.args(["--process-model", "in-process"]);
    let snapshot = write_mcp_config(dir, source, server)?;
    write_manifest(dir, source, &snapshot)?;
    cmd.env("XDG_CONFIG_HOME", dir);
    Ok(())
}

fn write_manifest(dir: &Path, source: &Path, snapshot: &Value) -> Result<()> {
    let manifest = json!({
        "source": source,
        "launch_us": unix_micros(SystemTime::now()),
        "mcp_config": snapshot,
    });
    let file = dir.join(MANIFEST);
    fs::write(&file, serde_json::to_vec_pretty(&manifest)?)?;
    // The snapshot can carry the user's own secrets; keep it private.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

#[derive(Deserialize)]
struct Manifest {
    source: PathBuf,
    launch_us: u64,
    /// The user's `devin/mcp_config.json` as it was at launch, so the write-back applies only
    /// what the session changed rather than the user's current file.
    mcp_config: Value,
}

fn unix_micros(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map(|span| span.as_micros() as u64)
        .unwrap_or(0)
}

/// After the leader exits: write back into the user's config home every scratch entry the
/// session replaced (no longer a symlink) or added, so nothing Devin wrote is lost with the
/// scratch folder. Entries still linked, and unchanged copies, are left alone; a user file that
/// changed on disk during the session is never overwritten with an older copy.
pub(crate) fn write_back(dir: &Path) -> Result<()> {
    let manifest_path = dir.join(MANIFEST);
    let Ok(text) = fs::read_to_string(&manifest_path) else {
        return Ok(());
    };
    let manifest: Manifest = serde_json::from_str(&text)
        .with_context(|| format!("{} is not valid JSON", manifest_path.display()))?;
    let source = manifest.source;
    for entry in fs::read_dir(dir)?.flatten() {
        if entry.file_name() == MANIFEST {
            continue;
        }
        sync_entry(
            &entry.path(),
            &source.join(entry.file_name()),
            Path::new(&entry.file_name()),
            manifest.launch_us,
            &manifest.mcp_config,
        )?;
    }
    Ok(())
}

/// Write one scratch entry back to `source`: skip links (edits through them already landed),
/// recurse into real folders, merge `devin/mcp_config.json` server by server, and copy files —
/// unless the user's file changed on disk during the session.
fn sync_entry(
    scratch: &Path,
    source: &Path,
    rel: &Path,
    launch_us: u64,
    mcp_snapshot: &Value,
) -> Result<()> {
    let meta = fs::symlink_metadata(scratch)?;
    if meta.file_type().is_symlink() {
        return Ok(());
    }
    if meta.is_dir() {
        return sync_dir_into(scratch, source, rel, launch_us, mcp_snapshot);
    }
    if rel == Path::new("devin/mcp_config.json") {
        return merge_mcp_config(scratch, source, mcp_snapshot);
    }
    sync_file(scratch, source, launch_us)
}

fn sync_dir_into(
    scratch: &Path,
    source: &Path,
    rel: &Path,
    launch_us: u64,
    mcp_snapshot: &Value,
) -> Result<()> {
    match fs::symlink_metadata(source) {
        Ok(meta) if !meta.is_dir() => {
            eprintln!(
                "roomia: {} is a file in the config home; kept the session's folder at {}",
                source.display(),
                scratch.display()
            );
            return Ok(());
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(source)?;
        }
        Err(error) => {
            return Err(error).with_context(|| format!("could not stat {}", source.display()));
        }
    }
    for entry in fs::read_dir(scratch)?.flatten() {
        sync_entry(
            &entry.path(),
            &source.join(entry.file_name()),
            &rel.join(entry.file_name()),
            launch_us,
            mcp_snapshot,
        )?;
    }
    Ok(())
}

fn sync_file(scratch: &Path, source: &Path, launch_us: u64) -> Result<()> {
    match fs::symlink_metadata(source) {
        Ok(meta) if meta.is_dir() => {
            eprintln!(
                "roomia: {} is a folder in the config home; kept the session's file at {}",
                source.display(),
                scratch.display()
            );
            return Ok(());
        }
        Ok(_) => {
            if same_contents(scratch, source)? {
                return Ok(());
            }
            if changed_since(source, launch_us) {
                eprintln!(
                    "roomia: {} changed while the leader ran; kept the newer file",
                    source.display()
                );
                return Ok(());
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("could not stat {}", source.display()));
        }
    }
    if let Some(parent) = source.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::copy(scratch, source)?;
    Ok(())
}

fn same_contents(left: &Path, right: &Path) -> Result<bool> {
    Ok(fs::read(left)? == fs::read(right)?)
}

/// Whether `path` was modified after the scratch home was built.
fn changed_since(path: &Path, launch_us: u64) -> bool {
    fs::metadata(path)
        .and_then(|meta| meta.modified())
        .map(|modified| unix_micros(modified) > launch_us)
        .unwrap_or(true)
}

/// Merge the session's `devin/mcp_config.json` back: apply only the difference between the
/// launch snapshot and the session's file — servers it added or changed are written, servers it
/// removed are removed — onto the user's current file, so a server the user touched meanwhile is
/// never reverted. The roomia entry is never written, and the user's file stays byte-identical
/// when the session changed nothing.
fn merge_mcp_config(scratch: &Path, source: &Path, snapshot: &Value) -> Result<()> {
    let scratch_config: Value = serde_json::from_slice(&fs::read(scratch)?)
        .context("session mcp_config.json is invalid")?;
    let Some(scratch_servers) = scratch_config.get("mcpServers").and_then(Value::as_object) else {
        return Ok(());
    };
    let launch_servers = snapshot.get("mcpServers").and_then(Value::as_object);

    let mut writes = Vec::new();
    let mut removes = Vec::new();
    for (name, definition) in scratch_servers {
        if name.as_str() == "roomia" {
            continue;
        }
        if launch_servers.and_then(|servers| servers.get(name)) != Some(definition) {
            writes.push((name, definition));
        }
    }
    if let Some(launch) = launch_servers {
        for name in launch.keys() {
            if !scratch_servers.contains_key(name) {
                removes.push(name);
            }
        }
    }
    if writes.is_empty() && removes.is_empty() {
        return Ok(());
    }

    let mut config = match fs::read_to_string(source) {
        Ok(text) if text.trim().is_empty() => json!({}),
        Ok(text) => serde_json::from_str::<Value>(&text)
            .with_context(|| format!("{} is not valid JSON", source.display()))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(error) => {
            return Err(error).with_context(|| format!("could not read {}", source.display()));
        }
    };
    let config_object = config
        .as_object_mut()
        .with_context(|| format!("{} must contain a JSON object", source.display()))?;
    let servers = config_object
        .entry("mcpServers")
        .or_insert_with(|| json!({}));
    let servers = servers
        .as_object_mut()
        .with_context(|| format!("{} has a non-object mcpServers value", source.display()))?;

    let mut changed = false;
    for (name, definition) in writes {
        let baseline = launch_servers.and_then(|servers| servers.get(name));
        if servers.get(name) == baseline {
            servers.insert(name.clone(), definition.clone());
            changed = true;
        } else {
            eprintln!(
                "roomia: MCP server {name} changed in {} while the leader ran; kept the newer version",
                source.display()
            );
        }
    }
    for name in removes {
        let baseline = launch_servers.and_then(|servers| servers.get(name));
        if servers.get(name) == baseline {
            servers.remove(name);
            changed = true;
        } else if servers.contains_key(name) {
            eprintln!(
                "roomia: MCP server {name} changed in {} while the leader ran; kept the newer version",
                source.display()
            );
        }
    }
    if !changed {
        return Ok(());
    }
    let parent = source
        .parent()
        .with_context(|| format!("{} has no parent directory", source.display()))?;
    fs::create_dir_all(parent)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("could not create a temporary file in {}", parent.display()))?;
    temporary.write_all(&serde_json::to_vec_pretty(&config)?)?;
    temporary.write_all(b"\n")?;
    temporary
        .persist(source)
        .with_context(|| format!("could not atomically write {}", source.display()))?;
    Ok(())
}

/// Build `dir` as the child's `XDG_CONFIG_HOME`: link every entry of `source` through, except
/// `devin`, whose `mcp_config.json` is merged with the roomia server. The launch then sees the
/// user's own configuration plus roomia's. Returns the user's `mcp_config.json` as it was, for
/// the write-back's diff.
fn write_mcp_config(dir: &Path, source: &Path, server: &McpServer) -> Result<Value> {
    if let Ok(entries) = fs::read_dir(source) {
        for entry in entries.flatten() {
            if entry.file_name() == "devin" {
                continue;
            }
            link_entry(&entry.path(), &dir.join(entry.file_name()));
        }
    }
    let devin = dir.join("devin");
    fs::create_dir_all(&devin)?;
    if let Ok(entries) = fs::read_dir(source.join("devin")) {
        for entry in entries.flatten() {
            if entry.file_name() == "mcp_config.json" {
                continue;
            }
            link_entry(&entry.path(), &devin.join(entry.file_name()));
        }
    }

    let source_file = source.join("devin/mcp_config.json");
    let mut config = match fs::read_to_string(&source_file) {
        Ok(text) if text.trim().is_empty() => json!({}),
        Ok(text) => serde_json::from_str::<Value>(&text)
            .with_context(|| format!("{} is not valid JSON", source_file.display()))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(error) => {
            return Err(error).with_context(|| format!("could not read {}", source_file.display()));
        }
    };
    let snapshot = config.clone();
    let config_object = config
        .as_object_mut()
        .with_context(|| format!("{} must contain a JSON object", source_file.display()))?;
    let servers = config_object
        .entry("mcpServers")
        .or_insert_with(|| json!({}));
    let servers = servers.as_object_mut().with_context(|| {
        format!(
            "{} has a non-object mcpServers value",
            source_file.display()
        )
    })?;
    let entry = json!({
        "command": server.exe, "args": server.args, "env": server.env,
    });
    if let Some(existing) = servers.get("roomia")
        && existing.get("args") != Some(&server.args)
    {
        eprintln!(
            "roomia: replacing devin MCP server for a different room in {}",
            source_file.display()
        );
    }
    servers.insert("roomia".into(), entry);

    let file = devin.join("mcp_config.json");
    let mut contents = serde_json::to_vec_pretty(&config)?;
    contents.push(b'\n');
    fs::write(&file, &contents)?;
    // The merged file can carry the user's own secrets; keep it private.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600))?;
    }
    Ok(snapshot)
}

/// Link `src` at `dst`, copying when the platform refuses a link. A failure only narrows what
/// the leader sees, so it is reported, not fatal.
fn link_entry(src: &Path, dst: &Path) {
    if let Err(error) = mirror(src, dst) {
        eprintln!(
            "roomia: could not link {} into the leader's config home: {error}",
            src.display()
        );
    }
}

fn mirror(src: &Path, dst: &Path) -> std::io::Result<()> {
    match link(src, dst) {
        Ok(()) => Ok(()),
        Err(_) => copy(src, dst),
    }
}

#[cfg(unix)]
fn link(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(src, dst)
}

#[cfg(windows)]
fn link(src: &Path, dst: &Path) -> std::io::Result<()> {
    if src.is_dir() {
        std::os::windows::fs::symlink_dir(src, dst)
    } else {
        std::os::windows::fs::symlink_file(src, dst)
    }
}

#[cfg(not(any(unix, windows)))]
fn link(_src: &Path, _dst: &Path) -> std::io::Result<()> {
    Err(std::io::Error::other("links are not supported"))
}

fn copy(src: &Path, dst: &Path) -> std::io::Result<()> {
    if src.is_dir() && !src.is_symlink() {
        fs::create_dir_all(dst)?;
        for entry in fs::read_dir(src)?.flatten() {
            copy(&entry.path(), &dst.join(entry.file_name()))?;
        }
        Ok(())
    } else {
        fs::copy(src, dst).map(|_| ())
    }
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
    use std::{fs, path::Path, process::Command};

    use roomia_core::{adapters::devin::CLI, instances::LEADER_VAR, leaders::RUN_VAR};
    use serde_json::json;

    use super::*;
    use crate::lead::{
        Lead, command,
        test_support::{args, envs, started},
    };

    fn server() -> McpServer {
        McpServer {
            exe: "/bin/roomia".into(),
            room: "/r/.roomia".into(),
            args: json!(["--room", "/r/.roomia", "mcp"]),
            env: json!({LEADER_VAR: "devin", RUN_VAR: "run1"}),
        }
    }

    /// A user's config home with one MCP server of their own and a roomia settings folder.
    fn source() -> (tempfile::TempDir, std::path::PathBuf) {
        let home = tempfile::tempdir().unwrap();
        let source = home.path().join("xdg");
        fs::create_dir_all(source.join("devin")).unwrap();
        fs::write(
            source.join("devin/mcp_config.json"),
            r#"{"mcpServers":{"mine":{"command":"echo","args":["x"]}}}"#,
        )
        .unwrap();
        fs::write(source.join("devin/config.json"), "{}").unwrap();
        fs::create_dir_all(source.join("roomia")).unwrap();
        fs::write(source.join("roomia/settings.json"), "{}").unwrap();
        (home, source)
    }

    #[test]
    fn attaches_roomia_mcp_server_for_this_launch_only() {
        let (_home, source) = source();
        let user_file = source.join("devin/mcp_config.json");
        let before = fs::read_to_string(&user_file).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = Command::new(CLI);
        configure(&mut cmd, &server(), dir.path(), &source).unwrap();

        let envs = envs(&cmd);
        assert!(
            envs.contains(&(
                "XDG_CONFIG_HOME".into(),
                Some(dir.path().display().to_string())
            )),
            "{envs:?}"
        );

        let written: Value = serde_json::from_str(
            &fs::read_to_string(dir.path().join("devin/mcp_config.json")).unwrap(),
        )
        .unwrap();
        let servers = written["mcpServers"].as_object().unwrap();
        assert!(
            servers.contains_key("mine"),
            "user server kept: {servers:?}"
        );
        let roomia = &servers["roomia"];
        assert_eq!(roomia["command"], "/bin/roomia");
        assert_eq!(roomia["args"], json!(["--room", "/r/.roomia", "mcp"]));
        assert_eq!(roomia["env"][LEADER_VAR], "devin");
        assert_eq!(roomia["env"][RUN_VAR], "run1");

        // The user's own file is byte-identical; the launch reads a scratch copy.
        assert_eq!(fs::read_to_string(&user_file).unwrap(), before);
        // Other config entries link through, so the launch keeps the user's settings.
        assert!(dir.path().join("devin/config.json").exists());
        assert!(dir.path().join("roomia/settings.json").exists());
    }

    #[test]
    fn mcp_config_survives_a_missing_or_empty_user_file() {
        let empty = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        configure(&mut Command::new(CLI), &server(), dir.path(), empty.path()).unwrap();
        let written: Value = serde_json::from_str(
            &fs::read_to_string(dir.path().join("devin/mcp_config.json")).unwrap(),
        )
        .unwrap();
        assert!(written["mcpServers"].get("roomia").is_some());

        let blank = tempfile::tempdir().unwrap();
        fs::create_dir_all(blank.path().join("devin")).unwrap();
        fs::write(blank.path().join("devin/mcp_config.json"), "  \n").unwrap();
        let dir = tempfile::tempdir().unwrap();
        configure(&mut Command::new(CLI), &server(), dir.path(), blank.path()).unwrap();
        let written: Value = serde_json::from_str(
            &fs::read_to_string(dir.path().join("devin/mcp_config.json")).unwrap(),
        )
        .unwrap();
        assert!(written["mcpServers"].get("roomia").is_some());
    }

    #[test]
    fn devin_leads_in_process_without_dangerous_and_keeps_its_own_environment() {
        let home = tempfile::tempdir().unwrap();
        let context = tempfile::tempdir().unwrap();
        let lead = Lead {
            name: "devin".into(),
            service: "devin".into(),
            dir: None,
            env: roomia_core::adapter::SecretEnv::default(),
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
            Some(context.path()),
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
        assert!(envs.contains(&(
            "XDG_CONFIG_HOME".into(),
            Some(context.path().display().to_string())
        )));
        for other in ["CLAUDE_CONFIG_DIR", "CODEX_HOME", "MCP_TOOL_TIMEOUT"] {
            assert!(
                !envs.iter().any(|(key, _)| key == other),
                "unexpected env {other}"
            );
        }
    }

    #[test]
    fn write_back_returns_replaced_and_new_entries_but_never_roomia() {
        let (_home, source) = source();
        let dir = tempfile::tempdir().unwrap();
        configure(&mut Command::new(CLI), &server(), dir.path(), &source).unwrap();

        // The session replaced a linked file (an atomic rename) and added a folder.
        let config = dir.path().join("devin/config.json");
        assert!(
            fs::symlink_metadata(&config)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        fs::remove_file(&config).unwrap();
        fs::write(&config, "{\"permission_mode\":\"dangerous\"}").unwrap();
        fs::create_dir_all(dir.path().join("newtool/nested")).unwrap();
        fs::write(dir.path().join("newtool/nested/data.json"), "{}").unwrap();

        // The session added and changed MCP servers; roomia's entry stays scratch-only.
        let mcp = dir.path().join("devin/mcp_config.json");
        let mut merged: Value = serde_json::from_str(&fs::read_to_string(&mcp).unwrap()).unwrap();
        merged["mcpServers"]["mine"] = json!({"command": "changed", "args": []});
        merged["mcpServers"]["added"] = json!({"command": "x"});
        fs::write(&mcp, serde_json::to_vec_pretty(&merged).unwrap()).unwrap();

        write_back(dir.path()).unwrap();

        assert_eq!(
            fs::read_to_string(source.join("devin/config.json")).unwrap(),
            "{\"permission_mode\":\"dangerous\"}"
        );
        assert_eq!(
            fs::read_to_string(source.join("newtool/nested/data.json")).unwrap(),
            "{}"
        );
        let back: Value = serde_json::from_str(
            &fs::read_to_string(source.join("devin/mcp_config.json")).unwrap(),
        )
        .unwrap();
        let servers = back["mcpServers"].as_object().unwrap();
        assert!(servers.get("roomia").is_none(), "{servers:?}");
        assert_eq!(servers["mine"]["command"], "changed");
        assert_eq!(servers["added"]["command"], "x");
        assert!(!source.join(MANIFEST).exists());
    }

    #[test]
    fn write_back_leaves_unchanged_files_alone() {
        let (_home, source) = source();
        let dir = tempfile::tempdir().unwrap();
        configure(&mut Command::new(CLI), &server(), dir.path(), &source).unwrap();

        // A copy made when link() fell back, left untouched by the session: identical contents
        // mean no write-back, proven by a read-only user file a write would fail on.
        let config = source.join("devin/config.json");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&config, fs::Permissions::from_mode(0o444)).unwrap();
        }
        let scratch_config = dir.path().join("devin/config.json");
        fs::remove_file(&scratch_config).unwrap();
        fs::copy(&config, &scratch_config).unwrap();
        write_back(dir.path()).unwrap();
        assert_eq!(fs::read_to_string(&config).unwrap(), "{}");
    }

    #[test]
    fn write_back_keeps_a_user_file_changed_during_the_session() {
        let (_home, source) = source();
        let dir = tempfile::tempdir().unwrap();
        configure(&mut Command::new(CLI), &server(), dir.path(), &source).unwrap();

        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(source.join("devin/config.json"), "{\"user\":true}").unwrap();
        let scratch_config = dir.path().join("devin/config.json");
        fs::remove_file(&scratch_config).unwrap();
        fs::write(&scratch_config, "{\"session\":true}").unwrap();

        write_back(dir.path()).unwrap();
        assert_eq!(
            fs::read_to_string(source.join("devin/config.json")).unwrap(),
            "{\"user\":true}"
        );
    }

    /// A config home whose MCP file has two user servers at launch.
    fn source_with_two_servers() -> (tempfile::TempDir, std::path::PathBuf) {
        let (_home, source) = source();
        fs::write(
            source.join("devin/mcp_config.json"),
            r#"{"mcpServers":{"mine":{"command":"echo","args":["x"]},"other":{"command":"other","args":[]}}}"#,
        )
        .unwrap();
        (_home, source)
    }

    fn read_servers(path: &Path) -> serde_json::Map<String, Value> {
        let config: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        config["mcpServers"].as_object().unwrap().clone()
    }

    #[test]
    fn write_back_keeps_a_server_the_user_removed_during_the_session() {
        let (_home, source) = source_with_two_servers();
        let dir = tempfile::tempdir().unwrap();
        configure(&mut Command::new(CLI), &server(), dir.path(), &source).unwrap();

        // The user removed "other" in another terminal; the session never touched the file.
        fs::write(
            source.join("devin/mcp_config.json"),
            r#"{"mcpServers":{"mine":{"command":"echo","args":["x"]}}}"#,
        )
        .unwrap();

        write_back(dir.path()).unwrap();

        let servers = read_servers(&source.join("devin/mcp_config.json"));
        assert!(servers.contains_key("mine"), "{servers:?}");
        assert!(!servers.contains_key("other"), "{servers:?}");
        assert!(!servers.contains_key("roomia"), "{servers:?}");
    }

    #[test]
    fn write_back_keeps_a_server_the_user_changed_during_the_session() {
        let (_home, source) = source_with_two_servers();
        let dir = tempfile::tempdir().unwrap();
        configure(&mut Command::new(CLI), &server(), dir.path(), &source).unwrap();

        // The user changed "other" meanwhile; the session only added a server of its own.
        fs::write(
            source.join("devin/mcp_config.json"),
            r#"{"mcpServers":{"mine":{"command":"echo","args":["x"]},"other":{"command":"user-new","args":[]}}}"#,
        )
        .unwrap();
        let mcp = dir.path().join("devin/mcp_config.json");
        let mut merged: Value = serde_json::from_str(&fs::read_to_string(&mcp).unwrap()).unwrap();
        merged["mcpServers"]["added"] = json!({"command": "x"});
        fs::write(&mcp, serde_json::to_vec_pretty(&merged).unwrap()).unwrap();

        write_back(dir.path()).unwrap();

        let servers = read_servers(&source.join("devin/mcp_config.json"));
        assert_eq!(servers["other"]["command"], "user-new", "{servers:?}");
        assert_eq!(servers["added"]["command"], "x", "{servers:?}");
        assert!(!servers.contains_key("roomia"), "{servers:?}");
    }

    #[test]
    fn write_back_removes_a_server_the_session_removed() {
        let (_home, source) = source_with_two_servers();
        let dir = tempfile::tempdir().unwrap();
        configure(&mut Command::new(CLI), &server(), dir.path(), &source).unwrap();

        // The session ran `devin mcp remove other`; the user file is untouched.
        let mcp = dir.path().join("devin/mcp_config.json");
        let mut merged: Value = serde_json::from_str(&fs::read_to_string(&mcp).unwrap()).unwrap();
        merged["mcpServers"]
            .as_object_mut()
            .unwrap()
            .remove("other");
        fs::write(&mcp, serde_json::to_vec_pretty(&merged).unwrap()).unwrap();

        write_back(dir.path()).unwrap();

        let servers = read_servers(&source.join("devin/mcp_config.json"));
        assert!(servers.contains_key("mine"), "{servers:?}");
        assert!(!servers.contains_key("other"), "{servers:?}");
        assert!(!servers.contains_key("roomia"), "{servers:?}");
    }

    #[test]
    fn write_back_keeps_a_server_the_user_changed_while_the_session_removed_it() {
        let (_home, source) = source_with_two_servers();
        let dir = tempfile::tempdir().unwrap();
        configure(&mut Command::new(CLI), &server(), dir.path(), &source).unwrap();

        fs::write(
            source.join("devin/mcp_config.json"),
            r#"{"mcpServers":{"mine":{"command":"echo","args":["x"]},"other":{"command":"user-new","args":[]}}}"#,
        )
        .unwrap();
        let mcp = dir.path().join("devin/mcp_config.json");
        let mut merged: Value = serde_json::from_str(&fs::read_to_string(&mcp).unwrap()).unwrap();
        merged["mcpServers"]
            .as_object_mut()
            .unwrap()
            .remove("other");
        fs::write(&mcp, serde_json::to_vec_pretty(&merged).unwrap()).unwrap();

        write_back(dir.path()).unwrap();

        let servers = read_servers(&source.join("devin/mcp_config.json"));
        assert_eq!(servers["other"]["command"], "user-new", "{servers:?}");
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
