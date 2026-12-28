//! The graph filter: which vault notes the Memory graph shows, and the per-person TOML file
//! that remembers the choice (`graph-filters.toml` in the roomia config folder).
//!
//! `temp_revealed` is runtime-only: a hidden note opened through search stays visible until the
//! filter changes, and it is never written to the file.

use std::{
    collections::BTreeSet,
    env, fs,
    path::{Path, PathBuf},
};

use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, Utc};
use roomia_core::vault::pages::WIKI_FOLDER;

use super::lands::{Lands, is_wiki};
use super::memory::{MemoryNote, note_folder};

/// How far back `sessions/` notes reach in the graph.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SessionAge {
    /// No session notes at all.
    #[default]
    None,
    Days3,
    Days7,
    Days30,
    All,
}

impl SessionAge {
    pub const ALL: [Self; 5] = [
        Self::None,
        Self::Days3,
        Self::Days7,
        Self::Days30,
        Self::All,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Days3 => "3d",
            Self::Days7 => "7d",
            Self::Days30 => "30d",
            Self::All => "all",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "none" => Some(Self::None),
            "3d" => Some(Self::Days3),
            "7d" => Some(Self::Days7),
            "30d" => Some(Self::Days30),
            "all" => Some(Self::All),
            _ => None,
        }
    }

    fn days(self) -> i64 {
        match self {
            Self::Days3 => 3,
            Self::Days7 => 7,
            Self::Days30 => 30,
            Self::None | Self::All => 0,
        }
    }
}

/// Which notes the graph shows. Every set is a keep-list: empty means no restriction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphFilter {
    /// Age window for `sessions/` notes.
    pub sessions: SessionAge,
    /// Show `bulletin/` notes (hidden by default).
    pub bulletin: bool,
    /// Keys of the lands toggled off in the legend (see `lands`). `wiki`, from before the wiki had
    /// several lands, hides them all; a key with no land hides nothing.
    pub hidden_folders: BTreeSet<String>,
    /// Keep only notes whose `writer` field is listed (empty = all).
    pub writers: BTreeSet<String>,
    /// For `sessions/` notes: keep only these `agent` values, falling back to `writer`
    /// (empty = all).
    pub session_agents: BTreeSet<String>,
    /// For `sessions/` notes: keep only these `outcome` values (empty = all).
    pub session_outcomes: BTreeSet<String>,
    /// Hide notes whose `status` is superseded, removed or rejected.
    pub hide_inactive_status: bool,
    /// A hidden note path temporarily revealed when opened via search. Runtime-only.
    pub temp_revealed: Option<String>,
}

impl Default for GraphFilter {
    fn default() -> Self {
        Self {
            sessions: SessionAge::None,
            bulletin: false,
            hidden_folders: BTreeSet::new(),
            writers: BTreeSet::new(),
            session_agents: BTreeSet::new(),
            session_outcomes: BTreeSet::new(),
            hide_inactive_status: true,
            temp_revealed: None,
        }
    }
}

impl GraphFilter {
    /// Whether the land `key` is toggled off.
    pub fn hides_land(&self, key: &str) -> bool {
        self.hidden_folders.contains(key)
            || (is_wiki(key) && self.hidden_folders.contains(WIKI_FOLDER))
    }

    /// Hides the land `key`, or shows it again. Showing one land of a wiki hidden as a whole
    /// keeps its other `lands` hidden.
    pub fn toggle_land(&mut self, key: &str, lands: &Lands) {
        if is_wiki(key) && self.hidden_folders.remove(WIKI_FOLDER) {
            let wiki = lands.keys().filter(|key| is_wiki(key)).map(str::to_owned);
            self.hidden_folders.extend(wiki);
        }
        if !self.hidden_folders.remove(key) {
            self.hidden_folders.insert(key.to_owned());
        }
    }

    /// [`Self::is_visible_in`] the note's top folder.
    #[cfg(test)]
    pub fn is_visible(&self, note: &MemoryNote, now: DateTime<Utc>) -> bool {
        self.is_visible_in(note, note_folder(&note.path), now)
    }

