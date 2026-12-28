//! What each call of an explain run did, so that a stopped run resumes without paying for the
//! same source twice.
//!
//! The caller records a call before asking the model ([`RunLog::start`]) and again with the notes
//! it got ([`RunLog::finish`]). Each record replaces the file atomically, so a killed run leaves
//! either the old log or the new one. No model is called here.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::{
    claims::{ClaimKey, claim_key},
    explain::{Call, Plan},
    explain_reply::{Prompt, ReplyNote},
    ranges::{SkipReason, SourceRange},
};
use crate::room::atomic_write;

/// The name of the log file; the caller chooses its folder.
pub const EXPLAIN_LOG_FILE: &str = "wiki-run.json";

/// One call of a run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// The ranges sent; once answered, only those of files that got a note.
    pub ranges: Vec<SourceRange>,
    /// Files the prompt could not hold, such as one with a secret.
    pub left_out: Vec<String>,
    /// When the source was read.
    pub at: DateTime<Utc>,
    /// The project's HEAD at that moment.
    pub commit: Option<String>,
    /// `None` while the call is out, and for good when it was stopped before its reply.
    pub reply: Option<Vec<ReplyNote>>,
    /// The account that answered and its job; empty until then.
    #[serde(default)]
    pub writer: String,
    #[serde(default)]
    pub job: String,
}

/// What tells one range from another: a file whose size changed is asked about again.
pub(super) type RangeKey<'a> = (&'a str, usize, usize, usize);

pub(super) fn key(range: &SourceRange) -> RangeKey<'_> {
    (range.file.as_str(), range.first, range.last, range.bytes)
}

/// The calls made so far, kept in a file.
#[derive(Debug)]
pub struct RunLog {
    path: PathBuf,
    entries: Vec<Entry>,
}

impl RunLog {
    /// Reads the log; a missing file is an empty one. A file that cannot be read is an error,
    /// since going on without it would pay again.
    pub fn open(path: &Path) -> Result<Self> {
        let failed = || format!("could not read {}", path.display());
        let entries = match fs::read(path) {
            Ok(data) => serde_json::from_slice(&data).with_context(failed)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error).with_context(failed),
        };
        Ok(Self {
            path: path.to_owned(),
            entries,
        })
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// Records that `prompt` is about to be sent, and returns the number [`Self::finish`] takes.
    /// It takes the place of an unanswered record of the same ranges.
    pub fn start(
        &mut self,
        prompt: &Prompt,
        at: DateTime<Utc>,
        commit: Option<&str>,
    ) -> Result<usize> {
        let entry = Entry {
            ranges: prompt.ranges.clone(),
            left_out: prompt
                .skipped
                .iter()
                // A changed file is in the next plan and must be asked about then.
                .filter(|skipped| skipped.reason != SkipReason::Changed)
                .map(|skipped| skipped.file.clone())
                .collect(),
            at,
            commit: commit.map(str::to_owned),
            reply: None,
            writer: String::new(),
            job: String::new(),
        };
        let same = self
            .entries
            .iter()
            .position(|old| old.reply.is_none() && old.ranges == entry.ranges);
        let number = match same {
            Some(number) => {
                self.entries[number] = entry;
                number
            }
            None => {
                self.entries.push(entry);
                self.entries.len() - 1
            }
        };
        self.save()?;
        Ok(number)
    }

    /// Notes who answered call `number`; [`Self::finish`] saves it.
    pub fn sign(&mut self, number: usize, writer: &str, job: &str) -> Result<()> {
        let entry = self
            .entries
            .get_mut(number)
            .context("no such call in the run log")?;
        writer.clone_into(&mut entry.writer);
        job.clone_into(&mut entry.job);
        Ok(())
    }

    /// Records the notes call `number` got. A file of the call without a note stays to be asked.
    pub fn finish(&mut self, number: usize, notes: Vec<ReplyNote>) -> Result<()> {
        let entry = self
            .entries
            .get_mut(number)
            .context("no such call in the run log")?;
        entry
            .ranges
            .retain(|range| notes.iter().any(|note| note.file == range.file));
        entry.reply = Some(notes);
        self.save()
    }

