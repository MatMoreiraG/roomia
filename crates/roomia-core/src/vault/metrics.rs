//! Per-job vault pointer and draft metrics in `<room>/vault-metrics.jsonl`, and `roomia vault
//! stats`.

use std::{
    fmt::Write as _,
    fs::{self, OpenOptions},
    io::{self, Write as _},
    path::Path,
};

use anyhow::Result;
use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};

const LOOKUP_EVENT: &str = "vault_lookup";
pub const METRICS_FILE: &str = "vault-metrics.jsonl";
/// Threshold above which stale pointer share triggers a warning (30%).
pub const STALE_THRESHOLD_PCT: usize = 30;
/// Threshold above which job miss rate triggers a warning (10%).
pub const MISS_THRESHOLD_PCT: usize = 10;

/// One line in `<room>/vault-metrics.jsonl`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JobMetric {
    pub job: String,
    pub at: DateTime<FixedOffset>,
    pub lines: usize,
    pub tokens: usize,
    pub stale: usize,
    pub stale_share: f64,
    #[serde(default)]
    pub shown: Vec<String>,
    pub misses: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_filled: Option<bool>,
    pub struggle: bool,
}

/// Aggregated metrics across all recorded jobs in a room.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VaultStats {
    pub jobs: usize,
    pub lines: usize,
    pub tokens: usize,
    pub stale: usize,
    pub misses: usize,
    pub jobs_with_misses: usize,
    pub drafts_filled: usize,
    pub drafts_empty: usize,
    pub no_draft: usize,
    pub struggle_jobs: usize,
    pub struggle_empty_drafts: usize,
    /// Lookups per job, in first-seen order, as `(job, lookups, hits)`.
    pub lookups: Vec<(String, usize, usize)>,
    /// Jobs with a metric line and no lookup.
    pub jobs_without_lookups: Vec<String>,
}

impl VaultStats {
    pub fn stale_share(&self) -> f64 {
        if self.lines == 0 {
            0.0
        } else {
            self.stale as f64 / self.lines as f64
        }
    }

    pub fn miss_rate(&self) -> f64 {
        if self.jobs == 0 {
            0.0
        } else {
            self.jobs_with_misses as f64 / self.jobs as f64
        }
    }

    pub fn stale_above_threshold(&self) -> bool {
        self.lines > 0 && self.stale * 100 > self.lines * STALE_THRESHOLD_PCT
    }

    pub fn misses_above_threshold(&self) -> bool {
        self.jobs > 0 && self.jobs_with_misses * 100 > self.jobs * MISS_THRESHOLD_PCT
    }

    pub fn struggle_empty_above_threshold(&self) -> bool {
        self.struggle_jobs > 0 && self.struggle_empty_drafts * 2 > self.struggle_jobs
    }
}

/// One lookup (`vault find` or `vault notes`) made inside a job, as a line in the metrics file.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LookupEvent {
    pub event: String,
    pub job: String,
    pub term: String,
    pub hit: bool,
    pub at: DateTime<FixedOffset>,
}

/// Logs `{job, term, hit}` for a lookup a job made.
pub fn record_lookup(room: &Path, job: &str, term: &str, hit: bool) -> Result<()> {
    append_record(
        room,
        &LookupEvent {
            event: LOOKUP_EVENT.to_owned(),
            job: job.to_owned(),
            term: term.to_owned(),
            hit,
            at: chrono::Local::now().fixed_offset(),
        },
    )
}

/// Appends one metric record to `<room>/vault-metrics.jsonl`.
pub fn append_metric(room: &Path, metric: &JobMetric) -> Result<()> {
    append_record(room, metric)
}

pub(super) fn append_record(room: &Path, record: &impl Serialize) -> Result<()> {
    let path = room.join(METRICS_FILE);
    let mut line = serde_json::to_string(record)?;
    line.push('\n');
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(line.as_bytes())?;
    Ok(())
}

