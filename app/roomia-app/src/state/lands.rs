//! The lands of the Memory map: which land each note of the vault belongs to, and the name each
//! land shows. Pure state, no I/O.
//!
//! A note outside the wiki belongs to its top folder. The wiki has a page per source file, so its
//! pages are divided along the project's own folders, and a big folder without folders along its
//! links. The result depends on the set of paths and links only, not on their order.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, HashMap},
    path::Path,
};

use gpui::SharedString;
use roomia_core::vault::pages::WIKI_FOLDER;
use roomia_i18n::t;

use super::graph_map::label_propagate;
use super::memory::{FOLDERS, folder_group, note_folder};
use super::room::capitalize;

/// Most lands the legend lists beside each other; the others go behind one entry.
pub const LEGEND_SLOTS: usize = 8;
/// Most lands the wiki is divided into.
const MAX_LANDS: usize = 14;
/// A wiki with fewer pages than this is one land.
const MIN_DIVIDED: usize = 12;
/// The fewest pages a folder needs for a land of its own.
const MIN_PAGES: usize = 4;
/// A land with at most this many pages is never divided by its links.
const LINK_PAGES: usize = 40;
const MAX_COMMUNITIES: usize = 4;
const MIN_COMMUNITY: usize = 8;
const PROPAGATION_ROUNDS: usize = 10;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Land {
    /// Stable text: a top folder, or `wiki/<folder>` (`wiki//<page>` for a community) for a land
    /// of the wiki. No top folder holds a `/`, so the two never meet.
    pub key: SharedString,
    /// What the map and the legend show.
    pub name: SharedString,
}

/// The lands of one vault.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Lands {
    /// The known folders in vault order, the other folders by name, then the wiki's by key.
    pub list: Vec<Land>,
    /// Per note, its land in `list`.
    of: Vec<u32>,
    /// Per land of `list`, how many notes of the vault it holds.
    counts: Vec<usize>,
}

/// Splits legend entries holding `counts` notes into the ones listed, at most `slots` of the
/// largest, and the others. Both keep their order.
pub fn legend_split(counts: &[usize], slots: usize) -> (Vec<usize>, Vec<usize>) {
    let mut listed: Vec<usize> = (0..counts.len()).collect();
    if listed.len() <= slots {
        return (listed, Vec::new());
    }
    listed.sort_by_key(|&entry| (Reverse(counts[entry]), entry));
    let mut others = listed.split_off(slots);
    listed.sort_unstable();
    others.sort_unstable();
    (listed, others)
}

/// A path as text to read: `dot_github` is `.github`, `my-app/src` is `My app / src`.
fn readable(path: &str) -> String {
    let parts: Vec<String> = path
        .split('/')
        .filter(|part| !part.is_empty())
        .map(|part| match part.strip_prefix("dot_") {
            Some(rest) => format!(".{rest}"),
            None => part.replace(['_', '-'], " ").trim().to_owned(),
        })
        .filter(|part| !part.is_empty())
        .collect();
    if parts.is_empty() {
        path.to_owned()
    } else {
        capitalize(&parts.join(" / "))
    }
}

/// The name shown for the top folder `folder`.
fn folder_name(folder: &str) -> String {
    let known = match folder {
        "modules" => t("lands.modules", "Modules"),
        "files" => t("lands.files", "Files"),
        "commands" => t("lands.commands", "Commands"),
        "settings" => t("lands.settings", "Settings"),
        "screens" => t("lands.screens", "Screens"),
        "programs" => t("lands.programs", "Programs"),
        "agents" => t("lands.agents", "Agents"),
        "concepts" => t("lands.concepts", "Concepts"),
        "decisions" => t("lands.decisions", "Decisions"),
        "problems" => t("lands.problems", "Problems"),
        "sessions" => t("lands.sessions", "Sessions"),
        "bulletin" => t("lands.bulletin", "Bulletin"),
        "knowledge" => t("lands.knowledge", "Knowledge"),
        "open" => t("lands.open", "Open questions"),
        "log" => t("lands.log", "Log"),
        "user" => t("lands.user", "User"),
        "" | "other" => t("lands.other", "Other"),
        _ => return readable(folder),
    };
    known.to_owned()
}

