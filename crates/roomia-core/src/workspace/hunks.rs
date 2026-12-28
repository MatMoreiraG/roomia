//! Reviewing a job's diff in parts (#170): each hunk is kept or dropped, a file that cannot be
//! split is kept or dropped whole, and a note can name a line of the diff.
//!
//! A kept commit is built from the two versions of each file, not by applying a patch: the lines
//! of a hunk are taken from one side or the other, byte for byte, so nothing moves or is guessed.

use super::*;

/// One change a reviewer keeps or drops: a hunk, or a whole file (or files that only make
/// sense together) where it cannot be split.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unit {
    /// 1-based, in the order of the diff: what `roomia merge approve --drop` and `roomia merge
    /// revert --only` take.
    pub id: usize,
    /// The `@@` line of a hunk; `None` for a whole file.
    pub header: Option<String>,
    /// Why the file is kept or dropped whole.
    pub whole: Option<Whole>,
    /// The parts of the diff it covers.
    pub spans: Vec<Span>,
}

/// Lines `start..end` of the diff (0-based), about the file `path`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Span {
    pub path: String,
    pub start: usize,
    pub end: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Whole {
    Added,
    Deleted,
    Renamed,
    /// Its mode changed, with or without its content.
    Mode,
    /// A link, a change between a file and a link, or a file swapped with a folder.
    Special,
    Binary,
}

impl Whole {
    fn name(self) -> &'static str {
        match self {
            Self::Added => "new file",
            Self::Deleted => "deleted",
            Self::Renamed => "renamed",
            Self::Mode => "mode change",
            Self::Special => "link or type change",
            Self::Binary => "binary",
        }
    }
}

impl Unit {
    /// One line that names the change.
    pub fn label(&self) -> String {
        let mut paths: Vec<&str> = Vec::new();
        for span in &self.spans {
            if !paths.contains(&span.path.as_str()) {
                paths.push(&span.path);
            }
        }
        let paths = paths.join(" and ");
        match (&self.header, self.whole) {
            (Some(header), _) => format!("{paths} {header}"),
            (None, Some(whole)) => format!("{paths} (whole: {})", whole.name()),
            (None, None) => paths,
        }
    }

    /// Whether line `index` of the diff belongs to this change.
    pub fn covers(&self, index: usize) -> bool {
        self.spans
            .iter()
            .any(|span| (span.start..span.end).contains(&index))
    }
}

/// Where a line of a diff is in its file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineAnchor {
    pub line: u64,
    /// The line is gone: `line` counts in the old file.
    pub removed: bool,
}

/// A note on one line of the diff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineNote {
    pub path: String,
    pub line: u64,
    pub removed: bool,
    pub text: String,
}

impl LineNote {
    /// From `FILE:LINE`, or `FILE:-LINE` for a removed line, and the note.
    pub fn parse(at: &str, text: &str) -> Result<Self> {
        let bad = || format!("expected FILE:LINE (FILE:-LINE for a removed line), not {at:?}");
        let (path, line) = at.rsplit_once(':').with_context(bad)?;
        let (line, removed) = match line.strip_prefix('-') {
            Some(line) => (line, true),
            None => (line, false),
        };
        let line: u64 = line.parse().ok().with_context(bad)?;
        ensure!(!path.is_empty() && line > 0, bad());
        ensure!(!text.trim().is_empty(), "the note on {at} is empty");
        Ok(Self {
            path: path.to_owned(),
            line,
            removed,
            text: text.trim().to_owned(),
        })
    }

    /// `FILE:LINE`, as a send-back note names it.
    pub fn place(&self) -> String {
        if self.removed {
            format!("{}:{} (removed line, old file)", self.path, self.line)
        } else {
            format!("{}:{}", self.path, self.line)
        }
    }
}

/// The note a send-back gives the agent: `general`, then each line note with its file and line.
pub fn send_back_note(general: &str, notes: &[LineNote]) -> String {
    let mut note = general.trim().to_owned();
    if notes.is_empty() {
        return note;
    }
    if !note.is_empty() {
        note.push_str("\n\n");
    }
    note.push_str("Notes on lines:");
    for line in notes {
        let text = line.text.trim().replace('\n', "\n  ");
        note.push_str(&format!("\n- {}: {text}", line.place()));
    }
    note
}

/// The old and new start and length of a `@@ -a,b +c,d @@` line.
fn hunk_ranges(header: &str) -> Option<[usize; 4]> {
    let rest = header.strip_prefix("@@ -")?;
    let (old, rest) = rest.split_once(" +")?;
    let (new, _) = rest.split_once(" @@")?;
    let range = |text: &str| -> Option<(usize, usize)> {
        match text.split_once(',') {
            Some((start, len)) => Some((start.parse().ok()?, len.parse().ok()?)),
            None => Some((text.parse().ok()?, 1)),
        }
    };
    let ((old_start, old_len), (new_start, new_len)) = (range(old)?, range(new)?);
    Some([old_start, old_len, new_start, new_len])
}

