//! `roomia blame FILE`: git blame with the agent, model and job of each line, as the app's
//! Project tab shows. Read-only.

use std::{
    collections::HashMap,
    fs,
    io::{self, Write},
    path::Path,
};

use anyhow::{Context, Result};
use roomia_core::{
    attribution::{Attributor, JobFactsCache, Origin},
    blame::{BlameCancel, BlameRequest, GitBlame, blame_map},
    room::Room,
};

pub fn run(file: &Path, room_path: &Path) -> Result<()> {
    let room = Room::open(room_path)?;
    let workspace = roomia_platform::fs::canonicalize(&room.workspace())?;
    let absolute = std::path::absolute(file)?;
    let (parent, name) = absolute
        .parent()
        .zip(absolute.file_name())
        .with_context(|| format!("{} is not a file", file.display()))?;
    // The folder is resolved, not the file: a symlink is blamed as itself.
    let full = roomia_platform::fs::canonicalize(parent)
        .with_context(|| format!("could not open folder {}", parent.display()))?
        .join(name);
    let relative = full.strip_prefix(&workspace).with_context(|| {
        format!(
            "{} is outside the room's workspace {}",
            file.display(),
            workspace.display()
        )
    })?;
    let content = fs::read(&full).with_context(|| format!("reading {}", file.display()))?;

    let request = BlameRequest::new(&workspace, relative);
    let (map, _) = blame_map(&GitBlame, &request, &BlameCancel::new())?;
    let shas: Vec<&str> = map
        .commits
        .values()
        .filter(|commit| !commit.is_uncommitted())
        .map(|commit| commit.sha.as_str())
        .collect();
    let origins = if shas.is_empty() {
        HashMap::new()
    } else {
        Attributor::new(&workspace)
            .and_then(|mut source| source.origins(&shas))
            .context("could not attribute the commits")?
    };

    let mut jobs = JobFactsCache::new(room.path());
    let mut names = HashMap::new();
    for commit in map.commits.values() {
        let name = if commit.is_uncommitted() {
            Origin::NotCommitted.label()
        } else {
            match origins.get(&commit.sha) {
                Some(Origin::Job {
                    id, agent, model, ..
                }) => {
                    let facts = jobs.get(id);
                    let agent = facts.agent.or(facts.account).or_else(|| agent.clone());
                    let model = model.clone().or(facts.model);
                    format!(
                        "{} · {} · {id}",
                        agent.as_deref().unwrap_or("unknown agent"),
                        model.as_deref().unwrap_or("unknown model")
                    )
                }
                Some(Origin::Unmarked { .. }) | None => commit.author.trim().to_owned(),
                Some(origin) => origin.label(),
            }
        };
        names.insert(commit.sha.as_str(), crate::plain_line(&name));
    }

    let width = names
        .values()
        .map(|name| name.chars().count())
        .max()
        .unwrap_or_default();
    let lines: Vec<&[u8]> = content.split_inclusive(|&byte| byte == b'\n').collect();
    let digits = lines.len().to_string().len();
    let mut out = io::stdout().lock();
    for (number, line) in (1u32..).zip(&lines) {
        let (sha, name) = map.line(number).map_or(("", ""), |(_, commit)| {
            (
                commit.sha.get(..8).unwrap_or_default(),
                names.get(commit.sha.as_str()).map_or("", String::as_str),
            )
        });
        let text = String::from_utf8_lossy(line);
        writeln!(
            out,
            "{sha:8}  {name:width$}  {number:>digits$}| {}",
            text.trim_end_matches(['\r', '\n'])
        )?;
    }
    Ok(())
}
