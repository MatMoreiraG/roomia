//! Terminal commands for installing and managing plugins.

use std::{
    collections::BTreeSet,
    env,
    ffi::OsString,
    io::{self, BufRead, IsTerminal, Write},
    path::{Path, PathBuf},
};

use anyhow::{Result, bail, ensure};
use chrono::Utc;
use clap::Subcommand;

use crate::{
    approval::{Approver, Decision},
    export,
    grants::{self, By},
    install::{self, AdoptionInfo, InstallOutcome, OriginDisplay, Package, Paths},
    list_file,
    manifest::Manifest,
    market::{
        Channel, Entry,
        client::{self, Config},
    },
    settings,
};

#[derive(Subcommand)]
pub enum Action {
    /// Install a plugin from a folder, tar archive or HTTPS archive URL.
    Install { source: OsString },
    /// List installed plugins.
    List,
    /// Install the plugins of a plugin list that are not installed here, asking what a normal
    /// install asks. Without FILE, reads the list Roomia keeps (my_plugins.toml).
    Restore { file: Option<PathBuf> },
    /// Remove a plugin and everything it owns: its installed versions, plugin-data, settings
    /// file and grants. Asks first, after naming what will be deleted.
    Remove {
        id: String,
        /// Do not ask for confirmation (also works without a terminal).
        #[arg(long)]
        yes: bool,
    },
    /// Stop a plugin from running until it is enabled again. It keeps its grants.
    Disable { id: String },
    /// Let a disabled plugin run again.
    Enable { id: String },
    /// Go back to the version installed before the last update, asking for its permissions
    /// again. The newer version is deleted.
    Revert { id: String },
    /// Write ID.tar.gz in the current directory.
    Export { id: String },
    /// Print the settings path or the manifest defaults.
    Settings {
        id: String,
        #[arg(long)]
        print_defaults: bool,
    },
}

pub fn execute(action: Action) -> Result<()> {
    execute_in(action, &Paths::user()?)
}

fn execute_in(action: Action, paths: &Paths) -> Result<()> {
    match action {
        Action::Install { source } => {
            require_terminal()?;
            let package = Package::open(&source)?;
            if let Some(dir) = install_interactive(
                package,
                paths,
                &mut io::stdin().lock(),
                &mut io::stderr().lock(),
            )? {
                println!("{}", dir.display());
            }
        }
        Action::Restore { file } => {
            require_terminal()?;
            restore_interactive(
                paths,
                &file.unwrap_or_else(|| list_file::path(paths)),
                &mut io::stdin().lock(),
                &mut io::stderr().lock(),
            )?;
        }
        Action::List => {
            let listing = install::list(paths)?;
            write_list(
                &listing,
                &paths.plugins,
                &mut io::stdout().lock(),
                &mut io::stderr().lock(),
            )?;
            if let Some(log_dir) = roomia_plugin_log::default_dir() {
                for plugin in &listing.plugins {
                    warn_untrusted_time(&log_dir, &plugin.id);
                }
            }
        }
        Action::Remove { id, yes } => {
            // `--yes` replaces the terminal and the question, never the rule that a Roomia
            // call cannot delete a plugin's data.
            require_person(
                env::var_os("ROOMIA_ROLE").is_some(),
                yes || io::stdin().is_terminal(),
            )?;
            if remove_interactive(
                paths,
                &id,
                yes,
                &mut io::stdin().lock(),
                &mut io::stderr().lock(),
            )? {
                println!("Removed plugin {id}.");
            }
        }
        Action::Disable { id } => {
            require_terminal()?;
            if install::set_disabled(paths, &id, true)? {
                println!("Disabled plugin {id}.");
            } else {
                println!("Plugin {id} is already disabled.");
            }
        }
        Action::Enable { id } => {
            require_terminal()?;
            if install::set_disabled(paths, &id, false)? {
                println!("Enabled plugin {id}.");
            } else {
                println!("Plugin {id} is already enabled.");
            }
        }
        Action::Revert { id } => {
            require_terminal()?;
            if let Some(dir) = revert_interactive(
                paths,
                &id,
                &mut io::stdin().lock(),
                &mut io::stderr().lock(),
            )? {
                println!("{}", dir.display());
            }
        }
        Action::Export { id } => {
            let file = format!("{id}.tar.gz");
            export::export(paths, &id, Path::new(&file))?;
            println!("{file}");
        }
        Action::Settings { id, print_defaults } => {
            let (_, manifest) = install::current(paths, &id)?;
            if print_defaults {
                print!("{}", settings::print_defaults(&manifest)?);
            } else {
                println!("{}", settings::prepare(&paths.config, &manifest)?.display());
            }
        }
    }
    Ok(())
}

