//! A guest's explicit requests to edit files, and the check of the checkout such a job runs in.
//!
//! Editing is off unless [`Guest::can_edit`] is set. A request names the seat, the turn it came
//! from and the files; [`crate::jobs::Jobs::start_meeting_edit`] checks it again and gives it at
//! most one job. Requests are kept apart from the meeting's events: they take no turn.
//! Show [`review`]'s diff, pass it to [`answer`], and use [`recover`] on restart for a
//! pending review. These operations take the jobs lock before updating the meeting.

use std::{
    io,
    path::{Component, Path},
};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use roomia_i18n::t;
use serde::{Deserialize, Serialize};

use super::{Actor, Approval, Guest, Meeting, Speaker, Status};
use crate::{access::JobAccess, jobs::Jobs, room::Room, workspace::Worktree};

/// A recorded request of a guest to edit the files it declared.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditRequest {
    /// Caller-supplied operation ID, unique among the edit requests of this meeting.
    pub id: String,
    pub seat: u8,
    /// The [`super::Turn::n`] of the guest's turn that asked for the edit.
    pub turn: u32,
    pub at: DateTime<Utc>,
    /// What the job is asked to do.
    pub task: String,
    /// The declared files, relative to the workspace.
    pub access: JobAccess,
    /// The job that does the edit, once it is claimed for one.
    #[serde(default)]
    pub job: Option<String>,
    /// The exact diff opened from this request, independent of any plan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<EditRevision>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditRevision {
    pub base: String,
    pub commit: String,
    /// A new review can start even on the same commit.
    pub requested: DateTime<Utc>,
    pub approval: Approval,
    /// Binds recovery to the original meeting and claim even after the receipt is consumed.
    pub(crate) origin: String,
}

impl EditRequest {
    pub(crate) fn origin(&self, meeting: &str) -> Result<String> {
        Ok(crate::state::digest(&serde_json::to_vec(&(
            meeting, &self.id, self.at, self.seat, self.turn, &self.job,
        ))?))
    }
}

/// Keep this with the displayed diff. The receipt never goes into the meeting file.
pub struct EditReview {
    meeting: String,
    edit: EditRequest,
    receipt: String,
    diff: String,
}

impl EditReview {
    pub fn request(&self) -> &EditRequest {
        &self.edit
    }

    pub fn diff(&self) -> &str {
        &self.diff
    }
}

/// Open the claimed job's diff. A fresh review after a checkout change needs a fresh answer.
pub fn review(room: &Room, id: &str, request: &str) -> Result<EditReview> {
    let (_, shown) = with_edit(room, id, request, |jobs, edit, agent| {
        let (revision, receipt, diff) = jobs.meeting_diff(room, id, edit, agent)?;
        edit.review = Some(revision);
        Ok(EditReview {
            meeting: id.to_owned(),
            edit: edit.clone(),
            receipt,
            diff,
        })
    })?;
    Ok(shown)
}

/// Apply the person's decision to the diff they saw. As with [`Jobs::hand_off_approval_by`],
/// the app supplies the path to the roomia executable for an approval.
pub fn answer(
    room: &Room,
    id: &str,
    actor: Actor,
    shown: &EditReview,
    approve: bool,
    program: Option<&Path>,
) -> Result<Meeting> {
    ensure!(actor == Actor::Person, "only the person answers changes");
    ensure!(shown.meeting == id, "this diff belongs to another meeting");
    let decision = super::answer(approve);
    let mut rejected = false;
    let result = with_edit(room, id, &shown.edit.id, |jobs, edit, agent| {
        let revision = edit.review.as_mut().context("missing edit review")?;
        ensure!(
            revision.approval == Approval::Pending || revision.approval == decision,
            "the edit already has another answer"
        );
        // Compare the entire original claim and review, allowing only an identical retry.
        let previous = std::mem::replace(&mut revision.approval, Approval::Pending);
        ensure!(
            *edit == shown.edit,
            "{}",
            t(
                "meeting.edit_stale",
                "The guest edit or its revision changed. Read the diff again."
            )
        );
        if let Some(saved) = jobs.meeting_verdict(edit, agent)? {
            ensure!(saved == decision, "the job already has another answer");
        } else {
            ensure!(
                previous == Approval::Pending,
                "the job has reopened for review"
            );
            jobs.answer_meeting_edit(room, edit, agent, &shown.receipt, approve, program)?;
            rejected = !approve;
        }
        edit.review
            .as_mut()
            .context("missing edit review")?
            .approval = decision;
        Ok(())
    });
    if rejected && let Some(job) = &shown.edit.job {
        crate::workspace::build_cache::release(room, job);
    }
    Ok(result?.0)
}

