//! Manage and run Roomia plugins.

use std::{
    env,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use clap::Subcommand;
use roomia_core::room::Room;
use roomia_plugin::{
    activity_log::{self, Filter, LogError, Status, VerifyReport},
    approval::Approver,
    broker, cli,
    grants::{self, By, Grants},
    install::{self, Paths},
    manifest::{FILE_NAME, Manifest},
    market,
};

use crate::cli::common::{plain_line, redraws_terminal};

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
        /// Only records from this time on, such as 2026-12-29T10:00:00Z.
        #[arg(long, value_name = "TIME")]
        since: Option<DateTime<Utc>>,
        /// Only this call, such as net.fetch, or every call of one interface, such as net.
        #[arg(long)]
        call: Option<String>,
        /// Print each record as one JSON object per line.
        #[arg(long)]
        json: bool,
    },
    /// Check that activity logs were not changed. Exits 1 when one is broken and 2 when one
    /// cannot be checked.
    Verify {
        /// Plugin id.
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        id: Option<String>,
        /// Check the log of every plugin that has one, installed or not.
        #[arg(long)]
        all: bool,
    },
    /// Stop the warning about clock jumps recorded so far, once you know why the clock jumped.
    /// The log keeps its records of them.
    AcceptTime {
        /// Plugin id.
        id: String,
    },
    /// Copy the plugin's whole activity log into one new file, then check the log as
    /// `plugin log verify` does.
    Export {
        /// Plugin id.
        id: String,
        /// The file to write. It must not exist yet.
        file: PathBuf,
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
            let mut out = io::stdout();
            match action {
                LogAction::Show {
                    id,
                    since,
                    call,
                    json,
                } => show_log(&dir, &id, &Filter { since, call }, json)?,
                LogAction::Verify { id: Some(id), .. } => {
                    exit_with(report_log(&mut out, "", activity_log::verify(&dir, &id)));
                }
                LogAction::Verify { id: None, .. } => exit_with(verify_all_logs(&mut out, &dir)),
                LogAction::AcceptTime { id } => {
                    require_terminal(
                        env::var_os("ROOMIA_ROLE").is_some(),
                        io::stdin().is_terminal(),
                    )?;
                    if activity_log::accept_times(&dir, &id)? {
                        println!("The warning for {id} is off until the clock jumps again.");
                    } else {
                        println!("{id} has no such warning.");
                    }
                }
                LogAction::Export { id, file } => {
                    exit_with(match activity_log::export(&dir, &id, &file) {
                        Ok(exported) => {
                            writeln!(out, "{}: {} records.", file.display(), exported.lines)
                                .and_then(|()| report_log(&mut out, "", Ok(exported.report)))
                        }
                        Err(error) => report_log(&mut out, "", Err(error)),
                    });
                }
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
            let warned = cli::warn_untrusted_time(&log_dir, &id);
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
            let result = broker::run_in_room_with_approver(
                &host, &dir, manifest, &paths, &log_dir, room, approver,
            );
            if !warned {
                cli::warn_untrusted_time(&log_dir, &id);
            }
            result?;
        }
    }
    Ok(())
}

fn show_log(dir: &Path, id: &str, filter: &Filter, json: bool) -> Result<()> {
    let shown = match activity_log::show(dir, id, filter) {
        Ok(shown) => shown,
        Err(LogError::NotFound(_)) => {
            eprintln!("No activity yet.");
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let mut out = io::stdout().lock();
    for record in &shown.records {
        if json {
            // JSON leaves some of these bare. Escaped, the line means the same.
            for c in record.to_line().trim_end().chars() {
                if redraws_terminal(c) {
                    write!(out, "\\u{:04x}", u32::from(c))?;
                } else {
                    write!(out, "{c}")?;
                }
            }
            writeln!(out)?;
        } else {
            writeln!(out, "{}", plain_line(&activity_log::format_record(record)))?;
        }
    }
    if shown.unreadable_lines > 0 {
        eprintln!("Unreadable lines: {}", shown.unreadable_lines);
    }
    Ok(())
}

/// Print one result, each line after `prefix`. Returns the exit code it asks for.
fn report_log(
    out: &mut impl Write,
    prefix: &str,
    report: Result<VerifyReport, LogError>,
) -> io::Result<i32> {
    let report = match report {
        Ok(report) => report,
        Err(error) => {
            eprintln!("{prefix}{}", plain_line(&error.to_string()));
            return Ok(error.exit_code());
        }
    };
    for note in &report.notes {
        writeln!(out, "{prefix}Note: {}", plain_line(&note.to_string()))?;
    }
    let line = match &report.status {
        Status::Intact => format!("OK: {} records.", report.records),
        Status::Broken { seq, reason } => format!("Broken at seq {seq}: {reason}"),
        Status::AnchorsBroken { n, reason } => format!("Broken at anchor {n}: {reason}"),
    };
    writeln!(out, "{prefix}{}", plain_line(&line))?;
    Ok(report.exit_code())
}

/// Check every log, also after a broken one. Returns the exit code: a broken log outweighs an
/// unreadable one.
fn verify_all_logs(out: &mut impl Write, dir: &Path) -> io::Result<i32> {
    let reports = match activity_log::verify_all(dir) {
        Ok(reports) => reports,
        Err(error) => return report_log(out, "", Err(error)),
    };
    if reports.is_empty() {
        writeln!(out, "No activity logs.")?;
    }
    let mut codes = Vec::new();
    for (id, report) in reports {
        codes.push(report_log(out, &format!("{}: ", plain_line(&id)), report)?);
    }
    if codes.contains(&1) {
        return Ok(1);
    }
    Ok(codes.into_iter().max().unwrap_or(0))
}

/// 1 says that a log is broken, so a result nobody could read is a 2.
fn exit_with(code: io::Result<i32>) {
    let code = code.unwrap_or_else(|error| {
        eprintln!("could not print the result: {error}");
        2
    });
    if code != 0 {
        std::process::exit(code);
    }
}

fn require_terminal(role_set: bool, terminal: bool) -> Result<()> {
    ensure!(
        !role_set && terminal,
        "this change needs a person at a terminal outside a Roomia call"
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
    fn log_verify_requires_an_id_or_all_and_show_takes_its_filters() {
        let parse = |arguments: &[&str]| {
            Cli::try_parse_from(["plugin", "log"].iter().chain(arguments)).map(|cli| cli.action)
        };
        assert!(parse(&["verify", "hello"]).is_ok());
        assert!(parse(&["verify", "--all"]).is_ok());
        assert!(parse(&["verify"]).is_err());
        assert!(parse(&["verify", "hello", "--all"]).is_err());
        assert!(parse(&["show", "hello", "--since", "yesterday"]).is_err());
        let action = parse(&[
            "show",
            "hello",
            "--since",
            "2026-12-29T10:00:00-03:00",
            "--call",
            "net",
            "--json",
        ]);
        assert!(matches!(
            action.unwrap(),
            Action::Log { action: LogAction::Show { since: Some(since), call: Some(call), json: true, .. } }
                if since.to_rfc3339() == "2026-12-29T13:00:00+00:00" && call == "net"
        ));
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
