use super::*;

// ---------------------------------------------------------------------------------------------
// Batches
// ---------------------------------------------------------------------------------------------

/// One note a batch asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchItem {
    /// The note's path inside the vault.
    pub note: String,
    /// The note's name, which the reply's `=== note: TITLE ===` must repeat.
    pub title: String,
    pub kind: Kind,
    /// The workspace file the note is about, when it has one.
    pub source: Option<String>,
    /// Source lines this note adds to its batch.
    pub lines: usize,
    /// The source goes as an outline (a file over [`OUTLINE_MIN_LINES`] lines).
    pub outline: bool,
    /// Queue priority, or [`PRIORITY_STUB`] + 1 for a stub nobody queued.
    pub priority: u8,
    /// Why the note was queued; `None` for a plain stub.
    pub reason: Option<String>,
    /// The note is `written` and asks for a refresh, not a first text.
    pub refresh: bool,
}

/// Notes sent to one gardener in one job.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Batch {
    /// `GROUP` or `GROUP #N` when the group needs several batches.
    pub id: String,
    /// The source folder, `commands roomia vault`, `settings FILE`, `screens`, `programs` or
    /// `concepts`.
    pub group: String,
    pub items: Vec<BatchItem>,
}

impl Batch {
    /// Source lines of the batch.
    pub fn lines(&self) -> usize {
        self.items.iter().map(|item| item.lines).sum()
    }

    /// The same batch with only the notes in `notes` (for a retry).
    pub fn only(&self, notes: &[String]) -> Self {
        Self {
            id: format!("{} (retry)", self.id.trim_end_matches(" (retry)")),
            group: self.group.clone(),
            items: self
                .items
                .iter()
                .filter(|item| notes.contains(&item.note))
                .cloned()
                .collect(),
        }
    }

    /// The batch item whose title the reply wrote, matched without case and, for disambiguated
    /// names (`vault › garden.rs`, `audit.rs (vault)`), also by the bare name.
    pub fn item(&self, title: &str) -> Option<&BatchItem> {
        let wanted = fold_title(title);
        self.items
            .iter()
            .find(|item| fold_title(&item.title) == wanted)
            .or_else(|| {
                let mut short = self.items.iter().filter(|item| {
                    let last = item
                        .title
                        .rsplit(super::schema::PATH_SEPARATOR)
                        .next()
                        .unwrap_or(&item.title);
                    let bare = last.split(" (").next().unwrap_or(last);
                    fold_title(last) == wanted || fold_title(bare) == wanted
                });
                let first = short.next();
                // A short name two notes share matches neither.
                short.next().is_none().then_some(first).flatten()
            })
    }
}

pub(in crate::vault) fn fold_title(title: &str) -> String {
    title
        .trim()
        .trim_matches(['`', '*', '"', '\''])
        .trim()
        .to_lowercase()
}

/// `path` is `prefix` or below it.
pub(super) fn under(path: &str, prefix: &str) -> bool {
    let prefix = prefix.trim_matches('/');
    prefix.is_empty() || path == prefix || path.starts_with(&format!("{prefix}/"))
}

/// The anchor's path, without `#needle`.
pub(super) fn anchor_path(anchor: &str) -> &str {
    anchor.split_once('#').map_or(anchor, |(path, _)| path)
}

pub(super) fn parent_dir(path: &str) -> &str {
    path.rsplit_once('/').map_or(".", |(dir, _)| dir)
}

pub(super) fn stem(rel: &str) -> &str {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    name.strip_suffix(".md").unwrap_or(name)
}

/// Where a note goes, before batches are cut.
struct Placed {
    group: String,
    /// Groups of the same order are cut together; module notes sort last in their group.
    last: bool,
    max_notes: usize,
    item: BatchItem,
}

/// Cuts the notes waiting for prose into batches (see the module docs). `notes` are
/// `(vault path, note)`; `queue` is `vault-queue.json`; `only` is a workspace path.
pub(crate) fn plan_batches(
    inventory: &Inventory,
    notes: &[(String, Note)],
    queue: &[QueueEntry],
    only: Option<&str>,
) -> Vec<Batch> {
    let queued: BTreeMap<&str, &QueueEntry> = queue
        .iter()
        .map(|entry| (entry.path.as_str(), entry))
        .collect();
    let only = only.map(str::trim).filter(|only| !only.is_empty());
    let mut placed = Vec::new();
    for (rel, note) in notes {
        if let Some(found) = place(
            inventory,
            rel,
            note,
            queued.get(rel.as_str()).copied(),
            only,
        ) {
            placed.push(found);
        }
    }

    let mut groups: BTreeMap<String, Vec<Placed>> = BTreeMap::new();
    for found in placed {
        groups.entry(found.group.clone()).or_default().push(found);
    }
    let mut batches = Vec::new();
    // Top-level commands with few subcommands share a batch, so `roomia cost` is not a job.
    let mut pack: Vec<(String, Vec<BatchItem>)> = Vec::new();
    let flush = |pack: &mut Vec<(String, Vec<BatchItem>)>, batches: &mut Vec<Batch>| {
        if pack.is_empty() {
            return;
        }
        let names: Vec<&str> = pack
            .iter()
            .map(|(group, _)| group.trim_start_matches(CLI_COMMANDS))
            .collect();
        let group = format!("{CLI_COMMANDS}{}", names.join(", "));
        let items = pack.drain(..).flat_map(|(_, items)| items).collect();
        batches.push(Batch {
            id: group.clone(),
            group,
            items,
        });
    };
    for (group, mut members) in groups {
        members.sort_by(|a, b| {
            a.last
                .cmp(&b.last)
                .then_with(|| a.item.source.cmp(&b.item.source))
                .then_with(|| a.item.note.cmp(&b.item.note))
        });
        let max_notes = members
            .iter()
            .map(|m| m.max_notes)
            .min()
            .unwrap_or(BATCH_NOTES);
        let mut cut: Vec<Vec<BatchItem>> = Vec::new();
        for member in members {
            let item = member.item;
            let fits = cut.last().is_some_and(|items| {
                let lines: usize = items.iter().map(|item| item.lines).sum();
                items.len() < max_notes && (lines + item.lines <= BATCH_LINES || item.lines == 0)
            });
            if fits {
                cut.last_mut().expect("a batch").push(item);
            } else {
                cut.push(vec![item]);
            }
        }
        let count = cut.len();
        if count == 1 && group.starts_with(CLI_COMMANDS) {
            let items = cut.pop().expect("one batch");
            let packed: usize = pack.iter().map(|(_, items)| items.len()).sum();
            if packed + items.len() > max_notes {
                flush(&mut pack, &mut batches);
            }
            pack.push((group, items));
            continue;
        }
        for (index, items) in cut.into_iter().enumerate() {
            let id = if count == 1 {
                group.clone()
            } else {
                format!("{group} #{}", index + 1)
            };
            batches.push(Batch {
                id,
                group: group.clone(),
                items,
            });
        }
    }
    flush(&mut pack, &mut batches);
    let urgency = |batch: &Batch| batch.items.iter().map(|item| item.priority).min();
    batches.sort_by(|a, b| urgency(a).cmp(&urgency(b)).then_with(|| a.id.cmp(&b.id)));
    batches
}

