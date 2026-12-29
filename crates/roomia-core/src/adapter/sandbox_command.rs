use super::{CallTimeout, Config};
use crate::jobs;
use crate::platform;
use crate::platform::HomeMounts;
use crate::platform::SandboxHome;
use crate::platform::SandboxMode;
use crate::platform::SandboxPolicy;
use crate::quota;
use crate::roles;
use crate::roles::Resolved;
use crate::room::Room;
use crate::route::Settings;
use crate::worker_folders;
use anyhow::Context;
use anyhow::Result;
use std::fs;
use std::fs::OpenOptions;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

/// The user's own CLI configuration in the home: folders, and the file [`CLAUDE_JSON`].
const CLI_CONFIG: [&str; 4] = [".claude", CLAUDE_JSON, ".codex", ".agents"];
const CLAUDE_JSON: &str = ".claude.json";

/// What the sandbox binds read-only for the worker part of a call: the global worker folders and,
/// with a worker login, the user's own CLI folders where the sandbox would otherwise leave them
/// writable. That is with the `[sandbox] home` `real`, and on Linux also with `hide-secrets` when
/// the call edits the shared checkout: the whole root is writable there, `~/.agents` is not
/// hidden, and a missing folder could be made. A private home does not show those folders.
pub(crate) fn worker_read_only(
    adapter: &str,
    room: &Room,
    config: &Config,
    role: &Resolved,
) -> Result<Vec<PathBuf>> {
    let mut paths: Vec<_> = worker_folders::global_dir().into_iter().collect();
    if config.worker_login().is_none() {
        return Ok(paths);
    }
    // As in `role_command_with`: an untrusted room doesn't choose the mode.
    let home = if role.trusted {
        crate::call_policy::sandbox_home(room.path())?.0
    } else {
        SandboxHome::HideSecrets
    };
    // As in `linux::native_workspace`.
    let writable_root = cfg!(target_os = "linux")
        && role.protection.isolated.is_none()
        && role.capabilities.scope() == roles::EditScope::Workspace;
    if home == SandboxHome::Real || (home == SandboxHome::HideSecrets && writable_root) {
        let settings = Settings::load(room.path())?;
        let sandbox = settings.sandbox_mode(config.agent(adapter), role.trusted);
        if writable_root
            && platform::effective_sandbox_mode(Some(role), sandbox) != SandboxMode::Off
        {
            reserve_cli_config(&config.home)?;
        }
        let own = CLI_CONFIG
            .into_iter()
            .map(|name| config.home.join(name))
            .chain(quota::primary_dir(adapter))
            .chain(config.account_dir(adapter))
            // One linked to `/dev/null` has nothing to protect, and can't be mounted.
            .filter(|path| !platform::is_device(path));
        paths.extend(own);
    }
    Ok(paths)
}

/// Makes the user's own CLI folders and `~/.claude.json` that are missing in `home`, for a sandbox
/// with a writable root. A mount needs something to cover, and bubblewrap would make it on the
/// host itself, with an empty `.claude.json` that is not valid JSON. Existing ones never change.
fn reserve_cli_config(home: &Path) -> Result<()> {
    for name in CLI_CONFIG {
        let path = home.join(name);
        let made = if name == CLAUDE_JSON {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            roomia_platform::fs::create_private(&mut options)
                .open(&path)
                .and_then(|mut file| std::io::Write::write_all(&mut file, b"{}\n"))
        } else {
            fs::create_dir(&path)
        };
        if let Err(error) = made
            && error.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(error).with_context(|| format!("cannot create {}", path.display()));
        }
        // The agent could make what a broken link points to.
        roomia_platform::fs::canonicalize(&path).with_context(|| {
            format!(
                "cannot keep {} read-only for the agent: it is a broken link",
                path.display()
            )
        })?;
    }
    Ok(())
}

/// The provider's own refusal, even when the job added recovery instructions.
/// Roomia quota gates and token caps have separate retry and recovery rules.
pub fn provider_refusal(error: &anyhow::Error) -> Option<&(dyn std::error::Error + 'static)> {
    use crate::adapters::{agy, claude, copilot, cursor, devin, opencode};
    error.chain().find(|cause| {
        cause.is::<opencode::FreeLimit>()
            || cause.is::<claude::QuotaRefused>()
            || cause.is::<agy::QuotaRefused>()
            || cause.is::<copilot::QuotaRefused>()
            || cause.is::<cursor::QuotaRefused>()
            || cause.is::<devin::QuotaRefused>()
    })
}

