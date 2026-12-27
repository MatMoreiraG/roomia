//! The review input of an explain run: code checks every citation first, so a strong reviewer
//! sees only the claims that need a look and a bounded, reproducible sample of the rest.
//!
//! [`Vault::check_claims`] is the citation validation: it runs on every evidence of every claim,
//! so nothing reaches the packet unchecked. What the packet holds is decided by id order alone,
//! so the same claims give the same packet. No model is called here.

use std::fmt::Write as _;

use anyhow::Result;

use super::{
    Vault,
    claims::{Claim, ClaimCheck, EvidenceCheck, Verdict},
};
use crate::contract::prompt_tokens;

/// The most current claims one packet holds; every claim that needs a look is in it.
pub const SAMPLE_CLAIMS: usize = 20;

/// What the reviewer is asked, before the claims.
const RULES: &str = "You review claims that a wiki writer made about a repository's code. Code has already \
checked every citation against the working tree. A claim \"needs a look\" when a quoted line no \
longer holds where the claim says it does; the reason is under its evidence. The sampled claims \
are ones whose citations all hold, picked the same way every run. Judge each claim's text \
against the lines its evidence quotes: a claim that needs a look may still be true, and a \
current citation does not prove the text.\n\
Reply with one line per claim, `id: ok` or `id: wrong: what is wrong`, and nothing else.\n";

/// The packet a reviewer is sent, and what went into it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReviewPacket {
    /// The whole prompt.
    pub text: String,
    /// Claim records read.
    pub claims: usize,
    /// Records that could not be read at all.
    pub unreadable: usize,
    /// Claims whose evidence did not all hold; all of them are in `text`.
    pub risky: usize,
    /// Current claims in `text`.
    pub sampled: usize,
    /// Estimated tokens of `text`, as [`prompt_tokens`] counts them.
    pub tokens: u64,
}

impl Vault {
    /// The review input for the vault's claims. Every citation is checked by
    /// [`Vault::check_claims`]; the packet holds every claim that needs a look and up to
    /// [`SAMPLE_CLAIMS`] current ones, evenly spaced in id order. Deterministic and free: no
    /// model is called and nothing is written.
    pub fn explain_review_packet(&self) -> Result<ReviewPacket> {
        let stored = self.claims()?;
        let checks = self.check_claims(&stored.claims);
        let mut risky = Vec::new();
        let mut current = Vec::new();
        for (claim, check) in stored.claims.iter().zip(checks) {
            if check.is_current() {
                current.push((claim, check));
            } else {
                risky.push((claim, check));
            }
        }
        let sampled = sample(&current, SAMPLE_CLAIMS);

        let mut text = String::from(RULES);
        let _ = writeln!(
            text,
            "\n{} claims: {} need a look, {} sampled of the {} whose citations hold.",
            stored.claims.len(),
            risky.len(),
            sampled.len(),
            current.len(),
        );
        if !stored.unreadable.is_empty() {
            text.push_str("\n## Could not be read\n");
            for (id, error) in &stored.unreadable {
                let _ = writeln!(text, "- {id}: {error}");
            }
        }
        if !risky.is_empty() {
            text.push_str("\n## Needs a look\n");
            for (claim, check) in &risky {
                claim_block(&mut text, claim, check);
            }
        }
        if !sampled.is_empty() {
            text.push_str("\n## Sample\n");
            for (claim, check) in &sampled {
                claim_block(&mut text, claim, check);
            }
        }
        Ok(ReviewPacket {
            tokens: prompt_tokens(&text),
            claims: stored.claims.len(),
            unreadable: stored.unreadable.len(),
            risky: risky.len(),
            sampled: sampled.len(),
            text,
        })
    }
}

/// Up to `sample` of `items`, evenly spaced in their order: the same items every time, and a
/// rerun after one more claim keeps most of them.
fn sample<'a, T>(items: &'a [T], sample: usize) -> Vec<&'a T> {
    if items.len() <= sample {
        return items.iter().collect();
    }
    (0..sample)
        .map(|at| &items[at * items.len() / sample])
        .collect()
}

/// One claim with its checked evidence, for the packet.
fn claim_block(text: &mut String, claim: &Claim, check: &ClaimCheck) {
    let _ = writeln!(text, "\n=== {} ===\n{}", claim.id, claim.text);
    let _ = writeln!(
        text,
        "written by {} on {}{}",
        claim.writer,
        claim.created,
        claim
            .job
            .as_deref()
            .map_or(String::new(), |job| format!(", job {job}")),
    );
    for evidence in &check.evidence {
        evidence_block(text, evidence);
    }
}

