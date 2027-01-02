//! `roomia vault` and `roomia note`: the room's notes about the project.

use std::{
    env,
    fmt::Write as _,
    fs::{OpenOptions, TryLockError},
    path::{Component, Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use anyhow::{Context, Result, bail, ensure};
use roomia_core::{
    jobs::Jobs,
    leaders,
    platform::os::fs::FileLock as _,
    roles::Role,
    room::Room,
    vault::{
        Names, NewNote, NoteActor, NoteChange, RebuildSelection, Vault,
        affects::{Affects, FileRow, Look},
        claims::{Claim, ClaimCheck},
        explain_run::{Answer, Explained, Progress},
        garden::{self, Batch, GardenAuthor, GardenRun, GardenSelection, ReviewSelection},
        install_block, inventory,
        lint::LintReport,
        metrics,
        note::NoteType,
        obsidian, parts, retrieve,
    },
};

/// `roomia vault init`: create the vault, then install the room-memory block in the workspace's
/// instruction files unless `instructions` is false. Returns the lines to print.
pub fn init(room: &Room, instructions: bool) -> Result<String> {
    let workspace = room.workspace();
    let vault = Vault::init(room.path(), &workspace)?;
    let mut out = format!("Vault ready at {}\n", vault.root().display());
    if instructions {
        let updated = install_block(&workspace, vault.root())?;
        if updated.is_empty() {
            out.push_str("Room instructions already up to date.\n");
        } else {
            let names: Vec<String> = updated
                .iter()
                .map(|path| {
                    path.file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| path.display().to_string())
                })
                .collect();
            let _ = writeln!(out, "Updated room instructions in {}.", names.join(", "));
        }
    }
    Ok(out)
}

/// `roomia vault scaffold [--apply]`: stubs, maps and agent pages from the saved inventory.
pub fn scaffold(room: &Room, apply: bool) -> Result<String> {
    let workspace = room.workspace();
    let vault = Vault::at(room.path(), &workspace);
    ensure!(vault.exists(), "no vault yet: run `roomia vault init`");
    let path = room.path().join("vault-inventory.json");
    ensure!(
        path.is_file(),
        "no inventory yet: run `roomia vault inventory` first"
    );
    let found = roomia_core::vault::inventory::load(&path)?;
    let report = roomia_core::scaffold::scaffold(
        &vault,
        &found,
        apply,
        roomia_core::scaffold::Origin::Command,
    )?;
    if !apply {
        return Ok(
            "Nothing written; run `roomia vault scaffold --apply` to write the notes.\n".into(),
        );
    }
    Ok(format!(
        "Scaffold: {} created, {} refreshed, {} removed, {} renamed, {} left to their writers, {} maps{}.\n",
        report.created,
        report.refreshed,
        report.removed,
        report.renamed,
        report.suppressed,
        report.maps,
        if report.committed {
            ", committed"
        } else {
            ", nothing to commit"
        }
    ))
}

/// `roomia vault migrate [--apply]`: move the old layout to the new one.
pub fn migrate(room: &Room, apply: bool) -> Result<String> {
    let workspace = room.workspace();
    let vault = Vault::at(room.path(), &workspace);
    ensure!(vault.exists(), "no vault yet: nothing to migrate");
    let report = vault.migrate(apply)?;
    let mut out = String::new();
    let verb = if apply { "Moved" } else { "Would move" };
    for (from, to) in &report.moved {
        let _ = writeln!(out, "{verb} {from} -> {to}");
    }
    for path in &report.skipped {
        let _ = writeln!(out, "Left {path} (not written by roomia or an agent)");
    }
    let _ = writeln!(
        out,
        "{} notes, {} job logs as sessions, {} day pages{}.",
        report.moved.len().saturating_sub(report.sessions),
        report.sessions,
        report.days,
        match (apply, report.committed) {
            (false, _) => "; run `roomia vault migrate --apply` to move them",
            (true, true) => ", committed",
            (true, false) => ", nothing to commit",
        }
    );
    Ok(out)
}

/// `roomia vault rebuild`: write the day and agent pages again from the session notes.
pub fn rebuild(room: &Room, selection: RebuildSelection) -> Result<String> {
    let workspace = room.workspace();
    let vault = Vault::at(room.path(), &workspace);
    ensure!(vault.exists(), "no vault yet: run `roomia vault init`");
    let report = vault.rebuild_selected(selection)?;
    Ok(format!(
        "Rebuilt {} day pages and {} agent pages{}.\n",
        report.days,
        report.agents,
        if report.committed {
            ", committed"
        } else {
            ", nothing changed"
        }
    ))
}

#[allow(clippy::too_many_arguments)]
pub fn new_note(
    room: &Room,
    cwd: &Path,
    kind: &str,
    summary: &str,
    paths: Vec<String>,
    scope: Option<&str>,
    title: Option<&str>,
    aliases: Vec<String>,
) -> Result<Option<PathBuf>> {
    let workspace = room.workspace();
    let vault = Vault::at(room.path(), &workspace);
    if !vault.exists() {
        return Ok(None);
    }
    let kind = NoteType::parse(kind).with_context(|| format!("unknown note type {kind}"))?;
    let paths = if paths.is_empty() {
        None
    } else {
        Some(
            paths
                .into_iter()
                .map(|anchor| {
                    let (path, needle) = anchor
                        .split_once('#')
                        .map_or((anchor.as_str(), None), |(path, needle)| {
                            (path, Some(needle))
                        });
                    let mut relative = workspace_relative(&workspace, cwd, Path::new(path))?;
                    if path.ends_with('/') && !relative.is_empty() {
                        relative.push('/');
                    }
                    if let Some(needle) = needle {
                        relative.push('#');
                        relative.push_str(needle);
                    }
                    Ok(relative)
                })
                .collect::<Result<_>>()?,
        )
    };
    with_actor(room, |actor| {
        // Direct filing has always treated the room owner as the leader.
        let actor = match actor {
            NoteActor::User => NoteActor::Leader("leader"),
            actor => actor,
        };
        vault.new_note_with(
            actor,
            &NewNote {
                kind,
                summary,
                paths,
                scope,
                title,
                aliases,
            },
        )
    })
}

/// One line per decision or problem note (`status  slug  summary`), optionally only those with
/// `status`; empty when the room has no vault.
pub fn list_notes(room: &Room, status: Option<&str>) -> Result<String> {
    let vault = Vault::at(room.path(), &room.workspace());
    let mut out = String::new();
    for listed in vault.all_notes(false)? {
        let note = &listed.note;
        if note.belongs_to_user()
            || !matches!(
                note.note_type(),
                Some("decision" | "rule" | "problem" | "trap" | "issue")
            )
            || status.is_some_and(|wanted| note.status() != Some(wanted))
        {
            continue;
        }
        let slug = listed.path.rsplit('/').next().unwrap_or(&listed.path);
        let slug = slug.strip_suffix(".md").unwrap_or(slug);
        out.push_str(&format!(
            "{}  {}  {}\n",
            note.status().unwrap_or("-"),
            slug,
            note.summary().unwrap_or("")
        ));
    }
    Ok(out)
}

pub fn change_note(room: &Room, slug: &str, change: NoteChange) -> Result<()> {
    let vault = Vault::at(room.path(), &room.workspace());
    if !vault.exists() {
        return Ok(());
    }
    with_actor(room, |actor| vault.change_note(actor, slug, change))
}

fn existing(room: &Room) -> Result<Vault> {
    let vault = Vault::at(room.path(), &room.workspace());
    ensure!(vault.exists(), "no vault yet: run `roomia vault init`");
    Ok(vault)
}

/// `roomia vault path`.
pub fn root(room: &Room) -> Result<PathBuf> {
    Ok(existing(room)?.root().to_owned())
}

/// `roomia vault open`: the app's "Open this vault in Obsidian".
pub fn open(room: &Room) -> Result<()> {
    let root = root(room)?;
    ensure!(
        obsidian::status(&root) == obsidian::ObsidianVault::Known,
        "{}",
        obsidian::help_text(&root)
    );
    roomia_platform::desktop::open(obsidian::open_link(&root).as_ref())
        .context("could not open Obsidian")
}

/// `roomia note edit`. The caller has checked that the user runs it.
pub fn edit_user_note(room: &Room, slug: &str, text: &str) -> Result<()> {
    let vault = existing(room)?;
    let path = vault.user_note(slug)?;
    vault.save_user_note(NoteActor::User, &path, text)
}

/// `roomia note delete`: returns where the note went. The caller has checked that the user
/// runs it.
pub fn delete_user_note(room: &Room, slug: &str) -> Result<PathBuf> {
    let vault = existing(room)?;
    let path = vault.user_note(slug)?;
    vault
        .delete_note(NoteActor::User, &path)?
        .context("no vault yet: run `roomia vault init`")
}

/// `roomia note new-user [TITLE] [--file F]`: creates `user/NAME.md` and returns where it is.
/// The name comes from the title, else from the time. The caller has checked that the user runs
/// it.
pub fn new_user_note(room: &Room, title: Option<&str>, file: Option<&Path>) -> Result<PathBuf> {
    let vault = existing(room)?;
    let title = title.map(str::trim).filter(|title| !title.is_empty());
    let text = match file {
        Some(file) => std::fs::read_to_string(file)
            .with_context(|| format!("could not read {}", file.display()))?,
        None => title.map_or_else(String::new, |title| format!("# {title}\n\n")),
    };
    let stem = match title {
        Some(title) => {
            // A cut can land on a joining dash.
            let stem: String = roomia_core::vault::slug(title).chars().take(100).collect();
            stem.trim_end_matches('-').to_owned()
        }
        None => format!("note-{}", chrono::Local::now().format("%Y%m%d-%H%M%S")),
    };
    let folder = vault.root().join("user");
    std::fs::create_dir_all(&folder)
        .with_context(|| format!("could not create {}", folder.display()))?;
    for number in 1..=100 {
        let name = if number == 1 {
            format!("{stem}.md")
        } else {
            format!("{stem}-{number}.md")
        };
        let path = folder.join(&name);
        // Taking the name first keeps an existing note from being written over.
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("could not create {}", path.display()));
            }
        }
        if let Err(error) = vault.save_user_note(NoteActor::User, &format!("user/{name}"), &text) {
            let _ = std::fs::remove_file(&path);
            return Err(error);
        }
        return Ok(path);
    }
    bail!("no unused file name for {stem} under user/")
}

