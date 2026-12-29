use super::*;

/// Subject of a chair job commit, before the job id: `Roomia chair job <id>`. The Project
/// tab reads the job id back from it ([`parse_job_subject`], `attribution`), so the formatter
/// and the parser share these strings.
pub(crate) const CHAIR_SUBJECT: &str = "Roomia chair job ";
/// Suffix of the chair commit that saves the index on its own:
/// `Roomia chair job <id> (staged changes)`.
pub(crate) const STAGED_SUFFIX: &str = " (staged changes)";
/// Subject of the merge commit the merge queue builds, before the job id:
/// `Merge roomia chair job <id>`.
pub(crate) const MERGE_SUBJECT: &str = "Merge roomia chair job ";

/// The subject of a chair job commit; `staged` for the commit that saves the index alone.
pub(crate) fn chair_subject(id: &str, staged: bool) -> String {
    let suffix = if staged { STAGED_SUFFIX } else { "" };
    format!("{CHAIR_SUBJECT}{id}{suffix}")
}

/// The subject of the merge commit of job `id`.
pub(crate) fn merge_subject(id: &str) -> String {
    format!("{MERGE_SUBJECT}{id}")
}

/// The subject of the merge commit that lands the jobs `ids` together (#350).
/// [`parse_job_subject`] reads no job from it: each job has its own commits inside.
pub(super) fn batch_subject(ids: &[&str]) -> String {
    format!("Merge roomia chair jobs {}", ids.join(" and "))
}

/// What a commit subject written by [`chair_subject`] or [`merge_subject`] says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JobSubject<'a> {
    Chair { id: &'a str, staged: bool },
    Merge { id: &'a str },
}

/// Reads a subject written by [`chair_subject`] or [`merge_subject`]. The whole subject must
/// match, and the id must be a job id ([`jobs::is_job_id`]); anything else is `None`.
pub(crate) fn parse_job_subject(subject: &str) -> Option<JobSubject<'_>> {
    let subject = subject.trim_end_matches(['\r', '\n']);
    if let Some(id) = subject.strip_prefix(MERGE_SUBJECT) {
        return jobs::is_job_id(id).then_some(JobSubject::Merge { id });
    }
    let rest = subject.strip_prefix(CHAIR_SUBJECT)?;
    let (id, staged) = match rest.strip_suffix(STAGED_SUFFIX) {
        Some(id) => (id, true),
        None => (rest, false),
    };
    jobs::is_job_id(id).then_some(JobSubject::Chair { id, staged })
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;

    /// The Project tab reads job ids back from these subjects (`attribution`); a change to
    /// the formatter that the parser does not follow fails here.
    #[test]
    fn job_subjects_round_trip_through_the_parser() {
        for id in ["ab12c", "00000", "zzzzz"] {
            assert_eq!(
                parse_job_subject(&chair_subject(id, false)),
                Some(JobSubject::Chair { id, staged: false })
            );
            assert_eq!(
                parse_job_subject(&chair_subject(id, true)),
                Some(JobSubject::Chair { id, staged: true })
            );
            assert_eq!(
                parse_job_subject(&merge_subject(id)),
                Some(JobSubject::Merge { id })
            );
        }
        assert_eq!(chair_subject("ab12c", false), "Roomia chair job ab12c");
        assert_eq!(
            chair_subject("ab12c", true),
            "Roomia chair job ab12c (staged changes)"
        );
        assert_eq!(merge_subject("ab12c"), "Merge roomia chair job ab12c");
        for subject in [
            "",
            "Roomia chair job",
            "Roomia chair job ",
            "Roomia chair job ab12",
            "Roomia chair job ab12cd",
            "Roomia chair job abi2c",
            "Roomia chair job AB12C",
            "roomia chair job ab12c",
            "Roomia chair job ab12c (staged)",
            "Roomia chair job ab12c (staged changes) again",
            "Merge roomia chair job ab12c (staged changes)",
            "Merge branch 'roomia/ab12c'",
            "Revert \"Roomia chair job ab12c\"",
            " Roomia chair job ab12c",
        ] {
            assert_eq!(parse_job_subject(subject), None, "{subject:?}");
        }
    }

    /// The subjects of the commits `seal` and `candidate` really write parse back to the job.
    #[test]
    fn sealed_and_merged_commits_carry_parseable_subjects() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let id = "ab12c";
        let job = Worktree::create(&room, id)?;
        fs::write(job.path.join("seed"), "staged edit")?;
        worktree_git(&job.path, ["add", "--", "seed"])?;
        fs::write(job.path.join("result"), "unstaged work")?;
        job.seal(id, &[".".into()])?;
        let current = commit_file(&project, "room-result", "room work")?;
        let candidate = job.candidate(&current)?;
        let Candidate::Merge(merge) = candidate.clone() else {
            anyhow::bail!("expected a merge candidate, got {candidate:?}");
        };
        job.land(&room, &candidate)?;
        let subjects = git_text(
            &project,
            &[
                "log",
                "--topo-order",
                "--format=%s",
                &merge,
                &format!("^{current}"),
            ],
        )?;
        let parsed: Vec<_> = subjects.lines().map(parse_job_subject).collect();
        assert_eq!(
            parsed,
            [
                Some(JobSubject::Merge { id }),
                Some(JobSubject::Chair { id, staged: false }),
                Some(JobSubject::Chair { id, staged: true }),
            ],
            "{subjects}"
        );
        assert!(job.cleanup().is_none());
        Ok(())
    }
}