/// Whether `key` is a land of the wiki.
pub fn is_wiki(key: &str) -> bool {
    key.strip_prefix(WIKI_FOLDER)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// Whether `path` is one of the pages directly under the wiki (`Home.md`, `All files.md`), which
/// list the others.
pub fn is_index_page(path: &str) -> bool {
    is_wiki(path) && path.matches('/').count() == 1
}

/// How many lands a wiki of `pages` pages should have.
fn wanted_lands(pages: usize) -> usize {
    if pages < MIN_DIVIDED {
        1
    } else {
        ((0.55 * (pages as f64).sqrt()).round() as usize).clamp(2, MAX_LANDS)
    }
}

impl Lands {
    /// The lands of the notes at `paths` (vault paths); `links` are pairs of indices into it.
    pub fn decide(paths: &[&str], links: &[(usize, usize)]) -> Self {
        let folders: BTreeSet<&str> = paths
            .iter()
            .filter(|path| !is_wiki(path))
            .map(|path| note_folder(path))
            .collect();
        let mut list: Vec<Land> = FOLDERS
            .iter()
            .copied()
            .filter(|folder| folders.contains(folder))
            .chain(folders.iter().copied().filter(|f| !FOLDERS.contains(f)))
            .map(|folder| Land {
                key: folder.to_owned().into(),
                name: folder_name(folder).into(),
            })
            .collect();
        // Two folders that read alike (`a-b`, `a_b`) keep the later one as written.
        let mut shown = BTreeSet::new();
        for land in &mut list {
            if !shown.insert(land.name.clone()) {
                land.name = land.key.clone();
            }
        }
        let slots: HashMap<String, u32> = (list.iter().zip(0..))
            .map(|(land, slot)| (land.key.to_string(), slot))
            .collect();
        let mut of: Vec<u32> = paths
            .iter()
            .map(|path| slots.get(note_folder(path)).copied().unwrap_or(0))
            .collect();

        let first = list.len();
        let wiki = divide_wiki(paths, links);
        let names = names(&list, &wiki);
        for ((land, name), slot) in wiki.iter().zip(names).zip(first..) {
            for &note in &land.notes {
                of[note] = slot as u32;
            }
            list.push(Land {
                key: land.key.clone().into(),
                name: name.into(),
            });
        }
        let mut counts = vec![0; list.len()];
        for &land in &of {
            if let Some(count) = counts.get_mut(land as usize) {
                *count += 1;
            }
        }
        Self { list, of, counts }
    }

    /// The land of note `note`, as an index into `list`.
    pub fn land_of(&self, note: usize) -> Option<usize> {
        self.of.get(note).map(|&land| land as usize)
    }

    /// The key of note `note`'s land.
    pub fn key_of(&self, note: usize) -> Option<&str> {
        Some(self.list.get(self.land_of(note)?)?.key.as_ref())
    }

    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.list.iter().map(|land| land.key.as_ref())
    }

    /// The name shown for the land `key`; a key with no land shows as it is.
    pub fn name(&self, key: &str) -> SharedString {
        self.list
            .iter()
            .find(|land| land.key.as_ref() == key)
            .map_or_else(|| key.to_owned().into(), |land| land.name.clone())
    }

    /// How many notes the land `key` holds, whatever the filter shows.
    pub fn count(&self, key: &str) -> usize {
        self.list
            .iter()
            .position(|land| land.key.as_ref() == key)
            .and_then(|land| self.counts.get(land).copied())
            .unwrap_or(0)
    }

    fn first_wiki(&self) -> usize {
        self.list.partition_point(|land| !is_wiki(&land.key))
    }

    /// The halo group of land `land`: its place in [`FOLDERS`], one group for every other
    /// folder, then one per wiki land.
    pub fn group(&self, land: usize) -> usize {
        match land.checked_sub(self.first_wiki()) {
            Some(wiki) => FOLDERS.len() + 1 + wiki,
            None => folder_group(&self.list[land].key),
        }
    }

    pub fn group_count(&self) -> usize {
        FOLDERS.len() + 1 + self.list.len() - self.first_wiki()
    }

    pub fn group_name(&self, group: usize) -> SharedString {
        if let Some(folder) = FOLDERS.get(group) {
            return folder_name(folder).into();
        }
        (group - FOLDERS.len())
            .checked_sub(1)
            .and_then(|wiki| self.list.get(self.first_wiki() + wiki))
            .map_or_else(|| folder_name("other").into(), |land| land.name.clone())
    }
}

/// A finished wiki land.
struct WikiLand {
    key: String,
    /// The path its name is taken from: a folder, or a page without its extension.
    named: String,
    /// Indices into the vault's notes.
    notes: Vec<usize>,
}

