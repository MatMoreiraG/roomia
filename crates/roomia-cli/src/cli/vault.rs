use std::{io, path::Path};

use anyhow::{Context, Result};
use clap::CommandFactory;
use roomia_core::{
    room::Room,
    vault::{
        RebuildSelection,
        garden::{GardenSelection, ReviewSelection},
    },
};

use super::{
    args::{
        ClaimAction, Cli, GardenCategory, NoteAction, PageCategory, ReviewCategory, VaultAction,
    },
    common::{human_command, user_command, user_command_piped},
};
use crate::{lead, vault};

pub(crate) fn vault_command(action: VaultAction, cwd: &Path, room_path: &Path) -> Result<()> {
    let room = Room::open(room_path)?;
    match action {
        VaultAction::Init { no_instructions } => {
            print!("{}", vault::init(&room, !no_instructions)?);
        }
        VaultAction::Notes { path } => print!("{}", vault::notes(&room, cwd, &path)?),
        VaultAction::Claim { action } => match action {
            ClaimAction::Add { text, lines } => {
                print!("{}", vault::add_claim(&room, cwd, &text, &lines)?);
            }
            ClaimAction::List => print!("{}", vault::list_claims(&room)?),
            ClaimAction::Check { ids } => print!("{}", vault::check_claims(&room, &ids)?),
            ClaimAction::At { place } => print!("{}", vault::claims_at(&room, cwd, &place)?),
        },
        VaultAction::Path => println!("{}", vault::root(&room)?.display()),
        VaultAction::Open => vault::open(&room)?,
        VaultAction::Stats => print!("{}", vault::stats(&room)?),
        VaultAction::Inventory => print!("{}", vault::inventory(&room, &Cli::command())?),
        VaultAction::Scaffold { apply } => print!("{}", vault::scaffold(&room, apply)?),
        VaultAction::Migrate { apply } => print!("{}", vault::migrate(&room, apply)?),
        VaultAction::Rebuild { categories } => {
            print!("{}", vault::rebuild(&room, rebuild_selection(&categories))?);
        }
        VaultAction::Link { apply } => print!("{}", vault::link(&room, apply)?),
        VaultAction::Affects { path } => print!("{}", vault::affects(&room, cwd, &path)?),
        VaultAction::Find { term, all: false } => {
            print!("{}", vault::find(&room, &term.join(" "))?);
        }
        VaultAction::Find { term, all: true } => {
            print!("{}", vault::find_all(&room, &term.join(" "))?);
        }
        VaultAction::Explain { list: true, .. } => print!("{}", vault::list_parts(&room)?),
        VaultAction::Explain {
            list: false,
            parts,
            apply,
            agent,
            model,
            language,
            stop_on_stdin,
            parallel,
            auto,
        } => {
            if auto {
                vault::explain_auto(&room, language.as_deref())?;
            } else {
                vault::explain(
                    &room,
                    &parts,
                    agent.as_deref(),
                    model.as_deref(),
                    language.as_deref(),
                    apply,
                    stop_on_stdin,
                    parallel,
                )?;
            }
        }
        VaultAction::Garden {
            plan: _,
            apply,
            only,
            categories,
            packet,
            count,
            agent,
            model,
            auto,
        } => {
            if auto {
                print!("{}", vault::run_auto_batches(&room)?);
            } else {
                print!(
                    "{}",
                    vault::garden(
                        &room,
                        cwd,
                        apply,
                        only.as_deref(),
                        garden_selection(&categories),
                        packet,
                        count,
                        agent.as_deref(),
                        model.as_deref(),
                    )?
                );
            }
        }
        VaultAction::Review {
            apply,
            categories,
            count,
            agent,
            model,
        } => print!(
            "{}",
            vault::review(
                &room,
                apply,
                review_selection(&categories),
                count,
                agent.as_deref(),
                model.as_deref()
            )?
        ),
        VaultAction::Log {
            agent,
            about,
            outcome,
            since,
        } => print!(
            "{}",
            vault::log(
                &room,
                &roomia_core::vault::retrieve::LogFilter {
                    agent: agent.as_deref(),
                    about: about.as_deref(),
                    outcome: outcome.as_deref(),
                    since: since.as_deref(),
                },
            )?
        ),
        VaultAction::Coverage { only, strict } => {
            let (text, failed) = vault::coverage(&room, only.as_deref())?;
            print!("{text}");
            if strict && failed {
                std::process::exit(1);
            }
        }
        VaultAction::Lint { strict, json } => {
            let (text, failed) = vault::lint(&room, json)?;
            print!("{text}");
            if strict && failed {
                std::process::exit(1);
            }
        }
    }
    Ok(())
}