/// Say so when the clock jumped while the plugin's log was written. It names causes and accuses
/// nobody: the clock alone does not show who or what set it. `false` when there is nothing to say.
pub fn warn_untrusted_time(log_dir: &Path, id: &str) -> bool {
    let untrusted = roomia_plugin_log::untrusted_time(log_dir, id);
    if untrusted {
        let _ = writeln!(
            io::stderr(),
            "plugin {id}: the computer's clock jumped, so some times in its activity log may be \
             wrong. A corrected clock or a flat clock battery can cause this.\n  \
             See when: roomia plugin log show {id} --call log.clock\n  \
             Stop this warning: roomia plugin log accept-time {id}"
        );
    }
    untrusted
}

/// One line per readable plugin on `output`. The broken ones go to `errors` with their reason,
/// so a script that reads the list never takes one for a plugin.
fn write_list(
    listing: &install::Listing,
    plugins: &Path,
    output: &mut impl Write,
    errors: &mut impl Write,
) -> Result<()> {
    for plugin in &listing.plugins {
        let disabled = if install::is_disabled(plugins, &plugin.id) {
            "\tdisabled"
        } else {
            ""
        };
        writeln!(
            output,
            "{}\t{}\t{:?}{disabled}",
            plugin.id, plugin.version, plugin.name
        )?;
    }
    for plugin in &listing.broken {
        writeln!(
            errors,
            "plugin {} cannot be read: {}",
            plugin.id, plugin.reason
        )?;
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

fn install_interactive(
    package: Package,
    paths: &Paths,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Result<Option<PathBuf>> {
    if let Some(preview) = package.check_adoption(paths)? {
        let Some(dangerous) = adoption_consent(&preview, &package, input, output)? else {
            return Ok(None);
        };
        return match package.install(paths, By::Terminal, &dangerous)? {
            InstallOutcome::Installed(dir) => Ok(Some(dir)),
            InstallOutcome::NeedsAdoption(adoption) => {
                ensure!(
                    same_adoption_target(adoption.info(), &preview),
                    "installed state of {} changed while waiting for confirmation; retry the install",
                    adoption.info().id
                );
                Ok(Some(adoption.adopt(paths, By::Terminal, &dangerous)?))
            }
        };
    }

    let Some(dangerous) = consent(&package, input, output)? else {
        return Ok(None);
    };
    match package.install(paths, By::Terminal, &dangerous)? {
        InstallOutcome::Installed(dir) => Ok(Some(dir)),
        InstallOutcome::NeedsAdoption(adoption) => {
            let Some(reconfirmed) =
                adoption_consent(adoption.info(), adoption.package(), input, output)?
            else {
                return Ok(None);
            };
            Ok(Some(adoption.adopt(paths, By::Terminal, &reconfirmed)?))
        }
    }
}

/// Install every plugin of `file` whose ID is not installed, each through
/// `install_interactive`. One that fails does not stop the others.
fn restore_interactive(
    paths: &Paths,
    file: &Path,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Result<()> {
    let listed = list_file::read(file)?;
    let listing = install::list(paths)?;
    // A broken plugin is installed too: restoring over it is not this command's decision.
    let installed: BTreeSet<&str> = listing
        .plugins
        .iter()
        .map(|plugin| plugin.id.as_str())
        .chain(listing.broken.iter().map(|plugin| plugin.id.as_str()))
        .collect();
    let mut failures = 0;
    for (id, source) in &listed {
        if installed.contains(id.as_str()) {
            continue;
        }
        // A URL's query may hold a token; show it no more than the install header does.
        let shown = match source.split_once('?') {
            Some((start, _)) if source.contains("://") => start,
            _ => source,
        };
        writeln!(output, "Installing {id:?} from {shown:?}")?;
        let result = Package::open(source.as_ref()).and_then(|package| {
            let found = &package.manifest().id;
            ensure!(found == id, "the source holds {found:?}, not {id:?}");
            install_interactive(package, paths, input, output)
        });
        match result {
            Ok(Some(dir)) => writeln!(output, "Installed {}", dir.display())?,
            Ok(None) => writeln!(output, "Skipped {id:?}.")?,
            Err(error) => {
                failures += 1;
                writeln!(output, "Could not install {id:?}: {error:#}")?;
            }
        }
    }
    ensure!(failures == 0, "{failures} plugin(s) could not be installed");
    Ok(())
}

/// Show what removing `id` deletes, ask unless `yes`, then delete it. `Ok(false)` means the
/// answer was no and nothing was removed. Any failure is an error: it is never reported as
/// removed.
fn remove_interactive(
    paths: &Paths,
    id: &str,
    yes: bool,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Result<bool> {
    let plan = install::removal_plan(paths, id)?;
    write_removal_warning(&plan, output)?;
    if !yes && !ask(input, output, "Delete all of this permanently?")? {
        writeln!(output, "Cancelled; nothing was removed.")?;
        return Ok(false);
    }
    install::remove_planned(paths, id, &plan)?;
    Ok(true)
}

/// Counts and paths only.
fn write_removal_warning(plan: &install::RemovalPlan, output: &mut impl Write) -> Result<()> {
    writeln!(
        output,
        "Removing {:?} permanently deletes everything it owns:",
        plan.id
    )?;
    writeln!(
        output,
        "  Installed versions: {} ({}) in {}",
        plan.versions.len(),
        plan.versions.join(", "),
        plan.plugin_dir.display()
    )?;
    for target in &plan.targets {
        writeln!(output, "  State {}:", target.key)?;
        match &target.storage {
            Some(dir) => writeln!(
                output,
                "    Storage: {} record(s) in {}",
                target.storage_records,
                dir.display()
            )?,
            None => writeln!(output, "    Storage: none")?,
        }
        match &target.settings {
            Some(file) => writeln!(output, "    Settings file: {}", file.display())?,
            None => writeln!(output, "    Settings file: none")?,
        }
    }
    writeln!(
        output,
        "  Grants: {} grant(s) in grants.toml",
        plan.grant_count
    )?;
    for version in &plan.unreadable {
        writeln!(
            output,
            "WARNING: version {version} cannot be read, so its state is unknown and is kept."
        )?;
    }
    Ok(())
}

fn same_adoption_target(a: &AdoptionInfo, b: &AdoptionInfo) -> bool {
    a.id == b.id
        && a.old_key == b.old_key
        && a.new_key == b.new_key
        && a.old_version == b.old_version
        && a.old_commit == b.old_commit
        && a.old_module_sha256 == b.old_module_sha256
        && a.same_path_local == b.same_path_local
}

fn format_origin(origin: &OriginDisplay) -> String {
    match &origin.digest {
        Some(digest) => format!("kind={} digest={digest}", origin.kind),
        None => format!("kind={} (no digest)", origin.kind),
    }
}

fn write_package_header(package: &Package, output: &mut impl Write) -> Result<()> {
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
    Ok(())
}

fn write_permissions_summary(manifest: &Manifest, output: &mut impl Write) -> Result<()> {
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
    Ok(())
}

fn adoption_consent(
    info: &AdoptionInfo,
    package: &Package,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Result<Option<Vec<String>>> {
    let manifest = package.manifest();
    write_package_header(package, output)?;
    if info.same_path_local {
        writeln!(
            output,
            "Origin adoption required: existing local state for {:?} does not belong to an installed pin.",
            info.id
        )?;
    } else if info.is_legacy {
        writeln!(
            output,
            "Origin adoption required: legacy install of {:?} will adopt its first origin (one-way).",
            info.id
        )?;
    } else {
        writeln!(
            output,
            "Origin adoption required: {:?} is already installed from a different origin.",
            info.id
        )?;
    }
    writeln!(output, "Old source: {}", format_origin(&info.old_origin))?;
    writeln!(
        output,
        "  Version: {}",
        info.old_version.as_deref().unwrap_or("(none)")
    )?;
    writeln!(
        output,
        "  Commit: {}",
        info.old_commit.as_deref().unwrap_or("(none)")
    )?;
    writeln!(
        output,
        "  Module SHA-256: {}",
        info.old_module_sha256.as_deref().unwrap_or("(none)")
    )?;
    writeln!(output, "New source: {}", format_origin(&info.new_origin))?;
    writeln!(output, "  Version: {}", info.new_version)?;
    writeln!(output, "  Commit: {}", info.new_commit)?;
    writeln!(
        output,
        "  Module SHA-256: {}",
        info.new_module_sha256.as_deref().unwrap_or("(none)")
    )?;

    let moves = &info.moves;
    if moves.in_place {
        writeln!(output, "What is adopted in place:")?;
    } else {
        writeln!(output, "What moves:")?;
    }
    if moves.has_storage {
        if moves.in_place {
            writeln!(
                output,
                "  Storage records: {} record(s) (kept in plugin-data/{})",
                moves.storage_records, info.new_key
            )?;
        } else {
            writeln!(
                output,
                "  Storage records: {} record(s) (plugin-data/{} -> plugin-data/{})",
                moves.storage_records, info.old_key, info.new_key
            )?;
        }
    } else {
        writeln!(output, "  Storage records: none")?;
    }
    if moves.has_settings {
        if moves.in_place {
            writeln!(
                output,
                "  Settings file: kept at plugins/{}.toml",
                info.new_key
            )?;
        } else {
            writeln!(
                output,
                "  Settings file: plugins/{}.toml -> plugins/{}.toml",
                info.old_key, info.new_key
            )?;
        }
    } else {
        writeln!(output, "  Settings file: none")?;
    }
    if moves.has_grants {
        if moves.in_place {
            writeln!(
                output,
                "  Grants: {} existing grant(s) (dangerous permissions require re-confirmation)",
                moves.grant_count
            )?;
        } else {
            writeln!(
                output,
                "  Grants: {} grant(s) re-keyed in grants.toml (dangerous permissions require re-confirmation)",
                moves.grant_count
            )?;
        }
    } else {
        writeln!(output, "  Grants: none")?;
    }

    write_permissions_summary(manifest, output)?;
    if !ask(
        input,
        output,
        "Adopt existing data and install (granting available common permissions)?",
    )? {
        return Ok(None);
    }
    // Owner rule: dangerous permissions are ALWAYS re-confirmed during adoption,
    // even when the module SHA-256 is unchanged.
    let mut dangerous = Vec::new();
    for permission in &manifest.permissions.dangerous {
        if grants::declared(manifest, permission)
            && ask(
                input,
                output,
                &format!("Re-confirm dangerous permission {permission} at your own risk?"),
            )?
        {
            dangerous.push(permission.clone());
        }
    }
    Ok(Some(dangerous))
}

fn consent(
    package: &Package,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Result<Option<Vec<String>>> {
    let manifest = package.manifest();
    write_package_header(package, output)?;
    write_permissions_summary(manifest, output)?;
    if !ask(
        input,
        output,
        "Install and grant the available common permissions?",
    )? {
        return Ok(None);
    }
    Ok(Some(ask_dangerous(manifest, input, output)?))
}

/// Ask for each available dangerous permission and return the granted ones.
fn ask_dangerous(
    manifest: &Manifest,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Result<Vec<String>> {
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
    Ok(dangerous)
}

/// Show the previous version of `id`, ask for its permissions as an install does, and go back to
/// it. `Ok(None)` means the answer was no and nothing changed.
fn revert_interactive(
    paths: &Paths,
    id: &str,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Result<Option<PathBuf>> {
    let plan = install::revert_plan(paths, id)?;
    let manifest = &plan.previous;
    writeln!(
        output,
        "Reverting {:?} ({}) from version {} to {}.",
        manifest.name, manifest.id, plan.current, manifest.version
    )?;
    writeln!(output, "Commit {}", plan.commit)?;
    if let Some(hash) = &manifest.module_sha256 {
        writeln!(output, "Module SHA-256 {hash}")?;
    }
    writeln!(
        output,
        "Version {} will be deleted. All grants are replaced by the ones you confirm now.",
        plan.current
    )?;
    write_permissions_summary(manifest, output)?;
    if !ask(
        input,
        output,
        "Revert and grant the available common permissions?",
    )? {
        writeln!(output, "Cancelled; nothing was changed.")?;
        return Ok(None);
    }
    let dangerous = ask_dangerous(manifest, input, output)?;
    Ok(Some(install::revert(
        paths,
        &plan,
        By::Terminal,
        &dangerous,
    )?))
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
    use crate::{
        broker,
        install::tests::{COMMIT, archive, folder, interrupted_adoption},
    };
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
            &["restore"],
            &["restore", "my_plugins.toml"],
            &["remove", "hello"],
            &["remove", "hello", "--yes"],
            &["disable", "hello"],
            &["enable", "hello"],
            &["revert", "hello"],
            &["export", "hello"],
            &["settings", "hello", "--print-defaults"],
        ] {
            assert!(
                Cli::try_parse_from(std::iter::once("plugin").chain(arguments.iter().copied()))
                    .is_ok()
            );
        }
        assert!(Cli::try_parse_from(["plugin", "secret", "set", "hello", "api_key"]).is_err());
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

    #[test]
    fn cli_adoption_shows_sources_moves_reconfirms_dangerous_and_cancels_cleanly() -> Result<()> {
        let first = crate::install::tests::folder_with(
            "0.1.0",
            b"test component bytes",
            COMMIT,
            Some(&["Alice"]),
        )?;
        let second = crate::install::tests::folder_with(
            "0.2.0",
            b"test component bytes",
            COMMIT,
            Some(&["Alice"]),
        )?;
        let temp = tempfile::tempdir()?;
        let paths = Paths::from_roots(&temp.path().join("data"), &temp.path().join("config"));

        Package::open(first.path().as_os_str())?
            .install(&paths, By::Terminal, &["net".into()])?
            .installed_path()
            .unwrap();
        let (_, old_manifest) = broker::installed(&paths.plugins, "hello")?;
        crate::storage::Storage::new(&paths.storage, &old_manifest)
            .unwrap()
            .set("item", b"value")
            .unwrap();
        let old_settings = settings::prepare(&paths.config, &old_manifest)?;
        std::fs::write(&old_settings, "interval = 18\n")?;

        // Cancel leaves disk untouched and displays full adoption details.
        let mut output = Vec::new();
        let cancelled = install_interactive(
            Package::open(second.path().as_os_str())?,
            &paths,
            &mut &b"n\n"[..],
            &mut output,
        )?;
        assert!(cancelled.is_none());
        let shown = String::from_utf8(output)?;
        for fragment in [
            "Old source: kind=folder digest=",
            "New source: kind=folder digest=",
            "Version: 0.1.0",
            "Version: 0.2.0",
            COMMIT,
            "Module SHA-256:",
            "Storage records: 1 record(s)",
            "Settings file:",
            "Grants:",
            "Adopt existing data and install",
        ] {
            assert!(shown.contains(fragment), "{shown}");
        }
        assert_eq!(
            broker::installed(&paths.plugins, "hello")?.1.version,
            "0.1.0"
        );

        // Confirm adoption, decline dangerous `net` even though module hash is unchanged.
        let mut output = Vec::new();
        let installed = install_interactive(
            Package::open(second.path().as_os_str())?,
            &paths,
            &mut &b"yes\nno\n"[..],
            &mut output,
        )?;
        assert_eq!(installed, Some(paths.plugins.join("hello/0.2.0")));
        let shown = String::from_utf8(output)?;
        assert!(
            shown.contains("Re-confirm dangerous permission net"),
            "{shown}"
        );
        let (_, adopted) = broker::installed(&paths.plugins, "hello")?;
        let grants = grants::Grants::read(&paths.grants())?;
        assert!(grants.is_granted(&adopted, "settings", Utc::now()));
        assert!(!grants.is_granted(&adopted, "net", Utc::now()));
        Ok(())
    }

    /// Install `hello` and give it a storage record and a settings file. Returns its state key.
    fn installed_hello() -> Result<(tempfile::TempDir, Paths, String)> {
        let source = crate::install::tests::folder_with(
            "0.1.0",
            b"test component bytes",
            COMMIT,
            Some(&["Alice"]),
        )?;
        let temp = tempfile::tempdir()?;
        let paths = Paths::from_roots(&temp.path().join("data"), &temp.path().join("config"));
        Package::open(source.path().as_os_str())?
            .install(&paths, By::Terminal, &[])?
            .installed_path()
            .unwrap();
        let (_, manifest) = broker::installed(&paths.plugins, "hello")?;
        crate::storage::Storage::new(&paths.storage, &manifest)
            .unwrap()
            .set("item", b"value")
            .unwrap();
        std::fs::write(
            settings::prepare(&paths.config, &manifest)?,
            "interval = 18\n",
        )?;
        Ok((temp, paths, manifest.state_key().into_owned()))
    }

    #[test]
    fn remove_names_what_it_deletes_and_deletes_only_after_a_yes() -> Result<()> {
        let (_temp, paths, key) = installed_hello()?;
        // Other plugins and other origins of the same id are not this plugin's state.
        let decoys = [
            paths.storage.join("hello-world"),
            paths.storage.join("hello-world.folder-aa"),
            paths.storage.join("hello.url-bb"),
        ];
        for decoy in &decoys {
            std::fs::create_dir_all(decoy)?;
            std::fs::write(decoy.join("x"), "kept")?;
        }
        let decoy_settings = paths.config.join("hello-world.toml");
        std::fs::write(&decoy_settings, "kept\n")?;

        let mut output = Vec::new();
        assert!(!remove_interactive(
            &paths,
            "hello",
            false,
            &mut &b"n\n"[..],
            &mut output
        )?);
        let shown = String::from_utf8(output)?;
        let state = format!("State {key}:");
        for fragment in [
            "permanently deletes everything it owns",
            "Installed versions: 1 (0.1.0)",
            state.as_str(),
            "Storage: 1 record(s)",
            "Settings file:",
            "Grants:",
            "Delete all of this permanently?",
            "Cancelled; nothing was removed.",
        ] {
            assert!(shown.contains(fragment), "{shown}");
        }
        assert!(!shown.contains("Keyring"), "{shown}");
        assert!(paths.plugins.join("hello/0.1.0").is_dir());
        assert!(paths.storage.join(&key).is_dir());
        assert!(paths.config.join(format!("{key}.toml")).is_file());

        let mut output = Vec::new();
        assert!(remove_interactive(
            &paths,
            "hello",
            false,
            &mut &b"y\n"[..],
            &mut output
        )?);
        assert!(!paths.plugins.join("hello").exists());
        assert!(!paths.storage.join(&key).exists());
        assert!(!paths.config.join(format!("{key}.toml")).exists());
        for decoy in &decoys {
            assert!(decoy.join("x").is_file(), "{}", decoy.display());
        }
        assert!(decoy_settings.is_file());
        Ok(())
    }

    #[test]
    fn remove_uninstalls_a_plugin_that_asked_for_secrets() -> Result<()> {
        let (_temp, paths) = crate::install::tests::installed_with_secrets()?;
        let mut output = Vec::new();
        assert!(remove_interactive(
            &paths,
            "hello",
            true,
            &mut &b""[..],
            &mut output
        )?);
        let shown = String::from_utf8(output)?;
        assert!(!shown.contains("Delete all"), "--yes asks nothing: {shown}");
        assert!(!shown.contains("WARNING"), "{shown}");
        assert!(!paths.plugins.join("hello").exists());
        Ok(())
    }

    #[test]
    fn settings_finishes_an_interrupted_adoption_or_stops_without_writing() -> Result<()> {
        let settings = || Action::Settings {
            id: "hello".into(),
            print_defaults: false,
        };
        let fixture = interrupted_adoption()?;
        let paths = &fixture.paths;
        let old = paths.config.join(format!("{}.toml", fixture.old_key));
        let new = paths.config.join(format!("{}.toml", fixture.new_key));

        // The replay refuses when both keys have a settings file. Neither is touched.
        std::fs::write(&old, "interval = 1\n")?;
        std::fs::write(&new, "interval = 2\n")?;
        let error = format!("{:#}", execute_in(settings(), paths).unwrap_err());
        assert!(error.contains("interrupted plugin adoption"), "{error}");
        assert_eq!(std::fs::read_to_string(&old)?, "interval = 1\n");
        assert_eq!(std::fs::read_to_string(&new)?, "interval = 2\n");

        std::fs::remove_file(&old)?;
        std::fs::remove_file(&new)?;
        execute_in(settings(), paths)?;
        assert!(new.is_file());
        assert!(!old.exists());
        assert_eq!(install::list(paths)?.plugins.len(), 1);
        Ok(())
    }

    #[test]
    fn list_prints_readable_plugins_and_reports_the_broken_ones_apart() -> Result<()> {
        let (_temp, paths, _) = installed_hello()?;
        std::fs::create_dir_all(paths.plugins.join("gone/1.0.0"))?;
        let (mut output, mut errors) = (Vec::new(), Vec::new());
        write_list(
            &install::list(&paths)?,
            &paths.plugins,
            &mut output,
            &mut errors,
        )?;
        assert_eq!(String::from_utf8(output)?, "hello\t0.1.0\t\"Hello\"\n");
        let errors = String::from_utf8(errors)?;
        assert!(
            errors.starts_with("plugin gone cannot be read: ")
                && errors.contains("could not read the manifest"),
            "{errors}"
        );
        Ok(())
    }

    #[test]
    fn restore_installs_the_listed_plugins_only_after_the_usual_confirmations() -> Result<()> {
        let source = folder()?;
        let temp = tempfile::tempdir()?;
        let first = Paths::from_roots(&temp.path().join("data"), &temp.path().join("config"));
        Package::open(source.path().as_os_str())?
            .install(&first, By::Terminal, &["net".into()])?
            .installed_path()
            .unwrap();
        let file = list_file::path(&first);
        let listed = list_file::read(&file)?;
        assert_eq!(listed.keys().collect::<Vec<_>>(), ["hello"]);

        // Another machine: a no installs and grants nothing.
        let other = Paths::from_roots(&temp.path().join("data2"), &temp.path().join("config2"));
        let mut output = Vec::new();
        restore_interactive(&other, &file, &mut &b"n\n"[..], &mut output)?;
        let shown = String::from_utf8(output)?;
        assert!(shown.contains("Install and grant"), "{shown}");
        assert!(shown.contains("Skipped \"hello\"."), "{shown}");
        assert!(install::list(&other)?.plugins.is_empty());
        assert!(!other.grants().exists());
        assert!(!list_file::path(&other).exists());

        // A yes to the install is not a yes to the dangerous permission of the first machine.
        let mut output = Vec::new();
        restore_interactive(&other, &file, &mut &b"y\nn\n"[..], &mut output)?;
        let shown = String::from_utf8(output)?;
        assert!(shown.contains("Grant net at your own risk?"), "{shown}");
        let (_, manifest) = broker::installed(&other.plugins, "hello")?;
        let grants = grants::Grants::read(&other.grants())?;
        assert!(!grants.is_granted(&manifest, "net", Utc::now()));
        assert_eq!(list_file::read(&list_file::path(&other))?, listed);

        // Nothing is missing now, so nothing is asked.
        let mut output = Vec::new();
        restore_interactive(&other, &file, &mut &b""[..], &mut output)?;
        assert!(output.is_empty());

        assert!(remove_interactive(
            &other,
            "hello",
            true,
            &mut &b""[..],
            &mut Vec::new()
        )?);
        assert!(list_file::read(&list_file::path(&other))?.is_empty());
        Ok(())
    }

    #[test]
    fn restore_asks_before_adopting_and_one_bad_entry_does_not_stop_the_rest() -> Result<()> {
        let source = folder()?;
        let temp = tempfile::tempdir()?;
        let paths = Paths::from_roots(&temp.path().join("data"), &temp.path().join("config"));
        // State that no installed pin owns, under the key this source would use.
        let package = Package::open(source.path().as_os_str())?;
        let state = paths
            .config
            .join(format!("{}.toml", package.manifest().state_key()));
        std::fs::create_dir_all(&paths.config)?;
        std::fs::write(&state, "")?;
        let file = temp.path().join("list.toml");
        let path = source.path().to_str().unwrap();
        std::fs::write(
            &file,
            format!(
                "[plugins]\ngone = {:?}\nhello = {path:?}\nwrong = {path:?}\n",
                temp.path().join("nowhere")
            ),
        )?;

        let mut output = Vec::new();
        let error = restore_interactive(&paths, &file, &mut &b"n\n"[..], &mut output).unwrap_err();
        assert!(error.to_string().starts_with("2 plugin(s)"), "{error}");
        let shown = String::from_utf8(output)?;
        assert!(shown.contains("Could not install \"gone\""), "{shown}");
        assert!(shown.contains("Adopt existing data and install"), "{shown}");
        assert!(shown.contains("not \"wrong\""), "{shown}");
        assert!(install::list(&paths)?.plugins.is_empty());
        assert!(!paths.grants().exists());
        Ok(())
    }

    /// Install `version` from `source`, so it upgrades what is installed from that folder.
    fn install_version(
        source: &Path,
        paths: &Paths,
        version: &str,
        dangerous: &[String],
    ) -> Result<()> {
        let next = crate::install::tests::folder_with(
            version,
            b"test component bytes",
            COMMIT,
            Some(&["Alice"]),
        )?;
        for name in ["plugin.wasm", crate::manifest::FILE_NAME] {
            std::fs::copy(next.path().join(name), source.join(name))?;
        }
        Package::open(source.as_os_str())?
            .install(paths, By::Terminal, dangerous)?
            .installed_path()
            .unwrap();
        Ok(())
    }

    #[test]
    fn disable_keeps_grants_and_survives_an_upgrade() -> Result<()> {
        let source = folder()?;
        let temp = tempfile::tempdir()?;
        let paths = Paths::from_roots(&temp.path().join("data"), &temp.path().join("config"));
        assert!(install::set_disabled(&paths, "hello", true).is_err());
        install_version(source.path(), &paths, "0.1.0", &["net".into()])?;
        let grants = std::fs::read(paths.grants())?;

        assert!(install::set_disabled(&paths, "hello", true)?);
        assert!(!install::set_disabled(&paths, "hello", true)?);
        assert_eq!(std::fs::read(paths.grants())?, grants);
        let (mut output, mut errors) = (Vec::new(), Vec::new());
        write_list(
            &install::list(&paths)?,
            &paths.plugins,
            &mut output,
            &mut errors,
        )?;
        assert_eq!(
            String::from_utf8(output)?,
            "hello\t0.1.0\t\"Hello\"\tdisabled\n"
        );

        install_version(source.path(), &paths, "0.2.0", &[])?;
        assert!(install::is_disabled(&paths.plugins, "hello"));
        assert!(install::set_disabled(&paths, "hello", false)?);
        assert!(!install::is_disabled(&paths.plugins, "hello"));
        Ok(())
    }

    #[test]
    fn revert_goes_back_one_version_and_grants_only_what_is_confirmed() -> Result<()> {
        let source = folder()?;
        let temp = tempfile::tempdir()?;
        let paths = Paths::from_roots(&temp.path().join("data"), &temp.path().join("config"));
        install_version(source.path(), &paths, "0.1.0", &[])?;
        assert!(revert_interactive(&paths, "hello", &mut &b""[..], &mut Vec::new()).is_err());
        install_version(source.path(), &paths, "0.2.0", &[])?;
        install_version(source.path(), &paths, "0.3.0", &["net".into()])?;
        // Only one previous version is kept.
        assert!(!paths.plugins.join("hello/0.1.0").exists());
        assert!(paths.plugins.join("hello/0.2.0").is_dir());

        let grants = std::fs::read(paths.grants())?;
        let mut output = Vec::new();
        assert!(revert_interactive(&paths, "hello", &mut &b"n\n"[..], &mut output)?.is_none());
        let shown = String::from_utf8(output)?;
        assert!(shown.contains("from version 0.3.0 to 0.2.0"), "{shown}");
        assert!(paths.plugins.join("hello/0.3.0").is_dir());
        assert_eq!(std::fs::read(paths.grants())?, grants);

        // Same module and scope, so the grant of `net` would carry over if it were kept.
        let reverted = revert_interactive(&paths, "hello", &mut &b"y\nn\n"[..], &mut Vec::new())?;
        assert_eq!(reverted, Some(paths.plugins.join("hello/0.2.0")));
        assert!(!paths.plugins.join("hello/0.3.0").exists());
        let (_, manifest) = broker::installed(&paths.plugins, "hello")?;
        assert_eq!(manifest.version, "0.2.0");
        let grants = grants::Grants::read(&paths.grants())?;
        assert!(grants.is_granted(&manifest, "settings", Utc::now()));
        assert!(!grants.is_granted(&manifest, "net", Utc::now()));
        assert!(revert_interactive(&paths, "hello", &mut &b"y\n"[..], &mut Vec::new()).is_err());
        Ok(())
    }

    #[test]
    fn cli_refuses_different_authors_before_any_prompt() -> Result<()> {
        let first = crate::install::tests::folder_with(
            "0.1.0",
            b"test component bytes",
            COMMIT,
            Some(&["Alice"]),
        )?;
        let second = crate::install::tests::folder_with(
            "0.2.0",
            b"test component bytes",
            COMMIT,
            Some(&["Bob"]),
        )?;
        let temp = tempfile::tempdir()?;
        let paths = Paths::from_roots(&temp.path().join("data"), &temp.path().join("config"));
        Package::open(first.path().as_os_str())?
            .install(&paths, By::Terminal, &[])?
            .installed_path()
            .unwrap();

        let mut output = Vec::new();
        let err = install_interactive(
            Package::open(second.path().as_os_str())?,
            &paths,
            &mut &b"yes\nyes\n"[..],
            &mut output,
        )
        .unwrap_err();
        assert!(err.to_string().contains("authors"), "{err}");
        assert!(
            output.is_empty(),
            "expected no prompt output before authors refusal, got: {}",
            String::from_utf8_lossy(&output)
        );
        Ok(())
    }
}
