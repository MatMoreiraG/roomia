//! `roomia languages`: list the language specs, approve a spec's test command, and show what
//! roomia reads from a file. The specs themselves live in `roomia_core::languages`.

use std::{
    collections::BTreeMap,
    env, fs,
    io::{self, IsTerminal, Write},
    path::Path,
};

use anyhow::{Context, Result, bail};
use roomia_core::{
    languages::{self, CommandTrust, LanguageSet, LanguageSpec},
    quota::config_root,
    room::Room,
    vault::inventory,
};

/// The listing: every language, where it came from, its test command and its trust, then the
/// skipped files and notes. `room` is the room folder; it need not be a full room, so a folder
/// holding only `languages/` can be checked with `--room`.
pub fn list(room: Option<&Path>) -> Result<String> {
    let set = LanguageSet::load(room);
    let approved = match room {
        Some(room) => languages::approved(room)?,
        None => BTreeMap::new(),
    };
    Ok(render(&set, &approved, room))
}

fn render(set: &LanguageSet, approved: &BTreeMap<String, String>, room: Option<&Path>) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{} languages. Built-in files come first, then your config folder, then this room; a \
         file replaces an earlier one with the same id.\n\n",
        set.specs().len()
    ));
    for spec in set.specs() {
        describe(&mut out, set, spec, approved);
    }

    if !set.invalid().is_empty() {
        out.push_str(&format!(
            "\n{} language file{} skipped:\n",
            set.invalid().len(),
            if set.invalid().len() == 1 {
                " was"
            } else {
                "s were"
            }
        ));
        for bad in set.invalid() {
            out.push_str(&format!("  {bad}\n"));
        }
    }
    if !set.notes().is_empty() {
        out.push_str("\nNotes:\n");
        for note in set.notes() {
            out.push_str(&format!("  {note}\n"));
        }
    }

    out.push_str("\nLanguage files are read from:\n");
    match config_root() {
        Some(root) => out.push_str(&format!("  {}\n", root.join(languages::DIR_NAME).display())),
        None => out.push_str("  (no config folder: HOME and XDG_CONFIG_HOME are unset)\n"),
    }
    match room {
        Some(room) => out.push_str(&format!("  {}\n", room.join(languages::DIR_NAME).display())),
        None => out.push_str("  (no room here, so no room folder)\n"),
    }
    out
}

fn describe(
    out: &mut String,
    set: &LanguageSet,
    spec: &LanguageSpec,
    approved: &BTreeMap<String, String>,
) {
    out.push_str(&format!(
        "{}: {} ({}), {}",
        spec.id,
        spec.name,
        spec.module_label,
        spec.origin.describe()
    ));
    if let Some(last) = spec.replaces.last() {
        out.push_str(&format!(", replaces {}", last.describe()));
    }
    out.push('\n');
    let extensions: Vec<String> = spec.extensions.iter().map(|e| format!(".{e}")).collect();
    out.push_str(&format!("  files: {}\n", extensions.join(" ")));
    out.push_str(&format!(
        "  reads: {} import, {} outline and {} doc comment patterns\n",
        spec.import_patterns.len(),
        spec.outline_patterns.len(),
        spec.doc_comments.len()
    ));
    match (
        spec.test_command.as_deref(),
        set.command_trust(spec, approved),
    ) {
        (Some(command), Some(trust)) => {
            let markers = spec.test_markers.join(", ");
            let status = match trust {
                CommandTrust::Trusted => "trusted".to_owned(),
                CommandTrust::Approved => "approved in this room".to_owned(),
                CommandTrust::Proposed => format!(
                    "not approved, never run until you approve it with `roomia languages \
                     approve {}`",
                    spec.id
                ),
            };
            out.push_str(&format!(
                "  tests: `{command}` in folders with {markers} ({status})\n"
            ));
        }
        _ => out.push_str("  tests: no test command\n"),
    }
}

