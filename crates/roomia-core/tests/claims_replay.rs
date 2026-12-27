//! Replays this repository's history against the claim check (Gate C: at most 1% wrong).
//!
//! Lines are quoted with `Vault::quote` at old first-parent commits and checked with
//! `Vault::check_claims` at later ones, in a throwaway clone. Git alone judges each verdict:
//!
//! - diff: the hunks of `git diff` between the old and the new blob (renames as `git diff -M`
//!   finds them) say whether every quoted line survived untouched, side by side, and where.
//! - A `Current` verdict is right when the diff puts the lines at that very place. When it does
//!   not (a diff shows a move as a removal plus an addition), `git blame -M -C` decides: right
//!   when each quoted line with words has the same origin (commit, file, line) at the old place
//!   and at the reported one. Every other `Current` is wrong, and is listed to be read by hand.
//! - A `NeedsLook` verdict is a false alarm when the diff says the lines survived untouched in
//!   their own file. They are counted by reason and do not fail the gate: lines that changed
//!   symbol or gained a copy need a look by design.
//!
//! Renames are the one thing the judge and the check both take from `git diff -M`.
//! Three in four claims come from files that changed afterwards, so alarms are more frequent
//! here than for claims picked evenly.
//!
//! The report: `cargo test -p roomia-core --test claims_replay -- --nocapture`.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fmt::Write as _,
    fs,
    path::Path,
    process::{Command, Stdio},
};

use roomia_core::vault::{
    Vault,
    claims::{Claim, Evidence, Place, Reason, Verdict},
};

/// The newest commit replayed. Pinned so that the sample, and so the result, stays the same.
const TIP: &str = "077f546c4003f8c1cb3520c98a63bd58c66a9a6e";
/// First-parent commits behind [`TIP`] at which claims are quoted.
const AGES: [usize; 8] = [10, 25, 50, 100, 200, 350, 500, 700];
/// Commits after the quote at which each claim is checked, besides [`TIP`] itself.
const STEPS: [usize; 3] = [1, 10, 50];
const CLAIMS_PER_COMMIT: usize = 40;
/// The longest sampled excerpt.
const SAMPLED_LINES: usize = 8;
/// Fewer `Current` verdicts than this would make 1% meaningless.
const FEWEST_CURRENT: usize = 100;

#[test]
fn replayed_history_attaches_at_most_one_claim_in_a_hundred_to_the_wrong_place() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    if let Some(why) = cannot_replay(&root) {
        eprintln!("skipped: {why}");
        return;
    }
    let scratch = Path::new(env!("CARGO_TARGET_TMPDIR"));
    fs::create_dir_all(scratch).expect("scratch folder");
    let dir = tempfile::Builder::new()
        .prefix("claims-replay-")
        .tempdir_in(scratch)
        .expect("temporary folder");
    let base = roomia_platform::fs::canonicalize(dir.path()).expect("canonical folder");
    let repo = base.join("repo");
    let cloned = command(&root, false)
        .args(["clone", "--quiet", "--shared", "--no-checkout", "."])
        .arg(&repo)
        .status()
        .expect("run git");
    assert!(cloned.success(), "could not clone the repository");

    let listed = git(&repo, &["rev-list", "--first-parent", TIP]);
    let history: Vec<&str> = listed.lines().collect();
    let vault = Vault::at(&base.join("room"), &repo);
    let (claims, refused) = quote_claims(&vault, &repo, &history);
    if claims.is_empty() {
        eprintln!("skipped: the history before {TIP} is too short");
        return;
    }

    // Which claims are checked at which commit, so that each commit is checked out once.
    let mut plan: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (index, (age, _)) in claims.iter().enumerate() {
        let later: BTreeSet<usize> = STEPS
            .iter()
            .filter_map(|step| age.checked_sub(*step))
            .chain([0])
            .collect();
        for new in later {
            plan.entry(new).or_default().push(index);
        }
    }

    let mut tally = Tally::default();
    for (at, due) in plan {
        let new = history[at];
        checkout(&repo, new);
        let batch: Vec<Claim> = due.iter().map(|index| claims[*index].1.clone()).collect();
        let checks = vault.check_claims(&batch);
        let mut renamed = HashMap::new();
        for (check, index) in checks.iter().zip(due) {
            let (age, claim) = &claims[index];
            let evidence = &claim.evidence[0];
            let old = history[*age];
            let moved: &HashMap<String, Option<String>> = renamed
                .entry(*age)
                .or_insert_with(|| renames(&repo, old, new));
            let kept = kept_at(&repo, old, new, evidence, moved);
            tally.checks += 1;
            tally.untouched += usize::from(kept.is_some());
            match &check.evidence[0].verdict {
                Verdict::Current(place) => {
                    if kept.as_ref() == Some(place) {
                        tally.by_diff += 1;
                    } else if same_origin(&repo, old, new, evidence, place) {
                        tally.by_blame += 1;
                    } else {
                        let diff = kept.map_or_else(
                            || "changed or removed them".to_owned(),
                            |kept| format!("puts them at {kept}"),
                        );
                        tally.wrong.push(format!(
                            "{}:{} quoted at {old:.10}, current at {place} in {new:.10}; \
                             git diff {diff}\n{}",
                            evidence.file, evidence.line, evidence.excerpt
                        ));
                    }
                }
                Verdict::NeedsLook(reason) => {
                    let (alarms, false_alarms) = tally.alarms.entry(kind(reason)).or_default();
                    *alarms += 1;
                    *false_alarms += usize::from(kept.is_some());
                }
            }
        }
    }

    let current = tally.current();
    let report = tally.report(claims.len(), refused);
    eprintln!("{report}");
    assert!(current >= FEWEST_CURRENT, "too few cases\n{report}");
    assert!(
        tally.wrong.len() * 100 <= current,
        "over 1% wrong\n{report}"
    );
}

