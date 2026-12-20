//! Terminal commands for installing and managing plugins.

use std::{
    env,
    ffi::OsString,
    io::{self, BufRead, IsTerminal, Write},
    path::Path,
};

use anyhow::{Result, bail, ensure};
use chrono::Utc;
use clap::Subcommand;

use crate::{
    approval::{Approver, Decision},
    broker, export,
    grants::{self, By},
    install::{self, Package, Paths},
    market::{
        Channel, Entry,
        client::{self, Config},
    },
    secrets, settings,
};

#[derive(Subcommand)]
pub enum Action {
    /// Install a plugin from a folder, tar archive or HTTPS archive URL.
    Install { source: OsString },
    /// List installed plugins.
    List,
    /// Remove the installed versions of a plugin.
    Remove { id: String },
    /// Write ID.tar.gz in the current directory.
    Export { id: String },
    /// Print the settings path or the manifest defaults.
    Settings {
        id: String,
        #[arg(long)]
        print_defaults: bool,
    },
    /// Manage a plugin's named secrets.
    Secret {
        #[command(subcommand)]
        action: SecretAction,
    },
}

#[derive(Subcommand)]
pub enum SecretAction {
    /// Read a secret's value from stdin with terminal echo disabled.
    Set { id: String, name: String },
}

pub fn execute(action: Action) -> Result<()> {
    let paths = Paths::user()?;
    match action {
        Action::Install { source } => {
            require_terminal()?;
            let package = Package::open(&source)?;
            let approved = consent(&package, &mut io::stdin().lock(), &mut io::stderr().lock())?;
            if let Some(dangerous) = approved {
                let dir = package.install(&paths, By::Terminal, &dangerous)?;
                println!("{}", dir.display());
            }
        }
        Action::List => {
            for plugin in install::list(&paths)? {
                println!("{}\t{}\t{:?}", plugin.id, plugin.version, plugin.name);
            }
        }
        Action::Remove { id } => {
            require_terminal()?;
            install::remove(&paths, &id)?;
        }
        Action::Export { id } => {
            let file = format!("{id}.tar.gz");
            export::export(&paths, &id, Path::new(&file))?;
            println!("{file}");
        }
        Action::Settings { id, print_defaults } => {
            let (_, manifest) = broker::installed(&paths.plugins, &id)?;
            if print_defaults {
                print!("{}", settings::print_defaults(&manifest)?);
            } else {
                println!("{}", settings::prepare(&paths.config, &manifest)?.display());
            }
        }
        Action::Secret {
            action: SecretAction::Set { id, name },
        } => {
            ensure!(
                env::var_os("ROOMIA_ROLE").is_none(),
                "setting plugin secrets requires a user outside a Roomia call"
            );
            let (_, manifest) = broker::installed(&paths.plugins, &id)?;
            secrets::Entry::new(&manifest, &name)?.set_from_stdin()?;
        }
    }
    Ok(())
}

/// `roomia plugin market refresh`: fetch the signed feeds with the keys pinned in this
/// build, keep the verified copies, quarantine installed plugins that are revoked and
/// renew the lease of every other installed plugin.
pub fn market_refresh(base: Option<&str>) -> Result<()> {
    let paths = Paths::user()?;
    let dir = paths.market();
    let config = Config {
        base: base.unwrap_or(client::DEFAULT_BASE),
        ..Config::standard(&dir)
    };
    let report = client::refresh(&config, &client::Curl, Utc::now())?;
    for (name, index) in [
        ("verified", &report.verified),
        ("community", &report.community),
    ] {
        if let Ok(index) = index {
            println!(
                "{name}: generation {}, {} entries",
                index.generated(),
                index.entries().len()
            );
        }
    }
    let mut failures = report.errors().len();
    for (feed, error) in report.errors() {
        eprintln!("{feed}: {error}");
    }
    if let Ok(list) = &report.revoked {
        println!("revoked: generation {}", list.generated());
        match client::quarantine_installed(&paths, list) {
            Ok(done) => {
                for (id, reason) in done {
                    println!("revoked plugin {id}: {reason}. All its grants were removed.");
                }
            }
            Err(error) => {
                failures += 1;
                eprintln!("could not remove the grants of revoked plugins: {error:#}");
            }
        }
        match client::renew_installed(&paths, list, Utc::now()) {
            Ok(renewed) => println!("renewed {} plugin lease(s)", renewed.len()),
            Err(error) => {
                failures += 1;
                eprintln!("could not renew the plugin leases: {error:#}");
            }
        }
    }
    if failures > 0 {
        bail!("the marketplace refresh had {failures} failure(s)");
    }
    Ok(())
}

