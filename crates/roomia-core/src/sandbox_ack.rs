//! User confirmation for a standing grant to run shell commands without a required sandbox.
//! The app can check a proposed routing and room policy before saving them. Pass the same
//! snapshot to `confirm` that the user saw. A subsequent file edit must match that snapshot.

use std::{collections::BTreeMap, env, path::PathBuf};

use anyhow::{Context, Result, ensure};

use crate::{
    agent_limits, instances, leaders,
    platform::SandboxMode,
    registry,
    roles::{Policy, Role},
    room::Room,
    route::Settings,
    state, trust,
};

fn exposed(agent: &str, routing: &Settings, policy: &Policy, trusted: bool) -> bool {
    if routing.sandbox_mode(agent, trusted) == SandboxMode::Required {
        return false;
    }
    let Some(adapter) = routing.adapter(agent) else {
        return false;
    };
    // These adapters already refuse an unenforced sandbox (Config::check_sandbox_settings).
    // A confirmation cannot lift that restriction or unlock a role the adapter cannot run.
    !matches!(adapter, "agy" | "cursor" | "devin" | "copilot")
        && agent_limits::role_lock(adapter, Role::Operator).is_none()
        && routing
            .authorize_role(policy, agent, adapter, None)
            .is_ok_and(|grant| grant.role == Role::Operator)
}

/// All agents whose effective default role is senior and whose shell can run without
/// a sandbox, in name order. Includes already confirmed agents. No state is read.
pub fn senior_without_sandbox(routing: &Settings, policy: &Policy, trusted: bool) -> Vec<String> {
    routing
        .agents()
        .filter(|agent| exposed(agent, routing, policy, trusted))
        .map(str::to_owned)
        .collect()
}

// Hash the parsed choices before Assignment::take discards the legacy keys. Formatting,
// unrelated settings and other agents are immaterial. The room switch and trust must both
// allow senior for a fingerprint to be used at all.
pub(crate) fn fingerprint(agent: &str, adapter: &str, table: &toml::Table) -> Result<String> {
    let choices = [
        "config_dir",
        "role",
        "default_role",
        "max_role",
        "roles",
        "lock_role",
        "sandbox",
    ]
    .map(|key| table.get(key));
    Ok(state::digest(&serde_json::to_vec(&(
        agent, adapter, choices,
    ))?))
}

type Confirmations = BTreeMap<String, String>;

fn path(room: &Room) -> Result<PathBuf> {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    room.verify_directory()?;
    let dir = state::directory("sandbox-ack")?;
    state::external(&dir, room)?;
    let key = registry::storage_key(&registry::directory()?, room)?;
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    room.verify_directory()?;
    Ok(dir.join(format!("{key}.json")))
}

/// Check a Settings edit or newly loaded files. For a proposed room switch, set
/// `policy.senior` on the loaded policy to the value the user is considering.
pub fn needs_confirmation(
    agent: &str,
    room: &Room,
    routing: &Settings,
    policy: &Policy,
) -> Result<bool> {
    if !exposed(agent, routing, policy, policy.trusted) {
        return Ok(false);
    }
    let fingerprint = routing
        .sandbox_fingerprint(agent)
        .context("missing sandbox settings")?;
    let confirmations: Confirmations = state::read_json(&path(room)?)?;
    Ok(confirmations.get(agent).map(String::as_str) != Some(fingerprint))
}

/// Record the user's explicit confirmation from Settings or the user CLI. Never expose
/// this operation through MCP or anything else a leader or called agent can run.
pub fn confirm(agent: &str, room: &Room, routing: &Settings, policy: &Policy) -> Result<()> {
    confirm_with(agent, room, routing, policy, |key| {
        env::var_os(key).is_some()
    })
}

fn confirm_with(
    agent: &str,
    room: &Room,
    routing: &Settings,
    policy: &Policy,
    present: impl Fn(&str) -> bool,
) -> Result<()> {
    ensure!(
        ![
            instances::LEADER_VAR,
            leaders::RUN_VAR,
            "ROOMIA_ROLE",
            "ROOMIA_JOB"
        ]
        .into_iter()
        .any(present),
        "Only the user can confirm running senior without a sandbox."
    );
    ensure!(
        exposed(agent, routing, policy, policy.trusted) && trust::is_trusted(room)?,
        "{agent} does not need sandbox confirmation in this room."
    );
    let fingerprint = routing
        .sandbox_fingerprint(agent)
        .context("missing sandbox settings")?;
    state::edit_json(&path(room)?, |confirmed: &mut Confirmations| {
        confirmed.insert(agent.to_owned(), fingerprint.to_owned());
        Ok(())
    })
}

