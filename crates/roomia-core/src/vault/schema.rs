//! Note kinds, their folders, sections, required properties and titles.
//!
//! The folder tells what a note is: each kind has one folder and one fixed list of sections.
//! Code names notes ([`title_for`]); agents never choose a file name. The old types (`how`,
//! `trap`, `rule`, `issue`) and the old `tool` still parse and map to the new kinds
//! ([`legacy`]).

use std::collections::BTreeMap;

/// What a note is. The folder follows from the kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    File,
    Module,
    Command,
    Setting,
    Screen,
    Program,
    Agent,
    Concept,
    Decision,
    Problem,
    Session,
    Day,
    Map,
}

/// Who may write a note's prose.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ownership {
    /// `writer: roomia`; prose comes in only through ingest.
    Collective,
    /// Belongs to its writer; others comment.
    Authored,
    /// Written by code alone.
    Code,
}

/// A heading of a note. Generated sections are filled by code between region markers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Section {
    pub name: &'static str,
    pub generated: bool,
}

/// A frontmatter property a kind carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Property {
    pub name: &'static str,
    pub required: bool,
}

/// An old type name read as a new kind, with the status and scope it implies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Legacy {
    pub kind: Kind,
    /// The status the old type stands for, when it fixes one (`trap` is a resolved problem).
    pub status: Option<&'static str>,
    /// The scope the old type stands for (`rule` is a room-wide decision).
    pub scope: Option<&'static str>,
}

/// Properties every roomia note carries.
pub const COMMON_PROPERTIES: [&str; 8] = [
    "type", "summary", "aliases", "writer", "authors", "created", "checked", "status",
];

/// Characters Obsidian does not allow in a note name; code removes them.
pub const FORBIDDEN: [char; 7] = ['\\', ':', '#', '^', '[', ']', '|'];

/// What `/` in a name becomes.
pub const PATH_SEPARATOR: &str = " › ";

/// The vault folders, below its root, besides the kinds' folders.
pub const TEMPLATES_FOLDER: &str = "templates";
pub const USER_FOLDER: &str = "user";

const fn section(name: &'static str) -> Section {
    Section {
        name,
        generated: false,
    }
}

const fn generated(name: &'static str) -> Section {
    Section {
        name,
        generated: true,
    }
}

const fn required(name: &'static str) -> Property {
    Property {
        name,
        required: true,
    }
}

const fn optional(name: &'static str) -> Property {
    Property {
        name,
        required: false,
    }
}

const FILE_SECTIONS: &[Section] = &[
    section("Where it lives"),
    section("What it does"),
    section("How it works"),
    section("How to change it safely"),
    section("Cautions"),
    generated("Defines"),
    generated("Imports"),
    generated("Imported by"),
    generated("Sessions"),
    section("Related"),
];
const MODULE_SECTIONS: &[Section] = &[
    section("What it is"),
    section("How it is organised"),
    generated("Files"),
    generated("Sub-modules"),
    section("Related"),
];
const COMMAND_SECTIONS: &[Section] = &[
    section("What it is"),
    section("What it is for here"),
    section("How to use"),
    generated("Options"),
    section("Cautions"),
    generated("Sessions"),
    section("Related"),
];
const SETTING_SECTIONS: &[Section] = &[
    section("What it controls"),
    generated("Keys"),
    section("How to change it"),
    section("Cautions"),
    section("Related"),
];
const SCREEN_SECTIONS: &[Section] = &[
    section("What it shows"),
    section("How to use it"),
    section("Where the data comes from"),
    section("Related"),
];
const PROGRAM_SECTIONS: &[Section] = &[
    section("What it is"),
    section("How roomia uses it"),
    section("Cautions"),
    section("Related"),
];
const AGENT_SECTIONS: &[Section] = &[
    section("What it is"),
    generated("Jobs"),
    generated("Lessons"),
];
const CONCEPT_SECTIONS: &[Section] = &[
    section("What it is"),
    section("What it is for here"),
    section("How it works"),
    section("Cautions"),
    generated("Sessions"),
    section("Related"),
];
const DECISION_SECTIONS: &[Section] = &[
    section("Decision"),
    section("Why"),
    section("Alternatives discarded"),
    section("When to review"),
    section("Sources"),
];
const PROBLEM_SECTIONS: &[Section] = &[
    section("Symptom"),
    section("Cause"),
    section("Solution"),
    section("How to avoid"),
    section("Session where it happened"),
];
const SESSION_SECTIONS: &[Section] = &[
    generated("Header"),
    generated("Attempts"),
    section("Done"),
    section("Went wrong"),
    section("Learned"),
    section("Decisions"),
    section("Left"),
    generated("Reply"),
    generated("Raw reply"),
];
/// The sections of a leader session note; [`Kind::sections`] gives the job session's.
pub const LEADER_SESSION_SECTIONS: &[Section] = &[
    section("What the person asked"),
    section("What was done and why"),
    section("What went wrong"),
    section("What was learned"),
    section("Decisions"),
    section("Left pending"),
    generated("Jobs in this session"),
];
const DAY_SECTIONS: &[Section] = &[generated("Sessions"), generated("Notes created")];