/// One folder of the project. Pages are places in the sorted list of wiki pages.
#[derive(Default)]
struct Dir<'a> {
    path: &'a str,
    children: BTreeMap<&'a str, usize>,
    files: Vec<usize>,
    /// Pages in it and below it.
    total: usize,
}

/// A land while the wiki is being divided.
struct Draft {
    dir: usize,
    /// The folder it is named after: `dir`, except for the root, which has no name.
    named: usize,
    /// The whole folder with `extra`, or only `extra` when its folders were divided off.
    whole: bool,
    extra: Vec<usize>,
    /// Cannot be divided by folders.
    solid: bool,
}

/// How a land's folder divides, once chains of single folders are walked through.
struct Parts {
    /// The folder the walk stopped at.
    at: usize,
    /// Folders with enough pages, the largest first.
    big: Vec<usize>,
    /// Every other page.
    own: Vec<usize>,
}

/// The source path of the wiki page at `path`, if it is one.
fn source_of(path: &str) -> Option<&str> {
    let page = path
        .strip_prefix(WIKI_FOLDER)?
        .strip_prefix('/')?
        .strip_prefix("files/")?;
    Some(page.strip_suffix(".md").unwrap_or(page))
}

fn folder_tree<'a>(pages: &[(&'a str, usize)]) -> Vec<Dir<'a>> {
    let mut dirs = vec![Dir::default()];
    for (page, &(source, _)) in pages.iter().enumerate() {
        let mut at = 0;
        dirs[0].total += 1;
        for (end, _) in source.match_indices('/') {
            let path = &source[..end];
            let next = dirs.len();
            let child = *dirs[at].children.entry(path).or_insert(next);
            if child == next {
                dirs.push(Dir {
                    path,
                    ..Dir::default()
                });
            }
            at = child;
            dirs[at].total += 1;
        }
        dirs[at].files.push(page);
    }
    dirs
}

/// Every page in `dir` and below it.
fn pages_below(dirs: &[Dir], dir: usize, into: &mut Vec<usize>) {
    into.extend(&dirs[dir].files);
    for &child in dirs[dir].children.values() {
        pages_below(dirs, child, into);
    }
}

impl Draft {
    fn new(dir: usize) -> Self {
        Self {
            dir,
            named: dir,
            whole: true,
            extra: Vec::new(),
            solid: false,
        }
    }

    fn count(&self, dirs: &[Dir]) -> usize {
        self.extra.len() + if self.whole { dirs[self.dir].total } else { 0 }
    }

    fn pages(&self, dirs: &[Dir]) -> Vec<usize> {
        let mut pages = self.extra.clone();
        if self.whole {
            pages_below(dirs, self.dir, &mut pages);
        }
        pages.sort_unstable();
        pages
    }

    fn parts(&self, dirs: &[Dir]) -> Parts {
        let mut at = self.dir;
        let mut own = self.extra.clone();
        loop {
            let dir = &dirs[at];
            own.extend(&dir.files);
            // A folder in a chain: no page to leave behind.
            if own.is_empty()
                && dir.children.len() == 1
                && let Some(&only) = dir.children.values().next()
            {
                at = only;
                continue;
            }
            let (mut big, small): (Vec<usize>, Vec<usize>) = dir
                .children
                .values()
                .partition(|&&child| dirs[child].total >= MIN_PAGES);
            for child in small {
                pages_below(dirs, child, &mut own);
            }
            // One folder and too few pages beside it would give one land: walk on, with them.
            if let [only] = big[..]
                && own.len() < MIN_PAGES
            {
                at = only;
                continue;
            }
            big.sort_by_key(|&child| (Reverse(dirs[child].total), dirs[child].path));
            return Parts { at, big, own };
        }
    }

    /// The lands this one divides into by its folders, at most `room` (2 or more).
    fn split(&self, dirs: &[Dir], room: usize) -> Option<Vec<Draft>> {
        if !self.whole {
            return None;
        }
        let Parts {
            at,
            mut big,
            mut own,
        } = self.parts(dirs);
        if big.is_empty() {
            return None;
        }
        if big.len() + usize::from(own.len() >= MIN_PAGES) > room {
            for child in big.split_off(room - 1) {
                pages_below(dirs, child, &mut own);
            }
        }
        let mut lands: Vec<Draft> = big.into_iter().map(Draft::new).collect();
        if own.len() < MIN_PAGES {
            lands[0].extra = own;
        } else {
            lands.push(Draft {
                dir: self.dir,
                named: if self.dir == 0 { at } else { self.dir },
                whole: false,
                extra: own,
                solid: true,
            });
        }
        Some(lands)
    }
}