/// Where line `index` of a diff is in its file; `None` for a line outside every hunk. `line`
/// gives the diff's lines, without their line ends.
pub fn line_anchor<'a>(line: impl Fn(usize) -> &'a str, index: usize) -> Option<LineAnchor> {
    let mut start = index;
    loop {
        let text = line(start);
        if text.starts_with("diff --git ") {
            return None;
        }
        if text.starts_with("@@ ") {
            break;
        }
        start = start.checked_sub(1)?;
    }
    let [old_start, old_len, new_start, new_len] = hunk_ranges(line(start))?;
    let (mut old, mut new) = (0, 0);
    for at in start + 1..=index {
        // Past the hunk's last line: what follows belongs to no file.
        if old >= old_len && new >= new_len {
            return None;
        }
        let kind = line(at).bytes().next().unwrap_or(b' ');
        let anchor = match kind {
            b'-' => Some(LineAnchor {
                line: (old_start + old) as u64,
                removed: true,
            }),
            b'+' | b' ' => Some(LineAnchor {
                line: (new_start + new) as u64,
                removed: false,
            }),
            _ => None,
        };
        if at == index {
            return anchor;
        }
        old += usize::from(matches!(kind, b'-' | b' '));
        new += usize::from(matches!(kind, b'+' | b' '));
    }
    None
}

/// One entry of `git diff --raw`.
struct Change {
    old_mode: String,
    new_mode: String,
    old: String,
    new: String,
    status: u8,
    path: Vec<u8>,
}

struct Hunk {
    /// Its lines in the diff.
    start: usize,
    end: usize,
    header: String,
    old_start: usize,
    old_len: usize,
    new_start: usize,
    new_len: usize,
}

/// The lines of one `diff --git` part of a patch.
struct Section {
    start: usize,
    end: usize,
    hunks: Vec<Hunk>,
}

/// What a unit changes in the tree.
enum Part {
    /// Hunk `hunk` of change `change`.
    Hunk { change: usize, hunk: usize },
    /// These changes, whole.
    Files(Vec<usize>),
}

struct Plan {
    changes: Vec<Change>,
    /// The first section of each change.
    first: Vec<usize>,
    sections: Vec<Section>,
    units: Vec<(Unit, Part)>,
}

impl Plan {
    /// Refuses `ids` that name a change this diff does not have.
    fn check_ids(&self, ids: &BTreeSet<usize>) -> Result<()> {
        if let Some(unknown) = ids.iter().find(|id| **id == 0 || **id > self.units.len()) {
            anyhow::bail!(
                "there is no change {unknown}; this diff has changes 1 to {}",
                self.units.len()
            );
        }
        Ok(())
    }

    fn into_units(self) -> Vec<Unit> {
        self.units.into_iter().map(|(unit, _)| unit).collect()
    }
}

fn raw_changes(raw: &[u8]) -> Result<Vec<Change>> {
    let mut fields = raw.split(|byte| *byte == 0);
    let mut changes = Vec::new();
    while let Some(meta) = fields.next().filter(|meta| !meta.is_empty()) {
        let path = fields.next().context("a change without a path")?;
        let meta = std::str::from_utf8(meta)?;
        let words: Vec<&str> = meta.trim_start_matches(':').split(' ').collect();
        let [old_mode, new_mode, old, new, status] = words[..] else {
            anyhow::bail!("unexpected change line from git: {meta}");
        };
        changes.push(Change {
            old_mode: old_mode.into(),
            new_mode: new_mode.into(),
            old: old.into(),
            new: new.into(),
            status: status.bytes().next().context("a change without a status")?,
            path: path.to_vec(),
        });
    }
    Ok(changes)
}

/// The old and new path of each rename in `git diff --name-status -M -z`.
fn renames(listed: &[u8]) -> Vec<(&[u8], &[u8])> {
    let mut fields = listed.split(|byte| *byte == 0);
    let mut renames = Vec::new();
    while let Some(status) = fields.next().filter(|status| !status.is_empty()) {
        let Some(path) = fields.next() else { break };
        if status.starts_with(b"R")
            && let Some(to) = fields.next()
        {
            renames.push((path, to));
        }
    }
    renames
}

