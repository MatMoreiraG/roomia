use super::*;

// ---------------------------------------------------------------------------------------------
// Packet
// ---------------------------------------------------------------------------------------------

/// The rules every packet starts with.
pub(super) const RULES: &str = "\
You write notes for this project's wiki, the room vault. This is a read-only job: do not edit, \
create or delete any file. A program reads your whole reply, so reply with the notes only, in \
the format below, with nothing before the first `===` line.

Rules:
- Write for someone new to this code: what the thing is, why it exists here, how it works and \
what is risky to change. Short plain sentences. Say only what the source below shows.
- Name files, functions, types, commands and settings exactly as in the code, in `backticks`. \
Every name in backticks is checked against the code, and a name that does not exist rejects \
the note. Do not guess names; leave a name out rather than invent one.
- Do not write [[links]]; roomia adds them. Do not write the generated sections (Defines, \
Imports, Imported by, Sessions, Files, Sub-modules, Options, Keys); code fills them.
- The summary is one line of at most 120 characters that says what the thing does, not just \
its name.
- Limits are checked and a note over a limit is thrown away whole. No section may have more \
than 200 words. The total for the note is given under each note (a file note under 300 lines: \
60-250 words; any other file note: 60-500; module: 80-500; command, setting, screen, program: \
40-300; concept: 80-600). Aim for two thirds of the maximum and count before you reply.
- Use only the section names listed under the note, spelled as listed, each at most once, and \
write every section marked (required). A file note has Where it lives, What it does and How it \
works. A module note has What it is and How it is organised; it has no How it works. Example \
for a file note: `## Where it lives`, `## What it does`, `## How it works`; for a module note: \
`## What it is`, `## How it is organised`. If a section would pass 200 words, cut detail, do \
not add a section.
- Never copy long literals into a note: no colour tables, hex or hash values, long strings, \
URLs with ids, byte arrays or constants with long names. Say what they are for in words. A \
long run of letters and digits near a word like key or token is taken for a secret and the \
note is rejected.
- No secrets, tokens, passwords or personal data.";

/// The reply format, shown in every packet.
const FORMAT: &str = "\
Reply format, one block per note, titles exactly as given:

=== note: TITLE ===
summary: one line saying what it does
## Section name
text
## Another section name
text

For a concept that is not really a concept of this project, or another name for a note that \
already exists, reply with a verdict instead of the note:

=== verdict: TITLE | not a concept ===
=== verdict: TITLE | alias-of: OTHER NOTE NAME ===";