/// Divides the wiki's pages into lands, sorted by key.
fn divide_wiki(paths: &[&str], links: &[(usize, usize)]) -> Vec<WikiLand> {
    let mut pages: Vec<(&str, usize)> = Vec::new();
    let mut index_pages = Vec::new();
    for (note, path) in paths.iter().enumerate() {
        match source_of(path) {
            Some(source) => pages.push((source, note)),
            None if is_wiki(path) => index_pages.push(note),
            None => {}
        }
    }
    if pages.is_empty() && index_pages.is_empty() {
        return Vec::new();
    }
    pages.sort_unstable();
    let dirs = folder_tree(&pages);
    let wanted = wanted_lands(pages.len());

    let mut drafts = vec![Draft::new(0)];
    while drafts.len() < wanted {
        let largest = (0..drafts.len())
            .filter(|&i| !drafts[i].solid)
            .min_by_key(|&i| (Reverse(drafts[i].count(&dirs)), dirs[drafts[i].dir].path));
        let Some(largest) = largest else {
            break;
        };
        match drafts[largest].split(&dirs, MAX_LANDS + 1 - drafts.len()) {
            Some(parts) => {
                drafts.swap_remove(largest);
                drafts.extend(parts);
            }
            None => drafts[largest].solid = true,
        }
    }
    if let [root] = &mut drafts[..] {
        root.named = root.parts(&dirs).at;
    }

    // Large lands without folders to divide by, the largest first.
    drafts.sort_by_key(|draft| (Reverse(draft.count(&dirs)), dirs[draft.dir].path));
    let page_links = page_links(&pages, paths.len(), links);
    let mut count = drafts.len();
    let mut lands = Vec::new();
    for draft in &drafts {
        let members = draft.pages(&dirs);
        let large = members.len() > LINK_PAGES && members.len() * wanted > 2 * pages.len();
        let room = MAX_LANDS + 1 - count;
        if large && room >= 2 && draft.split(&dirs, MAX_LANDS).is_none() {
            let parts = communities(&members, &page_links, pages.len(), room);
            if let Some(parts) = parts {
                count += parts.len() - 1;
                for (hub, members) in parts {
                    let source = pages[hub].0;
                    lands.push(WikiLand {
                        key: format!("{WIKI_FOLDER}//{source}"),
                        named: without_extension(source),
                        notes: members.iter().map(|&page| pages[page].1).collect(),
                    });
                }
                continue;
            }
        }
        lands.push(WikiLand {
            key: format!("{WIKI_FOLDER}/{}", dirs[draft.dir].path),
            named: dirs[draft.named].path.to_owned(),
            notes: members.iter().map(|&page| pages[page].1).collect(),
        });
    }
    lands.sort_by(|a, b| a.key.cmp(&b.key));
    let largest = (0..lands.len()).min_by_key(|&i| (Reverse(lands[i].notes.len()), i));
    if let Some(largest) = largest {
        lands[largest].notes.extend(index_pages);
    }
    lands
}

/// The links between wiki pages, by place in `pages`, once per pair whatever its direction.
fn page_links(
    pages: &[(&str, usize)],
    notes: usize,
    links: &[(usize, usize)],
) -> Vec<(usize, usize)> {
    let mut page_of = vec![usize::MAX; notes];
    for (page, &(_, note)) in pages.iter().enumerate() {
        page_of[note] = page;
    }
    let mut found: Vec<(usize, usize)> = links
        .iter()
        .filter_map(|&(from, to)| {
            let (a, b) = (*page_of.get(from)?, *page_of.get(to)?);
            (a != usize::MAX && b != usize::MAX && a != b).then(|| (a.min(b), a.max(b)))
        })
        .collect();
    found.sort_unstable();
    found.dedup();
    found
}