fn sections(patch: &[u8]) -> Vec<Section> {
    let lines: Vec<&[u8]> = patch.split_inclusive(|byte| *byte == b'\n').collect();
    let mut sections: Vec<Section> = Vec::new();
    let mut at = 0;
    while at < lines.len() {
        if lines[at].starts_with(b"diff --git ") {
            if let Some(last) = sections.last_mut() {
                last.end = at;
            }
            sections.push(Section {
                start: at,
                end: lines.len(),
                hunks: Vec::new(),
            });
            at += 1;
            continue;
        }
        let header = String::from_utf8_lossy(lines[at]);
        let header = header.trim_end_matches(['\n', '\r']);
        let (Some(section), Some([old_start, old_len, new_start, new_len])) =
            (sections.last_mut(), hunk_ranges(header))
        else {
            at += 1;
            continue;
        };
        let (mut old, mut new, mut end) = (old_len, new_len, at + 1);
        while end < lines.len() && (old > 0 || new > 0) {
            match lines[end].first() {
                Some(b'-') => old = old.saturating_sub(1),
                Some(b'+') => new = new.saturating_sub(1),
                Some(b'\\') => {}
                _ => {
                    old = old.saturating_sub(1);
                    new = new.saturating_sub(1);
                }
            }
            end += 1;
        }
        // "\ No newline at end of file" after the last line.
        if lines.get(end).is_some_and(|line| line.starts_with(b"\\")) {
            end += 1;
        }
        section.hunks.push(Hunk {
            start: at,
            end,
            header: header.to_owned(),
            old_start,
            old_len,
            new_start,
            new_len,
        });
        at = end;
    }
    sections
}

/// Whether one path is a folder that holds the other.
fn holds(folder: &[u8], path: &[u8]) -> bool {
    path.len() > folder.len() && path.starts_with(folder) && path[folder.len()] == b'/'
}

/// Why `change` cannot be split, when it cannot.
fn whole(change: &Change, hunks: &[Hunk]) -> Option<Whole> {
    let file = |mode: &str| matches!(mode, "100644" | "100755");
    match change.status {
        b'A' => Some(Whole::Added),
        b'D' => Some(Whole::Deleted),
        b'M' if !file(&change.old_mode) || !file(&change.new_mode) => Some(Whole::Special),
        b'M' if change.old_mode != change.new_mode => Some(Whole::Mode),
        b'M' if hunks.is_empty() => Some(Whole::Binary),
        b'M' => None,
        _ => Some(Whole::Special),
    }
}

fn plan(raw: &[u8], listed: &[u8], patch: &[u8]) -> Result<Plan> {
    let changes = raw_changes(raw)?;
    let sections = sections(patch);
    // A change between a file and a link is printed as a deletion and a creation.
    let mut first = Vec::new();
    let mut count = 0;
    for change in &changes {
        first.push(count);
        count += if change.status == b'T' { 2 } else { 1 };
    }
    ensure!(
        count == sections.len(),
        "roomia cannot split this diff into changes"
    );

    // Each change starts in a group of its own; renames and file and folder swaps join two.
    let mut group: Vec<usize> = (0..changes.len()).collect();
    let mut reason: Vec<Option<Whole>> = vec![None; changes.len()];
    let mut join = |a: usize, b: usize, why: Whole, group: &mut Vec<usize>| {
        let (keep, gone) = (group[a].min(group[b]), group[a].max(group[b]));
        for id in group.iter_mut() {
            if *id == gone {
                *id = keep;
            }
        }
        reason[keep] = reason[keep].or(reason[gone]).or(Some(why));
    };
    let find = |path: &[u8]| changes.iter().position(|change| change.path == path);
    for (from, to) in renames(listed) {
        if let (Some(from), Some(to)) = (find(from), find(to)) {
            join(from, to, Whole::Renamed, &mut group);
        }
    }
    for (a, gone) in changes.iter().enumerate() {
        if gone.status != b'D' {
            continue;
        }
        for (b, added) in changes.iter().enumerate() {
            if added.status == b'A'
                && (holds(&gone.path, &added.path) || holds(&added.path, &gone.path))
            {
                join(a, b, Whole::Special, &mut group);
            }
        }
    }

    let span = |change: usize, start: usize, end: usize| Span {
        path: String::from_utf8_lossy(&changes[change].path).into_owned(),
        start,
        end,
    };
    let mut units = Vec::new();
    for (change, &leads) in group.iter().enumerate() {
        if leads != change {
            continue;
        }
        let members: Vec<usize> = (0..changes.len())
            .filter(|other| group[*other] == change)
            .collect();
        let hunks = &sections[first[change]].hunks;
        let why = reason[change].or_else(|| whole(&changes[change], hunks));
        if let Some(why) = why {
            let mut spans = Vec::new();
            for &member in &members {
                let count = if changes[member].status == b'T' {
                    2
                } else {
                    1
                };
                for section in &sections[first[member]..first[member] + count] {
                    spans.push(span(member, section.start, section.end));
                }
            }
            let unit = Unit {
                id: units.len() + 1,
                header: None,
                whole: Some(why),
                spans,
            };
            units.push((unit, Part::Files(members)));
            continue;
        }
        for (index, hunk) in hunks.iter().enumerate() {
            let unit = Unit {
                id: units.len() + 1,
                header: Some(hunk.header.clone()),
                whole: None,
                spans: vec![span(change, hunk.start, hunk.end)],
            };
            units.push((
                unit,
                Part::Hunk {
                    change,
                    hunk: index,
                },
            ));
        }
    }
    Ok(Plan {
        changes,
        first,
        sections,
        units,
    })
}