    /// Whether `note`, of the land `land`, passes every filter at `now`.
    pub fn is_visible_in(&self, note: &MemoryNote, land: &str, now: DateTime<Utc>) -> bool {
        if self.temp_revealed.as_deref() == Some(note.path.as_str()) {
            return true;
        }
        let path = note.path.as_str();
        if path.starts_with("log/") {
            return false;
        }
        if path.starts_with("bulletin/") {
            if !self.bulletin {
                return false;
            }
        } else if path.starts_with("sessions/") && !self.session_passes(note, now) {
            return false;
        }
        if self.hides_land(land) {
            return false;
        }
        if !self.writers.is_empty()
            && !self
                .writers
                .contains(note.note.field("writer").unwrap_or(""))
        {
            return false;
        }
        if self.hide_inactive_status && inactive_status(note) {
            return false;
        }
        true
    }

    /// The `sessions/` checks: age window, then the agent and outcome keep-lists.
    fn session_passes(&self, note: &MemoryNote, now: DateTime<Utc>) -> bool {
        match self.sessions {
            SessionAge::None => return false,
            SessionAge::All => {}
            age => {
                let Some(date) = session_date(note) else {
                    return false;
                };
                if now.signed_duration_since(date) > Duration::days(age.days()) {
                    return false;
                }
            }
        }
        if !self.session_agents.is_empty() {
            let agent = note
                .note
                .field("agent")
                .or_else(|| note.note.field("writer"))
                .unwrap_or("");
            if !self.session_agents.contains(agent) {
                return false;
            }
        }
        if !self.session_outcomes.is_empty() {
            let outcome = note.note.field("outcome").unwrap_or("");
            if !self.session_outcomes.contains(outcome) {
                return false;
            }
        }
        true
    }

    /// The visibility of each note, in order; `lands` are those of the same notes.
    pub fn visible_mask(
        &self,
        notes: &[MemoryNote],
        lands: &Lands,
        now: DateTime<Utc>,
    ) -> Vec<bool> {
        notes
            .iter()
            .enumerate()
            .map(|(index, note)| {
                let land = lands.key_of(index);
                self.is_visible_in(note, land.unwrap_or_else(|| note_folder(&note.path)), now)
            })
            .collect()
    }

    /// The file the filter is read from and written to:
    /// `$XDG_CONFIG_HOME/roomia/graph-filters.toml` (default `~/.config/roomia`).
    pub fn default_path() -> Option<PathBuf> {
        let config = env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
        Some(config.join("roomia").join("graph-filters.toml"))
    }

    /// Reads a filter file. A bad or missing value keeps its default; `temp_revealed` is
    /// never read.
    pub fn parse(text: &str) -> Self {
        let mut filter = Self::default();
        let Ok(toml::Value::Table(table)) = toml::from_str::<toml::Value>(text) else {
            return filter;
        };
        if let Some(age) = table
            .get("sessions")
            .and_then(|value| value.as_str())
            .and_then(SessionAge::parse)
        {
            filter.sessions = age;
        }
        if let Some(bulletin) = table.get("bulletin").and_then(|value| value.as_bool()) {
            filter.bulletin = bulletin;
        }
        if let Some(hide) = table
            .get("hide_inactive_status")
            .and_then(|value| value.as_bool())
        {
            filter.hide_inactive_status = hide;
        }
        for (key, set) in [
            ("hidden_folders", &mut filter.hidden_folders),
            ("writers", &mut filter.writers),
            ("session_agents", &mut filter.session_agents),
            ("session_outcomes", &mut filter.session_outcomes),
        ] {
            if let Some(items) = table.get(key).and_then(|value| value.as_array()) {
                *set = items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_owned))
                    .collect();
            }
        }
        filter
    }

    /// The TOML the file holds: every persisted field, sorted sets, no `temp_revealed`.
    pub fn render(&self) -> String {
        let strings = |set: &BTreeSet<String>| {
            toml::Value::Array(
                set.iter()
                    .map(|item| toml::Value::String(item.clone()))
                    .collect(),
            )
        };
        let mut root = toml::map::Map::new();
        root.insert(
            "sessions".into(),
            toml::Value::String(self.sessions.as_str().into()),
        );
        root.insert("bulletin".into(), toml::Value::Boolean(self.bulletin));
        root.insert(
            "hide_inactive_status".into(),
            toml::Value::Boolean(self.hide_inactive_status),
        );
        root.insert("hidden_folders".into(), strings(&self.hidden_folders));
        root.insert("writers".into(), strings(&self.writers));
        root.insert("session_agents".into(), strings(&self.session_agents));
        root.insert("session_outcomes".into(), strings(&self.session_outcomes));
        toml::to_string(&toml::Value::Table(root)).expect("a filter always serializes")
    }

    /// Reads `path`; a missing or unreadable file is the default filter.
    pub fn load(path: &Path) -> Self {
        fs::read_to_string(path)
            .map(|text| Self::parse(&text))
            .unwrap_or_default()
    }

    /// Writes `path` atomically, creating the parent folders.
    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        roomia_core::room::atomic_write(path, self.render().as_bytes())
    }
}