#[test]
fn a_range_is_followed_through_diff_hunks_only_while_untouched() {
    // Two lines added at the top, one line removed after line 20.
    let hunks = [(0, 0, 2), (21, 1, 0)];
    assert_eq!(map_range(&hunks, 5, 8), Some(7));
    assert_eq!(map_range(&hunks, 25, 26), Some(26));
    assert_eq!(map_range(&hunks, 20, 21), None);
    // An insertion after line 6 splits 5..=8 but not 3..=6 or 7..=8.
    let inserted = [(6, 0, 3)];
    assert_eq!(map_range(&inserted, 5, 8), None);
    assert_eq!(map_range(&inserted, 3, 6), Some(3));
    assert_eq!(map_range(&inserted, 7, 8), Some(10));
}

#[derive(Default)]
struct Tally {
    checks: usize,
    /// Checks whose lines the diff says survived untouched.
    untouched: usize,
    by_diff: usize,
    by_blame: usize,
    wrong: Vec<String>,
    /// Per reason: verdicts, and how many of them were false alarms.
    alarms: BTreeMap<&'static str, (usize, usize)>,
}

impl Tally {
    fn current(&self) -> usize {
        self.by_diff + self.by_blame + self.wrong.len()
    }

    fn report(&self, claims: usize, refused: usize) -> String {
        let current = self.current();
        let wrong = self.wrong.len();
        let false_alarms: usize = self.alarms.values().map(|(_, wrongly)| wrongly).sum();
        let mut out = format!(
            "claims: {claims} quoted, {refused} quotes refused\n\
             checks: {}, of which git diff says {} kept their lines untouched\n\
             current: {current}: right by diff {}, right by blame {}, wrong {wrong} ({:.2}%)\n\
             needs a look: {}, false alarms {false_alarms} ({:.2}% of untouched)\n",
            self.checks,
            self.untouched,
            self.by_diff,
            self.by_blame,
            percent(wrong, current),
            self.checks - current,
            percent(false_alarms, self.untouched),
        );
        for (reason, (alarms, false_alarms)) in &self.alarms {
            let _ = writeln!(out, "  {reason}: {alarms}, false alarms {false_alarms}");
        }
        for case in &self.wrong {
            let _ = writeln!(out, "wrong: {case}");
        }
        out
    }
}

fn percent(part: usize, whole: usize) -> f64 {
    part as f64 * 100.0 / whole.max(1) as f64
}

fn kind(reason: &Reason) -> &'static str {
    match reason {
        Reason::RecordEdited => "record edited",
        Reason::FileGone => "file gone",
        Reason::Changed { .. } => "changed",
        Reason::Moved(_) => "moved to another file",
        Reason::OtherSymbol { .. } => "other symbol",
        Reason::Ambiguous { .. } => "several copies",
        Reason::Unparsed { .. } => "file does not parse",
    }
}

