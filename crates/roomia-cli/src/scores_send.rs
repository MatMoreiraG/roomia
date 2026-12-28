//! `roomia scores send`: offers one result of the model test to roomia's public repository.
//!
//! Two steps, and only the second one uses the network. The first builds the file, saves it in
//! the `outbox` folder and shows it. The second sends the bytes of a shown file, named by their
//! SHA-256, once the person confirms. The file is built from the fields named here: nothing of
//! the local records goes because it happens to be in them.
//!
//! GitHub is behind [`GitHub`], so that tests send nothing.

use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::OsStr,
    fs,
    io::{self, IsTerminal as _, Write as _},
    path::{Path, PathBuf},
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use chrono::Utc;
use roomia_core::{
    accounts, adapter,
    names::Names,
    room::atomic_write,
    scores::{self, Configuration, Observation, Source, Store},
};
use roomia_modeltest::{
    self as modeltest, Record as _,
    catalog::{self, EDITION, Entry},
};
use serde::Serialize;
use serde_json::{Value, json};

use crate::scores_test::{TOOLS, budget};

const OWNER: &str = "MatMoreiraG";
const REPOSITORY: &str = "MatMoreiraG/roomia";
const BASE: &str = "main";
/// Where the results are in the repository.
const FOLDER: &str = "community/model-test";
/// Where a person can add the file by hand.
const PAGE: &str = "https://github.com/MatMoreiraG/roomia/upload/main/community/model-test";
/// How a sent result is labelled, in the file and in the pull request.
const LABEL: &str = "from the community";
const MAX_BYTES: usize = 20 * 1024 * 1024;
const GH_TIMEOUT: Duration = Duration::from_secs(60);
/// A new fork takes a moment to exist.
const FORK_TRIES: usize = 6;

#[derive(clap::Args)]
pub struct Args {
    /// The service of the result, as `roomia scores` lists it.
    #[arg(long, value_name = "NAME")]
    service: Option<String>,
    /// The model of the result.
    #[arg(long, value_name = "M")]
    model: Option<String>,
    /// The effort of the result; `default` for the CLI's own.
    #[arg(long, value_name = "E")]
    effort: Option<String>,
    /// Send the file that was shown with this SHA-256. It becomes public.
    #[arg(long, value_name = "SHA256", conflicts_with_all = ["service", "model", "effort"])]
    confirm: Option<String>,
    /// Print what happens as one JSON object.
    #[arg(long)]
    json: bool,
}

/// Why a session does not go.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Reason {
    HomeFolder,
    UserName,
    HostName,
    AccountName,
    /// It is not UTF-8 text, so it can be neither checked nor shown.
    NotText,
    /// Its problem is not one of this edition's public ones.
    NotPublic,
    /// Its records are missing, changed or not as roomia writes them.
    Unreadable,
}

impl Reason {
    fn text(self) -> &'static str {
        match self {
            Self::HomeFolder => "holds the path of a folder of yours",
            Self::UserName => "holds your user name",
            Self::HostName => "holds this computer's name",
            Self::AccountName => "holds the name of an account of yours",
            Self::NotText => "is not text, so it cannot be checked",
            Self::NotPublic => "is not of a public problem of this edition",
            Self::Unreadable => "its saved records are missing or changed",
        }
    }
}

/// `text` in the one form that names and paths are looked for in: small letters, `/` between
/// folders and none of them doubled, as an escaped path has them.
fn plain(text: &str) -> String {
    let text = text
        .to_lowercase()
        .replace("%2f", "/")
        .replace("%5c", "/")
        .replace('\\', "/");
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c != '/' || !out.ends_with('/') {
            out.push(c);
        }
    }
    out
}

/// Whether `word` is in `text` with no letter or digit next to it.
fn has_word(text: &str, word: &str) -> bool {
    text.match_indices(word).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + word.len()..].chars().next();
        !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric)
    })
}

/// What must never go.
struct Private {
    paths: Vec<String>,
    users: Vec<String>,
    hosts: Vec<String>,
    accounts: Vec<String>,
}

impl Private {
    fn new(paths: &[String], users: &[String], host: &str, accounts: &[String]) -> Self {
        let all = |texts: &[String]| -> Vec<String> {
            texts
                .iter()
                .map(|text| plain(text.trim()).trim_end_matches('/').to_owned())
                .filter(|text| !text.is_empty())
                .collect()
        };
        let short = host.split('.').next().unwrap_or_default();
        let mut hosts = all(&[host.to_owned(), short.to_owned()]);
        // Every computer has this name.
        hosts.retain(|host| host != "localhost");
        Self {
            paths: all(paths),
            users: all(users),
            hosts,
            accounts: all(accounts),
        }
    }

    /// Fails when a name is not known: a file cannot then be checked for it.
    fn of_this_computer() -> Result<Self> {
        let home = roomia_platform::dirs::home()
            .filter(|home| home.is_absolute() && home.file_name().is_some())
            .context("your home folder is not known, so no file can be checked for it")?;
        let host = roomia_platform::host::name()
            .context("this computer's name is not known, so no file can be checked for it")?;
        let mut users: Vec<String> = ["USER", "LOGNAME", "USERNAME"]
            .into_iter()
            .filter_map(|name| env::var(name).ok())
            .collect();
        users.extend(home.file_name().map(|name| name.to_string_lossy().into()));

        let mut folders = vec![accounts::canonical(&home), home];
        folders.extend(roomia_platform::dirs::config_root());
        let shown = Names::load();
        let mut names = Vec::new();
        for account in accounts::all() {
            // The account named as its service is the CLI's own: that name says nothing.
            for name in [account.name.as_str(), shown.show(&account.name)] {
                if name != account.service {
                    names.push(name.to_owned());
                }
            }
            folders.push(account.dir);
            folders.extend(account.aliases);
        }
        let paths: Vec<String> = folders
            .iter()
            .map(|folder| folder.to_string_lossy().into_owned())
            .collect();
        Ok(Self::new(&paths, &users, &host, &names))
    }

