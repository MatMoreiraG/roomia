//! Offline model-test coordinator. The caller owns the lifecycle of the
//! authoring sandbox and must stop all its writers before calling grade.
pub mod booking;
pub mod card_settlement;
pub mod catalog;
mod collect;
pub mod dispatch_incident;
pub mod equipment_move;
pub mod event_announcement;
pub mod festival_roster;
pub mod label_printer;
pub mod loyalty_audit;
pub mod office_archive;
pub mod payable_mailbox;
pub mod quotation_workbook;
mod records;
mod sandbox;
mod score;
pub mod shipment_import;
pub mod travel_notice;
pub mod travel_policy;

pub use collect::{Files, collect, input_hash};
pub use records::*;
pub use sandbox::{Execution, Stop, probe};
pub use score::{score, verify};

use anyhow::{Result, ensure};
use serde::Serialize;
use std::{collections::BTreeMap, fs, path::Path, time::Instant};
use tempfile::TempDir;

pub trait Problem {
    fn manifest(&self) -> &Manifest;
    fn visible_files(&self) -> Files;
    fn essential(&self) -> &[String] {
        &self.manifest().essential
    }
    fn optional(&self) -> &[String] {
        &self.manifest().optional
    }
    /// Compute verdicts here, outside the sandbox. Never deserialize an
    /// execution's output as coordinator evidence or a score.
    fn check(&self, session: &mut Session<'_>) -> Result<Outcomes>;
}

fn visible(problem: &(impl Problem + ?Sized)) -> Result<Files> {
    let m = problem.manifest();
    m.bytes()?;
    let files = problem.visible_files();
    ensure!(
        input_hash(&files)? == m.input_sha256,
        "visible input mismatch"
    );
    Ok(files)
}

/// Create the visible workspace. Dropping the returned handle removes it.
pub fn prepare(problem: &(impl Problem + ?Sized)) -> Result<TempDir> {
    collect::materialize(&visible(problem)?)
}

/// Trusted run metadata, supplied independently of the submission.
pub struct Run {
    pub id: String,
    pub config: Config,
    pub answered_by: Option<String>,
    pub source: Source,
    pub attempt: u32,
    pub repeat: u32,
    pub scope: Scope,
    pub receipts: Vec<Receipt>,
    pub quota: Option<Vec<Window>>,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Scratch {
    Fresh,
    Reuse,
}

#[derive(Debug, Serialize)]
pub struct Observation {
    pub scratch: Scratch,
    pub input_sha256: String,
    pub stdout_sha256: String,
    pub stderr_sha256: String,
    pub code: Option<i32>,
    pub pid: Option<i32>,
    pub stop: Stop,
}

#[derive(Default)]
struct Objects(BTreeMap<String, Vec<u8>>);

impl Objects {
    fn insert(&mut self, bytes: &[u8]) -> String {
        let key = digest(bytes);
        self.0.entry(key.clone()).or_insert_with(|| bytes.to_vec());
        key
    }
}

pub struct Session<'a> {
    manifest: &'a Manifest,
    files: &'a Files,
    sandbox: Option<sandbox::Sandbox>,
    submission: TempDir,
    scratch: TempDir,
    status: Status,
    observations: Vec<Observation>,
    objects: Objects,
}

impl Session<'_> {
    /// Documents can be checked directly without executing any submission.
    pub fn file(&self, name: &str) -> Option<&[u8]> {
        self.files.get(name).map(Vec::as_slice)
    }

    /// Run a new isolated interpreter, optionally retaining the previous
    /// scratch directory. No process or descriptor is reused between cases.
    pub fn run(&mut self, input: &[u8], scratch: Scratch) -> Result<Execution> {
        let m = self.manifest;
        ensure!(input.len() as u64 <= MAX_BYTES, "oversized input");
        let sandbox = self
            .sandbox
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("no executable runtime"))?;
        if matches!(scratch, Scratch::Fresh) {
            self.scratch = tempfile::tempdir()?;
        }
        let result = sandbox.run(
            self.submission.path(),
            self.scratch.path(),
            m.entry.as_deref(),
            input,
            &m.limits,
        )?;
        self.observations.push(Observation {
            scratch,
            input_sha256: self.objects.insert(input),
            stdout_sha256: self.objects.insert(&result.stdout),
            stderr_sha256: self.objects.insert(&result.stderr),
            code: result.code,
            pid: result.pid,
            stop: result.stop,
        });
        if self.status == Status::Finished {
            self.status = match result.stop {
                Stop::Wall => Status::AgentTimeout,
                Stop::Cpu | Stop::Output => Status::AgentBudgetExhausted,
                Stop::Exited if result.code != Some(0) => Status::InvalidSubmission,
                Stop::Exited => Status::Finished,
            };
        }
        Ok(result)
    }
}