const FILE_PROPERTIES: &[Property] = &[
    required("path"),
    required("module"),
    required("lines"),
    required("lang"),
];
const MODULE_PROPERTIES: &[Property] = &[required("path"), required("crate")];
const COMMAND_PROPERTIES: &[Property] = &[
    required("surface"),
    required("source"),
    optional("cli_equivalent"),
];
const SETTING_PROPERTIES: &[Property] = &[required("file"), required("keys")];
const SCREEN_PROPERTIES: &[Property] = &[required("source")];
const PROGRAM_PROPERTIES: &[Property] = &[optional("version_checked")];
const AGENT_PROPERTIES: &[Property] =
    &[required("adapter"), required("account"), optional("model")];
const CONCEPT_PROPERTIES: &[Property] = &[required("sources")];
const DECISION_PROPERTIES: &[Property] = &[
    required("date"),
    required("sources"),
    optional("scope"),
    required("by"),
];
const PROBLEM_PROPERTIES: &[Property] =
    &[required("date"), required("sources"), optional("session")];
const SESSION_PROPERTIES: &[Property] = &[
    required("job"),
    required("agent"),
    required("account"),
    optional("model"),
    optional("effort"),
    optional("role"),
    required("outcome"),
    optional("attempts"),
    optional("seconds"),
    optional("tokens_in"),
    optional("tokens_out"),
    optional("plan"),
    optional("merge_commit"),
    required("started"),
    optional("parent_session"),
    required("report"),
];
/// The properties of a leader session note; [`Kind::properties`] gives the job session's.
pub const LEADER_SESSION_PROPERTIES: &[Property] = &[
    required("number"),
    required("leader"),
    required("run"),
    required("started"),
    optional("ended"),
    optional("jobs"),
];

const WIKI_STATUSES: &[&str] = &["stub", "written", "removed"];

impl Kind {
    pub const ALL: [Self; 13] = [
        Self::File,
        Self::Module,
        Self::Command,
        Self::Setting,
        Self::Screen,
        Self::Program,
        Self::Agent,
        Self::Concept,
        Self::Decision,
        Self::Problem,
        Self::Session,
        Self::Day,
        Self::Map,
    ];