/// The communities the links divide `members` (sorted pages) into, at most `room`, each with its
/// most linked page. `None` when the links give fewer than two of a useful size.
fn communities(
    members: &[usize],
    page_links: &[(usize, usize)],
    pages: usize,
    room: usize,
) -> Option<Vec<(usize, Vec<usize>)>> {
    let mut local = vec![usize::MAX; pages];
    for (index, &page) in members.iter().enumerate() {
        local[page] = index;
    }
    let links: Vec<(usize, usize)> = page_links
        .iter()
        .map(|&(a, b)| (local[a], local[b]))
        .filter(|&(a, b)| a != usize::MAX && b != usize::MAX)
        .collect();
    let labels = label_propagate(members.len(), &links, PROPAGATION_ROUNDS);
    let mut sizes: BTreeMap<usize, usize> = BTreeMap::new();
    for &label in &labels {
        *sizes.entry(label).or_default() += 1;
    }
    let mut kept: Vec<(usize, usize)> = sizes
        .into_iter()
        .filter(|&(_, size)| size >= MIN_COMMUNITY)
        .collect();
    kept.sort_by_key(|&(label, size)| (Reverse(size), label));
    kept.truncate(MAX_COMMUNITIES.min(room));
    if kept.len() < 2 {
        return None;
    }
    let slot: HashMap<usize, usize> = (kept.iter().zip(0..))
        .map(|(&(label, _), slot)| (label, slot))
        .collect();
    // The other communities' links to the kept ones.
    let mut pulls: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut degree = vec![0usize; members.len()];
    for &(a, b) in &links {
        degree[a] += 1;
        degree[b] += 1;
        for (from, to) in [(labels[a], labels[b]), (labels[b], labels[a])] {
            if !slot.contains_key(&from)
                && let Some(&to) = slot.get(&to)
            {
                pulls.entry(from).or_insert_with(|| vec![0; kept.len()])[to] += 1;
            }
        }
    }
    let mut parts = vec![Vec::new(); kept.len()];
    for (index, label) in labels.iter().enumerate() {
        let part = slot.get(label).copied().unwrap_or_else(|| {
            pulls.get(label).map_or(0, |links| {
                (0..links.len())
                    .min_by_key(|&part| (Reverse(links[part]), part))
                    .unwrap_or(0)
            })
        });
        parts[part].push(index);
    }
    Some(
        parts
            .into_iter()
            .map(|part| {
                // Pages are sorted by path, so a tie goes to the first by name.
                let hub = (part.iter().copied())
                    .min_by_key(|&index| (Reverse(degree[index]), index))
                    .unwrap_or(0);
                let part = part.into_iter().map(|index| members[index]).collect();
                (members[hub], part)
            })
            .collect(),
    )
}

/// `source` with the extension of its file name left out.
fn without_extension(source: &str) -> String {
    let path = Path::new(source);
    match path.file_stem().and_then(|stem| stem.to_str()) {
        Some(stem) => match source.rsplit_once('/') {
            Some((folder, _)) => format!("{folder}/{stem}"),
            None => stem.to_owned(),
        },
        None => source.to_owned(),
    }
}

/// The name of each wiki land: the shortest tail of its path no other land shows.
fn names(others: &[Land], wiki: &[WikiLand]) -> Vec<String> {
    let segments: Vec<Vec<&str>> = wiki
        .iter()
        .map(|land| land.named.split('/').filter(|s| !s.is_empty()).collect())
        .collect();
    // How many segments each name takes; past the whole path, the longer forms of `name`.
    let mut taken: Vec<usize> = segments.iter().map(|path| path.len().min(1)).collect();
    let name = |land: usize, taken: usize| -> String {
        let path = &segments[land];
        match taken.checked_sub(path.len()) {
            Some(0) if path.is_empty() => readable(WIKI_FOLDER),
            None | Some(0) => readable(&path[path.len() - taken..].join("/")),
            Some(1) if path.is_empty() => readable(&format!("{WIKI_FOLDER}/files")),
            Some(1) => readable(&format!("{WIKI_FOLDER}/{}", path.join("/"))),
            Some(_) => wiki[land].key.clone(),
        }
    };
    loop {
        let shown: Vec<String> = (0..wiki.len()).map(|i| name(i, taken[i])).collect();
        let mut same: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
        for (land, name) in shown.iter().enumerate() {
            same.entry(name).or_default().push(land);
        }
        let mut changed = false;
        for (name, lands) in same {
            if lands.len() == 1 && !others.iter().any(|other| other.name.as_ref() == name) {
                continue;
            }
            // A land already at its whole path keeps it while another can still say more.
            let shorter = |&land: &usize| taken[land] < segments[land].len();
            let mut longer: Vec<usize> = lands.iter().copied().filter(shorter).collect();
            if longer.is_empty() {
                longer = lands
                    .into_iter()
                    .filter(|&land| taken[land] < segments[land].len() + 2)
                    .collect();
            }
            for land in longer {
                taken[land] += 1;
                changed = true;
            }
        }
        if !changed {
            return shown;
        }
    }
}

