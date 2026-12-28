//! What the file of a file note affects: the files that import it, the tests that use it and
//! the commands a job runs for it, and the decisions, rules and problems tied or linked to it.
//! Read from the code as it is now, with no model. Nothing is executed.
//!
//! Only imports are seen, so an empty list means none was found, not that nothing uses the file.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};

use anyhow::{Context, Result};

use super::{
    Vault, cached_note_state, inventory, is_active_note, matches,
    note::Note,
    retrieve::is_room_rule,
    schema::Kind,
    stale::{Project, Staleness},
    superseded_stems, sync_cache_key,
};
use crate::{call_policy::RoomPolicy, room::Room, test_runner, trust};

/// Whether what a file note says about its file may still hold.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Look {
    Fresh,
    /// The note names no code, so nothing checks it.
    Untied,
    /// Changed less than what makes a note maybe outdated; the lines when git can count them.
    Little {
        lines: Option<usize>,
    },
    /// Changed enough to need a look.
    Changed {
        path: String,
        lines: Option<usize>,
    },
    /// What the note is anchored at is gone.
    Gone {
        path: String,
    },
    /// There is nothing to compare with.
    Unknown {
        path: String,
    },
}

/// A project file listed by [`Affects`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileRow {
    /// Relative to the workspace.
    pub file: String,
    /// The vault path of its file note, when it has one.
    pub note: Option<String>,
}

/// The answer of [`Vault::affects`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Affects {
    /// The note's file, relative to the workspace.
    pub file: String,
    pub look: Look,
    /// Files that import the file outside test code.
    pub users: Vec<FileRow>,
    /// How many more files import one of `users`.
    pub further: usize,
    /// The file holds tests of its own.
    pub tested_inside: bool,
    /// Test files that import the file, and files that import it only in `#[cfg(test)]` code.
    pub tests: Vec<FileRow>,
    /// The `[tests]` commands a job that changes the file is tested with.
    pub commands: Vec<String>,
    /// Without trust in the workspace, jobs land without running `commands`.
    pub trusted: bool,
    /// Vault paths of the decisions and problems tied or linking to the file.
    pub tied: Vec<String>,
    /// Vault paths of the standing room rules.
    pub room_rules: Vec<String>,
}

/// What the vault alone knows about a file note, read under its lock.
struct FromVault {
    file: String,
    look: Look,
    /// File notes by the file they are about.
    file_notes: BTreeMap<String, String>,
    tied: Vec<String>,
    room_rules: Vec<String>,
}

/// Who imports each file, by workspace path, and whether only its test-only code does.
type Importers = BTreeMap<String, BTreeMap<String, bool>>;

/// The importers of each workspace, with the project state they were read at.
static IMPORTERS: Mutex<BTreeMap<PathBuf, (String, Arc<Importers>)>> = Mutex::new(BTreeMap::new());

impl Vault {
    /// What the file of the file note at `note` (a path inside the vault) affects. `None` when
    /// that is not a file note naming a file.
    ///
    /// Reads every file of the project the first time, and again only when `HEAD` or the
    /// uncommitted changes differ: call it off any UI thread.
    pub fn affects(&self, note: &str) -> Result<Option<Affects>> {
        if !self.exists() {
            return Ok(None);
        }
        let Some(found) = self.affects_from_vault(note)? else {
            return Ok(None);
        };
        let room_path = self.root.parent().context("missing room directory")?;
        let importers = importers(&self.workspace, room_path)?;
        let none = BTreeMap::new();
        let direct = importers.get(&found.file).unwrap_or(&none);
        let row = |file: &String| FileRow {
            file: file.clone(),
            note: found.file_notes.get(file).cloned(),
        };
        let is_test = |(from, test_only): (&String, &bool)| *test_only || is_test_file(from);
        let (tests, users): (Vec<_>, Vec<_>) = direct
            .iter()
            .filter(|(from, _)| **from != found.file)
            .partition(|&entry| is_test(entry));
        let further = users
            .iter()
            .filter_map(|(user, _)| importers.get(*user))
            .flatten()
            .filter(|&(from, test_only)| {
                *from != found.file && !direct.contains_key(from) && !is_test((from, test_only))
            })
            .map(|(from, _)| from)
            .collect::<BTreeSet<_>>()
            .len();

        let room = Room::open(room_path)?;
        let policy = RoomPolicy::load(room.path())?;
        let (commands, _, _) = test_runner::plan_with_closure(
            &room,
            &policy.tests,
            &self.workspace,
            &[PathBuf::from(&found.file)],
        );
        let commands = commands
            .into_iter()
            .map(|cmd| {
                if cmd.folder.as_os_str().is_empty() {
                    cmd.command
                } else {
                    format!("{}/: {}", cmd.folder.display(), cmd.command)
                }
            })
            .collect();

        Ok(Some(Affects {
            look: found.look,
            users: users.into_iter().map(|(from, _)| row(from)).collect(),
            further,
            tested_inside: has_tests(&self.workspace.join(&found.file)),
            tests: tests.into_iter().map(|(from, _)| row(from)).collect(),
            commands,
            // An unreadable trust state counts as untrusted.
            trusted: trust::is_trusted(&room).unwrap_or(false),
            tied: found.tied,
            room_rules: found.room_rules,
            file: found.file,
        }))
    }

