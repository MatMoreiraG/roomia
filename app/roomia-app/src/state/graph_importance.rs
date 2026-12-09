//! How much each note matters in the graph: pure functions, no GPU. The score drives the node
//! size, draw order, cluster representative and label priority, so they cannot disagree.
//!
//! `score = ln(1 + backlinks) + type weight + lookup_weight·ln(1 + lookups) + fresh`, where
//! backlinks are incoming links only (a module listing files links out a lot, but is not
//! referenced). `fresh` only helps notes with few backlinks. Notes under a critical path sit
//! above everything else.

use std::collections::HashMap;

use chrono::NaiveDate;

use super::memory::{GraphFacts, is_session_path, note_folder};

#[derive(Clone, Debug, PartialEq)]
pub struct ImportanceParams {
    pub log_base_weight: f32,
    /// Decision, concept, rule, trap.
    pub weight_high: f32,
    /// Problem, agent.
    pub weight_mid: f32,
    /// Module, command, program, screen, setting (and unknown types).
    pub weight_low: f32,
    pub weight_file: f32,
    /// Session, log, bulletin.
    pub weight_chronicle: f32,
    /// Backlink weight for incoming links from `sessions/` or `log/` notes ("heat without node").
    pub session_backlink_weight: f32,
    /// Freshness stops counting from this many backlinks.
    pub fresh_until_backlinks: u32,
    pub fresh_weight: f32,
    pub fresh_half_life_days: f32,
    pub lookup_weight: f32,
}