/// `roomia note copy NAME`: returns where the copy is. The caller has checked that the user
/// runs it.
pub fn copy_to_user_note(room: &Room, name: &str) -> Result<PathBuf> {
    existing(room)?
        .copy_note(NoteActor::User, name, None)?
        .context("no vault yet: run `roomia vault init`")
}

/// `roomia vault affects PATH`: for a file or a note, what its file note affects and the notes
/// that link to the note.
pub fn affects(room: &Room, cwd: &Path, path: &Path) -> Result<String> {
    let workspace = room.workspace();
    let vault = Vault::at(room.path(), &workspace);
    if !vault.exists() {
        return Ok(NO_VAULT.to_owned());
    }
    let listed = vault.all_notes(false)?;
    let names = Names::new(
        listed
            .iter()
            .map(|listed| (listed.path.as_str(), listed.note.aliases())),
    );
    let relative = workspace_relative(&workspace, cwd, path)
        .ok()
        .filter(|relative| !relative.is_empty());
    let file_note = relative.as_deref().and_then(|file| {
        listed.iter().position(|listed| {
            let note = &listed.note;
            note.note_type() == Some("file")
                && !note.belongs_to_user()
                && note.status() != Some("removed")
                && (note.field("path") == Some(file) || note.paths().contains(&file))
        })
    });
    let found = file_note.or_else(|| path.to_str().and_then(|name| names.named(name)));
    let Some(at) = found else {
        let file = relative
            .filter(|relative| workspace.join(relative).exists())
            .with_context(|| format!("no file or note matches {}", path.display()))?;
        let mut out = format!("{file} has no file note, so what it affects is not known.\n");
        let anchored = vault.notes(&file)?;
        let anchored: Vec<String> = anchored.iter().map(|found| found.path.clone()).collect();
        section_all(&mut out, "Notes anchored at it", &anchored);
        return Ok(out);
    };
    let target = &listed[at];
    let mut out = format!("{}\n", target.path);
    match vault.affects(&target.path)? {
        Some(found) => write_affects(&mut out, &found),
        None => {
            let anchors: Vec<String> = target.note.paths().into_iter().map(str::to_owned).collect();
            section_all(&mut out, "Anchored at", &anchors);
        }
    }
    let backlinks: Vec<String> = listed
        .iter()
        .enumerate()
        .filter(|(other, listed)| {
            *other != at
                && listed
                    .note
                    .links()
                    .iter()
                    .any(|link| names.named(link) == Some(at))
        })
        .map(|(_, listed)| listed.path.clone())
        .collect();
    if backlinks.is_empty() {
        out.push_str("No backlinks.\n");
    } else {
        section_all(&mut out, "Linked from", &backlinks);
    }
    Ok(out)
}

fn write_affects(out: &mut String, found: &Affects) {
    let count =
        |lines: &Option<usize>| lines.map_or_else(String::new, |lines| format!(" ({lines} lines)"));
    let look = match &found.look {
        Look::Fresh => "fresh".to_owned(),
        Look::Untied => "names no code".to_owned(),
        Look::Little { lines } => format!("changed a little{}", count(lines)),
        Look::Changed { path, lines } => format!("{path} changed{}", count(lines)),
        Look::Gone { path } => format!("{path} is gone"),
        Look::Unknown { path } => format!("nothing to compare {path} with"),
    };
    let _ = writeln!(out, "File: {} ({look})", found.file);
    let row = |row: &FileRow| match &row.note {
        Some(note) => format!("{} ({note})", row.file),
        None => row.file.clone(),
    };
    let users: Vec<String> = found.users.iter().map(row).collect();
    if users.is_empty() {
        out.push_str("No file was found that imports it.\n");
    } else {
        section_all(out, "Imported by", &users);
    }
    if found.further > 0 {
        let _ = writeln!(out, "{} more files import one of these.", found.further);
    }
    if found.tested_inside {
        out.push_str("The file holds tests of its own.\n");
    }
    let tests: Vec<String> = found.tests.iter().map(row).collect();
    section_all(out, "Tests", &tests);
    section_all(out, "Commands a job runs for it", &found.commands);
    if !found.trusted && !found.commands.is_empty() {
        out.push_str("The workspace is not trusted: jobs land without running them.\n");
    }
    section_all(out, "Decisions and problems", &found.tied);
    section_all(out, "Room rules", &found.room_rules);
}

/// Like [`section`], with no cap; nothing when `items` is empty.
fn section_all(out: &mut String, title: &str, items: &[String]) {
    if items.is_empty() {
        return;
    }
    let _ = writeln!(out, "{title}: {}", items.len());
    for item in items {
        let _ = writeln!(out, "- {item}");
    }
}

/// `roomia vault explain --list`: one line per wiki part with its state, the age of an outdated
/// one and its estimated tokens. No model call.
pub fn list_parts(room: &Room) -> Result<String> {
    let workspace = room.workspace();
    let vault = Vault::at(room.path(), &workspace);
    if !vault.wiki() {
        return Ok("The wiki is off. Memory keeps working.\n".to_owned());
    }
    let options = inventory::Options {
        room: Some(room.path().to_owned()),
        ..Default::default()
    };
    let records = room.path().join(parts::RECORDS_FILE);
    let listing = parts::list(&workspace, &records, &options)?;
    if listing.parts.is_empty() {
        return Ok("No parts to explain.\n".to_owned());
    }
    let now = chrono::Utc::now();
    let mut out = String::new();
    for part in &listing.parts {
        let state = match part.state {
            parts::State::NeverDone => "never done".to_owned(),
            parts::State::UpToDate => "up to date".to_owned(),
            parts::State::OutOfDate { since } => {
                let minutes = (now - since).num_minutes().max(0);
                let age = match minutes {
                    0..60 => format!("{minutes}m"),
                    60..1440 => format!("{}h", minutes / 60),
                    _ => format!("{}d", minutes / 1440),
                };
                format!("out of date for {age}")
            }
        };
        let _ = writeln!(out, "{}  {state}  ~{} tokens", part.name, part.tokens);
    }
    Ok(out)
}