#[cfg(test)]
mod tests {
    use roomia_core::vault::{note::Note, stale::Staleness};

    use super::*;
    use crate::state::{
        graph_filter::GraphFilter, graph_prepare::PreparedGraph, memory::MemoryNote,
    };

    /// `count` pages of files in the source folder `folder`.
    fn files(folder: &str, count: usize) -> Vec<String> {
        (0..count)
            .map(|i| format!("wiki/files/{folder}/f{i:03}.rs.md"))
            .collect()
    }

    fn decide(paths: &[String], links: &[(usize, usize)]) -> Lands {
        let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
        let lands = Lands::decide(&paths, links);
        assert_eq!(lands.of.len(), paths.len());
        let names: BTreeSet<&str> = lands.list.iter().map(|land| land.name.as_ref()).collect();
        assert_eq!(names.len(), lands.list.len(), "two lands share a name");
        lands
    }

    /// Notes per land, by the land's name.
    fn sizes(lands: &Lands) -> BTreeMap<String, usize> {
        let mut sizes = BTreeMap::new();
        for &land in &lands.of {
            *sizes
                .entry(lands.list[land as usize].name.to_string())
                .or_default() += 1;
        }
        assert_eq!(sizes.len(), lands.list.len(), "a land without notes");
        sizes
    }

    fn expect(lands: &Lands, want: &[(&str, usize)]) {
        let want: BTreeMap<String, usize> = want
            .iter()
            .map(|&(name, notes)| (name.to_owned(), notes))
            .collect();
        assert_eq!(sizes(lands), want);
    }

    fn workspace() -> Vec<String> {
        [
            files("crates/core/src", 100),
            files("crates/core/src/vault", 120),
            files("crates/core/src/jobs", 100),
            files("crates/core/src/view", 80),
            files("crates/cli/src", 30),
            files("crates/app/src/state", 30),
            files("crates/app/src/views", 30),
            files("Docs", 10),
            vec![
                "wiki/files/Cargo.toml.md".into(),
                "wiki/files/README.md.md".into(),
                "wiki/files/build.rs.md".into(),
                "wiki/Home.md".into(),
                "wiki/All files.md".into(),
            ],
        ]
        .concat()
    }

    #[test]
    fn a_workspace_divides_its_very_large_crate_and_keeps_the_small_ones() {
        let lands = decide(&workspace(), &[]);
        // The three root files travel with the largest folder; the index pages join the
        // largest land.
        expect(
            &lands,
            &[
                ("Core", 103),
                ("Vault", 122),
                ("Jobs", 100),
                ("View", 80),
                ("Cli", 30),
                ("State", 30),
                ("Views", 30),
                ("Docs", 10),
            ],
        );
        assert!(lands.keys().any(|key| key == "wiki/crates/core/src/vault"));
    }

    #[test]
    fn a_flat_project_divides_by_its_links_or_not_at_all() {
        let paths = files("src", 300);
        let lands = decide(&paths, &[]);
        expect(&lands, &[("Src", 300)]);

        // Three stars of 90 files; the last 30 files have no links and join the largest.
        let links: Vec<(usize, usize)> = (0..270)
            .filter(|i| i % 90 != 0)
            .map(|i| (i, i / 90 * 90))
            .collect();
        let lands = decide(&paths, &links);
        expect(&lands, &[("F000", 120), ("F090", 90), ("F180", 90)]);
        assert_eq!(lands.key_of(0), Some("wiki//src/f000.rs"));
    }

    #[test]
    fn a_small_project_is_one_land() {
        let mut paths = files("src", 6);
        paths.push("wiki/files/a.txt.md".into());
        paths.push("wiki/files/docs/b.txt.md".into());
        paths.push("wiki/Home.md".into());
        let lands = decide(&paths, &[(0, 1)]);
        assert_eq!(lands.list.len(), 1);
        assert_eq!(lands.key_of(0), Some("wiki/"));
        // The index pages alone are a land too.
        assert_eq!(decide(&["wiki/Home.md".into()], &[]).list.len(), 1);
        assert!(decide(&[], &[]).list.is_empty());
    }

