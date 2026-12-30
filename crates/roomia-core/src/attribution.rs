//! Which AI, if any, wrote a commit: the origin chain of the Project tab.
//!
//! The first [`OriginResolver`] answer wins: 1. trailer `Roomia-Job: <id>`, with `Roomia-Agent` and `Roomia-Model`
//! when present; 2. subject `Roomia chair job <id>` (with or without ` (staged changes)`); 3. subject
//! `Merge roomia chair job <id>`; 4. ancestry: reachable from a Roomia merge's second parent and not its first
//! (`git rev-list M^2 ^M^1`), covering agent-made commits under any author name, stopping at a commit with another
//! job's own mark (rules 1-3) so a job from another's saved work does not take its commits; 5. trailer
//! `Roomia-Leader: <account>`; 6. `Co-Authored-By:` naming a known AI tool's identity (its email, not a word of the
//! name): "AI outside Roomia"; 7. nothing: "No Roomia mark" with the git author name. Never "you": leader commits
//! carry the user's identity too.
//!
//! Attribution keys only on current history: subjects, trailers, ancestry. It never reads commit ids in job records or
//! session notes (a rewrite leaves them pointing at nothing), and never matches by time window: a wrong name is worse
//! than none. Job facts (agent, model, task's first line) come from `jobs/<id>.json`, then the session note
//! `vault/sessions/<month>/Job <id> (<date>).md` ([`job_facts`]).

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    time::SystemTime,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::{
    jobs,
    vault::note::Note,
    workspace::{self, JobSubject},
};

/// Trailer naming the Roomia job that made the commit (rule 1).
pub const JOB_TRAILER: &str = "Roomia-Job";
/// Trailer naming the account that ran the job, read with [`JOB_TRAILER`].
pub const AGENT_TRAILER: &str = "Roomia-Agent";
/// Trailer naming the model alias the job recorded, read with [`JOB_TRAILER`].
pub const MODEL_TRAILER: &str = "Roomia-Model";
/// Trailer naming the account of the leader that made the commit (rule 5).
pub const LEADER_TRAILER: &str = "Roomia-Leader";
const CO_AUTHOR_TRAILER: &str = "Co-Authored-By";
/// Commits read per `git log` call, to keep the command line short.
const BATCH: usize = 256;
const FIELD: char = '\x1f';
const RECORD: char = '\x1e';
/// `%H`, parents, author name, subject, then the unfolded trailers one per line.
const COMMIT_FORMAT: &str = "--format=%H%x1f%P%x1f%an%x1f%s%x1f%(trailers:only,unfold)%x1e";
/// `%H`, subject and trailers of the commits a Roomia merge brought in.
const MARK_FORMAT: &str = "--format=%H%x1f%s%x1f%(trailers:only,unfold)%x1e";
/// Keeps the user's `log.showSignature` from printing signature lines into the records.
const NO_SIGNATURE: &str = "--no-show-signature";

/// What the chain reads of one commit.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitFacts {
    pub sha: String,
    pub parents: Vec<String>,
    /// The git author name, as written (no mailmap).
    pub author: String,
    pub subject: String,
    /// The message trailers in order, unfolded: `(key, value)`.
    pub trailers: Vec<(String, String)>,
}

impl CommitFacts {
    /// The values of trailer `key`, compared without case as Git does.
    pub fn trailer_values<'a, 'k>(
        &'a self,
        key: &'k str,
    ) -> impl Iterator<Item = &'a str> + use<'a, 'k> {
        self.trailers
            .iter()
            .filter(move |(name, _)| name.eq_ignore_ascii_case(key))
            .map(|(_, value)| value.as_str())
    }

    fn trailer(&self, key: &str) -> Option<&str> {
        self.trailer_values(key)
            .map(str::trim)
            .find(|value| !value.is_empty())
    }

    fn is_merge(&self) -> bool {
        self.parents.len() > 1
    }
}

/// Which mark tied a commit to its job.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobMark {
    /// Rule 1: the `Roomia-Job` trailer.
    Trailer,
    /// Rule 2: `Roomia chair job <id>`.
    Subject,
    /// Rule 2: `Roomia chair job <id> (staged changes)`.
    StagedSubject,
    /// Rule 3: `Merge roomia chair job <id>`.
    MergeSubject,
    /// Rule 4: brought in by a Roomia merge of the job.
    Ancestry,
}

/// Where a commit came from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum Origin {
    /// Work of Roomia job `id`.
    Job {
        id: String,
        mark: JobMark,
        /// The commit is a merge (rules 1 and 3). A Roomia merge owns lines only when its
        /// conflicts were resolved by hand.
        merge: bool,
        /// For [`JobMark::Ancestry`]: the Roomia merge that brought the commit in.
        merged_by: Option<String>,
        /// The `Roomia-Agent` trailer, as written.
        agent: Option<String>,
        /// The `Roomia-Model` trailer, as written.
        model: Option<String>,
    },
    /// A Roomia leader commit (rule 5).
    Leader { account: String },
    /// A known AI tool named by a `Co-Authored-By:` trailer, outside Roomia (rule 6). Less
    /// certain than a Roomia mark.
    OutsideAi { tool: String },
    /// Nothing Roomia can read (rule 7): only the git author name.
    Unmarked { author: String },
    /// The all-zero id blame gives to lines not committed yet.
    NotCommitted,
}

impl Origin {
    /// The job this origin names.
    pub fn job_id(&self) -> Option<&str> {
        match self {
            Self::Job { id, .. } => Some(id),
            _ => None,
        }
    }

    /// One line for a blame card.
    pub fn label(&self) -> String {
        match self {
            Self::Job {
                id, merge: true, ..
            } => format!("Merge of Roomia job {id}"),
            Self::Job { id, .. } => format!("Roomia job {id}"),
            Self::Leader { account } => format!("Roomia leader ({account})"),
            Self::OutsideAi { tool } => format!("AI outside Roomia ({tool})"),
            Self::Unmarked { author } if author.trim().is_empty() => "No Roomia mark".into(),
            Self::Unmarked { author } => format!("No Roomia mark ({})", author.trim()),
            Self::NotCommitted => "Not committed yet".into(),
        }
    }
}

/// One rule of the origin chain.
pub trait OriginResolver {
    fn resolve(&self, commit: &CommitFacts) -> Option<Origin>;
}

/// Rule 1: `Roomia-Job: <id>`, with `Roomia-Agent` and `Roomia-Model` when present. A value
/// that is not a job id is ignored, not guessed at.
pub struct JobTrailer;

impl OriginResolver for JobTrailer {
    fn resolve(&self, commit: &CommitFacts) -> Option<Origin> {
        let id = commit
            .trailer_values(JOB_TRAILER)
            .map(str::trim)
            .find(|id| jobs::is_job_id(id))?;
        Some(Origin::Job {
            id: id.to_owned(),
            mark: JobMark::Trailer,
            merge: commit.is_merge(),
            merged_by: None,
            agent: commit.trailer(AGENT_TRAILER).map(str::to_owned),
            model: commit.trailer(MODEL_TRAILER).map(str::to_owned),
        })
    }
}

/// Rule 2: the subject of a chair job commit.
pub struct ChairSubject;

impl OriginResolver for ChairSubject {
    fn resolve(&self, commit: &CommitFacts) -> Option<Origin> {
        let Some(JobSubject::Chair { id, staged }) = workspace::parse_job_subject(&commit.subject)
        else {
            return None;
        };
        Some(job(
            id,
            if staged {
                JobMark::StagedSubject
            } else {
                JobMark::Subject
            },
            false,
            None,
        ))
    }
}

/// Rule 3: the subject of a Roomia merge commit.
pub struct MergeSubject;

impl OriginResolver for MergeSubject {
    fn resolve(&self, commit: &CommitFacts) -> Option<Origin> {
        let Some(JobSubject::Merge { id }) = workspace::parse_job_subject(&commit.subject) else {
            return None;
        };
        Some(job(id, JobMark::MergeSubject, true, None))
    }
}

