//! The Guide text, per-kind note templates and the start page.
//!
//! Templates are what the Obsidian Templates plugin inserts. They carry the frontmatter
//! properties of a kind and its headings, in order. Generated sections hold an empty region
//! that code fills later. Templates have no `writer`, so a person's edit to one is never
//! restored by the audit; `Vault::init` writes each only when it is missing.

use super::{
    generated::{begin_marker, end_marker},
    schema::{
        COMMON_PROPERTIES, Kind, LEADER_SESSION_PROPERTIES, LEADER_SESSION_SECTIONS, Section,
    },
};

/// How to read and write this vault. Written to `Guide.md` at the vault root.
pub const GUIDE: &str = "---
type: map
summary: How to read and write this vault.
writer: roomia
---
# Guide

This vault is the project's memory: what each part of the code is, why things were decided, what went wrong and how it was fixed. Start from [[Start]].

Folders are types. The folder tells you what a note is, and every type has one fixed list of sections. `modules/`, `files/`, `commands/`, `settings/`, `screens/` and `programs/` describe the code and the tools around it. `concepts/` explains the ideas of the room, such as the chair, the leader and the merge queue. `decisions/` records what was decided and why, and `problems/` records a symptom, its cause and its fix. `sessions/YYYY-MM/` holds one note per job and one per leader session, `bulletin/` has one note per day, and `agents/` has one per room account. `templates/` holds one template per type. `user/` is the person's own space and code never writes there.

Names come from code. A file note is named after the file, a command note after the command as typed, a decision or a problem after its summary. When two files share a name, the parent folder is added until the names differ. You never choose a file name; file a note with `roomia note new` and roomia picks it.

Every note starts with properties. `type`, `summary`, `writer`, `created` and `checked` are on all of them, and each type adds its own, such as `path` for files or `date` and `sources` for decisions. The line right after the properties is the summary in plain words. Sections that make no sense for a note are left out. A section between `<!-- roomia:gen NAME -->` and `<!-- roomia:end NAME -->` is filled by code; do not edit between the markers.

Sizes and sections of the notes about code. A section has at most 200 words. A note has, in all and not counting `Related`: file 60-500 words (60-250 when the file is under 300 lines), module 80-500, command, setting, screen and program 40-300, concept 80-600. A file note needs Where it lives, What it does and How it works. A module note needs What it is and How it is organised. Never copy long literals (colour tables, hashes, long strings) into a note; say what they are for.

Every mention of a thing that has a note is a link, every time. Roomia adds the links, so write names exactly as they appear in the code. Write short plain sentences and say what you checked.

Who writes what. Code writes the generated parts and the notes about sessions, days and agents. The notes about the code (files, modules, commands, settings, screens, programs, concepts) have `writer: roomia`; their prose changes only through ingest, never by editing the file. Decisions, problems and sessions belong to their writer, and others add a comment with `roomia note comment`. Your own notes under `user/` are yours alone.

When a note may be out of date, roomia says so in the note: a stale note is flagged, and a claim nobody checked carries `[unverified]`. Check it against the code before you rely on it.

Commands you can copy:

```text
roomia vault find WORDS
roomia vault notes PATH
roomia vault log --about NAME
roomia note new TYPE NAME
roomia note comment NAME TEXT
roomia note ok NAME
```
";

/// The folders the Start page can point to, with what each holds, and whether every room fills
/// it. The others describe code: only some projects get them.
const START_FOLDERS: [(&str, &str, bool); 6] = [
    ("modules", "one note per source folder", false),
    ("files", "one note per source, config and doc file", false),
    ("commands", "every command and tool", false),
    ("concepts", "the ideas of the project", false),
    ("decisions", "what was decided and why", true),
    ("problems", "symptoms, causes and fixes", true),
];