    #[test]
    fn a_chain_of_single_folders_is_walked_through() {
        expect(&decide(&files("a/b/c/d/e", 30), &[]), &[("E", 30)]);
        let paths = [files("a/b/c/d/e/x", 20), files("a/b/c/d/e/y", 20)].concat();
        let lands = decide(&paths, &[]);
        expect(&lands, &[("X", 20), ("Y", 20)]);
        assert_eq!(lands.key_of(0), Some("wiki/a/b/c/d/e/x"));
    }

    #[test]
    fn a_monorepo_of_many_packages_keeps_to_the_most_lands() {
        let paths: Vec<String> = (0..40)
            .flat_map(|package| files(&format!("packages/p{package:02}/src"), 6))
            .collect();
        let lands = decide(&paths, &[]);
        assert_eq!(lands.list.len(), MAX_LANDS);
        let sizes = sizes(&lands);
        assert_eq!(sizes["P00"], 6);
        assert_eq!(sizes["Packages"], 27 * 6);
    }

    #[test]
    fn names_say_more_only_when_they_must() {
        let paths = [
            files("a/src", 20),
            files("a/doc", 20),
            files("b/src", 20),
            files("b/lib", 20),
            files("files", 20),
            vec!["files/note.md".into()],
        ]
        .concat();
        let lands = decide(&paths, &[]);
        let names: BTreeSet<&str> = lands.list.iter().map(|land| land.name.as_ref()).collect();
        assert_eq!(
            names,
            BTreeSet::from(["Files", "A / src", "Doc", "B / src", "Lib", "Wiki / files"])
        );
    }

    #[test]
    fn labels_read_as_text() {
        for (path, label) in [
            ("dot_github", ".github"),
            ("fuzz", "Fuzz"),
            ("my-app/src_new", "My app / src new"),
            ("app/dot_config", "App / .config"),
            ("_", "_"),
        ] {
            assert_eq!(readable(path), label);
        }
        assert_eq!(folder_name("decisions"), "Decisions");
        assert_eq!(folder_name("my_notes"), "My notes");
        let lands = decide(&["a-b/x.md".into(), "a_b/y.md".into()], &[]);
        let names: Vec<&str> = lands.list.iter().map(|land| land.name.as_ref()).collect();
        assert_eq!(names, ["A b", "a_b"]);
    }

    #[test]
    fn counts_cover_every_note_of_the_vault() {
        let mut paths = workspace();
        paths.extend(["decisions/a.md", "decisions/b.md", "zeta/c.md"].map(str::to_owned));
        let lands = decide(&paths, &[]);
        assert_eq!(lands.count("decisions"), 2);
        assert_eq!(lands.count("zeta"), 1);
        assert_eq!(lands.count("gone"), 0);
        let total: usize = lands.keys().map(|key| lands.count(key)).sum();
        assert_eq!(total, paths.len());
    }

    #[test]
    fn the_legend_lists_the_largest_groups_and_keeps_the_others_reachable() {
        assert_eq!(legend_split(&[1, 2], 2), (vec![0, 1], vec![]));
        assert_eq!(legend_split(&[], 2), (vec![], vec![]));
        // A tie goes to the earlier group; both parts keep their order.
        assert_eq!(
            legend_split(&[1, 9, 3, 9, 3], 3),
            (vec![1, 2, 3], vec![0, 4])
        );
    }

    #[test]
    fn the_order_of_the_notes_changes_nothing() {
        let mut paths = workspace();
        paths.extend(["decisions/a.md", "Start.md", "zeta/b.md"].map(str::to_owned));
        // Stars inside the largest folder, so its links divide it.
        let links: Vec<(usize, usize)> = (100..220)
            .filter(|i| (i - 100) % 40 != 0)
            .map(|i| (i, 100 + (i - 100) / 40 * 40))
            .collect();
        let lands = decide(&paths, &links);
        assert!(lands.keys().any(|key| key.starts_with("wiki//")));

        let n = paths.len();
        // 7 and n share no factor, so this visits every note once.
        assert_ne!(n % 7, 0);
        let order: Vec<usize> = (0..n).map(|i| i * 7 % n).collect();
        let mut place = vec![0; n];
        for (at, &note) in order.iter().enumerate() {
            place[note] = at;
        }
        let shuffled: Vec<String> = order.iter().map(|&note| paths[note].clone()).collect();
        let moved: Vec<(usize, usize)> = links
            .iter()
            .rev()
            .map(|&(a, b)| (place[b], place[a]))
            .collect();
        let again = decide(&shuffled, &moved);
        assert_eq!(again.list, lands.list);
        for (note, &at) in place.iter().enumerate() {
            assert_eq!(again.key_of(at), lands.key_of(note), "{}", paths[note]);
        }
    }