/// `head` with the `dropped` hunks put back as they are in `base`.
fn revert_hunks(base: &[u8], head: &[u8], hunks: &[Hunk], dropped: &[bool]) -> Result<Vec<u8>> {
    let base: Vec<&[u8]> = base.split_inclusive(|byte| *byte == b'\n').collect();
    let head: Vec<&[u8]> = head.split_inclusive(|byte| *byte == b'\n').collect();
    // A range of no lines names the line it comes after.
    let index = |start: usize, len: usize| {
        if len == 0 {
            start
        } else {
            start.saturating_sub(1)
        }
    };
    let mut content = Vec::new();
    let mut done = 0;
    for (hunk, dropped) in hunks.iter().zip(dropped) {
        let old = index(hunk.old_start, hunk.old_len);
        let new = index(hunk.new_start, hunk.new_len);
        ensure!(
            old >= done && old + hunk.old_len <= base.len() && new + hunk.new_len <= head.len(),
            "the diff does not fit the file"
        );
        content.extend(base[done..old].concat());
        let side = if *dropped {
            &base[old..old + hunk.old_len]
        } else {
            &head[new..new + hunk.new_len]
        };
        content.extend(side.concat());
        done = old + hunk.old_len;
    }
    content.extend(base[done..].concat());
    Ok(content)
}