fn with_actor<T>(room: &Room, run: impl FnOnce(NoteActor<'_>) -> Result<T>) -> Result<T> {
    if let Ok(job) = env::var("ROOMIA_JOB") {
        ensure!(
            env::var_os("ROOMIA_JOB_ROOM").as_deref().map(Path::new) == Some(room.path()),
            "a job can write drafts only in its own room"
        );
        ensure!(
            env::var_os("ROOMIA_JOB_DRAFT").is_some(),
            "this call has no writable draft"
        );
        let writer = Jobs::new(room).vault_draft_writer(&job)?;
        return run(NoteActor::Agent {
            writer: &writer,
            job: &job,
        });
    }
    crate::human_command()?;
    let writer = env::var(leaders::RUN_VAR).ok().and_then(|run| {
        leaders::all_in(&leaders::directory().ok()?)
            .into_iter()
            .find(|found| {
                found.record.room == room.path()
                    && found.record.run == run
                    && found.liveness != leaders::Liveness::Gone
            })
            .map(|found| found.record.account)
    });
    run(writer.as_deref().map_or(NoteActor::User, NoteActor::Leader))
}

const NO_VAULT: &str = "This room has no vault yet; `roomia vault init` creates it.\n";

/// `roomia vault claim add TEXT --lines FILE:FIRST[-LAST]`: quote the lines, file the claim and
/// return its id. For the leader or user only: a claim is committed at once, not through a job's
/// draft.
pub fn add_claim(room: &Room, cwd: &Path, text: &str, lines: &[String]) -> Result<String> {
    ensure!(
        env::var_os("ROOMIA_JOB").is_none(),
        "a job cannot add claims: this command requires the room leader or user"
    );
    let workspace = room.workspace();
    let vault = Vault::at(room.path(), &workspace);
    ensure!(vault.exists(), "no vault yet: run `roomia vault init`");
    with_actor(room, |actor| {
        let evidence = lines
            .iter()
            .map(|value| {
                let (file, first, last) = line_range(value)?;
                let file = workspace_relative(&workspace, cwd, Path::new(file))?;
                vault.quote(&file, first, last)
            })
            .collect::<Result<Vec<_>>>()?;
        let claim = vault.file_claim(actor, text, evidence)?;
        Ok(format!("{}\n", claim.id))
    })
}

/// `FILE:FIRST` or `FILE:FIRST-LAST`.
fn line_range(value: &str) -> Result<(&str, usize, usize)> {
    let parsed = value.rsplit_once(':').and_then(|(file, range)| {
        let (first, last) = range.split_once('-').unwrap_or((range, range));
        Some((file, first.parse().ok()?, last.parse().ok()?))
    });
    parsed.with_context(|| format!("{value}: --lines takes FILE:FIRST or FILE:FIRST-LAST"))
}

/// `roomia vault claim list`: one line per stored claim, without checking it.
pub fn list_claims(room: &Room) -> Result<String> {
    let vault = Vault::at(room.path(), &room.workspace());
    if !vault.exists() {
        return Ok(NO_VAULT.to_owned());
    }
    let found = vault.claims()?;
    let mut out = String::new();
    for claim in &found.claims {
        let places: Vec<String> = claim
            .evidence
            .iter()
            .map(|evidence| format!("{}:{}", evidence.file, evidence.line))
            .collect();
        let _ = writeln!(
            out,
            "{}: {} ({}; {}, {})",
            claim.id,
            claim.text,
            places.join(", "),
            claim.writer,
            claim.created
        );
    }
    for (id, error) in &found.unreadable {
        let _ = writeln!(out, "{id}: unreadable: {error}");
    }
    if out.is_empty() {
        out.push_str("No claims.\n");
    }
    Ok(out)
}

/// The claim's label, id and text, then how each piece of its evidence stands.
fn write_check(out: &mut String, claim: &Claim, check: &ClaimCheck) {
    let _ = writeln!(out, "{}  {}: {}", check.label(), claim.id, claim.text);
    for evidence in &check.evidence {
        for line in evidence.describe().lines() {
            let _ = writeln!(out, "  {line}");
        }
    }
}

/// `roomia vault claim at FILE:LINE`: the claims that quote this line, wherever their lines were
/// when they were written.
pub fn claims_at(room: &Room, cwd: &Path, place: &str) -> Result<String> {
    let workspace = room.workspace();
    let vault = Vault::at(room.path(), &workspace);
    if !vault.exists() {
        return Ok(NO_VAULT.to_owned());
    }
    let (file, line) = place
        .rsplit_once(':')
        .and_then(|(file, line)| Some((file, line.parse::<usize>().ok()?)))
        .filter(|(_, line)| *line > 0)
        .with_context(|| format!("{place}: expected FILE:LINE"))?;
    let file = workspace_relative(&workspace, cwd, Path::new(file))?;
    let found = vault.claims_at(&file, line)?;
    let mut out = String::new();
    for (claim, check) in &found.claims {
        write_check(&mut out, claim, check);
    }
    if out.is_empty() {
        let _ = writeln!(out, "No claim quotes {file}:{line}.");
    }
    for (id, error) in &found.unreadable {
        let _ = writeln!(out, "needs a look  {id}: unreadable: {error}");
    }
    Ok(out)
}

/// `roomia vault claim check [ID...]`: whether the quoted lines of each claim (all without ID)
/// still hold in the workspace. No record changes.
pub fn check_claims(room: &Room, ids: &[String]) -> Result<String> {
    let vault = Vault::at(room.path(), &room.workspace());
    if !vault.exists() {
        return Ok(NO_VAULT.to_owned());
    }
    let mut found = vault.claims()?;
    if !ids.is_empty() {
        for id in ids {
            ensure!(
                found.claims.iter().any(|claim| claim.id == *id)
                    || found.unreadable.iter().any(|(other, _)| other == id),
                "no claim {id}"
            );
        }
        found.claims.retain(|claim| ids.contains(&claim.id));
        found.unreadable.retain(|(id, _)| ids.contains(id));
    }
    let mut out = String::new();
    for (claim, check) in found.claims.iter().zip(vault.check_claims(&found.claims)) {
        write_check(&mut out, claim, &check);
    }
    for (id, error) in &found.unreadable {
        let _ = writeln!(out, "needs a look  {id}: unreadable: {error}");
    }
    if out.is_empty() {
        out.push_str("No claims.\n");
    }
    Ok(out)
}

/// The lines `roomia vault stats` prints: totals and threshold checks from `vault-metrics.jsonl`.
pub fn stats(room: &Room) -> Result<String> {
    let vault = Vault::at(room.path(), &room.workspace());
    if !vault.exists() {
        return Ok("This room has no vault yet; `roomia vault init` creates it.\n".to_owned());
    }
    let summary = metrics::load_stats(room.path())?;
    Ok(metrics::format_stats(&summary))
}

/// `roomia vault inventory`: scan the workspace, add the clap commands of `root` and the MCP
/// tools, and write `vault-inventory.json` in the room. Returns the line to print.
pub fn inventory(room: &Room, root: &clap::Command) -> Result<String> {
    use roomia_core::vault::inventory::{self, CommandEntry, CommandOption, Options};

    let workspace = room.workspace();
    let mut found = inventory::collect(
        &workspace,
        &Options {
            room: Some(room.path().to_owned()),
            ..Options::default()
        },
    )?;
    let mut commands = Vec::new();
    // roomia's own commands and tools describe only its own source tree; in another project
    // they would be hundreds of notes about a different program.
    let own = workspace.join("crates/roomia-cli/Cargo.toml").is_file();
    if own {
        walk_clap(root, "roomia", &mut commands);
    }
    let tools = if own {
        crate::mcp::tools(room)
    } else {
        Vec::new()
    };
    for tool in tools {
        let name = tool["name"].as_str().unwrap_or_default().to_owned();
        let options = tool["inputSchema"]["properties"]
            .as_object()
            .map(|props| {
                props
                    .iter()
                    .map(|(key, value)| CommandOption {
                        name: key.clone(),
                        help: value["description"].as_str().map(str::to_owned),
                    })
                    .collect()
            })
            .unwrap_or_default();
        commands.push(CommandEntry {
            name,
            surface: "mcp".to_owned(),
            about: tool["description"].as_str().map(str::to_owned),
            source: Some("crates/roomia-cli/src/mcp.rs".to_owned()),
            cli_equivalent: None,
            options,
            schema: Some(tool["inputSchema"].clone()),
        });
    }
    found.commands = commands;
    let path = room.path().join("vault-inventory.json");
    inventory::save(&path, &found)?;
    Ok(format!(
        "Inventory written to {}: {} files, {} commands and tools.\n",
        path.display(),
        found.files.len(),
        found.commands.len()
    ))
}

fn walk_clap(
    command: &clap::Command,
    name: &str,
    out: &mut Vec<roomia_core::vault::inventory::CommandEntry>,
) {
    use roomia_core::vault::inventory::{CommandEntry, CommandOption};

    for sub in command.get_subcommands().filter(|sub| !sub.is_hide_set()) {
        let full = format!("{name} {}", sub.get_name());
        let options = sub
            .get_arguments()
            .filter(|arg| !arg.is_hide_set() && arg.get_id() != "help" && arg.get_id() != "version")
            .map(|arg| CommandOption {
                name: match (arg.get_long(), arg.get_value_names()) {
                    (Some(long), _) => format!("--{long}"),
                    (None, Some(names)) => names
                        .iter()
                        .map(|n| n.to_string())
                        .collect::<Vec<_>>()
                        .join(" "),
                    (None, None) => arg.get_id().to_string(),
                },
                help: arg.get_help().map(|help| help.to_string()),
            })
            .collect();
        out.push(CommandEntry {
            name: full.clone(),
            surface: "cli".to_owned(),
            about: sub.get_about().map(|about| about.to_string()),
            source: Some("crates/roomia-cli/src/main.rs".to_owned()),
            cli_equivalent: None,
            options,
            schema: None,
        });
        walk_clap(sub, &full, out);
    }
}

/// The lines `roomia vault link` prints. Without `apply` nothing is written; with it the
/// links are committed as `roomia` with the `Roomia-Kind: link` trailer.
pub fn link(room: &Room, apply: bool) -> Result<String> {
    let vault = Vault::at(room.path(), &room.workspace());
    if !vault.exists() {
        return Ok("This room has no vault yet; `roomia vault init` creates it.\n".to_owned());
    }
    let run = vault.link(None, apply)?;
    if run.changed.is_empty() {
        return Ok("Nothing to link.\n".to_owned());
    }
    let mut out = if apply {
        format!(
            "Linked {} mentions in {} notes:\n",
            run.added,
            run.changed.len()
        )
    } else {
        format!(
            "{} notes would gain {} links (dry run; --apply writes them):\n",
            run.changed.len(),
            run.added
        )
    };
    for path in &run.changed {
        let _ = writeln!(out, "- {path}");
    }
    Ok(out)
}

/// What one garden call returned.
struct GardenCall {
    agent: String,
    account: String,
    model: Option<String>,
    job: Option<String>,
    tokens: u64,
    text: String,
}

/// The agent a garden call goes to and the model it names, if any.
#[derive(Clone, Copy)]
struct Writer<'a> {
    /// `auto` routes the call by `kind = "vault"`.
    agent: &'a str,
    model: Option<&'a str>,
}

impl<'a> Writer<'a> {
    /// `agent` with its own default model.
    fn of(agent: &'a str) -> Self {
        Self { agent, model: None }
    }
}

/// The gardeners of a run.
#[derive(Clone, Copy)]
struct Gardeners<'a> {
    /// Agents listing `routes = ["vault"]`, for the retry.
    names: &'a [String],
    /// Who each batch goes to first.
    first: Writer<'a>,
}

/// Runs one read-only garden job by `writer` and waits for its reply.
fn call_gardener(
    room: &Room,
    writer: Writer<'_>,
    packet: &str,
    batch: &Batch,
) -> Result<GardenCall> {
    call_garden_job(
        room,
        writer.agent,
        packet,
        (writer.agent == "auto").then_some(garden::ROUTE_KIND),
        format!("{}{}", garden::BATCH_REASON_PREFIX, batch.id),
        writer.model,
        false,
        None,
    )
}