impl Default for ImportanceParams {
    fn default() -> Self {
        Self {
            log_base_weight: 1.0,
            weight_high: 1.5,
            weight_mid: 1.0,
            weight_low: 0.6,
            weight_file: 0.3,
            weight_chronicle: 0.2,
            session_backlink_weight: 0.25,
            fresh_until_backlinks: 5,
            fresh_weight: 0.6,
            fresh_half_life_days: 14.0,
            lookup_weight: 0.5,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Importance {
    pub score: Vec<f32>,
    /// Per note, 0 is the most important; ties go to the lower index.
    pub rank: Vec<u32>,
}

impl Importance {
    pub fn score_of(&self, index: usize) -> f32 {
        self.score.get(index).copied().unwrap_or(0.0)
    }

    /// Rank of a note; unknown notes are the least important.
    pub fn rank_of(&self, index: usize) -> u32 {
        self.rank.get(index).copied().unwrap_or(u32::MAX)
    }
}

/// The weight of a note type, or of its folder when the note has no type.
fn type_weight(kind: Option<&str>, path: &str, p: &ImportanceParams) -> f32 {
    let name = kind.unwrap_or_else(|| note_folder(path));
    match name {
        "decision" | "decisions" | "concept" | "concepts" | "rule" | "trap" | "how" => {
            p.weight_high
        }
        "problem" | "problems" | "issue" | "agent" | "agents" => p.weight_mid,
        "file" | "files" => p.weight_file,
        "session" | "sessions" | "log" | "bulletin" => p.weight_chronicle,
        // module, command (old `tool`), program, screen, setting, and anything unknown.
        _ => p.weight_low,
    }
}

fn parse_date(text: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(text.get(..10)?, "%Y-%m-%d").ok()
}

/// Scores every note. `edges` are directed `(source, target)` pairs, once each.
pub fn importance(
    notes: &[impl GraphFacts],
    edges: &[(usize, usize)],
    critical: &[String],
    lookups: Option<&HashMap<String, u32>>,
    today: NaiveDate,
    p: &ImportanceParams,
) -> Importance {
    let entry = super::graph_entry::entry_flags(notes);
    let mut backlinks = vec![0.0f32; notes.len()];
    let mut raw_backlinks = vec![0u32; notes.len()];
    for &(from, to) in edges {
        // Links from entry pages are not references.
        if from != to
            && !entry.get(from).copied().unwrap_or(false)
            && let Some(weight_sum) = backlinks.get_mut(to)
        {
            let link_weight = notes.get(from).map_or(1.0, |src| {
                if is_session_path(src.path()) || matches!(src.note_type(), Some("session" | "log"))
                {
                    p.session_backlink_weight
                } else {
                    1.0
                }
            });
            *weight_sum += link_weight;
            raw_backlinks[to] += 1;
        }
    }
    let mut score: Vec<f32> = notes
        .iter()
        .enumerate()
        .map(|(index, note)| {
            let links = backlinks[index];
            let mut score = p.log_base_weight * (1.0 + links).ln()
                + type_weight(note.note_type(), note.path(), p);
            if let Some(&count) = lookups.and_then(|map| map.get(note.path())) {
                score += p.lookup_weight * (1.0 + count as f32).ln();
            }
            if raw_backlinks[index] < p.fresh_until_backlinks
                && let Some(date) = [note.created(), note.checked()]
                    .into_iter()
                    .flatten()
                    .filter_map(parse_date)
                    .max()
            {
                let age = (today - date).num_days().max(0) as f32;
                score += p.fresh_weight * 0.5f32.powf(age / p.fresh_half_life_days.max(0.01));
            }
            score
        })
        .collect();
    let is_critical = |path: &str| {
        critical
            .iter()
            .any(|prefix| !prefix.is_empty() && path.starts_with(prefix.as_str()))
    };
    let critical_notes: Vec<usize> = (0..notes.len())
        .filter(|&i| !entry[i] && is_critical(notes[i].path()))
        .collect();
    if !critical_notes.is_empty() {
        let top = (0..notes.len())
            .filter(|i| !critical_notes.contains(i))
            .map(|i| score[i])
            .fold(0.0f32, f32::max);
        for i in critical_notes {
            score[i] = top + 1.0 + (1.0 + backlinks[i]).ln();
        }
    }
    // Entry pages are the least important, whatever their type or date: minimum size, last rank.
    for (i, &is_entry) in entry.iter().enumerate() {
        if is_entry {
            score[i] = -1.0;
        }
    }
    let mut order: Vec<usize> = (0..notes.len()).collect();
    order.sort_by(|&a, &b| score[b].total_cmp(&score[a]).then(a.cmp(&b)));
    let mut rank = vec![0u32; notes.len()];
    for (place, index) in order.into_iter().enumerate() {
        rank[index] = place as u32;
    }
    Importance { score, rank }
}

/// Smallest and largest node radius in world units.
pub const WORLD_RADIUS: (f32, f32) = (4.0, 18.0);

/// A node's radius in world units: the one place that turns importance into size.
pub fn world_radius(score: f32) -> f32 {
    (4.0 + 2.4 * score).clamp(WORLD_RADIUS.0, WORLD_RADIUS.1)
}

#[cfg(test)]
mod tests {
    use super::super::memory::MemoryNote;
    use super::*;

    fn today() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 8).unwrap()
    }

    fn note(path: &str, front: &str) -> MemoryNote {
        use roomia_core::vault::{note::Note, stale::Staleness};
        MemoryNote {
            path: path.to_owned(),
            note: Note::parse(&format!("---\n{front}\n---\nbody")),
            state: Staleness::Unknown,
        }
    }

    /// Appends `n` session notes that link to `target`, returning those edges.
    fn with_backlinks(notes: &mut Vec<MemoryNote>, target: usize, n: usize) -> Vec<(usize, usize)> {
        (0..n)
            .map(|k| {
                let path = format!("sessions/s{}-{k}.md", notes.len());
                notes.push(note(&path, "type: session"));
                (notes.len() - 1, target)
            })
            .collect()
    }

    fn run(notes: &[MemoryNote], edges: &[(usize, usize)], critical: &[&str]) -> Importance {
        let critical: Vec<String> = critical.iter().map(|s| (*s).to_owned()).collect();
        importance(
            notes,
            edges,
            &critical,
            None,
            today(),
            &ImportanceParams::default(),
        )
    }

    #[test]
    fn a_decision_outweighs_a_file_with_no_backlinks() {
        let notes = vec![
            note("files/a.md", "type: file"),
            note("decisions/b.md", "type: decision"),
        ];
        let got = run(&notes, &[], &[]);
        assert!(got.score[1] > got.score[0]);
        assert_eq!(got.rank, [1, 0]);
    }

    #[test]
    fn the_folder_stands_in_for_a_missing_type() {
        let notes = vec![note("files/a.md", ""), note("decisions/b.md", "")];
        let got = run(&notes, &[], &[]);
        assert!(got.score[1] > got.score[0]);
    }

    #[test]
    fn only_incoming_links_count_and_they_count_on_a_log_scale() {
        let mut notes = vec![
            note("modules/hub.md", "type: module"),
            note("modules/ten.md", "type: module"),
            note("modules/hundred.md", "type: module"),
        ];
        let mut edges = with_backlinks(&mut notes, 1, 10);
        edges.extend(with_backlinks(&mut notes, 2, 100));
        // The hub only links out, to everything.
        edges.extend((1..notes.len()).map(|to| (0, to)));
        let got = run(&notes, &edges, &[]);
        assert!(got.score[1] > got.score[0], "outgoing links must not count");
        assert!(got.score[2] > got.score[1]);
        assert!(got.score[2] < 2.0 * got.score[1]);
    }

    #[test]
    fn freshness_only_matters_below_the_backlink_threshold() {
        let new = "type: concept\ncreated: 2026-12-08";
        let old = "type: concept\ncreated: 2020-01-01";
        // No backlinks: the new note wins.
        let notes = vec![note("concepts/old.md", old), note("concepts/new.md", new)];
        assert_eq!(run(&notes, &[], &[]).rank, [1, 0]);
        // With 5 backlinks each, freshness no longer counts: scores match, the index decides.
        let mut notes = notes;
        let mut edges = with_backlinks(&mut notes, 0, 5);
        edges.extend(with_backlinks(&mut notes, 1, 5));
        let got = run(&notes, &edges, &[]);
        assert_eq!(got.score[0], got.score[1]);
        assert!(got.rank[0] < got.rank[1]);
        // `checked` newer than `created` sets the age.
        let notes = vec![
            note("concepts/a.md", "type: concept\ncreated: 2020-01-01"),
            note(
                "concepts/b.md",
                "type: concept\ncreated: 2020-01-01\nchecked: 2026-12-08",
            ),
        ];
        assert_eq!(run(&notes, &[], &[]).rank, [1, 0]);
    }

    #[test]
    fn an_old_note_with_many_backlinks_beats_a_new_one_with_none() {
        let mut notes = vec![
            note("concepts/old.md", "type: concept\ncreated: 2019-01-01"),
            note("concepts/new.md", "type: concept\ncreated: 2026-12-08"),
        ];
        let edges = with_backlinks(&mut notes, 0, 20);
        let got = run(&notes, &edges, &[]);
        assert!(got.score[0] > got.score[1]);
        assert!(got.rank[0] < got.rank[1]);
    }

    #[test]
    fn critical_notes_take_the_top_ranks_ordered_by_backlinks() {
        let mut notes = vec![
            note("files/core/a.md", "type: file"),
            note("files/core/b.md", "type: file"),
            note("decisions/big.md", "type: decision"),
        ];
        let mut edges = with_backlinks(&mut notes, 2, 30);
        edges.extend(with_backlinks(&mut notes, 1, 2));
        let got = run(&notes, &edges, &["files/core"]);
        assert_eq!(got.rank[1], 0);
        assert_eq!(got.rank[0], 1);
        assert!(got.rank[2] >= 2);
        assert!(got.score[0] > got.score[2]);
    }

    #[test]
    fn lookups_add_to_the_score() {
        let notes = vec![
            note("modules/a.md", "type: module"),
            note("modules/b.md", "type: module"),
        ];
        let lookups = HashMap::from([("modules/b.md".to_owned(), 9)]);
        let got = importance(
            &notes,
            &[],
            &[],
            Some(&lookups),
            today(),
            &ImportanceParams::default(),
        );
        assert_eq!(got.rank, [1, 0]);
    }

    #[test]
    fn the_radius_stays_in_range() {
        assert_eq!(world_radius(-5.0), 4.0);
        assert_eq!(world_radius(0.0), 4.0);
        assert!(world_radius(2.0) > 4.0 && world_radius(2.0) < 18.0);
        assert_eq!(world_radius(100.0), 18.0);
    }

    #[test]
    fn session_backlinks_contribute_lightly() {
        let notes = vec![
            note("files/none.md", "type: file"),
            note("files/from_session.md", "type: file"),
            note("files/from_note.md", "type: file"),
            note("sessions/2026-12-08-s.md", "type: session"),
            note("decisions/d.md", "type: decision"),
        ];
        let edges = [(3, 1), (4, 2)];
        let got = run(&notes, &edges, &[]);
        assert!(
            got.score[1] > got.score[0],
            "session backlink still adds heat"
        );
        assert!(
            got.score[2] > got.score[1],
            "regular backlink outweighs session backlink"
        );
    }
}
