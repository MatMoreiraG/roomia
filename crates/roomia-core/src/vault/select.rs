//! The facts a job is given: the stored claims that serve its task and still hold in its own
//! checkout, in at most [`FACT_TOKENS`]. No model is involved and no wiki page is read.
//!
//! A claim serves a task when the task, or the paths declared for it, name a file that holds its
//! lines or a folder above one, or when the task names the item that holds them. Words the claim's
//! text shares with the task do not count: an unrelated task gets nothing. A claim that needs a
//! look is left out, never passed on with a mark.

use std::{collections::BTreeSet, path::Path};

use anyhow::{Context, Result};

use super::{
    Vault,
    claims::{Claim, Place, Verdict},
    index,
    retrieve::{extract_paths, has_whole_word},
    write::single_line,
};
use crate::contract::prompt_tokens;

/// The most tokens the facts of one call take, header included.
pub const FACT_TOKENS: u64 = 480;

const HEADER: &str = "Facts about this code, checked against your checkout:";
/// Added to the rank of a claim whose item the task names: above any match by path alone.
const NAMED: u8 = 4;

/// One claim chosen for a call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fact {
    /// The claim's id.
    pub id: String,
    pub text: String,
    /// Where its evidence is now, in the checkout.
    pub places: Vec<Place>,
}

impl Fact {
    fn line(&self) -> String {
        let places: Vec<String> = self.places.iter().map(Place::to_string).collect();
        format!("- {} ({})", self.text, places.join(", "))
    }
}

/// The facts of one call, best first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Selection {
    pub facts: Vec<Fact>,
    /// The block for the prompt; empty when nothing was chosen.
    pub text: String,
}

impl Vault {
    /// Chooses the facts for a call about `task` and the declared `paths`, relative to the
    /// workspace. `checkout` is the folder the job sees in the workspace's place: claims are read
    /// from this vault and checked there.
    ///
    /// The same claims, files and request give the same selection. A claim too long for the room
    /// left is skipped, so a shorter one ranked below it can still go in.
    pub fn select_facts(&self, checkout: &Path, task: &str, paths: &[String]) -> Result<Selection> {
        let claims = self.claims()?.claims;
        if claims.is_empty() {
            return Ok(Selection::default());
        }
        let room = self.root.parent().context("the vault has no room folder")?;
        let checks = Vault::at(room, checkout)
            .fenced(self.fence.clone())
            .check_claims(&claims);

        let wanted: BTreeSet<String> = paths
            .iter()
            .cloned()
            .chain(extract_paths(task, checkout))
            .chain(extract_paths(task, &self.workspace))
            .filter_map(|path| index::normalize(path.trim()))
            .filter(|path| !path.is_empty())
            .collect();

        let mut ranked: Vec<(u8, &Claim, Vec<Place>)> = claims
            .iter()
            .zip(&checks)
            .filter(|(_, check)| check.is_current())
            .filter_map(|(claim, check)| {
                let places: Vec<Place> = check
                    .evidence
                    .iter()
                    .filter_map(|evidence| match &evidence.verdict {
                        Verdict::Current(place) => Some(place.clone()),
                        Verdict::NeedsLook(_) => None,
                    })
                    .collect();
                let by_path = places
                    .iter()
                    .flat_map(|place| {
                        wanted.iter().map(move |path| closeness(&place.file, path))
                    })
                    .max()
                    .unwrap_or(0);
                let named = claim
                    .evidence
                    .iter()
                    .filter_map(|evidence| evidence.symbol.as_deref())
                    .any(|symbol| names(task, symbol));
                let rank = by_path + if named { NAMED } else { 0 };
                (rank > 0).then_some((rank, claim, places))
            })
            .collect();
        // Best match first, then the newest claim; the id settles the rest.
        ranked.sort_by(|(rank, claim, _), (other_rank, other, _)| {
            other_rank
                .cmp(rank)
                .then_with(|| other.created.cmp(&claim.created))
                .then_with(|| claim.id.cmp(&other.id))
        });

        let mut selection = Selection::default();
        let mut said = BTreeSet::new();
        for (_, claim, places) in ranked {
            let fact = Fact {
                id: claim.id.clone(),
                text: single_line(&claim.text),
                places,
            };
            if said.contains(&fact.text) {
                continue;
            }
            let before = if selection.text.is_empty() {
                HEADER
            } else {
                &selection.text
            };
            let longer = format!("{before}\n{}", fact.line());
            if prompt_tokens(&longer) > FACT_TOKENS {
                continue;
            }
            said.insert(fact.text.clone());
            selection.text = longer;
            selection.facts.push(fact);
        }
        Ok(selection)
    }
}

/// How closely a path of the request points at `file`: the file itself (3), the end of its path
/// such as its name alone (2), a folder above it (1) or not at all (0).
fn closeness(file: &str, path: &str) -> u8 {
    let boundary = |rest: &str| rest.ends_with('/');
    if file == path {
        3
    } else if file.strip_suffix(path).is_some_and(boundary) {
        2
    } else if file
        .strip_prefix(path)
        .is_some_and(|rest| rest.starts_with('/'))
    {
        1
    } else {
        0
    }
}

/// Whether the task names `symbol`, whole or by its last part. A plain word such as `lock` or
/// `open` counts only between backticks.
fn names(task: &str, symbol: &str) -> bool {
    let last = symbol.rsplit("::").next().unwrap_or(symbol);
    [symbol, last].into_iter().any(|name| {
        task.contains(&format!("`{name}`"))
            || task.contains(&format!("`{name}()`"))
            || (looks_like_code(name) && has_whole_word(task, name))
    })
}