/// With `alone` the packet is all the call gets: a fresh session, and
/// [`crate::calls::Options::packet`]. Without a `role` the call gets the usual one.
#[allow(clippy::too_many_arguments)]
fn call_garden_job(
    room: &Room,
    agent: &str,
    packet: &str,
    kind: Option<&str>,
    reason: String,
    model: Option<&str>,
    alone: bool,
    role: Option<Role>,
) -> Result<GardenCall> {
    let started = crate::calls::call(
        room,
        agent,
        packet,
        crate::calls::Options {
            model: model.map(str::to_owned),
            model_reason: model
                .map(|_| "The person picked this model for the vault work.".to_owned()),
            kind: kind.map(str::to_owned),
            read_only: true,
            role: role.map(|role| role.name().to_owned()),
            // Garden and review jobs only read, anywhere the packet points (#227).
            access: Some(roomia_core::access::JobAccess {
                read: vec![".".to_owned()],
                ..Default::default()
            }),
            no_report: true,
            packet: alone,
            continuation: alone.then_some(roomia_core::call_policy::Continue::Latest(false)),
            background: Some(true),
            interactive: false,
            plan: Some(crate::calls::PlanMembership::Outside(reason)),
            ..Default::default()
        },
    )?;
    let id = started["id"]
        .as_str()
        .context("garden job did not return an ID")?;
    let result = Jobs::new(room).wait(&format!("id {id}"), None)?;
    let field = |name: &str| result[name].as_str().map(str::to_owned);
    let tokens = ["input_tokens", "output_tokens"]
        .iter()
        .filter_map(|name| result[*name].as_u64())
        .sum();
    Ok(GardenCall {
        agent: field("agent").unwrap_or_else(|| agent.to_owned()),
        account: field("account")
            .or_else(|| field("agent"))
            .unwrap_or_else(|| agent.to_owned()),
        model: field("model"),
        job: Some(id.to_owned()),
        tokens,
        text: field("text").unwrap_or_default(),
    })
}

/// Queues one read-only `kind = "review"` job per note of `run` picked by
/// [`Vault::review_targets`], waits for each reply and files it with [`Vault::garden_review`].
/// A review that fails only warns: the notes stay as they are.
fn review_run(room: &Room, vault: &Vault, run: &GardenRun, out: &mut String) {
    for note in vault.review_targets(&run.filed) {
        let reviewed = vault.review_packet(&note).and_then(|packet| {
            let call = call_reviewer(room, &packet, &note)?;
            let by = garden::ReviewAuthor {
                reviewer: &call.account,
                author: &run.account,
                model: run.model.as_deref().unwrap_or(""),
                job: call.job.as_deref(),
                tokens: call.tokens,
            };
            vault.garden_review(&note, &call.text, &by)
        });
        match reviewed {
            Ok(Some(done)) => {
                let _ = writeln!(
                    out,
                    "  review {note}: {:.1}/10{}{}",
                    done.score,
                    if done.verified { ", verified" } else { "" },
                    if done.requeued { ", queued again" } else { "" },
                );
            }
            Ok(None) => {
                let _ = writeln!(out, "  review {note}: the reply had no readable scores");
            }
            Err(error) => {
                let _ = writeln!(out, "  review {note}: not done: {error:#}");
            }
        }
    }
}

/// Runs one read-only review job (`auto` routes it by `kind = "review"`) and waits for it.
fn call_reviewer(room: &Room, packet: &str, note: &str) -> Result<GardenCall> {
    call_garden_job(
        room,
        "auto",
        packet,
        Some("review"),
        format!("{}{note}", garden::REVIEW_REASON_PREFIX),
        None,
        false,
        None,
    )
}

/// `roomia vault review [--apply] [--count N] [--agent A] [--model M]`: the notes never
/// reviewed or changed since their last review, in [`garden::order_notes`] order. Without
/// `--apply` the counts and the first notes; with it, one read-only review job per note of the
/// first N (all when no count) on `agent` (`auto` routes by `kind = "review"`), each reply filed
/// with [`Vault::garden_review`], until the notes or `[vault] garden_daily_tokens` run out.
pub fn review(
    room: &Room,
    apply: bool,
    selection: ReviewSelection,
    count: Option<usize>,
    agent: Option<&str>,
    model: Option<&str>,
) -> Result<String> {
    let vault = Vault::at(room.path(), &room.workspace());
    ensure!(vault.exists(), "no vault yet: run `roomia vault init`");
    let plan = vault.review_plan()?.selected(selection);
    let notes = plan.take(count.unwrap_or(plan.notes()));
    let mut out = format!(
        "Review: {} pending ({} never reviewed, {} changed since), {} current; today {} of {} tokens spent.\n",
        plan.notes(),
        plan.never,
        plan.changed,
        plan.current,
        plan.spent,
        plan.limit
    );
    if !apply {
        for note in notes.iter().take(BATCH_LIST * 2) {
            let _ = writeln!(
                out,
                "- {} ({:?}, ~{} tokens)",
                note.note, note.state, note.tokens
            );
        }
        if !notes.is_empty() {
            out.push_str("Nothing sent; run `roomia vault review --apply` to call a reviewer.\n");
        }
        return Ok(out);
    }
    ensure!(
        plan.limit > 0,
        "[vault] garden_daily_tokens is 0 in room.toml: reviewing is off"
    );
    let agent = agent.unwrap_or("auto");
    let (mut spent, mut reviewed, mut verified, mut requeued, mut failed) =
        (plan.spent, 0, 0, 0, 0);
    for note in notes {
        if spent.saturating_add(note.tokens) > plan.limit {
            let _ = writeln!(out, "Stopped at {}: the daily budget is spent.", note.note);
            break;
        }
        eprintln!("Review: {}...", note.note);
        let done = vault.review_packet(&note.note).and_then(|packet| {
            let call = call_garden_job(
                room,
                agent,
                &packet,
                (agent == "auto").then_some("review"),
                format!("{}{}", garden::PENDING_REVIEW_REASON_PREFIX, note.note),
                model,
                false,
                None,
            )?;
            let tokens = if call.tokens == 0 {
                note.tokens
            } else {
                call.tokens
            };
            spent = spent.saturating_add(tokens);
            let by = garden::ReviewAuthor {
                reviewer: &call.account,
                author: &note.author,
                model: "",
                job: call.job.as_deref(),
                tokens,
            };
            vault.garden_review(&note.note, &call.text, &by)
        });
        match done {
            Ok(Some(done)) => {
                reviewed += 1;
                verified += usize::from(done.verified);
                requeued += usize::from(done.requeued);
                let _ = writeln!(out, "- {}: {:.1}/10", note.note, done.score);
            }
            Ok(None) => {
                failed += 1;
                let _ = writeln!(out, "- {}: the reply had no readable scores", note.note);
            }
            Err(error) => {
                failed += 1;
                let _ = writeln!(out, "- {}: not done: {error:#}", note.note);
                if stops_the_run(&format!("{error:#}")) {
                    break;
                }
            }
        }
    }
    let _ = writeln!(
        out,
        "Review done: {reviewed} reviewed, {failed} failed, {verified} verified, {requeued} queued again; today {spent} of {} tokens spent.",
        plan.limit
    );
    Ok(out)
}

/// Why the jobs of an explain run belong to no plan.
const EXPLAIN_REASON: &str = "roomia vault explain: one writer call of the wiki";
const AUTO_EXPLAIN_REASON: &str = "roomia vault explain --auto: refresh wiki after a job landed";

/// `roomia vault explain --auto`: refreshes the wiki pages of parts queued by landed jobs, using
/// `[vault] wiki_agent` (or the cheap default agent when unset). Failures are logged without
/// failing the landing that spawned it.
pub fn explain_auto(room: &Room, language: Option<&str>) -> Result<()> {
    let vault = Vault::at(room.path(), &room.workspace());
    if !vault.exists() || !vault.wiki() || !vault.wiki_auto_update() {
        say("Auto wiki: wiki or wiki_auto_update is off.");
        return Ok(());
    }
    // A landing may queue parts while a pass is ending, and its own pass finds the lock held:
    // so the queue is looked at again after the lock is let go.
    loop {
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(room.path().join(".vault-wiki-auto.lock"))
            .context("could not open the auto-wiki lock")?;
        match lock.try_lock_file() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                say("Auto wiki: a pass is already running.");
                return Ok(());
            }
            Err(TryLockError::Error(error)) => {
                return Err(error).context("could not lock the auto-wiki pass");
            }
        }
        let drained = drain_wiki_queue(room, &vault, language)?;
        drop(lock);
        let on = vault.wiki() && vault.wiki_auto_update();
        if !drained || !on || !vault.wiki_auto_pending() {
            return Ok(());
        }
    }
}