/// Rule 5: `Roomia-Leader: <account>`.
pub struct LeaderTrailer;

impl OriginResolver for LeaderTrailer {
    fn resolve(&self, commit: &CommitFacts) -> Option<Origin> {
        Some(Origin::Leader {
            account: commit.trailer(LEADER_TRAILER)?.to_owned(),
        })
    }
}

/// Rule 6: a `Co-Authored-By:` trailer that is a tool's own identity ([`outside_tool`]).
pub struct OutsideAiTrailer;

impl OriginResolver for OutsideAiTrailer {
    fn resolve(&self, commit: &CommitFacts) -> Option<Origin> {
        commit
            .trailer_values(CO_AUTHOR_TRAILER)
            .find_map(outside_tool)
            .map(|tool| Origin::OutsideAi { tool: tool.into() })
    }
}

/// The tool a `Name <email>` co-author is, matched on the whole identity, never on a word of a
/// person's name (`Claude Martin <claude.martin@mail.example>` is a person):
/// - an exact tool email ([`TOOL_EMAILS`]);
/// - a name starting with the tool's name at the vendor's own domain ([`TOOL_DOMAINS`]), such as
///   `Claude Opus 5.5 <noreply@anthropic.com>`;
/// - a GitHub no-reply address of a known bot account ([`TOOL_LOGINS`]),
///   `<id>+<login>@users.noreply.github.com`.
fn outside_tool(value: &str) -> Option<&'static str> {
    let (name, rest) = value.split_once('<')?;
    let email = rest.split_once('>')?.0.trim().to_ascii_lowercase();
    let name = name.trim();
    if let Some((_, tool)) = TOOL_EMAILS.iter().find(|(known, _)| *known == email) {
        return Some(tool);
    }
    let (local, domain) = email.rsplit_once('@')?;
    let first = name.split_whitespace().next().unwrap_or_default();
    if let Some((_, tool)) = TOOL_DOMAINS
        .iter()
        .find(|(known, tool)| *known == domain && first.eq_ignore_ascii_case(tool))
    {
        return Some(tool);
    }
    if domain == "users.noreply.github.com" {
        let login = local.split_once('+').map_or(local, |(_, login)| login);
        return TOOL_LOGINS
            .iter()
            .find(|(known, _)| *known == login)
            .map(|(_, tool)| *tool);
    }
    None
}

/// Exact co-author emails of AI tools (lower case).
const TOOL_EMAILS: [(&str, &str); 2] = [
    ("noreply@anthropic.com", "Claude"),
    ("cursoragent@cursor.com", "Cursor"),
];
/// A vendor's own domain, and the tool whose name the co-author name must start with.
const TOOL_DOMAINS: [(&str, &str); 4] = [
    ("anthropic.com", "Claude"),
    ("openai.com", "Codex"),
    ("cursor.com", "Cursor"),
    ("google.com", "Gemini"),
];
/// GitHub bot logins (lower case) of AI tools, as in `<id>+<login>@users.noreply.github.com`.
const TOOL_LOGINS: [(&str, &str); 6] = [
    ("copilot", "Copilot"),
    ("copilot-swe-agent[bot]", "Copilot"),
    ("claude[bot]", "Claude"),
    ("chatgpt-codex-connector[bot]", "Codex"),
    ("gemini-code-assist[bot]", "Gemini"),
    ("cursor[bot]", "Cursor"),
];

fn job(id: &str, mark: JobMark, merge: bool, merged_by: Option<&str>) -> Origin {
    Origin::Job {
        id: id.to_owned(),
        mark,
        merge,
        merged_by: merged_by.map(str::to_owned),
        agent: None,
        model: None,
    }
}

/// Runs the chain of rules 1–6 over `commit`; rule 7 when none answers.
pub fn resolve(commit: &CommitFacts, ancestry: &Ancestry) -> Origin {
    let chain: [&dyn OriginResolver; 6] = [
        &JobTrailer,
        &ChairSubject,
        &MergeSubject,
        ancestry,
        &LeaderTrailer,
        &OutsideAiTrailer,
    ];
    chain
        .iter()
        .find_map(|rule| rule.resolve(commit))
        .unwrap_or_else(|| Origin::Unmarked {
            author: commit.author.clone(),
        })
}

/// How [`Ancestry::update`] brought the map to the new HEAD.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Update {
    /// HEAD did not move.
    Unchanged,
    /// The old HEAD is an ancestor of the new one: only the new merges were read.
    Extended,
    /// History was rewritten, or this is the first read: every merge was read.
    Rebuilt,
}

/// Rule 4: commits brought in by Roomia merges, from `git log --merges` and
/// `git rev-list M^2 ^M^1` for each merge that names a job (trailer or subject).
#[derive(Clone, Debug, Default)]
pub struct Ancestry {
    head: Option<String>,
    /// Commit → (job id, the Roomia merge that brought it in).
    jobs: HashMap<String, (String, String)>,
}

impl Ancestry {
    /// The map of the repository's current HEAD.
    pub fn build(repo: &Path) -> Result<Self> {
        let mut ancestry = Self::default();
        ancestry.update(repo)?;
        Ok(ancestry)
    }

    /// The HEAD the map was read at; `None` before any commit.
    pub fn head(&self) -> Option<&str> {
        self.head.as_deref()
    }

    /// The job and the merge that brought `sha` in.
    pub fn job_of(&self, sha: &str) -> Option<(&str, &str)> {
        self.jobs
            .get(sha)
            .map(|(id, merge)| (id.as_str(), merge.as_str()))
    }

    /// Brings the map to the repository's current HEAD: only the new merges when the old
    /// HEAD is an ancestor of the new one, else a full rebuild, so nothing read from a
    /// rewritten history survives.
    pub fn update(&mut self, repo: &Path) -> Result<Update> {
        let Some(new) = head_commit(repo)? else {
            let changed = self.head.is_some();
            *self = Self::default();
            return Ok(if changed {
                Update::Rebuilt
            } else {
                Update::Unchanged
            });
        };
        let update = match self.head.as_deref() {
            Some(old) if old == new => return Ok(Update::Unchanged),
            Some(old) if is_ancestor(repo, old, &new)? => {
                let old = old.to_owned();
                self.read(repo, &new, Some(&old))?;
                Update::Extended
            }
            _ => {
                self.jobs.clear();
                self.read(repo, &new, None)?;
                Update::Rebuilt
            }
        };
        self.head = Some(new);
        Ok(update)
    }