/// `a::b`, `snake_case` or `CamelCase`.
fn looks_like_code(name: &str) -> bool {
    name.contains("::")
        || name.contains('_')
        || (name.chars().skip(1).any(char::is_uppercase) && name.chars().any(char::is_lowercase))
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf};

    use tempfile::TempDir;

    use super::*;
    use crate::vault::NoteActor;

    const LOCK: &str = "pub fn hold_lock() {\n    let first = open();\n    wait(first);\n}\n";
    const OTHER: &str = "pub fn other() {\n    log_the_call();\n}\n";

    struct Fixture {
        _dir: TempDir,
        workspace: PathBuf,
        vault: Vault,
    }

    impl Fixture {
        /// A project without git, with `src/lock.rs`, `src/other.rs` and an empty vault.
        fn new() -> Self {
            let dir = tempfile::Builder::new()
                .prefix("roomia-select-")
                .tempdir()
                .expect("temporary folder");
            let workspace =
                roomia_platform::fs::canonicalize(dir.path()).expect("canonical folder");
            let room = workspace.join(".roomia");
            fs::create_dir_all(&room).expect("room");
            let vault = Vault::init(&room, &workspace).expect("vault init");
            write(&workspace, "src/lock.rs", LOCK);
            write(&workspace, "src/other.rs", OTHER);
            Self {
                _dir: dir,
                workspace,
                vault,
            }
        }

        fn claim(&self, text: &str, file: &str) -> String {
            let evidence = self.vault.quote(file, 2, 2).expect("quote");
            let actor = NoteActor::Agent {
                writer: "claude2",
                job: "j4x9z",
            };
            let claim = self.vault.file_claim(actor, text, vec![evidence]);
            claim.expect("file claim").id
        }

        fn select(&self, task: &str, paths: &[&str]) -> Selection {
            let paths: Vec<String> = paths.iter().map(|path| (*path).to_owned()).collect();
            self.vault
                .select_facts(&self.workspace, task, &paths)
                .expect("select")
        }
    }

    fn write(root: &Path, rel: &str, body: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().expect("parent")).expect("folders");
        fs::write(path, body).expect("write");
    }

    fn ids(selection: &Selection) -> Vec<&str> {
        selection
            .facts
            .iter()
            .map(|fact| fact.id.as_str())
            .collect()
    }

    #[test]
    fn paths_and_named_items_choose_and_an_unrelated_task_gets_nothing() {
        let fixture = Fixture::new();
        let lock = fixture.claim("Opening comes first", "src/lock.rs");
        let other = fixture.claim("Calls are logged", "src/other.rs");

        let chosen = fixture.select("Fix src/lock.rs:2.", &[]);
        assert_eq!(ids(&chosen), [&lock]);
        assert_eq!(
            chosen.text,
            "Facts about this code, checked against your checkout:\n\
             - Opening comes first (src/lock.rs:2)"
        );
        assert_eq!(ids(&fixture.select("Read other.rs", &[])), [&other]);
        // Equal matches go by id.
        assert_eq!(ids(&fixture.select("Tidy up", &["src/"])), [&other, &lock]);
        assert_eq!(
            ids(&fixture.select("Why does hold_lock wait?", &[])),
            [&lock]
        );
        assert_eq!(ids(&fixture.select("Change `other`", &[])), [&other]);
        // A named item outranks a declared folder.
        let both = fixture.select("Change hold_lock", &["src"]);
        assert_eq!(ids(&both), [&lock, &other]);

        // Words shared with the claim, or a plain word that is also an item, choose nothing.
        let none = fixture.select("Count the calls logged by the other opening", &["docs/"]);
        assert_eq!(none, Selection::default());
    }

    #[test]
    fn claims_are_checked_in_the_checkout_and_stale_ones_left_out() {
        let fixture = Fixture::new();
        let lock = fixture.claim("Opening comes first", "src/lock.rs");
        let other = fixture.claim("Calls are logged", "src/other.rs");
        let copy = tempfile::tempdir().expect("checkout");
        write(copy.path(), "src/lock.rs", &format!("// Above.\n{LOCK}"));
        write(
            copy.path(),
            "src/other.rs",
            &OTHER.replace("log_the", "skip_the"),
        );
        let paths = ["src".to_owned()];
        let select = || {
            fixture
                .vault
                .select_facts(copy.path(), "Tidy up", &paths)
                .expect("select")
        };

        let chosen = select();
        assert_eq!(ids(&chosen), [&lock]);
        assert_eq!(chosen.facts[0].places[0].line, 3);
        assert!(!chosen.text.contains("logged"), "{}", chosen.text);
        // The workspace itself did not change.
        assert_eq!(ids(&fixture.select("Tidy up", &["src"])), [&other, &lock]);

        write(copy.path(), "src/lock.rs", "// Nothing left.\n");
        assert_eq!(select(), Selection::default());
    }

    #[test]
    fn the_facts_stay_within_the_limit_and_are_said_once() {
        let fixture = Fixture::new();
        for number in 0..8 {
            let text = format!("Fact {number} {}", "word ".repeat(80));
            fixture.claim(&text, "src/lock.rs");
        }
        fixture.claim("Short", "src/other.rs");
        fixture.claim("Short", "src/other.rs");

        let chosen = fixture.select("Tidy up", &["src"]);
        assert!(prompt_tokens(&chosen.text) <= FACT_TOKENS);
        // Four long facts fit; the short one ranks last and still goes in, once.
        assert_eq!(chosen.facts.len(), 5, "{}", chosen.text);
        assert_eq!(chosen.facts[4].text, "Short");
        assert_eq!(fixture.select("Tidy up", &["src"]), chosen);
    }
}