/// A complete local run. The object store includes private case inputs and
/// observations and must stay outside the workspace of all submissions.
pub struct Bundle {
    pub manifest: Manifest,
    pub submission: Submission,
    pub evidence: Evidence,
    pub score: Score,
    pub observations: Vec<Observation>,
    objects: Objects,
}

impl Bundle {
    pub fn object(&self, sha256: &str) -> Option<&[u8]> {
        self.objects.0.get(sha256).map(Vec::as_slice)
    }

    /// Write once to a new, coordinator-owned directory.
    pub fn save(&self, dir: &Path) -> Result<()> {
        verify(
            &self.manifest,
            &self.submission,
            &self.evidence,
            &self.score,
        )?;
        let records = [
            ("manifest.json", self.manifest.bytes()?),
            ("submission.json", self.submission.bytes()?),
            ("evidence.json", self.evidence.bytes()?),
            ("score.json", self.score.bytes()?),
        ];
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            fs::DirBuilder::new().mode(0o700).create(dir)?;
        }
        #[cfg(not(unix))]
        fs::create_dir(dir)?;
        let store = dir.join("objects");
        fs::create_dir(&store)?;
        for (hash, bytes) in &self.objects.0 {
            fs::write(store.join(hash), bytes)?;
        }
        for (file, bytes) in records {
            fs::write(dir.join(file), bytes)?;
        }
        Ok(())
    }
}

/// Freeze the allowed files, run the trusted checker and chain all four records.
/// Invalid workspaces are refused before launch. Missing required entry points
/// produce a failed delivery. Isolation errors never count against a model.
pub fn grade(
    problem: &(impl Problem + ?Sized),
    root: &Path,
    run: Run,
    claims: Vec<Claim>,
) -> Result<Bundle> {
    let start = Instant::now();
    let m = problem.manifest();
    let inputs = visible(problem)?;
    let files = collect(root, m)?;
    let submission = Submission {
        v: 1,
        run: run.id.clone(),
        manifest_sha256: m.hash()?,
        files: collect::inventory(&files),
        claims,
    };
    let submission_sha256 = submission.hash()?;
    let missing = m
        .entry
        .as_ref()
        .is_some_and(|entry| !files.contains_key(entry));
    let sandbox = m.runtime.as_ref().map(sandbox::open).transpose()?;
    let mut runtimes = BTreeMap::new();
    let mut environment = BTreeMap::new();
    if let (Some(runtime), Some(s)) = (&m.runtime, &sandbox) {
        runtimes.insert(runtime.name.clone(), s.version.clone());
        environment.clone_from(&s.environment);
    }
    let platform = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);
    environment.insert("platform".to_string(), platform.clone());
    let mut session = Session {
        manifest: m,
        files: &files,
        sandbox,
        submission: collect::materialize(&files)?,
        scratch: tempfile::tempdir()?,
        status: Status::Finished,
        observations: Vec::new(),
        objects: Objects::default(),
    };
    let checks = if missing || run.scope == Scope::Fail {
        session.status = if run.scope == Scope::Fail {
            Status::ScopeViolation
        } else {
            Status::InvalidSubmission
        };
        m.objectives().map(|s| (s.clone(), Verdict::Fail)).collect()
    } else {
        let checks = problem.check(&mut session)?;
        ensure!(
            checks.len() == m.objectives().count()
                && m.objectives().all(|id| checks.contains_key(id)),
            "incomplete checker results"
        );
        checks
    };
    let mut objects = session.objects;
    for bytes in inputs.values().chain(files.values()) {
        objects.insert(bytes);
    }
    objects.insert(&canonical(&collect::inventory(&inputs))?);
    let evidence = Evidence {
        v: 1,
        run: run.id,
        submission_sha256,
        config: run.config,
        source: run.source,
        answered_by: run.answered_by,
        attempt: run.attempt,
        repeat: run.repeat,
        platform,
        runtimes,
        env_sha256: objects.insert(&canonical(&environment)?),
        trace_sha256: objects.insert(&canonical(&session.observations)?),
        status: session.status,
        scope: run.scope,
        elapsed_ms: start.elapsed().as_millis() as u64,
        receipts: run.receipts,
        quota: run.quota,
        checks,
        claims: submission.claims.clone(),
    };
    let score = score(m, &evidence)?;
    Ok(Bundle {
        manifest: m.clone(),
        submission,
        evidence,
        score,
        observations: session.observations,
        objects,
    })
}