/// After an interruption between the job save and the meeting save, copy the existing
/// person-only verdict back to the meeting. This never issues a review decision.
pub fn recover(room: &Room, id: &str, request: &str) -> Result<Meeting> {
    let (meeting, ()) = with_edit(room, id, request, |jobs, edit, agent| {
        let saved = jobs
            .meeting_verdict(edit, agent)?
            .unwrap_or(Approval::Pending);
        let revision = edit.review.as_mut().context("missing edit review")?;
        ensure!(
            revision.approval == Approval::Pending || revision.approval == saved,
            "the meeting and job answers disagree"
        );
        revision.approval = saved;
        Ok(())
    })?;
    Ok(meeting)
}

// Same lock order as start_meeting_edit. Validate the saved link before touching the job.
// Only the job verdict authorizes a merge, so a failed meeting write is safe to retry.
fn with_edit<T>(
    room: &Room,
    id: &str,
    request: &str,
    change: impl FnOnce(&Jobs, &mut EditRequest, &str) -> Result<T>,
) -> Result<(Meeting, T)> {
    let jobs = Jobs::new(room);
    jobs.locked(|| {
        Meeting::update(room.path(), id, Utc::now(), |meeting| {
            let mut matching = meeting
                .edits
                .iter()
                .enumerate()
                .filter(|(_, edit)| edit.id == request);
            let (index, edit) = matching.next().context("missing edit request")?;
            let job = edit.job.as_deref().context("the edit has no job")?;
            ensure!(
                matching.next().is_none()
                    && meeting
                        .edits
                        .iter()
                        .filter(|e| e.job.as_deref() == Some(job))
                        .count()
                        == 1,
                "ambiguous edit request or job"
            );
            if let Some(revision) = &edit.review {
                ensure!(
                    revision.origin == edit.origin(id)?,
                    "the review belongs to another guest edit"
                );
            }
            let n = edit.turn;
            let mut turns = meeting.turns.iter_mut().filter(|turn| turn.n == n);
            let turn = turns.next().context("missing guest turn")?;
            ensure!(
                turns.next().is_none() && turn.speaker == Speaker::Guest(edit.seat),
                "the edit does not belong to this turn"
            );
            // An older turn may have brought its own changes. A separate request cannot
            // answer those by taking over that turn's pending decision.
            ensure!(
                turn.changes.is_none()
                    || turn.job == edit.job
                    || meeting
                        .edits
                        .iter()
                        .any(|other| other.turn == n && other.review.is_some()),
                "this turn already has changes from another job"
            );
            let guest = meeting
                .setup
                .guests
                .iter()
                .find(|g| g.seat == edit.seat && g.can_edit)
                .context("the guest cannot edit")?;
            let result = change(&jobs, &mut meeting.edits[index], &guest.runs_on.account)?;

            // Several requests can come from one discussion turn. Preserve its conversation job.
            turn.changes = Some(Approval::Pending);
            let mut approved = true;
            for edit in meeting
                .edits
                .iter()
                .filter(|e| e.turn == n && e.job.is_some())
            {
                match edit
                    .review
                    .as_ref()
                    .map_or(Approval::Pending, |review| review.approval)
                {
                    Approval::Pending => return Ok(result),
                    Approval::Rejected => approved = false,
                    Approval::Approved => {}
                }
            }
            meeting.answer_changes(Actor::Person, n, approved)?;
            Ok(result)
        })
    })
}

/// An edit to ask for with [`Meeting::request_edit`].
#[derive(Clone, Debug)]
pub struct NewEdit {
    pub seat: u8,
    pub turn: u32,
    /// The files to edit; a trailing `/` marks a folder.
    pub files: Vec<String>,
    pub task: String,
}

