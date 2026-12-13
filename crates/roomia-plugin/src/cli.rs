//! Terminal commands for installing and managing plugins.

use std::{
    env,
    ffi::OsString,
    io::{self, BufRead, IsTerminal, Write},
    path::Path,
};

use anyhow::{Result, ensure};
use clap::Subcommand;

use crate::{
    broker, export,
    grants::{self, By},
    install::{self, Package, Paths},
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
    /// Write ID.tar in the current directory.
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
            let file = format!("{id}.tar");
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
    write!(output, "{question} [y/N] ")?;
    output.flush()?;
    let mut answer = String::new();
    input.read_line(&mut answer)?;
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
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