/// Why this checkout has no history to replay, if it has none.
fn cannot_replay(root: &Path) -> Option<String> {
    let ask = |args: &[&str]| {
        let out = command(root, false)
            .args(args)
            .stderr(Stdio::null())
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
    };
    match ask(&["rev-parse", "--is-shallow-repository"]).as_deref() {
        Some("false") => {}
        Some("true") => return Some("this is a shallow clone".to_owned()),
        _ => return Some("this is not a git checkout git can read".to_owned()),
    }
    if ask(&["cat-file", "-t", TIP]).as_deref() != Some("commit") {
        return Some(format!("commit {TIP} is not in this repository"));
    }
    None
}

/// Git in `dir`; `isolated` leaves out the configuration of the user and the system.
fn command(dir: &Path, isolated: bool) -> Command {
    let mut git = roomia_platform::programs::git();
    git.current_dir(dir)
        .stdin(Stdio::null())
        .args(["-c", "core.quotePath=false", "-c", "color.ui=false"]);
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_NAMESPACE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    ] {
        git.env_remove(key);
    }
    if isolated {
        git.env("GIT_CONFIG_GLOBAL", roomia_platform::dirs::null_device())
            .env("GIT_CONFIG_NOSYSTEM", "1");
    }
    git
}

/// The output of a git command in the clone, which must succeed.
fn git(repo: &Path, args: &[&str]) -> String {
    let out = command(repo, true).args(args).output().expect("run git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn checkout(repo: &Path, commit: &str) {
    git(
        repo,
        &["checkout", "--quiet", "--force", "--detach", commit],
    );
}

/// A fixed pseudo-random sequence (xorshift), so that every run takes the same sample.
struct Sequence(u64);

impl Sequence {
    fn below(&mut self, bound: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % bound as u64) as usize
    }
}

fn is_sampled(path: &str) -> bool {
    [".rs", ".md", ".toml", ".sh", ".ps1", ".yml"]
        .iter()
        .any(|extension| path.ends_with(extension))
}

fn paths(listing: &str) -> Vec<String> {
    listing
        .split('\0')
        .filter(|path| is_sampled(path))
        .map(str::to_owned)
        .collect()
}

/// Claims quoted at each of [`AGES`], with the age; and how many quotes were refused.
fn quote_claims(vault: &Vault, repo: &Path, history: &[&str]) -> (Vec<(usize, Claim)>, usize) {
    let mut sequence = Sequence(0x9e37_79b9_7f4a_7c15);
    let mut claims = Vec::new();
    let mut refused = 0;
    for age in AGES.into_iter().filter(|age| *age < history.len()) {
        let old = history[age];
        checkout(repo, old);
        let all = paths(&git(repo, &["ls-tree", "-r", "-z", "--name-only", old]));
        let since = paths(&git(
            repo,
            &["diff", "-z", "--name-only", "--no-renames", old, TIP],
        ));
        let present: BTreeSet<&String> = all.iter().collect();
        let changed: Vec<String> = since
            .into_iter()
            .filter(|path| present.contains(path))
            .collect();
        if all.is_empty() {
            continue;
        }
        let mut taken = 0;
        for _ in 0..CLAIMS_PER_COMMIT * 4 {
            if taken == CLAIMS_PER_COMMIT {
                break;
            }
            let pool = if !changed.is_empty() && sequence.below(4) != 0 {
                &changed
            } else {
                &all
            };
            let file = &pool[sequence.below(pool.len())];
            let Ok(text) = fs::read_to_string(repo.join(file)) else {
                continue;
            };
            let lines = text.lines().count();
            if lines == 0 {
                continue;
            }
            let first = 1 + sequence.below(lines);
            let last = lines.min(first + sequence.below(SAMPLED_LINES));
            let Ok(evidence) = vault.quote(file, first, last) else {
                refused += 1;
                continue;
            };
            let claim = Claim {
                id: claims.len().to_string(),
                text: "replayed".to_owned(),
                writer: "replay".to_owned(),
                job: None,
                created: "2026-12-27".to_owned(),
                evidence: vec![evidence],
            };
            claims.push((age, claim));
            taken += 1;
        }
    }
    (claims, refused)
}