    fn affects_from_vault(&self, rel: &str) -> Result<Option<FromVault>> {
        let _lock = self.lock()?;
        let project = Project::open(&self.workspace);
        let mut index = self.load_index();
        let notes = self.scan(&mut index)?;
        let key = project.cache_key();
        sync_cache_key(&mut index, &project, &key);

        let Some(note) = notes
            .get(rel)
            .filter(|note| note.kind() == Some(Kind::File))
        else {
            return Ok(None);
        };
        let Some(entry) = index.notes.get(rel) else {
            return Ok(None);
        };
        let file_of = |rel: &str, note: &Note| {
            index
                .notes
                .get(rel)
                .and_then(|entry| {
                    entry
                        .anchors
                        .iter()
                        .find(|anchor| !anchor.folder && anchor.needle.is_none())
                })
                .map(|anchor| anchor.current_path().to_owned())
                .or_else(|| note.field("path").map(str::to_owned))
        };
        let Some(file) = file_of(rel, note) else {
            return Ok(None);
        };

        let stem_of = |rel: &str| {
            Path::new(rel)
                .file_stem()
                .and_then(OsStr::to_str)
                .map(str::to_lowercase)
        };
        let mut file_notes = BTreeMap::new();
        let mut other_aliases = BTreeSet::new();
        // The note names and file paths of the other file notes.
        let mut other_names = BTreeSet::new();
        for (other, note) in &notes {
            if note.kind() != Some(Kind::File) || note.status() == Some("removed") {
                continue;
            }
            let about = file_of(other, note);
            if other != rel {
                other_aliases.extend(note.aliases().into_iter().map(str::to_lowercase));
                other_names.extend(stem_of(other));
                other_names.extend(about.as_deref().map(str::to_lowercase));
            }
            if let Some(about) = about {
                file_notes.entry(about).or_insert_with(|| other.clone());
            }
        }
        // The names a link to this note may use. A name or alias another file note shares names
        // neither; the full path of the note or of its file always does.
        let mut names: BTreeSet<String> = note
            .aliases()
            .into_iter()
            .map(str::to_lowercase)
            .filter(|alias| !other_aliases.contains(alias))
            .chain(stem_of(rel))
            .filter(|name| !other_names.contains(name))
            .collect();
        names.insert(rel.trim_end_matches(".md").to_lowercase());
        names.insert(file.to_lowercase());

        let entry = entry.clone();
        let superseded = superseded_stems(&notes);
        let mut tied = Vec::new();
        let mut room_rules = Vec::new();
        for (other, note) in &notes {
            if !is_active_note(other, note, &superseded) {
                continue;
            }
            if is_room_rule(note) {
                room_rules.push(other.clone());
                continue;
            }
            if !matches!(note.kind(), Some(Kind::Decision | Kind::Problem)) {
                continue;
            }
            let anchored = index
                .notes
                .get(other)
                .is_some_and(|entry| matches(&entry.anchors, &file).is_some());
            let linking = note
                .links()
                .iter()
                .any(|link| names.contains(&link.to_lowercase()));
            if anchored || linking {
                tied.push(other.clone());
            }
        }

        let look = if entry.anchors.is_empty() {
            Look::Untied
        } else {
            let state = cached_note_state(&mut index.cache, &project, rel, &entry, &key);
            look_of(&project, &entry, state)
        };
        if index.cache.dirty {
            self.save_index(&index)?;
        }
        Ok(Some(FromVault {
            file,
            look,
            file_notes,
            tied,
            room_rules,
        }))
    }
}

/// `state` with the evidence for it, for a note with anchors.
fn look_of(project: &Project, entry: &super::index::Entry, state: Staleness) -> Look {
    if state == Staleness::Fresh {
        return Look::Fresh;
    }
    let (path, lines) = project.evidence(entry, state).unwrap_or_default();
    match state {
        Staleness::Fresh => Look::Fresh,
        Staleness::Drift => Look::Little { lines },
        Staleness::MaybeOutdated => Look::Changed { path, lines },
        Staleness::AnchorLost => Look::Gone { path },
        Staleness::Unknown => Look::Unknown { path },
    }
}