/// Refreshes the queued parts until none is left (`true`), or until the pass has to end; what
/// was not written then stays queued for the next landing.
fn drain_wiki_queue(room: &Room, vault: &Vault, language: Option<&str>) -> Result<bool> {
    let agent = match vault.wiki_agent() {
        Some(agent) => agent,
        None => {
            let agents = garden::review_agents(room)?;
            let Some(index) = garden::cheap_reviewer(&agents) else {
                say("Auto wiki: no installed, enabled agent.");
                return Ok(false);
            };
            agents[index].agent.clone()
        }
    };
    let language = language.map_or_else(app_language, str::to_owned);
    // `wiki_model` is read only with a `wiki_agent`, so it never reaches a default agent.
    let model = vault.wiki_model();
    while vault.wiki() && vault.wiki_auto_update() {
        let Some((parts, files)) = vault.take_wiki_auto()? else {
            break;
        };
        let outcome = vault.refresh_wiki_parts(
            &parts,
            &files,
            &language,
            |prompt| {
                let reason = AUTO_EXPLAIN_REASON.to_owned();
                // A writer only reads, as in `explain`.
                let role = Some(roomia_core::roles::Role::Viewer);
                let model = model.as_deref();
                let call = call_garden_job(room, &agent, prompt, None, reason, model, true, role)?;
                Ok(Answer {
                    text: call.text,
                    writer: call.account,
                    job: call.job.unwrap_or_default(),
                })
            },
            || !vault.wiki_auto_update(),
            explain_step,
        );
        match outcome {
            Ok(Some(done)) => {
                let end = if done.stopped || done.failed.is_some() {
                    "stopped"
                } else {
                    "done"
                };
                say(&format!(
                    "Explain {end}: {} calls made, {} left, {} pages written, {} claims filed",
                    done.made, done.left, done.pages, done.claims
                ));
                say_review(&done);
                if done.stopped || done.failed.is_some() {
                    // The changed files were already forgotten from the run log: naming them
                    // again would pay twice for the calls that were answered.
                    vault.requeue_wiki_auto(&parts, &Default::default())?;
                    if let Some(error) = done.failed {
                        say(&format!("Auto wiki stopped: {error}"));
                    }
                    return Ok(false);
                }
            }
            Ok(None) => {}
            Err(error) => {
                vault.requeue_wiki_auto(&parts, &files)?;
                let message = format!("{error:#}");
                if message.contains("already going") {
                    say("Auto wiki: an explain run is already going.");
                } else {
                    say(&format!("Auto wiki stopped: {message}"));
                }
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// `roomia vault explain --part NAME... [--apply --agent A]`: wiki pages for the chosen parts
/// from one read-only job per planned call, continuing from the run log. Without `--apply`,
/// shows only what is left. Prints lines as they happen for the app. With `stop_on_stdin`, a
/// line or EOF stops the run once calls in flight finish.
#[allow(clippy::too_many_arguments)]
pub fn explain(
    room: &Room,
    parts: &[String],
    agent: Option<&str>,
    model: Option<&str>,
    language: Option<&str>,
    apply: bool,
    stop_on_stdin: bool,
    parallel: u8,
) -> Result<()> {
    let vault = Vault::at(room.path(), &room.workspace());
    let planned = vault.explain_plan(&parts.iter().cloned().collect())?;
    let language = language.map_or_else(app_language, str::to_owned);
    if !apply {
        let calls = planned.remaining()?.len();
        let estimate = planned.estimate();
        say(&format!(
            "Explain: {calls} calls to make, of {} for these parts; about {} tokens from \
             nothing; pages in {language}.",
            estimate.writer_calls,
            estimate.writing.read + estimate.writing.written,
        ));
        say("Nothing sent; run again with `--apply --agent NAME`.");
        return Ok(());
    }
    let agent = agent.context("name the agent to call with --agent")?;
    let stop = Arc::new(AtomicBool::new(false));
    if stop_on_stdin {
        stop_on_input(stop.clone());
    }
    let done = vault.run_explain_parallel(
        &planned,
        &language,
        usize::from(parallel),
        |prompt| {
            let reason = EXPLAIN_REASON.to_owned();
            let role = Some(Role::Viewer);
            let call = call_garden_job(room, agent, prompt, None, reason, model, true, role)?;
            Ok(Answer {
                text: call.text,
                writer: call.account,
                job: call.job.unwrap_or_default(),
            })
        },
        || stop.load(Ordering::Relaxed),
        explain_step,
    )?;
    if !done.kept.is_empty() {
        say(&format!(
            "Kept as a person left them: {}",
            done.kept.join(", ")
        ));
    }
    let end = if done.stopped || done.failed.is_some() {
        "stopped"
    } else {
        "done"
    };
    say(&format!(
        "Explain {end}: {} calls made, {} left, {} pages written, {} claims filed",
        done.made, done.left, done.pages, done.claims
    ));
    say_review(&done);
    if let Some(error) = done.failed {
        bail!(
            "explaining stopped at a failed call (what was answered is saved; run it again to \
             go on): {error}"
        );
    }
    Ok(())
}

/// The app's language setting, which the pages follow.
fn app_language() -> String {
    let (language, warning) = language_of(roomia_core::settings::SettingsFile::load_default());
    if let Some(warning) = warning {
        eprintln!("{warning}");
    }
    language
}

/// The language of a settings read, English by default, and why the file was ignored.
fn language_of(read: Result<roomia_core::settings::SettingsFile>) -> (String, Option<String>) {
    let (language, warning) = match read {
        Ok(file) => (file.settings().language.clone(), None),
        Err(error) => (
            String::new(),
            Some(format!("settings ignored, using English: {error:#}")),
        ),
    };
    if language.is_empty() {
        ("en".to_owned(), warning)
    } else {
        (language, warning)
    }
}

fn stop_on_input(stop: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        // A line or the end of input: the app closes its end to stop, and also when it quits.
        let _ = std::io::stdin().read_line(&mut String::new());
        stop.store(true, Ordering::Relaxed);
    });
}

/// Prints a line. A reader that went away must not end a run with a paid reply in hand.
fn say(line: &str) {
    use std::io::Write as _;
    let _ = writeln!(std::io::stdout(), "{line}");
}

/// The size of the review packet a run prepared, when there are claims to review.
fn say_review(done: &Explained) {
    if let Some(review) = &done.review
        && review.claims > 0
    {
        say(&format!(
            "  review packet: {} need a look, {} sampled of {} claims, about {} tokens",
            review.risky, review.sampled, review.claims, review.tokens
        ));
    }
}

fn explain_step(step: Progress<'_>) {
    match step {
        Progress::Calls(total) => say(&format!("Explain: {total} calls to make.")),
        Progress::LeftOut {
            number,
            file,
            reason,
        } => {
            let prefix = number.map_or_else(String::new, |n| format!("call {n}: "));
            say(&format!("  {prefix}left out {file}: {reason}"));
        }
        Progress::Failed { number } => say(&format!("  call {number} failed")),
        Progress::Calling {
            number,
            total,
            files,
        } => say(&format!("Explain call {number} of {total}: {files} files")),
        Progress::Answered {
            number,
            notes,
            claims,
            rejected,
        } => {
            say(&format!("  call {number}: {notes} notes, {claims} claims"));
            for refused in rejected {
                let file = refused.file.as_deref().unwrap_or("the reply");
                let line = refused
                    .line
                    .map_or_else(String::new, |line| format!(" (reply line {line})"));
                say(&format!(
                    "  call {number}: refused {file}{line}: {}",
                    refused.reason
                ));
            }
        }
    }
}

/// The day's garden spending and limit, for the budget check before each call.
struct Budget {
    date: String,
    spent: u64,
    limit: u64,
}

impl Budget {
    fn allows(&self, estimate: u64) -> bool {
        self.spent.saturating_add(estimate) <= self.limit
    }
}

/// Calls a gardener for `batch`, files its reply and logs the run. Returns the run, or `None`
/// when the day's budget does not cover the batch. A call that fails is logged with its error
/// and counts as every note failing.
fn garden_attempt(
    room: &Room,
    vault: &Vault,
    found: &inventory::Inventory,
    batch: &Batch,
    writer: Writer<'_>,
    attempt: u32,
    budget: &Mutex<Budget>,
) -> Result<Option<GardenRun>> {
    if batch.items.len() == 1 && batch.items[0].refresh {
        let chunks = vault.refresh_chunks(&batch.items[0])?;
        if chunks.len() > 1 {
            return refresh_attempt(room, vault, found, batch, writer, attempt, budget);
        }
    }
    let packet = vault.garden_packet(batch, found)?;
    let estimate = garden::estimate_tokens(&packet, batch.items.len());
    let date = {
        let mut budget = budget.lock().unwrap_or_else(PoisonError::into_inner);
        if !budget.allows(estimate) {
            return Ok(None);
        }
        // Reserve the estimate so batches running side by side cannot overspend together;
        // the run's real tokens replace it below.
        budget.spent = budget.spent.saturating_add(estimate);
        budget.date.clone()
    };
    let notes: Vec<String> = batch.items.iter().map(|item| item.note.clone()).collect();
    let mut run = GardenRun {
        date,
        batch: batch.id.clone(),
        attempt,
        notes: notes.clone(),
        ..GardenRun::default()
    };
    match call_gardener(room, writer, &packet, batch) {
        Ok(call) => {
            run.agent = call.agent;
            run.account = call.account;
            run.model = call.model;
            run.job = call.job;
            run.tokens = if call.tokens == 0 {
                estimate
            } else {
                call.tokens
            };
            let by = GardenAuthor {
                account: &run.account,
                job: run.job.as_deref(),
            };
            match vault.garden_ingest(batch, &call.text, &by, found) {
                Ok(done) => {
                    for warning in &done.warnings {
                        eprintln!("Warning: {warning}");
                    }
                    run.filed = done.filed;
                    run.removed = done.removed;
                    run.rejected = done.rejected;
                }
                Err(error) => {
                    run.error = Some(format!("{error:#}"));
                    run.rejected = every_note(&notes, "the reply was not filed");
                }
            }
        }
        Err(error) => {
            run.agent = writer.agent.to_owned();
            run.error = Some(format!("{error:#}"));
            run.rejected = every_note(&notes, "the call failed");
        }
    }
    run.at = chrono::Local::now().to_rfc3339();
    {
        let mut budget = budget.lock().unwrap_or_else(PoisonError::into_inner);
        budget.spent = budget
            .spent
            .saturating_sub(estimate)
            .saturating_add(run.tokens);
    }
    garden::record_run(room.path(), &run)?;
    Ok(Some(run))
}

/// Splits every batch that holds a refresh whose diff is over the cap into one batch per item,
/// so the chunked refresh is asked for on its own. A refresh within the cap, and every note
/// that is not a refresh, yields at most one chunk and the batch is left alone.
fn split_chunked(vault: &Vault, batches: Vec<Batch>) -> Result<Vec<Batch>> {
    let mut out = Vec::new();
    for batch in batches {
        let mut chunked = false;
        for item in &batch.items {
            if item.refresh && vault.refresh_chunks(item)?.len() > 1 {
                chunked = true;
                break;
            }
        }
        if !chunked {
            out.push(batch);
            continue;
        }
        let count = batch.items.len();
        for (index, item) in batch.items.into_iter().enumerate() {
            let id = if count == 1 {
                batch.id.clone()
            } else {
                format!("{} #{}", batch.id, index + 1)
            };
            out.push(Batch {
                id,
                group: batch.group.clone(),
                items: vec![item],
            });
        }
    }
    Ok(out)
}

/// Sends a refresh whose diff is larger than the cap in one call per chunk, applied in order
/// and committed once. `garden_attempt` calls it only for such a batch; it returns `None` when
/// the day's budget is spent before the first call.
fn refresh_attempt(
    room: &Room,
    vault: &Vault,
    found: &inventory::Inventory,
    batch: &Batch,
    writer: Writer<'_>,
    attempt: u32,
    budget: &Mutex<Budget>,
) -> Result<Option<GardenRun>> {
    let notes: Vec<String> = batch.items.iter().map(|item| item.note.clone()).collect();
    let mut run = GardenRun {
        date: budget
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .date
            .clone(),
        batch: batch.id.clone(),
        attempt,
        notes: notes.clone(),
        ..GardenRun::default()
    };
    let mut over_budget = false;
    let done = vault.garden_refresh(batch, found, &mut |packet| {
        let estimate = garden::estimate_tokens(packet, 1);
        {
            let mut budget = budget.lock().unwrap_or_else(PoisonError::into_inner);
            if !budget.allows(estimate) {
                over_budget = true;
                return Err(anyhow::anyhow!("the daily budget is spent"));
            }
            budget.spent = budget.spent.saturating_add(estimate);
        }
        match call_gardener(room, writer, packet, batch) {
            Ok(call) => {
                run.agent = call.agent.clone();
                run.account = call.account.clone();
                run.model = call.model.clone();
                run.job = call.job.clone();
                let tokens = if call.tokens == 0 {
                    estimate
                } else {
                    call.tokens
                };
                run.tokens = run.tokens.saturating_add(tokens);
                let mut budget = budget.lock().unwrap_or_else(PoisonError::into_inner);
                budget.spent = budget.spent.saturating_sub(estimate).saturating_add(tokens);
                Ok(garden::GardenReply {
                    text: call.text,
                    account: call.account,
                    job: call.job,
                })
            }
            Err(error) => {
                let mut budget = budget.lock().unwrap_or_else(PoisonError::into_inner);
                budget.spent = budget.spent.saturating_sub(estimate);
                run.agent = writer.agent.to_owned();
                run.error = Some(format!("{error:#}"));
                Err(error)
            }
        }
    });
    run.at = chrono::Local::now().to_rfc3339();
    match done {
        Ok(done) => {
            for warning in &done.warnings {
                eprintln!("Warning: {warning}");
            }
            run.filed = done.filed;
            run.rejected = done.rejected;
        }
        Err(_) if over_budget => {
            if run.tokens == 0 {
                return Ok(None);
            }
        }
        Err(_) => {
            run.rejected = every_note(&notes, "the call failed");
        }
    }
    garden::record_run(room.path(), &run)?;
    Ok(Some(run))
}

/// Why the garden stops pulling new batches.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Halt {
    /// `[vault] garden_daily_tokens` is spent.
    Budget,
    /// A routing error no other batch would get past.
    Run,
}

/// One batch's share of the `--apply` output, its counts and why the run halts.
struct BatchReport {
    text: String,
    filed: usize,
    failed: usize,
    halt: Option<Halt>,
    /// The first attempt found the budget spent: the run prints its "Stopped at" line once.
    stop_line: bool,
}

/// Runs `batch` (attempt 1, its reviews, then the failed notes once more on another gardener)
/// and collects what it printed, what it filed and whether the run should halt.
fn garden_batch(
    room: &Room,
    vault: &Vault,
    found: &inventory::Inventory,
    batch: &Batch,
    gardeners: Gardeners<'_>,
    budget: &Mutex<Budget>,
) -> Result<BatchReport> {
    let mut report = BatchReport {
        text: String::new(),
        filed: 0,
        failed: 0,
        halt: None,
        stop_line: false,
    };
    eprintln!("Garden: {} ({} notes)...", batch.id, batch.items.len());
    let Some(first) = garden_attempt(room, vault, found, batch, gardeners.first, 1, budget)? else {
        report.halt = Some(Halt::Budget);
        report.stop_line = true;
        return Ok(report);
    };
    run_line(&mut report.text, &first);
    review_run(room, vault, &first, &mut report.text);
    report.filed += first.filed.len();
    if first.error.as_deref().is_some_and(stops_the_run) {
        report.failed += first.rejected.len();
        report.halt = Some(Halt::Run);
        return Ok(report);
    }
    let retry: Vec<String> = first.rejected.iter().map(|r| r.note.clone()).collect();
    if retry.is_empty() {
        return Ok(report);
    }
    let other = gardeners
        .names
        .iter()
        .find(|agent| **agent != first.agent && **agent != first.account);
    let Some(other) = other else {
        let _ = writeln!(
            report.text,
            "  no other gardener for the retry; the notes stay as they are"
        );
        report.failed += retry.len();
        return Ok(report);
    };
    let again = batch.only(&retry);
    match garden_attempt(room, vault, found, &again, Writer::of(other), 2, budget)? {
        Some(second) => {
            run_line(&mut report.text, &second);
            review_run(room, vault, &second, &mut report.text);
            report.filed += second.filed.len();
            report.failed += second.rejected.len();
        }
        None => {
            report.failed += retry.len();
            report.halt = Some(Halt::Budget);
            let _ = writeln!(
                report.text,
                "Stopped before the retry of {}: the daily budget is spent.",
                batch.id
            );
        }
    }
    Ok(report)
}

fn every_note(notes: &[String], reason: &str) -> Vec<garden::Rejection> {
    notes
        .iter()
        .map(|note| garden::Rejection {
            note: note.clone(),
            reasons: vec![reason.to_owned()],
        })
        .collect()
}

/// A routing error no other batch would get past.
fn stops_the_run(error: &str) -> bool {
    error.contains("no agent lists routes")
        || error.contains("no eligible installed agent for kind")
        || error.contains(roomia_core::route::NO_AGENTS_INSTALLED)
}

fn run_line(out: &mut String, run: &GardenRun) {
    let _ = write!(
        out,
        "{}{}: {} filed, {} not filed",
        run.batch,
        if run.attempt > 1 { " (retry)" } else { "" },
        run.filed.len(),
        run.rejected.len()
    );
    if !run.removed.is_empty() {
        let _ = write!(out, ", {} stubs removed", run.removed.len());
    }
    let _ = writeln!(out, " · {} · {} tokens", run.agent, run.tokens);
    if let Some(error) = &run.error {
        let first = error.lines().next().unwrap_or_default();
        let _ = writeln!(out, "  error: {first}");
    }
    for rejection in run.rejected.iter().take(8) {
        let _ = writeln!(
            out,
            "  {}: {}",
            rejection.note,
            rejection.reasons.join("; ")
        );
    }
}

/// `roomia vault garden [--apply] [--only PATH] [--packet N]`: without `--apply`, shows the
/// batches from stubs and queue plus the day's budget (or batch N's prompt). With it, runs one
/// read-only `kind = "vault"` job per batch, in parallel up to free chairs and
/// `garden.max_parallel`, validating and filing each reply; failed notes retry once on
/// another agent listing `routes = ["vault"]`, until batches or `[vault] garden_daily_tokens`
/// run out. `agent` takes each batch first instead of the routed one, with `model` if named.
#[allow(clippy::too_many_arguments)]
pub fn garden(
    room: &Room,
    cwd: &Path,
    apply: bool,
    only: Option<&Path>,
    selection: GardenSelection,
    packet: Option<usize>,
    count: Option<usize>,
    agent: Option<&str>,
    model: Option<&str>,
) -> Result<String> {
    let workspace = room.workspace();
    let vault = Vault::at(room.path(), &workspace);
    ensure!(vault.exists(), "no vault yet: run `roomia vault init`");
    let found = inventory::load(&room.path().join(roomia_core::vault::INVENTORY_FILE))
        .context("run `roomia vault inventory` and `roomia vault scaffold --apply` first")?;
    let only = only
        .map(|path| workspace_relative(&workspace, cwd, path))
        .transpose()?;
    let mut batches = vault.garden_plan_selected(&found, only.as_deref(), selection)?;
    if let Some(count) = count {
        let ages = vault.plan_ages(&batches);
        batches = garden::take_notes(&batches, &ages, count);
    }
    batches = split_chunked(&vault, batches)?;
    if let Some(number) = packet {
        let batch = number
            .checked_sub(1)
            .and_then(|index| batches.get(index))
            .with_context(|| format!("no batch {number}: there are {}", batches.len()))?;
        return vault.garden_packet(batch, &found);
    }
    let date = chrono::Local::now().format("%Y-%m-%d").to_string();
    let budget = Budget {
        spent: garden::spent_on(room.path(), &date),
        date,
        limit: vault.garden_daily_tokens(),
    };
    let settings = roomia_core::route::Settings::load(room.path())?;
    let gardeners = garden::gardeners(&settings);
    let notes: usize = batches.iter().map(|batch| batch.items.len()).sum();
    let mut out = format!(
        "Garden: {} batches, {notes} notes; today {} of {} tokens spent.\n",
        batches.len(),
        budget.spent,
        budget.limit
    );
    if gardeners.is_empty() {
        out.push_str("No agent lists routes = [\"vault\"] in routing.toml; add it to a free or cheap agent.\n");
    } else {
        let _ = writeln!(
            out,
            "Gardeners (routes = [\"vault\"]): {}",
            gardeners.join(", ")
        );
    }
    if !apply {
        for batch in &batches {
            let _ = writeln!(
                out,
                "- {}: {} notes, {} source lines",
                batch.id,
                batch.items.len(),
                batch.lines()
            );
            for item in batch.items.iter().take(BATCH_LIST) {
                let what = match (&item.reason, item.refresh) {
                    (Some(reason), true) => format!("refresh: {reason}"),
                    (Some(reason), false) => reason.clone(),
                    (None, _) => "stub".to_owned(),
                };
                let outline = if item.outline { ", outline" } else { "" };
                let _ = writeln!(
                    out,
                    "  {} ({}{outline}; {what})",
                    item.note,
                    item.kind.name()
                );
            }
        }
        if !batches.is_empty() {
            out.push_str(
                "Nothing sent; run `roomia vault garden --apply` to call the gardeners.\n",
            );
        }
        return Ok(out);
    }
    ensure!(
        !gardeners.is_empty(),
        "no agent lists routes = [\"vault\"]; add it to a free or cheap agent in routing.toml"
    );
    ensure!(
        budget.limit > 0,
        "[vault] garden_daily_tokens is 0 in room.toml: gardening is off"
    );
    if let Some(agent) = agent {
        ensure!(
            gardeners.iter().any(|name| name == agent),
            "{agent} does not list routes = [\"vault\"] in routing.toml"
        );
    }
    let gardeners = Gardeners {
        names: &gardeners,
        first: Writer {
            agent: agent.unwrap_or("auto"),
            model,
        },
    };
    apply_batches(room, &vault, &found, batches, gardeners, budget, &mut out)?;
    Ok(out)
}

/// Runs `batches` side by side on up to `garden.max_parallel` workers, never more than the
/// room's free chairs; each call still takes a chair through the job queue like any call. Each
/// batch gets the manual run's attempt, reviews and one retry, and appends its lines and the
/// closing "Garden done" line to `out`.
fn apply_batches(
    room: &Room,
    vault: &Vault,
    found: &inventory::Inventory,
    batches: Vec<Batch>,
    gardeners: Gardeners<'_>,
    budget: Budget,
    out: &mut String,
) -> Result<()> {
    let parallel = roomia_core::settings::SettingsFile::load_default()
        .context("reading settings.json")?
        .settings()
        .garden
        .max_parallel;
    let workers = parallel
        .min(Jobs::new(room).free_chairs()?.max(1))
        .min(batches.len())
        .max(1);
    let budget = Mutex::new(budget);
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let mut done: Vec<(usize, Result<BatchReport>)> = Vec::new();
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                scope.spawn(|| {
                    let mut done = Vec::new();
                    loop {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some(batch) = batches.get(index) else {
                            break;
                        };
                        let report = garden_batch(room, vault, found, batch, gardeners, &budget);
                        if report.is_err()
                            || report.as_ref().is_ok_and(|report| report.halt.is_some())
                        {
                            stop.store(true, Ordering::Relaxed);
                        }
                        done.push((index, report));
                    }
                    done
                })
            })
            .collect();
        for handle in handles {
            match handle.join() {
                Ok(batch) => done.extend(batch),
                Err(panic) => std::panic::resume_unwind(panic),
            }
        }
    });
    done.sort_by_key(|(index, _)| *index);
    let mut attempted = vec![false; batches.len()];
    for (index, _) in &done {
        attempted[*index] = true;
    }
    let budget_halted = done.iter().any(|(_, report)| {
        report
            .as_ref()
            .is_ok_and(|report| report.halt == Some(Halt::Budget))
    });
    let (mut filed, mut failed) = (0, 0);
    let mut stopped = false;
    for (index, report) in done {
        let report = report?;
        if report.stop_line && !stopped {
            stopped = true;
            let _ = writeln!(
                out,
                "Stopped at {}: the daily budget is spent; run --apply again tomorrow.",
                batches[index].id
            );
        }
        out.push_str(&report.text);
        filed += report.filed;
        failed += report.failed;
    }
    // A retry that found the budget spent stops the run before any later batch prints its own
    // "Stopped at" line; name the first batch that never ran, as the sequential loop did.
    if !stopped
        && budget_halted
        && let Some(index) = attempted.iter().position(|ran| !*ran)
    {
        let _ = writeln!(
            out,
            "Stopped at {}: the daily budget is spent; run --apply again tomorrow.",
            batches[index].id
        );
    }
    let (spent, limit) = {
        let budget = budget.lock().unwrap_or_else(PoisonError::into_inner);
        (budget.spent, budget.limit)
    };
    let _ = writeln!(
        out,
        "Garden done: {filed} filed, {failed} left as they were; today {spent} of {limit} tokens spent. Log: {}",
        room.path().join(garden::LOG_FILE).display()
    );
    Ok(())
}

