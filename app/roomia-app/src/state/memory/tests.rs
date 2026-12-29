use super::*;

use crate::state::graph_prepare::CardLimits;

use roomia_core::vault::note::Note;

pub(super) fn note(path: &str, body: &str, front: &str) -> MemoryNote {
    MemoryNote {
        path: path.into(),
        note: Note::parse(&format!("---\n{front}\n---\n{body}")),
        state: Staleness::Fresh,
    }
}

/// `n` notes spread over the folders, each linking to a few earlier ones. Built in memory
/// for tests and timings; nothing is written to a vault.
pub(crate) fn synthetic_notes(n: usize, seed: u64) -> Vec<MemoryNote> {
    synthetic_notes_named(n, seed, |index| format!("n-{index}"))
}

/// Like [`synthetic_notes`], with names as long and varied as real ones ("Graph labels
/// fade 412"), for timing text.
pub(crate) fn synthetic_notes_worded(n: usize, seed: u64) -> Vec<MemoryNote> {
    const WORDS: [&str; 24] = [
        "Graph",
        "labels",
        "fade",
        "Memory",
        "tab",
        "vault",
        "crash",
        "report",
        "Leader",
        "keeps",
        "going",
        "plan",
        "sidebar",
        "preview",
        "quota",
        "refresh",
        "Job",
        "merge",
        "approvals",
        "terminal",
        "Zoom",
        "physics",
        "sleep",
        "budget",
    ];
    synthetic_notes_named(n, seed, |index| {
        let mut words = Vec::new();
        let mut rest = index.wrapping_mul(2_654_435_761);
        for _ in 0..3 + index % 3 {
            words.push(WORDS[rest % WORDS.len()]);
            rest /= WORDS.len();
            rest += index;
        }
        format!("{} {index}", words.join(" "))
    })
}

pub(super) fn synthetic_notes_named(
    n: usize,
    seed: u64,
    name: impl Fn(usize) -> String,
) -> Vec<MemoryNote> {
    let mut state = seed;
    let mut next = move |below: usize| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((state >> 33) as usize) % below.max(1)
    };
    let path = |index: usize| format!("{}/{}", FOLDERS[index % 4], name(index));
    (0..n)
        .map(|index| {
            let links: Vec<String> = if index == 0 {
                Vec::new()
            } else {
                (0..1 + next(3))
                    .map(|_| format!("[[{}]]", path(next(index))))
                    .collect()
            };
            let writer = ["one", "two", "three", "roomia"][next(4)];
            note(
                &format!("{}.md", path(index)),
                &links.join(" "),
                &format!("writer: {writer}"),
            )
        })
        .collect()
}

/// The folders of a realistic vault and each one's share of the notes, in percent.
/// `other` is the vault root's loose notes.
pub(crate) const REALISTIC_MIX: [(&str, u32); 9] = [
    ("files", 45),
    ("concepts", 15),
    ("sessions", 12),
    ("decisions", 8),
    ("open", 6),
    ("rules", 5),
    ("traps", 4),
    ("bulletin", 3),
    ("other", 2),
];

/// The folder (an index into [`REALISTIC_MIX`]) of each of `n` notes of a realistic
/// vault: the [`REALISTIC_MIX`] shares by largest remainder, then a seeded shuffle.
/// Deterministic in `seed`.
pub(crate) fn realistic_folders(n: usize, seed: u64) -> Vec<usize> {
    let mut state = seed;
    let mut next = move |below: usize| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((state >> 33) as usize) % below.max(1)
    };
    let total: usize = REALISTIC_MIX.iter().map(|&(_, share)| share as usize).sum();
    let mut counts: Vec<usize> = REALISTIC_MIX
        .iter()
        .map(|&(_, share)| n * share as usize / total)
        .collect();
    let mut rest = n - counts.iter().sum::<usize>();
    // The leftover notes go to the largest remainders, ties to the earlier folder.
    let mut by_remainder: Vec<usize> = (0..REALISTIC_MIX.len()).collect();
    by_remainder
        .sort_by_key(|&folder| std::cmp::Reverse(n * REALISTIC_MIX[folder].1 as usize % total));
    for &folder in &by_remainder {
        if rest == 0 {
            break;
        }
        counts[folder] += 1;
        rest -= 1;
    }
    let mut folders = Vec::with_capacity(n);
    for (folder, &count) in counts.iter().enumerate() {
        folders.extend(std::iter::repeat_n(folder, count));
    }
    for index in (1..n).rev() {
        folders.swap(index, next(index + 1));
    }
    folders
}

