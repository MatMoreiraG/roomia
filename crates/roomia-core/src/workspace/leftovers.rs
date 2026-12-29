use super::*;

/// A job worktree, or only its starting-commit pin, still present for a room.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Leftover {
    pub id: String,
    /// The job's state directory (`<job_dir>`), which may no longer exist for a pin.
    pub path: PathBuf,
    /// The room still has a record for this job.
    pub job_record: bool,
    pub state: LeftoverState,
}

impl Leftover {
    /// Removes a clean, merged worktree if its job was accepted or has no job record.
    pub fn clean(&self, room: &Room) -> Result<bool> {
        if self.state != LeftoverState::Merged {
            return Ok(false);
        }
        let worktree = Worktree::load(room, &self.id)?;
        // Read first: a commit made after the check below is then newer than this one.
        let head = worktree.branch_head()?;
        if !jobs::Jobs::new(room).can_clean_worktree(&self.id)?
            || worktree.leftover_state()? != LeftoverState::Merged
        {
            return Ok(false);
        }
        if let Some(warning) = worktree.cleanup_with_deliverables(&head, &[]) {
            anyhow::bail!("{warning}");
        }
        Ok(true)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LeftoverState {
    /// The job branch is on the room branch and the checkout holds no other files, so
    /// `cleanup` can remove it.
    Merged,
    /// The job branch is on the room branch, but the checkout still has files that were
    /// never committed (or are ignored); `cleanup` refuses until they are saved or removed.
    Unsaved,
    /// The job branch has commits the room branch lacks.
    Unmerged,
    /// The worktree could not be reattached; the reason says why.
    Unreadable(String),
    /// Only `refs/roomia/worktrees/<key>` is left in the project.
    PinOnly,
}

/// Everything `roomia worktrees remove` deletes for one job: its state directory (checkout and
/// private repository) and the starting ref in the project. The paths come from the room and
/// the job id, never from files the job could write.
pub struct Removal {
    pub id: String,
    job_dir: Option<PathBuf>,
    pub checkout: Option<PathBuf>,
    pub private_git: Option<PathBuf>,
    pub base_ref: Option<String>,
    project: PathBuf,
    base: Option<String>,
    /// Allocated bytes of the state directory; a lower bound when `partial`.
    pub bytes: u64,
    pub partial: bool,
    /// Commits (`<short id> <subject>`) the room branch does not hold, or why that is unknown.
    pub unlanded: Result<Vec<String>, String>,
    /// Changed and untracked files in the checkout, when it could still be inspected.
    pub uncommitted: Option<usize>,
}

impl Removal {
    /// Looks up what is left of job `id`. Fails when the job is running, queued or merging, or
    /// when nothing is left.
    pub fn plan(room: &Room, id: &str) -> Result<Self> {
        ensure!(
            !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
            "invalid job id {id:?}"
        );
        ensure_not_queued(room, id)?;
        jobs::Jobs::new(room).while_idle(id, || Self::inspect(room, id))
    }

    fn inspect(room: &Room, id: &str) -> Result<Self> {
        let layout = Layout::new(room, id)?;
        let job_dir = match fs::symlink_metadata(layout.job_dir()) {
            Ok(meta) => {
                ensure!(
                    meta.is_dir(),
                    "{} is not a directory; remove it by hand",
                    layout.job_dir().display()
                );
                Some(layout.job_dir().to_owned())
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        let base = git_text(
            &layout.project,
            &["rev-parse", "--verify", "--quiet", &layout.base_ref],
        )
        .ok();
        ensure!(
            job_dir.is_some() || base.is_some(),
            "no retained checkout for job {id}"
        );
        let present = |path: &Path| fs::symlink_metadata(path).is_ok().then(|| path.to_owned());
        let checkout = present(&layout.path);
        let private_git = present(&layout.common_git_dir);
        let (bytes, complete) = job_dir
            .as_deref()
            .map_or((0, true), |dir| disk_use(dir, BUILD_SCAN_LIMIT));
        let unlanded = match &private_git {
            Some(_) => {
                unlanded_commits(&layout, id, base.as_deref()).map_err(|error| format!("{error:#}"))
            }
            None => Ok(Vec::new()),
        };
        // Git runs in the checkout only when it passes the same tamper checks as a merge.
        let uncommitted = checkout.as_ref().and_then(|path| {
            Worktree::load(room, id).ok()?.verify_admin().ok()?;
            let output = status(path, false).ok()?;
            let entries = output.split(|byte| *byte == 0);
            Some(entries.filter(|field| field.get(2) == Some(&b' ')).count())
        });
        Ok(Self {
            id: id.into(),
            job_dir,
            checkout,
            private_git,
            base_ref: base.is_some().then_some(layout.base_ref),
            project: layout.project,
            base,
            bytes,
            partial: !complete,
            unlanded,
            uncommitted,
        })
    }

    /// Deletes what [`Removal::plan`] listed, after checking again that the job is idle. The
    /// ref goes last, so a failure leaves something `roomia worktrees` still lists.
    pub fn remove(&self, room: &Room) -> Result<()> {
        ensure_not_queued(room, &self.id)?;
        jobs::Jobs::new(room).while_idle(&self.id, || {
            if let Some(dir) = &self.job_dir {
                fs::remove_dir_all(dir)
                    .with_context(|| format!("could not delete {}", dir.display()))?;
            }
            if let (Some(base_ref), Some(base)) = (&self.base_ref, &self.base) {
                worktree_git(&self.project, ["update-ref", "-d", base_ref, base])?;
            }
            Ok(())
        })
    }
}

fn ensure_not_queued(room: &Room, id: &str) -> Result<()> {
    let queue = crate::merge_queue::snapshot(room)?;
    ensure!(
        !queue
            .entries
            .iter()
            .any(|entry| entry.id == id && entry.room == room.path()),
        "job {id} is queued in the merge queue; wait for the merge or cancel the job first"
    );
    Ok(())
}

/// The commits in the job's private repository that the room branch does not hold.
fn unlanded_commits(layout: &Layout, id: &str, base: Option<&str>) -> Result<Vec<String>> {
    let target = sealed_target(layout).unwrap_or_else(|| "HEAD".into());
    let target = git_text(&layout.project, &["rev-parse", "--verify", &target])
        .or_else(|_| git_text(&layout.project, &["rev-parse", "--verify", "HEAD"]))?;
    let refs = |dir: &Path| -> Result<BTreeMap<String, String>> {
        let format = "--format=%(refname) %(objectname)";
        let text = git_text(dir, &["for-each-ref", format, "refs/heads", "refs/stash"])?;
        Ok(text
            .lines()
            .filter_map(|line| line.split_once(' '))
            .map(|(name, oid)| (name.to_owned(), oid.to_owned()))
            .collect())
    };
    let dir = &layout.common_git_dir;
    let project = refs(&layout.project)?;
    let own = format!("refs/heads/{}", layout.branch);
    let mut tips = BTreeSet::new();
    for (name, oid) in refs(dir)? {
        // The private repository mirrors the project's branches; those are not job work.
        let mirrored = name != own
            && name != format!("refs/heads/{}", saved_branch(id))
            && match project.get(&name) {
                Some(there) => *there == oid || is_ancestor(dir, &oid, there)?,
                None => false,
            };
        if !mirrored {
            tips.insert(oid);
        }
    }
    // A detached HEAD in the checkout is on no branch.
    if let Ok(head) = git_text(dir, &["rev-parse", "--verify", "worktrees/checkout/HEAD"]) {
        tips.insert(head);
    }
    if let Some(base) = base {
        let mut missing = BTreeSet::new();
        for tip in tips {
            // A cherry-picked or squashed result counts as landed.
            if holds_job_work(dir, base, &tip, &target)?.is_none() {
                missing.insert(tip);
            }
        }
        tips = missing;
    }
    if tips.is_empty() {
        return Ok(Vec::new());
    }
    let mut args = vec!["log", "--no-show-signature", "--format=%h %s"];
    args.extend(tips.iter().map(String::as_str));
    args.push("--not");
    args.push(&target);
    args.extend(base);
    args.push("--");
    Ok(git_text(dir, &args)?.lines().map(str::to_owned).collect())
}

/// The room branch the job was queued for, from its worktree record, when readable.
fn sealed_target(layout: &Layout) -> Option<String> {
    let path = layout.job_dir().join(RECORD);
    if !fs::symlink_metadata(&path).ok()?.is_file() {
        return None;
    }
    let record: Record<MergeSource> = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    Some(record.worktree.target)
}

/// A retained checkout for the CLI tests, made the way a job's is.
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub fn retain_test_checkout(room: &Room, id: &str) -> Result<PathBuf> {
    Ok(Worktree::create_from(room, id, None)?.path)
}

/// Job worktrees and pins this room left behind (after a crash, a blocked merge, or a
/// failed cleanup). The integration checkout is not listed.
pub fn list_leftovers(room: &Room) -> Result<Vec<Leftover>> {
    let project = crate::room_locator::checkout_project(room)?;
    let directory = state::directory("worktrees")?;
    state::external(&directory, room)?;
    let prefix = format!(
        "{}-",
        crate::registry::storage_key(&crate::registry::directory()?, room)?
    );
    let job_record = |id: &str| {
        room.path()
            .join("jobs")
            .join(format!("{id}.json"))
            .is_file()
    };
    let mut found = BTreeMap::new();
    for entry in fs::read_dir(&directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(id) = name.to_str().and_then(|name| name.strip_prefix(&prefix)) else {
            continue;
        };
        let state = match Worktree::load(room, id) {
            Ok(worktree) => worktree
                .leftover_state()
                .unwrap_or_else(|error| LeftoverState::Unreadable(format!("{error:#}"))),
            Err(error) => LeftoverState::Unreadable(format!("{error:#}")),
        };
        found.insert(
            id.to_owned(),
            Leftover {
                id: id.into(),
                path: entry.path(),
                job_record: job_record(id),
                state,
            },
        );
    }
    let namespace = "refs/roomia/worktrees/";
    if let Ok(output) = worktree_git(&project, ["for-each-ref", "--format=%(refname)", namespace]) {
        for name in String::from_utf8_lossy(&output.stdout).lines() {
            let Some(id) = name
                .strip_prefix(namespace)
                .and_then(|key| key.strip_prefix(&prefix))
            else {
                continue;
            };
            if !found.contains_key(id) {
                found.insert(
                    id.to_owned(),
                    Leftover {
                        id: id.into(),
                        path: directory.join(format!("{prefix}{id}")),
                        job_record: job_record(id),
                        state: LeftoverState::PinOnly,
                    },
                );
            }
        }
    }
    Ok(found.into_values().collect())
}

/// The folders of this room's kept job checkouts in roomia's state folder, for the app's Delete
/// room. Only real folders named for this room are listed; nothing is reattached, and nothing
/// under the room or the project (such as its pins) is listed.
pub fn job_checkout_dirs(room: &Room) -> Result<Vec<PathBuf>> {
    let directory = state::directory("worktrees")?;
    state::external(&directory, room)?;
    let prefix = format!(
        "{}-",
        crate::registry::storage_key(&crate::registry::directory()?, room)?
    );
    let mut found = Vec::new();
    for entry in fs::read_dir(&directory)? {
        let entry = entry?;
        let ours = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(&prefix));
        if ours && entry.file_type()?.is_dir() {
            found.push(entry.path());
        }
    }
    found.sort();
    Ok(found)
}

/// The working folders of this room's jobs and merge gate, for identifying their processes.
pub fn process_worktree_dirs(room: &Room) -> Result<Vec<PathBuf>> {
    let mut found = job_checkout_dirs(room)?
        .into_iter()
        .map(|directory| directory.join("checkout"))
        .collect::<Vec<_>>();
    let directory = state::directory("worktrees")?;
    let key = storage_key(room, &roomia_platform::fs::canonicalize(room.workspace())?)?;
    let integration = integration_root(&directory, &key).join("checkout");
    if integration.is_dir() {
        found.push(integration);
    }
    found.sort();
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;

    #[test]
    fn lists_leftover_worktrees_by_class() -> Result<()> {
        let (dir, project) = worktree_project()?;
        let room = Room::init(&project)?;

        let merged = Worktree::create(&room, "merged")?;
        commit_file(&merged.path, "merged-result", "merged work")?;
        let checkout = merged.path.to_str().unwrap();
        worktree_git(&merged.common_git_dir, ["worktree", "lock", checkout])?;
        assert!(merged.finish(&room, "merged")?.is_some());
        worktree_git(&merged.common_git_dir, ["worktree", "unlock", checkout])?;
        fs::create_dir_all(room.path().join("jobs"))?;
        fs::write(room.path().join("jobs/merged.json"), "{}")?;

        let unmerged = Worktree::create(&room, "unmerged")?;
        commit_file(&unmerged.path, "unmerged-result", "unmerged work")?;
        let unsaved = Worktree::create(&room, "unsaved")?;
        fs::write(unsaved.path.join("draft"), "never committed")?;
        let broken = Worktree::create(&room, "broken")?;
        fs::remove_file(broken.record_path())?;
        let pin = format!(
            "refs/roomia/worktrees/{}-ghost",
            state::path_digest(room.path())
        );
        worktree_git(&project, ["update-ref", &pin, &merged.base])?;
        let other = Room::init_with_workspace(dir.path().join("other-room"), Some(&project))?;
        Worktree::create(&other, "foreign")?;
        drop(integration_checkout(&room)?);

        let leftovers = list_leftovers(&room)?;
        let ids: Vec<_> = leftovers.iter().map(|left| left.id.as_str()).collect();
        assert_eq!(ids, ["broken", "ghost", "merged", "unmerged", "unsaved"]);
        assert!(
            matches!(&leftovers[0].state, LeftoverState::Unreadable(reason) if reason.contains("no worktree record")),
            "{:?}",
            leftovers[0]
        );
        assert_eq!(leftovers[1].state, LeftoverState::PinOnly);
        assert_eq!(leftovers[2].state, LeftoverState::Merged);
        assert!(leftovers[2].job_record);
        assert!(!leftovers[3].job_record);
        assert_eq!(leftovers[2].path, merged.record_path().parent().unwrap());
        assert_eq!(leftovers[3].state, LeftoverState::Unmerged);
        assert_eq!(leftovers[4].state, LeftoverState::Unsaved);

        assert!(Worktree::load(&room, "merged")?.cleanup().is_none());
        assert_worktree_removed(&merged);
        let ids: Vec<_> = list_leftovers(&room)?
            .into_iter()
            .map(|left| left.id)
            .collect();
        assert_eq!(ids, ["broken", "ghost", "unmerged", "unsaved"]);
        Ok(())
    }

    #[test]
    fn cleans_only_merged_accepted_or_orphaned_worktrees() -> Result<()> {
        use crate::adapter::Config;
        use serde_json::json;

        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let jobs = jobs::Jobs::new(&room);
        let recorded = |accepted| {
            jobs.run_sync(
                "codex",
                &Config::default(),
                "edit",
                |id| {
                    let worktree = Worktree::create(&room, id)?;
                    if accepted {
                        commit_file(&worktree.path, "accepted", "accepted work")?;
                        worktree.integrate(&room, id)?;
                    }
                    jobs.enter_merge(id)?;
                    let state = if accepted { "accepted" } else { "blocked" };
                    jobs.record_merge(id, json!({"state": state}))?;
                    jobs.finish_merge(id, accepted, None)?;
                    Ok(worktree)
                },
                |_| json!({"text": "reply"}),
            )
        };
        let accepted = recorded(true)?;
        let blocked = recorded(false)?;
        let orphan = Worktree::create(&room, "orphan")?;
        commit_file(&orphan.path, "orphan-result", "orphan work")?;
        orphan.integrate(&room, "orphan")?;
        let unmerged = Worktree::create(&room, "unmerged")?;
        commit_file(&unmerged.path, "unmerged-result", "unmerged work")?;
        let unsaved = Worktree::create(&room, "unsaved")?;
        fs::write(unsaved.path.join("draft"), "unsaved work")?;

        let leftovers = list_leftovers(&room)?;
        assert_eq!(leftovers.len(), 5);
        for leftover in leftovers {
            assert_eq!(
                leftover.clean(&room)?,
                leftover.id == accepted.id || leftover.id == orphan.id
            );
        }
        assert_worktree_removed(&accepted);
        assert_worktree_removed(&orphan);
        assert!(blocked.path.is_dir());
        assert_eq!(
            fs::read_to_string(unmerged.path.join("unmerged-result"))?,
            "unmerged work"
        );
        assert_eq!(
            fs::read_to_string(unsaved.path.join("draft"))?,
            "unsaved work"
        );
        assert_eq!(
            fs::read_to_string(project.join("orphan-result"))?,
            "orphan work"
        );
        Ok(())
    }
}
