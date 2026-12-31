use super::*;

/// The record's name in the queue directory. [`Queue::entries`] takes only names that start
/// with a digit, so it is never read as an entry.
const FILE: &str = "batch.json";
const VERSION: u32 = 1;
/// The most jobs one batch holds.
pub(super) const MAX_MEMBERS: usize = 4;

/// What a batch that did not land leaves on the entry of one of its jobs. The default is a
/// job that merges alone from then on.
#[derive(Clone, Default)]
struct Mark {
    part: Option<String>,
    blamed: Option<Blamed>,
    probe: Option<test_runner::Probe>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct RepairSplit {
    culprit: usize,
    why: String,
    run: CheckRun,
}

/// How far a batch got. Each one is saved before the work it names, except `Landed`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Stage {
    /// The members are chosen; the candidate is not known yet.
    Building,
    /// The tests run on the candidate.
    Testing,
    /// The tests ended well and the room branch may move to the candidate at any time.
    Landing,
    /// The room branch holds the candidate; the members' outcomes are being recorded.
    Landed,
}

impl Stage {
    fn as_str(self) -> &'static str {
        match self {
            Self::Building => "building",
            Self::Testing => "testing",
            Self::Landing => "landing",
            Self::Landed => "landed",
        }
    }
}

/// One job of a batch, as it was queued.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Member {
    /// The file name of its queue entry.
    entry: String,
    room: EntryRoom,
    id: String,
    /// The sealed job head.
    head: String,
    /// When the leader approved it; `None` for a job that was queued without a review.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    approved_at: Option<chrono::DateTime<Utc>>,
    /// The jobs it started from. Their work was on the room branch when it was queued.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    parents: Vec<Parent>,
    source: MergeSource,
    /// Its landing is on the job record.
    #[serde(default)]
    recorded: bool,
}

impl Member {
    /// The job of the queue entry at `path`, with its checkout sealed in `pending`.
    pub(super) fn new(path: &Path, entry: &Entry, pending: &PendingMerge) -> Result<Self> {
        ensure!(
            pending.worktree.id() == entry.id && pending.head == entry.head,
            "the commit of job {} changed after it was queued",
            entry.id
        );
        Ok(Self {
            entry: file_name(path),
            room: entry.room.clone(),
            id: entry.id.clone(),
            head: entry.head.clone(),
            approved_at: entry.approved_at,
            parents: pending.worktree.parents().to_vec(),
            source: pending.worktree.merge_source(),
            recorded: false,
        })
    }

    fn open_room(&self, queue: &Queue) -> Result<Room> {
        Room::open(self.room.path(&queue.dir.join(&self.entry))?)
    }