    /// Reads the Roomia merges in `old..new` (all of `new` without `old`), oldest first; the
    /// oldest merge that brought a commit in keeps it.
    fn read(&mut self, repo: &Path, new: &str, old: Option<&str>) -> Result<()> {
        let exclude = old.map(|old| format!("^{old}"));
        let mut args = vec![
            "log",
            NO_SIGNATURE,
            "--merges",
            "--topo-order",
            "--reverse",
            "--format=%H%x1f%P%x1f%s%x1f%(trailers:only,unfold)%x1e",
            new,
        ];
        args.extend(exclude.as_deref());
        let text = git(repo, &args)?;
        for record in records(&text) {
            let mut fields = record.split(FIELD);
            let (Some(merge), Some(parents), Some(subject), trailers) =
                (fields.next(), fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            let parents: Vec<&str> = parents.split_whitespace().collect();
            let [first, second, ..] = parents[..] else {
                continue;
            };
            let facts = CommitFacts {
                sha: merge.to_owned(),
                parents: parents.iter().map(|parent| (*parent).to_owned()).collect(),
                author: String::new(),
                subject: subject.to_owned(),
                trailers: parse_trailers(trailers.unwrap_or_default()),
            };
            let Some(origin) = JobTrailer
                .resolve(&facts)
                .or_else(|| MergeSubject.resolve(&facts))
            else {
                continue;
            };
            let Some(id) = origin.job_id() else {
                continue;
            };
            // A parent missing from a shallow clone leaves the merge unread, not guessed.
            let Ok(commits) = brought_in(repo, id, first, second) else {
                continue;
            };
            for commit in commits {
                self.jobs
                    .entry(commit)
                    .or_insert_with(|| (id.to_owned(), merge.to_owned()));
            }
        }
        Ok(())
    }
}

/// The commits merge `first` + `second` of job `id` brought in (`second ^first`), stopping at
/// any commit that carries another job's own mark (rules 1–3) and everything below it. A job
/// started from another job's saved work (`from_saved`) has that job's commits under its own;
/// they are not this job's, and stay unattributed unless their own job is merged.
fn brought_in(repo: &Path, id: &str, first: &str, second: &str) -> Result<Vec<String>> {
    let exclude_first = format!("^{first}");
    let text = git(
        repo,
        &["log", NO_SIGNATURE, MARK_FORMAT, second, &exclude_first],
    )?;
    let mut all = Vec::new();
    let mut foreign = Vec::new();
    for record in records(&text) {
        let mut fields = record.split(FIELD);
        let (Some(sha), Some(subject), trailers) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let facts = CommitFacts {
            sha: sha.to_owned(),
            subject: subject.to_owned(),
            trailers: parse_trailers(trailers.unwrap_or_default()),
            ..CommitFacts::default()
        };
        let other = [
            &JobTrailer as &dyn OriginResolver,
            &ChairSubject,
            &MergeSubject,
        ]
        .iter()
        .find_map(|rule| rule.resolve(&facts))
        .and_then(|origin| origin.job_id().map(str::to_owned))
        .is_some_and(|job| job != id);
        if other {
            foreign.push(format!("^{sha}"));
        }
        all.push(facts.sha);
    }
    if foreign.is_empty() {
        return Ok(all);
    }
    let mut args = vec!["rev-list", second, &exclude_first];
    args.extend(foreign.iter().map(String::as_str));
    Ok(git(repo, &args)?
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect())
}

impl OriginResolver for Ancestry {
    fn resolve(&self, commit: &CommitFacts) -> Option<Origin> {
        let (id, merge) = self.job_of(&commit.sha)?;
        Some(job(id, JobMark::Ancestry, false, Some(merge)))
    }
}

/// Origins of the commits of one repository, cached until HEAD moves.
#[derive(Debug)]
pub struct Attributor {
    repo: PathBuf,
    ancestry: Ancestry,
    origins: HashMap<String, Origin>,
}

impl Attributor {
    /// An attributor of `repo` at its current HEAD.
    pub fn new(repo: &Path) -> Result<Self> {
        Ok(Self {
            repo: repo.to_owned(),
            ancestry: Ancestry::build(repo)?,
            origins: HashMap::new(),
        })
    }

    pub fn ancestry(&self) -> &Ancestry {
        &self.ancestry
    }

    /// Follows HEAD (see [`Ancestry::update`]); cached origins are dropped when it moved.
    pub fn refresh(&mut self) -> Result<Update> {
        let update = self.ancestry.update(&self.repo)?;
        if update != Update::Unchanged {
            self.origins.clear();
        }
        Ok(update)
    }

    /// The origin of commit `sha`.
    pub fn origin(&mut self, sha: &str) -> Result<Origin> {
        let mut origins = self.origins(&[sha])?;
        origins
            .remove(sha)
            .with_context(|| format!("git did not report commit {sha}"))
    }

    /// The origins of `shas`, keyed by the ids as given (full ids, as blame reports them).
    pub fn origins(&mut self, shas: &[&str]) -> Result<HashMap<String, Origin>> {
        let mut found = HashMap::new();
        let mut missing = Vec::new();
        for &sha in shas {
            if is_zero(sha) {
                found.insert(sha.to_owned(), Origin::NotCommitted);
            } else if let Some(origin) = self.origins.get(sha) {
                found.insert(sha.to_owned(), origin.clone());
            } else if !missing.contains(&sha) {
                missing.push(sha);
            }
        }
        for batch in missing.chunks(BATCH) {
            for (asked, facts) in batch.iter().zip(commit_facts(&self.repo, batch)?) {
                let origin = resolve(&facts, &self.ancestry);
                self.origins.insert(facts.sha.clone(), origin.clone());
                found.insert((*asked).to_owned(), origin);
            }
        }
        Ok(found)
    }
}

/// Reads `shas` (object ids or unambiguous prefixes), in the order given.
pub fn commit_facts(repo: &Path, shas: &[&str]) -> Result<Vec<CommitFacts>> {
    if shas.is_empty() {
        return Ok(Vec::new());
    }
    for sha in shas {
        ensure!(
            (4..=64).contains(&sha.len()) && sha.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "not a commit id: {sha:?}"
        );
    }
    let mut args = vec!["log", NO_SIGNATURE, "--no-walk=unsorted", COMMIT_FORMAT];
    args.extend(shas);
    let text = git(repo, &args)?;
    let facts: Vec<CommitFacts> = records(&text).map(parse_commit).collect();
    ensure!(
        facts.len() == shas.len(),
        "git reported {} commits for {} ids",
        facts.len(),
        shas.len()
    );
    Ok(facts)
}

fn parse_commit(record: &str) -> CommitFacts {
    let mut fields = record.split(FIELD);
    let mut next = || fields.next().unwrap_or_default();
    CommitFacts {
        sha: next().to_owned(),
        parents: next().split_whitespace().map(str::to_owned).collect(),
        author: next().to_owned(),
        subject: next().to_owned(),
        trailers: parse_trailers(next()),
    }
}

/// `Key: value` lines as `git log --format=%(trailers:only,unfold)` writes them.
fn parse_trailers(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| {
            let (key, value) = line.split_once(':')?;
            let key = key.trim();
            (!key.is_empty() && !key.contains(char::is_whitespace))
                .then(|| (key.to_owned(), value.trim().to_owned()))
        })
        .collect()
}

/// The records of a `%x1e`-terminated format, without the newline Git puts between them.
fn records(text: &str) -> impl Iterator<Item = &str> {
    text.split(RECORD)
        .map(|record| record.trim_start_matches('\n'))
        .filter(|record| !record.is_empty())
}

/// Blame's id for lines not committed yet: all zeros (SHA-1 or SHA-256 length).
fn is_zero(sha: &str) -> bool {
    matches!(sha.len(), 40 | 64) && sha.bytes().all(|byte| byte == b'0')
}

fn head_commit(repo: &Path) -> Result<Option<String>> {
    let output = workspace::git_command(repo)
        .args(["rev-parse", "--verify", "-q", "HEAD^{commit}"])
        .output()
        .context("could not run git")?;
    Ok(output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .filter(|head| !head.is_empty()))
}

/// Whether `older` is an ancestor of `newer`; `false` when `older` is gone, as after a
/// rewrite and a prune.
fn is_ancestor(repo: &Path, older: &str, newer: &str) -> Result<bool> {
    let status = workspace::git_command(repo)
        .args(["merge-base", "--is-ancestor", older, newer])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .context("could not run git")?;
    Ok(status.success())
}

