use super::*;

impl Worktree {
    /// The pending jobs whose work the checkout started from, oldest first.
    pub(crate) fn parents(&self) -> &[Parent] {
        &self.parents
    }

    /// The room commit the job started from.
    pub(super) fn room_start(&self) -> &str {
        self.room_base.as_ref().unwrap_or(&self.base)
    }

    /// Those of [`Worktree::parents`] whose work the room commit `current` does not hold yet.
    /// While there is one, landing this job would land that work with it.
    pub(crate) fn unlanded_parents(&self, current: &str) -> Result<Vec<&Parent>> {
        let mut unlanded = Vec::new();
        for parent in &self.parents {
            if !parent.landed(&self.project, current)? {
                unlanded.push(parent);
            }
        }
        Ok(unlanded)
    }

    /// The parents the job's patch was replayed without, because they did not land.
    pub(crate) fn dropped_parents(&self) -> &[DroppedParent] {
        &self.dropped
    }

    /// Whether `base` is the job's starting commit from before its patch was replayed.
    pub(crate) fn replayed_from(&self, base: &str) -> bool {
        self.replayed_from.as_deref() == Some(base)
    }

    /// Saves that the job's conflict with the room commit `parent` is about to be resolved. Call it
    /// before the checkout changes, so that no crash can lose what the result is compared with.
    pub(crate) fn note_resolution(&mut self, parent: &str) -> Result<()> {
        self.resolutions.push(parent.to_owned());
        self.save(&self.record_path())
    }

    /// The room commit the last conflict resolution in `head` was made on. The review rule compares
    /// `head` with it: a resolution that puts a file back as it was at `base` undoes room work, and
    /// `base..head` does not show that. `None` when `head` holds no resolution; a failed attempt
    /// leaves a commit that `head` does not hold. A room commit that the target branch lost since
    /// does not count: compared with it, the room changes `head` brings back would not show.
    pub(crate) fn resolved_on(&self, head: &str) -> Result<Option<&str>> {
        for parent in self.resolutions.iter().rev() {
            if is_ancestor(&self.path, parent, head)? && !self.discarded(parent)? {
                return Ok(Some(parent.as_str()));
            }
        }
        Ok(None)
    }

    /// Whether `commit` is a room commit a conflict was resolved on that the target branch does
    /// not hold any more, because it was reset (#356).
    pub(crate) fn discarded(&self, commit: &str) -> Result<bool> {
        if !self.resolutions.iter().any(|parent| parent == commit) {
            return Ok(false);
        }
        let tip = format!("{}^{{commit}}", self.target);
        let tip = git_text(&self.project, &["rev-parse", "--verify", &tip])?;
        Ok(!is_ancestor(&self.path, commit, &tip)?)
    }