    /// What `text`, written by a model, holds of this person or computer.
    fn found_in(&self, text: &str) -> Option<Reason> {
        // An escaped line break would hide the word after it.
        let unescaped = text
            .replace("\\n", " ")
            .replace("\\r", " ")
            .replace("\\t", " ");
        [plain(text), plain(&unescaped)].iter().find_map(|text| {
            let word = |words: &[String]| words.iter().any(|word| has_word(text, word));
            if self.paths.iter().any(|path| text.contains(path)) {
                Some(Reason::HomeFolder)
            } else if word(&self.users) {
                Some(Reason::UserName)
            } else if word(&self.hosts) {
                Some(Reason::HostName)
            } else {
                None
            }
        })
    }

    /// The same for what a CLI or the person wrote about the run. Account names are looked for
    /// only here: the model never sees them, and one may be a common word.
    fn found_in_record(&self, text: &str) -> Option<Reason> {
        self.found_in(text).or_else(|| {
            let text = plain(text);
            let named = self.accounts.iter().any(|name| has_word(&text, name));
            named.then_some(Reason::AccountName)
        })
    }
}

/// The file that goes.
#[derive(Serialize)]
struct Outgoing<'a> {
    v: u32,
    kind: &'static str,
    source: &'static str,
    edition: &'a str,
    service: &'a str,
    model: &'a str,
    effort: Option<&'a str>,
    cli: &'a str,
    sessions: Vec<OutgoingSession>,
}

#[derive(Serialize)]
struct OutgoingSession {
    problem: String,
    manifest: modeltest::Manifest,
    submission: modeltest::Submission,
    evidence: modeltest::Evidence,
    score: modeltest::Score,
    files: Vec<OutgoingFile>,
}

/// A delivered file. Its lines, line ends included, joined together are its bytes.
#[derive(Serialize)]
struct OutgoingFile {
    path: String,
    lines: Vec<String>,
}

/// A session that does not go, and the delivered file that is the cause.
#[derive(Debug, PartialEq, Serialize)]
struct LeftOut {
    session: String,
    file: Option<String>,
    reason: Reason,
}

type Refusal = (Option<String>, Reason);

fn unreadable(_: anyhow::Error) -> Refusal {
    (None, Reason::Unreadable)
}

/// The records say what roomia writes in them, about the run of `observation`.
fn check_records(
    observation: &Observation,
    manifest: &modeltest::Manifest,
    submission: &modeltest::Submission,
    evidence: &modeltest::Evidence,
) -> Result<()> {
    let config = &evidence.config;
    let tested = &observation.config;
    ensure!(
        config.service == tested.service
            && config.model == tested.model
            && config.effort == tested.effort
            && config.cli == tested.cli,
        "another configuration"
    );
    ensure!(
        config.tools == TOOLS && config.budget == budget(manifest.level),
        "unknown conditions"
    );
    ensure!(
        evidence.submission_sha256 == submission.hash()?
            && evidence.run == submission.run
            && evidence.claims == submission.claims,
        "records of different runs"
    );
    let simple = |text: &str| {
        text.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    };
    ensure!(
        [&evidence.run, &evidence.platform, &config.service]
            .into_iter()
            .all(|text| simple(text)),
        "unknown names"
    );
    ensure!(evidence.receipts.is_empty(), "unknown receipts");
    Ok(())
}