/// `roomia vault garden --auto`: the batches [`garden::auto_batches`] picks by itself — the
/// first batch of each source folder with [`garden::AUTO_BATCH_NOTES`] or more queued file or
/// module notes — each started exactly as `--apply` starts one, within `garden.max_parallel`,
/// the room's free chairs and the day's tokens left. Does nothing while
/// `[vault] garden_daily_tokens` is 0.
pub fn run_auto_batches(room: &Room) -> Result<String> {
    let workspace = room.workspace();
    let vault = Vault::at(room.path(), &workspace);
    ensure!(vault.exists(), "no vault yet: run `roomia vault init`");
    let date = chrono::Local::now().format("%Y-%m-%d").to_string();
    let spent = garden::spent_on(room.path(), &date);
    let limit = vault.garden_daily_tokens();
    if limit == 0 {
        return Ok(
            "Auto garden: [vault] garden_daily_tokens is 0 in room.toml: gardening is off.\n"
                .to_owned(),
        );
    }
    // One pass at a time: a landing that fires while one runs starts nothing.
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(room.path().join(".vault-garden.lock"))
        .context("could not open the garden lock")?;
    match lock.try_lock_file() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            return Ok("Auto garden: a pass is already running.\n".to_owned());
        }
        Err(TryLockError::Error(error)) => {
            return Err(error).context("could not lock the garden");
        }
    }
    let _lock = lock;
    let found = inventory::load(&room.path().join(roomia_core::vault::INVENTORY_FILE))
        .context("run `roomia vault inventory` and `roomia vault scaffold --apply` first")?;
    let batches = split_chunked(&vault, vault.garden_plan(&found, None)?)?;
    let costs = vault.garden_costs(&batches, &found)?;
    let estimates: std::collections::BTreeMap<String, u64> = batches
        .iter()
        .zip(&costs)
        .map(|(batch, cost)| (batch.id.clone(), cost.estimate(batch.items.len())))
        .collect();
    let parallel = roomia_core::settings::SettingsFile::load_default()
        .context("reading settings.json")?
        .settings()
        .garden
        .max_parallel;
    let free = Jobs::new(room).free_chairs()?;
    let tokens_left = limit.saturating_sub(spent);
    let picked = garden::auto_batches(&batches, parallel, free, tokens_left, &|batch| {
        estimates.get(&batch.id).copied().unwrap_or(0)
    });
    let mut out = format!(
        "Auto garden: {} of {} batches picked ({} free chairs, {tokens_left} tokens left today).\n",
        picked.len(),
        batches.len(),
        free,
    );
    if picked.is_empty() {
        out.push_str("No source folder has enough queued notes to start a batch by itself.\n");
        return Ok(out);
    }
    let settings = roomia_core::route::Settings::load(room.path())?;
    let gardeners = garden::gardeners(&settings);
    ensure!(
        !gardeners.is_empty(),
        "no agent lists routes = [\"vault\"]; add it to a free or cheap agent in routing.toml"
    );
    apply_batches(
        room,
        &vault,
        &found,
        picked,
        Gardeners {
            names: &gardeners,
            first: Writer::of("auto"),
        },
        Budget { date, spent, limit },
        &mut out,
    )?;
    Ok(out)
}