    #[test]
    fn a_few_new_pages_leave_most_pages_in_their_land() {
        let folders = [
            ("a", 20),
            ("a/x", 40),
            ("a/y", 30),
            ("b", 10),
            ("b/x", 35),
            ("b/y", 25),
            ("c", 50),
            ("d", 40),
            ("e", 30),
            ("f", 20),
        ];
        let paths: Vec<String> = folders
            .iter()
            .flat_map(|&(folder, count)| files(folder, count))
            .collect();
        assert_eq!(paths.len(), 300);
        let before = decide(&paths, &[]);
        assert!(before.list.len() > 5);
        for (folder, _) in folders {
            let mut grown = paths.clone();
            grown.extend((0..10).map(|i| format!("wiki/files/{folder}/new{i}.rs.md")));
            let after = decide(&grown, &[]);
            let kept = (0..paths.len())
                .filter(|&note| before.key_of(note) == after.key_of(note))
                .count();
            assert!(kept * 10 >= paths.len() * 8, "{folder}: {kept} of 300");
        }
    }

    fn vault() -> Vec<MemoryNote> {
        let mut paths = [files("one/src", 20), files("two/src", 20), files("docs", 8)].concat();
        paths.extend(["wiki/Home.md", "decisions/a.md", "files/b.md", "zeta/c.md"].map(Into::into));
        paths
            .into_iter()
            .map(|path| MemoryNote {
                path,
                note: Note::parse("---\nsummary: a note\n---\n"),
                state: Staleness::Fresh,
            })
            .collect()
    }

    #[test]
    fn a_prepared_graph_has_a_region_per_land_and_hiding_one_hides_only_its_notes() {
        let notes = vault();
        let graph = PreparedGraph::build(&notes, &[], (0..notes.len()).collect(), 7);
        let lands = &graph.lands;
        let map = graph.input.map.as_ref().expect("a map");
        assert_eq!(map.regions.len(), lands.list.len());
        assert_eq!(graph.folders, lands.keys().collect::<Vec<_>>());
        for note in 0..notes.len() {
            let region = &map.regions[graph.input.regions[note] as usize];
            assert_eq!(Some(region.name.as_str()), lands.key_of(note));
            assert_eq!(region.label, lands.name(&region.name).as_ref());
            assert_eq!(graph.info[note].folder.as_ref(), region.name);
            assert_eq!(
                lands.group_name(graph.groups[note]).as_ref(),
                if region.name == "zeta" {
                    "Other"
                } else {
                    &region.label
                }
            );
        }
        let now = chrono::Utc::now();
        for hidden in lands.keys() {
            let mut filter = GraphFilter::default();
            filter.toggle_land(hidden, lands);
            for (note, visible) in filter.visible_mask(&notes, lands, now).iter().enumerate() {
                assert_eq!(*visible, lands.key_of(note) != Some(hidden), "{hidden}");
            }
        }
    }

    #[test]
    fn an_old_wiki_entry_hides_every_wiki_land_until_one_is_shown() {
        let notes = vault();
        let paths: Vec<&str> = notes.iter().map(|note| note.path.as_str()).collect();
        let lands = Lands::decide(&paths, &[]);
        let now = chrono::Utc::now();
        let mut filter = GraphFilter::default();
        // A key with no land hides nothing.
        filter.hidden_folders.insert("wiki/gone".into());
        assert!(filter.visible_mask(&notes, &lands, now).iter().all(|v| *v));
        filter.hidden_folders.insert("wiki".into());
        for (note, visible) in filter.visible_mask(&notes, &lands, now).iter().enumerate() {
            assert_eq!(*visible, !is_wiki(paths[note]));
        }
        let shown = lands.key_of(0).unwrap();
        filter.toggle_land(shown, &lands);
        for (note, visible) in filter.visible_mask(&notes, &lands, now).iter().enumerate() {
            let own = lands.key_of(note) == Some(shown);
            assert_eq!(*visible, own || !is_wiki(paths[note]));
        }
    }
}