// No `--category` selects everything.

fn rebuild_selection(chosen: &[PageCategory]) -> RebuildSelection {
    if chosen.is_empty() {
        return RebuildSelection::default();
    }
    RebuildSelection {
        days: chosen.contains(&PageCategory::Days),
        agents: chosen.contains(&PageCategory::Agents),
    }
}

fn garden_selection(chosen: &[GardenCategory]) -> GardenSelection {
    if chosen.is_empty() {
        return GardenSelection::default();
    }
    GardenSelection {
        empty: chosen.contains(&GardenCategory::Empty),
        stale: chosen.contains(&GardenCategory::Stale),
    }
}

fn review_selection(chosen: &[ReviewCategory]) -> ReviewSelection {
    if chosen.is_empty() {
        return ReviewSelection::default();
    }
    ReviewSelection {
        never: chosen.contains(&ReviewCategory::Never),
        changed: chosen.contains(&ReviewCategory::Changed),
    }
}

pub(crate) fn note_command(action: NoteAction, cwd: &Path, room_path: &Path) -> Result<()> {
    use roomia_core::vault::NoteChange;

    let room = Room::open(room_path)?;
    match action {
        NoteAction::New {
            kind,
            summary,
            paths,
            scope,
            title,
            aliases,
        } => {
            if let Some(path) = vault::new_note(
                &room,
                cwd,
                &kind,
                &summary,
                paths,
                scope.as_deref(),
                title.as_deref(),
                aliases,
            )? {
                println!("{}", path.display());
            }
        }
        NoteAction::Comment { slug, text } => {
            vault::change_note(&room, &slug, NoteChange::Comment(text))?;
        }
        NoteAction::Ok { slug } => vault::change_note(&room, &slug, NoteChange::Ok)?,
        NoteAction::Mark {
            slug,
            status,
            reason,
        } => {
            vault::change_note(&room, &slug, NoteChange::Mark { status, reason })?;
        }
        NoteAction::NewUser { title, file } => {
            user_command_piped()?;
            let path = vault::new_user_note(&room, title.as_deref(), file.as_deref())?;
            println!("{}", path.display());
        }
        NoteAction::Copy { name } => {
            user_command()?;
            println!("{}", vault::copy_to_user_note(&room, &name)?.display());
        }
        NoteAction::Edit { slug, file } => {
            user_command_piped()?;
            let text = match file {
                Some(file) => std::fs::read_to_string(&file)
                    .with_context(|| format!("could not read {}", file.display()))?,
                None => io::read_to_string(io::stdin()).context("could not read the new text")?,
            };
            vault::edit_user_note(&room, &slug, &text)?;
        }
        NoteAction::Delete { slug } => {
            user_command()?;
            println!("{}", vault::delete_user_note(&room, &slug)?.display());
        }
        NoteAction::List { status } => {
            print!("{}", vault::list_notes(&room, status.as_deref())?);
        }
        NoteAction::Status { mut args } => {
            let status = args.pop().context("a status is required")?;
            for slug in &args {
                vault::change_note(&room, slug, NoteChange::Status(status.clone()))
                    .with_context(|| format!("note {slug} (set {status})"))?;
            }
        }
    }
    Ok(())
}

pub(crate) fn session_note(
    asked: Option<String>,
    done: Option<String>,
    went_wrong: Option<String>,
    learned: Option<String>,
    decisions: Option<String>,
    left: Option<String>,
    room_path: &Path,
) -> Result<()> {
    human_command()?;
    let room = Room::open(room_path)?;
    let sections = roomia_core::vault::LeaderSections {
        asked,
        done,
        went_wrong,
        learned,
        decisions,
        left,
    };
    println!("{}", lead::session_note(&room, sections)?);
    Ok(())
}
