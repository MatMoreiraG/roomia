use std::fs;

use anyhow::Result;
use chrono::{DateTime, TimeDelta, Utc};

use super::*;

fn now() -> DateTime<Utc> {
    DateTime::from_timestamp(1_800_000_000, 0).unwrap()
}

fn seat(account: &str) -> Seat {
    Seat {
        account: account.to_owned(),
        model: None,
        effort: Some(Effort::High),
    }
}

fn guest(number: u8, can_edit: bool) -> Guest {
    Guest {
        seat: number,
        runs_on: seat("codex"),
        role: "Critic".to_owned(),
        instructions: "Find a failure mode.".to_owned(),
        can_edit,
    }
}

fn says(speaker: Speaker) -> NewTurn {
    NewTurn {
        speaker,
        kind: TurnKind::Message,
        text: "Ship the terminal first.".to_owned(),
        job: None,
        edited: false,
    }
}

fn running(limits: Limits) -> Result<Meeting> {
    let mut meeting = Meeting::draft("m".to_owned(), "Atlas", "What ships first?", now());
    meeting.set_leader(seat("claude"))?;
    meeting.set_setup(Setup {
        guests: vec![guest(1, true), guest(2, false)],
        limits,
        ..Setup::default()
    })?;
    meeting.start(Actor::Person, now())?;
    Ok(meeting)
}

#[test]
fn the_leader_proposes_and_only_the_person_starts() -> Result<()> {
    let mut meeting = Meeting::draft("m".to_owned(), "", "Topic", now());
    meeting.set_leader(seat("claude"))?;
    assert!(meeting.start(Actor::Person, now()).is_err());
    assert!(meeting.propose(vec![guest(1, false); 2]).is_err());
    meeting.propose(vec![guest(1, false)])?;
    assert_eq!(meeting.status(), Status::Proposed);
    assert!(meeting.start(Actor::Leader, now()).is_err());
    assert!(meeting.add_turn(says(Speaker::Leader), now()).is_err());
    meeting.start(Actor::Person, now())?;
    assert_eq!((meeting.status(), meeting.round()), (Status::Running, 1));
    assert!(meeting.propose(vec![guest(1, false)]).is_err());
    assert!(meeting.archive().is_err());
    Ok(())
}

#[test]
fn the_leader_concludes_but_only_the_person_approves_the_plan() -> Result<()> {
    let mut meeting = running(Limits::default())?;
    let version = meeting.propose_plan("Ship a preview.", Vec::new())?;
    assert!(
        meeting
            .answer_plan(Actor::Person, version, true, now())
            .is_err()
    );
    meeting.conclude(false, now())?;
    assert!(
        meeting
            .answer_plan(Actor::Leader, version, true, now())
            .is_err()
    );
    let newer = meeting.propose_plan("Ship later.", Vec::new())?;
    assert!(
        meeting
            .answer_plan(Actor::Person, version, true, now())
            .is_err()
    );
    meeting.answer_plan(Actor::Person, newer, true, now())?;
    assert!(meeting.propose_plan("Other.", Vec::new()).is_err());
    meeting.archive()?;
    assert_eq!(meeting.status(), Status::Archived);
    Ok(())
}

#[test]
fn an_incomplete_meeting_resumes_without_its_old_plan() -> Result<()> {
    let mut meeting = running(Limits::default())?;
    let old = meeting.propose_plan("Early.", Vec::new())?;
    meeting.conclude(true, now())?;
    assert!(
        meeting
            .answer_plan(Actor::Person, old, true, now())
            .is_err()
    );
    meeting.resume(Actor::Person, Limits::default(), now())?;
    assert!(meeting.plan().is_none());
    assert!(meeting.propose_plan("Late.", Vec::new())? > old);
    Ok(())
}