    /// Each answered range, with the number of the latest call that answered it.
    pub(super) fn answered(&self) -> BTreeMap<RangeKey<'_>, usize> {
        self.entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.reply.is_some())
            .flat_map(|(number, entry)| entry.ranges.iter().map(move |range| (key(range), number)))
            .collect()
    }

    /// The calls of `plan` still to make, without the ranges already answered.
    pub fn remaining(&self, plan: &Plan) -> Vec<Call> {
        let answered = self.answered();
        plan.calls
            .iter()
            .filter_map(|call| {
                let ranges: Vec<SourceRange> = call
                    .ranges
                    .iter()
                    .filter(|range| !answered.contains_key(&key(range)))
                    .cloned()
                    .collect();
                let bytes = ranges.iter().map(|range| range.bytes).sum();
                (!ranges.is_empty()).then_some(Call { ranges, bytes })
            })
            .collect()
    }

    /// Drops what the log holds about the files of `ranges`, once their pages and claims are
    /// saved, so that a later refresh asks about them again.
    pub fn forget(&mut self, ranges: &[SourceRange]) -> Result<()> {
        let files: BTreeSet<&str> = ranges.iter().map(|range| range.file.as_str()).collect();
        self.forget_files(&files)
    }

    /// Drops what the log holds about `files`, so changed files are asked about again even when a
    /// stopped run still holds an earlier answer of the same size.
    pub fn forget_files(&mut self, files: &BTreeSet<&str>) -> Result<()> {
        if files.is_empty() {
            return Ok(());
        }
        for entry in &mut self.entries {
            entry
                .ranges
                .retain(|range| !files.contains(range.file.as_str()));
            entry.left_out.retain(|file| !files.contains(file.as_str()));
        }
        self.entries
            .retain(|entry| !entry.ranges.is_empty() || !entry.left_out.is_empty());
        self.save()
    }

    /// Drops the logged copies of the stored claim `superseded`, which a refresh is about to
    /// rewrite, so a resumed run does not file it again. An untouched log is not written.
    pub(super) fn forget_claim(&mut self, superseded: &ClaimKey) -> Result<()> {
        let mut dropped = false;
        for note in self
            .entries
            .iter_mut()
            .flat_map(|entry| entry.reply.iter_mut().flatten())
        {
            let before = note.claims.len();
            note.claims
                .retain(|claim| claim_key(&claim.text, &claim.evidence) != *superseded);
            dropped |= note.claims.len() != before;
        }
        if dropped {
            self.save()?;
        }
        Ok(())
    }

    fn save(&self) -> Result<()> {
        let data = serde_json::to_vec(&self.entries)?;
        atomic_write(&self.path, &data)
            .with_context(|| format!("could not write {}", self.path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::{claims::Evidence, explain, explain_reply::ReplyClaim, ranges::Split};

    fn plan() -> Plan {
        let ranges = (0..25)
            .map(|n| SourceRange {
                file: format!("{n:02}.rs"),
                first: 1,
                last: 1,
                bytes: 10,
            })
            .collect();
        explain::plan(Split {
            ranges,
            skipped: Vec::new(),
        })
    }

    fn prompt(call: &Call) -> Prompt {
        Prompt {
            text: None,
            ranges: call.ranges.clone(),
            skipped: Vec::new(),
            known: BTreeSet::new(),
        }
    }

    fn notes(call: &Call) -> Vec<ReplyNote> {
        call.ranges
            .iter()
            .map(|range| ReplyNote {
                file: range.file.clone(),
                text: "Text.".to_owned(),
                links: Vec::new(),
                claims: Vec::new(),
            })
            .collect()
    }

    #[test]
    fn a_stopped_run_resumes_without_asking_about_finished_ranges() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join(EXPLAIN_LOG_FILE);
        let plan = plan();
        assert_eq!(plan.calls.len(), 2);

        let mut log = RunLog::open(&path)?;
        assert_eq!(log.remaining(&plan), plan.calls);
        let first = log.start(&prompt(&plan.calls[0]), Utc::now(), None)?;
        assert_eq!(RunLog::open(&path)?.remaining(&plan), plan.calls);
        log.finish(first, notes(&plan.calls[0]))?;
        // Stopped with the second call out.
        log.start(&prompt(&plan.calls[1]), Utc::now(), None)?;

        let mut log = RunLog::open(&path)?;
        assert_eq!(log.remaining(&plan), plan.calls[1..]);
        let again = log.start(&prompt(&plan.calls[1]), Utc::now(), None)?;
        assert_eq!((again, log.entries().len()), (1, 2));

        // A reply without the note of one file leaves that file to ask.
        let mut some = notes(&plan.calls[1]);
        some.pop();
        log.finish(again, some)?;
        let left = RunLog::open(&path)?.remaining(&plan);
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].ranges, plan.calls[1].ranges[4..]);
        assert_eq!(left[0].bytes, 10);

        // So does a range whose size changed.
        let mut changed = plan.clone();
        changed.calls[0].ranges[0].bytes = 11;
        assert_eq!(
            log.remaining(&changed)[0].ranges,
            changed.calls[0].ranges[..1]
        );

        log.forget(&plan.calls[0].ranges)?;
        assert_eq!(RunLog::open(&path)?.remaining(&plan)[0], plan.calls[0]);
        Ok(())
    }

    fn claim(text: &str, file: &str, excerpt: &str) -> ReplyClaim {
        ReplyClaim {
            text: text.to_owned(),
            evidence: vec![Evidence {
                file: file.to_owned(),
                revision: None,
                uncommitted: false,
                symbol: None,
                line: 1,
                fingerprint: String::new(),
                excerpt: excerpt.to_owned(),
            }],
        }
    }

    #[test]
    fn a_reopened_log_keeps_every_claim_but_the_superseded_one() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join(EXPLAIN_LOG_FILE);
        let plan = plan();
        let old = claim("Old.", "00.rs", "old");
        let kept = [
            claim("Other words.", "00.rs", "old"),
            claim("Old.", "00.rs", "other lines"),
            claim("Old.", "01.rs", "old"),
        ];

        // Both calls logged the superseded claim.
        let mut log = RunLog::open(&path)?;
        for call in &plan.calls {
            let number = log.start(&prompt(call), Utc::now(), Some("abc"))?;
            let mut replied = notes(call);
            replied[0].claims = vec![old.clone()];
            replied[0].claims.extend(kept.clone());
            log.sign(number, "fake", "j0001")?;
            log.finish(number, replied)?;
        }
        let mut expected = log.entries().to_vec();
        for entry in &mut expected {
            entry.reply.as_mut().context("no reply")?[0].claims = kept.to_vec();
        }

        let superseded = claim_key(&old.text, &old.evidence);
        RunLog::open(&path)?.forget_claim(&superseded)?;
        let mut reopened = RunLog::open(&path)?;
        assert_eq!(reopened.entries(), expected);
        assert!(reopened.remaining(&plan).is_empty());

        // Nothing left to drop, so nothing is written.
        fs::remove_file(&path)?;
        reopened.forget_claim(&superseded)?;
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn a_log_without_writer_and_job_is_still_read() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join(EXPLAIN_LOG_FILE);
        fs::write(
            &path,
            r#"[{"ranges":[{"file":"00.rs","first":1,"last":1,"bytes":10}],"left_out":[],
                "at":"2026-01-01T00:00:00Z","commit":null,
                "reply":[{"file":"00.rs","text":"Text.","links":[],"claims":[
                    {"text":"Old.","evidence":[
                        {"file":"00.rs","line":1,"fingerprint":"","excerpt":"old"}]}]}]}]"#,
        )?;

        let log = RunLog::open(&path)?;
        let entry = &log.entries()[0];
        assert_eq!((entry.writer.as_str(), entry.job.as_str()), ("", ""));
        let reply = entry.reply.as_ref().context("no reply")?;
        assert_eq!(reply[0].claims, [claim("Old.", "00.rs", "old")]);
        Ok(())
    }

    #[test]
    fn a_damaged_log_is_an_error_not_an_empty_one() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join(EXPLAIN_LOG_FILE);
        fs::write(&path, "[{")?;
        assert!(RunLog::open(&path).is_err());
        Ok(())
    }
}