/// Who imports each file of `workspace` now, from a fresh inventory. Kept until `HEAD` or the
/// uncommitted changes differ; without git it is read every time.
fn importers(workspace: &Path, room: &Path) -> Result<Arc<Importers>> {
    let key = Project::open(workspace).cache_key();
    // Held while reading, so two askers read the project once.
    let mut kept = IMPORTERS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((at, found)) = kept.get(workspace)
        && key.as_ref() == Some(at)
    {
        return Ok(Arc::clone(found));
    }
    let inventory = inventory::collect(
        workspace,
        &inventory::Options {
            room: Some(room.to_owned()),
            ..inventory::Options::default()
        },
    )?;
    let found: Arc<Importers> = Arc::new(
        inventory
            .files
            .into_iter()
            .map(|file| {
                let test_only: BTreeSet<String> = file.test_only_importers.into_iter().collect();
                let from = file
                    .imported_by
                    .into_iter()
                    .map(|entry| {
                        let test_only = test_only.contains(&entry.from_file);
                        (entry.from_file, test_only)
                    })
                    .collect();
                (file.path, from)
            })
            .collect(),
    );
    match key {
        Some(key) => {
            kept.insert(workspace.to_owned(), (key, Arc::clone(&found)));
        }
        None => {
            kept.remove(workspace);
        }
    }
    Ok(found)
}

/// Whether `path` is a test file by the common naming habits.
fn is_test_file(path: &str) -> bool {
    let (folders, name) = path.rsplit_once('/').unwrap_or(("", path));
    let stem = name.split_once('.').map_or(name, |(stem, _)| stem);
    folders
        .split('/')
        .any(|folder| matches!(folder, "test" | "tests" | "__tests__"))
        || stem == "tests"
        || stem.ends_with("_test")
        || stem.ends_with("_tests")
        || (stem.starts_with("test_") && name.ends_with(".py"))
        || name.contains(".test.")
        || name.contains(".spec.")
}