/// Used both before queueing a call and when resolving its live settings for execution.
/// A one-off request above a lower ceiling still follows the per-call approval path.
pub fn check_call(
    agent: &str,
    room: &Room,
    routing: &Settings,
    policy: &Policy,
    role: Role,
) -> Result<()> {
    if role != Role::Operator {
        return Ok(());
    }
    let refusal = || {
        format!(
            "Senior call to {agent} refused. This would allow an AI to run shell commands without \
             a sandbox. Confirm in Settings or set sandbox = \"required\" for {agent} in routing.toml."
        )
    };
    let missing = needs_confirmation(agent, room, routing, policy).with_context(refusal)?;
    ensure!(!missing, "{}", refusal());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn trusted_room(dir: &std::path::Path) -> Result<Room> {
        let room = Room::init(dir)?;
        trust::set(&room.workspace(), true)?;
        fs::write(room.path().join("room.toml"), "[roles]\nsenior = true\n")?;
        fs::write(
            room.path().join("routing.toml"),
            "[codex]\nrole = 'senior'\nsandbox = 'off'\n[claude]\nrole = 'senior'\nsandbox = 'best-effort'\n",
        )?;
        Ok(room)
    }

    #[test]
    fn confirmation_is_scoped_to_one_room_agent_and_settings_snapshot() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = trusted_room(&dir.path().join("first"))?;
        let other = trusted_room(&dir.path().join("second"))?;
        let policy = Policy::load(&room)?;
        let routing = Settings::load(room.path())?;
        let needs = |routing: &Settings| needs_confirmation("codex", &room, routing, &policy);
        assert!(needs(&routing)?);
        confirm_with("codex", &room, &routing, &policy, |_| false)?;
        assert!(!needs(&routing)?);
        assert!(needs_confirmation("codex", &other, &routing, &policy)?);
        assert!(needs_confirmation("claude", &room, &routing, &policy)?);
        confirm_with("claude", &room, &routing, &policy, |_| false)?;
        assert!(!needs(&routing)?);
        assert!(!needs_confirmation("claude", &room, &routing, &policy)?);

        let edit = |text| Settings::parse_at(text, room.path());
        assert!(!needs(&edit(
            "[codex]\nweight=1\nsandbox='off'\nrole='senior'"
        )?)?);
        assert!(needs(&edit(
            "[codex]\nrole='senior'\nsandbox='best-effort'"
        )?)?);
        let legacy = edit("[codex]\nroles=['senior']\nsandbox='off'")?;
        assert!(needs(&legacy)?);
        confirm_with("codex", &room, &legacy, &policy, |_| false)?;
        assert!(needs(&routing)?);
        assert!(needs(&edit(
            "[codex]\nroles=['junior','senior']\nsandbox='off'"
        )?)?);
        Ok(())
    }

    #[test]
    fn settings_preview_and_a_room_file_edit_request_the_same_confirmation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = trusted_room(dir.path())?;
        let routing = Settings::load(room.path())?;
        let file = room.path().join("room.toml");
        fs::write(&file, "[roles]\nsenior = false\n")?;
        let mut preview = Policy::load(&room)?;
        assert!(!needs_confirmation("claude", &room, &routing, &preview)?);
        assert!(confirm_with("claude", &room, &routing, &preview, |_| false).is_err());
        preview.senior = true;
        assert!(needs_confirmation("claude", &room, &routing, &preview)?);
        fs::write(file, "[roles]\nsenior = true\n")?;
        assert!(needs_confirmation(
            "claude",
            &room,
            &routing,
            &Policy::load(&room)?
        )?);
        Ok(())
    }

    #[test]
    fn leader_and_called_agents_cannot_record_confirmation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = trusted_room(dir.path())?;
        let routing = Settings::load(room.path())?;
        let policy = Policy::load(&room)?;
        for marker in [
            "ROOMIA_LEADER",
            "ROOMIA_LEADER_RUN",
            "ROOMIA_ROLE",
            "ROOMIA_JOB",
        ] {
            let error =
                confirm_with("codex", &room, &routing, &policy, |key| key == marker).unwrap_err();
            assert!(error.to_string().contains("Only the user"));
        }
        assert!(!path(&room)?.exists());
        Ok(())
    }

    #[test]
    fn unreadable_confirmations_only_block_exposed_senior_calls() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = trusted_room(dir.path())?;
        let routing = Settings::load(room.path())?;
        let policy = Policy::load(&room)?;
        fs::write(path(&room)?, "invalid json")?;
        let check = |routing: &Settings, role| check_call("codex", &room, routing, &policy, role);
        assert!(
            check(&routing, Role::Operator)
                .unwrap_err()
                .to_string()
                .contains("Settings")
        );
        check(&routing, Role::Contributor)?;
        let required =
            Settings::parse_at("[codex]\nrole='senior'\nsandbox='required'", room.path())?;
        check(&required, Role::Operator)?;
        Ok(())
    }

    #[test]
    fn senior_call_rechecks_the_confirmation_after_a_file_edit() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = trusted_room(dir.path())?;
        let policy = Policy::load(&room)?;
        let routing = Settings::load(room.path())?;
        let resolve = |routing: &Settings, requested| {
            routing.resolve_adapter_role(&room, &policy, "codex", "codex", requested, false)
        };
        let error = resolve(&routing, None).unwrap_err().to_string();
        assert!(error.contains("shell commands without a sandbox"));
        assert!(error.contains("Settings") && error.contains("required"));
        confirm_with("codex", &room, &routing, &policy, |_| false)?;
        assert_eq!(resolve(&routing, Some("senior"))?.role, Role::Operator);
        assert_eq!(routing.sandbox_mode("codex", true), SandboxMode::Off);
        fs::write(
            room.path().join("routing.toml"),
            "[codex]\nrole = 'senior'\nsandbox = 'best-effort'\n",
        )?;
        let changed = Settings::load(room.path())?;
        assert!(resolve(&changed, Some("senior")).is_err());
        assert_eq!(changed.sandbox_mode("codex", true), SandboxMode::BestEffort);
        Ok(())
    }
}