    /// Whether landing `head` would bring back room commits that the target branch discarded: a
    /// conflict resolution in it was made on one of them.
    pub(crate) fn restores_discarded(&self, head: &str) -> Result<bool> {
        for parent in &self.resolutions {
            if is_ancestor(&self.path, parent, head)? && self.discarded(parent)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Applies the job's own change (`base..head`) to the room commit `onto` and moves the
    /// checkout there (#350): `onto` becomes the job's `base`, the job keeps no parents, and no
    /// commit of theirs is left under it. `dropped` names those whose work did not land. The old
    /// head stays at [`BEFORE_REPLAY`]. The inner error names the paths where the change does not
    /// apply; the checkout, the job branch and the record are then as they were.
    pub(crate) fn replay(
        &mut self,
        head: &str,
        onto: &str,
        dropped: Vec<DroppedParent>,
    ) -> Result<Result<String, Vec<String>>> {
        ensure!(
            self.sealed_head()? == head,
            "the sealed job commit changed before its patch was replayed"
        );
        ensure!(
            is_ancestor(&self.project, self.room_start(), onto)?,
            "the room branch moved away from the job's starting commit"
        );
        // The private Git directory reads the project's commits too, and no attributes file of
        // the job's checkout.
        let git = &self.common_git_dir;
        let tree = match replayed_tree(git, &self.base, head, onto)? {
            Ok(tree) => tree,
            Err(paths) => return Ok(Err(paths)),
        };
        let replayed = if tree == git_text(git, &["rev-parse", &format!("{onto}^{{tree}}")])? {
            onto.to_owned()
        } else {
            let subject = chair_subject(&self.id, false);
            git_text(git, &["commit-tree", &tree, "-p", onto, "-m", &subject])?
        };
        worktree_git(git, ["update-ref", BEFORE_REPLAY, head])?;
        self.replay = Some(Replay {
            from: head.to_owned(),
            base: onto.to_owned(),
            head: replayed.clone(),
            dropped,
        });
        self.save(&self.record_path())?;
        // Refuses, before it changes anything, when an untracked or ignored file is in the way.
        let moved = worktree_git(
            &self.path,
            [
                "checkout",
                "-q",
                "--no-overwrite-ignore",
                "-B",
                &self.branch,
                &replayed,
            ],
        );
        if let Err(error) = moved {
            self.resume_replay()
                .with_context(|| format!("{error:#}; could not take the replay back"))?;
            return Err(error.context("could not move the job checkout to the replayed commit"));
        }
        self.resume_replay()?;
        ensure!(
            self.sealed_head()? == replayed,
            "the job checkout did not reach the replayed commit"
        );
        Ok(Ok(replayed))
    }

    /// Ends the replay the record names, also one whose process died: once the job branch moved,
    /// the pin and the record follow it; before that the job stays as it was, with its parents.
    pub(crate) fn resume_replay(&mut self) -> Result<()> {
        let Some(replay) = self.replay.clone() else {
            return Ok(());
        };
        self.verify_git()?;
        let head = self.branch_head()?;
        if is_ancestor(&self.common_git_dir, &replay.from, &head)? {
            ensure!(
                only_untracked(&self.path)?,
                "replaying the job's patch stopped halfway, or the checkout changed since; \
                 review {}, bring it back to commit {} and try again",
                self.path.display(),
                replay.from
            );
        } else {
            ensure!(
                is_ancestor(&self.common_git_dir, &replay.head, &head)?,
                "the job branch left its replayed commit {}",
                replay.head
            );
            worktree_git(&self.project, ["update-ref", &self.base_ref, &replay.base])?;
            self.replayed_from = Some(std::mem::replace(&mut self.base, replay.base));
            self.room_base = None;
            self.parents.clear();
            // The new base is a later room commit than any of them.
            self.resolutions.clear();
            self.dropped = replay.dropped;
        }
        self.replay = None;
        self.save(&self.record_path())
    }
}

/// Writes an unreferenced merge commit of `ours` (first parent) and `theirs` in the project,
/// without modifying any checkout or introducing conflict files. The inner error names the
/// paths Git could not merge.
pub(super) fn merge_commit(
    project: &Path,
    ours: &str,
    theirs: &str,
    message: &str,
) -> Result<Result<String, Vec<String>>> {
    let tree = match merged_tree(project, &[], ours, theirs)? {
        Ok(tree) => tree,
        Err(paths) => return Ok(Err(paths)),
    };
    let merged = git_text(
        project,
        &[
            "commit-tree",
            &tree,
            "-p",
            ours,
            "-p",
            theirs,
            "-m",
            message,
        ],
    )?;
    Ok(Ok(merged))
}

/// Builds the one merge commit that lands the sealed `members` on the room commit `parent` (#350),
/// without touching any checkout. Its first parent is `parent`; its second is a line on which the
/// jobs were merged one after the other, each with the merge commit it gets when it lands alone,
/// so the history still says which job made which change. `None` when one of them does not merge
/// cleanly, or adds nothing.
pub(crate) fn batch_candidate(
    parent: &str,
    members: &[(&Worktree, &str)],
) -> Result<Option<String>> {
    let mut line: Option<String> = None;
    for (worktree, head) in members {
        // On the room commit itself first: a job that waits for others or conflicts there would
        // not land alone either.
        let alone = match worktree.candidate_for(parent, Some(head))? {
            Candidate::FastForward(commit) | Candidate::Merge(commit) => commit,
            Candidate::UpToDate | Candidate::Conflict(_) => return Ok(None),
        };
        let Some(tip) = line else {
            line = Some(alone);
            continue;
        };
        let project = &worktree.project;
        if holds_job_work(project, &worktree.base, head, &tip)?.is_some() {
            return Ok(None);
        }
        match merge_commit(project, &tip, head, &merge_subject(&worktree.id))? {
            Ok(commit) => line = Some(commit),
            Err(_) => return Ok(None),
        }
    }
    let (Some(tip), Some((first, _))) = (line, members.first()) else {
        return Ok(None);
    };
    let ids: Vec<&str> = members.iter().map(|(worktree, _)| worktree.id()).collect();
    git_text(
        &first.project,
        &[
            "commit-tree",
            &format!("{tip}^{{tree}}"),
            "-p",
            parent,
            "-p",
            &tip,
            "-m",
            &batch_subject(&ids),
        ],
    )
    .map(Some)
}

/// The tree of the room commit `onto` with the change between `base` and `head` applied to it,
/// written in the Git directory `dir`. Each path is matched by its name alone, so a change never
/// moves to another file. The inner error names the paths where it does not apply.
pub(super) fn replayed_tree(
    dir: &Path,
    base: &str,
    head: &str,
    onto: &str,
) -> Result<Result<String, Vec<String>>> {
    // Commits of these three trees with `base` as the only merge base: `merge-tree --merge-base`
    // needs a newer Git than the rest of roomia.
    let tree = |commit: &str| format!("{commit}^{{tree}}");
    let message = "Replay a job's patch";
    let start = git_text(dir, &["commit-tree", &tree(base), "-m", message])?;
    let side = |commit: &str| {
        git_text(
            dir,
            &["commit-tree", &tree(commit), "-p", &start, "-m", message],
        )
    };
    merged_tree(
        dir,
        &["-c", "merge.renames=false"],
        &side(onto)?,
        &side(head)?,
    )
}

/// The tree of merging `theirs` into `ours`, written in the Git directory `dir`, or the paths Git
/// could not merge. `config` goes before the Git command.
fn merged_tree(
    dir: &Path,
    config: &[&str],
    ours: &str,
    theirs: &str,
) -> Result<Result<String, Vec<String>>> {
    let output = git_command(dir)
        .args(config)
        .args([
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--no-messages",
            "-z",
            ours,
            theirs,
        ])
        .output()
        .context("could not run git")?;
    let mut fields = output.stdout.split(|byte| *byte == 0);
    let tree = String::from_utf8_lossy(fields.next().unwrap_or_default())
        .trim()
        .to_owned();
    match output.status.code() {
        Some(0) => {}
        Some(1) => {
            let mut paths = Vec::new();
            for path in fields.filter(|path| !path.is_empty()) {
                let path = String::from_utf8_lossy(path).into_owned();
                if !paths.contains(&path) {
                    paths.push(path);
                }
            }
            return Ok(Err(paths));
        }
        _ => anyhow::bail!(
            "git merge-tree failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ),
    }
    ensure!(is_commit_id(&tree), "git merge-tree returned no tree");
    Ok(Ok(tree))
}

/// The commits a new job on files `paths` and `access` starts from besides the room branch
/// (#350): for each job of `pending` (oldest first) that sealed a change to a file the new job
/// declared it writes, that job's own unlanded parents and its sealed head, imported into the
/// project. Hot files ([`crate::access::SHARED_FILES`]) and declared reads count for nothing,
/// as in the file wait. A job that cannot be read, is not sealed, was queued for another branch
/// or stands on work that is no longer pending is left out.
pub(crate) fn pin_parents(
    room: &Room,
    pending: &[String],
    paths: &[String],
    access: Option<&crate::access::JobAccess>,
) -> Result<Vec<Parent>> {
    let project = roomia_platform::fs::canonicalize(room.workspace())?;
    let declared = Declared::new(&project, paths, access);
    if declared.folders.is_empty() && declared.files.is_empty() {
        return Ok(Vec::new());
    }
    let target = git_text(&project, &["symbolic-ref", "HEAD"])?;
    let head = git_text(&project, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    // Every pending sealed head so far, whether the new job needs it or not.
    let mut sealed: Vec<Parent> = Vec::new();
    let mut parents: Vec<Parent> = Vec::new();
    for id in pending {
        let Ok(worktree) = Worktree::load(room, id) else {
            continue;
        };
        if worktree.target != target {
            continue;
        }
        let found = (|| -> Result<Vec<Parent>> {
            // Its commit would bring back room commits that were dropped since, and cannot land.
            ensure!(
                is_ancestor(&project, worktree.room_start(), &head)?,
                "the room branch moved away from its starting commit"
            );
            let this = Parent {
                job: id.clone(),
                commit: worktree.sealed_head()?,
                base: worktree.base.clone(),
            };
            let mut found: Vec<Parent> = worktree
                .unlanded_parents(&head)?
                .into_iter()
                .cloned()
                .collect();
            if found.iter().any(|parent| !sealed.contains(parent)) {
                return Ok(Vec::new());
            }
            sealed.push(this.clone());
            let overlaps = worktree.sealed_paths(&this.commit)?.iter().any(|path| {
                declared.covers(path)
                    && !path
                        .to_str()
                        .is_some_and(|path| crate::access::is_shared(&path.replace('\\', "/")))
            });
            if !overlaps {
                return Ok(Vec::new());
            }
            worktree.import_head(&this.commit)?;
            found.push(this);
            Ok(found)
        })();
        match found {
            Ok(found) => {
                for parent in found {
                    if !parents.contains(&parent) {
                        parents.push(parent);
                    }
                }
            }
            Err(error) => eprintln!("roomia: not starting from pending job {id}: {error:#}"),
        }
    }
    Ok(parents)
}

/// The commit job `id` starts from: the room commit `head` with those of `parents` it does not
/// hold yet merged in, in order, and these parents. `None` when there are none or one does not
/// merge cleanly.
pub(super) fn stack(
    room: &Room,
    project: &Path,
    id: &str,
    head: &str,
    parents: &[Parent],
) -> Result<Option<(String, Vec<Parent>)>> {
    let mut start = head.to_owned();
    let mut used = Vec::new();
    for parent in parents {
        if parent.landed(project, head)? {
            continue;
        }
        used.push(parent.clone());
        if is_ancestor(project, &parent.commit, &start)? {
            continue;
        }
        start = if is_ancestor(project, &start, &parent.commit)? {
            parent.commit.clone()
        } else {
            let message = format!("Start job {id} from pending job {}", parent.job);
            match merge_commit(project, &start, &parent.commit, &message)? {
                Ok(merged) => merged,
                Err(_) => return Ok(None),
            }
        };
    }
    if used.is_empty() {
        return Ok(None);
    }
    ensure_untracked_room(room, project, &start)?;
    Ok(Some((start, used)))
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;

    #[test]
    fn a_checkout_on_pending_work_lands_only_after_it() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let parent = Worktree::create(&room, "parent")?;
        fs::write(parent.path.join("seed"), "parent")?;
        let pinned = parent.seal("parent", &[])?;
        let current = commit_file(&project, "room.rs", "room\n")?;

        let pending = ["parent".to_owned()];
        let unrelated = pin_parents(&room, &pending, &["other.rs".into()], None)?;
        assert!(unrelated.is_empty());
        let parents = pin_parents(&room, &pending, &["seed".into()], None)?;
        assert_eq!(parents.len(), 1);
        assert_eq!(parents[0].commit, pinned);

        // The start holds both sides, and the job's own changes hold neither.
        let child = Worktree::create_with(&room, "child", None, &parents)?;
        assert_eq!(fs::read_to_string(child.path.join("seed"))?, "parent");
        assert!(child.path.join("room.rs").is_file());
        assert_eq!(child.room_start(), current);
        fs::write(child.path.join("child.rs"), "child")?;
        let head = child.seal("child", &[".".into()])?;
        assert_eq!(child.sealed_paths(&head)?, [PathBuf::from("child.rs")]);
        // A third job on the child's file needs the parent's commit first.
        let both = ["parent".to_owned(), "child".to_owned()];
        let chain = pin_parents(&room, &both, &["child.rs".into()], None)?;
        let chain: Vec<&str> = chain.iter().map(|parent| parent.job.as_str()).collect();
        assert_eq!(chain, ["parent", "child"]);

        // No way in lands the parent's change through the child.
        let child = Worktree::load(&room, "child")?;
        let error = child.candidate(&current).unwrap_err().to_string();
        assert!(error.contains("of job parent"), "{error}");
        let forced = child.land(&room, &Candidate::FastForward(head));
        assert!(matches!(forced, Err(LandError::HeadMoved(_))), "{forced:?}");
        assert_eq!(git_text(&project, &["rev-parse", "HEAD"])?, current);

        assert!(parent.finish(&room, "parent")?.is_none());
        assert!(child.finish(&room, "child")?.is_none());
        assert_eq!(fs::read_to_string(project.join("seed"))?, "parent");
        assert_eq!(fs::read_to_string(project.join("child.rs"))?, "child");
        Ok(())
    }

    #[test]
    fn pending_work_that_does_not_merge_cleanly_is_left_out() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let parent = Worktree::create(&room, "parent")?;
        fs::write(parent.path.join("seed"), "parent")?;
        parent.seal("parent", &[])?;
        let current = commit_file(&project, "seed", "room")?;
        let parents = pin_parents(&room, &["parent".into()], &["seed".into()], None)?;
        assert_eq!(parents.len(), 1);

        let child = Worktree::create_with(&room, "child", None, &parents)?;
        assert!(child.parents().is_empty());
        assert_eq!(child.base, current);
        assert_eq!(fs::read_to_string(child.path.join("seed"))?, "room");
        Ok(())
    }

    #[test]
    fn a_replay_that_stopped_halfway_is_finished_or_taken_back() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let parent = Worktree::create(&room, "parent")?;
        fs::write(parent.path.join("seed"), "parent")?;
        parent.seal("parent", &[])?;
        let parents = pin_parents(&room, &["parent".into()], &["seed".into()], None)?;
        let mut child = Worktree::create_with(&room, "child", None, &parents)?;
        fs::write(child.path.join("child.rs"), "child")?;
        let sealed = child.seal("child", &[".".into()])?;
        let stacked = child.base.clone();
        let onto = commit_file(&project, "room.rs", "room\n")?;
        let dropped = vec![DroppedParent {
            job: "parent".into(),
            why: "it was cancelled".into(),
        }];

        // An untracked file in the way refuses the move, and the job stays as it was.
        fs::write(child.path.join("room.rs"), "mine\n")?;
        assert!(child.replay(&sealed, &onto, dropped.clone()).is_err());
        let mut child = Worktree::load(&room, "child")?;
        assert_eq!((&child.base, &child.parents), (&stacked, &parents));
        assert!(child.replay.is_none() && child.dropped.is_empty());
        assert_eq!(child.sealed_head()?, sealed);
        assert_eq!(fs::read_to_string(child.path.join("room.rs"))?, "mine\n");
        fs::remove_file(child.path.join("room.rs"))?;

        let replayed = child
            .replay(&sealed, &onto, dropped.clone())?
            .expect("the patch applies");
        assert_eq!(child.sealed_paths(&replayed)?, [PathBuf::from("child.rs")]);
        assert_eq!(
            git_text(&child.common_git_dir, &["rev-parse", BEFORE_REPLAY])?,
            sealed
        );

        // The process died after the branch and the pin moved, before it saved the record.
        child.replay = Some(Replay {
            from: sealed,
            base: onto.clone(),
            head: replayed.clone(),
            dropped: dropped.clone(),
        });
        child.base.clone_from(&stacked);
        child.parents = parents;
        child.dropped.clear();
        child.replayed_from = None;
        child.save(&child.record_path())?;
        Worktree::load(&room, "child")?.resume_replay()?;

        let child = Worktree::load(&room, "child")?;
        assert_eq!(child.base, onto);
        assert!(child.parents.is_empty() && child.replay.is_none());
        assert_eq!(child.dropped, dropped);
        assert!(child.replayed_from(&stacked));
        assert_eq!(child.sealed_head()?, replayed);
        assert!(child.finish(&room, "child")?.is_none());
        assert_eq!(
            fs::read_to_string(project.join("seed"))?,
            "shared object",
            "the parent's change landed"
        );
        assert_eq!(fs::read_to_string(project.join("child.rs"))?, "child");
        Ok(())
    }
}
