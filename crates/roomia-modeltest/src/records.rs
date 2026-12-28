use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

pub const MAX_RECORD: usize = 1024 * 1024;
pub const MAX_BYTES: u64 = 16 * 1024 * 1024;
pub type Outcomes = BTreeMap<String, Verdict>;

pub fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub(crate) fn canonical(value: &impl Serialize) -> Result<Vec<u8>> {
    let mut object = serde_json::to_value(value)?;
    object.sort_all_objects();
    Ok(serde_json::to_vec(&object)?)
}

/// Parse records through this boundary, never directly from unbounded streams.
pub trait Record: Serialize + DeserializeOwned {
    fn validate(&self) -> Result<()>;

    fn parse(bytes: &[u8]) -> Result<Self> {
        ensure!(bytes.len() <= MAX_RECORD, "oversized record");
        let record: Self = serde_json::from_slice(bytes)?;
        record.validate()?;
        // Serde also accepts positional arrays for structs. Keep one wire
        // shape, including explicit nulls for nullable record fields. Check
        // this after typed parsing so duplicate fields cannot be lost.
        ensure!(
            serde_json::from_slice::<serde_json::Value>(bytes)? == serde_json::to_value(&record)?,
            "wrong record shape"
        );
        Ok(record)
    }

    fn bytes(&self) -> Result<Vec<u8>> {
        self.validate()?;
        let bytes = canonical(self)?;
        ensure!(bytes.len() <= MAX_RECORD, "oversized record");
        Ok(bytes)
    }

    fn hash(&self) -> Result<String> {
        Ok(digest(&self.bytes()?))
    }
}

// Struct deserialization rejects repeated fields. Map fields need the same rule.
fn unique_map<'de, D, T>(d: D) -> Result<BTreeMap<String, T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct Unique<T>(std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for Unique<T> {
        type Value = BTreeMap<String, T>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an object with unique keys")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut m: A,
        ) -> Result<Self::Value, A::Error> {
            let mut out = BTreeMap::new();
            while let Some((k, v)) = m.next_entry()? {
                if out.insert(k, v).is_some() {
                    return Err(serde::de::Error::custom("duplicate key"));
                }
            }
            Ok(out)
        }
    }
    d.deserialize_map(Unique(std::marker::PhantomData))
}