pub(super) fn explain_timeout(agent: &str, error: anyhow::Error) -> anyhow::Error {
    match error.downcast_ref::<CallTimeout>() {
        Some(CallTimeout::Idle(_)) => error.context(format!(
            "{agent} stalled with no output or watched file changes. Check the job log before raising the idle timeout"
        )),
        Some(CallTimeout::Hard(_)) => error.context(format!(
            "{agent} reached the wall time limit. Split the task before retrying"
        )),
        None => error,
    }
}

pub(crate) fn command(agent: &str, workspace: &Path) -> Command {
    let mut cmd = roomia_platform::cli::command(agent);
    cmd.current_dir(workspace);
    cmd
}

pub(crate) fn add_draft_dir(cmd: &mut Command, room: &Room, role: Option<&Resolved>) {
    if let Some(draft) = role.and_then(|role| crate::vault::active_draft(room.path(), role))
        && let Some(dir) = draft.parent()
    {
        cmd.arg("--add-dir").arg(dir);
    }
}

/// True when `role_command` runs this call under the enforced sandbox: the mode is `Required`, so
/// a sandbox that cannot be prepared fails the call instead of falling back to an unsandboxed run.
pub(crate) fn sandbox_required(
    agent: &str,
    config: &Config,
    room: &Room,
    role: &Resolved,
) -> Result<bool> {
    let settings = Settings::load(room.path())?;
    let mode = settings.sandbox_mode(config.agent(agent), role.trusted);
    Ok(platform::effective_sandbox_mode(Some(role), mode) == SandboxMode::Required)
}

pub(crate) fn role_command(
    cmd: Command,
    agent: &str,
    config: &Config,
    room: &Room,
    role: &Resolved,
    writable: impl FnOnce() -> Result<Vec<PathBuf>>,
) -> Result<Command> {
    role_command_with(cmd, agent, config, room, role, writable, || Ok(Vec::new()))
}

pub(super) fn require_sandbox(agent: &str, flag: &str, mode: SandboxMode) -> Result<()> {
    anyhow::ensure!(
        mode == SandboxMode::Required,
        "{agent}: {flag} needs an enforced sandbox. Set sandbox = \"required\" for this account in routing.toml."
    );
    Ok(())
}

pub(super) fn check_routing_args(agent: &str, extra: &[String], mode: SandboxMode) -> Result<()> {
    for (index, arg) in extra.iter().enumerate() {
        let flag = arg.split('=').next().unwrap_or_default();
        if agent == "codex" {
            // Codex also accepts feature toggles outside the ordered -c overrides.
            let value = arg
                .split_once('=')
                .map(|(_, v)| v)
                .or_else(|| extra.get(index + 1).map(String::as_str));
            anyhow::ensure!(
                !(flag == "--enable" && value == Some("shell_tool")),
                "codex: remove --enable shell_tool from routing args. Roomia sets shell access from the role."
            );
            if (matches!(flag, "--ask-for-approval" | "-a") && value == Some("never"))
                || arg == "-anever"
                || (arg.contains("approval_policy") && arg.contains("never"))
            {
                require_sandbox(agent, "approval policy override", mode)?;
            }
        }
        anyhow::ensure!(
            flag != "--"
                && !matches!(
                    (agent, flag),
                    (
                        "devin",
                        "--process-model"
                            | "--permission-mode"
                            | "--respect-workspace-trust"
                            | "--cloud"
                    ) | ("copilot", "--allow-all" | "--allow-all-tools" | "--yolo")
                        | ("cursor", "-f" | "--force" | "--trust")
                ),
            "{agent}: remove {flag} from routing args. Roomia sets permissions from the role."
        );
    }
    Ok(())
}