/// `roomia plugin market list`: print the last verified copy of each channel, offline.
pub fn market_list(channel: Option<Channel>) -> Result<()> {
    let dir = Paths::user()?.market();
    let config = Config::standard(&dir);
    let all = channel.is_none();
    let channels = match channel {
        Some(channel) => vec![channel],
        None => vec![Channel::Verified, Channel::Community],
    };
    let mut shown = 0;
    for &channel in &channels {
        match client::load_index(&config, channel) {
            Ok(index) => {
                shown += 1;
                if !client::is_fresh(index.timestamp(), Utc::now()) {
                    eprintln!(
                        "{}: the cached copy was published {}. Run `roomia plugin market refresh`.",
                        client::channel_label(channel),
                        index.timestamp().format("%Y-%m-%d")
                    );
                }
                for entry in index.entries() {
                    println!("{}", entry_line(channel, entry));
                }
            }
            // Without a channel argument, a channel never refreshed is only a note.
            Err(error @ client::Error::NoCache(_)) if all => {
                eprintln!("{error}");
            }
            Err(error) => return Err(error.into()),
        }
    }
    ensure!(
        shown > 0,
        "no cached marketplace index. Run `roomia plugin market refresh`"
    );
    Ok(())
}

fn entry_line(channel: Channel, entry: &Entry) -> String {
    format!(
        "{}\t{}\t{:?}\t{}\t{}\t{}",
        client::channel_label(channel),
        entry.id,
        entry.name,
        entry.version,
        entry.source,
        entry
            .module_sha256
            .get(..12)
            .unwrap_or(&entry.module_sha256)
    )
}

fn require_terminal() -> Result<()> {
    require_person(
        env::var_os("ROOMIA_ROLE").is_some(),
        io::stdin().is_terminal(),
    )
}

fn require_person(role_set: bool, terminal: bool) -> Result<()> {
    ensure!(
        !role_set && terminal,
        "changing plugin grants needs a person at a terminal outside a Roomia call"
    );
    Ok(())
}

/// Terminal prompts run under the broker's approval deadline.
#[derive(Default)]
pub struct TerminalApprover;

impl Approver for TerminalApprover {
    fn approve(&self, plugin_id: &str, permission: &str, summary: &str) -> Result<Decision> {
        if env::var_os("ROOMIA_ROLE").is_some() || !io::stdin().is_terminal() {
            return Ok(Decision::Deny);
        }
        terminal_approval(
            &mut io::stdin().lock(),
            &mut io::stdout(),
            plugin_id,
            permission,
            summary,
        )
    }
}

fn terminal_approval(
    input: &mut impl BufRead,
    output: &mut impl Write,
    plugin_id: &str,
    permission: &str,
    summary: &str,
) -> Result<Decision> {
    let answer = ask_answer(
        input,
        output,
        &format!("{plugin_id} requests {permission} ({summary})."),
        "[1 Allow once / 2 Deny / 3 Allow for this session]",
    )?;
    Ok(match answer.as_str() {
        "1" | "allow once" => Decision::AllowOnce,
        "3" | "allow for this session" => Decision::AllowForSession,
        _ => Decision::Deny,
    })
}