/// Refuse files outside the workspace, reached through a symlink, or in the room or Git folder.
fn check_files(room: &Room, access: &JobAccess) -> Result<()> {
    let workspace = roomia_platform::fs::canonicalize(room.workspace())?;
    let room_dir = roomia_platform::fs::canonicalize(room.path())?;
    for file in access.edit.iter().chain(&access.shared) {
        ensure!(
            file != ".",
            "an edit request names its files, not the whole workspace"
        );
        let mut path = workspace.clone();
        for part in Path::new(file).components() {
            let Component::Normal(part) = part else {
                bail!("{file} is outside the workspace");
            };
            ensure!(
                !part.eq_ignore_ascii_case(".git"),
                "{file} is in a Git folder"
            );
            path.push(part);
            match path.symlink_metadata() {
                Ok(meta) => ensure!(
                    !meta.file_type().is_symlink(),
                    "{file} goes through the symlink {}",
                    path.display()
                ),
                // A file the guest will create.
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error).with_context(|| format!("checking {file}")),
            }
        }
        ensure!(
            room_dir == workspace || !path.starts_with(&room_dir),
            "{file} is in the room folder"
        );
    }
    Ok(())
}

impl Meeting {
    /// Every edit request of this meeting, in the order they were made.
    pub fn edit_requests(&self) -> &[EditRequest] {
        &self.edits
    }

    /// The guest in `seat`, if it may edit and `turn` is its own.
    fn editor(&self, seat: u8, turn: u32) -> Result<&Guest> {
        self.expect(&[Status::Running], "edit files")?;
        let guest = self
            .setup
            .guests
            .iter()
            .find(|guest| guest.seat == seat)
            .with_context(|| format!("no guest {seat}"))?;
        ensure!(guest.can_edit, "guest {seat} is not allowed to edit files");
        ensure!(
            self.turns
                .iter()
                .any(|entry| entry.n == turn && entry.speaker == Speaker::Guest(seat)),
            "turn {turn} is not a turn of guest {seat}"
        );
        Ok(guest)
    }

    /// Record a guest's request to edit files. This starts no job. A retry with the same `id`
    /// and content adds nothing. Call it inside [`Meeting::update`].
    pub fn request_edit(
        &mut self,
        room: &Room,
        id: &str,
        edit: NewEdit,
        now: DateTime<Utc>,
    ) -> Result<()> {
        ensure!(!id.trim().is_empty(), "missing edit request ID");
        self.editor(edit.seat, edit.turn)?;
        let task = edit.task.trim();
        ensure!(!task.is_empty(), "an edit request needs a task");
        ensure!(!task.contains('\0'), "the task has a NUL character");
        let access = JobAccess::declare(&room.workspace(), edit.files, Vec::new(), Vec::new())?
            .context("an edit request needs the files to edit")?;
        check_files(room, &access)?;
        if let Some(known) = self.edits.iter().find(|known| known.id == id) {
            ensure!(
                (known.seat, known.turn, known.task.as_str(), &known.access)
                    == (edit.seat, edit.turn, task, &access),
                "conflicting edit request ID {id:?}"
            );
            return Ok(());
        }
        ensure!(!self.time_is_up(now), "the time limit is spent");
        self.edits.push(EditRequest {
            id: id.to_owned(),
            seat: edit.seat,
            turn: edit.turn,
            at: now,
            task: task.to_owned(),
            access,
            job: None,
            review: None,
        });
        Ok(())
    }

    /// Request `id` and its guest, if a job may start for it now. Everything is checked again:
    /// the meeting and the workspace may have changed since the request.
    pub(crate) fn ready_edit(&self, room: &Room, id: &str) -> Result<(&EditRequest, &Guest)> {
        let edit = self
            .edits
            .iter()
            .find(|edit| edit.id == id)
            .with_context(|| format!("no edit request {id:?}"))?;
        if let Some(job) = &edit.job {
            bail!("edit request {id:?} already has job {job}");
        }
        let guest = self.editor(edit.seat, edit.turn)?;
        check_files(room, &edit.access)?;
        Ok((edit, guest))
    }

    /// Give request `id` its only job, before that job's runner starts.
    pub(crate) fn claim_edit(&mut self, room: &Room, id: &str, job: &str) -> Result<()> {
        self.ready_edit(room, id)?;
        for edit in self.edits.iter_mut().filter(|edit| edit.id == id) {
            edit.job = Some(job.to_owned());
        }
        Ok(())
    }

    /// Take back [`Meeting::claim_edit`] for a job that did not start.
    pub(crate) fn release_edit(&mut self, id: &str, job: &str) {
        for edit in &mut self.edits {
            if edit.id == id && edit.job.as_deref() == Some(job) {
                edit.job = None;
                edit.review = None;
            }
        }
    }
}