    /// Refuses a job that may no longer land as it was queued. Called under its jobs lock.
    fn ensure_wanted(&self, room: &Room, jobs: &Jobs) -> Result<()> {
        let id = &self.id;
        ensure!(
            !jobs::cancelled_record(room.path(), id) && !jobs::closed_record(room.path(), id),
            "job {id} was cancelled or closed after it was queued"
        );
        ensure!(
            !jobs.waiting_for_review(id) && jobs.review_approved_at(id) == self.approved_at,
            "the approval of job {id} changed after it was queued"
        );
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Record {
    version: u32,
    /// The process that owns the batch.
    pid: u32,
    birth: Option<u64>,
    stage: Stage,
    /// The branch the batch lands on, as a full ref name.
    target: String,
    /// The room head the batch is built on.
    parent: String,
    /// The merge commit that holds every member's head, from `testing` on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    candidate: Option<String>,
    /// Why no tests ran on the candidate, when it lands without them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unverified: Option<String>,
    members: Vec<Member>,
    /// The tests did not pass, so every member needs a verified gate before it lands. Saved
    /// before any member leaves the batch.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    failed: bool,
    /// A named failure is saved before any member leaves the batch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    split: Option<RepairSplit>,
}

impl Record {
    /// Refuses a record this version cannot act on, also before it is written.
    fn check(&self) -> Result<()> {
        ensure!(
            self.version == VERSION,
            "it has version {}, and this roomia reads version {VERSION}",
            self.version
        );
        ensure!(
            (2..=MAX_MEMBERS).contains(&self.members.len()),
            "a batch holds 2 to {MAX_MEMBERS} jobs, not {}",
            self.members.len()
        );
        ensure!(
            self.target.starts_with("refs/heads/")
                && workspace::is_commit_id(&self.parent)
                && self
                    .candidate
                    .as_deref()
                    .is_none_or(workspace::is_commit_id),
            "its branch or one of its commits is not valid"
        );
        ensure!(
            self.candidate.is_none() == (self.stage == Stage::Building),
            "its candidate does not fit stage {}",
            self.stage.as_str()
        );
        ensure!(
            self.split.as_ref().is_none_or(|split| {
                self.stage == Stage::Testing
                    && split.culprit < self.members.len()
                    && matches!(split.run, CheckRun::Failed { .. })
            }),
            "the saved split does not fit the batch"
        );
        ensure!(
            !self.failed || self.stage == Stage::Testing,
            "failed tests do not fit stage {}",
            self.stage.as_str()
        );
        // The name of an entry after its sequence number: the room key and the job.
        let job = |member: &Member| {
            member
                .entry
                .split_once('-')
                .map(|(_, job)| job.to_owned())
                .unwrap_or_default()
        };
        for (index, member) in self.members.iter().enumerate() {
            ensure!(
                valid_id(&member.id)
                    && member.entry.starts_with(|c: char| c.is_ascii_digit())
                    && member.entry.ends_with(&format!("-{}.json", member.id))
                    && !member.entry.contains(['/', '\\'])
                    && workspace::is_commit_id(&member.head)
                    && member.source.target == self.target
                    && (!member.recorded || self.stage == Stage::Landed),
                "its job number {} is not valid",
                index + 1
            );
            ensure!(
                self.members[..index]
                    .iter()
                    .all(|other| job(other) != job(member)),
                "job {} is in it twice",
                member.id
            );
        }
        Ok(())
    }

    /// Whether the target branch holds the candidate, see [`branch_holds`].
    fn on_target(&self, project: &Path) -> Result<bool> {
        match &self.candidate {
            Some(candidate) => branch_holds(project, &self.target, candidate),
            None => Ok(false),
        }
    }

    /// Moves the member's queue entry to `state`, with the batch's candidate. False when the
    /// entry is gone or holds another commit.
    fn mark(&self, queue: &Queue, member: &Member, state: EntryState) -> Result<bool> {
        queue.rewrite(&queue.dir.join(&member.entry), |entry| {
            if entry.head != member.head {
                return false;
            }
            entry.state = state;
            entry.candidate = self.candidate.clone().map(Candidate::Merge);
            entry.tested_parent = Some(self.parent.clone());
            entry.unverified.clone_from(&self.unverified);
            true
        })
    }

    /// Marks that let every member merge alone.
    fn all_alone(&self) -> Vec<Mark> {
        vec![Mark::default(); self.members.len()]
    }

    /// Whether the tests of the batch failed. A record of an older version says so only with a
    /// saved split.
    fn tests_failed(&self) -> bool {
        self.failed || self.split.is_some()
    }

    fn finish_split(&self, queue: &Queue, why: &str, marks: &[Mark]) -> Result<Option<Room>> {
        let repair = self.put_back(queue, why, marks)?;
        if self.tests_failed() {
            roomia_platform::fs::sync_dir(&queue.dir)?;
        }
        remove(queue)?;
        if self.tests_failed() {
            roomia_platform::fs::sync_dir(&queue.dir)?;
        }
        Ok(repair)
    }

    /// Makes the remaining members waiting entries again. A missing entry stays out.
    fn put_back(&self, queue: &Queue, why: &str, marks: &[Mark]) -> Result<Option<Room>> {
        for (index, (member, mark)) in self.members.iter().zip(marks).enumerate() {
            if self
                .split
                .as_ref()
                .is_some_and(|split| split.culprit == index)
            {
                continue;
            }
            let alone = mark.part.is_none();
            let back = queue.rewrite(&queue.dir.join(&member.entry), |entry| {
                if entry.head != member.head {
                    return false;
                }
                entry.state = EntryState::Queued;
                entry.candidate = None;
                entry.tested_parent = None;
                entry.unverified = None;
                entry.alone |= alone;
                entry.part.clone_from(&mark.part);
                entry.must_test |= self.tests_failed();
                entry.probe.clone_from(&mark.probe);
                // One an interrupted split already wrote stays: it is still true.
                if mark.blamed.is_some() {
                    entry.blamed.clone_from(&mark.blamed);
                }
                true
            })?;
            if back && let Ok(room) = member.open_room(queue) {
                let log = MergeLog::new(&room, &member.id);
                let next = if alone {
                    "to be merged alone".to_owned()
                } else {
                    let with: Vec<&str> = self
                        .members
                        .iter()
                        .zip(marks)
                        .filter(|(other, theirs)| {
                            theirs.part == mark.part && other.entry != member.entry
                        })
                        .map(|(other, _)| other.id.as_str())
                        .collect();
                    format!("to be tested again with {}", job_list(&with))
                };
                log.line(format!("{why}; nothing landed, back in the queue {next}"));
                let jobs = Jobs::new(&room);
                // The entry goes with this merge; a fix round or a retry queues a new one.
                if alone && let Err(error) = jobs.merge_alone(&member.id) {
                    log.line(format!(
                        "could not note on the job that it merges alone: {error:#}"
                    ));
                }
                // A job without a record has no phase.
                let _ = jobs.set_phase(&member.id, "queued");
            }
        }
        if let Some(split) = &self.split {
            return self.publish_repair(queue, why, split);
        }
        Ok(None)
    }

    /// Publish the repair last. Its owner can start as soon as the entry disappears.
    fn publish_repair(
        &self,
        queue: &Queue,
        why: &str,
        split: &RepairSplit,
    ) -> Result<Option<Room>> {
        let member = &self.members[split.culprit];
        let path = queue.dir.join(&member.entry);
        let Some(entry) = read_entry(&path)? else {
            // The owner may have stopped after publishing and removing the entry.
            return Ok(member
                .open_room(queue)
                .ok()
                .filter(|room| Jobs::new(room).batch_repair(&member.id).is_some()));
        };
        if entry.head != member.head {
            return Ok(None);
        }
        let room = member.open_room(queue)?;
        let jobs = Jobs::new(&room);
        let note = self.blame(split.culprit, split.why.clone()).note();
        let repair = jobs::Repair::new(&member.head, split.run.clone(), note);
        let published = jobs.save_batch_repair(&member.id, member.approved_at, repair)?;
        if published {
            MergeLog::new(&room, &member.id).line(format!(
                "{why}. The failure points to this job ({}). Leaving the queue for repair.",
                split.why
            ));
        }
        queue.remove(&path)?;
        Ok(published.then_some(room))
    }

    fn blame(&self, index: usize, why: String) -> Blamed {
        let others = || {
            self.members
                .iter()
                .enumerate()
                .filter(move |(other, _)| *other != index)
                .map(|(_, member)| member)
        };
        Blamed {
            batch: others().map(|member| member.id.clone()).collect(),
            after: others().map(|member| member.entry.clone()).collect(),
            why,
        }
    }

    fn split_marks(&self, culprit: Option<usize>) -> Vec<Mark> {
        let half = self.members.len().div_ceil(2);
        let second = |index: usize| culprit.map_or(index >= half, |culprit| index == culprit);
        let candidate = self.candidate.as_deref().unwrap_or_default();
        let mut marks = self.all_alone();
        for (index, mark) in marks.iter_mut().enumerate() {
            let part = second(index);
            let size = (0..self.members.len())
                .filter(|other| second(*other) == part)
                .count();
            if size > 1 {
                // The failed commit makes the name new, so nobody else can have it.
                mark.part = Some(format!("{candidate}/{}", if part { 2 } else { 1 }));
            }
        }
        marks
    }

    /// Marks a member of a landed batch done on its job record and removes its checkout.
    /// Running it again after a crash changes nothing that was recorded.
    fn record_landing(&self, queue: &Queue, member: &Member) -> Result<()> {
        let id = &member.id;
        let room = match member.open_room(queue) {
            Ok(room) => room,
            Err(error) => {
                let entry = queue.dir.join(&member.entry);
                // Without its room there is nobody to report to.
                if member.room.is_gone(&entry) {
                    return Ok(());
                }
                let why = format!(
                    "job {id} landed in a merge batch, but its room cannot be opened to record \
                     that: {error:#}. The batch record {} is kept, and the next merge tries again",
                    path(queue).display()
                );
                if let Ok(location) = member.room.path(&entry) {
                    MergeLog::at(&location, id).line(&why);
                }
                bail!(why);
            }
        };
        let jobs = Jobs::new(&room);
        if jobs
            .finished_landing(id)
            .is_some_and(|done| done.to == self.candidate)
        {
            return Ok(());
        }
        let log = MergeLog::new(&room, id);
        log.line(format!(
            "the queue process {} died after it landed this job in a batch; recovering",
            self.pid
        ));
        let mut outcome = landed_before_death(self.unverified.as_deref());
        outcome.head = Some(member.head.clone());
        outcome.source = Some(member.source.clone());
        if self.unverified.is_none() {
            outcome.tested.clone_from(&self.candidate);
        }
        outcome.from = Some(self.parent.clone());
        outcome.to.clone_from(&self.candidate);
        outcome.batch = self
            .members
            .iter()
            .filter(|other| other.entry != member.entry)
            .map(|other| other.id.clone())
            .collect();
        outcome.log = Some(log.path.clone());
        match Worktree::load(&room, id) {
            Ok(worktree) => {
                clean_up_landed(&room, &worktree, id, &log, &member.head, &mut outcome);
            }
            Err(error) => {
                outcome.warning = Some(format!("could not remove the job worktree: {error:#}"));
            }
        }
        log.line(format!("recovered outcome: {}", outcome.state.as_str()));
        if let Err(error) = jobs.record_merge(id, outcome.to_value()) {
            log.line(format!(
                "could not record the outcome on the job: {error:#}"
            ));
            // A job whose record was deleted has nothing left to mark.
            ensure!(
                !jobs.path(id, "json")?.try_exists()?,
                "job {id} landed in a merge batch, but that could not be recorded: {error:#}. \
                     The batch record {} is kept, and the next merge tries again",
                path(queue).display()
            );
        }
        workspace::build_cache::release(&room, id);
        Ok(())
    }
}

pub(super) fn path(queue: &Queue) -> PathBuf {
    queue.dir.join(FILE)
}

/// The queue entries (file names) of the batch a living process is testing or landing. Empty
/// without one, also when the record cannot be read: the next merge reports that.
pub(super) fn running_members(queue: &Queue) -> BTreeSet<String> {
    let Ok(Some(record)) = read(queue) else {
        return BTreeSet::new();
    };
    // The owner is the process of the first member, whose entry is removed last.
    let owner_alive = record.members.first().is_some_and(|first| {
        let path = queue.dir.join(&first.entry);
        read_entry(&path).ok().flatten().is_some_and(|entry| {
            entry.pid == record.pid
                && entry
                    .room
                    .path(&path)
                    .is_ok_and(|room| entry.holder_alive(&room))
        })
    });
    if !owner_alive {
        return BTreeSet::new();
    }
    record
        .members
        .into_iter()
        .map(|member| member.entry)
        .collect()
}

fn read(queue: &Queue) -> Result<Option<Record>> {
    let path = path(queue);
    let parse = |bytes: Vec<u8>| -> Result<Record> {
        let record: Record = serde_json::from_slice(&bytes)?;
        record.check()?;
        Ok(record)
    };
    let record = match fs::read(&path) {
        Ok(bytes) => parse(bytes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => Err(error.into()),
    };
    record.map(Some).with_context(|| {
        format!(
            "the merge queue is stopped: its batch record {} cannot be read, so roomia cannot \
                 tell whether the jobs in it landed. This merge tested and landed nothing. Look \
                 for those jobs in `git log` of the room branch, move the file away, then run \
                 `roomia merge retry` for each job that did not land",
            path.display()
        )
    })
}

fn write(queue: &Queue, record: &Record) -> Result<()> {
    record.check().context("invalid merge batch")?;
    atomic_write(&path(queue), &serde_json::to_vec_pretty(record)?)
}

fn remove(queue: &Queue) -> Result<()> {
    match fs::remove_file(path(queue)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

/// Finishes the batch an earlier turn holder left behind, without testing or moving the branch.
/// Returns the room of the one possible repair so the caller can restart it.
pub(super) fn recover(queue: &Queue, _turn: &Turn, room: &Room) -> Result<Option<Room>> {
    let Some(mut record) = read(queue)? else {
        return Ok(None);
    };
    let project = roomia_platform::fs::canonicalize(room.workspace())?;
    let landed = match record.stage {
        Stage::Building | Stage::Testing => false,
        Stage::Landed if record.members.iter().all(|member| member.recorded) => true,
        Stage::Landing | Stage::Landed => record.on_target(&project).with_context(|| {
            format!(
                "the merge queue is stopped: Git cannot tell whether the batch in {} landed",
                path(queue).display()
            )
        })?,
    };
    if !landed {
        ensure!(
            record.stage != Stage::Landed,
            "the merge queue is stopped: the batch record {} says that {} was at commit {}, \
                 which is no longer on it. Bring that commit back, or move the file away and run \
                 `roomia merge retry` for each job that should land again",
            path(queue).display(),
            record.target,
            record.candidate.as_deref().unwrap_or_default()
        );
        let why = format!(
            "the queue process {} died with this job in a batch in stage {}",
            record.pid,
            record.stage.as_str()
        );
        let marks = record.split.as_ref().map_or_else(
            || record.all_alone(),
            |split| record.split_marks(Some(split.culprit)),
        );
        return record.finish_split(queue, &why, &marks);
    }
    if record.stage == Stage::Landing {
        record.stage = Stage::Landed;
        write(queue, &record)?;
    }
    for index in 0..record.members.len() {
        if !record.members[index].recorded {
            record.record_landing(queue, &record.members[index])?;
            record.members[index].recorded = true;
            write(queue, &record)?;
        }
        queue.remove(&queue.dir.join(&record.members[index].entry))?;
    }
    remove(queue)?;
    Ok(None)
}

/// A batch this process works on. Dropping it leaves the record for [`recover`], like a crash.
pub(super) struct Batch<'a> {
    queue: &'a Queue,
    /// Held as long as the batch, so that no other process recovers it meanwhile.
    _turn: &'a Turn,
    project: PathBuf,
    record: Record,
    /// What [`Batch::split`] leaves for the next gates to run first.
    probe: Option<test_runner::Probe>,
}

impl<'a> Batch<'a> {
    /// The tests that failed, for [`Batch::split`].
    pub(super) fn probing(mut self, probe: Option<test_runner::Probe>) -> Self {
        self.probe = probe;
        self
    }

    /// Saves a new batch of `members`, to be built on the room head `parent`.
    pub(super) fn create(
        room: &Room,
        queue: &'a Queue,
        turn: &'a Turn,
        parent: &str,
        members: Vec<Member>,
    ) -> Result<Self> {
        queue.verify_room(room)?;
        ensure!(
            read(queue)?.is_none(),
            "the merge queue already has a batch in {}",
            path(queue).display()
        );
        let project = roomia_platform::fs::canonicalize(room.workspace())?;
        for member in &members {
            for work in &member.parents {
                ensure!(
                    workspace::holds_job_work(&project, &work.base, &work.commit, parent)?
                        .is_some(),
                    "job {} started from job {}, whose work is not on the room branch",
                    member.id,
                    work.job
                );
            }
        }
        let target = members
            .first()
            .map(|member| member.source.target.clone())
            .unwrap_or_default();
        let pid = process::id();
        let record = Record {
            version: VERSION,
            pid,
            birth: jobs::process_birth(pid),
            stage: Stage::Building,
            target,
            parent: parent.to_owned(),
            candidate: None,
            unverified: None,
            members,
            failed: false,
            split: None,
        };
        write(queue, &record)?;
        Ok(Self {
            queue,
            _turn: turn,
            project,
            record,
            probe: None,
        })
    }

    /// Call before the tests run on `candidate`, which must hold the batch's room head and
    /// the sealed head of every member.
    pub(super) fn start_tests(&mut self, candidate: &str) -> Result<()> {
        self.ensure_stage(Stage::Building)?;
        let heads = self.record.members.iter().map(|member| &member.head);
        for commit in std::iter::once(&self.record.parent).chain(heads) {
            ensure!(
                workspace::is_ancestor(&self.project, commit, candidate)?,
                "the batch candidate {candidate} does not hold commit {commit}"
            );
        }
        let mut next = self.record.clone();
        next.stage = Stage::Testing;
        next.candidate = Some(candidate.to_owned());
        self.save(next)?;
        for member in &self.record.members {
            ensure!(
                self.record.mark(self.queue, member, EntryState::Testing)?,
                "job {} left the merge queue",
                member.id
            );
        }
        Ok(())
    }

    /// Call once the tests passed on the candidate, or with the reason why none ran, and
    /// before the room branch moves. Fails when a member was cancelled or closed, left the
    /// queue or lost its approval; the batch must then be closed. Afterwards a cancel and
    /// `merge close` refuse the members (see [`is_landing`]).
    pub(super) fn start_landing(&mut self, unverified: Option<&str>) -> Result<()> {
        self.ensure_stage(Stage::Testing)?;
        let mut next = self.record.clone();
        next.stage = Stage::Landing;
        next.unverified = unverified.map(str::to_owned);
        self.save(next)?;
        for member in &self.record.members {
            let room = member.open_room(self.queue)?;
            let jobs = Jobs::new(&room);
            // As in `run_entry`: a cancel or `merge close` either sees the mark or came first.
            jobs.locked(|| {
                member.ensure_wanted(&room, &jobs)?;
                ensure!(
                    self.record.mark(self.queue, member, EntryState::Landing)?,
                    "job {} left the merge queue",
                    member.id
                );
                Ok(())
            })?;
        }
        Ok(())
    }

    /// Call after the room branch moved to the candidate, before any outcome is recorded.
    pub(super) fn landed(&mut self) -> Result<()> {
        self.ensure_stage(Stage::Landing)?;
        ensure!(
            self.record.on_target(&self.project)?,
            "{} does not hold the batch candidate",
            self.record.target
        );
        let mut next = self.record.clone();
        next.stage = Stage::Landed;
        self.save(next)
    }

    /// Call after the outcome of the member with the queue entry at `entry` is on its job
    /// record. Removes the entry.
    pub(super) fn settle(&mut self, entry: &Path) -> Result<()> {
        self.ensure_stage(Stage::Landed)?;
        let name = file_name(entry);
        let mut next = self.record.clone();
        next.members
            .iter_mut()
            .find(|member| member.entry == name)
            .with_context(|| format!("{name} is not in the batch"))?
            .recorded = true;
        self.save(next)?;
        self.queue.remove(entry)
    }

    /// Ends the batch: after a landing once every member is settled, else by putting the
    /// members back as ordinary entries. On an error the record stays for [`recover`].
    pub(super) fn close(self) -> Result<()> {
        if self.record.stage == Stage::Landed {
            ensure!(
                self.record.members.iter().all(|member| member.recorded),
                "the batch landed, but not every job in it is recorded"
            );
        } else {
            ensure!(
                self.record.stage != Stage::Landing || !self.record.on_target(&self.project)?,
                "the batch landed; its jobs cannot go back to the queue"
            );
            let why = format!(
                "the batch with this job ended in stage {}",
                self.record.stage.as_str()
            );
            self.record
                .put_back(self.queue, &why, &self.record.all_alone())?;
        }
        remove(self.queue)
    }

    /// Ends a batch whose tests failed. The member `culprit` names, by its position and with
    /// what points at it, leaves the others, which stay together: with `failed`, the failed
    /// run, its agent fixes that at once, else it is tested by itself behind them. Without
    /// a name the first half stays together and so does the second. A job left by itself
    /// merges alone, so every split leads to smaller test runs. No member lands without a
    /// verified gate from then on. [`recover`] finishes a saved repair split if the process stops
    /// while publishing it.
    pub(super) fn split(
        mut self,
        culprit: Option<(usize, String)>,
        failed: Option<CheckRun>,
    ) -> Result<()> {
        self.ensure_stage(Stage::Testing)?;
        let named = culprit.as_ref().map(|(index, _)| *index);
        let mut marks = self.record.split_marks(named);
        // With a name only that job is still looked at; the others are expected to pass.
        for (index, mark) in marks.iter_mut().enumerate() {
            if named.is_none_or(|named| named == index) {
                mark.probe.clone_from(&self.probe);
            }
        }
        if let Some((index, why)) = culprit {
            let mark = marks
                .get_mut(index)
                .context("the named job is not in the batch")?;
            if let Some(run) = failed {
                self.save_split(index, why, run)?;
            } else {
                mark.blamed = Some(self.record.blame(index, why));
            }
        }
        if !self.record.failed {
            self.save_failure()?;
        }
        let why = "the tests of the batch with this job failed";
        self.record.finish_split(self.queue, why, &marks).map(drop)
    }

    /// Saves that the tests failed, so that a crash while the members go back cannot lose it.
    pub(super) fn save_failure(&mut self) -> Result<()> {
        let mut next = self.record.clone();
        next.failed = true;
        self.save(next)?;
        roomia_platform::fs::sync_dir(&self.queue.dir)?;
        Ok(())
    }

    pub(super) fn save_split(&mut self, culprit: usize, why: String, run: CheckRun) -> Result<()> {
        let mut next = self.record.clone();
        next.failed = true;
        next.split = Some(RepairSplit { culprit, why, run });
        self.save(next)?;
        roomia_platform::fs::sync_dir(&self.queue.dir)?;
        Ok(())
    }

    fn ensure_stage(&self, stage: Stage) -> Result<()> {
        ensure!(
            self.record.stage == stage,
            "the batch is in stage {}, not {}",
            self.record.stage.as_str(),
            stage.as_str()
        );
        Ok(())
    }

    fn save(&mut self, next: Record) -> Result<()> {
        write(self.queue, &next)?;
        self.record = next;
        Ok(())
    }
}