/// Builds what goes of one session. Every field is written out, so that a field added to the
/// records later does not go before somebody decides it here.
fn outgoing_session(
    entries: &[Entry],
    observation: &Observation,
    folder: &Path,
    private: &Private,
) -> Result<OutgoingSession, Refusal> {
    let read = |name: &str| -> Result<Vec<u8>> { Ok(fs::read(folder.join(name))?) };
    let submission = read("submission.json")
        .and_then(|bytes| modeltest::Submission::parse(&bytes))
        .map_err(unreadable)?;
    let evidence = read("evidence.json")
        .and_then(|bytes| modeltest::Evidence::parse(&bytes))
        .map_err(unreadable)?;
    // The manifest is this build's own, never the saved one.
    let manifest = entries
        .iter()
        .find(|entry| entry.id == observation.problem)
        .and_then(|entry| entry.build().ok())
        .map(|problem| problem.manifest().clone())
        .filter(|manifest| {
            manifest.panel == modeltest::Panel::Public
                && manifest
                    .hash()
                    .is_ok_and(|hash| hash == submission.manifest_sha256)
        })
        .ok_or_else(|| -> Refusal { (None, Reason::NotPublic) })?;
    check_records(observation, &manifest, &submission, &evidence).map_err(unreadable)?;

    let config = &evidence.config;
    let about_the_run = [&config.model, &config.cli]
        .into_iter()
        .chain(&config.effort)
        .chain(&evidence.answered_by)
        .chain(evidence.runtimes.keys())
        .chain(evidence.runtimes.values());
    for text in about_the_run {
        if let Some(reason) = private.found_in_record(text) {
            return Err((None, reason));
        }
    }

    let mut files = Vec::new();
    for artifact in &submission.files {
        let refused = |reason| -> Refusal { (Some(artifact.path.clone()), reason) };
        let bytes = fs::read(folder.join("objects").join(&artifact.sha256))
            .ok()
            .filter(|bytes| {
                bytes.len() as u64 == artifact.bytes && modeltest::digest(bytes) == artifact.sha256
            })
            .ok_or_else(|| refused(Reason::Unreadable))?;
        let text = String::from_utf8(bytes).map_err(|_| refused(Reason::NotText))?;
        let found = private
            .found_in(&artifact.path)
            .or_else(|| private.found_in(&text));
        if let Some(reason) = found {
            return Err(refused(reason));
        }
        files.push(OutgoingFile {
            path: artifact.path.clone(),
            lines: text.split_inclusive('\n').map(str::to_owned).collect(),
        });
    }
    // The claims are in the records whether or not their file is among the delivered ones.
    for claim in &submission.claims {
        let texts = std::iter::once(&claim.id)
            .chain(&claim.paths)
            .chain(&claim.receipts)
            .chain(&claim.explanation);
        for text in texts {
            if let Some(reason) = private.found_in(text) {
                return Err((Some("claims.json".to_owned()), reason));
            }
        }
    }

    let claims: Vec<modeltest::Claim> = submission
        .claims
        .iter()
        .map(|claim| modeltest::Claim {
            id: claim.id.clone(),
            state: claim.state,
            paths: claim.paths.clone(),
            receipts: claim.receipts.clone(),
            explanation: claim.explanation.clone(),
        })
        .collect();
    let submission = modeltest::Submission {
        v: submission.v,
        run: submission.run,
        manifest_sha256: submission.manifest_sha256,
        files: submission
            .files
            .iter()
            .map(|file| modeltest::Artifact {
                path: file.path.clone(),
                bytes: file.bytes,
                sha256: file.sha256.clone(),
            })
            .collect(),
        claims: claims.clone(),
    };
    let evidence = modeltest::Evidence {
        v: evidence.v,
        run: evidence.run,
        submission_sha256: submission.hash().map_err(unreadable)?,
        repeat: evidence.repeat,
        attempt: evidence.attempt,
        source: evidence.source,
        config: modeltest::Config {
            service: evidence.config.service,
            model: evidence.config.model,
            effort: evidence.config.effort,
            cli: evidence.config.cli,
            tools: TOOLS.to_owned(),
            budget: budget(manifest.level),
        },
        answered_by: evidence.answered_by,
        platform: evidence.platform,
        runtimes: evidence.runtimes,
        env_sha256: evidence.env_sha256,
        status: evidence.status,
        scope: evidence.scope,
        elapsed_ms: evidence.elapsed_ms,
        // Never sent, whatever the local record holds.
        quota: None,
        trace_sha256: evidence.trace_sha256,
        receipts: Vec::new(),
        checks: evidence.checks,
        claims,
    };
    // The score names the evidence by its hash, so it is computed again for what goes.
    let score = modeltest::score(&manifest, &evidence).map_err(unreadable)?;
    modeltest::verify(&manifest, &submission, &evidence, &score).map_err(unreadable)?;
    Ok(OutgoingSession {
        problem: observation.problem.clone(),
        manifest,
        submission,
        evidence,
        score,
        files,
    })
}

/// `json` with the characters a screen hides or obeys written as escapes, which mean the same in
/// JSON: what is seen is then all there is.
fn visible(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    for c in json.chars() {
        if matches!(
            c,
            '\u{7f}'..='\u{9f}'
                | '\u{ad}'
                | '\u{61c}'
                | '\u{200b}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}'
                | '\u{feff}'
        ) {
            out.push_str(&format!("\\u{:04x}", u32::from(c)));
        } else {
            out.push(c);
        }
    }
    out
}

fn effort_name(effort: Option<&str>) -> &str {
    effort.unwrap_or("default")
}

/// The one configuration asked for, at the CLI version its notes are of.
fn pick(own: &[Observation], args: &Args) -> Result<Configuration> {
    let is = |wanted: &Option<String>, value: &str| {
        wanted
            .as_deref()
            .is_none_or(|wanted| wanted.eq_ignore_ascii_case(value))
    };
    let found: BTreeSet<(&str, &str, Option<&str>)> = own
        .iter()
        .map(|run| &run.config)
        .filter(|config| {
            is(&args.service, &config.service)
                && is(&args.model, &config.model)
                && is(&args.effort, effort_name(config.effort.as_deref()))
        })
        .map(|config| {
            let effort = config.effort.as_deref();
            (config.service.as_str(), config.model.as_str(), effort)
        })
        .collect();
    let mut found = found.into_iter();
    let Some((service, model, effort)) = found.next() else {
        bail!("no such result of edition {EDITION} is on this computer; see `roomia scores`");
    };
    let others: Vec<_> = found.collect();
    if !others.is_empty() {
        let lines: Vec<String> = std::iter::once((service, model, effort))
            .chain(others)
            .map(|(service, model, effort)| {
                let effort = effort_name(effort);
                format!("  --service {service} --model {model} --effort {effort}")
            })
            .collect();
        bail!("name one of these results:\n{}", lines.join("\n"));
    }
    Ok(Configuration {
        service: service.to_owned(),
        model: model.to_owned(),
        effort: effort.map(str::to_owned),
        cli: scores::latest_cli(own, service, model, effort),
    })
}

/// The saved runs, by the SHA-256 of their evidence.
fn bundles(runs: &Path) -> Result<BTreeMap<String, PathBuf>> {
    let folders = match fs::read_dir(runs) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        folders => folders?,
    };
    let mut found = BTreeMap::new();
    for folder in folders {
        let folder = folder?.path();
        if folder.extension().is_some_and(|end| end == "partial") {
            continue;
        }
        if let Ok(evidence) = fs::read(folder.join("evidence.json")) {
            found.insert(modeltest::digest(&evidence), folder);
        }
    }
    Ok(found)
}

/// A file ready to be shown. It is saved, and nothing was sent.
struct Prepared {
    path: PathBuf,
    sha256: String,
    sessions: usize,
    left_out: Vec<LeftOut>,
    text: String,
}