fn evidence_block(text: &mut String, check: &EvidenceCheck) {
    let evidence = &check.evidence;
    let status = match &check.verdict {
        Verdict::Current(place) => format!("current: {place}"),
        Verdict::NeedsLook(reason) => {
            format!("needs a look: {}", reason.explain(evidence))
        }
    };
    let symbol = evidence
        .symbol
        .as_deref()
        .map_or(String::new(), |symbol| format!(" in `{symbol}`"));
    let _ = writeln!(
        text,
        "--- {}:{}{symbol} — {status}",
        evidence.file, evidence.line
    );
    for line in evidence.excerpt.lines() {
        let _ = writeln!(text, "    {line}");
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf};

    use anyhow::Context as _;
    use tempfile::TempDir;

    use super::*;
    use crate::vault::{NoteActor, Vault};

    const SOURCE: &str = "pub fn lock() -> u32 {
    let first = open();
    wait(first);
    first + 1
}
";

    /// A project without git, a vault and the claims filed so far.
    struct Fixture {
        _temp: TempDir,
        workspace: PathBuf,
        vault: Vault,
    }

    impl Fixture {
        fn new(files: &[(&str, &str)]) -> Result<Self> {
            let temp = tempfile::tempdir()?;
            let workspace = roomia_platform::fs::canonicalize(temp.path())?;
            for (path, body) in files {
                let path = workspace.join(path);
                fs::create_dir_all(path.parent().context("no parent")?)?;
                fs::write(path, body)?;
            }
            let room = workspace.join(".roomia");
            fs::create_dir_all(&room)?;
            let vault = Vault::init(&room, &workspace)?;
            Ok(Self {
                _temp: temp,
                workspace,
                vault,
            })
        }

        /// A claim quoting lines `first` to `last` of `file`, filed as `writer`.
        fn claim(&self, text: &str, file: &str, first: usize, last: usize) -> Result<()> {
            let evidence = self.vault.quote(file, first, last)?;
            let actor = NoteActor::Agent {
                writer: "fake",
                job: "j0001",
            };
            self.vault.file_claim(actor, text, vec![evidence])?;
            Ok(())
        }

        fn packet(&self) -> Result<ReviewPacket> {
            self.vault.explain_review_packet()
        }
    }

    #[test]
    fn a_claim_whose_quote_no_longer_holds_is_risky_and_never_sampled() -> Result<()> {
        let fixture = Fixture::new(&[("src/lock.rs", SOURCE)])?;
        fixture.claim("The lock waits for the first.", "src/lock.rs", 2, 3)?;
        fixture.claim("The lock adds one.", "src/lock.rs", 4, 4)?;

        // The quoted lines change after filing: the first claim's citation is now wrong.
        fs::write(
            fixture.workspace.join("src/lock.rs"),
            SOURCE.replace("wait(first);", "skip(first);"),
        )?;
        let packet = fixture.packet()?;

        assert_eq!((packet.claims, packet.risky, packet.sampled), (2, 1, 1));
        assert_eq!(packet.tokens, prompt_tokens(&packet.text));
        let risky = packet
            .text
            .split("## Needs a look")
            .nth(1)
            .and_then(|rest| rest.split("## Sample").next())
            .context("no risky section")?;
        assert!(risky.contains("The lock waits for the first."));
        assert!(risky.contains("needs a look: the quoted lines are no longer in src/lock.rs"));
        let sample = packet.text.split("## Sample").nth(1).context("no sample")?;
        assert!(sample.contains("The lock adds one."));
        assert!(!sample.contains("The lock waits"));
        Ok(())
    }

    #[test]
    fn a_record_edited_by_hand_cannot_pass_as_current() -> Result<()> {
        let fixture = Fixture::new(&[("src/lock.rs", SOURCE)])?;
        fixture.claim("The lock adds one.", "src/lock.rs", 4, 4)?;
        let id = fixture.vault.claims()?.claims[0].id.clone();

        // Rewrite the record's excerpt: the fingerprint no longer matches it.
        let record = fixture.vault.root.join(format!("claims/{id}.toml"));
        let text = fs::read_to_string(&record)?;
        let forged = text.replace("first + 1", "first + 2");
        assert_ne!(forged, text);
        fs::write(&record, forged)?;

        let packet = fixture.packet()?;
        assert_eq!((packet.claims, packet.risky, packet.sampled), (1, 1, 0));
        assert!(packet.text.contains("the record was edited"));
        assert!(!packet.text.contains("## Sample"));
        Ok(())
    }

    #[test]
    fn the_sample_is_bounded_and_reproducible() -> Result<()> {
        let mut bodies = String::new();
        for n in 0..(SAMPLE_CLAIMS + 5) {
            bodies.push_str(&format!("pub fn f{n}() -> u32 {{ {n} }}\n"));
        }
        let files = [("src/lock.rs", SOURCE), ("src/many.rs", bodies.as_str())];
        let fixture = Fixture::new(&files)?;
        for n in 0..(SAMPLE_CLAIMS + 5) {
            fixture.claim(&format!("Function f{n}."), "src/many.rs", n + 1, n + 1)?;
        }

        let first = fixture.packet()?;
        let second = fixture.packet()?;
        assert_eq!(first, second);
        assert_eq!(
            (first.claims, first.risky, first.sampled),
            (SAMPLE_CLAIMS + 5, 0, SAMPLE_CLAIMS)
        );
        assert_eq!(first.text.matches("=== ").count(), SAMPLE_CLAIMS);
        Ok(())
    }

    #[test]
    fn an_empty_vault_gives_an_empty_packet() -> Result<()> {
        let fixture = Fixture::new(&[])?;
        let packet = fixture.packet()?;
        assert_eq!(
            (
                packet.claims,
                packet.risky,
                packet.sampled,
                packet.unreadable
            ),
            (0, 0, 0, 0)
        );
        assert!(packet.text.starts_with("You review claims"));
        assert!(!packet.text.contains("=== "));
        Ok(())
    }
}