/// Runs Git in the Git directory `dir` with the index `index`, giving it `input`.
fn git_with_index(dir: &Path, index: &Path, args: &[&str], input: &[u8]) -> Result<Vec<u8>> {
    let mut command = git_command(dir);
    command
        .args(args)
        .env("GIT_INDEX_FILE", index)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().context("could not run git")?;
    let mut stdin = child.stdin.take().context("git has no stdin")?;
    let input = input.to_vec();
    // Write from another thread so a long answer cannot fill the pipe and stall both.
    let writer = thread::spawn(move || stdin.write_all(&input));
    let output = child.wait_with_output()?;
    let written = writer
        .join()
        .map_err(|_| anyhow::anyhow!("writing to git panicked"))?;
    ensure!(
        output.status.success(),
        "git {} failed: {}",
        args.first().copied().unwrap_or_default(),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    written?;
    Ok(output.stdout)
}

/// Splits `base..head`, read in the checkout `path`, into changes.
fn plan_between(path: &Path, base: &str, head: &str) -> Result<Plan> {
    let diff = |options: &[&str]| -> Result<Vec<u8>> {
        let mut args = vec!["diff", "--no-ext-diff", "--no-textconv"];
        args.extend(options);
        args.extend([base, head, "--"]);
        Ok(worktree_git(path, args)?.stdout)
    };
    let raw = diff(&["--raw", "-z", "--no-renames", "--no-abbrev"])?;
    let listed = diff(&["--name-status", "-z", "-M"])?;
    plan(&raw, &listed, &patch_between(path, base, head)?)
}

/// The changes the landed commit `head` of the project makes itself (see [`own_start`]), placed
/// in the lines of [`diff_from`]. [`Worktree::revert_target`] takes their ids.
pub(crate) fn landed_units(
    project: &Path,
    from: &str,
    head: &str,
    base: Option<&str>,
) -> Result<Vec<Unit>> {
    let start = own_start(project, from, head, base)?;
    Ok(plan_between(project, &start, head)?.into_units())
}

impl Worktree {
    fn plan_units(&self, base: &str, head: &str) -> Result<Plan> {
        plan_between(&self.path, base, head)
    }

    /// The changes of `base..head` a reviewer can drop, placed in the lines of
    /// [`Worktree::review_diff`].
    pub(crate) fn units(&self, base: &str, head: &str) -> Result<Vec<Unit>> {
        Ok(self.plan_units(base, head)?.into_units())
    }

    /// What [`Worktree::commit_revert`] goes back to from the landed commit `head`: the commit
    /// its own changes start at (see [`own_start`]), or with `only` the tree of `head` without
    /// those of its [`landed_units`]. Also names the chosen changes, or nothing when the whole
    /// job goes back, which choosing every change does too.
    pub(crate) fn revert_target(
        &self,
        from: &str,
        head: &str,
        base: Option<&str>,
        only: Option<&BTreeSet<usize>>,
    ) -> Result<(String, Vec<String>)> {
        let start = own_start(&self.project, from, head, base)?;
        let Some(only) = only else {
            return Ok((start, Vec::new()));
        };
        ensure!(
            !only.is_empty(),
            "no change to revert was named; name at least one"
        );
        // Split where `landed_units` does, so that the ids are the ones the user was shown.
        let plan = plan_between(&self.project, &start, head)?;
        plan.check_ids(only)?;
        if only.len() == plan.units.len() {
            return Ok((start, Vec::new()));
        }
        self.tree_without(&plan, head, only)
    }

    /// Writes the commit that holds `head` without the changes `dropped` of `base..head`, and
    /// returns it with the names of those changes. It moves nothing: see
    /// [`Worktree::take_commit`]. `head` is not in its history, so the dropped work never
    /// reaches the room branch.
    pub(crate) fn commit_without(
        &self,
        base: &str,
        head: &str,
        dropped: &BTreeSet<usize>,
    ) -> Result<(String, Vec<String>)> {
        let plan = self.plan_units(base, head)?;
        ensure!(!dropped.is_empty(), "no change to drop");
        plan.check_ids(dropped)?;
        ensure!(
            dropped.len() < plan.units.len(),
            "every change is dropped, so nothing would land; reject the job instead"
        );
        let (tree, names) = self.tree_without(&plan, head, dropped)?;

        // The commit descends from the job's start and, after a conflict resolution, from the
        // room commit it was resolved on.
        let git = &self.common_git_dir;
        let mut parents = vec![self.base.clone()];
        if let Some(room) = self.resolved_on(head)? {
            if is_ancestor(git, &self.base, room)? {
                parents.clear();
            }
            parents.push(room.to_owned());
        }
        let subject = chair_subject(&self.id, false);
        let mut args = vec!["commit-tree", tree.as_str()];
        for parent in &parents {
            args.extend(["-p", parent.as_str()]);
        }
        args.extend(["-m", subject.as_str()]);
        Ok((git_text(git, &args)?, names))
    }

    /// Writes the tree of `head` without the changes `dropped` of `plan`, which must all be in
    /// it, and returns it with the names of those changes.
    fn tree_without(
        &self,
        plan: &Plan,
        head: &str,
        dropped: &BTreeSet<usize>,
    ) -> Result<(String, Vec<String>)> {
        // For each change, whether it goes back whole, or which of its hunks do.
        let mut revert_whole = vec![false; plan.changes.len()];
        let mut revert_some: BTreeMap<usize, Vec<bool>> = BTreeMap::new();
        let mut names = Vec::new();
        for (unit, part) in &plan.units {
            if !dropped.contains(&unit.id) {
                continue;
            }
            names.push(unit.label());
            match part {
                Part::Files(changes) => {
                    for change in changes {
                        revert_whole[*change] = true;
                    }
                }
                Part::Hunk { change, hunk } => {
                    let hunks = plan.sections[plan.first[*change]].hunks.len();
                    revert_some
                        .entry(*change)
                        .or_insert_with(|| vec![false; hunks])[*hunk] = true;
                }
            }
        }

        let git = &self.common_git_dir;
        let scratch = tempfile::tempdir_in(git)?;
        let index = scratch.path().join("index");
        git_with_index(git, &index, &["read-tree", head], &[])?;
        let blob = |id: &str| -> Result<Vec<u8>> {
            Ok(worktree_git(git, ["cat-file", "blob", id])?.stdout)
        };
        // Removals go first, so that a file and a folder of one name are never both listed.
        let mut removals = Vec::new();
        let mut entries = Vec::new();
        let list = |into: &mut Vec<u8>, mode: &str, id: &str, path: &[u8]| {
            into.extend_from_slice(format!("{mode} {id}\t").as_bytes());
            into.extend_from_slice(path);
            into.push(0);
        };
        for (number, change) in plan.changes.iter().enumerate() {
            if revert_whole[number] {
                if change.status == b'A' {
                    let none = "0".repeat(change.new.len());
                    list(&mut removals, "0", &none, &change.path);
                } else {
                    list(&mut entries, &change.old_mode, &change.old, &change.path);
                }
            } else if let Some(hunks) = revert_some.get(&number) {
                let content = revert_hunks(
                    &blob(&change.old)?,
                    &blob(&change.new)?,
                    &plan.sections[plan.first[number]].hunks,
                    hunks,
                )?;
                let id = git_with_index(
                    git,
                    &index,
                    &["hash-object", "-w", "--no-filters", "--stdin"],
                    &content,
                )?;
                let id = String::from_utf8(id)?;
                list(&mut entries, &change.new_mode, id.trim(), &change.path);
            }
        }
        removals.extend(entries);
        git_with_index(
            git,
            &index,
            &["update-index", "-z", "--index-info"],
            &removals,
        )?;
        let tree = String::from_utf8(git_with_index(git, &index, &["write-tree"], &[])?)?;
        Ok((tree.trim().to_owned(), names))
    }

    /// Saves the work before changes were dropped from it: the whole commit `head` on a branch of
    /// the project, and the dropped part alone as a patch that applies on `kept`.
    pub(crate) fn save_dropped(
        &self,
        room: &Room,
        head: &str,
        kept: &str,
    ) -> Result<(String, PathBuf)> {
        let name = format!("{}-{}", self.id, head.get(..12).unwrap_or(head));
        let path = saved_patch_path(room, &format!("dropped-{name}"))?;
        atomic_write(&path, &patch_between(&self.path, kept, head)?)?;
        self.import_head(head)?;
        let branch = format!("roomia/dropped/{name}");
        worktree_git(
            &self.project,
            ["update-ref", &format!("refs/heads/{branch}"), head],
        )?;
        Ok((branch, path))
    }

    /// Moves the sealed checkout from the commit `from` to `to`.
    pub(crate) fn take_commit(&self, from: &str, to: &str) -> Result<()> {
        ensure!(
            self.sealed_head()? == from,
            "the sealed job commit changed before its changes were dropped"
        );
        // Refuses, before it changes anything, when an untracked or ignored file is in the way.
        worktree_git(
            &self.path,
            [
                "checkout",
                "-q",
                "--no-overwrite-ignore",
                "-B",
                &self.branch,
                to,
            ],
        )?;
        ensure!(
            self.sealed_head()? == to,
            "the job checkout did not reach the commit with the kept changes"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A project whose first commit holds `files`, and its room.
    fn project(files: &[(&str, &[u8])]) -> Result<(tempfile::TempDir, Room)> {
        let dir = tempfile::tempdir()?;
        let project = roomia_platform::fs::canonicalize(dir.path())?.join("project");
        fs::create_dir(&project)?;
        worktree_git(&project, ["init", "-q", "-b", "main"])?;
        for (name, content) in files {
            fs::write(project.join(name), content)?;
        }
        worktree_git(&project, ["add", "."])?;
        worktree_git(&project, ["commit", "-qm", "base"])?;
        let room = Room::init(&project)?;
        Ok((dir, room))
    }

    fn content(job: &Worktree, commit: &str, path: &str) -> Result<Option<Vec<u8>>> {
        let listed = worktree_git(&job.common_git_dir, ["ls-tree", "-r", commit, "--", path])?;
        if listed.stdout.is_empty() {
            return Ok(None);
        }
        let blob = format!("{commit}:{path}");
        Ok(Some(
            worktree_git(&job.common_git_dir, ["cat-file", "blob", &blob])?.stdout,
        ))
    }

    fn numbered(changed: &[(usize, &str)], count: usize, end: &str) -> Vec<u8> {
        let lines: Vec<String> = (1..=count)
            .map(|number| {
                changed
                    .iter()
                    .find(|(at, _)| *at == number)
                    .map_or_else(|| format!("line {number}"), |(_, text)| (*text).to_owned())
            })
            .collect();
        format!("{}{end}", lines.join("\n")).into_bytes()
    }

    fn ids(dropped: &[usize]) -> BTreeSet<usize> {
        dropped.iter().copied().collect()
    }

    #[test]
    fn each_hunk_is_kept_or_dropped_by_itself() -> Result<()> {
        let base = numbered(&[], 30, "\n");
        let (_dir, room) = project(&[("a.txt", &base)])?;
        let job = Worktree::create(&room, "hk001")?;
        let edits = [(2, "two"), (15, "fifteen\nand more"), (29, "twenty nine")];
        fs::write(job.path.join("a.txt"), numbered(&edits, 30, "\n"))?;
        let head = job.seal("hk001", &[])?;

        let units = job.units(&job.base, &head)?;
        assert_eq!(units.len(), 3, "{units:?}");
        assert!(units.iter().all(|unit| unit.whole.is_none()));
        // The units name the lines of the diff the reviewer sees.
        let diff = job.review_diff(&job.base, &head)?;
        let lines: Vec<&str> = diff.lines().collect();
        for unit in &units {
            let span = &unit.spans[0];
            assert!(lines[span.start].starts_with("@@ "), "{diff}");
            assert_eq!(span.path, "a.txt");
        }

        let (kept, names) = job.commit_without(&job.base, &head, &ids(&[2]))?;
        assert_eq!(names.len(), 1);
        let expected = numbered(&[(2, "two"), (29, "twenty nine")], 30, "\n");
        assert_eq!(content(&job, &kept, "a.txt")?, Some(expected));

        let (kept, _) = job.commit_without(&job.base, &head, &ids(&[1, 3]))?;
        let expected = numbered(&[(15, "fifteen\nand more")], 30, "\n");
        assert_eq!(content(&job, &kept, "a.txt")?, Some(expected));
        // The dropped work is not in the history of what lands.
        assert!(!is_ancestor(&job.common_git_dir, &head, &kept)?);
        assert!(is_ancestor(&job.common_git_dir, &job.base, &kept)?);

        // Saved first, while the job branch still holds the whole work.
        let (branch, patch) = job.save_dropped(&room, &head, &kept)?;
        job.take_commit(&head, &kept)?;
        assert_eq!(job.sealed_head()?, kept);
        assert_eq!(git_text(&job.project, &["rev-parse", &branch])?, head);
        let patch = fs::read_to_string(patch)?;
        assert!(patch.contains("+two") && !patch.contains("+fifteen"), "{patch}");
        Ok(())
    }

    #[test]
    fn a_missing_newline_and_windows_line_ends_stay_as_they_were() -> Result<()> {
        let base = numbered(&[], 20, "");
        let windows = b"one\r\ntwo\r\nthree\r\n".to_vec();
        let (_dir, room) = project(&[("a.txt", &base), ("w.txt", &windows)])?;
        let job = Worktree::create(&room, "hk002")?;
        let head_text = numbered(&[(1, "first"), (20, "last")], 20, "\n");
        fs::write(job.path.join("a.txt"), &head_text)?;
        fs::write(job.path.join("w.txt"), b"one\r\n2\r\nthree\r\n")?;
        let head = job.seal("hk002", &[])?;
        assert_eq!(job.units(&job.base, &head)?.len(), 3);

        let (kept, _) = job.commit_without(&job.base, &head, &ids(&[2]))?;
        let expected = numbered(&[(1, "first")], 20, "");
        assert_eq!(content(&job, &kept, "a.txt")?, Some(expected));
        assert_eq!(
            content(&job, &kept, "w.txt")?.as_deref(),
            Some(&b"one\r\n2\r\nthree\r\n"[..])
        );

        let (kept, _) = job.commit_without(&job.base, &head, &ids(&[1, 3]))?;
        let expected = numbered(&[(20, "last")], 20, "\n");
        assert_eq!(content(&job, &kept, "a.txt")?, Some(expected));
        assert_eq!(content(&job, &kept, "w.txt")?, Some(windows));
        Ok(())
    }

    #[test]
    fn new_deleted_binary_and_renamed_files_go_whole() -> Result<()> {
        let moved = numbered(&[], 12, "\n");
        let (_dir, room) = project(&[
            ("bin", b"\0one"),
            ("gone.txt", b"going\n"),
            ("kept.txt", b"kept\n"),
            ("old.txt", &moved),
        ])?;
        let job = Worktree::create(&room, "hk003")?;
        fs::write(job.path.join("bin"), b"\0two")?;
        fs::remove_file(job.path.join("gone.txt"))?;
        fs::write(job.path.join("kept.txt"), "edited\n")?;
        fs::remove_file(job.path.join("old.txt"))?;
        fs::write(job.path.join("new.txt"), numbered(&[(3, "three")], 12, "\n"))?;
        fs::write(job.path.join("fresh with space.txt"), "fresh\n")?;
        let head = job.seal("hk003", &[".".into()])?;

        let units = job.units(&job.base, &head)?;
        let labels: Vec<String> = units.iter().map(Unit::label).collect();
        let whole: Vec<Option<Whole>> = units.iter().map(|unit| unit.whole).collect();
        assert_eq!(
            whole,
            [
                Some(Whole::Binary),
                Some(Whole::Added),
                Some(Whole::Deleted),
                None,
                Some(Whole::Renamed),
            ],
            "{labels:?}"
        );
        assert_eq!(labels[4], "new.txt and old.txt (whole: renamed)");

        // Everything but the edit of kept.txt goes back.
        let (kept, _) = job.commit_without(&job.base, &head, &ids(&[1, 2, 3, 5]))?;
        assert_eq!(content(&job, &kept, "bin")?.as_deref(), Some(&b"\0one"[..]));
        assert_eq!(content(&job, &kept, "fresh with space.txt")?, None);
        assert!(content(&job, &kept, "gone.txt")?.is_some());
        assert_eq!(content(&job, &kept, "old.txt")?, Some(moved));
        assert_eq!(content(&job, &kept, "new.txt")?, None);
        assert_eq!(
            content(&job, &kept, "kept.txt")?.as_deref(),
            Some(&b"edited\n"[..])
        );

        // Only the edit goes back: the other changes stay as the job made them.
        let (kept, _) = job.commit_without(&job.base, &head, &ids(&[4]))?;
        assert_eq!(content(&job, &kept, "old.txt")?, None);
        assert_eq!(content(&job, &kept, "gone.txt")?, None);
        assert_eq!(content(&job, &kept, "bin")?.as_deref(), Some(&b"\0two"[..]));
        assert_eq!(
            content(&job, &kept, "kept.txt")?.as_deref(),
            Some(&b"kept\n"[..])
        );
        Ok(())
    }

    #[test]
    fn a_file_turned_into_a_folder_goes_as_one_change() -> Result<()> {
        let (_dir, room) = project(&[("a", b"file\n"), ("b.txt", b"b\n")])?;
        let job = Worktree::create(&room, "hk004")?;
        fs::remove_file(job.path.join("a"))?;
        fs::create_dir(job.path.join("a"))?;
        fs::write(job.path.join("a/inner"), "inside\n")?;
        fs::write(job.path.join("b.txt"), "B\n")?;
        let head = job.seal("hk004", &[".".into()])?;

        let units = job.units(&job.base, &head)?;
        assert_eq!(units.len(), 2, "{units:?}");
        assert_eq!(units[0].whole, Some(Whole::Special));
        let (kept, _) = job.commit_without(&job.base, &head, &ids(&[1]))?;
        assert_eq!(content(&job, &kept, "a")?.as_deref(), Some(&b"file\n"[..]));
        assert_eq!(content(&job, &kept, "a/inner")?, None);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_mode_change_and_a_link_go_whole() -> Result<()> {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let (_dir, room) = project(&[("run.sh", b"echo\n"), ("link", b"text\n")])?;
        let job = Worktree::create(&room, "hk005")?;
        fs::write(job.path.join("run.sh"), "echo two\n")?;
        fs::set_permissions(job.path.join("run.sh"), fs::Permissions::from_mode(0o755))?;
        fs::remove_file(job.path.join("link"))?;
        symlink("run.sh", job.path.join("link"))?;
        let head = job.seal("hk005", &[])?;

        let units = job.units(&job.base, &head)?;
        let whole: Vec<Option<Whole>> = units.iter().map(|unit| unit.whole).collect();
        assert_eq!(whole, [Some(Whole::Special), Some(Whole::Mode)]);
        // The link's deletion and creation are one change.
        assert_eq!(units[0].spans.len(), 2);

        let (kept, _) = job.commit_without(&job.base, &head, &ids(&[2]))?;
        let mode = |commit: &str, path: &str| -> Result<String> {
            let line = git_text(&job.common_git_dir, &["ls-tree", commit, "--", path])?;
            Ok(line.chars().take(6).collect())
        };
        assert_eq!(mode(&kept, "run.sh")?, "100644");
        assert_eq!(mode(&kept, "link")?, "120000");
        let (kept, _) = job.commit_without(&job.base, &head, &ids(&[1]))?;
        assert_eq!(mode(&kept, "run.sh")?, "100755");
        assert_eq!(mode(&kept, "link")?, "100644");
        Ok(())
    }

    #[test]
    fn dropping_everything_or_an_unknown_change_is_refused() -> Result<()> {
        let (_dir, room) = project(&[("a.txt", b"a\n")])?;
        let job = Worktree::create(&room, "hk006")?;
        fs::write(job.path.join("a.txt"), "b\n")?;
        let head = job.seal("hk006", &[])?;
        let refused = |dropped: &[usize]| {
            job.commit_without(&job.base, &head, &ids(dropped))
                .unwrap_err()
                .to_string()
        };
        assert!(refused(&[1]).contains("reject the job"));
        assert!(refused(&[2]).contains("no change 2"));
        assert!(refused(&[0]).contains("no change 0"));
        assert_eq!(job.sealed_head()?, head);
        Ok(())
    }

    #[test]
    fn a_diff_line_is_placed_in_its_file() {
        let diff = [
            "diff --git a/a b/a",
            "--- a/a",
            "+++ b/a",
            "@@ -10,3 +20,3 @@ fn a() {",
            " same",
            "-old",
            "+new",
            " same",
            "",
            "# Untracked files",
        ];
        let at = |index| line_anchor(|line| diff[line], index);
        let new = |line| {
            Some(LineAnchor {
                line,
                removed: false,
            })
        };
        assert_eq!(at(1), None);
        assert_eq!(at(3), None);
        assert_eq!(at(4), new(20));
        assert_eq!(
            at(5),
            Some(LineAnchor {
                line: 11,
                removed: true
            })
        );
        assert_eq!(at(6), new(21));
        assert_eq!(at(7), new(22));
        assert_eq!(at(9), None);
    }

    #[test]
    fn line_notes_go_into_the_send_back_note_with_file_and_line() -> Result<()> {
        let notes = [
            LineNote::parse("src/a.rs:12", " rename this ")?,
            LineNote::parse("src/a.rs:-7", "why remove it?")?,
        ];
        assert_eq!(
            send_back_note("Please fix.", &notes),
            "Please fix.\n\nNotes on lines:\n- src/a.rs:12: rename this\n- src/a.rs:7 (removed \
             line, old file): why remove it?"
        );
        assert_eq!(
            send_back_note("", &notes[..1]),
            "Notes on lines:\n- src/a.rs:12: rename this"
        );
        assert_eq!(send_back_note(" only this ", &[]), "only this");
        for bad in ["src/a.rs", "src/a.rs:0", ":3", "a:x"] {
            assert!(LineNote::parse(bad, "note").is_err(), "{bad}");
        }
        assert!(LineNote::parse("a:1", "  ").is_err());
        Ok(())
    }
}