/// `(visible, total)` counts for a [`GraphFilter::visible_mask`] result.
pub fn visible_counts(mask: &[bool]) -> (usize, usize) {
    (mask.iter().filter(|&&visible| visible).count(), mask.len())
}

/// How many distinct nodes next to `node` are hidden by `mask`. `neighbours` is the graph's
/// adjacency (`GraphState::neighbours`: sorted, each node once, no self-links).
pub fn hidden_neighbors(node: usize, neighbours: &[Vec<usize>], mask: &[bool]) -> usize {
    neighbours.get(node).map_or(0, |linked| {
        linked
            .iter()
            .filter(|&&other| other != node && mask.get(other).is_some_and(|&visible| !visible))
            .count()
    })
}

/// Whether the note's `status` marks it inactive.
fn inactive_status(note: &MemoryNote) -> bool {
    note.note.field("status").is_some_and(|status| {
        matches!(
            status.trim().to_lowercase().as_str(),
            "superseded" | "removed" | "rejected"
        )
    })
}

/// The date a `sessions/` note belongs to: a frontmatter `created`, `date`, `updated` or
/// `modified` (RFC 3339 or `YYYY-MM-DD`), else the `YYYY-MM-DD` filename prefix.
fn session_date(note: &MemoryNote) -> Option<DateTime<Utc>> {
    for key in ["created", "date", "updated", "modified"] {
        if let Some(date) = note.note.field(key).and_then(parse_date) {
            return Some(date);
        }
    }
    let name = note.path.rsplit('/').next()?;
    let day = NaiveDate::parse_from_str(name.get(..10)?, "%Y-%m-%d").ok()?;
    day.and_hms_opt(0, 0, 0).map(|time| time.and_utc())
}