/// Old path to new for renamed files, and to nothing for deleted ones.
fn renames(repo: &Path, old: &str, new: &str) -> HashMap<String, Option<String>> {
    let listing = git(repo, &["diff", "-z", "-M", "--name-status", old, new]);
    let mut tokens = listing.split('\0').filter(|token| !token.is_empty());
    let mut moved = HashMap::new();
    while let Some(status) = tokens.next() {
        let from = tokens.next().expect("a path after the status").to_owned();
        if status.starts_with('R') {
            let to = tokens.next().expect("the new path of a rename").to_owned();
            moved.insert(from, Some(to));
        } else if status.starts_with('D') {
            moved.insert(from, None);
        }
    }
    moved
}

/// Where the diff says the quoted lines are at `new`, when it says none of them was touched.
fn kept_at(
    repo: &Path,
    old: &str,
    new: &str,
    evidence: &Evidence,
    moved: &HashMap<String, Option<String>>,
) -> Option<Place> {
    let file = match moved.get(&evidence.file) {
        Some(to) => to.clone()?,
        None => evidence.file.clone(),
    };
    let diff = git(
        repo,
        &[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--text",
            "--diff-algorithm=histogram",
            "--unified=0",
            &format!("{old}:{}", evidence.file),
            &format!("{new}:{file}"),
        ],
    );
    let hunks: Vec<(usize, usize, usize)> = diff.lines().filter_map(hunk).collect();
    let last = evidence.line + evidence.excerpt.lines().count() - 1;
    let line = map_range(&hunks, evidence.line, last)?;
    Some(Place { file, line })
}

/// The old start, old length and new length of an `@@ -a,b +c,d @@` line.
fn hunk(line: &str) -> Option<(usize, usize, usize)> {
    let mut fields = line.strip_prefix("@@ -")?.split(' ');
    let number = |text: &str| text.parse::<usize>().ok();
    let span = |field: &str| {
        let (start, length) = field.split_once(',').unwrap_or((field, "1"));
        Some((number(start)?, number(length)?))
    };
    let (start, removed) = span(fields.next()?)?;
    let (_, added) = span(fields.next()?.strip_prefix('+')?)?;
    Some((start, removed, added))
}

/// The new number of line `first`, when lines `first..=last` are untouched and still adjacent.
/// A hunk that only adds starts at the line it adds after.
fn map_range(hunks: &[(usize, usize, usize)], first: usize, last: usize) -> Option<usize> {
    let mut shift = 0;
    for &(start, removed, added) in hunks {
        let before = if removed == 0 {
            start < first
        } else {
            start + removed <= first
        };
        let after = if removed == 0 {
            start >= last
        } else {
            start > last
        };
        if before {
            shift += added as isize - removed as isize;
        } else if !after {
            return None;
        }
    }
    first.checked_add_signed(shift)
}

/// Whether blame traces the quoted lines and those at `place` to the same origin, line by line.
/// Lines without words (blank, a lone brace) are not compared.
fn same_origin(repo: &Path, old: &str, new: &str, evidence: &Evidence, place: &Place) -> bool {
    let count = evidence.excerpt.lines().count();
    let before = origins(repo, old, &evidence.file, evidence.line, count);
    let after = origins(repo, new, &place.file, place.line, count);
    before.len() == count
        && after.len() == count
        && evidence
            .excerpt
            .lines()
            .zip(before.iter().zip(&after))
            .filter(|(line, _)| line.contains(char::is_alphanumeric))
            .all(|(_, (before, after))| before == after)
}

/// For each of `count` lines from `first`: the commit, file and line blame says it comes from.
fn origins(
    repo: &Path,
    commit: &str,
    file: &str,
    first: usize,
    count: usize,
) -> Vec<(String, String, String)> {
    let range = format!("{first},+{count}");
    let blame = git(
        repo,
        &[
            "blame",
            "--line-porcelain",
            "-M1",
            "-C1",
            "-L",
            &range,
            commit,
            "--",
            file,
        ],
    );
    let mut found = Vec::new();
    let mut header: Option<(String, String)> = None;
    let mut name = String::new();
    for line in blame.lines() {
        if line.starts_with('\t') {
            if let Some((commit, number)) = header.take() {
                found.push((commit, name.clone(), number));
            }
        } else if header.is_none() {
            let mut fields = line.split(' ');
            header = fields
                .next()
                .zip(fields.next())
                .map(|(commit, number)| (commit.to_owned(), number.to_owned()));
        } else if let Some(path) = line.strip_prefix("filename ") {
            path.clone_into(&mut name);
        }
    }
    found
}