fn consent(
    package: &Package,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Result<Option<Vec<String>>> {
    let manifest = package.manifest();
    let origin = if package.url().is_some() {
        "installed from a URL (unverified)"
    } else {
        "local installation (unverified)"
    };
    writeln!(
        output,
        "{:?} ({}, {}) · {origin}",
        manifest.name, manifest.id, manifest.version
    )?;
    if !manifest.authors.is_empty() {
        writeln!(output, "Publisher {:?}", manifest.authors.join(", "))?;
    }
    if let Some(source) = &manifest.source {
        writeln!(output, "Source {source:?}")?;
    }
    if let Some(url) = package.url() {
        let mut url = url.clone();
        url.set_query(None);
        url.set_fragment(None);
        writeln!(output, "Archive {url}")?;
    }
    writeln!(output, "Commit {}", package.commit())?;
    if let Some(hash) = &manifest.module_sha256 {
        writeln!(output, "Module SHA-256 {hash}")?;
    }
    writeln!(
        output,
        "No one at Roomia has reviewed this code. It can use the permissions you grant."
    )?;
    if !manifest.permissions.common.is_empty() {
        writeln!(output, "Common permissions")?;
        for permission in &manifest.permissions.common {
            let state = if grants::declared(manifest, permission) {
                ""
            } else {
                " (unavailable)"
            };
            let scope = grants::requested_scope(manifest, permission);
            writeln!(output, "  {permission}{}{state}", scope_suffix(&scope))?;
        }
    }
    if !manifest.permissions.dangerous.is_empty() {
        writeln!(
            output,
            "Dangerous permissions (off by default, at your own risk)"
        )?;
        writeln!(
            output,
            "Each dangerous call also needs approval at runtime."
        )?;
        for permission in &manifest.permissions.dangerous {
            writeln!(
                output,
                "  {permission}{}",
                scope_suffix(&grants::requested_scope(manifest, permission))
            )?;
        }
    }
    if !ask(
        input,
        output,
        "Install and grant the available common permissions?",
    )? {
        return Ok(None);
    }
    let mut dangerous = Vec::new();
    for permission in &manifest.permissions.dangerous {
        if grants::declared(manifest, permission)
            && ask(
                input,
                output,
                &format!("Grant {permission} at your own risk?"),
            )?
        {
            dangerous.push(permission.clone());
        }
    }
    Ok(Some(dangerous))
}

fn scope_suffix(scope: &toml_edit::InlineTable) -> String {
    if scope.is_empty() {
        String::new()
    } else {
        format!(" {}", scope.to_string().trim())
    }
}

fn ask(input: &mut impl BufRead, output: &mut impl Write, question: &str) -> Result<bool> {
    Ok(matches!(
        ask_answer(input, output, question, "[y/N]")?.as_str(),
        "y" | "yes"
    ))
}

fn ask_answer(
    input: &mut impl BufRead,
    output: &mut impl Write,
    question: &str,
    choices: &str,
) -> Result<String> {
    write!(output, "{question} {choices} ")?;
    output.flush()?;
    let mut answer = String::new();
    input.read_line(&mut answer)?;
    Ok(answer.trim().to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::install::tests::{COMMIT, archive, folder};
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        action: Existing,
    }

    #[derive(Subcommand)]
    enum Existing {
        Check {
            dir: String,
        },
        #[command(flatten)]
        Management(Action),
    }

    #[test]
    fn grant_changes_are_refused_inside_a_roomia_call() {
        assert!(require_person(false, true).is_ok());
        assert!(require_person(true, true).is_err());
        assert!(require_person(true, false).is_err());
        assert!(require_person(false, false).is_err());
    }

    #[test]
    fn terminal_approval_requires_an_explicit_known_allow() -> Result<()> {
        for (input, expected) in [
            ("1\n", Decision::AllowOnce),
            ("Allow once\n", Decision::AllowOnce),
            ("3\n", Decision::AllowForSession),
            ("2\n", Decision::Deny),
            ("\n", Decision::Deny),
            ("", Decision::Deny),
            ("yes\n", Decision::Deny),
        ] {
            let mut output = Vec::new();
            let summary = "method=POST host=example.test request_bytes=2048";
            let decision =
                terminal_approval(&mut input.as_bytes(), &mut output, "hello", "net", summary)?;
            assert_eq!(decision, expected);
            let shown = String::from_utf8(output)?;
            assert!(shown.contains(&format!("hello requests net ({summary})")));
            assert!(shown.contains("Allow once / 2 Deny / 3 Allow for this session"));
        }
        Ok(())
    }

    #[test]
    fn market_list_lines_carry_the_channel_label_and_a_short_hash() {
        let entry = Entry {
            id: "hello".into(),
            name: "Hello".into(),
            version: "1.0.0".into(),
            source: "https://example.test/hello".into(),
            commit: "b".repeat(40),
            module_sha256: "0123456789abcdef".repeat(4),
        };
        assert_eq!(
            entry_line(Channel::Verified, &entry),
            "verified\thello\t\"Hello\"\t1.0.0\thttps://example.test/hello\t0123456789ab"
        );
        assert!(entry_line(Channel::Community, &entry).starts_with("community (unverified)\t"));
    }

    #[test]
    fn parses_the_market_client_commands() {
        #[derive(Parser)]
        struct Market {
            #[command(subcommand)]
            action: crate::market::Command,
        }
        for arguments in [
            &["refresh"][..],
            &["refresh", "--base", "https://example.test"],
            &["list"],
            &["list", "--channel", "verified"],
            &["list", "--channel", "community"],
        ] {
            assert!(
                Market::try_parse_from(std::iter::once("market").chain(arguments.iter().copied()))
                    .is_ok(),
                "{arguments:?}"
            );
        }
        assert!(Market::try_parse_from(["market", "list", "--channel", "other"]).is_err());
    }

    #[test]
    fn parses_the_plugin_management_commands() {
        for arguments in [
            &["install", "https://example.test/plugin.tar"][..],
            &["list"],
            &["remove", "hello"],
            &["export", "hello"],
            &["settings", "hello", "--print-defaults"],
            &["secret", "set", "hello", "api_key"],
        ] {
            assert!(
                Cli::try_parse_from(std::iter::once("plugin").chain(arguments.iter().copied()))
                    .is_ok()
            );
        }
    }

    #[test]
    fn url_consent_displays_pins_and_scopes_and_defaults_to_no() -> Result<()> {
        let folder = folder()?;
        let package = Package::open_with(
            OsString::from("https://example.test/plugin.tar").as_os_str(),
            |url| {
                assert_eq!(url.host_str(), Some("example.test"));
                archive(folder.path())
            },
        )?;
        let mut output = Vec::new();
        assert!(consent(&package, &mut &b"\n"[..], &mut output)?.is_none());
        let shown = String::from_utf8(output)?;
        for fragment in [
            "installed from a URL (unverified)",
            "No one at Roomia has reviewed this code",
            COMMIT,
            "Module SHA-256",
            "settings",
            "net",
            "example.test",
        ] {
            assert!(shown.contains(fragment), "{shown}");
        }
        assert_eq!(
            consent(&package, &mut &b"yes\n\n"[..], &mut Vec::new())?,
            Some(Vec::new())
        );
        assert_eq!(
            consent(&package, &mut &b"yes\nyes\n"[..], &mut Vec::new())?,
            Some(vec!["net".into()])
        );
        Ok(())
    }
}