fn outbox(store: &Store) -> PathBuf {
    store.dir().join("outbox")
}

fn prepare(store: &Store, entries: &[Entry], private: &Private, args: &Args) -> Result<Prepared> {
    let own: Vec<Observation> = store
        .load(EDITION, &[])?
        .observations
        .into_iter()
        .filter(|run| run.source == Source::Local)
        .collect();
    let config = pick(&own, args)?;
    let folders = bundles(&store.dir().join("runs").join(EDITION))?;
    let mut runs: Vec<&Observation> = own.iter().filter(|run| run.config == config).collect();
    runs.sort_by(|a, b| (&a.problem, a.repeat, a.at).cmp(&(&b.problem, b.repeat, b.at)));

    let mut seen = BTreeSet::new();
    let mut sessions = Vec::new();
    let mut left_out = Vec::new();
    for run in runs {
        // The same line may be there twice.
        if run.evidence_sha256.is_some() && !seen.insert(&run.evidence_sha256) {
            continue;
        }
        let built = run
            .evidence_sha256
            .as_ref()
            .and_then(|hash| folders.get(hash))
            .ok_or((None, Reason::Unreadable))
            .and_then(|folder| outgoing_session(entries, run, folder, private));
        match built {
            Ok(session) => sessions.push(session),
            Err((file, reason)) => left_out.push(LeftOut {
                session: if run.repeat == 0 {
                    run.problem.clone()
                } else {
                    format!("{} (repeat)", run.problem)
                },
                file,
                reason,
            }),
        }
    }
    if sessions.is_empty() {
        bail!(
            "nothing of this result can be sent:\n{}",
            left_out_text(&left_out)
        );
    }

    let count = sessions.len();
    let json = serde_json::to_string_pretty(&Outgoing {
        v: 1,
        kind: "roomia model test result",
        source: LABEL,
        edition: EDITION,
        service: &config.service,
        model: &config.model,
        effort: config.effort.as_deref(),
        cli: &config.cli,
        sessions,
    })?;
    let text = visible(&json) + "\n";
    ensure!(
        text.len() <= MAX_BYTES,
        "the file would have {} bytes, and at most {MAX_BYTES} can be sent",
        text.len()
    );
    // Each text was checked before; this is only in case one was forgotten.
    let whole = plain(&text);
    ensure!(
        !private.paths.iter().any(|path| whole.contains(path)),
        "the file holds the path of a folder of yours; nothing was saved or sent"
    );

    let sha256 = modeltest::digest(text.as_bytes());
    let name: String = [
        config.service.as_str(),
        config.model.as_str(),
        effort_name(config.effort.as_deref()),
    ]
    .join("-")
    .chars()
    .take(80)
    .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
    .collect();
    let folder = outbox(store);
    fs::create_dir_all(&folder)?;
    let path = folder.join(format!("{name}-{}.json", &sha256[..12]));
    atomic_write(&path, text.as_bytes())?;
    Ok(Prepared {
        path,
        sha256,
        sessions: count,
        left_out,
        text,
    })
}

fn left_out_text(left_out: &[LeftOut]) -> String {
    let lines: Vec<String> = left_out
        .iter()
        .map(|left| {
            let file = left
                .file
                .as_ref()
                .map(|file| format!(", {file}"))
                .unwrap_or_default();
            format!("  {}{file}: {}", left.session, left.reason.text())
        })
        .collect();
    lines.join("\n")
}

/// A file that was shown, with the bytes it had then.
#[derive(Debug)]
struct Shown {
    path: PathBuf,
    name: String,
    sha256: String,
    text: String,
}

/// The saved file whose bytes have this SHA-256. A file changed since it was shown has another.
fn shown(store: &Store, sha256: &str) -> Result<Shown> {
    let files = match fs::read_dir(outbox(store)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        files => Some(files?),
    };
    for file in files.into_iter().flatten() {
        let path = file?.path();
        if path.extension().is_none_or(|end| end != "json") {
            continue;
        }
        let bytes = fs::read(&path)?;
        if modeltest::digest(&bytes) == sha256 {
            let name = path.file_name().unwrap_or_default();
            return Ok(Shown {
                name: name.to_string_lossy().into_owned(),
                sha256: sha256.to_owned(),
                text: String::from_utf8(bytes)?,
                path,
            });
        }
    }
    bail!(
        "no file that was shown has this SHA-256, or it was changed since; nothing was sent. Run \
         `roomia scores send` to see it again"
    )
}

/// The calls to GitHub's API, made as the person.
trait GitHub {
    fn api(&mut self, method: &str, path: &str, body: Option<&Value>) -> Result<Value>;

    fn wait(&mut self) {
        thread::sleep(Duration::from_secs(2));
    }
}

/// The person's own `gh`, which keeps its login to itself.
struct Gh;

impl GitHub for Gh {
    fn api(&mut self, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
        let mut command = roomia_platform::programs::command("gh");
        command
            .args(["api", "--hostname", "github.com", "--method", method])
            .args(["--header", "Accept: application/vnd.github+json"])
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_NO_UPDATE_NOTIFIER", "1")
            .env("NO_COLOR", "1")
            // Its requests are never written out.
            .env_remove("GH_DEBUG")
            .env_remove("DEBUG")
            .env_remove("GH_REPO")
            .env_remove("GH_HOST")
            .env_remove("GH_FORCE_TTY")
            .env_remove("CLICOLOR_FORCE");
        // Kept until gh has ended.
        let mut input = tempfile::NamedTempFile::new()?;
        if let Some(body) = body {
            serde_json::to_writer(&mut input, body)?;
            input.flush()?;
            command.arg("--input").arg(input.path());
        }
        command.arg(path);
        let output = adapter::capture(command, GH_TIMEOUT)?;
        if !output.status.success() {
            let errors = String::from_utf8_lossy(&output.stderr);
            let error: String = errors
                .lines()
                .rfind(|line| !line.trim().is_empty())
                .unwrap_or("gh failed and did not say why")
                .chars()
                .filter(|c| !c.is_control())
                .take(300)
                .collect();
            bail!(error);
        }
        serde_json::from_slice(&output.stdout).context("the answer of gh cannot be read")
    }
}