/// Approves language `id`'s test command in the room after the person says yes.
pub fn approve(room: &Room, id: &str) -> Result<String> {
    let set = LanguageSet::load(Some(room.path()));
    let Some(spec) = set.get(id) else {
        let known: Vec<&str> = set.specs().iter().map(|s| s.id.as_str()).collect();
        bail!("no language {id}; known: {}", known.join(", "));
    };
    let Some(command) = spec.test_command.clone() else {
        bail!("the {id} language file has no test_command");
    };
    let approved = languages::approved(room.path())?;
    match set.command_trust(spec, &approved) {
        Some(CommandTrust::Trusted) => {
            return Ok(format!(
                "`{command}` for {id} is trusted already ({}); nothing to approve.\n",
                spec.origin.describe()
            ));
        }
        Some(CommandTrust::Approved) => {
            return Ok(format!(
                "`{command}` for {id} is approved in this room already.\n"
            ));
        }
        _ => {}
    }
    if env::var_os("ROOMIA_ROLE").is_some() || !io::stdin().is_terminal() {
        bail!(
            "approving a test command needs a person at a terminal: run `roomia languages \
             approve {id}` yourself. It would let the check run `{command}` from {}.",
            spec.origin.describe()
        );
    }
    eprintln!(
        "The {id} language file ({}) asks to run this command as the room's test check:\n\n    \
         {command}\n\nIt runs in the room's checkouts with your permissions. Approve it? [y/N] ",
        spec.origin.describe()
    );
    io::stderr().flush()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        return Ok("Not approved; nothing changed.\n".to_owned());
    }
    languages::approve(room.path(), id, &command)?;
    Ok(format!(
        "Approved `{command}` for {id} in {}. `roomia tests detect --write` now adds it to \
         [tests]. If the file's command changes, it needs approving again.\n",
        room.path().join("room.toml").display()
    ))
}

/// What roomia reads from each file with the current language files (`room` as in [`list`]).
pub fn scan(room: Option<&Path>, files: &[std::path::PathBuf]) -> Result<String> {
    let set = LanguageSet::load(room);
    let mut out = String::new();
    for path in files {
        let text = fs::read_to_string(path)
            .with_context(|| format!("could not read {}", path.display()))?;
        let rel = path.to_string_lossy().replace('\\', "/");
        let entry = inventory::preview(&rel, &text, &set);
        out.push_str(&format!(
            "{}: lang {}, {} lines\n",
            path.display(),
            entry.lang,
            entry.lines
        ));
        if set.get(&entry.lang).is_none() {
            out.push_str("  no language file for it: only generic imports are read\n");
        }
        out.push_str(&format!(
            "  doc: {}\n",
            entry.doc.as_deref().unwrap_or("(none)")
        ));
        let defined: std::collections::HashSet<(usize, &str)> = entry
            .defines
            .iter()
            .map(|item| (item.start_line, item.name.as_str()))
            .collect();
        out.push_str(&format!(
            "  outline ({} items, {} in Defines):\n",
            entry.outline.len(),
            entry.defines.len()
        ));
        for item in &entry.outline {
            let mark = if defined.contains(&(item.start_line, item.name.as_str())) {
                "defines"
            } else {
                "outline only"
            };
            out.push_str(&format!(
                "    {}-{} {:?} {} [{mark}]{}\n",
                item.start_line,
                item.end_line,
                item.kind,
                item.name,
                item.doc
                    .as_deref()
                    .map(|doc| format!(" doc: {doc}"))
                    .unwrap_or_default()
            ));
        }
        out.push_str(&format!("  imports ({}):\n", entry.imports.len()));
        for import in &entry.imports {
            out.push_str(&format!("    line {}: {}\n", import.line, import.path));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn the_listing_shows_each_language_and_every_skipped_file() {
        let fixtures =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../roomia-core/src/languages/fixtures");
        let bad = fixtures.join("bad");
        let set = LanguageSet::from_dirs(None, Some(&bad));
        let text = render(&set, &BTreeMap::new(), Some(&bad));
        let count = roomia_core::languages::BUILT_IN.len();
        assert!(text.starts_with(&format!("{count} languages.")), "{text}");
        assert!(text.contains("typescript: TypeScript (package), built in\n"));
        assert!(text.contains("`npm test` in folders with package.json (trusted)"));
        assert!(text.contains("6 language files were skipped:"), "{text}");
        assert!(text.contains("typescript.toml line 6: pattern"), "{text}");
        assert!(
            text.contains("kept the built-in typescript spec."),
            "{text}"
        );
        assert!(text.contains("unclosed group. Roomia skipped"), "{text}");

        let set = LanguageSet::from_dirs(
            Some(&fixtures.join("override/config")),
            Some(&fixtures.join("override/room")),
        );
        let text = render(&set, &BTreeMap::new(), None);
        assert!(text.contains("replaces built in"), "{text}");
        assert!(
            text.contains(
                "not approved, never run until you approve it with `roomia languages approve \
                 python`"
            ),
            "{text}"
        );
    }
}