/// RFC 3339, `YYYY-MM-DD`, or a naive `YYYY-MM-DD[T ]HH:MM:SS[.fff]` as UTC.
fn parse_date(text: &str) -> Option<DateTime<Utc>> {
    let text = text.trim();
    if let Ok(date) = DateTime::parse_from_rfc3339(text) {
        return Some(date.with_timezone(&Utc));
    }
    if let Ok(date) = NaiveDate::parse_from_str(text, "%Y-%m-%d") {
        return date.and_hms_opt(0, 0, 0).map(|time| time.and_utc());
    }
    for format in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f"] {
        if let Ok(time) = NaiveDateTime::parse_from_str(text, format) {
            return Some(time.and_utc());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use roomia_core::vault::{note::Note, stale::Staleness};

    use super::*;

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-09T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn note(path: &str, front: &str) -> MemoryNote {
        MemoryNote {
            path: path.into(),
            note: Note::parse(&format!("---\n{front}\n---\nbody")),
            state: Staleness::Fresh,
        }
    }

    #[test]
    fn defaults_hide_sessions_and_log_but_show_plain_notes() {
        let filter = GraphFilter::default();
        assert_eq!(filter.sessions, SessionAge::None);
        assert!(!filter.bulletin);
        assert!(filter.hide_inactive_status);
        assert!(filter.temp_revealed.is_none());
        assert!(filter.is_visible(&note("files/x.md", ""), now()));
        assert!(filter.is_visible(&note("Start.md", ""), now()));
        assert!(!filter.is_visible(&note("log/2026.md", ""), now()));
        assert!(!filter.is_visible(&note("sessions/2026-12-09-x.md", ""), now()));
        assert!(!filter.is_visible(&note("bulletin/n.md", ""), now()));
    }

    #[test]
    fn session_age_windows_use_the_path_date() {
        let sessions = |age| GraphFilter {
            sessions: age,
            ..GraphFilter::default()
        };
        let recent = note("sessions/2026-12-08-standup.md", "");
        let week = note("sessions/2026-12-03-review.md", "");
        let month = note("sessions/2026-11-20-retro.md", "");
        let undated = note("sessions/notes.md", "");
        for age in [
            SessionAge::Days3,
            SessionAge::Days7,
            SessionAge::Days30,
            SessionAge::All,
        ] {
            assert!(sessions(age).is_visible(&recent, now()), "{age:?} recent");
            let month_visible = age == SessionAge::Days30 || age == SessionAge::All;
            assert_eq!(
                sessions(age).is_visible(&month, now()),
                month_visible,
                "{age:?} month"
            );
        }
        assert!(sessions(SessionAge::Days3).is_visible(&recent, now()));
        assert!(!sessions(SessionAge::Days3).is_visible(&week, now()));
        assert!(sessions(SessionAge::Days7).is_visible(&week, now()));
        assert!(!sessions(SessionAge::Days7).is_visible(&month, now()));
        assert!(sessions(SessionAge::Days30).is_visible(&month, now()));
        assert!(sessions(SessionAge::All).is_visible(&undated, now()));
        assert!(!sessions(SessionAge::Days30).is_visible(&undated, now()));
        assert!(!sessions(SessionAge::None).is_visible(&recent, now()));
    }

    #[test]
    fn session_age_reads_the_frontmatter_date() {
        let filter = GraphFilter {
            sessions: SessionAge::Days7,
            ..GraphFilter::default()
        };
        let dated = note("sessions/chat.md", "created: 2026-12-05");
        let stamped = note("sessions/chat.md", "date: 2026-12-05T10:00:00Z");
        let old = note("sessions/chat.md", "created: 2026-11-01");
        assert!(filter.is_visible(&dated, now()));
        assert!(filter.is_visible(&stamped, now()));
        assert!(!filter.is_visible(&old, now()));
        // A frontmatter date wins over the filename prefix.
        let mixed = note("sessions/2026-12-01-x.md", "created: 2026-12-08");
        assert!(filter.is_visible(&mixed, now()));
    }

    #[test]
    fn folder_writer_agent_outcome_and_status_filters_apply() {
        let mut filter = GraphFilter {
            sessions: SessionAge::All,
            bulletin: true,
            ..GraphFilter::default()
        };
        filter.hidden_folders.insert("decisions".into());
        filter.writers.insert("claude".into());
        filter.session_agents.insert("codex".into());
        filter.session_outcomes.insert("merged".into());

        assert!(!filter.is_visible(&note("decisions/x.md", "writer: claude"), now()));
        assert!(!filter.is_visible(&note("files/x.md", "writer: agy"), now()));
        assert!(filter.is_visible(&note("files/x.md", "writer: claude"), now()));
        assert!(filter.is_visible(&note("bulletin/n.md", "writer: claude"), now()));
        assert!(!filter.is_visible(&note("bulletin/n.md", ""), now()));
        // Sessions: agent falls back to writer; outcome must match; the writer filter
        // still applies to session notes.
        assert!(filter.is_visible(
            &note(
                "sessions/s.md",
                "agent: codex\nwriter: claude\noutcome: merged"
            ),
            now()
        ));
        assert!(!filter.is_visible(
            &note(
                "sessions/s.md",
                "agent: codex\nwriter: agy\noutcome: merged"
            ),
            now()
        ));
        assert!(!filter.is_visible(
            &note(
                "sessions/s.md",
                "agent: claude\nwriter: claude\noutcome: merged"
            ),
            now()
        ));
        assert!(!filter.is_visible(
            &note(
                "sessions/s.md",
                "agent: codex\nwriter: claude\noutcome: dropped"
            ),
            now()
        ));
        // Without an `agent` field the session agent falls back to `writer`.
        let mut fallback = GraphFilter {
            sessions: SessionAge::All,
            ..GraphFilter::default()
        };
        fallback.session_agents.insert("claude".into());
        assert!(fallback.is_visible(&note("sessions/s.md", "writer: claude"), now()));
        assert!(!fallback.is_visible(&note("sessions/s.md", "writer: agy"), now()));
        // Inactive statuses hide regardless of folder.
        let mut open = GraphFilter {
            hide_inactive_status: true,
            ..GraphFilter::default()
        };
        assert!(!open.is_visible(&note("files/x.md", "status: Superseded"), now()));
        assert!(!open.is_visible(&note("files/x.md", "status: removed"), now()));
        assert!(open.is_visible(&note("files/x.md", "status: active"), now()));
        open.hide_inactive_status = false;
        assert!(open.is_visible(&note("files/x.md", "status: rejected"), now()));
    }

    #[test]
    fn temp_revealed_overrides_every_rule() {
        let mut filter = GraphFilter {
            temp_revealed: Some("log/2026.md".into()),
            ..GraphFilter::default()
        };
        assert!(filter.is_visible(&note("log/2026.md", ""), now()));
        filter.temp_revealed = Some("sessions/x.md".into());
        assert!(filter.is_visible(&note("sessions/x.md", ""), now()));
        filter.temp_revealed = Some("other.md".into());
        assert!(!filter.is_visible(&note("log/2026.md", ""), now()));
    }

    #[test]
    fn counts_and_hidden_neighbors() {
        let mask = [true, false, false, true];
        assert_eq!(visible_counts(&mask), (2, 4));
        let edges = [(0, 1), (0, 2), (0, 2), (2, 3), (1, 2)];
        let (_, neighbours, _) = crate::state::graph_prepare::link_lists(4, &edges);
        // Node 0 touches hidden 1 and 2 (deduplicated); 3 is not adjacent to 0.
        assert_eq!(hidden_neighbors(0, &neighbours, &mask), 2);
        assert_eq!(hidden_neighbors(3, &neighbours, &mask), 1);
        assert_eq!(hidden_neighbors(1, &neighbours, &mask), 1);
    }

    /// The edge scan `hidden_neighbors` replaced.
    fn hidden_neighbors_by_edges(node: usize, edges: &[(usize, usize)], mask: &[bool]) -> usize {
        let mut hidden = BTreeSet::new();
        for &(from, to) in edges {
            let other = if from == node {
                Some(to)
            } else if to == node {
                Some(from)
            } else {
                None
            };
            if let Some(other) = other
                && other != node
                && mask.get(other).is_some_and(|&visible| !visible)
            {
                hidden.insert(other);
            }
        }
        hidden.len()
    }

    #[test]
    fn hidden_neighbors_match_the_edge_scan() {
        // Duplicates, both directions, a self-link and a short mask.
        let edges = [
            (0, 1),
            (1, 0),
            (0, 2),
            (0, 2),
            (2, 2),
            (2, 3),
            (4, 0),
            (1, 2),
            (3, 5),
        ];
        let mask = [true, false, false, true, false];
        let (_, neighbours, _) = crate::state::graph_prepare::link_lists(6, &edges);
        for node in 0..8 {
            assert_eq!(
                hidden_neighbors(node, &neighbours, &mask),
                hidden_neighbors_by_edges(node, &edges, &mask),
                "node {node}"
            );
        }
    }

    #[test]
    fn toml_round_trip_and_fallbacks() {
        let mut filter = GraphFilter {
            sessions: SessionAge::Days7,
            bulletin: true,
            hide_inactive_status: false,
            ..GraphFilter::default()
        };
        filter.hidden_folders.insert("zeta".into());
        filter.hidden_folders.insert("alpha".into());
        filter.writers.insert("claude".into());
        filter.session_agents.insert("codex".into());
        filter.session_outcomes.insert("merged".into());
        filter.temp_revealed = Some("log/x.md".into());

        let text = filter.render();
        assert!(text.contains("sessions = \"7d\""));
        assert!(!text.contains("temp_revealed"));
        let parsed = GraphFilter::parse(&text);
        assert_eq!(parsed, {
            let mut expected = filter.clone();
            expected.temp_revealed = None;
            expected
        });

        for age in [
            SessionAge::None,
            SessionAge::Days3,
            SessionAge::Days7,
            SessionAge::Days30,
            SessionAge::All,
        ] {
            let text = GraphFilter {
                sessions: age,
                ..GraphFilter::default()
            }
            .render();
            assert_eq!(GraphFilter::parse(&text).sessions, age);
        }

        // Malformed files and bad values fall back per field.
        assert_eq!(GraphFilter::parse("not = [toml"), GraphFilter::default());
        let partial = GraphFilter::parse(
            "sessions = \"bogus\"\nbulletin = true\nhidden_folders = \"nope\"\nwriters = [1, \"claude\"]\n",
        );
        assert_eq!(partial.sessions, SessionAge::None);
        assert!(partial.bulletin);
        assert!(partial.hidden_folders.is_empty());
        assert_eq!(partial.writers, BTreeSet::from(["claude".to_owned()]));
    }

    #[test]
    fn load_and_save_round_trip_through_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("graph-filters.toml");
        assert_eq!(GraphFilter::load(&path), GraphFilter::default());
        let mut filter = GraphFilter {
            sessions: SessionAge::All,
            ..GraphFilter::default()
        };
        filter.writers.insert("agy".into());
        filter.save(&path).unwrap();
        assert_eq!(GraphFilter::load(&path), filter);
        fs::write(&path, "sessions = 3").unwrap();
        assert_eq!(GraphFilter::load(&path).sessions, SessionAge::None);
    }
}
