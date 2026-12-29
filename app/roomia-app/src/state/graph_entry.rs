//! Entry pages of the vault (`index.md`, `Start.md` at the root, `type: index`, `entry: true`, and
//! the pages directly under `wiki/`, which list every other page).
//! They link to nearly everything, so the graph leaves their links out: no springs, no drawn
//! edges, no backlinks for what they point at. They stay as small, fixed-size nodes.

use super::lands::is_index_page;
use super::memory::GraphFacts;

/// Whether a note is an entry page. `path` is the path in the vault.
pub fn is_entry_note(path: &str, note_type: Option<&str>, entry_flag: bool) -> bool {
    entry_flag
        || is_index_page(path)
        || note_type.is_some_and(|kind| kind.trim().eq_ignore_ascii_case("index"))
        || (!path.contains('/')
            && (path.eq_ignore_ascii_case("index.md") || path.eq_ignore_ascii_case("start.md")))
}

/// [`is_entry_note`] for a loaded note, reading `type` and `entry` from its frontmatter.
pub fn is_entry<N: GraphFacts>(note: &N) -> bool {
    is_entry_note(note.path(), note.note_type(), note.entry_flag())
}

/// Which notes are entry pages, by index.
pub fn entry_flags<N: GraphFacts>(notes: &[N]) -> Vec<bool> {
    notes.iter().map(is_entry).collect()
}

/// `edges` without any link that leaves or reaches an entry note.
pub fn without_entry_edges(edges: Vec<(usize, usize)>, entry: &[bool]) -> Vec<(usize, usize)> {
    let is = |i: usize| entry.get(i).copied().unwrap_or(false);
    edges
        .into_iter()
        .filter(|&(from, to)| !is(from) && !is(to))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_root_index_and_start_count_by_name() {
        assert!(is_entry_note("index.md", None, false));
        assert!(is_entry_note("Start.md", None, false));
        assert!(is_entry_note("INDEX.MD", None, false));
        assert!(!is_entry_note("concepts/index.md", None, false));
        assert!(!is_entry_note("knowledge/Start.md", None, false));
        assert!(is_entry_note("concepts/map.md", Some("index"), false));
        assert!(is_entry_note("concepts/map.md", None, true));
        assert!(!is_entry_note("concepts/map.md", Some("rule"), false));
        assert!(is_entry_note("wiki/All files.md", None, false));
        assert!(!is_entry_note("wiki/files/README.md.md", None, false));
    }
}