/// `n` notes of a vault shaped like a real one: the [`REALISTIC_MIX`] folder skew, a few
/// hub notes most links point at, mostly one to four links per note (mostly inside the
/// note's own folder, more outward for sessions), and an `index.md` entry page up front.
/// Deterministic in `seed`; built in memory for tests and timings.
pub(crate) fn realistic_vault(n: usize, seed: u64) -> Vec<MemoryNote> {
    if n == 0 {
        return Vec::new();
    }
    let mut state = seed ^ 0x5eed_5eed;
    let mut next = move |below: usize| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((state >> 33) as usize) % below.max(1)
    };
    const SLUGS: [&str; 12] = [
        "graph", "vault", "merge", "quota", "leader", "note", "plan", "job", "theme", "room",
        "card", "index",
    ];
    // Note 0 is the entry page; the rest take the folder mix.
    let folders = realistic_folders(n - 1, seed);
    let mut by_folder: Vec<Vec<usize>> = vec![Vec::new(); REALISTIC_MIX.len()];
    let mut paths: Vec<String> = Vec::with_capacity(n);
    paths.push("index.md".to_owned());
    for (slot, &folder) in folders.iter().enumerate() {
        let index = slot + 1;
        by_folder[folder].push(index);
        let name = format!("{}-{slot}", SLUGS[next(SLUGS.len())]);
        paths.push(match REALISTIC_MIX[folder].0 {
            "other" => format!("{name}.md"),
            folder => format!("{folder}/{name}.md"),
        });
    }
    // A few hubs spread through the vault; most links point at them.
    let hub_count = ((n - 1) / 400).clamp(4, 16).min(n - 1);
    let hubs: Vec<usize> = (0..hub_count)
        .map(|hub| 1 + hub * (n - 1) / hub_count)
        .collect();
    // The entry page links across the vault; the graph leaves its edges out.
    let entry_links = if n > 1 { (n / 200).clamp(8, 40) } else { 0 };
    let entry_targets: Vec<usize> = (0..entry_links)
        .map(|k| 1 + k * (n - 1) / entry_links)
        .collect();
    (0..n)
        .map(|index| {
            let path = paths[index].clone();
            let mut front = String::new();
            let targets: Vec<usize> = if index == 0 {
                front.push_str("type: index\n");
                entry_targets.clone()
            } else {
                let folder = folders[index - 1];
                let name = REALISTIC_MIX[folder].0;
                let kind = match name {
                    "files" => "file",
                    "concepts" => "concept",
                    "decisions" => "decision",
                    "rules" => "rule",
                    "traps" => "trap",
                    "sessions" => "session",
                    "bulletin" => "log",
                    "open" => "problem",
                    _ => "",
                };
                if !kind.is_empty() {
                    front.push_str(&format!("type: {kind}\n"));
                }
                let created = if name == "sessions" {
                    format!("2026-12-{:02}", 1 + index % 8)
                } else {
                    format!("2025-{:02}-{:02}", 1 + index % 12, 1 + index * 7 % 28)
                };
                front.push_str(&format!(
                    "summary: {name} note {index}\ncreated: {created}\n"
                ));
                if index % 53 == 0 {
                    front.push_str("tags: [rebuild]\n");
                }
                // Most notes link one to four others; sessions point outward more.
                let count = if next(100) < 10 { 0 } else { 1 + next(4) };
                let (intra, hub) = if name == "sessions" {
                    (35, 80)
                } else {
                    (55, 85)
                };
                let mut picked: Vec<usize> = Vec::new();
                for _ in 0..count {
                    let roll = next(100);
                    let target = if roll < intra {
                        let list = &by_folder[folder];
                        list[next(list.len())]
                    } else if roll < hub {
                        hubs[next(hubs.len())]
                    } else {
                        1 + next(n - 1)
                    };
                    if target != index && !picked.contains(&target) {
                        picked.push(target);
                    }
                }
                picked
            };
            let links: Vec<String> = targets
                .iter()
                .map(|&target| format!("[[{}]]", paths[target].trim_end_matches(".md")))
                .collect();
            note(&path, &links.join(" "), front.trim_end())
        })
        .collect()
}