/// The parts of the Guide a gardener needs: names, sections, links.
pub(super) fn guide_excerpt() -> String {
    let body = GUIDE.split_once("\n---\n").map_or(GUIDE, |(_, body)| body);
    body.split("\n\n")
        .filter(|paragraph| {
            paragraph.starts_with("Names come from code")
                || paragraph.starts_with("Every note starts with properties")
                || paragraph.starts_with("Sizes and sections")
                || paragraph.starts_with("Every mention of a thing")
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// `text` in a fence longer than any backtick run inside it.
fn fenced(lang: &str, text: &str) -> String {
    let mut longest = 0;
    let mut run = 0;
    for c in text.chars() {
        if c == '`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    let fence = "`".repeat((longest + 1).max(3));
    let text = text.trim_end_matches(['\n', '\r']);
    format!("{fence}{lang}\n{text}\n{fence}\n")
}

fn language(path: &str) -> &'static str {
    match path.rsplit('.').next() {
        Some("rs") => "rust",
        Some("toml") => "toml",
        Some("md") => "markdown",
        Some("ts" | "tsx") => "typescript",
        Some("js") => "javascript",
        Some("json") => "json",
        Some("sh") => "sh",
        Some("py") => "python",
        _ => "",
    }
}

/// One item of an outline.
struct OutlineLine<'a> {
    name: &'a str,
    signature: &'a str,
    doc: Option<&'a str>,
    start: usize,
    end: usize,
}

/// The outline of a large file: its `//!` doc, each item with its line range, signature and
/// first doc line, then the bodies of the items other files import, at most
/// [`OUTLINE_LINES`] lines in all.
pub fn outline_text(file: &FileEntry, source: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    if let Some(doc) = &file.doc {
        lines.extend(doc.lines().map(|line| format!("//! {line}")));
        lines.push(String::new());
    }
    lines.push(format!("Items ({} lines in the file):", file.lines));
    let items: Vec<OutlineLine<'_>> = if file.outline.is_empty() {
        file.defines
            .iter()
            .map(|item| OutlineLine {
                name: &item.name,
                signature: &item.signature,
                doc: item.doc.as_deref(),
                start: item.start_line,
                end: item.end_line,
            })
            .collect()
    } else {
        file.outline
            .iter()
            .map(|item| OutlineLine {
                name: &item.name,
                signature: &item.signature,
                doc: item.doc.as_deref(),
                start: item.start_line,
                end: item.end_line,
            })
            .collect()
    };
    for item in &items {
        let doc = item
            .doc
            .and_then(|doc| doc.lines().next())
            .map(|first| format!(" — {first}"))
            .unwrap_or_default();
        lines.push(format!(
            "L{}-{} {}{doc}",
            item.start,
            item.end,
            item.signature.trim()
        ));
    }
    let imported: BTreeSet<&str> = file
        .imported_by
        .iter()
        .filter_map(|edge| edge.path.rsplit("::").next())
        .collect();
    let source_lines: Vec<&str> = source.lines().collect();
    let mut shown = BTreeSet::new();
    for &OutlineLine {
        name, start, end, ..
    } in &items
    {
        if !imported.contains(name) || !shown.insert(name) || start == 0 || end < start {
            continue;
        }
        let body: Vec<&str> = source_lines
            .iter()
            .skip(start - 1)
            .take(end - start + 1)
            .copied()
            .collect();
        if lines.len() + body.len() + 2 > OUTLINE_LINES {
            lines.push(format!(
                "(the body of `{name}` and later ones left out: outline limit)"
            ));
            break;
        }
        lines.push(String::new());
        lines.push(format!(
            "Body of `{name}` (L{start}-{end}), used by other files:"
        ));
        lines.extend(body.into_iter().map(str::to_owned));
    }
    lines.truncate(OUTLINE_LINES);
    lines.join("\n")
}

/// Cuts a refresh `diff` into chunks of at most [`DIFF_LINES`] lines each, ending a chunk at a
/// hunk or file boundary when one falls within reach. A diff within the cap is one chunk, kept
/// byte for byte. Empty for an empty diff.
pub fn diff_chunks(diff: &str) -> Vec<String> {
    if diff.is_empty() {
        return Vec::new();
    }
    let lines: Vec<&str> = diff.lines().collect();
    if lines.len() <= DIFF_LINES {
        return vec![diff.to_owned()];
    }
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < lines.len() {
        let hard_end = (start + DIFF_LINES).min(lines.len());
        let end = if hard_end == lines.len() {
            lines.len()
        } else {
            // Prefer the last hunk or file boundary in the back half, so a chunk is never cut
            // down to just the lines before the first hunk.
            let back_half = start + DIFF_LINES / 2;
            (back_half + 1..=hard_end)
                .rev()
                .find(|&index| {
                    lines[index].starts_with("@@ ") || lines[index].starts_with("diff --git ")
                })
                .unwrap_or(hard_end)
        };
        chunks.push(lines[start..end].join("\n"));
        start = end;
    }
    chunks
}

impl Vault {
    /// Every note in the vault as `(vault path, text)`, templates, Guide and Start left out.
    pub(in crate::vault) fn note_texts(&self) -> Vec<(String, String)> {
        let mut files: Vec<PathBuf> = Vec::new();
        list_markdown(&self.root, &self.root, &mut files);
        let mut notes: Vec<(String, String)> = files
            .into_iter()
            .filter_map(|file| {
                let rel = file.strip_prefix(&self.root).ok()?;
                let rel = rel
                    .components()
                    .map(|part| part.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                Some((rel, fs::read_to_string(&file).ok()?))
            })
            .collect();
        notes.sort();
        notes
    }

    pub(super) fn room_dir(&self) -> &Path {
        self.root.parent().unwrap_or(&self.root)
    }

    /// The batches the vault's stubs and queue make now (see the module docs).
    pub fn garden_plan(&self, inventory: &Inventory, only: Option<&str>) -> Result<Vec<Batch>> {
        self.garden_plan_selected(inventory, only, GardenSelection::default())
    }

    /// [`Vault::garden_plan`] of the notes `selection` takes. Notes are left out before batches
    /// are cut, so counts, order and estimates cover the selected notes only.
    pub fn garden_plan_selected(
        &self,
        inventory: &Inventory,
        only: Option<&str>,
        selection: GardenSelection,
    ) -> Result<Vec<Batch>> {
        let notes: Vec<(String, Note)> = self
            .note_texts()
            .into_iter()
            .map(|(rel, text)| (rel, Note::parse(&text)))
            .filter(|(_, note)| match note.status() {
                Some("stub") => selection.empty,
                _ => selection.stale,
            })
            .collect();
        let queue = read_queue(self.room_dir())?;
        Ok(plan_batches(inventory, &notes, &queue, only))
    }

    fn workspace_text(&self, path: &str) -> Option<String> {
        if path.split('/').any(|part| part == ".." || part.is_empty()) {
            return None;
        }
        fs::read_to_string(self.workspace.join(path)).ok()
    }

    fn recent_commits(&self, path: &str) -> String {
        output(project_git(&self.workspace).args(["log", "-5", "--format=%h %s", "--", path]))
            .map(|out| git_text(&out))
            .unwrap_or_default()
    }

    /// `git diff checked..HEAD -- path` without the [`DIFF_LINES`] cap; `None` when empty.
    fn refresh_diff_full(&self, checked: &str, path: &str) -> Option<String> {
        let range = format!("{checked}..HEAD");
        let diff = git_text(&output(
            project_git(&self.workspace).args(["diff", &range, "--", path]),
        )?);
        (!diff.trim().is_empty()).then_some(diff)
    }

    /// The diff of a refresh item since it was checked, cut into calls of at most
    /// [`DIFF_LINES`] lines each ([`diff_chunks`]). Empty when the note is not a refresh of a
    /// kind the packet sends a diff for (`file`, `setting`, `screen`, `program`), has no
    /// `checked` commit or has no diff; one chunk keeps the old single-call path.
    pub fn refresh_chunks(&self, item: &BatchItem) -> Result<Vec<String>> {
        if !item.refresh
            || !matches!(
                item.kind,
                Kind::File | Kind::Setting | Kind::Screen | Kind::Program
            )
        {
            return Ok(Vec::new());
        }
        let Some(source) = item.source.as_deref() else {
            return Ok(Vec::new());
        };
        let text = fs::read_to_string(self.root.join(&item.note))
            .with_context(|| format!("could not read the note {}", item.note))?;
        let note = Note::parse(&text);
        let Some(checked) = note.checked() else {
            return Ok(Vec::new());
        };
        Ok(self
            .refresh_diff_full(checked, source)
            .map(|diff| diff_chunks(&diff))
            .unwrap_or_default())
    }

    /// The packet of one call of a chunked refresh: the head, the note as `text` and the given
    /// diff chunk, numbered `index` of `total` (1-based).
    pub(super) fn chunk_packet(
        &self,
        item: &BatchItem,
        inventory: &Inventory,
        text: &str,
        chunk: &str,
        index: usize,
        total: usize,
    ) -> Result<String> {
        let mut out = packet_head();
        out.push_str(&notes_line(1));
        out.push('\n');
        let packet =
            self.item_packet_with_note(1, item, inventory, text, Some((chunk, index, total)))?;
        out.push_str(&packet);
        Ok(out)
    }

    /// The prompt of one garden job (see the module docs). A refresh whose diff goes in
    /// several chunks ([`Self::refresh_chunks`]) gets one packet per chunk, in order, as
    /// [`Self::garden_refresh`] sends them; later chunks show the note as it was before the
    /// refresh, not as each reply leaves it.
    pub fn garden_packet(&self, batch: &Batch, inventory: &Inventory) -> Result<String> {
        if let [item] = batch.items.as_slice()
            && item.refresh
        {
            let chunks = self.refresh_chunks(item)?;
            if chunks.len() > 1 {
                let text = fs::read_to_string(self.root.join(&item.note))
                    .with_context(|| format!("could not read the note {}", item.note))?;
                let total = chunks.len();
                let mut out = String::new();
                for (index, chunk) in chunks.iter().enumerate() {
                    out.push_str(&self.chunk_packet(
                        item,
                        inventory,
                        &text,
                        chunk,
                        index + 1,
                        total,
                    )?);
                }
                return Ok(out);
            }
        }
        let mut out = packet_head();
        out.push_str(&notes_line(batch.items.len()));
        for (index, item) in batch.items.iter().enumerate() {
            out.push('\n');
            out.push_str(&self.item_packet(index + 1, item, inventory)?);
        }
        Ok(out)
    }

    /// What each batch of `batches` would cost, for [`garden_summary`]: the packet
    /// [`Vault::garden_packet`] builds, measured once per note — and once per diff chunk of
    /// a refresh sent in chunks, so the estimate counts every call. Reads notes, sources and
    /// `git log` like the packet does; calls no agent. Blocking.
    pub fn garden_costs(&self, batches: &[Batch], inventory: &Inventory) -> Result<Vec<BatchCost>> {
        let head = packet_head().len();
        batches
            .iter()
            .map(|batch| {
                let mut calls = Vec::with_capacity(batch.items.len());
                let items = batch
                    .items
                    .iter()
                    .enumerate()
                    .map(|(index, item)| -> Result<usize> {
                        let chunks = self.refresh_chunks(item)?;
                        if chunks.len() > 1 {
                            // One call per chunk, each a whole packet; `chars` holds them
                            // all, so keep everything but the one head and notes line the
                            // estimate adds for the batch, and count every call.
                            let text = fs::read_to_string(self.root.join(&item.note))
                                .with_context(|| {
                                    format!("could not read the note {}", item.note)
                                })?;
                            let total = chunks.len();
                            let mut chars = 0;
                            for (index, chunk) in chunks.iter().enumerate() {
                                chars += self
                                    .chunk_packet(item, inventory, &text, chunk, index + 1, total)?
                                    .len();
                            }
                            calls.push(total);
                            return Ok(chars - head - notes_line(1).len());
                        }
                        calls.push(1);
                        Ok(1 + self.item_packet(index + 1, item, inventory)?.len())
                    })
                    .collect::<Result<Vec<usize>>>()?;
                Ok(BatchCost { head, items, calls })
            })
            .collect()
    }

    fn item_packet(
        &self,
        number: usize,
        item: &BatchItem,
        inventory: &Inventory,
    ) -> Result<String> {
        let text = fs::read_to_string(self.root.join(&item.note))
            .with_context(|| format!("could not read the note {}", item.note))?;
        self.item_packet_with_note(number, item, inventory, &text, None)
    }

    /// [`Self::item_packet`] against `text` instead of the note on disk, with a refresh diff
    /// chunk from [`Self::chunk_packet`] instead of the whole diff.
    fn item_packet_with_note(
        &self,
        number: usize,
        item: &BatchItem,
        inventory: &Inventory,
        text: &str,
        chunk: Option<(&str, usize, usize)>,
    ) -> Result<String> {
        let note = Note::parse(text);
        let mut out = format!(
            "### {number}. {}\nA {} note; the reply's title is `{}`.\n",
            item.title,
            item.kind.name(),
            item.title
        );
        let required = required_sections(item.kind);
        let sections: Vec<String> = item
            .kind
            .sections()
            .iter()
            .filter(|section| !section.generated)
            .map(|section| {
                if required.contains(&section.name) {
                    format!("{} (required)", section.name)
                } else {
                    section.name.to_owned()
                }
            })
            .collect();
        let _ = writeln!(out, "Sections: {}.", sections.join(", "));
        if let Some((min, max)) = word_bounds(item.kind, item.lines) {
            let _ = writeln!(
                out,
                "Length: {min}-{max} words in all (Related not counted), at most {SECTION_WORDS} per section. Use exactly these section names and no others."
            );
        }
        if let Some(reason) = &item.reason {
            let _ = writeln!(out, "Why now: {reason}.");
        }
        if item.refresh {
            out.push_str("This note is already written: keep what is still true, fix what the changes below made wrong, and fold in the From sessions lines.\n");
        }
        if let Some(current) = packet_note(item.kind, &note.body, item.refresh) {
            out.push_str("Current note:\n");
            out.push_str(&fenced("markdown", &current));
        }

        let Some(source) = item.source.as_deref() else {
            if item.kind == Kind::Concept {
                out.push_str(&self.concept_context(&item.title, &note, inventory));
            }
            return Ok(out);
        };
        let commits = self.recent_commits(source);
        if !commits.trim().is_empty() {
            let _ = writeln!(out, "Recent commits of `{source}` (newest first):");
            out.push_str(&fenced("text", &commits));
        }
        match item.kind {
            Kind::Module => out.push_str(&module_context(source, inventory)),
            Kind::Command => out.push_str(&self.command_context(&item.title, source, inventory)),
            Kind::Setting => out.push_str(&setting_context(&item.title, inventory)),
            Kind::Concept => out.push_str(&self.concept_context(&item.title, &note, inventory)),
            _ => {}
        }
        if matches!(item.kind, Kind::Module | Kind::Command | Kind::Concept) {
            return Ok(out);
        }
        // The diff to show: the given chunk, or for a refresh without one the first of its
        // chunks (a diff over [`DIFF_LINES`] goes one chunk per call, so this packet is call 1).
        let diff = match chunk {
            Some((chunk, index, total)) => Some((chunk.to_owned(), Some((index, total)))),
            None => item
                .refresh
                .then(|| note.checked())
                .flatten()
                .and_then(|checked| self.refresh_diff_full(checked, source))
                .map(|diff| diff_chunks(&diff))
                .and_then(|chunks| match chunks.len() {
                    0 => None,
                    1 => chunks.into_iter().next().map(|one| (one, None)),
                    _ => {
                        let total = chunks.len();
                        chunks
                            .into_iter()
                            .next()
                            .map(|first| (first, Some((1, total))))
                    }
                }),
        };
        if let Some((diff, part)) = diff {
            match part {
                Some((index, total)) => {
                    let _ = writeln!(
                        out,
                        "Changes to `{source}` since the note was checked (part {index} of {total}):"
                    );
                }
                None => {
                    let _ = writeln!(out, "Changes to `{source}` since the note was checked:");
                }
            }
            out.push_str(&fenced("diff", &diff));
            return Ok(out);
        }
        let Some(text) = self.workspace_text(source) else {
            return Ok(out);
        };
        let file = inventory.files.iter().find(|file| file.path == source);
        match file {
            Some(file) if item.outline => {
                let _ = writeln!(
                    out,
                    "Outline of `{source}` ({} lines; too long to send whole):",
                    file.lines
                );
                out.push_str(&fenced("text", &outline_text(file, &text)));
            }
            _ => {
                let lines = text.lines().count();
                let _ = writeln!(out, "Source `{source}` ({lines} lines):");
                let shown: String = if lines > OUTLINE_LINES {
                    text.lines()
                        .take(OUTLINE_LINES)
                        .collect::<Vec<_>>()
                        .join("\n")
                } else {
                    text
                };
                out.push_str(&fenced(language(source), &shown));
            }
        }
        Ok(out)
    }

    /// A command's help, options and up to [`HANDLERS`] functions named after its last word.
    fn command_context(&self, title: &str, source: &str, inventory: &Inventory) -> String {
        let mut out = String::new();
        let command = inventory.commands.iter().find(|command| {
            command.name == title || command.name.starts_with(&format!("{title} "))
        });
        if let Some(command) = command {
            let _ = writeln!(
                out,
                "Help: {}",
                command.about.as_deref().unwrap_or("(none)")
            );
            for option in &command.options {
                let _ = writeln!(
                    out,
                    "- `{}`: {}",
                    option.name,
                    option.help.as_deref().unwrap_or("")
                );
            }
        }
        let last = title
            .split_whitespace()
            .last()
            .unwrap_or(title)
            .replace('-', "_");
        let crate_dir = parent_dir(source);
        let mut found = 0;
        for file in inventory
            .files
            .iter()
            .filter(|file| under(&file.path, crate_dir))
        {
            let items = file
                .defines
                .iter()
                .map(|item| (&item.name, item.start_line, item.end_line))
                .chain(
                    file.outline
                        .iter()
                        .map(|item| (&item.name, item.start_line, item.end_line)),
                );
            for (name, start, end) in items {
                if *name != last || start == 0 || end < start || found >= HANDLERS {
                    continue;
                }
                let Some(text) = self.workspace_text(&file.path) else {
                    continue;
                };
                let body: Vec<&str> = text
                    .lines()
                    .skip(start - 1)
                    .take((end - start + 1).min(HANDLER_LINES))
                    .collect();
                let _ = writeln!(out, "Handler `{name}` in `{}` (L{start}-{end}):", file.path);
                out.push_str(&fenced(language(&file.path), &body.join("\n")));
                found += 1;
            }
        }
        out
    }

    /// The `NOTES.md` lines that name a concept or one of its aliases.
    fn concept_context(&self, title: &str, note: &Note, inventory: &Inventory) -> String {
        let mut terms: Vec<String> = vec![title.to_lowercase()];
        terms.extend(note.aliases().iter().map(|alias| alias.to_lowercase()));
        terms.retain(|term| term.len() >= 3);
        let mut out = String::new();
        let mut taken = 0;
        for file in inventory
            .files
            .iter()
            .filter(|file| file.path.rsplit('/').next() == Some("NOTES.md"))
        {
            let Some(text) = self.workspace_text(&file.path) else {
                continue;
            };
            let hits: Vec<&str> = text
                .lines()
                .filter(|line| {
                    let line = line.to_lowercase();
                    terms.iter().any(|term| line.contains(term.as_str()))
                })
                .take(CONCEPT_NOTES_LINES - taken)
                .collect();
            if hits.is_empty() {
                continue;
            }
            taken += hits.len();
            let _ = writeln!(out, "Lines of `{}` that name it:", file.path);
            out.push_str(&fenced("markdown", &hits.join("\n")));
            if taken >= CONCEPT_NOTES_LINES {
                break;
            }
        }
        out
    }
}

/// The current note as a gardener needs it: generated lists left out but *Imported by* and
/// other regions such as *From sessions*; `None` for a stub with nothing but its summary.
fn packet_note(kind: Kind, body: &str, refresh: bool) -> Option<String> {
    let mut out = String::new();
    let mut said = false;
    if let Some(first) = body.lines().map(str::trim).find(|line| !line.is_empty())
        && !first.starts_with("## ")
    {
        let _ = writeln!(out, "{first}");
    }
    for (heading, text) in body_segments(body) {
        let generated = kind
            .sections()
            .iter()
            .any(|s| s.generated && s.name.eq_ignore_ascii_case(&heading));
        if generated && !heading.eq_ignore_ascii_case("Imported by") {
            continue;
        }
        let shown: String = text
            .trim_matches('\n')
            .lines()
            .filter(|line| !line.trim_start().starts_with("<!-- roomia:"))
            .collect::<Vec<_>>()
            .join("\n");
        if shown.trim().is_empty() {
            continue;
        }
        said |= !generated;
        let _ = write!(out, "\n## {heading}\n{}\n", shown.trim_end());
    }
    (said || refresh).then_some(out)
}

/// A module's files with their size and doc line, and its sub-modules.
fn module_context(path: &str, inventory: &Inventory) -> String {
    let mut out = String::new();
    let Some(module) = inventory.modules.iter().find(|module| module.path == path) else {
        return out;
    };
    let _ = writeln!(out, "Files of `{path}`:");
    for file in &module.files {
        let entry = inventory.files.iter().find(|entry| &entry.path == file);
        let lines = entry.map_or(0, |entry| entry.lines);
        let doc = entry
            .and_then(|entry| entry.doc.as_deref())
            .and_then(|doc| doc.lines().next())
            .unwrap_or("");
        let _ = writeln!(out, "- `{file}` ({lines} lines) {doc}");
    }
    if !module.submodules.is_empty() {
        let _ = writeln!(out, "Sub-modules: {}", module.submodules.join(", "));
    }
    out
}

/// The keys of a setting table with their defaults and comments.
fn setting_context(title: &str, inventory: &Inventory) -> String {
    let mut out = String::new();
    for table in inventory.settings.iter().filter(|table| {
        title == format!("{} ({})", table.table, table.file)
            || title.starts_with(&format!("{} ", table.table))
    }) {
        let _ = writeln!(
            out,
            "Keys of `[{}]` in `{}` (read by `{}`):",
            table.table, table.file, table.source
        );
        for key in &table.keys {
            let _ = writeln!(
                out,
                "- `{}` = {}{}",
                key.name,
                key.default_value,
                key.description
                    .as_deref()
                    .map(|text| format!(": {text}"))
                    .unwrap_or_default()
            );
        }
    }
    out
}

/// Tokens a packet is expected to cost: about four characters per input token, and
/// [`OUTPUT_TOKENS_PER_NOTE`] written per note.
pub fn estimate_tokens(packet: &str, notes: usize) -> u64 {
    estimate_from_len(packet.len(), notes)
}

pub(super) fn estimate_from_len(packet_len: usize, notes: usize) -> u64 {
    (packet_len as u64).div_ceil(4) + OUTPUT_TOKENS_PER_NOTE * notes as u64
}

/// The packet's start, before the notes: rules, Guide excerpt and reply format.
fn packet_head() -> String {
    format!(
        "{RULES}\n\nHow the vault is written:\n{}\n\n{FORMAT}\n",
        guide_excerpt()
    )
}

/// The line between the head and the notes of a packet of `notes` notes.
pub(super) fn notes_line(notes: usize) -> String {
    format!("\nNotes to write ({notes}):\n")
}