/// Runs git with the user's `log.showSignature` off, so no signature line reaches a record.
fn git(repo: &Path, args: &[&str]) -> Result<String> {
    let output = workspace::git_command(repo)
        .args(["-c", "log.showSignature=false"])
        .args(args)
        .output()
        .context("could not run git")?;
    ensure!(
        output.status.success(),
        "git {} failed ({}): {}",
        args.first().copied().unwrap_or_default(),
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Where the facts of a job came from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum FactsSource {
    /// The room's job record `jobs/<id>.json`.
    Record { path: PathBuf },
    /// The job's session note in the room's vault; the record is gone.
    SessionNote { path: PathBuf },
    /// Neither exists in this room.
    Missing,
}

/// What the room knows of a job, for the blame card. Never task text beyond its first line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobFacts {
    pub id: String,
    /// The room (its state folder) whose record or note was read: job ids are per room.
    pub room: PathBuf,
    pub source: FactsSource,
    pub agent: Option<String>,
    pub account: Option<String>,
    /// The model as recorded, often an alias (`opus`).
    pub model: Option<String>,
    pub effort: Option<String>,
    pub role: Option<String>,
    /// The first line of the task. From a session note, the `Asked:` summary, which is the
    /// task's first sentence.
    pub task: Option<String>,
    /// The job status; from a session note, its `outcome`.
    pub status: Option<String>,
    pub started: Option<String>,
    pub finished: Option<String>,
}

impl JobFacts {
    fn missing(room: &Path, id: &str) -> Self {
        Self {
            id: id.to_owned(),
            room: room.to_owned(),
            source: FactsSource::Missing,
            agent: None,
            account: None,
            model: None,
            effort: None,
            role: None,
            task: None,
            status: None,
            started: None,
            finished: None,
        }
    }

    /// One line for the blame card, naming the agent and model only as recorded.
    pub fn label(&self) -> String {
        if self.source == FactsSource::Missing {
            return format!("Roomia job `{}` (no record in this room)", self.id);
        }
        let mut text = format!("Roomia job {}", self.id);
        if let Some(agent) = self.agent.as_deref().or(self.account.as_deref()) {
            text.push_str(&format!(", {agent}"));
        }
        if let Some(model) = &self.model {
            text.push_str(&format!(" ({model})"));
        }
        text
    }
}

/// Only the record fields the card needs.
#[derive(Deserialize)]
struct Record {
    agent: Option<String>,
    account: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    role: Option<String>,
    task: Option<String>,
    status: Option<String>,
    started: Option<String>,
    finished: Option<String>,
}

/// The facts of job `id` in `room` (the room's state folder, `.roomia`): its record, else
/// its session note, else [`FactsSource::Missing`]. Never a guess.
pub fn job_facts(room: &Path, id: &str) -> JobFacts {
    if !jobs::is_job_id(id) {
        return JobFacts::missing(room, id);
    }
    let path = record_path(room, id);
    record_facts(room, id, &path)
        .or_else(|| note_facts(room, id))
        .unwrap_or_else(|| JobFacts::missing(room, id))
}

fn record_path(room: &Path, id: &str) -> PathBuf {
    room.join("jobs").join(format!("{id}.json"))
}

fn record_facts(room: &Path, id: &str, path: &Path) -> Option<JobFacts> {
    let record: Record = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    Some(JobFacts {
        id: id.to_owned(),
        room: room.to_owned(),
        source: FactsSource::Record {
            path: path.to_owned(),
        },
        agent: record.agent,
        account: record.account,
        model: record.model,
        effort: record.effort,
        role: record.role.map(crate::roles::canonical_owned),
        task: record.task.as_deref().and_then(first_line),
        status: record.status,
        started: record.started,
        finished: record.finished,
    })
}

/// The job id carried by a queue-generated commit subject (`Roomia chair job <id>`,
/// `Roomia chair job <id> (staged changes)`, or `Merge roomia chair job <id>`).
/// Returns `None` for genuine Git subjects (including batch merges and reverts).
pub fn queue_subject_job_id(subject: &str) -> Option<&str> {
    match workspace::parse_job_subject(subject)? {
        JobSubject::Chair { id, .. } | JobSubject::Merge { id } => Some(id),
    }
}

/// The job id when `subject` is a queue-generated chair-job subject and `origin` directly
/// attributes the commit to that same job (trailer or subject mark). Returns `None` for
/// genuine Git subjects, unmarked or non-job origins, ancestry-only matches, or mismatched
/// job ids.
pub fn verified_subject_job_id<'a>(subject: &'a str, origin: &Origin) -> Option<&'a str> {
    let subject_id = queue_subject_job_id(subject)?;
    match origin {
        Origin::Job {
            id,
            mark:
                JobMark::Trailer | JobMark::Subject | JobMark::StagedSubject | JobMark::MergeSubject,
            ..
        } if id == subject_id => Some(subject_id),
        _ => None,
    }
}

/// The recorded task title to present in place of a queue-generated commit subject.
///
/// Returns `Some(title)` only when `subject` is a queue-generated chair-job subject verified
/// by `origin` and `facts` is a non-missing record or session note for that same job with a
/// non-empty task line. Genuine Git subjects and missing or mismatched attribution return
/// `None`.
pub fn resolved_task_title(
    subject: &str,
    origin: &Origin,
    facts: Option<&JobFacts>,
) -> Option<String> {
    let job_id = verified_subject_job_id(subject, origin)?;
    let facts = facts?;
    if facts.source == FactsSource::Missing || facts.id != job_id {
        return None;
    }
    facts.task.as_deref().and_then(first_line)
}

/// The commit subject to present: the first non-empty line of `task` when `subject` is a
/// queue-generated chair-job subject verified by `origin`, otherwise `subject` unchanged.
pub fn display_subject<'a>(subject: &'a str, origin: &Origin, task: Option<&'a str>) -> &'a str {
    if verified_subject_job_id(subject, origin).is_some()
        && let Some(title) = task.and_then(first_line_str)
    {
        return title;
    }
    subject
}

/// Resolves the commit subject to present using `jobs` when `subject` is a queue-generated
/// chair-job subject verified by `origin`. Genuine Git subjects never query `jobs` and are
/// returned unchanged; missing records or empty task lines fall back to `subject`.
pub fn resolve_display_subject(subject: &str, origin: &Origin, jobs: &mut JobFactsCache) -> String {
    let Some(id) = verified_subject_job_id(subject, origin) else {
        return subject.to_owned();
    };
    let facts = jobs.get(id);
    resolved_task_title(subject, origin, Some(&facts)).unwrap_or_else(|| subject.to_owned())
}

fn first_line_str(text: &str) -> Option<&str> {
    text.lines().map(str::trim).find(|line| !line.is_empty())
}

fn first_line(text: &str) -> Option<String> {
    first_line_str(text).map(str::to_owned)
}