/// The Start page's folder lines: the folders every room fills, and those `holds` a note.
pub(crate) fn start_folders(holds: impl Fn(&str) -> bool) -> String {
    START_FOLDERS
        .iter()
        .filter(|&&(folder, _, always)| always || holds(folder))
        .map(|(folder, what, _)| format!("`{folder}/` has {what}."))
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// The entry page, written to `Start.md` at the vault root. A new vault has no notes about code;
/// the scaffold adds their folders to the `folders` region when it writes them.
pub fn start_page() -> String {
    format!(
        "---\ntype: map\nsummary: Entry page of the vault.\nwriter: roomia\n---\n# Start\n\n\
         Read [[Guide]] first: it says how the vault is laid out and how to write in it. \
         Then pick the way in that fits your question.\n\n\
         {}\n{}\n{}\n\n\
         `sessions/` and `bulletin/` tell what each job and each day did. \
         Your own notes go in `user/`.\n",
        begin_marker("folders"),
        start_folders(|_| false),
        end_marker("folders"),
    )
}

/// The template of `kind`; maps have none.
pub fn template(kind: Kind) -> Option<String> {
    if kind == Kind::Map {
        return None;
    }
    let mut names = kind.required_properties();
    names.extend(
        kind.properties()
            .iter()
            .filter(|property| !property.required)
            .map(|property| property.name),
    );
    Some(render(kind, &names, kind.initial_status(), kind.sections()))
}

/// The template of a leader session note.
fn leader_session_template() -> String {
    let mut names: Vec<&str> = COMMON_PROPERTIES
        .into_iter()
        .filter(|name| *name != "status")
        .collect();
    names.extend(
        LEADER_SESSION_PROPERTIES
            .iter()
            .map(|property| property.name),
    );
    render(Kind::Session, &names, None, LEADER_SESSION_SECTIONS)
}

fn render(kind: Kind, names: &[&str], status: Option<&str>, sections: &[Section]) -> String {
    let mut text = String::from("---\n");
    for name in names {
        match *name {
            "type" => text.push_str(&format!("type: {}\n", kind.name())),
            // No writer: the person fills it in, and the audit leaves a template alone.
            "writer" => {}
            "status" => text.push_str(&format!("status: {}\n", status.unwrap_or_default())),
            other => text.push_str(&format!("{other}:\n")),
        }
    }
    text.push_str("---\nOne line in plain words: what this note is about.\n");
    for section in sections {
        text.push_str(&format!("\n## {}\n\n", section.name));
        if section.generated {
            text.push_str(&format!(
                "{}\n{}\n",
                begin_marker(section.name),
                end_marker(section.name)
            ));
        }
    }
    text
}

/// File name and text of every template, in the templates folder: one per kind named after it,
/// plus `session-leader.md`.
pub fn template_files() -> Vec<(String, String)> {
    let mut files: Vec<(String, String)> = Kind::ALL
        .into_iter()
        .filter_map(|kind| template(kind).map(|text| (format!("{}.md", kind.name()), text)))
        .collect();
    files.push(("session-leader.md".to_owned(), leader_session_template()));
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_headings(text: &str, sections: &[Section]) {
        let mut from = 0;
        for section in sections {
            let heading = format!("\n## {}\n", section.name);
            let at = text[from..]
                .find(&heading)
                .unwrap_or_else(|| panic!("missing or out of order: {}", section.name));
            from += at + heading.len();
        }
    }

    #[test]
    fn every_template_carries_its_headings_in_order() {
        for kind in Kind::ALL {
            let Some(text) = template(kind) else { continue };
            assert_headings(&text, kind.sections());
            assert!(text.contains(&format!("type: {}\n", kind.name())));
            for name in kind.required_properties() {
                if name != "writer" {
                    assert!(
                        text.contains(&format!("\n{name}:")),
                        "{}: {name}",
                        kind.name()
                    );
                }
            }
        }
        assert_headings(&leader_session_template(), LEADER_SESSION_SECTIONS);
    }

    #[test]
    fn generated_sections_hold_empty_regions() {
        let text = template(Kind::File).expect("file template");
        assert!(text.contains("<!-- roomia:gen Imports -->\n<!-- roomia:end Imports -->"));
        assert!(!text.contains("roomia:gen Cautions"));
    }

    #[test]
    fn the_guide_and_start_link_each_other() {
        assert!(GUIDE.contains("[[Start]]"));
        assert!(start_page().contains("[[Guide]]"));
        assert!(!GUIDE.contains("**"));
    }

    #[test]
    fn the_start_page_names_only_folders_that_have_notes() {
        let new = start_page();
        for folder in ["modules", "files", "commands", "concepts"] {
            assert!(!new.contains(&format!("`{folder}/`")), "{folder}");
        }
        assert!(new.contains("`decisions/`") && new.contains("`problems/`"));
        let with_files = start_folders(|folder| folder == "files");
        assert!(
            with_files.contains("`files/`") && !with_files.contains("`modules/`")
        );
    }
}