/// Notes listed per batch by `roomia vault garden` without `--apply`.
const BATCH_LIST: usize = 10;

/// Logs a lookup in the room's metrics when it runs inside a job (`ROOMIA_JOB`). A failed write
/// never fails the lookup.
fn log_lookup(room: &Room, term: &str, hit: bool) {
    if let Ok(job) = env::var("ROOMIA_JOB") {
        let _ = metrics::record_lookup(room.path(), &job, term, hit);
    }
}

/// What `roomia vault find TERM` prints: at most 600 bytes about the notes the term names or
/// contains.
pub fn find(room: &Room, term: &str) -> Result<String> {
    let vault = Vault::at(room.path(), &room.workspace());
    if !vault.exists() {
        return Ok("This room has no vault yet; `roomia vault init` creates it.\n".to_owned());
    }
    let hits = vault.find(term)?;
    log_lookup(room, term, !hits.is_empty());
    Ok(retrieve::format_find(term, &hits))
}

/// What `roomia vault find --all TERM` prints: every match, each with its first section, with
/// no byte limit.
pub fn find_all(room: &Room, term: &str) -> Result<String> {
    let vault = Vault::at(room.path(), &room.workspace());
    if !vault.exists() {
        return Ok(NO_VAULT.to_owned());
    }
    let hits = vault.find_all(term)?;
    log_lookup(room, term, !hits.is_empty());
    if hits.is_empty() {
        return Ok(retrieve::format_find(term, &hits));
    }
    let mut out = String::new();
    for hit in &hits {
        let mut tags = vec![hit.kind.as_str()];
        tags.extend(hit.status.as_deref());
        tags.extend(hit.stale);
        let _ = write!(out, "- {} ({})", hit.path, tags.join(", "));
        if !hit.markers.is_empty() {
            let _ = write!(out, " {}", hit.markers);
        }
        if !hit.summary.is_empty() {
            let _ = write!(out, ": {}", hit.summary);
        }
        out.push('\n');
        if !hit.section.is_empty() {
            let _ = writeln!(out, "  {}", hit.section);
        }
    }
    Ok(out)
}