/// The batch place of one note, or `None` when the gardener has nothing to do for it.
fn place(
    inventory: &Inventory,
    rel: &str,
    note: &Note,
    queued: Option<&QueueEntry>,
    only: Option<&str>,
) -> Option<Placed> {
    let kind = note.kind()?;
    if !gardened(kind)
        || note.belongs_to_user()
        || rel.starts_with(&format!("{USER_FOLDER}/"))
        || !rel.starts_with(&format!("{}/", kind.folder()))
    {
        return None;
    }
    let status = note.status();
    let refresh = match (status, queued) {
        (Some("removed"), _) => return None,
        (Some("stub"), _) => false,
        (_, Some(_)) => true,
        _ => return None,
    };
    let title = stem(rel).to_owned();
    let first_path = || {
        note.paths()
            .first()
            .map(|anchor| anchor_path(anchor).to_owned())
    };
    let (group, source, lines, outline, last, max_notes) = match kind {
        Kind::File => {
            let path = note.field("path").map(str::to_owned).or_else(first_path)?;
            let file = inventory.files.iter().find(|file| file.path == path)?;
            let outline = file.lines > OUTLINE_MIN_LINES;
            let group = if outline {
                path.clone()
            } else {
                parent_dir(&path).to_owned()
            };
            let lines = file.lines.min(OUTLINE_LINES);
            (group, Some(path), lines, outline, false, BATCH_NOTES)
        }
        Kind::Module => {
            let path = note.field("path").map(str::to_owned).or_else(first_path)?;
            let path = path.trim_end_matches('/').to_owned();
            let group = if path.is_empty() {
                ".".to_owned()
            } else {
                path.clone()
            };
            (group, Some(path), 0, false, true, BATCH_NOTES)
        }
        Kind::Command => {
            let source = note.field("source").map(|s| anchor_path(s).to_owned());
            let group = if note.field("surface") == Some("mcp") {
                "commands mcp".to_owned()
            } else {
                let top = title.split_whitespace().nth(1).unwrap_or(&title);
                format!("{CLI_COMMANDS}{top}")
            };
            (group, source, 0, false, false, BATCH_NOTES)
        }
        Kind::Setting => {
            let file = note.field("file").unwrap_or("settings").to_owned();
            let source = first_path();
            (
                format!("settings {file}"),
                source,
                0,
                false,
                false,
                BATCH_NOTES,
            )
        }
        Kind::Screen => {
            let source = note.field("source").map(|s| anchor_path(s).to_owned());
            let lines = source
                .as_deref()
                .and_then(|path| inventory.files.iter().find(|file| file.path == path))
                .map_or(0, |file| file.lines.min(OUTLINE_LINES));
            (
                "screens".to_owned(),
                source,
                lines,
                lines >= OUTLINE_MIN_LINES,
                false,
                BATCH_NOTES,
            )
        }
        Kind::Program => {
            let source = first_path();
            ("programs".to_owned(), source, 0, false, false, BATCH_NOTES)
        }
        Kind::Concept => {
            let source = note
                .list("sources")
                .first()
                .map(|anchor| anchor_path(anchor).to_owned())
                .or_else(first_path);
            (
                "concepts".to_owned(),
                source,
                0,
                false,
                false,
                CONCEPT_BATCH_NOTES,
            )
        }
        _ => return None,
    };
    if let Some(only) = only {
        let mut anchors: Vec<String> = source.iter().cloned().collect();
        if kind == Kind::Concept {
            anchors.extend(
                note.list("sources")
                    .iter()
                    .map(|s| anchor_path(s).to_owned()),
            );
        }
        if !anchors.iter().any(|anchor| under(anchor, only)) {
            return None;
        }
    }
    Some(Placed {
        group,
        last,
        max_notes,
        item: BatchItem {
            note: rel.to_owned(),
            title,
            kind,
            source,
            lines,
            outline,
            priority: queued.map_or(PRIORITY_STUB + 1, |entry| entry.priority),
            reason: queued.map(|entry| entry.reason.clone()),
            refresh,
        },
    })
}