impl Guest {
    /// A request for a worktree can fall back to the shared checkout. For an editor,
    /// require the launch directory to match the verified worktree of this very job.
    pub fn check_checkout(&self, room: &Room, job: &str, checkout: &Path) -> Result<()> {
        if !self.can_edit {
            return Ok(());
        }
        require_own_checkout(room, job, &format!("guest {}", self.seat), checkout)
    }
}

/// Refuse a guest's edit unless `checkout` is the verified worktree of `job`. `who` names the
/// guest in the refusal.
pub(crate) fn require_own_checkout(
    room: &Room,
    job: &str,
    who: &str,
    checkout: &Path,
) -> Result<()> {
    let required = || format!("{who} needs an isolated checkout for job {job} to edit files");
    let own = Worktree::load(room, job).with_context(required)?;
    ensure!(
        checkout == own.path,
        "{}: refusing to run in {}",
        required(),
        checkout.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meeting::{Actor, NewTurn, Seat, Setup, TurnKind};

    /// A room in `dir/work/.roomia` and a running meeting with one turn of each guest: guest 1
    /// may edit, guest 2 may not.
    fn meeting(dir: &Path) -> Result<(Room, Meeting)> {
        let work = dir.join("work");
        std::fs::create_dir_all(work.join("src"))?;
        let room = Room::init_with_workspace(work.join(".roomia"), Some(&work))?;
        let now = Utc::now();
        let mut meeting = Meeting::draft("m".into(), "Atlas", "Lock order", now);
        meeting.set_leader(editor().runs_on)?;
        meeting.set_setup(Setup {
            guests: vec![
                editor(),
                Guest {
                    seat: 2,
                    can_edit: false,
                    ..editor()
                },
            ],
            ..Setup::default()
        })?;
        meeting.start(Actor::Person, now)?;
        for seat in [1, 2] {
            let turn = NewTurn {
                speaker: Speaker::Guest(seat),
                kind: TurnKind::Message,
                text: "I can fix it.".into(),
                job: None,
                edited: false,
            };
            assert_eq!(meeting.add_turn(turn, now)?, u32::from(seat));
        }
        Ok((room, meeting))
    }

    fn edit(seat: u8, turn: u32, file: &str) -> NewEdit {
        NewEdit {
            seat,
            turn,
            files: vec![file.into()],
            task: "Fix the typo.".into(),
        }
    }

    fn refusal(room: &Room, meeting: &mut Meeting, edit: NewEdit) -> String {
        let error = meeting
            .request_edit(room, "e", edit, Utc::now())
            .unwrap_err();
        assert!(meeting.edit_requests().is_empty());
        error.to_string()
    }

    #[test]
    fn editing_is_off_unless_the_guest_was_allowed() -> Result<()> {
        let mut saved = serde_json::to_value(editor())?;
        saved.as_object_mut().unwrap().remove("can_edit");
        assert!(!serde_json::from_value::<Guest>(saved)?.can_edit);

        let dir = tempfile::tempdir()?;
        let (room, mut meeting) = meeting(dir.path())?;
        let error = refusal(&room, &mut meeting, edit(2, 2, "src/a.rs"));
        assert!(error.contains("not allowed to edit"), "{error}");
        Ok(())
    }

    #[test]
    fn a_seat_asks_only_for_itself() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (room, mut meeting) = meeting(dir.path())?;
        let error = refusal(&room, &mut meeting, edit(3, 1, "src/a.rs"));
        assert!(error.contains("no guest 3"), "{error}");
        for turn in [2, 9] {
            let error = refusal(&room, &mut meeting, edit(1, turn, "src/a.rs"));
            assert!(error.contains("not a turn of guest 1"), "{error}");
        }
        meeting.conclude(true, Utc::now())?;
        refusal(&room, &mut meeting, edit(1, 1, "src/a.rs"));
        Ok(())
    }

    #[test]
    fn files_stay_in_the_workspace_and_out_of_the_room() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (room, mut meeting) = meeting(dir.path())?;
        let outside = dir.path().join("other.rs");
        for file in [
            "../other.rs",
            "src/../../other.rs",
            outside.to_str().unwrap(),
            ".",
            "src/..",
            "",
            ".roomia/board.md",
            "src/../.roomia/",
            ".git/config",
        ] {
            refusal(&room, &mut meeting, edit(1, 1, file));
        }
        let mut none = edit(1, 1, "src/a.rs");
        none.files.clear();
        refusal(&room, &mut meeting, none);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_is_refused_also_when_it_appears_after_the_request() -> Result<()> {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir()?;
        let (room, mut meeting) = meeting(dir.path())?;
        let work = dir.path().join("work");
        std::fs::create_dir(dir.path().join("other"))?;
        symlink(dir.path().join("other"), work.join("link"))?;
        symlink(dir.path().join("missing"), work.join("dangling"))?;
        for file in ["link", "link/", "link/a.rs", "dangling"] {
            let error = refusal(&room, &mut meeting, edit(1, 1, file));
            assert!(error.contains("symlink"), "{file}: {error}");
        }

        meeting.request_edit(&room, "e", edit(1, 1, "src/a.rs"), Utc::now())?;
        meeting.ready_edit(&room, "e")?;
        std::fs::remove_dir(work.join("src"))?;
        symlink(dir.path().join("other"), work.join("src"))?;
        assert!(meeting.claim_edit(&room, "e", "abcde").is_err());
        assert_eq!(meeting.edit_requests()[0].job, None);
        Ok(())
    }

    #[test]
    fn a_request_is_recorded_once_and_gets_one_job() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (room, mut meeting) = meeting(dir.path())?;
        let now = Utc::now();
        meeting.request_edit(&room, "e", edit(1, 1, "src/./a.rs"), now)?;
        meeting.request_edit(&room, "e", edit(1, 1, "src/a.rs"), now)?;
        assert!(
            meeting
                .request_edit(&room, "e", edit(1, 1, "src/b.rs"), now)
                .is_err()
        );
        let [request] = meeting.edit_requests() else {
            panic!("one request expected");
        };
        assert_eq!((request.seat, request.turn), (1, 1));
        assert_eq!(request.access.edit, ["src/a.rs"]);
        assert_eq!(request.job, None);

        meeting.claim_edit(&room, "e", "abcde")?;
        assert!(meeting.claim_edit(&room, "e", "fghij").is_err());
        meeting.release_edit("e", "fghij");
        assert_eq!(meeting.edit_requests()[0].job.as_deref(), Some("abcde"));
        meeting.release_edit("e", "abcde");
        meeting.claim_edit(&room, "e", "fghij")?;

        // The link survives a save and a load.
        let path = Meeting::path(room.path(), "m")?;
        std::fs::create_dir_all(path.parent().unwrap())?;
        std::fs::write(&path, serde_json::to_vec(&meeting)?)?;
        let loaded = Meeting::load(room.path(), "m")?;
        assert_eq!(loaded.edit_requests(), meeting.edit_requests());
        assert!(loaded.damage().is_empty());
        Ok(())
    }

    fn editor() -> Guest {
        Guest {
            seat: 1,
            runs_on: Seat {
                account: "codex".into(),
                model: None,
                effort: None,
            },
            role: "Editor".into(),
            instructions: "Fix the typo.".into(),
            can_edit: true,
        }
    }

    #[test]
    fn missing_worktree_refuses_only_editors() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let mut guest = editor();
        let error = guest
            .check_checkout(&room, "abcde", &room.workspace())
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("guest 1 needs an isolated checkout")
        );
        guest.can_edit = false;
        guest.check_checkout(&room, "abcde", &room.workspace())
    }

    #[test]
    fn editor_cannot_use_shared_or_another_jobs_checkout() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let project = dir.path();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["commit", "--allow-empty", "-qm", "base"],
        ] {
            assert!(
                crate::test_git(project)
                    .args([
                        "-c",
                        "user.name=Guest",
                        "-c",
                        "user.email=guest@example.org"
                    ])
                    .args(args)
                    .status()?
                    .success()
            );
        }
        let room = Room::init(project)?;
        let own = Worktree::create(&room, "abcde")?;
        let other = Worktree::create(&room, "fghij")?;
        let guest = editor();
        guest.check_checkout(&room, "abcde", &own.path)?;
        for checkout in [project, other.path.as_path()] {
            let error = guest.check_checkout(&room, "abcde", checkout).unwrap_err();
            assert!(error.to_string().contains("refusing to run"));
        }
        assert_eq!(other.cleanup(), None);
        assert_eq!(own.cleanup(), None);
        Ok(())
    }
}