/// Writes `realistic_vault(n, 11)` as markdown files under
/// `/var/tmp/roomia-bench-vaults/<n>/` (replacing what an earlier run left there) and prints
/// the path, so the vault can be opened in the app by hand.
pub(super) fn write_bench_vault(n: usize) {
    let root = std::path::Path::new("/var/tmp/roomia-bench-vaults").join(n.to_string());
    if root.exists() {
        std::fs::remove_dir_all(&root).unwrap();
    }
    for memory_note in realistic_vault(n, 11) {
        let file = root.join(&memory_note.path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, memory_note.note.render()).unwrap();
    }
    println!("bench vault, {n} notes: {}", root.display());
}

#[test]
#[ignore = "writes /var/tmp/roomia-bench-vaults/5000; run by hand with --ignored"]
pub(super) fn write_bench_vault_5k() {
    write_bench_vault(5_000);
}

#[test]
#[ignore = "writes /var/tmp/roomia-bench-vaults/25000; run by hand with --ignored"]
pub(super) fn write_bench_vault_25k() {
    write_bench_vault(25_000);
}

#[test]
#[ignore = "writes /var/tmp/roomia-bench-vaults/50000; run by hand with --ignored"]
pub(super) fn write_bench_vault_50k() {
    write_bench_vault(50_000);
}

#[test]
#[ignore = "writes /var/tmp/roomia-bench-vaults/100000; run by hand with --ignored"]
pub(super) fn write_bench_vault_100k() {
    write_bench_vault(100_000);
}

#[test]
pub(super) fn realistic_vault_has_skewed_folders_and_is_deterministic() {
    let vault = realistic_vault(5_000, 11);
    assert_eq!(vault, realistic_vault(5_000, 11));
    assert_eq!(vault.len(), 5_000);
    assert_eq!(vault[0].path, "index.md");
    let mut folders: HashMap<&str, usize> = HashMap::new();
    for note in &vault {
        *folders.entry(note_folder(&note.path)).or_default() += 1;
    }
    let share = |name: &str| folders.get(name).copied().unwrap_or(0) as f64 / 4_999.0;
    for (name, (low, high)) in [
        ("files", (0.42, 0.48)),
        ("concepts", (0.13, 0.17)),
        ("sessions", (0.10, 0.14)),
        ("decisions", (0.06, 0.10)),
        ("open", (0.04, 0.08)),
        ("rules", (0.03, 0.07)),
        ("traps", (0.02, 0.06)),
        ("bulletin", (0.01, 0.05)),
        ("other", (0.005, 0.035)),
    ] {
        let share = share(name);
        assert!(
            (low..=high).contains(&share),
            "{name}: {share:.3} of the vault"
        );
    }
    // The vault prepares cleanly, entry links stay out, and the hubs collect backlinks.
    let mut graph = GraphState::default();
    graph.set_notes(&vault, &[]);
    assert_eq!(graph.len(), 5_000);
    assert_eq!(graph.map().map(|map| map.regions.len()), Some(9));
    assert!(graph.entry[0]);
    assert!(
        graph.edges.iter().all(|&(from, to)| from != 0 && to != 0),
        "the entry page's links are not edges"
    );
    let linked = graph.degree.iter().filter(|&&degree| degree > 0).count();
    assert!(linked > 4_000, "most notes have links: {linked}");
    let hubs = graph.degree.iter().max().copied().unwrap_or(0);
    assert!(hubs > 50, "a hub collects backlinks, max degree {hubs}");
}

pub(super) fn snapshot(notes: Vec<MemoryNote>) -> Snapshot {
    Snapshot::new(PathBuf::from("/tmp/vault"), notes, false, Vec::new(), 0)
}