/// Check the final command against the very mode passed to platform::sandbox. An earlier
/// settings read in a command builder cannot authorize an unsandboxed fallback.
fn check_permissions(
    agent: &str,
    cmd: &Command,
    extra: &[String],
    mode: SandboxMode,
) -> Result<()> {
    check_routing_args(agent, extra, mode)?;
    if mode != SandboxMode::Required {
        let mut args = cmd.get_args().peekable();
        while let Some(arg) = args.next() {
            let Some(arg) = arg.to_str() else { continue };
            let (flag, value) = arg
                .split_once('=')
                .map_or((arg, None), |(key, value)| (key, Some(value)));
            let bypass = flag == "--permission-mode"
                && !matches!(
                    value.or_else(|| args.peek().and_then(|arg| arg.to_str())),
                    Some("normal" | "smart")
                );
            if matches!(
                flag,
                "--force"
                    | "-f"
                    | "--trust"
                    | "--respect-workspace-trust"
                    | "--allow-all"
                    | "--allow-all-tools"
                    | "--allow-all-paths"
                    | "--allow-all-urls"
                    | "--allow-tool"
                    | "--allowedTools"
                    | "--allowed-tools"
                    | "--dangerously-skip-permissions"
                    | "--dangerously-bypass-approvals-and-sandbox"
                    | "--yolo"
                    | "--auto-approve"
                    | "--full-auto"
                    | "--dangerously-bypass-hook-trust"
                    | "--allow-dangerously-skip-permissions"
            ) || bypass
            {
                require_sandbox(agent, flag, mode)?;
            }
        }
    }
    Ok(())
}