    /// The `type:` value.
    pub fn name(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Module => "module",
            Self::Command => "command",
            Self::Setting => "setting",
            Self::Screen => "screen",
            Self::Program => "program",
            Self::Agent => "agent",
            Self::Concept => "concept",
            Self::Decision => "decision",
            Self::Problem => "problem",
            Self::Session => "session",
            Self::Day => "day",
            Self::Map => "map",
        }
    }

    /// A `type:` value, new or old. Old names map as [`legacy`] says.
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.name() == name)
            .or_else(|| legacy(name).map(|old| old.kind))
    }

    /// The folder below the vault root; empty for maps, which sit at the root. Sessions go one
    /// level deeper, in `YYYY-MM` ([`session_folder`]).
    pub fn folder(self) -> &'static str {
        match self {
            Self::File => "files",
            Self::Module => "modules",
            Self::Command => "commands",
            Self::Setting => "settings",
            Self::Screen => "screens",
            Self::Program => "programs",
            Self::Agent => "agents",
            Self::Concept => "concepts",
            Self::Decision => "decisions",
            Self::Problem => "problems",
            Self::Session => "sessions",
            Self::Day => "bulletin",
            Self::Map => "",
        }
    }

    pub fn ownership(self) -> Ownership {
        match self {
            Self::File
            | Self::Module
            | Self::Command
            | Self::Setting
            | Self::Screen
            | Self::Program
            | Self::Concept => Ownership::Collective,
            Self::Decision | Self::Problem | Self::Session => Ownership::Authored,
            Self::Agent | Self::Day | Self::Map => Ownership::Code,
        }
    }

    /// Whether `roomia note new` may file this kind. Files, modules, agents, sessions, days
    /// and maps are named and written by code from what it finds.
    pub fn filed_by_hand(self) -> bool {
        matches!(
            self,
            Self::Command
                | Self::Setting
                | Self::Screen
                | Self::Program
                | Self::Concept
                | Self::Decision
                | Self::Problem
        )
    }

    /// Whether the note's name is a sentence taken from its summary (decisions, problems)
    /// rather than the name of a thing, which must be given.
    pub fn titled_by_summary(self) -> bool {
        matches!(self, Self::Decision | Self::Problem)
    }

    /// The headings, in order. For sessions, the job session's ([`LEADER_SESSION_SECTIONS`]
    /// for the leader's).
    pub fn sections(self) -> &'static [Section] {
        match self {
            Self::File => FILE_SECTIONS,
            Self::Module => MODULE_SECTIONS,
            Self::Command => COMMAND_SECTIONS,
            Self::Setting => SETTING_SECTIONS,
            Self::Screen => SCREEN_SECTIONS,
            Self::Program => PROGRAM_SECTIONS,
            Self::Agent => AGENT_SECTIONS,
            Self::Concept => CONCEPT_SECTIONS,
            Self::Decision => DECISION_SECTIONS,
            Self::Problem => PROBLEM_SECTIONS,
            Self::Session => SESSION_SECTIONS,
            Self::Day => DAY_SECTIONS,
            Self::Map => &[],
        }
    }

    /// The properties this kind adds to [`COMMON_PROPERTIES`]. Collective kinds also carry
    /// `verified_by`.
    pub fn properties(self) -> &'static [Property] {
        match self {
            Self::File => FILE_PROPERTIES,
            Self::Module => MODULE_PROPERTIES,
            Self::Command => COMMAND_PROPERTIES,
            Self::Setting => SETTING_PROPERTIES,
            Self::Screen => SCREEN_PROPERTIES,
            Self::Program => PROGRAM_PROPERTIES,
            Self::Agent => AGENT_PROPERTIES,
            Self::Concept => CONCEPT_PROPERTIES,
            Self::Decision => DECISION_PROPERTIES,
            Self::Problem => PROBLEM_PROPERTIES,
            Self::Session => SESSION_PROPERTIES,
            Self::Day | Self::Map => &[],
        }
    }

    /// Every property a complete note of this kind carries: the common ones (without
    /// `status` for kinds that have none), `verified_by` for collective kinds, then the
    /// required ones of the kind.
    pub fn required_properties(self) -> Vec<&'static str> {
        let mut names: Vec<&'static str> = COMMON_PROPERTIES
            .into_iter()
            .filter(|name| *name != "status" || !self.statuses().is_empty())
            .collect();
        if self.ownership() == Ownership::Collective {
            names.push("verified_by");
        }
        names.extend(
            self.properties()
                .iter()
                .filter(|property| property.required)
                .map(|property| property.name),
        );
        names
    }

    /// The statuses a note of this kind may have; empty when it has no status.
    pub fn statuses(self) -> &'static [&'static str] {
        match self {
            Self::File => &["stub", "brief", "written", "removed"],
            Self::Module | Self::Concept => &["stub", "written"],
            Self::Command | Self::Setting | Self::Screen | Self::Program => WIKI_STATUSES,
            Self::Agent => &["active", "removed"],
            Self::Decision => &["proposed", "accepted", "rejected", "superseded"],
            Self::Problem => &["open", "resolved"],
            Self::Session | Self::Day | Self::Map => &[],
        }
    }

    /// The status a new note gets when it does not set one: wiki notes start as stubs and
    /// decisions wait for the leader.
    pub fn initial_status(self) -> Option<&'static str> {
        self.statuses().first().copied()
    }
}