/// A vault with long bodies and every kind of link the graph resolves: by path, by stem,
/// by alias and by summary, plus entry pages, tags, statuses and dates.
pub(super) fn lite_vault(n: usize) -> Vec<MemoryNote> {
    let mut state = 0xfeed_u64;
    let mut next = move |below: usize| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((state >> 33) as usize) % below.max(1)
    };
    let folders = [
        "files",
        "concepts",
        "sessions",
        "decisions",
        "traps",
        "rules",
    ];
    let path = |i: usize| format!("{}/n-{i}", folders[i % folders.len()]);
    (0..n)
        .map(|i| {
            let mut front = format!("summary: Note number {i}\naliases: [alias-{i}]\n");
            match i % 7 {
                0 => front.push_str("status: done\n"),
                1 => front.push_str("tags: [Rebuild, x]\n"),
                2 => front.push_str(&format!("created: {}\n", chrono::Utc::now().date_naive())),
                3 => front.push_str("checked: 2020-01-01\ntype: decision\n"),
                _ => {}
            }
            if i % 50 == 5 {
                front.push_str("entry: true\n");
            }
            if i % 90 == 6 {
                front.push_str("type: index\n");
            }
            let mut body = if i % 11 == 0 {
                String::new()
            } else {
                format!("# Title {i}\n")
            };
            for _ in 0..if i == 0 { 0 } else { 1 + next(4) } {
                let target = next(i);
                body.push_str(&match next(4) {
                    0 => format!("[[{}]] ", path(target)),
                    1 => format!("[[n-{target}|shown]] "),
                    2 => format!("[[alias-{target}]] "),
                    _ => format!("[[Note number {target}]] "),
                });
            }
            body.push_str(&"lorem ipsum dolor sit amet ".repeat(80));
            let mut made = note(&format!("{}.md", path(i)), &body, &front);
            if i % 13 == 0 {
                made.state = Staleness::MaybeOutdated;
            }
            made
        })
        .collect()
}

/// Prints `rows` as a table under `title`: the first `left` columns left-aligned, the rest
/// right-aligned, each as wide as its widest cell. The benches use it so a run reads as one
/// table (profile by size) instead of a wall of lines.
pub(crate) fn print_table(title: &str, left: usize, header: &[&str], rows: &[Vec<String>]) {
    let mut widths: Vec<usize> = header.iter().map(|cell| cell.chars().count()).collect();
    for row in rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let line = |cells: &mut dyn Iterator<Item = &str>| {
        let mut out = String::new();
        for (column, (cell, width)) in cells.zip(&widths).enumerate() {
            if column > 0 {
                out.push_str("  ");
            }
            if column < left {
                out.push_str(&format!("{cell:<width$}"));
            } else {
                out.push_str(&format!("{cell:>width$}"));
            }
        }
        out
    };
    println!("\n== {title}");
    println!("{}", line(&mut header.iter().copied()));
    println!(
        "{}",
        "-".repeat(widths.iter().sum::<usize>() + 2 * widths.len().saturating_sub(1))
    );
    for row in rows {
        println!("{}", line(&mut row.iter().map(String::as_str)));
    }
}

pub(super) fn tab_with(n: usize) -> (MemoryTab, &'static Path) {
    let room = Path::new("/tmp/room-t45");
    let mut tab = MemoryTab::default();
    tab.show_room(room);
    assert!(tab.set_snapshot(room, Ok(snapshot(synthetic_notes(n, 3)))));
    tab.settle_graph();
    assert_eq!(tab.graph.len(), n);
    (tab, room)
}

/// A vault on disk, its full notes, and the snapshot the app keeps of it: stubs plus facts
/// with the content hash of each file (what `memory_read` builds from the index).
pub(super) fn stub_vault(dir: &Path, n: usize) -> (Vec<MemoryNote>, Snapshot) {
    let mut files: Vec<(String, String)> = (0..n)
        .map(|i| {
            let path = format!("knowledge/n{i:03}.md");
            let text = if i % 2 == 0 {
                format!(
                    "---\ntype: knowledge\nwriter: w{}\nsummary: Note {i}\n---\nLinks [[n{:03}]]. Secret{i}\n",
                    i % 3,
                    (i + 1) % n
                )
            } else {
                format!("# Heading {i}\n\nSee [[n{:03}]] and body word{i}.\n", (i + 2) % n)
            };
            (path, text)
        })
        .collect();
    files.sort();
    let mut full = Vec::new();
    let mut hashes = Vec::new();
    for (path, text) in &files {
        let at = dir.join(path);
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::fs::write(&at, text).unwrap();
        full.push(MemoryNote {
            path: path.clone(),
            note: Note::parse(text),
            state: Staleness::Fresh,
        });
        hashes.push(crate::state::vault_index::hash64(text.as_bytes()));
    }
    let mut stubbed =
        Snapshot::new(dir.to_owned(), full.clone(), false, Vec::new(), 0).into_stubs();
    stubbed.hashes = hashes;
    (full, stubbed)
}

pub(super) const CARD: CardLimits = CardLimits {
    point_limit: 4_000,
    point_edges: 12_000,
};