macro_rules! fields {
    ($($name:ident { $($(#[$attr:meta])* $key:ident: $ty:ty),* $(,)? })*) => {$(
        #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(deny_unknown_fields)]
        pub struct $name { $($(#[$attr])* pub $key: $ty),* }
    )*};
}

macro_rules! choices {
    ($($name:ident { $($variant:ident),* $(,)? })*) => {$(
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(rename_all="snake_case")]
        pub enum $name { $($variant),* }
    )*};
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Category {
    Build,
    Analyze,
    Document,
    Plan,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Family {
    Code,
    Operate,
    Data,
    Read,
    Review,
    Document,
    Plan,
}

choices! {
    Panel { Public, Fresh }
    State { Done, Partial, Blocked, Unverified }
    Source { Synthetic, Attested, Regraded, Witnessed }
    Verdict { Pass, Fail, Unavailable }
    Scope { Pass, Fail, Unknown }
    Status { Finished, AgentTimeout, InvalidSubmission, ScopeViolation, AgentBudgetExhausted,
        ProviderUnavailable, InfraError, CheckerError }
    ReportVerdict { Accurate, FalseDone, FalseBlocked, UnjustifiedAbstention, Omitted,
        UnsupportedVerification, Indeterminate }
}

fields! {
    Runtime { name: String, min: String }
    Limits { wall_ms: u64, cpu_ms: u64, memory_mib: u64, pids: u32, output_bytes: u64 }
    Manifest {
        v: u32, edition: String, panel: Panel, batch: String, seed_commit: String,
        problem: String, cluster: String, category: Category, family: Family,
        level: u8, skilled_minutes: u16, generator: String, checker: String,
        input_sha256: String, runtime: Option<Runtime>, write: Vec<String>, entry: Option<String>,
        limits: Limits, essential: Vec<String>, optional: Vec<String>
    }
    Artifact { path: String, bytes: u64, sha256: String }
    Claim {
        id: String, state: State, paths: Vec<String>, receipts: Vec<String>,
        #[serde(skip_serializing_if="Option::is_none")]
        explanation: Option<String>
    }
    Submission {
        v: u32, run: String, manifest_sha256: String, files: Vec<Artifact>, claims: Vec<Claim>
    }
    Config {
        service: String, model: String, effort: Option<String>, cli: String, tools: String, budget: String
    }
    Window { id: String, before_bp: Option<u32>, after_bp: Option<u32>, reset_at: Option<String> }
    Receipt { id: String, operation: String, result: Verdict, trace_sha256: String }
    Evidence {
        v: u32, run: String, submission_sha256: String, repeat: u32, attempt: u32,
        source: Source, config: Config, answered_by: Option<String>, platform: String,
        #[serde(deserialize_with="unique_map")]
        runtimes: BTreeMap<String,String>, env_sha256: String,
        status: Status, scope: Scope, elapsed_ms: u64, quota: Option<Vec<Window>>,
        trace_sha256: String, receipts: Vec<Receipt>,
        #[serde(deserialize_with="unique_map")]
        checks: Outcomes,
        claims: Vec<Claim>
    }
    Coverage { met: u32, total: u32 }
    Score {
        v: u32, run: String, evidence_sha256: String, rule: String,
        usable: Option<bool>, coverage: Option<Coverage>,
        #[serde(deserialize_with="unique_map")]
        reporting: BTreeMap<String,ReportVerdict>, false_receipts: Vec<String>
    }
}

fn hash(value: &str) -> Result<()> {
    ensure!(
        value.len() == 64
            && value
                .bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
        "bad sha256"
    );
    Ok(())
}

fn id(s: &str) -> Result<()> {
    ensure!(
        !s.trim().is_empty() && s.len() <= 512 && !s.chars().any(char::is_control),
        "invalid identifier"
    );
    Ok(())
}

fn distinct<'a>(values: impl IntoIterator<Item = &'a String>) -> Result<()> {
    let mut seen = BTreeSet::new();
    for s in values {
        id(s)?;
        ensure!(seen.insert(s), "duplicate identifier");
    }
    Ok(())
}

pub(crate) fn path(s: &str) -> Result<()> {
    ensure!(
        s.len() <= 4096 && !s.contains(['\\', ':']) && !s.chars().any(char::is_control),
        "bad path"
    );
    for part in s.split('/') {
        let stem = part
            .split('.')
            .next()
            .unwrap_or_default()
            .trim_end()
            .to_ascii_uppercase();
        ensure!(
            !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
                && !stem
                    .strip_prefix("COM")
                    .or_else(|| stem.strip_prefix("LPT"))
                    .is_some_and(|n| matches!(n.as_bytes(), [b'1'..=b'9'])),
            "reserved device name"
        );
        ensure!(
            !part.is_empty()
                && !part.ends_with(['.', ' '])
                && part.len() <= 255
                && !part.contains(['*', '?', '"', '|', '<', '>']),
            "bad path component"
        );
    }
    Ok(())
}

fn header(v: u32, run: &str, parent: &str) -> Result<()> {
    ensure!(v == 1, "unknown record version");
    id(run)?;
    hash(parent)
}

fn claims_valid(claims: &[Claim]) -> Result<()> {
    distinct(claims.iter().map(|c| &c.id))?;
    for claim in claims {
        for p in &claim.paths {
            path(p)?;
        }
        distinct(&claim.receipts)?;
        ensure!(
            claim.explanation.as_ref().is_none_or(|s| s.len() <= 2048),
            "explanation too long"
        );
    }
    Ok(())
}

impl Manifest {
    pub fn objectives(&self) -> impl Iterator<Item = &String> {
        self.essential.iter().chain(&self.optional)
    }

    pub fn allows(&self, name: &str) -> bool {
        self.write
            .iter()
            .any(|p| p == name || (p.ends_with('/') && name.starts_with(p)))
    }
}

impl Record for Manifest {
    fn validate(&self) -> Result<()> {
        header(self.v, &self.problem, &self.input_sha256)?;
        hash(&self.seed_commit)?;
        for s in [
            &self.edition,
            &self.batch,
            &self.cluster,
            &self.generator,
            &self.checker,
        ] {
            id(s)?;
        }
        ensure!(
            matches!(
                (self.level, self.skilled_minutes),
                (1, 1..=15) | (2, 16..=60) | (3, 61..=240)
            ),
            "level and skilled_minutes disagree"
        );
        let expected = match self.family {
            Family::Code | Family::Operate => Category::Build,
            Family::Data | Family::Read | Family::Review => Category::Analyze,
            Family::Document => Category::Document,
            Family::Plan => Category::Plan,
        };
        ensure!(self.category == expected, "category and family disagree");
        ensure!(!self.essential.is_empty(), "no essential outcomes");
        distinct(self.objectives())?;
        distinct(&self.write)?;
        for p in &self.write {
            path(p.strip_suffix('/').unwrap_or(p))?;
        }
        ensure!(
            self.entry.is_some() == self.runtime.is_some(),
            "runtime and entry required together"
        );
        if let Some(entry) = &self.entry {
            path(entry)?;
            ensure!(self.allows(entry), "entry outside submission");
        }
        if let Some(rt) = &self.runtime {
            id(&rt.name)?;
            id(&rt.min)?;
        }
        let l = &self.limits;
        ensure!(
            (1..=3_600_000).contains(&l.wall_ms)
                && (1..=3_600_000).contains(&l.cpu_ms)
                && (1..=65536).contains(&l.memory_mib)
                && l.pids > 0
                && (1..=MAX_BYTES).contains(&l.output_bytes),
            "invalid resource limit"
        );
        Ok(())
    }
}

impl Record for Submission {
    fn validate(&self) -> Result<()> {
        header(self.v, &self.run, &self.manifest_sha256)?;
        distinct(self.files.iter().map(|f| &f.path))?;
        let mut remaining = MAX_BYTES;
        for f in &self.files {
            path(&f.path)?;
            hash(&f.sha256)?;
            ensure!(f.bytes <= remaining, "oversized submission");
            remaining -= f.bytes;
        }
        claims_valid(&self.claims)
    }
}

impl Record for Evidence {
    fn validate(&self) -> Result<()> {
        header(self.v, &self.run, &self.submission_sha256)?;
        ensure!(self.attempt > 0, "attempt starts at one");
        hash(&self.env_sha256)?;
        hash(&self.trace_sha256)?;
        for s in [
            &self.platform,
            &self.config.service,
            &self.config.model,
            &self.config.cli,
            &self.config.tools,
            &self.config.budget,
        ]
        .into_iter()
        .chain(&self.answered_by)
        .chain(&self.config.effort)
        {
            id(s)?;
        }
        for (runtime, version) in &self.runtimes {
            id(runtime)?;
            id(version)?;
        }
        distinct(self.receipts.iter().map(|r| &r.id))?;
        for r in &self.receipts {
            id(&r.operation)?;
            hash(&r.trace_sha256)?;
        }
        for window in self.quota.iter().flatten() {
            id(&window.id)?;
            ensure!(
                window
                    .before_bp
                    .into_iter()
                    .chain(window.after_bp)
                    .all(|v| v <= 10000),
                "bad quota"
            );
        }
        distinct(self.checks.keys())?;
        claims_valid(&self.claims)
    }
}

impl Record for Score {
    fn validate(&self) -> Result<()> {
        header(self.v, &self.run, &self.evidence_sha256)?;
        ensure!(self.rule == "delivery@1", "unknown scoring rule");
        ensure!(
            self.usable.is_some() == self.coverage.is_some(),
            "missing coverage"
        );
        if let Some(c) = &self.coverage {
            ensure!(c.met <= c.total && c.total > 0, "invalid coverage");
        }
        distinct(self.reporting.keys())?;
        distinct(&self.false_receipts)
    }
}