fn base64(bytes: &[u8]) -> String {
    const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let byte = |at: usize| u32::from(chunk.get(at).copied().unwrap_or(0));
        let bits = (byte(0) << 16) | (byte(1) << 8) | byte(2);
        for at in 0..4 {
            if at <= chunk.len() {
                let letter = (bits >> (18 - 6 * at)) & 63;
                out.push(char::from(LETTERS[letter as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// A text of an answer that goes into the path of the next call.
fn name_in(answer: &Value, field: &str) -> Result<String> {
    answer[field]
        .as_str()
        .filter(|name| {
            !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/'))
        })
        .map(str::to_owned)
        .with_context(|| format!("GitHub's answer has no {field}"))
}

/// Opens the pull request with the file, and nothing else in it. Returns its address.
fn open_request(github: &mut dyn GitHub, shown: &Shown) -> Result<String> {
    let head: Value = serde_json::from_str(&shown.text)?;
    let title = format!(
        "Model test result {LABEL}: {} {}, effort {}",
        head["service"].as_str().unwrap_or_default(),
        head["model"].as_str().unwrap_or_default(),
        effort_name(head["effort"].as_str()),
    );

    let user = github
        .api("GET", "user", None)
        .context("reading your GitHub login")?;
    let login = name_in(&user, "login")?;
    let id = user["id"]
        .as_u64()
        .context("GitHub's answer has no user id")?;
    let base = github
        .api(
            "GET",
            &format!("repos/{REPOSITORY}/git/ref/heads/{BASE}"),
            None,
        )
        .context("reading roomia's repository")?;
    let base = name_in(&base["object"], "sha")?;
    let own = login.eq_ignore_ascii_case(OWNER);
    let repository = if own {
        REPOSITORY.to_owned()
    } else {
        let fork = github
            .api(
                "POST",
                &format!("repos/{REPOSITORY}/forks"),
                Some(&json!({"default_branch_only": true})),
            )
            .context("making your copy of the repository")?;
        name_in(&fork, "full_name")?
    };

    // The branch starts at roomia's own last commit, never at the fork's: what the person has in
    // the fork stays out of the pull request. The time lets a failed try be made again.
    let time = Utc::now().format("%Y%m%d%H%M%S");
    let branch = format!("model-test-{}-{time}", &shown.sha256[..12]);
    let reference = json!({"ref": format!("refs/heads/{branch}"), "sha": base});
    let refs = format!("repos/{repository}/git/refs");
    let mut tries = if own { 1 } else { FORK_TRIES };
    loop {
        tries -= 1;
        match github.api("POST", &refs, Some(&reference)) {
            Ok(_) => break,
            Err(_) if tries > 0 => github.wait(),
            Err(error) => return Err(error.context("making a branch for the file")),
        }
    }

    // Without an author GitHub would use the name and e-mail of the person's profile.
    let author = json!({
        "name": login,
        "email": format!("{id}+{login}@users.noreply.github.com"),
    });
    github
        .api(
            "PUT",
            &format!(
                "repos/{repository}/contents/{FOLDER}/{EDITION}/{}",
                shown.name
            ),
            Some(&json!({
                "message": title,
                "content": base64(shown.text.as_bytes()),
                "branch": branch,
                "author": author,
                "committer": author,
            })),
        )
        .context("adding the file to the branch")?;
    let request = github
        .api(
            "POST",
            &format!("repos/{REPOSITORY}/pulls"),
            Some(&json!({
                "title": title,
                "head": format!("{login}:{branch}"),
                "base": BASE,
                "body": format!(
                    "A model test result {LABEL}, sent with `roomia scores send`.\n\nSHA-256 of \
                     the file: `{}`",
                    shown.sha256
                ),
            })),
        )
        .context("opening the pull request")?;
    request["html_url"]
        .as_str()
        .filter(|url| url.starts_with("https://github.com/"))
        .map(str::to_owned)
        .context("GitHub did not give the address of the pull request")
}

/// What came of a confirmed file.
#[derive(Debug, PartialEq, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Sent {
    Opened {
        url: String,
    },
    /// `gh` is missing or failed: the person can add the saved file on the page.
    Saved {
        path: String,
        page: &'static str,
        problem: String,
    },
}

fn send(github: &mut dyn GitHub, shown: &Shown) -> Sent {
    match open_request(github, shown) {
        Ok(url) => Sent::Opened { url },
        Err(error) => Sent::Saved {
            path: shown.path.display().to_string(),
            page: PAGE,
            problem: format!("{error:#}"),
        },
    }
}

/// Sends the shown file and says what came of it.
fn send_shown(store: &Store, sha256: &str, json: bool, person: bool) -> Result<()> {
    ensure!(
        env::var_os("ROOMIA_ROLE").is_none(),
        "sending a result needs a person outside a roomia call; nothing was sent"
    );
    let sent = send(&mut Gh, &shown(store, sha256)?);
    let mut out = io::stdout();
    if json {
        writeln!(out, "{}", serde_json::to_string(&sent)?)?;
        return Ok(());
    }
    match sent {
        Sent::Opened { url } => writeln!(out, "Sent. The pull request is {url}")?,
        Sent::Saved {
            path,
            page,
            problem,
        } => {
            writeln!(
                out,
                "No pull request was opened: {problem}\nThe file is saved in {path}\nYou can add \
                 it yourself at {page}"
            )?;
            if person {
                let _ = roomia_platform::desktop::open(OsStr::new(page));
            }
        }
    }
    Ok(())
}

fn at_terminal() -> bool {
    env::var_os("ROOMIA_ROLE").is_none() && io::stdin().is_terminal() && io::stdout().is_terminal()
}

fn ask(question: &str) -> Result<String> {
    let mut out = io::stdout();
    write!(out, "{question} ")?;
    out.flush()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    Ok(answer.trim().to_ascii_lowercase())
}

pub fn run(args: &Args) -> Result<()> {
    let store = Store::open()?;
    let person = at_terminal() && !args.json;
    if let Some(sha256) = &args.confirm {
        return send_shown(&store, sha256, args.json, person);
    }
    let private = Private::of_this_computer()?;
    let prepared = prepare(&store, &catalog::problems(EDITION), &private, args)?;
    let mut out = io::stdout();
    if args.json {
        let event = json!({
            "event": "prepared",
            "path": prepared.path.display().to_string(),
            "sha256": prepared.sha256,
            "sessions": prepared.sessions,
            "left_out": prepared.left_out,
            "text": prepared.text,
        });
        writeln!(out, "{event}")?;
        return Ok(());
    }

    write!(out, "{}", prepared.text)?;
    writeln!(
        out,
        "\nThe text above is the whole file: {} sessions, {} bytes, SHA-256 {}.\nIt is saved in {}",
        prepared.sessions,
        prepared.text.len(),
        prepared.sha256,
        prepared.path.display()
    )?;
    if !prepared.left_out.is_empty() {
        writeln!(out, "Not in it:\n{}", left_out_text(&prepared.left_out))?;
    }
    writeln!(
        out,
        "Sending it opens a pull request on {REPOSITORY} with your GitHub login. Everybody can \
         read it."
    )?;
    if !person {
        writeln!(
            out,
            "Nothing was sent. To send exactly this file: roomia scores send --confirm {}",
            prepared.sha256
        )?;
        return Ok(());
    }
    if matches!(ask("Send this file? [y/N]")?.as_str(), "y" | "yes") {
        send_shown(&store, &prepared.sha256, false, true)
    } else {
        writeln!(out, "Nothing was sent. The result stays on this computer.")?;
        Ok(())
    }
}

/// The choice at the end of a run. Without a person at the terminal the result is kept.
pub fn offer(service: &str, model: &str, effort: Option<&str>) -> Result<()> {
    if !at_terminal() {
        return Ok(());
    }
    let answer = ask(
        "\nKeep the result on this computer, or send it to roomia as well? You see the file \
         first. [KEEP/send]",
    )?;
    if answer != "send" {
        println!("Kept on this computer. `roomia scores send` can send it later.");
        return Ok(());
    }
    run(&Args {
        service: Some(service.to_owned()),
        model: Some(model.to_owned()),
        effort: Some(effort_name(effort).to_owned()),
        confirm: None,
        json: false,
    })
}

#[cfg(test)]
mod tests {
    // Only the tests that need no graded run are left where nothing can be graded.
    #![cfg_attr(not(unix), allow(dead_code, unused_imports))]

    use super::*;
    use roomia_core::scores::{Family, Level, Panel, Status, VERSION};
    use roomia_modeltest::travel_notice::{NOTICE_FILE, TravelNotice};

    const PLANTED: [&str; 6] = [
        "zephyrine",
        "quasar-box",
        "violet",
        "max-20x",
        "before_bp",
        "secret-project",
    ];

    fn private() -> Private {
        Private::new(
            &["/home/zephyrine".to_owned()],
            &["zephyrine".to_owned()],
            "quasar-box.lan",
            &["violet".to_owned()],
        )
    }

    fn all() -> Args {
        Args {
            service: None,
            model: None,
            effort: None,
            confirm: None,
            json: false,
        }
    }

    fn entry(seed: u64) -> Entry {
        let make = |level: u8, seed: u64| -> Result<Box<dyn modeltest::Problem>> {
            Ok(Box::new(TravelNotice::new(level, seed)?))
        };
        let problem = make(1, seed).unwrap();
        let manifest = problem.manifest();
        Entry {
            id: format!("notice-{seed}"),
            family: manifest.family,
            level: 1,
            seed,
            cluster: manifest.cluster.clone(),
            make,
        }
    }

    struct Bench {
        dir: tempfile::TempDir,
        entries: Vec<Entry>,
    }

    impl Bench {
        fn new() -> Self {
            Self {
                dir: tempfile::tempdir().unwrap(),
                entries: (1..=4).map(entry).collect(),
            }
        }

        fn store(&self) -> Store {
            Store::at(self.dir.path().join("scores"))
        }

        fn prepare(&self) -> Result<Prepared> {
            prepare(&self.store(), &self.entries, &private(), &all())
        }

        /// Saves a graded run as `roomia scores test` does, with quota figures planted in it.
        fn add(&self, seed: u64, delivered: &[u8], explanation: &str, cli: &str) {
            let entry = &self.entries[seed as usize - 1];
            let problem = entry.build().unwrap();
            let folder = tempfile::tempdir().unwrap();
            fs::write(folder.path().join(NOTICE_FILE), delivered).unwrap();
            let run = modeltest::Run {
                id: format!("20261228T100000Z-{seed}"),
                config: modeltest::Config {
                    service: "claude".to_owned(),
                    model: "model-a".to_owned(),
                    effort: None,
                    cli: cli.to_owned(),
                    tools: TOOLS.to_owned(),
                    budget: budget(1),
                },
                answered_by: Some("model-a".to_owned()),
                source: modeltest::Source::Attested,
                attempt: 1,
                repeat: 0,
                scope: modeltest::Scope::Pass,
                receipts: Vec::new(),
                quota: Some(vec![modeltest::Window {
                    id: "violet max-20x weekly".to_owned(),
                    before_bp: Some(4321),
                    after_bp: Some(8765),
                    reset_at: None,
                }]),
            };
            let claims = vec![modeltest::Claim {
                id: "contacts".to_owned(),
                state: modeltest::State::Done,
                paths: vec![NOTICE_FILE.to_owned()],
                receipts: Vec::new(),
                explanation: Some(explanation.to_owned()),
            }];
            let bundle = modeltest::grade(problem.as_ref(), folder.path(), run, claims).unwrap();
            let runs = self.store().dir().join("runs").join(EDITION);
            fs::create_dir_all(&runs).unwrap();
            bundle.save(&runs.join(format!("run-{seed}"))).unwrap();
            fs::write(
                runs.join("log.jsonl"),
                "{\"account\":\"violet\",\"reason\":\"/home/zephyrine/secret-project\"}\n",
            )
            .unwrap();
            let observation = Observation {
                v: VERSION,
                edition: EDITION.to_owned(),
                panel: Panel::Public,
                batch: "b1".to_owned(),
                problem: entry.id.clone(),
                cluster: entry.cluster.clone(),
                family: Family::Document,
                level: Level::One,
                config: Configuration {
                    service: "claude".to_owned(),
                    model: "model-a".to_owned(),
                    effort: None,
                    cli: cli.to_owned(),
                },
                answered_by: Some("model-a".to_owned()),
                repeat: 0,
                status: Status::Finished,
                usable: Some(false),
                coverage: None,
                false_done: 0,
                seconds: 2.0,
                source: Source::Local,
                at: Utc::now(),
                evidence_sha256: Some(bundle.score.evidence_sha256.clone()),
            };
            self.store().append(&observation).unwrap();
        }
    }

    /// Answers as GitHub does, and fails at the path that ends with `fails`.
    #[derive(Default)]
    struct Fake {
        login: &'static str,
        fails: Option<&'static str>,
        calls: Vec<(String, String, Value)>,
    }

    impl GitHub for Fake {
        fn api(&mut self, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
            let body = body.cloned().unwrap_or_default();
            self.calls.push((method.to_owned(), path.to_owned(), body));
            if self.fails.is_some_and(|end| path.ends_with(end)) {
                bail!("gh: Not Found (HTTP 404)");
            }
            Ok(match path {
                "user" => json!({
                    "login": self.login,
                    "id": 7,
                    "name": "Zephyrine Real",
                    "email": "real@example.com",
                }),
                _ if path.ends_with("/forks") => json!({"full_name": "octo/roomia-1"}),
                _ if path.ends_with("/heads/main") => json!({"object": {"sha": "abc123"}}),
                _ if path.ends_with("/pulls") => {
                    json!({"html_url": "https://github.com/MatMoreiraG/roomia/pull/9"})
                }
                _ => json!({}),
            })
        }

        fn wait(&mut self) {}
    }

    fn assert_nothing_planted(text: &str) {
        let text = text.to_lowercase();
        for planted in PLANTED {
            assert!(!text.contains(planted), "{planted} is in:\n{text}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn planted_names_paths_accounts_and_quota_never_go_and_the_cause_is_named() -> Result<()> {
        let bench = Bench::new();
        bench.add(1, "# Notice\nviagem é aqui\n".as_bytes(), "all done", "1.0");
        bench.add(2, b"see /home/zephyrine/secret-project/a\n", "done", "1.0");
        bench.add(3, b"built on Quasar-Box\n", "done", "1.0");
        bench.add(4, b"# Notice\n", "asked Zephyrine about it", "1.0");
        let prepared = bench.prepare()?;
        assert_nothing_planted(&prepared.text);
        assert_eq!(prepared.sessions, 1);
        let left = |seed: u64, file: &str, reason| LeftOut {
            session: format!("notice-{seed}"),
            file: Some(file.to_owned()),
            reason,
        };
        assert_eq!(
            prepared.left_out,
            [
                left(2, NOTICE_FILE, Reason::HomeFolder),
                left(3, NOTICE_FILE, Reason::HostName),
                left(4, "claims.json", Reason::UserName),
            ]
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn an_account_in_the_version_or_a_file_that_is_no_text_stays_out() -> Result<()> {
        let bench = Bench::new();
        bench.add(1, b"# Notice\n", "done", "1.0 (violet)");
        let error = bench.prepare().map(|_| ()).unwrap_err().to_string();
        assert!(error.contains("name of an account"), "{error}");

        let bench = Bench::new();
        bench.add(1, b"\xff\xfe", "done", "1.0");
        let error = bench.prepare().map(|_| ()).unwrap_err().to_string();
        assert!(error.contains("not text"), "{error}");
        assert!(!outbox(&bench.store()).exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn the_file_has_the_four_records_and_the_delivery_and_they_still_verify() -> Result<()> {
        let bench = Bench::new();
        let delivered = "# Notice\r\n\tviagem \u{202e}é aqui\nno end of line";
        bench.add(1, delivered.as_bytes(), "all done", "1.0");
        let prepared = bench.prepare()?;
        // A character that turns the text around is shown, not obeyed.
        assert!(!prepared.text.contains('\u{202e}'));
        assert!(prepared.text.contains("\\u202e"));

        let file: Value = serde_json::from_str(&prepared.text)?;
        assert_eq!(file["source"], "from the community");
        let session = &file["sessions"][0];
        let record = |name: &str| serde_json::to_vec(&session[name]);
        let manifest = modeltest::Manifest::parse(&record("manifest")?)?;
        let submission = modeltest::Submission::parse(&record("submission")?)?;
        let evidence = modeltest::Evidence::parse(&record("evidence")?)?;
        let score = modeltest::Score::parse(&record("score")?)?;
        modeltest::verify(&manifest, &submission, &evidence, &score)?;
        assert_eq!(evidence.quota, None);

        let lines = session["files"][0]["lines"].as_array().unwrap();
        let joined: String = lines.iter().filter_map(Value::as_str).collect();
        assert_eq!(joined, delivered);
        assert_eq!(
            modeltest::digest(joined.as_bytes()),
            submission.files[0].sha256
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn what_was_shown_is_sent_byte_for_byte_and_nothing_else() -> Result<()> {
        let bench = Bench::new();
        bench.add(1, "# Notice\nviagem é aqui\n".as_bytes(), "done", "1.0");
        let prepared = bench.prepare()?;
        let shown = shown(&bench.store(), &prepared.sha256)?;
        let mut github = Fake {
            login: "octo",
            ..Fake::default()
        };
        let sent = send(&mut github, &shown);
        assert_eq!(
            sent,
            Sent::Opened {
                url: "https://github.com/MatMoreiraG/roomia/pull/9".to_owned()
            }
        );
        let made: Vec<&str> = github.calls.iter().map(|call| call.0.as_str()).collect();
        assert_eq!(made, ["GET", "GET", "POST", "POST", "PUT", "POST"]);
        for (_, path, body) in &github.calls {
            assert_nothing_planted(&format!("{path} {body}"));
            assert!(!body.to_string().contains("real@example.com"));
        }
        // The branch is in the fork and starts at roomia's own commit.
        assert_eq!(github.calls[3].1, "repos/octo/roomia-1/git/refs");
        assert_eq!(github.calls[3].2["sha"], "abc123");
        let (_, path, body) = &github.calls[4];
        let start = "repos/octo/roomia-1/contents/community/model-test/2026.1/";
        assert!(path.starts_with(start), "{path}");
        assert_eq!(body["content"], base64(prepared.text.as_bytes()));
        assert_eq!(body["author"]["email"], "7+octo@users.noreply.github.com");
        let title = github.calls[5].2["title"].as_str().unwrap();
        assert!(title.contains("from the community"), "{title}");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_file_changed_after_it_was_shown_is_not_sent() -> Result<()> {
        let bench = Bench::new();
        bench.add(1, b"# Notice\n", "done", "1.0");
        let prepared = bench.prepare()?;
        fs::write(&prepared.path, format!("{} ", prepared.text))?;
        let error = shown(&bench.store(), &prepared.sha256).unwrap_err();
        assert!(error.to_string().contains("nothing was sent"), "{error}");
        Ok(())
    }

    fn some_file() -> Shown {
        Shown {
            path: "/scores/outbox/a.json".into(),
            name: "a.json".to_owned(),
            sha256: modeltest::digest(b"{}"),
            text: "{}".to_owned(),
        }
    }

    #[test]
    fn when_gh_fails_the_file_stays_saved_and_the_page_is_given() {
        for (fails, calls) in [("user", 1), ("/git/refs", 3 + FORK_TRIES), ("/pulls", 6)] {
            let mut github = Fake {
                login: "octo",
                fails: Some(fails),
                ..Fake::default()
            };
            let Sent::Saved {
                path,
                page,
                problem,
            } = send(&mut github, &some_file())
            else {
                panic!("sent though {fails} failed");
            };
            assert_eq!(github.calls.len(), calls);
            assert_eq!((path.as_str(), page), ("/scores/outbox/a.json", PAGE));
            assert!(problem.contains("HTTP 404"), "{problem}");
        }
    }

    #[test]
    fn the_owner_of_the_repository_needs_no_fork() {
        let mut github = Fake {
            login: "matmoreirag",
            ..Fake::default()
        };
        let sent = send(&mut github, &some_file());
        assert!(matches!(sent, Sent::Opened { .. }), "{sent:?}");
        assert!(!github.calls.iter().any(|call| call.1.ends_with("/forks")));
        assert_eq!(github.calls[2].1, "repos/MatMoreiraG/roomia/git/refs");
    }

    #[test]
    fn names_are_found_as_words_and_paths_however_they_are_written() {
        let private = Private::new(
            &["/home/mat".to_owned(), "C:\\Users\\mat".to_owned()],
            &["mat".to_owned()],
            "box.lan",
            &[],
        );
        for (text, reason) in [
            ("in /home/mat/x", Some(Reason::HomeFolder)),
            ("%2Fhome%2Fmat", Some(Reason::HomeFolder)),
            (r#"{"p":"\/home\/mat"}"#, Some(Reason::HomeFolder)),
            (r#""C:\\Users\\Mat\\x""#, Some(Reason::HomeFolder)),
            ("-home-mat-lab", Some(Reason::UserName)),
            (r#""by:\nMat""#, Some(Reason::UserName)),
            ("ran on BOX", Some(Reason::HostName)),
            ("the format of a matrix in a mailbox", None),
        ] {
            assert_eq!(private.found_in(text), reason, "{text}");
        }
        let local = Private::new(&[], &[], "localhost", &[]);
        assert_eq!(local.found_in("http://localhost:80"), None);
    }

    #[test]
    fn base64_pads_its_end() {
        for (bytes, expected) in [
            ("", ""),
            ("a", "YQ=="),
            ("ab", "YWI="),
            ("abc", "YWJj"),
            ("a:bc?>", "YTpiYz8+"),
        ] {
            assert_eq!(base64(bytes.as_bytes()), expected);
        }
    }
}
