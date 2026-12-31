//! Manage and run Roomia plugins.

use std::{
    env,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, bail, ensure};
use chrono::Utc;
use clap::Subcommand;
use roomia_core::room::Room;
use roomia_plugin::{
    activity_log::{self, Filter, LogError, Status},
    approval::Approver,
    broker, cli,
    grants::{self, By, Grants},
    install::{self, Paths},
    manifest::{FILE_NAME, Manifest},
    market,
};

#[derive(Subcommand)]
pub enum Action {
    /// Validate DIR/manifest.toml.
    Check {
        #[arg(value_name = "DIR")]
        dir: PathBuf,
    },
    /// Refresh and list the marketplace indexes; sign them on the signing server.
    Market {
        #[command(subcommand)]
        action: market::Command,
    },
    /// Grant a declared permission to the installed plugin.
    Grant { id: String, permission: String },
    /// Revoke one or all permissions from a plugin.
    Revoke {
        id: String,
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        permission: Option<String>,
        #[arg(long)]
        all: bool,
    },
    /// Run an installed plugin in roomia-plugin-host.
    Run { id: String },
    /// Read or check a plugin's activity log.
    Log {
        #[command(subcommand)]
        action: LogAction,
    },
    #[command(flatten)]
    Management(cli::Action),
}

#[derive(Subcommand)]
pub enum LogAction {
    /// Print the plugin's activity, one record per line, oldest first. It does not check the
    /// log: use `plugin log verify` for that.
    Show {
        /// Plugin id.
        id: String,
    },
    /// Check that the plugin's activity log was not changed. Exits 1 when it is broken and 2
    /// when it cannot be checked.
    Verify {
        /// Plugin id.
        id: String,
    },
}

pub fn run(action: Action, room_path: &Path) {
    if let Err(error) = execute(action, room_path) {
        eprintln!("{error:#}");
        std::process::exit(1);
    }
}

fn execute(action: Action, room_path: &Path) -> Result<()> {
    match action {
        Action::Market { action } => action.execute()?,
        Action::Management(action) => cli::execute(action)?,
        Action::Check { dir } => {
            let path = dir.join(FILE_NAME);
            match Manifest::read(&path) {
                Ok(_) => println!("{}: ok", path.display()),
                Err(problems) => {
                    for problem in problems {
                        eprintln!("{problem}");
                    }
                    std::process::exit(1);
                }
            }
        }
        Action::Grant { id, permission } => {
            require_terminal(
                env::var_os("ROOMIA_ROLE").is_some(),
                io::stdin().is_terminal(),
            )?;
            let paths = Paths::user()?;
            let (dir, manifest) = install::current(&paths, &id)?;
            ensure!(
                grants::declared(&manifest, &permission),
                "{id} does not declare an available {permission} permission"
            );
            broker::verified_component(&dir, &manifest)?;
            show_plugin(&manifest);
            if ask(&consent_question(&manifest, &permission))? {
                let expired = Grants::update(&paths.grants(), |grants| {
                    let now = Utc::now();
                    grants.grant(&manifest, &permission, By::Terminal, now)?;
                    Ok(grants.lease_expired(&manifest, now))
                })?;
                if expired {
                    eprintln!("The grant was saved. Its lease has expired.");
                }
            }
        }
        Action::Revoke {
            id,
            permission,
            all: _,
        } => {
            require_terminal(
                env::var_os("ROOMIA_ROLE").is_some(),
                io::stdin().is_terminal(),
            )?;
            let count = Grants::update(&Paths::user()?.grants(), |grants| {
                Ok(grants.revoke_id(&id, permission.as_deref()))
            })?;
            println!("Revoked {count} grant(s) for {id}.");
        }
        Action::Log { action } => {
            let dir = broker::default_log_dir()
                .context("could not locate the plugin activity log directory")?;
            match action {
                LogAction::Show { id } => show_log(&dir, &id)?,
                LogAction::Verify { id } => verify_log(&dir, &id),
            }
        }
        Action::Run { id } => {
            let paths = Paths::user()?;
            let (dir, manifest) = install::current(&paths, &id)?;
            // The broker checks these again, but only after the user has answered.
            broker::check_enabled(&paths, &manifest)?;
            broker::check_not_revoked(&paths, &manifest)?;
            let host = host_binary()?;
            let log_dir = broker::default_log_dir()
                .context("could not locate the plugin activity log directory")?;
            let interactive = env::var_os("ROOMIA_ROLE").is_none() && io::stdin().is_terminal();
            if interactive {
                broker::verified_component(&dir, &manifest)?;
                run_consent(&manifest, &paths.grants())?;
            }
            let room = if grants::declared(&manifest, "room-status") {
                Room::open(room_path).ok()
            } else {
                None
            };
            let approver =
                interactive.then(|| Arc::new(cli::TerminalApprover) as Arc<dyn Approver>);
            broker::run_in_room_with_approver(
                &host, &dir, manifest, &paths, &log_dir, room, approver,
            )?;
        }
    }
    Ok(())
}