/// Reads `<room>/vault-metrics.jsonl` and aggregates totals. Missing file returns empty stats.
pub fn load_stats(room: &Path) -> Result<VaultStats> {
    let path = room.join(METRICS_FILE);
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(VaultStats::default()),
        Err(error) => return Err(error.into()),
    };
    let mut stats = VaultStats::default();
    let mut jobs = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let record: serde_json::Value = serde_json::from_str(trimmed)?;
        if record["event"] == "vault_edit_quarantined" {
            continue;
        }
        if record["event"] == LOOKUP_EVENT {
            let lookup: LookupEvent = serde_json::from_value(record)?;
            let hit = usize::from(lookup.hit);
            match stats.lookups.iter_mut().find(|row| row.0 == lookup.job) {
                Some(row) => {
                    row.1 += 1;
                    row.2 += hit;
                }
                None => stats.lookups.push((lookup.job, 1, hit)),
            }
            continue;
        }
        let metric: JobMetric = serde_json::from_value(record)?;
        jobs.push(metric.job.clone());
        stats.jobs += 1;
        stats.lines += metric.lines;
        stats.tokens += metric.tokens;
        stats.stale += metric.stale;
        stats.misses += metric.misses;
        if metric.misses > 0 {
            stats.jobs_with_misses += 1;
        }
        match metric.draft_filled {
            Some(true) => stats.drafts_filled += 1,
            Some(false) => stats.drafts_empty += 1,
            None => stats.no_draft += 1,
        }
        if metric.struggle {
            stats.struggle_jobs += 1;
            if metric.draft_filled == Some(false) {
                stats.struggle_empty_drafts += 1;
            }
        }
    }
    stats.jobs_without_lookups = jobs
        .into_iter()
        .filter(|job| !stats.lookups.iter().any(|row| &row.0 == job))
        .collect();
    Ok(stats)
}

/// Formats `stats` for `roomia vault stats`.
pub fn format_stats(stats: &VaultStats) -> String {
    if stats.jobs == 0 && stats.lookups.is_empty() {
        return "No vault metrics recorded yet.\n".to_owned();
    }
    let jobs = stats.jobs.max(1) as f64;
    let avg_lines = stats.lines as f64 / jobs;
    let avg_tokens = stats.tokens as f64 / jobs;
    let stale_pct = stats.stale_share() * 100.0;
    let miss_pct = stats.miss_rate() * 100.0;

    let mut out = String::new();
    let _ = writeln!(out, "Vault metrics ({} jobs):", stats.jobs);
    let _ = writeln!(
        out,
        "  Pointers: {} lines, {} tokens (avg {:.1} lines, {:.1} tokens/job)",
        stats.lines, stats.tokens, avg_lines, avg_tokens
    );
    let _ = writeln!(
        out,
        "  Stale pointers: {}/{} ({:.1}%)",
        stats.stale, stats.lines, stale_pct
    );
    let _ = writeln!(
        out,
        "  Misses: {} across {}/{} jobs ({:.1}% of jobs)",
        stats.misses, stats.jobs_with_misses, stats.jobs, miss_pct
    );
    let _ = writeln!(
        out,
        "  Drafts: {} filled, {} empty ({} no-draft)",
        stats.drafts_filled, stats.drafts_empty, stats.no_draft
    );
    let _ = writeln!(
        out,
        "  Struggling jobs: {} ({} empty drafts)",
        stats.struggle_jobs, stats.struggle_empty_drafts
    );
    let _ = writeln!(out, "  Lookups per job:");
    for (job, count, hits) in &stats.lookups {
        let _ = writeln!(out, "    {job}: {count} ({hits} hit)");
    }
    if stats.lookups.is_empty() {
        let _ = writeln!(out, "    none");
    }
    if !stats.jobs_without_lookups.is_empty() {
        let _ = writeln!(
            out,
            "  Jobs with no lookups: {} ({})",
            stats.jobs_without_lookups.len(),
            stats.jobs_without_lookups.join(", ")
        );
    }
    let _ = writeln!(out, "Thresholds:");
    if stats.misses_above_threshold() {
        let _ = writeln!(
            out,
            "  misses above {MISS_THRESHOLD_PCT}% ({miss_pct:.1}%): build an edit-time pointer hook"
        );
    } else {
        let _ = writeln!(out, "  misses <= {MISS_THRESHOLD_PCT}% (ok)");
    }
    if stats.stale_above_threshold() {
        let _ = writeln!(
            out,
            "  stale above {STALE_THRESHOLD_PCT}% ({stale_pct:.1}%): add needles or confirm hot notes"
        );
    } else {
        let _ = writeln!(out, "  stale <= {STALE_THRESHOLD_PCT}% (ok)");
    }
    if stats.struggle_empty_above_threshold() {
        let _ = writeln!(
            out,
            "  struggling empty drafts above 50% ({}/{}): review those jobs",
            stats.struggle_empty_drafts, stats.struggle_jobs
        );
    }
    out
}