/// An old type name read as a new kind: `how` becomes a concept (its text later moves into a
/// section of a concept, command or file note), `trap` a resolved problem, `issue` an open
/// problem, `rule` a room-wide decision, and `tool` a command.
pub fn legacy(name: &str) -> Option<Legacy> {
    let (kind, status, scope) = match name {
        "how" => (Kind::Concept, None, None),
        "trap" => (Kind::Problem, Some("resolved"), None),
        "issue" => (Kind::Problem, Some("open"), None),
        "rule" => (Kind::Decision, None, Some("room")),
        "tool" => (Kind::Command, None, None),
        _ => return None,
    };
    Some(Legacy {
        kind,
        status,
        scope,
    })
}

/// The folder of a session note started on `date` (`YYYY-MM-DD`): `sessions/YYYY-MM`.
pub fn session_folder(date: &str) -> String {
    let month = date.get(..7).unwrap_or(date);
    format!("{}/{month}", Kind::Session.folder())
}

/// What a note is about, as much as [`title_for`] needs to name it.
#[derive(Clone, Copy, Debug)]
pub enum Source<'a> {
    /// A tracked file, and every tracked path so equal names can be told apart.
    File {
        path: &'a str,
        tracked: &'a [&'a str],
    },
    /// A crate and a folder inside it (`providers/codex`, or empty for the crate itself).
    Module { krate: &'a str, folder: &'a str },
    /// A CLI command as typed (arguments are dropped) or an MCP tool name.
    Command(&'a str),
    /// A config table and the file it lives in.
    Setting { table: &'a str, file: &'a str },
    /// The label the person sees, and whether it is a dialog rather than a tab.
    Screen { label: &'a str, dialog: bool },
    /// The name of a program, agent account or concept, or the sentence of a decision or
    /// problem.
    Name(&'a str),
    /// A job's session note.
    Job { id: &'a str, date: &'a str },
    /// A leader session note, `number` counted per room.
    Leader { number: u32, date: &'a str },
    /// A day of the bulletin.
    Day(&'a str),
}

/// The note name (the file stem, without `.md`) for a note of `kind` about `source`.
/// Forbidden characters are removed and `/` becomes ` › `. For files, use [`disambiguate`]
/// when naming many at once: this call looks at every tracked path each time.
pub fn title_for(kind: Kind, source: &Source) -> String {
    let title = match (kind, *source) {
        (_, Source::File { path, tracked }) => {
            let mut all: Vec<&str> = tracked.to_vec();
            if !all.contains(&path) {
                all.push(path);
            }
            return disambiguate(&all)
                .titles
                .remove(trim_path(path))
                .unwrap_or_default();
        }
        (_, Source::Module { krate, folder }) => {
            let folder = trim_path(folder);
            if folder.is_empty() {
                krate.to_owned()
            } else {
                format!("{krate}/{folder}")
            }
        }
        (_, Source::Command(typed)) => typed
            .split_whitespace()
            .take_while(|word| !is_argument(word))
            .collect::<Vec<_>>()
            .join(" "),
        (_, Source::Setting { table, file }) => {
            let table = table.trim().trim_start_matches('[').trim_end_matches(']');
            format!("{table} ({})", file.trim())
        }
        (_, Source::Screen { label, dialog }) => {
            let label = label.trim();
            let suffix = if dialog { "dialog" } else { "tab" };
            if label
                .rsplit(' ')
                .next()
                .is_some_and(|last| last.eq_ignore_ascii_case(suffix))
            {
                label.to_owned()
            } else {
                format!("{label} {suffix}")
            }
        }
        (Kind::Concept, Source::Name(name)) => capitalise(name.trim()),
        (Kind::Decision | Kind::Problem, Source::Name(sentence)) => {
            sentence.trim().trim_end_matches('.').to_owned()
        }
        (_, Source::Name(name)) => name.to_owned(),
        (_, Source::Job { id, date }) => format!("Job {id} ({date})"),
        (_, Source::Leader { number, date }) => format!("Session {number} ({date})"),
        (_, Source::Day(date)) => date.to_owned(),
    };
    clean_title(&title)
}

/// A name Obsidian accepts: forbidden characters removed, `/` turned into ` › `, control
/// characters and repeated spaces dropped, and no leading dot (a hidden file).
pub fn clean_title(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c == '/' {
            out.push_str(PATH_SEPARATOR);
        } else if c.is_control() {
            out.push(' ');
        } else if !FORBIDDEN.contains(&c) {
            out.push(c);
        }
    }
    let joined = out.split_whitespace().collect::<Vec<_>>().join(" ");
    joined.trim_start_matches(['.', ' ']).to_owned()
}

/// File note names for many tracked files at once.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Disambiguation {
    /// The note name of each path.
    pub titles: BTreeMap<String, String>,
    /// Each file name shared by several paths, with the names of their notes. Code writes a
    /// disambiguation note under the bare name that lists them.
    pub ambiguous: BTreeMap<String, Vec<String>>,
}

/// Names file notes: the bare file name, or when several tracked files share it, the file name
/// followed by the nearest parent folder that tells it apart from the others, in parentheses
/// (`lead.rs (codex)`). When no single folder does, the shortest run of parent folders that
/// does is used (`mod.rs (a › x)`).
pub fn disambiguate(paths: &[&str]) -> Disambiguation {
    let mut groups: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for path in paths {
        let path = trim_path(path);
        if path.is_empty() {
            continue;
        }
        let group = groups.entry(clean_title(file_name(path))).or_default();
        if !group.contains(&path) {
            group.push(path);
        }
    }
    let mut result = Disambiguation::default();
    for (name, group) in groups {
        if let [path] = group.as_slice() {
            result.titles.insert((*path).to_owned(), name);
            continue;
        }
        let parents: Vec<Vec<&str>> = group.iter().map(|path| parent_folders(path)).collect();
        let mut labels: Vec<String> = (0..group.len())
            .map(|index| label(index, &parents))
            .collect();
        // Labels picked at different depths can still meet; fall back to the whole parent path.
        for index in 0..labels.len() {
            if labels
                .iter()
                .filter(|other| **other == labels[index])
                .count()
                > 1
            {
                let same = labels[index].clone();
                for (other, label) in labels.iter_mut().enumerate() {
                    if *label == same {
                        *label = whole_parent(&parents[other]);
                    }
                }
            }
        }
        let mut titles = Vec::with_capacity(group.len());
        for (path, label) in group.iter().zip(labels) {
            let title = clean_title(&format!("{name} ({label})"));
            result.titles.insert((*path).to_owned(), title.clone());
            titles.push(title);
        }
        titles.sort();
        result.ambiguous.insert(name, titles);
    }
    result
}

/// The label of `parents[index]`: its nearest folder whose name no other path in the group has
/// at the same distance, else the shortest unique run of nearest folders.
fn label(index: usize, parents: &[Vec<&str>]) -> String {
    let own = &parents[index];
    let others = || {
        parents
            .iter()
            .enumerate()
            .filter(move |(other, _)| *other != index)
            .map(|(_, folders)| folders)
    };
    for (depth, folder) in own.iter().enumerate() {
        if others().all(|folders| folders.get(depth) != Some(folder)) {
            return (*folder).to_owned();
        }
    }
    for depth in 1..=own.len() {
        let run = &own[..depth];
        if others().all(|folders| folders.get(..depth) != Some(run)) {
            return join_nearest(run);
        }
    }
    whole_parent(own)
}

/// The parent folders, nearest first.
fn parent_folders(path: &str) -> Vec<&str> {
    let mut parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    parts.pop();
    parts.reverse();
    parts
}

/// Nearest-first folders written outermost first, joined with ` › `.
fn join_nearest(run: &[&str]) -> String {
    run.iter()
        .rev()
        .copied()
        .collect::<Vec<_>>()
        .join(PATH_SEPARATOR)
}

fn whole_parent(parents: &[&str]) -> String {
    if parents.is_empty() {
        "root".to_owned()
    } else {
        join_nearest(parents)
    }
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn trim_path(path: &str) -> &str {
    path.trim().trim_start_matches("./").trim_matches('/')
}

/// A word of a typed command that starts its arguments.
fn is_argument(word: &str) -> bool {
    word.starts_with(['-', '<', '[', '{', '"', '\''])
        || word.contains('=')
        || (word.chars().any(char::is_alphabetic)
            && word
                .chars()
                .all(|c| c.is_ascii_uppercase() || c == '_' || c == '.' || c.is_ascii_digit()))
}

fn capitalise(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEADS: [&str; 6] = [
        "crates/roomia-cli/src/providers/claude/lead.rs",
        "crates/roomia-cli/src/providers/codex/lead.rs",
        "crates/roomia-cli/src/providers/copilot/lead.rs",
        "crates/roomia-cli/src/providers/gemini/lead.rs",
        "crates/roomia-cli/src/providers/opencode/lead.rs",
        "crates/roomia-cli/tests/lead.rs",
    ];

    #[test]
    fn title_for_six_lead_files_names_each_by_its_folder() {
        let mut tracked: Vec<&str> = LEADS.to_vec();
        tracked.push("crates/roomia-core/src/merge_queue.rs");
        let title = |path| {
            title_for(
                Kind::File,
                &Source::File {
                    path,
                    tracked: &tracked,
                },
            )
        };
        assert_eq!(title(LEADS[0]), "lead.rs (claude)");
        assert_eq!(title(LEADS[1]), "lead.rs (codex)");
        assert_eq!(title(LEADS[2]), "lead.rs (copilot)");
        assert_eq!(title(LEADS[3]), "lead.rs (gemini)");
        assert_eq!(title(LEADS[4]), "lead.rs (opencode)");
        assert_eq!(title(LEADS[5]), "lead.rs (tests)");
        assert_eq!(
            title("crates/roomia-core/src/merge_queue.rs"),
            "merge_queue.rs"
        );

        let names = disambiguate(&tracked);
        assert_eq!(names.titles.len(), 7);
        assert_eq!(
            names.ambiguous.get("lead.rs").map(Vec::len),
            Some(6),
            "the bare name gets a disambiguation note listing all six"
        );
        assert!(!names.ambiguous.contains_key("merge_queue.rs"));
    }

    #[test]
    fn title_for_mod_rs_climbs_until_unique() {
        let tracked = [
            "crates/roomia-cli/src/providers/mod.rs",
            "crates/roomia-cli/src/providers/codex/mod.rs",
            "crates/roomia-core/src/vault/mod.rs",
            "crates/alpha/src/mod.rs",
            "crates/beta/src/mod.rs",
        ];
        let names = disambiguate(&tracked);
        let title = |path: &str| names.titles[path].as_str();
        assert_eq!(title(tracked[0]), "mod.rs (providers)");
        assert_eq!(title(tracked[1]), "mod.rs (codex)");
        assert_eq!(title(tracked[2]), "mod.rs (vault)");
        assert_eq!(title(tracked[3]), "mod.rs (alpha)");
        assert_eq!(title(tracked[4]), "mod.rs (beta)");

        // No single folder tells `a/x` from both `a/y` and `b/x`.
        let names = disambiguate(&["a/x/mod.rs", "a/y/mod.rs", "b/x/mod.rs"]);
        assert_eq!(names.titles["a/x/mod.rs"], "mod.rs (a › x)");
        assert_eq!(names.titles["a/y/mod.rs"], "mod.rs (y)");
        assert_eq!(names.titles["b/x/mod.rs"], "mod.rs (b)");
        let unique: std::collections::BTreeSet<_> = names.titles.values().collect();
        assert_eq!(unique.len(), 3);
    }

    #[test]
    fn title_for_removes_forbidden_characters() {
        assert_eq!(
            title_for(
                Kind::Problem,
                &Source::Name("Merge fails: [lock] #held ^up | \\ again.")
            ),
            "Merge fails lock held up again"
        );
        assert_eq!(
            title_for(
                Kind::Decision,
                &Source::Name("Jobs report in the final reply")
            ),
            "Jobs report in the final reply"
        );
        assert_eq!(clean_title(".hidden\tname"), "hidden name");
        assert_eq!(clean_title("roomia-core/vault"), "roomia-core › vault");
        assert_eq!(
            title_for(
                Kind::Module,
                &Source::Module {
                    krate: "roomia-cli",
                    folder: "providers/codex/",
                }
            ),
            "roomia-cli › providers › codex"
        );
        assert_eq!(
            title_for(
                Kind::File,
                &Source::File {
                    path: "docs/a#b:c.md",
                    tracked: &[],
                }
            ),
            "abc.md"
        );
    }

    #[test]
    fn title_for_other_kinds_follows_the_naming_table() {
        assert_eq!(
            title_for(
                Kind::Command,
                &Source::Command("roomia vault lint --strict PATH")
            ),
            "roomia vault lint"
        );
        assert_eq!(
            title_for(
                Kind::Command,
                &Source::Command("roomia note new TYPE SUMMARY")
            ),
            "roomia note new"
        );
        assert_eq!(
            title_for(Kind::Command, &Source::Command("job_result")),
            "job_result"
        );
        assert_eq!(
            title_for(
                Kind::Setting,
                &Source::Setting {
                    table: "[merge]",
                    file: "room.toml",
                }
            ),
            "merge (room.toml)"
        );
        assert_eq!(
            title_for(
                Kind::Screen,
                &Source::Screen {
                    label: "Memory",
                    dialog: false,
                }
            ),
            "Memory tab"
        );
        assert_eq!(
            title_for(
                Kind::Screen,
                &Source::Screen {
                    label: "Quota approval dialog",
                    dialog: true,
                }
            ),
            "Quota approval dialog"
        );
        assert_eq!(
            title_for(Kind::Concept, &Source::Name("merge queue")),
            "Merge queue"
        );
        assert_eq!(
            title_for(
                Kind::Session,
                &Source::Job {
                    id: "fv52c",
                    date: "2026-12-06",
                }
            ),
            "Job fv52c (2026-12-06)"
        );
        assert_eq!(
            title_for(
                Kind::Session,
                &Source::Leader {
                    number: 14,
                    date: "2026-12-06",
                }
            ),
            "Session 14 (2026-12-06)"
        );
        assert_eq!(
            title_for(Kind::Day, &Source::Day("2026-12-06")),
            "2026-12-06"
        );
        assert_eq!(session_folder("2026-12-06"), "sessions/2026-12");
    }

    #[test]
    fn old_types_read_as_new_kinds() {
        assert_eq!(Kind::parse("trap"), Some(Kind::Problem));
        assert_eq!(legacy("trap").and_then(|old| old.status), Some("resolved"));
        assert_eq!(Kind::parse("issue"), Some(Kind::Problem));
        assert_eq!(legacy("issue").and_then(|old| old.status), Some("open"));
        assert_eq!(Kind::parse("rule"), Some(Kind::Decision));
        assert_eq!(legacy("rule").and_then(|old| old.scope), Some("room"));
        assert_eq!(Kind::parse("how"), Some(Kind::Concept));
        assert_eq!(Kind::parse("tool"), Some(Kind::Command));
        assert_eq!(Kind::parse("nonsense"), None);
        for kind in Kind::ALL {
            assert_eq!(Kind::parse(kind.name()), Some(kind));
            assert!(legacy(kind.name()).is_none());
        }
    }

    #[test]
    fn note_new_files_new_kinds_by_title_and_old_ones_by_slug() {
        use crate::vault::{
            NewNote, NoteActor, Vault,
            note::{Note, NoteType},
        };

        let dir = tempfile::tempdir().expect("temporary folder");
        let workspace = roomia_platform::fs::canonicalize(dir.path()).expect("canonical folder");
        let room = workspace.join(".roomia");
        std::fs::create_dir_all(&room).expect("room folder");
        let vault = Vault::init(&room, &workspace).expect("vault init");
        for folder in crate::vault::FOLDERS {
            assert!(vault.root().join(folder).is_dir(), "{folder}");
        }
        let file = |kind, summary, title, aliases: &[&str]| {
            vault.new_note_with(
                NoteActor::Leader("leader"),
                &NewNote {
                    kind,
                    summary,
                    paths: None,
                    scope: None,
                    title,
                    aliases: aliases.iter().map(|alias| (*alias).to_owned()).collect(),
                },
            )
        };
        let read = |path: &std::path::Path| {
            Note::parse(&std::fs::read_to_string(path).expect("filed note"))
        };

        let concept = file(
            NoteType::Concept,
            "The queue that lands finished jobs one at a time.",
            Some("merge queue"),
            &["merge lock", "queue"],
        )
        .expect("concept filed")
        .expect("vault exists");
        assert!(concept.ends_with("concepts/Merge queue.md"), "{concept:?}");
        let note = read(&concept);
        assert_eq!(note.kind(), Some(Kind::Concept));
        assert_eq!(note.aliases(), ["merge lock", "queue"]);
        assert_eq!(note.status(), Some("stub"));
        assert_eq!(note.field("title"), None);

        let problem = file(NoteType::Problem, "Draft rejected: sandbox", None, &[])
            .expect("problem filed")
            .expect("vault exists");
        assert!(
            problem.ends_with("problems/Draft rejected sandbox.md"),
            "{problem:?}"
        );
        assert_eq!(read(&problem).status(), Some("open"));

        let tool = NoteType::parse("tool").expect("tool parses");
        assert_eq!(tool, NoteType::Command);
        let command = file(
            tool,
            "Checks the vault.",
            Some("roomia vault lint --strict"),
            &[],
        )
        .expect("command filed")
        .expect("vault exists");
        assert!(
            command.ends_with("commands/roomia vault lint.md"),
            "{command:?}"
        );
        let error = file(NoteType::Setting, "Merge settings.", None, &[])
            .expect_err("a setting needs a title");
        assert!(error.to_string().contains("--title"), "{error}");

        let trap = file(NoteType::Trap, "Hold no lock across merge", None, &[])
            .expect("trap filed")
            .expect("vault exists");
        assert!(
            trap.ends_with("knowledge/hold-no-lock-across-merge.md"),
            "{trap:?}"
        );
        let trap = read(&trap);
        assert_eq!(trap.note_type(), Some("trap"));
        assert_eq!(
            trap.kind(),
            Some(Kind::Problem),
            "an old trap reads as a problem"
        );
    }

    #[test]
    fn kinds_have_folders_sections_and_properties() {
        let folders: Vec<&str> = Kind::ALL.iter().map(|kind| kind.folder()).collect();
        assert_eq!(
            folders,
            [
                "files",
                "modules",
                "commands",
                "settings",
                "screens",
                "programs",
                "agents",
                "concepts",
                "decisions",
                "problems",
                "sessions",
                "bulletin",
                ""
            ]
        );
        assert_eq!(Kind::Decision.initial_status(), Some("proposed"));
        assert_eq!(Kind::Problem.initial_status(), Some("open"));
        assert_eq!(Kind::Concept.initial_status(), Some("stub"));
        assert_eq!(Kind::Session.initial_status(), None);
        let concept = Kind::Concept.required_properties();
        assert!(concept.contains(&"verified_by") && concept.contains(&"sources"));
        let session = Kind::Session.required_properties();
        assert!(!session.contains(&"status") && session.contains(&"report"));
        assert!(!Kind::Decision.required_properties().contains(&"scope"));
        assert!(
            Kind::File
                .sections()
                .iter()
                .any(|section| section.name == "Imported by" && section.generated)
        );
        assert_eq!(Kind::Problem.sections()[0].name, "Symptom");
    }
}