/// `role_command` plus `additional_writable` directories that stay writable even when the call's
/// account has its own `config_dir` (which replaces `writable` then).
pub(crate) fn role_command_with(
    mut cmd: Command,
    agent: &str,
    config: &Config,
    room: &Room,
    role: &Resolved,
    writable: impl FnOnce() -> Result<Vec<PathBuf>>,
    additional_writable: impl FnOnce() -> Result<Vec<PathBuf>>,
) -> Result<Command> {
    role.protection.clear_room_read_only();
    let routing = room.path().join("routing.toml");
    let workspace = roomia_platform::fs::canonicalize(room.workspace())?;
    let settings = Settings::load(room.path())?;
    let sandbox = settings.sandbox_mode(config.agent(agent), role.trusted);
    let (mut mode, hide) = platform::call_hidden(room.path(), &settings, agent, config)?;
    let worker_login = config.worker_login();
    config.env_args(&mut cmd, agent);
    if let Some(id) = jobs::current_id() {
        cmd.env("ROOMIA_JOB", id)
            .env("ROOMIA_JOB_ROOM", room.path());
        if crate::vault::active_draft(room.path(), role).is_some() {
            cmd.env("ROOMIA_JOB_DRAFT", "1");
        } else {
            cmd.env_remove("ROOMIA_JOB_DRAFT");
        }
    }
    if !role.trusted {
        mode = SandboxHome::HideSecrets;
    }
    if agent == "agy" {
        crate::adapters::agy::check_tool_role(role.role, sandbox, mode)?;
    }
    if agent == "devin" {
        crate::adapters::devin::check_sandbox(sandbox, mode)?;
    }
    check_permissions(
        agent,
        &cmd,
        &config.args,
        platform::effective_sandbox_mode(Some(role), sandbox),
    )?;
    let review = agent == "codex" && crate::adapters::Codex::private_review(role);
    let hooks = roles::git_hooks(room, &mut cmd, role, review)?;
    #[cfg(target_os = "linux")]
    if review {
        // Never consult the optional sandbox mode or the writable provider directories.
        let wrapper = platform::linux::codex_review(
            cmd,
            room.path(),
            &workspace,
            role,
            &hooks,
            HomeMounts {
                home: &config.home,
                mode,
                hide: &hide,
            },
            &crate::adapters::Codex::account(config),
        )
        .context("Codex read-only sandbox unavailable")?;
        // A review binds the whole host read-only, the room included.
        role.protection.mark_room_read_only();
        return Ok(wrapper);
    }
    // The sandbox hides the session bus; a CLI with its login in the keyring gets it from here.
    #[cfg(target_os = "linux")]
    let keyring = platform::effective_sandbox_mode(Some(role), sandbox) != SandboxMode::Off
        && platform::keyring::needs_proxy(agent)?;
    #[cfg(not(target_os = "linux"))]
    let keyring = false;
    // With `Required`, success means wrapped. Only bubblewrap's mounts count: what roomwrap
    // enforces on macOS and Windows is outside this repository.
    let room_read_only = cfg!(target_os = "linux")
        && role.capabilities.scope() != roles::EditScope::Workspace
        && platform::effective_sandbox_mode(Some(role), sandbox) == SandboxMode::Required;
    let wrapper = platform::sandbox(
        cmd,
        room.path(),
        &workspace,
        SandboxPolicy {
            routing: &routing,
            role: Some(role),
            hooks: Some(&hooks),
            native: !matches!(agent, "opencode" | "copilot" | "cursor" | "devin" | "local"),
            keyring,
            cli: Some(if worker_login.is_some() && agent == "codex" {
                "codex-worker"
            } else {
                agent
            }),
        },
        sandbox,
        HomeMounts {
            home: &config.home,
            mode,
            hide: &hide,
        },
        move || {
            let mut dirs = match worker_login.or(config.config_dir.as_deref()) {
                // OpenCode's account keeps its XDG folders below it (see `env_args`).
                Some(dir) if agent == "opencode" => crate::adapters::opencode::account_state(dir)?,
                Some(dir) => vec![dir.to_owned()],
                None => writable()?,
            };
            for dir in additional_writable()? {
                if !dirs.contains(&dir) {
                    dirs.push(dir);
                }
            }
            Ok(dirs)
        },
    )?;
    if room_read_only {
        role.protection.mark_room_read_only();
    }
    Ok(wrapper)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routing_cannot_enable_the_codex_shell_or_skip_approval_outside_isolation() {
        let check = |args: &[&str], mode| {
            let extra: Vec<_> = args.iter().map(|s| (*s).to_owned()).collect();
            check_permissions("codex", &Command::new("codex"), &extra, mode)
        };
        assert!(check(&["--enable", "shell_tool"], SandboxMode::Required).is_err());
        assert!(check(&["--enable=shell_tool"], SandboxMode::Required).is_err());
        assert!(check(&["--enable", "fixture"], SandboxMode::Off).is_ok());
        assert!(check(&["-a", "never"], SandboxMode::Off).is_err());
        assert!(check(&["--ask-for-approval=never"], SandboxMode::BestEffort).is_err());
        assert!(check(&["-c", "approval_policy='never'"], SandboxMode::Off).is_err());
        assert!(check(&["-c", "approval_policy='on-request'"], SandboxMode::Off).is_ok());
    }

    #[test]
    fn devin_without_a_required_sandbox_is_refused_before_approval() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let policy = crate::roles::Policy::from_table(toml::Table::new(), true)?;
        let config = Config::default();
        let settings = |sandbox: &str| {
            Settings::parse_at(
                &format!("[devin]\nadapter = \"devin\"\nsandbox = \"{sandbox}\"\n"),
                room.path(),
            )
        };
        let role = crate::roles::Role::Operator;
        let error = config
            .check_sandbox_settings("devin", &room, &settings("off")?, &policy, role)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("devin runs with every tool approved")
        );
        config.check_sandbox_settings("devin", &room, &settings("required")?, &policy, role)?;
        Ok(())
    }

    #[test]
    fn headless_approval_flags_cannot_survive_a_sandbox_fallback() {
        for (agent, flag) in [
            ("copilot", "--allow-all-tools"),
            ("cursor", "--force"),
            ("cursor", "--trust"),
            ("devin", "--respect-workspace-trust"),
            ("agy", "--dangerously-skip-permissions"),
            ("claude", "--allowedTools"),
            ("codex", "--yolo"),
            ("devin", "--permission-mode=dangerous"),
        ] {
            let mut cmd = Command::new(agent);
            cmd.arg(flag);
            for mode in [SandboxMode::Off, SandboxMode::BestEffort] {
                assert!(check_permissions(agent, &cmd, &[], mode).is_err());
            }
            assert!(check_permissions(agent, &cmd, &[], SandboxMode::Required).is_ok());
        }
        let mut cmd = Command::new("devin");
        cmd.args(["--permission-mode", "dangerous"]);
        assert!(check_permissions("devin", &cmd, &[], SandboxMode::Off).is_err());
        for arg in [
            "--process-model=daemon",
            "--permission-mode=dangerous",
            "--cloud",
            "--",
        ] {
            assert!(
                check_permissions(
                    "devin",
                    &Command::new("devin"),
                    &[arg.into()],
                    SandboxMode::Required
                )
                .is_err()
            );
        }
    }
}