/// Whether the Rust file at `path` has test functions (`#[test]`, `#[tokio::test]`...). A
/// `#[cfg(test)] mod tests;` alone does not count: those tests are in another file.
fn has_tests(path: &Path) -> bool {
    path.extension().is_some_and(|extension| extension == "rs")
        && fs::read_to_string(path).is_ok_and(|text| {
            text.lines().map(str::trim_start).any(|line| {
                line.starts_with("#[test]") || (line.starts_with("#[") && line.contains("::test"))
            })
        })
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use tempfile::TempDir;

    use super::*;
    use crate::state::test_state::StateHome;

    struct Fixture {
        _dir: TempDir,
        /// Keeps the test off the user's trust state.
        _state: (StateHome, TempDir),
        workspace: PathBuf,
        vault: Vault,
    }

    impl Fixture {
        fn new() -> Self {
            let home = crate::canonical_tempdir().expect("state folder");
            let state = StateHome::set(home.path().to_owned());
            let dir = tempfile::tempdir().expect("temporary folder");
            let workspace =
                roomia_platform::fs::canonicalize(dir.path()).expect("canonical folder");
            let room = workspace.join(".roomia");
            let fixture = Self {
                vault: Vault::at(&room, &workspace),
                workspace,
                _dir: dir,
                _state: (state, home),
            };
            fixture.write(".gitignore", ".roomia/\n");
            fixture.write(
                "Cargo.toml",
                "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            );
            fixture.write(
                "src/lib.rs",
                "pub mod core_thing;\npub mod far;\npub mod user;\n",
            );
            fixture.write(
                "src/core_thing.rs",
                "pub const LIMIT: usize = 20;\npub fn a() {}\npub fn b() {}\n\n\
                 #[cfg(test)]\nmod tests {\n    #[test]\n    fn it_runs() {}\n}\n",
            );
            fixture.write(
                "src/user.rs",
                "use crate::core_thing::a;\nuse crate::core_thing::b;\npub fn go() { a(); b() }\n",
            );
            fixture.write(
                "src/far.rs",
                "use crate::user::go;\npub fn far() { go() }\n",
            );
            fixture.write("tests/uses.rs", "use fixture::core_thing::a;\n");
            fixture.git(&["init", "--quiet", "--initial-branch=main"]);
            fixture.git(&["add", "--all"]);
            fixture.git(&["commit", "--quiet", "-m", "Start"]);
            let head = fixture.git(&["rev-parse", "HEAD"]);

            fs::create_dir_all(&room).expect("room");
            fs::write(
                room.join("room.toml"),
                format!(
                    "workspace = {:?}\n[tests]\ncommand = \"cargo test\"\n",
                    fixture.workspace
                ),
            )
            .expect("room.toml");
            fs::write(room.join("sessions.json"), "{}").expect("sessions");
            Vault::init(&room, &fixture.workspace).expect("vault init");
            for name in ["core_thing", "user"] {
                fixture.note(
                    &format!("files/{name}.rs.md"),
                    &format!(
                        "---\ntype: file\nsummary: {name}.rs\nwriter: roomia\ncreated: 2026-12-27\n\
                         path: src/{name}.rs\nchecked: {head}\npaths:\n  - src/{name}.rs\n---\nBody\n"
                    ),
                );
            }
            fixture.note(
                "decisions/Keep the limit.md",
                "---\ntype: decision\nsummary: Keep the limit\nwriter: claude\n\
                 created: 2026-12-27\nstatus: accepted\n---\nSee [[core_thing.rs]].\n",
            );
            fixture.note(
                "decisions/Ask first.md",
                "---\ntype: decision\nsummary: Ask first\nwriter: claude\ncreated: 2026-12-27\n\
                 status: accepted\nscope: room\n---\nAsk first.\n",
            );
            fixture
        }

        fn write(&self, rel: &str, body: &str) {
            let path = self.workspace.join(rel);
            fs::create_dir_all(path.parent().expect("parent")).expect("folders");
            fs::write(path, body).expect("write");
        }

        fn note(&self, rel: &str, body: &str) {
            let path = self.vault.root().join(rel);
            fs::create_dir_all(path.parent().expect("parent")).expect("folders");
            fs::write(path, body).expect("write note");
        }

        fn git(&self, args: &[&str]) -> String {
            let out = crate::test_git(&self.workspace)
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                    "-c",
                    "commit.gpgSign=false",
                ])
                .args(args)
                .output()
                .expect("run git");
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            super::super::text(&out.stdout)
        }

        fn affects(&self) -> Affects {
            self.vault
                .affects("files/core_thing.rs.md")
                .expect("affects")
                .expect("a file note")
        }
    }

    fn row(file: &str, note: Option<&str>) -> FileRow {
        FileRow {
            file: file.into(),
            note: note.map(str::to_owned),
        }
    }

    #[test]
    fn users_are_listed_once_and_test_files_apart() {
        let found = Fixture::new().affects();
        assert_eq!(found.file, "src/core_thing.rs");
        assert_eq!(found.look, Look::Fresh);
        assert_eq!(
            found.users,
            [row("src/user.rs", Some("files/user.rs.md"))]
        );
        assert_eq!(found.further, 1);
        assert!(found.tested_inside);
        assert_eq!(found.tests, [row("tests/uses.rs", None)]);
        assert_eq!(found.commands, ["cargo test"]);
        assert!(!found.trusted);
    }

    #[test]
    fn a_decision_with_no_paths_is_found_by_its_link() {
        let found = Fixture::new().affects();
        assert_eq!(found.tied, ["decisions/Keep the limit.md"]);
        assert_eq!(found.room_rules, ["decisions/Ask first.md"]);
    }

    #[test]
    fn same_named_files_are_told_apart_by_exact_path() {
        let fixture = Fixture::new();
        for folder in ["a", "b"] {
            fixture.write(&format!("src/{folder}/same.rs"), "pub fn same() {}\n");
            fixture.note(
                &format!("files/{folder}/same.rs.md"),
                &format!(
                    "---\ntype: file\nsummary: same.rs\nwriter: roomia\n\
                     path: src/{folder}/same.rs\n---\nBody\n"
                ),
            );
        }
        for (name, front, body) in [
            ("Anchored in a", "paths:\n  - src/a/same.rs\n", "Text."),
            ("Bare name", "", "See [[same.rs]]."),
            ("Note of a", "", "See [[files/a/same.rs]]."),
            ("Path of b", "", "See [[src/b/same.rs]]."),
        ] {
            fixture.note(
                &format!("decisions/{name}.md"),
                &format!(
                    "---\ntype: decision\nsummary: {name}\nwriter: claude\nstatus: accepted\n\
                     {front}---\n{body}\n"
                ),
            );
        }
        let tied = |note: &str| {
            fixture
                .vault
                .affects(note)
                .expect("affects")
                .expect("a file note")
                .tied
        };
        assert_eq!(
            tied("files/a/same.rs.md"),
            ["decisions/Anchored in a.md", "decisions/Note of a.md"]
        );
        assert_eq!(tied("files/b/same.rs.md"), ["decisions/Path of b.md"]);
    }

    #[test]
    fn imports_only_in_test_code_count_as_tests() {
        let fixture = Fixture::new();
        fixture.write(
            "src/lib.rs",
            "pub mod core_thing;\npub mod far;\npub mod user;\npub mod inline;\npub mod single;\n\
             pub mod whole;\npub mod mixed;\npub mod shared;\n",
        );
        for (name, body) in [
            // Imports `core_thing` in test code only, in the three ways it can be written.
            (
                "inline",
                "#[cfg(test)]\nmod tests {\n    use crate::core_thing::a;\n}\n",
            ),
            (
                "single",
                "#[cfg(all(test, unix))]\nuse crate::core_thing::a;\n",
            ),
            ("whole", "#![cfg(test)]\nuse crate::core_thing::a;\n"),
            // Also imports it in ordinary code.
            (
                "mixed",
                "use crate::core_thing::b;\n#[cfg(test)]\nmod tests {\n    \
                 use crate::core_thing::a;\n}\n",
            ),
            // Imports it under `cfg`s that an ordinary build can meet.
            (
                "shared",
                "#[cfg(any(test, unix))]\nuse crate::core_thing::a;\n\
                 #[cfg(not(test))]\nuse crate::core_thing::b;\n",
            ),
        ] {
            fixture.write(&format!("src/{name}.rs"), body);
        }
        // A second step through test code only does not count.
        fixture.write(
            "src/far.rs",
            "#[cfg(test)]\nmod tests {\n    use crate::user::go;\n}\n",
        );
        fixture.git(&["add", "--all"]);
        let found = fixture.affects();
        let files = |rows: &[FileRow]| rows.iter().map(|row| row.file.clone()).collect::<Vec<_>>();
        assert_eq!(
            files(&found.users),
            ["src/mixed.rs", "src/shared.rs", "src/user.rs"]
        );
        assert_eq!(
            files(&found.tests),
            [
                "src/inline.rs",
                "src/single.rs",
                "src/whole.rs",
                "tests/uses.rs"
            ]
        );
        assert_eq!(found.further, 0);
    }

    #[test]
    fn outside_edits_show_with_how_much_changed_and_new_users() {
        let fixture = Fixture::new();
        assert_eq!(fixture.affects().look, Look::Fresh);
        let file = fixture.workspace.join("src/core_thing.rs");
        let edited = fs::read_to_string(&file)
            .expect("read")
            .replace("LIMIT: usize = 20", "LIMIT: usize = 5");
        fs::write(&file, &edited).expect("edit");
        assert_eq!(fixture.affects().look, Look::Little { lines: Some(1) });

        let mut grown = edited;
        for number in 0..40 {
            let _ = writeln!(grown, "pub fn more_{number}() {{}}");
        }
        fs::write(&file, grown).expect("grow");
        fixture.write(
            "src/far.rs",
            "use crate::core_thing::a;\npub fn far() { a() }\n",
        );
        let found = fixture.affects();
        assert!(
            matches!(&found.look, Look::Changed { path, lines: Some(_) } if path == "src/core_thing.rs"),
            "{:?}",
            found.look
        );
        let users: Vec<&str> = found.users.iter().map(|row| row.file.as_str()).collect();
        assert_eq!(users, ["src/far.rs", "src/user.rs"]);
    }

    #[test]
    fn a_note_with_no_paths_is_untied_and_other_notes_have_no_answer() {
        let fixture = Fixture::new();
        fixture.note(
            "files/far.rs.md",
            "---\ntype: file\nsummary: far.rs\nwriter: roomia\npath: src/far.rs\n---\nBody\n",
        );
        let far = fixture
            .vault
            .affects("files/far.rs.md")
            .expect("affects")
            .expect("a file note");
        assert_eq!(far.look, Look::Untied);
        assert!(far.users.is_empty() && far.tests.is_empty() && !far.tested_inside);
        assert_eq!(
            fixture
                .vault
                .affects("decisions/Ask first.md")
                .expect("affects"),
            None
        );
    }

    #[test]
    fn test_files_are_told_by_name() {
        for path in [
            "tests/a.rs",
            "src/vault/tests.rs",
            "src/a_test.go",
            "web/a.spec.ts",
            "py/test_a.py",
        ] {
            assert!(is_test_file(path), "{path}");
        }
        for path in ["src/test_runner.rs", "src/latest.rs", "src/contest/a.rs"] {
            assert!(!is_test_file(path), "{path}");
        }
    }
}