/// What `roomia vault log` prints: one line per session that passes `filter`, newest first.
pub fn log(room: &Room, filter: &retrieve::LogFilter<'_>) -> Result<String> {
    let vault = Vault::at(room.path(), &room.workspace());
    if !vault.exists() {
        return Ok("This room has no vault yet; `roomia vault init` creates it.\n".to_owned());
    }
    if let Some(since) = filter.since {
        ensure!(
            chrono::NaiveDate::parse_from_str(since.trim(), "%Y-%m-%d").is_ok(),
            "--since takes a date as YYYY-MM-DD, not {since}"
        );
    }
    Ok(retrieve::format_log(&vault.log(filter)?))
}

/// The lines `roomia vault coverage` prints, and whether `--strict` should exit non-zero.
/// `only` limits the count to files and modules under that workspace path.
pub fn coverage(room: &Room, only: Option<&str>) -> Result<(String, bool)> {
    let vault = Vault::at(room.path(), &room.workspace());
    if !vault.exists() {
        return Ok((
            "This room has no vault yet; `roomia vault init` creates it.\n".to_owned(),
            false,
        ));
    }
    let mut found = inventory::load(&room.path().join("vault-inventory.json"))
        .context("run `roomia vault inventory` first")?;
    if let Some(prefix) = only.map(str::trim).filter(|only| !only.is_empty()) {
        let prefix = prefix.trim_matches('/');
        let under = |path: &str| path == prefix || path.starts_with(&format!("{prefix}/"));
        found.files.retain(|file| under(&file.path));
        found.modules.retain(|module| under(&module.path));
        found.commands.clear();
        found.settings.clear();
        found.screens.clear();
        found.programs.clear();
        found.agents.clear();
    }
    let report = vault.coverage(&found)?;
    let min = vault.min_coverage();
    let mut out = format!(
        "Vault coverage: {} expected, {} covered ({:.0}%), {} missing\n",
        report.expected(),
        report.covered(),
        report.ratio() * 100.0,
        report.missing()
    );
    for kind in &report.kinds {
        let _ = writeln!(
            out,
            "{}: {} expected, {} written, {} brief, {} stub, {} missing ({:.0}% covered)",
            kind.kind.name(),
            kind.expected,
            kind.written,
            kind.brief,
            kind.stub,
            kind.missing.len(),
            kind.ratio() * 100.0
        );
        for name in kind.missing.iter().take(20) {
            let _ = writeln!(out, "  missing {name}");
        }
        if kind.missing.len() > 20 {
            let _ = writeln!(out, "  ... and {} more", kind.missing.len() - 20);
        }
    }
    let _ = writeln!(out, "minimum covered: {:.0}%", min * 100.0);
    Ok((out, !report.meets(min)))
}

/// The lines `roomia vault lint` prints, and whether `--strict` should exit non-zero.
pub fn lint(room: &Room, json: bool) -> Result<(String, bool)> {
    let vault = Vault::at(room.path(), &room.workspace());
    if !vault.exists() {
        return Ok((
            if json {
                "null\n".to_owned()
            } else {
                "This room has no vault yet; `roomia vault init` creates it.\n".to_owned()
            },
            false,
        ));
    }
    let report = vault.lint()?;
    let output = if json {
        format!("{}\n", serde_json::to_string_pretty(&report)?)
    } else {
        format_lint(&report)
    };
    Ok((output, report.failed()))
}

/// Counts first, then each non-empty list capped at 20 entries.
fn format_lint(report: &LintReport) -> String {
    let mut out = format!(
        "Vault lint: {} notes, {} broken links, {} orphans, {} uncited, {} duplicates, \
         {} without summary, {} components",
        report.notes,
        report.broken_links.len(),
        report.orphans.len(),
        report.uncited.len(),
        report.duplicates.len(),
        report.missing_summary.len(),
        report.components,
    );
    if report.components > 1 {
        let _ = write!(out, " ({} smaller)", report.smaller_components.len());
    }
    out.push('\n');
    section(
        &mut out,
        "Broken links",
        &report
            .broken_links
            .iter()
            .map(|(note, target)| format!("{note} -> {target}"))
            .collect::<Vec<_>>(),
    );
    section(&mut out, "Orphans", &report.orphans);
    section(&mut out, "Uncited", &report.uncited);
    section(
        &mut out,
        "Duplicates",
        &report
            .duplicates
            .iter()
            .map(|(name, notes)| format!("{name}: {}", notes.join(", ")))
            .collect::<Vec<_>>(),
    );
    section(&mut out, "Missing summaries", &report.missing_summary);
    section(
        &mut out,
        "Missing properties",
        &report
            .missing_properties
            .iter()
            .map(|(note, property)| format!("{note}: {property}"))
            .collect::<Vec<_>>(),
    );
    section(
        &mut out,
        "Empty parent_session",
        &report.empty_parent_session,
    );
    section(
        &mut out,
        "Smaller components",
        &report
            .smaller_components
            .iter()
            .map(|component| {
                let shown: Vec<&str> = component.iter().take(10).map(String::as_str).collect();
                let more = component.len() - shown.len();
                if more == 0 {
                    format!("{} notes: {}", component.len(), shown.join(", "))
                } else {
                    format!(
                        "{} notes: {}, ... and {more} more",
                        component.len(),
                        shown.join(", ")
                    )
                }
            })
            .collect::<Vec<_>>(),
    );
    out
}

/// Appends `title: N` and up to 20 `- item` lines, then "... and N more" when truncated.
fn section(out: &mut String, title: &str, items: &[String]) {
    if items.is_empty() {
        return;
    }
    let _ = writeln!(out, "{title}: {}", items.len());
    for item in items.iter().take(20) {
        let _ = writeln!(out, "- {item}");
    }
    if items.len() > 20 {
        let _ = writeln!(out, "... and {} more", items.len() - 20);
    }
}

/// The lines `roomia vault notes PATH` prints: the vault folder, then one line per active note
/// anchored at PATH, best first, with a flag when its code may have changed.
pub fn notes(room: &Room, cwd: &Path, path: &Path) -> Result<String> {
    let workspace = room.workspace();
    let vault = Vault::at(room.path(), &workspace);
    if !vault.exists() {
        return Ok("This room has no vault yet; `roomia vault init` creates it.\n".to_owned());
    }
    let query = workspace_relative(&workspace, cwd, path)?;
    let shown = if query.is_empty() { "." } else { &query };
    let found = vault.notes(&query)?;
    log_lookup(room, shown, !found.is_empty());
    if found.is_empty() {
        return Ok(format!("No active notes for {shown}.\n"));
    }
    let mut out = format!("Notes for {shown} in {}:\n", vault.root().display());
    for note in &found {
        let kind = match note.note.issue_kind() {
            Some(issue) => format!("{} ({issue})", note.kind()),
            None => note.kind().to_owned(),
        };
        let flag = if note.state.is_stale() {
            format!(" [{}]", note.state.label())
        } else {
            String::new()
        };
        let _ = writeln!(out, "- {kind} {}: {}{flag}", note.path, note.summary());
    }
    Ok(out)
}

/// PATH relative to the workspace, as `a/b` (empty for the workspace itself). An absolute path
/// must be inside the workspace; a relative one is read from `cwd` when `cwd` is inside the
/// workspace, else from the workspace (an agent's own checkout mirrors it).
fn workspace_relative(workspace: &Path, cwd: &Path, path: &Path) -> Result<String> {
    let workspace = roomia_core::platform::os::fs::canonicalize(workspace)
        .unwrap_or_else(|_| workspace.to_owned());
    let cwd = roomia_core::platform::os::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_owned());
    let full = if path.is_absolute() {
        path.to_owned()
    } else if cwd.starts_with(&workspace) {
        cwd.join(path)
    } else {
        workspace.join(path)
    };
    let full = roomia_core::platform::os::fs::canonicalize(&full).unwrap_or_else(|_| clean(&full));
    let Ok(relative) = full.strip_prefix(&workspace) else {
        bail!(
            "{} is outside the workspace {}",
            path.display(),
            workspace.display()
        );
    };
    let parts: Vec<String> = relative
        .components()
        .map(|part| part.as_os_str().to_string_lossy().into_owned())
        .collect();
    Ok(parts.join("/"))
}

/// The path with `.` and `..` resolved by name, for paths that do not exist (any more).
fn clean(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_broken_settings_file_reads_as_english_and_is_named() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("settings.json");
        std::fs::write(&path, "{\"language\": ")?;
        let (language, warning) = language_of(roomia_core::settings::SettingsFile::load(&path));
        assert_eq!(language, "en");
        let warning = warning.context("no warning")?;
        assert!(warning.contains(&path.display().to_string()), "{warning}");
        Ok(())
    }

    #[test]
    fn paths_resolve_against_the_workspace() -> Result<()> {
        let workspace = Path::new("/no/such/workspace");
        let elsewhere = Path::new("/no/such/checkout");
        let inside = Path::new("/no/such/workspace/crates");
        let rel = |cwd: &Path, path: &str| workspace_relative(workspace, cwd, Path::new(path));
        assert_eq!(rel(elsewhere, "crates/a.rs")?, "crates/a.rs");
        assert_eq!(rel(inside, "a.rs")?, "crates/a.rs");
        assert_eq!(rel(inside, "../app/")?, "app");
        assert_eq!(rel(inside, "..")?, "");
        assert_eq!(rel(elsewhere, "/no/such/workspace/app/x.ts")?, "app/x.ts");
        assert!(rel(elsewhere, "/etc/passwd").is_err());
        assert!(rel(inside, "../../x").is_err());
        Ok(())
    }
}
