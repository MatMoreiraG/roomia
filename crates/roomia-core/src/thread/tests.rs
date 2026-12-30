use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use super::*;

fn id() -> ThreadId {
    ThreadId::new("1wzcb").unwrap()
}

fn new(operation: &str, text: &str) -> NewTurn {
    NewTurn {
        operation: OperationId::new(operation).unwrap(),
        author: Author::Person,
        text: text.to_owned(),
        state: DeliveryState::Queued,
        strict: false,
        job: None,
    }
}

fn append(room: &Path, operation: &str, text: &str) -> Result<Appended> {
    Thread::append(
        room,
        &id(),
        new(operation, text),
        DateTime::<Utc>::UNIX_EPOCH,
    )
}

fn load(room: &Path) -> Thread {
    Thread::load(room, &id()).unwrap().unwrap()
}

fn file(room: &Path) -> PathBuf {
    room.join("threads/1wzcb/thread.json")
}

fn saved(room: &Path) -> Value {
    serde_json::from_slice(&fs::read(file(room)).unwrap()).unwrap()
}

#[test]
fn appends_in_order_and_reloads() -> Result<()> {
    let room = tempfile::tempdir()?;
    assert_eq!(Thread::load(room.path(), &id())?, None);
    let first = append(room.path(), "a", "one")?;
    let second = append(room.path(), "b", "two")?;
    assert_eq!(first.turn().id, TurnId(1));
    assert_eq!(second.turn().id, TurnId(2));
    assert_eq!(
        load(room.path()).turns,
        [first.turn().clone(), second.turn().clone()]
    );
    Ok(())
}

#[test]
fn a_repeated_operation_is_saved_once() -> Result<()> {
    let room = tempfile::tempdir()?;
    let first = append(room.path(), "a", "one")?;
    let before = fs::read(file(room.path()))?;
    let again = append(room.path(), "a", "one")?;
    assert_eq!(again, Appended::Duplicate(first.turn().clone()));
    assert!(append(room.path(), "a", "other").is_err());
    assert_eq!(fs::read(file(room.path()))?, before);
    Ok(())
}

#[test]
fn concurrent_writers_lose_and_duplicate_nothing() -> Result<()> {
    let room = tempfile::tempdir()?;
    std::thread::scope(|scope| {
        for writer in 0..4 {
            let room = room.path();
            scope.spawn(move || {
                for turn in 0..5 {
                    let own = format!("{writer}-{turn}");
                    append(room, &own, &own).unwrap();
                    append(room, &format!("shared-{turn}"), "shared").unwrap();
                }
            });
        }
    });
    let ids: Vec<u64> = load(room.path())
        .turns
        .iter()
        .map(|turn| turn.id.0)
        .collect();
    assert_eq!(ids, (1..=25).collect::<Vec<_>>());
    Ok(())
}

#[test]
fn unknown_fields_and_words_survive_an_append() -> Result<()> {
    let room = tempfile::tempdir()?;
    fs::create_dir_all(file(room.path()).parent().unwrap())?;
    let old = json!({
        "id": "1wzcb",
        "pinned": true,
        "turns": [{"id": 7, "operation": "a", "author": "guest", "state": "read", "mood": 1}],
    });
    fs::write(file(room.path()), serde_json::to_vec(&old)?)?;
    let thread = load(room.path());
    assert_eq!(thread.turns[0].author, Author::Other("guest".into()));
    assert_eq!(thread.turns[0].state, DeliveryState::Other("read".into()));
    assert_eq!(append(room.path(), "b", "two")?.turn().id, TurnId(8));
    let new = saved(room.path());
    assert_eq!(new["pinned"], true);
    assert_eq!(new["turns"][0]["author"], "guest");
    assert_eq!(new["turns"][0]["state"], "read");
    assert_eq!(new["turns"][0]["mood"], 1);
    Ok(())
}

#[test]
fn an_unreadable_turn_is_kept_and_never_saved_twice() -> Result<()> {
    let room = tempfile::tempdir()?;
    append(room.path(), "a", "one")?;
    append(room.path(), "b", "two")?;
    let mut value = saved(room.path());
    value["turns"][0]["author"] = json!(5);
    fs::write(file(room.path()), serde_json::to_vec(&value)?)?;

    let thread = load(room.path());
    assert_eq!((thread.turns.len(), thread.unreadable()), (1, 1));
    assert!(append(room.path(), "a", "one").is_err());
    assert_eq!(append(room.path(), "c", "three")?.turn().id, TurnId(3));
    assert_eq!(saved(room.path())["turns"][0], value["turns"][0]);

    value["turns"][0]["operation"] = json!(null);
    fs::write(file(room.path()), serde_json::to_vec(&value)?)?;
    assert!(append(room.path(), "d", "four").is_err());
    Ok(())
}

#[test]
fn an_unreadable_file_is_not_written_over() -> Result<()> {
    let room = tempfile::tempdir()?;
    append(room.path(), "a", "one")?;
    fs::write(file(room.path()), b"{")?;
    assert!(Thread::load(room.path(), &id()).is_err());
    assert!(append(room.path(), "b", "two").is_err());
    assert_eq!(fs::read(file(room.path()))?, b"{");
    Ok(())
}

#[test]
fn ids_are_checked() {
    for bad in ["", "..", "a/b", "A"] {
        assert!(ThreadId::new(bad).is_err(), "{bad:?}");
        assert!(serde_json::from_value::<ThreadId>(json!(bad)).is_err());
    }
    assert!(OperationId::new("").is_err());
    assert!(OperationId::new("a\n").is_err());
}