/// The session note `vault/sessions/<month>/Job <id> (<date>).md` whose `job` is `id`; the
/// newest when several match.
fn note_facts(room: &Path, id: &str) -> Option<JobFacts> {
    let prefix = format!("Job {id} (");
    let sessions = room.join("vault").join("sessions");
    let mut found: Vec<(PathBuf, Note)> = Vec::new();
    for month in fs::read_dir(sessions).ok()?.flatten() {
        let Ok(entries) = fs::read_dir(month.path()) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if !(name.starts_with(&prefix) && name.ends_with(").md")) {
                continue;
            }
            let Ok(text) = fs::read_to_string(entry.path()) else {
                continue;
            };
            let note = Note::parse(&text);
            if note.job() == Some(id) {
                found.push((entry.path(), note));
            }
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    let (path, note) = found.pop()?;
    let field = |key: &str| {
        note.field(key)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    Some(JobFacts {
        id: id.to_owned(),
        room: room.to_owned(),
        agent: field("agent"),
        account: field("account"),
        model: field("model"),
        effort: field("effort"),
        role: field("role").map(crate::roles::canonical_owned),
        task: note.summary().and_then(asked_task).and_then(first_line),
        status: field("outcome"),
        started: field("started"),
        finished: None,
        source: FactsSource::SessionNote { path },
    })
}

/// The task in a session note's summary: `Asked: <task>`, which a failed job's summary has
/// after its `Error: <cause>. `.
fn asked_task(summary: &str) -> Option<&str> {
    summary.strip_prefix("Asked: ").or_else(|| {
        let (_, task) = summary.strip_prefix("Error: ")?.split_once(". Asked: ")?;
        Some(task)
    })
}

/// [`job_facts`] cached per job, re-read when the record's modification time changes, so a
/// new or finished record shows without another blame. Facts from a session note, or none,
/// are not cached: the record may appear.
#[derive(Debug)]
pub struct JobFactsCache {
    room: PathBuf,
    records: HashMap<String, (SystemTime, JobFacts)>,
}

impl JobFactsCache {
    pub fn new(room: &Path) -> Self {
        Self {
            room: room.to_owned(),
            records: HashMap::new(),
        }
    }

    pub fn get(&mut self, id: &str) -> JobFacts {
        if !jobs::is_job_id(id) {
            return JobFacts::missing(&self.room, id);
        }
        let modified = fs::metadata(record_path(&self.room, id))
            .and_then(|meta| meta.modified())
            .ok();
        if let (Some(modified), Some((cached, facts))) = (modified, self.records.get(id))
            && *cached == modified
        {
            return facts.clone();
        }
        let facts = job_facts(&self.room, id);
        match (modified, &facts.source) {
            (Some(modified), FactsSource::Record { .. }) => {
                self.records
                    .insert(id.to_owned(), (modified, facts.clone()));
            }
            _ => {
                self.records.remove(id);
            }
        }
        facts
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;

    use super::*;
    use crate::workspace::{chair_subject, merge_subject};

    #[test]
    fn the_task_is_read_from_a_failed_jobs_summary_too() {
        assert_eq!(asked_task("Asked: Fix it."), Some("Fix it."));
        assert_eq!(
            asked_task("Error: no disk. Asked: Fix it."),
            Some("Fix it.")
        );
        assert_eq!(asked_task("Error: no disk. Fixed it."), None);
    }

    const ROOMIA: &str = "Roomia";
    const PERSON: &str = "Pat Person";
    /// The email [`Fixture::git`] gives [`ROOMIA`].
    const ROOMIA_EMAIL: &str = "roomia@example.invalid";

    /// A temp repository on `main` with one commit, and a room state folder beside it.
    struct Fixture {
        _dir: tempfile::TempDir,
        repo: PathBuf,
        room: PathBuf,
    }

    impl Fixture {
        fn new() -> Result<Self> {
            let dir = tempfile::tempdir()?;
            let repo = roomia_platform::fs::canonicalize(dir.path())?.join("repo");
            let room = roomia_platform::fs::canonicalize(dir.path())?.join("room");
            fs::create_dir_all(&repo)?;
            fs::create_dir_all(room.join("jobs"))?;
            let fixture = Self {
                _dir: dir,
                repo,
                room,
            };
            fixture.git(PERSON, &["init", "-q", "-b", "main"])?;
            fixture.commit(PERSON, "seed", "seed\n", "Start")?;
            Ok(fixture)
        }

        fn git(&self, author: &str, args: &[&str]) -> Result<String> {
            let email = format!(
                "{}@example.invalid",
                author.to_lowercase().replace(' ', ".")
            );
            let output = workspace::git_command(&self.repo)
                .env("GIT_AUTHOR_NAME", author)
                .env("GIT_AUTHOR_EMAIL", &email)
                .env("GIT_COMMITTER_NAME", author)
                .env("GIT_COMMITTER_EMAIL", &email)
                .args(args)
                .output()?;
            ensure!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            Ok(String::from_utf8(output.stdout)?.trim().to_owned())
        }

        fn commit(&self, author: &str, file: &str, content: &str, message: &str) -> Result<String> {
            fs::write(self.repo.join(file), content)?;
            self.git(author, &["add", "--", file])?;
            self.git(author, &["commit", "-q", "-m", message])?;
            self.git(author, &["rev-parse", "HEAD"])
        }

        /// A Roomia merge of `branch` into the current branch, as the merge queue writes it.
        fn merge_job(&self, branch: &str, id: &str) -> Result<String> {
            self.git(
                ROOMIA,
                &["merge", "-q", "--no-ff", "-m", &merge_subject(id), branch],
            )?;
            self.git(ROOMIA, &["rev-parse", "HEAD"])
        }

        fn write_record(&self, id: &str, record: serde_json::Value) -> Result<()> {
            fs::write(
                self.room.join("jobs").join(format!("{id}.json")),
                serde_json::to_vec_pretty(&record)?,
            )?;
            Ok(())
        }

        fn write_note(&self, id: &str, date: &str, front: &str) -> Result<PathBuf> {
            let folder = self.room.join("vault/sessions").join(&date[..7]);
            fs::create_dir_all(&folder)?;
            let path = folder.join(format!("Job {id} ({date}).md"));
            fs::write(
                &path,
                format!("---\ntype: session\njob: {id}\n{front}---\nBody.\n"),
            )?;
            Ok(path)
        }

        fn origin(&self, sha: &str) -> Result<Origin> {
            Attributor::new(&self.repo)?.origin(sha)
        }
    }

    fn job_origin(id: &str, mark: JobMark) -> Origin {
        job(id, mark, false, None)
    }

    #[test]
    fn chair_commit_names_its_job() -> Result<()> {
        for (staged, mark) in [(false, JobMark::Subject), (true, JobMark::StagedSubject)] {
            let fx = Fixture::new()?;
            let sha = fx.commit(ROOMIA, "a", "a\n", &chair_subject("ab12c", staged))?;
            let origin = fx.origin(&sha)?;
            assert_eq!(origin, job_origin("ab12c", mark));
            assert_eq!(origin.label(), "Roomia job ab12c");
        }
        Ok(())
    }

    /// A Roomia merge, an agent's own commit inside the job branch under a person's name, and
    /// a chair commit on the same branch.
    #[test]
    fn roomia_merge_and_the_commits_it_brought_in() -> Result<()> {
        let fx = Fixture::new()?;
        fx.git(PERSON, &["checkout", "-q", "-b", "job"])?;
        let agent = fx.commit(PERSON, "parser", "fixed\n", "Fix the parser")?;
        let chair = fx.commit(ROOMIA, "notes", "n\n", &chair_subject("ab12c", false))?;
        fx.git(PERSON, &["checkout", "-q", "main"])?;
        let leader = fx.commit(PERSON, "readme", "r\n", "Tidy the readme")?;
        let merge = fx.merge_job("job", "ab12c")?;

        let mut attributor = Attributor::new(&fx.repo)?;
        let origins = attributor.origins(&[&merge, &agent, &chair, &leader])?;
        let merge_origin = &origins[&merge];
        assert_eq!(
            merge_origin,
            &job("ab12c", JobMark::MergeSubject, true, None)
        );
        assert_eq!(merge_origin.label(), "Merge of Roomia job ab12c");
        assert_eq!(
            origins[&agent],
            job("ab12c", JobMark::Ancestry, false, Some(merge.as_str()))
        );
        assert_eq!(origins[&agent].label(), "Roomia job ab12c");
        // Rule 2 answers before ancestry.
        assert_eq!(origins[&chair], job_origin("ab12c", JobMark::Subject));
        // The room side of the merge is not the job's.
        assert_eq!(
            origins[&leader],
            Origin::Unmarked {
                author: PERSON.into()
            }
        );
        Ok(())
    }

    /// Leader commits carry the user's identity and no mark: "No Roomia mark", never "you".
    #[test]
    fn leader_commit_has_no_roomia_mark() -> Result<()> {
        let fx = Fixture::new()?;
        let sha = fx.commit(PERSON, "plan", "p\n", "Update the plan")?;
        let origin = fx.origin(&sha)?;
        assert_eq!(
            origin,
            Origin::Unmarked {
                author: PERSON.into()
            }
        );
        let label = origin.label();
        assert_eq!(label, "No Roomia mark (Pat Person)");
        assert!(!label.to_lowercase().contains("you"), "{label}");
        Ok(())
    }

    #[test]
    fn co_authored_by_claude_is_ai_outside_roomia() -> Result<()> {
        let fx = Fixture::new()?;
        let claude = fx.commit(
            PERSON,
            "a",
            "a\n",
            "Add a\n\nCo-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>",
        )?;
        let copilot = fx.commit(
            PERSON,
            "b",
            "b\n",
            "Add b\n\nco-authored-by: copilot-swe-agent[bot] \
             <198982749+Copilot@users.noreply.github.com>",
        )?;
        let person = fx.commit(
            PERSON,
            "c",
            "c\n",
            "Add c\n\nCo-Authored-By: Sam Claudel <sam@example.invalid>",
        )?;
        // Not a trailer: the mention is in the body, not in the last paragraph.
        let body = fx.commit(
            PERSON,
            "d",
            "d\n",
            "Add d\n\nCo-Authored-By: Claude <noreply@anthropic.com>\n\nMore text after it.",
        )?;
        let mut attributor = Attributor::new(&fx.repo)?;
        let origin = attributor.origin(&claude)?;
        assert_eq!(
            origin,
            Origin::OutsideAi {
                tool: "Claude".into()
            }
        );
        assert_eq!(origin.label(), "AI outside Roomia (Claude)");
        assert_eq!(
            attributor.origin(&copilot)?,
            Origin::OutsideAi {
                tool: "Copilot".into()
            }
        );
        for sha in [&person, &body] {
            assert_eq!(
                attributor.origin(sha)?,
                Origin::Unmarked {
                    author: PERSON.into()
                }
            );
        }
        Ok(())
    }

    /// The P14 trailers, read when present; a malformed id falls through to later rules.
    #[test]
    fn roomia_trailers_name_the_job_or_the_leader() -> Result<()> {
        let fx = Fixture::new()?;
        let marked = fx.commit(
            PERSON,
            "a",
            "a\n",
            "Work\n\nRoomia-Job: ab12c\nRoomia-Agent: claude3\nRoomia-Model: opus",
        )?;
        let bad = fx.commit(
            PERSON,
            "b",
            "b\n",
            "Work\n\nRoomia-Job: ../x\nCo-Authored-By: Codex <noreply@openai.com>",
        )?;
        let leader = fx.commit(PERSON, "c", "c\n", "Plan\n\nRoomia-Leader: claude1")?;
        // The trailer answers before the subject.
        let both = fx.commit(
            ROOMIA,
            "d",
            "d\n",
            &format!("{}\n\nRoomia-Job: cd34e", chair_subject("ab12c", false)),
        )?;
        let mut attributor = Attributor::new(&fx.repo)?;
        assert_eq!(
            attributor.origin(&marked)?,
            Origin::Job {
                id: "ab12c".into(),
                mark: JobMark::Trailer,
                merge: false,
                merged_by: None,
                agent: Some("claude3".into()),
                model: Some("opus".into()),
            }
        );
        assert_eq!(
            attributor.origin(&bad)?,
            Origin::OutsideAi {
                tool: "Codex".into()
            }
        );
        let origin = attributor.origin(&leader)?;
        assert_eq!(
            origin,
            Origin::Leader {
                account: "claude1".into()
            }
        );
        assert_eq!(origin.label(), "Roomia leader (claude1)");
        assert_eq!(
            attributor.origin(&both)?.job_id(),
            Some("cd34e"),
            "rule 1 before rule 2"
        );
        Ok(())
    }

    #[test]
    fn uncommitted_lines_need_no_git() -> Result<()> {
        let fx = Fixture::new()?;
        let mut attributor = Attributor::new(&fx.repo)?;
        assert_eq!(attributor.origin(&"0".repeat(40))?, Origin::NotCommitted);
        assert!(attributor.origin("--all").is_err());
        Ok(())
    }

    #[test]
    fn job_facts_come_from_the_record() -> Result<()> {
        let fx = Fixture::new()?;
        fx.write_record(
            "ab12c",
            serde_json::json!({
                "id": "ab12c",
                "agent": "claude3",
                "account": "claude3",
                "model": "opus",
                "effort": "high",
                "role": "senior",
                "task": "Fix the parser.\nThen /home/someone/path details.",
                "status": "done",
                "started": "2026-12-10T01:00:00Z",
                "finished": null,
                "merge": {"head": "0123456789abcdef0123456789abcdef01234567"},
            }),
        )?;
        // A note too: the record wins.
        fx.write_note("ab12c", "2026-12-10", "agent: other\nmodel: sonnet\n")?;
        let facts = job_facts(&fx.room, "ab12c");
        assert_eq!(
            facts.source,
            FactsSource::Record {
                path: fx.room.join("jobs/ab12c.json")
            }
        );
        assert_eq!(facts.room, fx.room);
        assert_eq!(facts.agent.as_deref(), Some("claude3"));
        assert_eq!(facts.model.as_deref(), Some("opus"));
        assert_eq!(facts.task.as_deref(), Some("Fix the parser."));
        assert_eq!(facts.status.as_deref(), Some("done"));
        assert_eq!(facts.finished, None);
        assert_eq!(facts.label(), "Roomia job ab12c, claude3 (opus)");
        Ok(())
    }

    #[test]
    fn missing_record_falls_back_to_the_session_note() -> Result<()> {
        let fx = Fixture::new()?;
        let path = fx.write_note(
            "ab12c",
            "2026-12-07",
            "summary: \"Asked: Fix the parser.\"\nagent: claude2\naccount: claude2\nmodel: opus\n\
             effort: high\nrole: senior\noutcome: merged\n\
             merge_commit: 0123456789abcdef0123456789abcdef01234567\n",
        )?;
        // Another job's note with a similar name is not read.
        fx.write_note("ab12d", "2026-12-07", "agent: wrong\n")?;
        let facts = job_facts(&fx.room, "ab12c");
        assert_eq!(facts.source, FactsSource::SessionNote { path });
        assert_eq!(facts.agent.as_deref(), Some("claude2"));
        assert_eq!(facts.model.as_deref(), Some("opus"));
        assert_eq!(facts.status.as_deref(), Some("merged"));
        assert_eq!(facts.task.as_deref(), Some("Fix the parser."));
        Ok(())
    }

    #[test]
    fn neither_record_nor_note_says_so() -> Result<()> {
        let fx = Fixture::new()?;
        let facts = job_facts(&fx.room, "ab12c");
        assert_eq!(facts.source, FactsSource::Missing);
        assert_eq!(facts.agent, None);
        assert_eq!(facts.model, None);
        assert_eq!(facts.label(), "Roomia job `ab12c` (no record in this room)");
        // Not a job id: never turned into a path.
        assert_eq!(job_facts(&fx.room, "../ab").source, FactsSource::Missing);
        Ok(())
    }

    /// Job ids are per room: each room's record answers for its own room.
    #[test]
    fn two_rooms_sharing_a_job_id_each_use_their_own_record() -> Result<()> {
        let first = Fixture::new()?;
        let second = Fixture::new()?;
        first.write_record(
            "ab12c",
            serde_json::json!({"agent": "claude2", "model": "opus"}),
        )?;
        second.write_record(
            "ab12c",
            serde_json::json!({"agent": "codex1", "model": "gpt"}),
        )?;
        let one = job_facts(&first.room, "ab12c");
        let two = job_facts(&second.room, "ab12c");
        assert_eq!(
            (one.agent.as_deref(), one.room.as_path()),
            (Some("claude2"), first.room.as_path())
        );
        assert_eq!(
            (two.agent.as_deref(), two.room.as_path()),
            (Some("codex1"), second.room.as_path())
        );
        Ok(())
    }

    #[test]
    fn facts_cache_rereads_a_changed_record() -> Result<()> {
        let fx = Fixture::new()?;
        let mut cache = JobFactsCache::new(&fx.room);
        assert_eq!(cache.get("ab12c").source, FactsSource::Missing);
        fx.write_record("ab12c", serde_json::json!({"status": "running"}))?;
        let path = fx.room.join("jobs/ab12c.json");
        let early = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000);
        File::options()
            .write(true)
            .open(&path)?
            .set_modified(early)?;
        assert_eq!(cache.get("ab12c").status.as_deref(), Some("running"));
        fx.write_record("ab12c", serde_json::json!({"status": "done"}))?;
        let later = early + std::time::Duration::from_secs(60);
        File::options()
            .write(true)
            .open(&path)?
            .set_modified(later)?;
        assert_eq!(cache.get("ab12c").status.as_deref(), Some("done"));
        Ok(())
    }

    /// New commits extend the map; only the new merges are read.
    #[test]
    fn ancestry_extends_when_head_moves_forward() -> Result<()> {
        let fx = Fixture::new()?;
        let mut attributor = Attributor::new(&fx.repo)?;
        assert_eq!(attributor.refresh()?, Update::Unchanged);
        fx.git(PERSON, &["checkout", "-q", "-b", "job"])?;
        let agent = fx.commit(PERSON, "a", "a\n", "Agent work")?;
        fx.git(PERSON, &["checkout", "-q", "main"])?;
        assert_eq!(
            attributor.origin(&agent)?,
            Origin::Unmarked {
                author: PERSON.into()
            }
        );
        let merge = fx.merge_job("job", "cd34e")?;
        assert_eq!(attributor.refresh()?, Update::Extended);
        assert_eq!(attributor.ancestry().head(), Some(merge.as_str()));
        assert_eq!(
            attributor.origin(&agent)?,
            job("cd34e", JobMark::Ancestry, false, Some(merge.as_str()))
        );
        Ok(())
    }

    /// After a rewrite the record still names the old commits, which are gone: nothing is
    /// attributed through them, and the replayed agent commit lost its Roomia merge, so it
    /// shows no mark instead of a guess.
    #[test]
    fn rewritten_history_ignores_record_shas() -> Result<()> {
        let fx = Fixture::new()?;
        let base = fx.git(PERSON, &["rev-parse", "HEAD"])?;
        fx.git(PERSON, &["checkout", "-q", "-b", "job"])?;
        let agent = fx.commit(PERSON, "parser", "fixed\n", "Fix the parser")?;
        let chair = fx.commit(ROOMIA, "notes", "n\n", &chair_subject("ab12c", false))?;
        fx.git(PERSON, &["checkout", "-q", "main"])?;
        fx.commit(PERSON, "readme", "r\n", "Tidy the readme")?;
        let merge = fx.merge_job("job", "ab12c")?;
        fx.write_record(
            "ab12c",
            serde_json::json!({
                "agent": "claude3",
                "model": "opus",
                "merge": {"from": base, "head": chair, "to": merge},
                "vault": {"base": base},
            }),
        )?;
        let mut attributor = Attributor::new(&fx.repo)?;
        assert_eq!(attributor.origin(&agent)?.job_id(), Some("ab12c"));

        // Rewrite: replay main linearly, dropping the merge, then prune the old objects.
        fx.git(PERSON, &["checkout", "-q", "--detach", &base])?;
        // On a new parent, so the replay cannot rebuild a byte-identical commit within the
        // same second.
        fx.commit(PERSON, "license", "l\n", "Add a license")?;
        fx.git(PERSON, &["cherry-pick", &agent, &chair])?;
        let replayed_chair = fx.git(PERSON, &["rev-parse", "HEAD"])?;
        let replayed_agent = fx.git(PERSON, &["rev-parse", "HEAD~1"])?;
        fx.git(PERSON, &["branch", "-f", "main", "HEAD"])?;
        fx.git(PERSON, &["checkout", "-q", "main"])?;
        fx.git(PERSON, &["branch", "-D", "job"])?;
        fx.git(PERSON, &["reflog", "expire", "--expire=now", "--all"])?;
        fx.git(PERSON, &["gc", "-q", "--prune=now"])?;
        for old in [&agent, &chair, &merge] {
            assert!(
                fx.git(PERSON, &["cat-file", "-e", &format!("{old}^{{commit}}")])
                    .is_err(),
                "{old} should be gone"
            );
        }

        assert_eq!(attributor.refresh()?, Update::Rebuilt);
        for old in [&agent, &chair, &merge] {
            assert_eq!(attributor.ancestry().job_of(old), None);
            assert!(attributor.origin(old).is_err(), "{old} is not in history");
        }
        assert_eq!(
            attributor.origin(&replayed_agent)?,
            Origin::Unmarked {
                author: PERSON.into()
            }
        );
        // The subject survives a rewrite, so the chair commit still names its job.
        assert_eq!(
            attributor.origin(&replayed_chair)?,
            job_origin("ab12c", JobMark::Subject)
        );
        // The record (with its dead shas) still gives the facts.
        assert_eq!(
            job_facts(&fx.room, "ab12c").agent.as_deref(),
            Some("claude3")
        );
        Ok(())
    }

    /// Job B starts from job A's saved work (`from_saved`, branch `roomia/job/A`), and A is
    /// never merged. B's merge brings A's commits in, but they are not B's: the walk stops at
    /// A's chair commit, so A's own agent commit has no Roomia mark.
    #[test]
    fn a_job_started_from_saved_work_does_not_take_the_saved_commits() -> Result<()> {
        let fx = Fixture::new()?;
        fx.git(PERSON, &["checkout", "-q", "-b", "roomia/job/ab12c"])?;
        let a_agent = fx.commit(PERSON, "a", "a\n", "Agent A work")?;
        let a_saved = fx.commit(ROOMIA, "a2", "a2\n", &chair_subject("ab12c", true))?;
        fx.git(PERSON, &["checkout", "-q", "-b", "job-b"])?;
        let b_agent = fx.commit(PERSON, "b", "b\n", "Agent B work")?;
        let b_chair = fx.commit(ROOMIA, "b2", "b2\n", &chair_subject("cd34e", false))?;
        fx.git(PERSON, &["checkout", "-q", "main"])?;
        let merge = fx.merge_job("job-b", "cd34e")?;

        let mut attributor = Attributor::new(&fx.repo)?;
        let origins = attributor.origins(&[&a_agent, &a_saved, &b_agent, &b_chair])?;
        assert_eq!(
            origins[&b_agent],
            job("cd34e", JobMark::Ancestry, false, Some(merge.as_str()))
        );
        assert_eq!(origins[&b_chair], job_origin("cd34e", JobMark::Subject));
        assert_eq!(
            origins[&a_saved],
            job_origin("ab12c", JobMark::StagedSubject)
        );
        assert_eq!(
            origins[&a_agent],
            Origin::Unmarked {
                author: PERSON.into()
            },
            "A's agent commit is not job B's"
        );
        assert_eq!(attributor.ancestry().job_of(&a_saved), None);
        Ok(())
    }

    /// A person named Claude is a person: only a tool's own identity is "AI outside Roomia".
    #[test]
    fn a_person_named_like_a_tool_is_not_an_ai() -> Result<()> {
        let fx = Fixture::new()?;
        let mut people = Vec::new();
        for (file, trailer) in [
            ("a", "Claude Martin <claude.martin@mail.example>"),
            ("b", "Claude <claude@mail.example>"),
            ("c", "Gemini Ortiz <gemini@mail.example>"),
            ("d", "Cursor Smith <cursor.smith@mail.example>"),
            ("e", "Codex Team <codex@mail.example>"),
            ("f", "Claude Martin <claude.martin@anthropic.com.example>"),
        ] {
            let message = format!("Add {file}\n\nCo-Authored-By: {trailer}");
            people.push(fx.commit(PERSON, file, "x\n", &message)?);
        }
        let mut attributor = Attributor::new(&fx.repo)?;
        for sha in &people {
            assert_eq!(
                attributor.origin(sha)?,
                Origin::Unmarked {
                    author: PERSON.into()
                },
                "{sha}"
            );
        }
        let mut tools = Vec::new();
        for (file, trailer, tool) in [
            ("g", "Claude <noreply@anthropic.com>", "Claude"),
            ("h", "Claude Sonnet 5.5 <noreply@Anthropic.com>", "Claude"),
            (
                "i",
                "Copilot <175728472+Copilot@users.noreply.github.com>",
                "Copilot",
            ),
            (
                "j",
                "copilot-swe-agent[bot] <198982749+Copilot@users.noreply.github.com>",
                "Copilot",
            ),
            ("k", "Cursor Agent <cursoragent@cursor.com>", "Cursor"),
            (
                "l",
                "gemini-code-assist[bot] <176961590+gemini-code-assist[bot]@users.noreply.github.com>",
                "Gemini",
            ),
        ] {
            let message = format!("Add {file}\n\nCo-Authored-By: {trailer}");
            tools.push((fx.commit(PERSON, file, "x\n", &message)?, tool));
        }
        for (sha, tool) in tools {
            assert_eq!(
                attributor.origin(&sha)?,
                Origin::OutsideAi { tool: tool.into() },
                "{sha}"
            );
        }
        Ok(())
    }

    /// `log.showSignature=true` in the user's config prints signature lines before each signed
    /// commit; the commit records must not change.
    #[test]
    fn a_signed_commit_with_show_signature_on_still_parses() -> Result<()> {
        let keygen = Path::new("/usr/bin/ssh-keygen");
        if !keygen.is_file() {
            eprintln!("skipped: no {}", keygen.display());
            return Ok(());
        }
        let fx = Fixture::new()?;
        let key = fx.room.join("key");
        let status = std::process::Command::new(keygen)
            .args(["-q", "-t", "ed25519", "-N", "", "-C", "test", "-f"])
            .arg(&key)
            .status()?;
        ensure!(status.success(), "ssh-keygen failed");
        let public = fs::read_to_string(key.with_extension("pub"))?;
        let signers = fx.room.join("allowed_signers");
        fs::write(&signers, format!("{ROOMIA_EMAIL} {public}"))?;
        for (name, value) in [
            ("gpg.format", "ssh"),
            ("gpg.ssh.program", "/usr/bin/ssh-keygen"),
            ("user.signingKey", &key.display().to_string()),
            ("gpg.ssh.allowedSignersFile", &signers.display().to_string()),
            ("log.showSignature", "true"),
        ] {
            fx.git(PERSON, &["config", name, value])?;
        }
        fx.git(PERSON, &["checkout", "-q", "-b", "job"])?;
        let agent = fx.commit(PERSON, "a", "a\n", "Agent work")?;
        fs::write(fx.repo.join("b"), "b\n")?;
        fx.git(ROOMIA, &["add", "--", "b"])?;
        fx.git(
            ROOMIA,
            &["commit", "-q", "-S", "-m", &chair_subject("ab12c", false)],
        )?;
        let chair = fx.git(ROOMIA, &["rev-parse", "HEAD"])?;
        fx.git(PERSON, &["checkout", "-q", "main"])?;
        fx.git(
            ROOMIA,
            &[
                "merge",
                "-q",
                "--no-ff",
                "-S",
                "-m",
                &merge_subject("ab12c"),
                "job",
            ],
        )?;
        let merge = fx.git(ROOMIA, &["rev-parse", "HEAD"])?;
        // The setting is live: plain `git log` shows the signature.
        let shown = fx.git(PERSON, &["log", "-1", "--format=%H", &chair])?;
        assert_ne!(shown, chair, "git did not print a signature: {shown}");

        let mut attributor = Attributor::new(&fx.repo)?;
        let origins = attributor.origins(&[&chair, &merge, &agent])?;
        assert_eq!(origins[&chair], job_origin("ab12c", JobMark::Subject));
        assert_eq!(
            origins[&merge],
            job("ab12c", JobMark::MergeSubject, true, None)
        );
        assert_eq!(
            origins[&agent],
            job("ab12c", JobMark::Ancestry, false, Some(merge.as_str()))
        );
        Ok(())
    }

    #[test]
    fn empty_repository_has_no_ancestry() -> Result<()> {
        let dir = tempfile::tempdir()?;
        workspace::git_command(dir.path())
            .args(["init", "-q"])
            .status()?;
        let ancestry = Ancestry::build(dir.path())?;
        assert_eq!(ancestry.head(), None);
        Ok(())
    }

    #[test]
    fn queue_subjects_resolve_to_recorded_task_titles_when_verified() -> Result<()> {
        let fx = Fixture::new()?;
        fx.write_record(
            "ab12c",
            serde_json::json!({
                "agent": "claude2",
                "task": "  Fix the parser.\nMore details on line two.",
            }),
        )?;
        fx.write_note(
            "cd34e",
            "2026-12-10",
            "summary: \"Asked: Add retry backoff.\"\nagent: codex1\n",
        )?;
        fx.write_record(
            "ef56g",
            serde_json::json!({"agent": "claude2", "task": " \n\t "}),
        )?;

        let mut cache = JobFactsCache::new(&fx.room);

        // Chair, staged-chair, merge, and matching-trailer subjects resolve to the task title.
        let cases = [
            (
                chair_subject("ab12c", false),
                job_origin("ab12c", JobMark::Subject),
                "Fix the parser.",
            ),
            (
                chair_subject("ab12c", true),
                job_origin("ab12c", JobMark::StagedSubject),
                "Fix the parser.",
            ),
            (
                merge_subject("ab12c"),
                job("ab12c", JobMark::MergeSubject, true, None),
                "Fix the parser.",
            ),
            (
                chair_subject("ab12c", false),
                job_origin("ab12c", JobMark::Trailer),
                "Fix the parser.",
            ),
            (
                merge_subject("cd34e"),
                job("cd34e", JobMark::MergeSubject, true, None),
                "Add retry backoff.",
            ),
        ];
        for (subject, origin, want) in cases {
            assert_eq!(resolve_display_subject(&subject, &origin, &mut cache), want);
        }

        // Genuine Git subjects stay unchanged even when attributed to a verified job.
        for origin in [
            job_origin("ab12c", JobMark::Trailer),
            job("ab12c", JobMark::Ancestry, false, Some("deadbeef")),
            Origin::Leader {
                account: "claude".into(),
            },
            Origin::Unmarked {
                author: PERSON.into(),
            },
        ] {
            assert_eq!(
                resolve_display_subject("Fix the lexer", &origin, &mut cache),
                "Fix the lexer"
            );
            assert_eq!(
                display_subject("Fix the lexer", &origin, Some("Fix the parser.")),
                "Fix the lexer"
            );
        }

        // Reverts and batch merges are preserved as genuine Git subjects.
        let revert = format!("Revert \"{}\"", chair_subject("ab12c", false));
        assert_eq!(queue_subject_job_id(&revert), None);
        assert_eq!(
            resolve_display_subject(
                &revert,
                &Origin::Unmarked {
                    author: PERSON.into()
                },
                &mut cache,
            ),
            revert
        );
        let batch = "Merge roomia chair jobs ab12c and cd34e";
        assert_eq!(queue_subject_job_id(batch), None);
        assert_eq!(
            resolve_display_subject(
                batch,
                &Origin::Unmarked {
                    author: ROOMIA.into()
                },
                &mut cache,
            ),
            batch
        );

        // Missing record, blank task, non-job origin, ancestry-only mark, or mismatched job id
        // fall back safely to the original subject.
        let missing_subject = chair_subject("xy98z", false);
        assert_eq!(
            resolve_display_subject(
                &missing_subject,
                &job_origin("xy98z", JobMark::Subject),
                &mut cache,
            ),
            missing_subject
        );
        let blank_subject = chair_subject("ef56g", false);
        assert_eq!(
            resolve_display_subject(
                &blank_subject,
                &job_origin("ef56g", JobMark::Subject),
                &mut cache,
            ),
            blank_subject
        );
        let chair_ab = chair_subject("ab12c", false);
        for unverified in [
            job_origin("cd34e", JobMark::Trailer),
            job("ab12c", JobMark::Ancestry, false, Some("deadbeef")),
            Origin::Leader {
                account: "claude".into(),
            },
            Origin::OutsideAi {
                tool: "Claude".into(),
            },
            Origin::Unmarked {
                author: PERSON.into(),
            },
            Origin::NotCommitted,
        ] {
            assert_eq!(
                verified_subject_job_id(&chair_ab, &unverified),
                None,
                "{unverified:?}"
            );
            assert_eq!(
                resolve_display_subject(&chair_ab, &unverified, &mut cache),
                chair_ab
            );
            assert_eq!(
                display_subject(&chair_ab, &unverified, Some("Fix the parser.")),
                chair_ab
            );
        }

        // Mismatched JobFacts id is rejected even when the origin matches the subject.
        let other_facts = job_facts(&fx.room, "cd34e");
        assert_eq!(
            resolved_task_title(
                &chair_ab,
                &job_origin("ab12c", JobMark::Subject),
                Some(&other_facts),
            ),
            None
        );

        // Blank task strings never replace the generated subject.
        assert_eq!(
            display_subject(
                &chair_ab,
                &job_origin("ab12c", JobMark::Subject),
                Some("   \n")
            ),
            chair_ab
        );
        Ok(())
    }
}