fn show_log(dir: &Path, id: &str) -> Result<()> {
    let shown = match activity_log::show(dir, id, &Filter::default()) {
        Ok(shown) => shown,
        Err(LogError::NotFound(_)) => {
            println!("No activity yet.");
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let mut out = io::stdout().lock();
    for record in &shown.records {
        // A record holds text a plugin chose, which must not drive the terminal.
        let line: String = activity_log::format_record(record)
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        writeln!(out, "{line}")?;
    }
    if shown.unreadable_lines > 0 {
        eprintln!("Unreadable lines: {}", shown.unreadable_lines);
    }
    Ok(())
}

fn verify_log(dir: &Path, id: &str) {
    let report = match activity_log::verify(dir, id) {
        Ok(report) => report,
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(error.exit_code());
        }
    };
    for note in &report.notes {
        println!("Note: {note}");
    }
    match &report.status {
        Status::Intact => println!("OK: {} records.", report.records),
        Status::Broken { seq, reason } => {
            println!("Broken at seq {seq}: {reason}");
            std::process::exit(1);
        }
        Status::AnchorsBroken { n, reason } => {
            println!("Broken at anchor {n}: {reason}");
            std::process::exit(1);
        }
    }
}

fn require_terminal(role_set: bool, terminal: bool) -> Result<()> {
    ensure!(
        !role_set && terminal,
        "changing plugin grants needs a person at a terminal outside a Roomia call"
    );
    Ok(())
}

fn host_binary() -> Result<PathBuf> {
    let name = format!("roomia-plugin-host{}", env::consts::EXE_SUFFIX);
    let sibling = env::current_exe()?.with_file_name(&name);
    if sibling.is_file() {
        return Ok(sibling);
    }
    // Resolve PATH before the broker clears the child's environment.
    if let Some(path) = env::var_os("PATH") {
        // Only absolute folders: a relative one would be looked up from the current folder.
        for dir in env::split_paths(&path).filter(|dir| dir.is_absolute()) {
            let binary = dir.join(&name);
            if binary.is_file() {
                return Ok(roomia_core::platform::os::fs::canonicalize(&binary)?);
            }
        }
    }
    bail!("could not find {name} next to roomia or in PATH")
}

fn run_consent(manifest: &Manifest, path: &Path) -> Result<()> {
    let grants = Grants::read(path)?;
    let now = Utc::now();
    if grants.lease_expired(manifest, now) {
        eprintln!("The permission lease for {} has expired.", manifest.id);
        return Ok(());
    }
    let common: Vec<_> = manifest
        .permissions
        .common
        .iter()
        .filter(|permission| {
            grants::declared(manifest, permission) && !grants.is_granted(manifest, permission, now)
        })
        .collect();
    let ask_net = grants::declared(manifest, "net") && !grants.is_granted(manifest, "net", now);
    if common.is_empty() && !ask_net {
        return Ok(());
    }
    show_plugin(manifest);
    let mut approved = Vec::new();
    if !common.is_empty() {
        eprintln!("Common permissions");
        for permission in &common {
            eprintln!("  {}", permission_summary(manifest, permission));
        }
        if ask("Grant these common permissions?")? {
            approved.extend(common.into_iter().map(String::as_str));
        }
    }
    if ask_net && ask(&consent_question(manifest, "net"))? {
        approved.push("net");
    }
    if !approved.is_empty() {
        Grants::update(path, |grants| {
            let now = Utc::now();
            for permission in approved {
                grants.grant(manifest, permission, By::Terminal, now)?;
            }
            Ok(())
        })?;
    }
    Ok(())
}

fn show_plugin(manifest: &Manifest) {
    eprintln!(
        "{:?} ({}, {}) is a local installation (unverified).",
        manifest.name, manifest.id, manifest.version
    );
    if !manifest.authors.is_empty() {
        eprintln!("Publisher {:?}", manifest.authors.join(", "));
    }
    if let Some(source) = &manifest.source {
        eprintln!("Source {source:?}");
    }
    if let Some(build) = &manifest.build {
        eprintln!("Commit {}", build.rev);
    }
    if let Some(hash) = &manifest.module_sha256 {
        eprintln!("Module SHA-256 {hash}");
    }
}

fn permission_summary(manifest: &Manifest, permission: &str) -> String {
    let scope = grants::requested_scope(manifest, permission);
    if scope.is_empty() {
        permission.to_owned()
    } else {
        format!("{permission} {scope}")
    }
}

fn consent_question(manifest: &Manifest, permission: &str) -> String {
    let scope = permission_summary(manifest, permission);
    if permission == "net" {
        format!("Grant dangerous permission {scope} at your own risk?")
    } else {
        format!("Grant common permission {scope}?")
    }
}

fn ask(question: &str) -> Result<bool> {
    eprint!("{question} [y/N] ");
    io::stderr().flush()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        action: Action,
    }

    #[test]
    fn grant_and_revoke_require_a_person_at_a_terminal() {
        assert!(require_terminal(false, true).is_ok());
        assert!(require_terminal(false, false).is_err());
        assert!(require_terminal(true, true).is_err());
        assert!(require_terminal(true, false).is_err());
    }

    #[test]
    fn plugin_commands_parse_and_revoke_requires_exactly_one_selector() {
        assert!(matches!(
            Cli::try_parse_from(["plugin", "grant", "hello", "timer"]).unwrap().action,
            Action::Grant { id, permission } if id == "hello" && permission == "timer"
        ));
        assert!(matches!(
            Cli::try_parse_from(["plugin", "run", "hello"]).unwrap().action,
            Action::Run { id } if id == "hello"
        ));
        assert!(matches!(
            Cli::try_parse_from(["plugin", "revoke", "hello", "--all"])
                .unwrap()
                .action,
            Action::Revoke {
                permission: None,
                all: true,
                ..
            }
        ));
        assert!(matches!(
            Cli::try_parse_from(["plugin", "revoke", "hello", "timer"]).unwrap().action,
            Action::Revoke { permission: Some(permission), all: false, .. } if permission == "timer"
        ));
        assert!(Cli::try_parse_from(["plugin", "revoke", "hello"]).is_err());
        assert!(Cli::try_parse_from(["plugin", "revoke", "hello", "timer", "--all"]).is_err());
    }

    #[test]
    fn management_commands_parse_under_the_roomia_plugin_action() {
        for arguments in [
            &["install", "plugin.tar"][..],
            &["list"],
            &["remove", "hello"],
            &["export", "hello"],
            &["settings", "hello", "--print-defaults"],
        ] {
            let cli = Cli::try_parse_from(["plugin"].into_iter().chain(arguments.iter().copied()))
                .unwrap();
            assert!(matches!(cli.action, Action::Management(_)));
        }
        assert!(Cli::try_parse_from(["plugin", "secret", "set", "hello", "token"]).is_err());
    }
}