#[test]
fn guest_edits_wait_for_the_person() -> Result<()> {
    let mut meeting = running(Limits::default())?;
    let mut turn = says(Speaker::Guest(2));
    turn.edited = true;
    turn.job = Some("abcde".to_owned());
    assert!(meeting.add_turn(turn.clone(), now()).is_err());
    turn.speaker = Speaker::Guest(1);
    let n = meeting.add_turn(turn, now())?;
    assert_eq!(meeting.pending_changes().count(), 1);
    assert!(meeting.answer_changes(Actor::Leader, n, true).is_err());
    meeting.answer_changes(Actor::Person, n, true)?;
    assert!(meeting.answer_changes(Actor::Person, n, false).is_err());
    assert_eq!(meeting.pending_changes().count(), 0);
    Ok(())
}

#[test]
fn limits_stop_rounds_and_guest_turns() -> Result<()> {
    let mut meeting = running(Limits {
        rounds: Some(2),
        minutes: Some(10),
    })?;
    meeting.next_round(now())?;
    assert!(meeting.next_round(now()).is_err());
    let late = now() + TimeDelta::minutes(10);
    assert!(meeting.add_turn(says(Speaker::Guest(1)), late).is_err());
    meeting.add_turn(says(Speaker::Leader), late)?;
    meeting.conclude(true, late)?;
    // Time spent concluded does not count.
    assert_eq!(meeting.seconds_run(late + TimeDelta::hours(1)), 600);
    Ok(())
}

#[test]
fn a_saved_meeting_loads_and_a_refused_change_writes_nothing() -> Result<()> {
    let room = tempfile::tempdir()?;
    let room = room.path();
    let first = Meeting::create(room, "Atlas", "Topic", now())?;
    let second = Meeting::create(room, "Cedar", "Topic", now())?;
    assert_ne!(first.id(), second.id());
    assert_eq!(Meeting::load(room, first.id())?, first);
    let before = fs::read(Meeting::path(room, first.id())?)?;
    let refused = Meeting::update(room, first.id(), now(), |meeting| {
        meeting.set_subject("Changed", "Changed")?;
        meeting.start(Actor::Person, now())
    });
    assert!(refused.is_err());
    assert_eq!(fs::read(Meeting::path(room, first.id())?)?, before);
    assert_eq!(Meeting::list(room)?.meetings.len(), 2);
    assert!(Meeting::path(room, "../x").is_err());
    Ok(())
}

#[test]
fn a_damaged_file_keeps_what_it_can_and_a_copy_of_the_rest() -> Result<()> {
    let room = tempfile::tempdir()?;
    let room = room.path();
    let id = Meeting::create(room, "Atlas", "Topic", now())?
        .id()
        .to_owned();
    let path = Meeting::path(room, &id)?;
    let mut value: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
    value["status"] = "sleeping".into();
    value["round"] = 1.into();
    value["turns"] = serde_json::json!([
        {"n": 1, "round": 1, "speaker": "leader", "text": "Kept", "at": now()},
        {"n": 2, "speaker": 7},
    ]);
    value["plan"] = serde_json::json!({"version": 1, "approval": "yes"});
    fs::write(&path, serde_json::to_vec(&value)?)?;

    let loaded = Meeting::load(room, &id)?;
    assert_eq!(
        (loaded.title(), loaded.status()),
        ("Atlas", Status::Concluded)
    );
    assert_eq!(loaded.turns().len(), 1);
    assert!(loaded.plan().is_none() && loaded.incomplete());
    assert_eq!(loaded.damage().len(), 3);

    Meeting::update(room, &id, now(), |meeting| meeting.set_minutes("Notes"))?;
    let listing = Meeting::list(room)?;
    assert_eq!(listing.meetings.len(), 1);
    assert!(listing.meetings[0].damage().is_empty());
    assert_eq!(fs::read_dir(path.parent().unwrap())?.count(), 2);

    fs::write(&path, b"{\"id\": \"trunc")?;
    let listing = Meeting::list(room)?;
    assert!(listing.meetings.is_empty());
    assert_eq!(listing.unreadable, std::slice::from_ref(&path));
    assert!(Meeting::update(room, &id, now(), |_| Ok(())).is_err());
    assert_eq!(fs::read(&path)?, b"{\"id\": \"trunc");
    Ok(())
}
