//! Asks the running leader for the guests of a draft and stores its answer on that draft.
//!
//! The request goes through [`leader_input`] under the id `proposal.MEETING.N`. An answer is
//! accepted only from the session that was asked, for the newest request of the meeting, and
//! while the draft still gives the text the leader read. The answer only fills the draft
//! ([`Meeting::suggest`]); the person starts the meeting.

use std::{
    env,
    io::{self, Read},
    path::Path,
};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use roomia_core::{
    adapter::Effort,
    instances::Instance,
    leader_input::{self, MAX_TEXT_BYTES, Request, State, Store, Submitted, Target},
    leaders::{self, Liveness},
    meeting::{MAX_GUESTS, Meeting, Status, proposal::Proposal, validate::Participant},
    pin,
    quota::Budgets,
    registry::RoomPaths,
    roles::Policy,
    room::Room,
    route::Settings as Routing,
    settings::{ModelPermission, SettingsFile},
    view::Mode,
    wake::{LEADER_RECIPIENT, Registry, bound_session_id},
};
use serde_json::{Value, json};

use crate::{calls::refuse_model_above_plan, choices::Choices, shell_quote};

/// The JSON shown to the leader.
const EXAMPLE: &str = r#"{"guests": [{"account": "codex", "model": null, "effort": "high", "role": "Critic", "instructions": "Find a failure mode.", "can_edit": false}]}"#;

pub(super) fn request_command(room: &Room, meeting: &str) -> Result<String> {
    let live = live_leader(room)?;
    let request = request(
        room.path(),
        meeting,
        &live,
        Utc::now(),
        leader_input::codex::deliver,
    )?;
    let id = &request.id;
    Ok(match &request.state {
        State::Acknowledged => format!("{id}: the leader has the request."),
        State::Sending => format!("{id}: the request is being sent."),
        State::Ambiguous { reason } => {
            format!("{id}: the leader may have the request ({reason}); it is not sent again.")
        }
        State::Queued if live.program != "codex" => format!(
            "{id}: stored but NOT sent. Only the Roomia app that runs this {} leader can deliver it.",
            live.program
        ),
        State::Queued => bail!("{id}: the request was not sent"),
        State::Unavailable { reason } => bail!("{id}: the request was not sent: {reason}"),
    })
}

pub(super) fn return_command(room: &Room, meeting: &str, request: &str) -> Result<String> {
    let from = calling_leader(room)?;
    let stored = record_proposal(room, meeting, request, &from, &read_answer()?)?;
    Ok(format!(
        "Stored {} suggested guest(s) on meeting {meeting}. The person reviews them and starts it.",
        stored.setup().guests.len()
    ))
}

/// Records `reply`, the guests the leader session `from` suggests for request `request`.
pub(super) fn record_proposal(
    room: &Room,
    meeting: &str,
    request: &str,
    from: &Target,
    reply: &str,
) -> Result<Meeting> {
    store_reply(room.path(), meeting, request, from, Utc::now(), || {
        read_proposal(room, reply)
    })
}

/// The leader's answer to a request, from stdin.
pub(super) fn read_answer() -> Result<String> {
    let mut answer = String::new();
    io::stdin()
        .take(MAX_TEXT_BYTES as u64 + 1)
        .read_to_string(&mut answer)
        .context("reading the answer from stdin")?;
    ensure!(answer.len() <= MAX_TEXT_BYTES, "the answer is too long");
    Ok(answer)
}

fn id_prefix(meeting: &str) -> String {
    // A meeting id has no dot, so no prefix is the start of another meeting's.
    format!("proposal.{meeting}.")
}

/// What the leader reads. It holds everything of the draft that a proposal depends on, so the
/// same text later means the same draft.
fn request_text(room: &Path, meeting: &Meeting, id: &str) -> String {
    let draft = json!({
        "title": meeting.title(),
        "topic": meeting.topic(),
        "setup": meeting.setup(),
    });
    format!(
        "The person asks you to choose the guests of a draft meeting. Only suggest them: the \
         person reviews your answer and starts the meeting.\n\n\
         Draft: {draft}\n\n\
         Choose 1 to {MAX_GUESTS} guests among this room's accounts. Each needs an account, a \
         short role and instructions. Leave out model or effort for the account's default, and \
         can_edit unless the guest must change files.\n\n\
         Answer with this command, with your guests in place of the example:\n\n\
         roomia --room {} {} return-proposal {} {id} <<'JSON'\n{EXAMPLE}\nJSON",
        shell_quote(&room.display().to_string()),
        super::NAME,
        meeting.id(),
    )
}

/// The newest request whose id starts with `prefix`.
pub(super) fn newest(store: &Store, prefix: &str) -> Result<Option<Request>> {
    Ok(store
        .requests()?
        .into_iter()
        .rfind(|request| request.id.starts_with(prefix)))
}

/// The newest request under `prefix`, while it is for the session `live` and still has the text
/// that `text` gives for its id. Otherwise stores a new one, `{prefix}N`, which replaces it.
pub(super) fn store_request(
    store: &Store,
    prefix: &str,
    live: &Target,
    text: impl Fn(&str) -> String,
    now: DateTime<Utc>,
) -> Result<Request> {
    store.expire(now)?;
    let mut number = 1;
    if let Some(last) = newest(store, prefix)? {
        if !last.dismissed && last.target.same_session(live) && last.text == text(&last.id) {
            return Ok(last);
        }
        let suffix = last.id.rsplit('.').next().unwrap_or_default();
        number += suffix.parse::<u64>().context("unreadable request id")?;
        if matches!(last.state, State::Queued | State::Unavailable { .. }) {
            store.dismiss(&last.id, now)?;
        }
    }
    let id = format!("{prefix}{number}");
    match store.submit(&id, live.clone(), &text(&id), now)? {
        Submitted::New(request) | Submitted::Duplicate(request) => Ok(request),
    }
}

/// Sends the request for `meeting` to the leader session `live`. Asking again for an unchanged
/// draft keeps the request. A draft or session that changed gets a new one, which replaces it.
/// `deliver` sends to a Codex leader; for another program the request stays stored.
fn request(
    room: &Path,
    meeting: &str,
    live: &Target,
    now: DateTime<Utc>,
    deliver: impl FnOnce(&Store, &str, &Target) -> Result<Request, leader_input::Error>,
) -> Result<Request> {
    let draft = Meeting::load(room, meeting)?;
    ensure!(
        draft.status() == Status::Draft,
        "the meeting is no longer a draft"
    );
    ensure!(
        draft.setup().leader_chooses,
        "this draft does not let the leader choose the guests"
    );
    ensure!(!draft.topic().is_empty(), "the meeting has no topic");

    let store = Store::new(room);
    let text = |id: &str| request_text(room, &draft, id);
    let stored = store_request(&store, &id_prefix(meeting), live, text, now)?;
    let waiting = matches!(stored.state, State::Queued | State::Unavailable { .. });
    if waiting && live.program == "codex" {
        return Ok(deliver(&store, &stored.id, live)?);
    }
    Ok(stored)
}

/// Refuses an answer to a request that `draft` no longer waits for.
fn check_current(store: &Store, room: &Path, draft: &Meeting, id: &str) -> Result<Request> {
    let request = newest(store, &id_prefix(draft.id()))?
        .filter(|newest| newest.id == id)
        .with_context(|| format!("{id} is not the current request of meeting {}", draft.id()))?;
    ensure!(!request.dismissed, "request {id} was withdrawn");
    ensure!(
        draft.status() == Status::Draft && request.text == request_text(room, draft, id),
        "the meeting changed after request {id}"
    );
    Ok(request)
}

/// Puts the answer of the session `from` to request `id` on the draft it was asked for. `read`
/// runs only for a current request, and the draft is checked again when its guests are saved.
fn store_reply(
    room: &Path,
    meeting: &str,
    id: &str,
    from: &Target,
    now: DateTime<Utc>,
    read: impl FnOnce() -> Result<Proposal>,
) -> Result<Meeting> {
    let store = Store::new(room);
    check_current(&store, room, &Meeting::load(room, meeting)?, id)?;
    // Refuses another session and a request that was never sent. An answer proves receipt.
    store.acknowledge(id, from, now)?;
    let proposal = read()?;
    let (meeting, ()) = Meeting::update(room, meeting, now, |draft| {
        check_current(&store, room, draft, id)?;
        draft.suggest(proposal)
    })?;
    Ok(meeting)
}

/// The registered leader session of the room, once a running leader is seen to have it.
pub(super) fn live_leader(room: &Room) -> Result<Target> {
    let registry = Registry::load(room.path())?;
    let registration = registry.active(LEADER_RECIPIENT).context(
        "no leader of this room can receive messages; start one in the Roomia app and send it a first message",
    )?;
    let session_id = registration
        .session_id
        .clone()
        .context("the leader's session is not known yet")?;
    let room_id = room.id().ok().flatten().map(|id| id.to_string());
    let running = leaders::running_for_located(
        &leaders::directory()?,
        room.path(),
        room_id.as_deref(),
        &RoomPaths::read(),
    );
    ensure!(
        running.iter().any(|found| {
            found.record.program == registration.program
                && bound_session_id(&found.record).as_deref() == Some(session_id.as_str())
        }),
        "the registered leader session is not running"
    );
    Ok(Target {
        program: registration.program.clone(),
        session_id,
        generation: registration.generation,
    })
}

/// The leader session this command runs in.
pub(super) fn calling_leader(room: &Room) -> Result<Target> {
    ensure!(
        env::var_os("ROOMIA_JOB").is_none(),
        "only the leader answers a request"
    );
    let run = env::var(leaders::RUN_VAR)
        .ok()
        .filter(|run| !run.trim().is_empty())
        .context("run this inside the leader session that was asked")?;
    let room_id = room.id().ok().flatten().map(|id| id.to_string());
    let record = leaders::find_run_located(
        &leaders::directory()?,
        room.path(),
        room_id.as_deref(),
        &run,
        &RoomPaths::read(),
    )
    .filter(|found| found.liveness != Liveness::Gone)
    .context("this leader session is not running in this room")?
    .record;
    Ok(Target {
        session_id: bound_session_id(&record).context("this leader's session id is not known")?,
        program: record.program,
        // Unused: an answer is matched by its session.
        generation: 0,
    })
}

fn read_proposal(room: &Room, reply: &str) -> Result<Proposal> {
    let routing = Routing::load(room.path())?;
    let file = SettingsFile::load_default()?;
    let participants: Vec<Participant> = seats(reply)
        .into_iter()
        .filter_map(|(account, model)| participant(room, &routing, &file, &account, model))
        .collect();
    Proposal::parse(reply, &participants, &routing, &Policy::load(room)?)
}

/// The accounts and models a reply names. [`Proposal::parse`] reports what is wrong with it.
fn seats(reply: &str) -> Vec<(String, Option<String>)> {
    let reply: Value = serde_json::from_str(reply).unwrap_or_default();
    let guests = reply["guests"].as_array().map_or(&[][..], Vec::as_slice);
    guests
        .iter()
        .take(MAX_GUESTS)
        .filter_map(|guest| {
            let model = guest["model"].as_str().map(str::to_owned);
            Some((guest["account"].as_str()?.to_owned(), model))
        })
        .collect()
}

/// The catalog entry of one account and model; `None` for an account the room cannot resolve.
pub(super) fn participant(
    room: &Room,
    routing: &Routing,
    file: &SettingsFile,
    account: &str,
    model: Option<String>,
) -> Option<Participant> {
    let instance = Instance::resolve(room, routing, account).ok()?;
    let settings = file.settings();
    let choices = Choices::load(&instance, routing);
    let runs = model
        .as_deref()
        .or_else(|| routing.default_model(account, settings));
    let check = || -> Result<()> {
        ensure!(instance.installed(room), "it is not installed");
        if let Some(reservation) = pin::reserved_elsewhere(room, account) {
            bail!(reservation.reason);
        }
        if let Some(runs) = runs {
            ensure!(
                settings.model_mark(instance.account_name(), runs) != ModelPermission::Blocked,
                "model {runs} is blocked in the settings"
            );
        }
        refuse_model_above_plan(Some(file), &instance, runs)?;
        choices.model_warning(account, runs, false)?;
        let quota = instance
            .quota_for_call(
                room.path(),
                routing,
                &Budgets::load(Some(room.path())),
                Mode::ReadOnly,
                runs,
            )
            .for_model(runs);
        quota.check_limited()?;
        quota.check_reported_caps(Default::default(), Utc::now())
    };
    let unavailable = check().err().map(|error| format!("{error:#}"));
    let efforts = choices
        .efforts(runs, Effort::Max)
        .into_iter()
        .filter(|effort| {
            settings.effort_mark(instance.account_name(), effort.name()) != ModelPermission::Blocked
        })
        .collect();
    Some(Participant {
        account: account.to_owned(),
        adapter: instance.adapter(),
        unavailable,
        efforts,
        model,
    })
}

#[cfg(test)]
mod tests {
    use roomia_core::{instances::Agent, meeting::Setup};

    use super::*;

    fn leader(program: &str, session: &str) -> Target {
        Target {
            program: program.into(),
            session_id: session.into(),
            generation: 1,
        }
    }

    fn draft(room: &Path, topic: &str) -> Result<String> {
        let meeting = Meeting::create(room, "Atlas", topic, Utc::now())?;
        let setup = Setup {
            leader_chooses: true,
            ..Setup::default()
        };
        Meeting::update(room, meeting.id(), Utc::now(), |draft| {
            draft.set_setup(setup)
        })?;
        Ok(meeting.id().to_owned())
    }

    fn proposal() -> Result<Proposal> {
        let participant = Participant {
            account: "codex".into(),
            model: None,
            adapter: Agent::Codex,
            unavailable: None,
            efforts: vec![Effort::High],
        };
        let routing = Routing::parse_at("", Path::new("."))?;
        let (_dir, _state) = crate::temp_state();
        let home = tempfile::tempdir()?;
        let policy = Policy::load(&Room::init(home.path().join("room"))?)?;
        Proposal::parse(EXAMPLE, &[participant], &routing, &policy)
    }

    fn ask(room: &Path, meeting: &str, live: &Target) -> Result<Request> {
        request(room, meeting, live, Utc::now(), |store, id, live| {
            store.begin(id, live, Utc::now())?;
            store.finish(id, leader_input::Outcome::Acknowledged, Utc::now())
        })
    }

    fn answer(room: &Path, meeting: &str, id: &str, from: &Target) -> Result<Meeting> {
        store_reply(room, meeting, id, from, Utc::now(), proposal)
    }

    #[test]
    fn an_answer_fills_only_its_own_draft_and_starts_nothing() -> Result<()> {
        let room = tempfile::tempdir()?;
        let room = room.path();
        let live = leader("codex", "s");
        let (first, second) = (draft(room, "One?")?, draft(room, "Two?")?);
        let one = ask(room, &first, &live)?;
        let two = ask(room, &second, &live)?;
        assert!(one.text.contains(&one.id) && one.text.contains("One?"));

        assert!(answer(room, &second, &one.id, &live).is_err());
        assert!(answer(room, &first, &two.id, &live).is_err());
        assert!(answer(room, &first, "proposal.x.1", &live).is_err());

        let filled = answer(room, &first, &one.id, &live)?;
        assert_eq!(filled.status(), Status::Proposed);
        assert_eq!(filled.round(), 0);
        assert_eq!(filled.setup().guests.len(), 1);
        let other = Meeting::load(room, &second)?;
        assert_eq!(other.status(), Status::Draft);
        assert!(other.setup().guests.is_empty());
        // An answer counts once.
        assert!(answer(room, &first, &one.id, &live).is_err());
        Ok(())
    }

    #[test]
    fn a_changed_draft_or_session_makes_the_request_stale() -> Result<()> {
        let room = tempfile::tempdir()?;
        let room = room.path();
        let (old, new) = (leader("codex", "old"), leader("codex", "new"));
        let id = draft(room, "One?")?;
        let first = ask(room, &id, &old)?;
        assert_eq!(ask(room, &id, &old)?.id, first.id);
        assert!(answer(room, &id, &first.id, &new).is_err());

        Meeting::update(room, &id, Utc::now(), |draft| {
            draft.set_subject("Atlas", "Two?")
        })?;
        assert!(answer(room, &id, &first.id, &old).is_err());

        let second = ask(room, &id, &old)?;
        let third = ask(room, &id, &new)?;
        assert_ne!(first.id, second.id);
        assert_ne!(second.id, third.id);
        assert!(answer(room, &id, &second.id, &old).is_err());
        assert!(Meeting::load(room, &id)?.setup().guests.is_empty());
        answer(room, &id, &third.id, &new)?;
        Ok(())
    }

    #[test]
    fn a_draft_changed_while_the_answer_is_read_is_left_alone() -> Result<()> {
        let room = tempfile::tempdir()?;
        let room = room.path();
        let live = leader("codex", "s");
        let id = draft(room, "One?")?;
        let asked = ask(room, &id, &live)?;
        let late = store_reply(room, &id, &asked.id, &live, Utc::now(), || {
            Meeting::update(room, &id, Utc::now(), |draft| {
                draft.set_subject("Atlas", "Two?")
            })?;
            proposal()
        });
        assert!(late.is_err());
        assert_eq!(Meeting::load(room, &id)?.status(), Status::Draft);

        let asked = ask(room, &id, &live)?;
        let bad = store_reply(room, &id, &asked.id, &live, Utc::now(), || bail!("bad"));
        assert!(bad.is_err());
        // The leader may correct a refused answer under the same id.
        answer(room, &id, &asked.id, &live)?;
        Ok(())
    }

    #[test]
    fn a_leader_only_the_app_reaches_keeps_the_request_stored() -> Result<()> {
        let room = tempfile::tempdir()?;
        let room = room.path();
        let live = leader("claude", "s");
        let id = draft(room, "One?")?;
        let stored = ask(room, &id, &live)?;
        assert_eq!(stored.state, State::Queued);
        // Nobody can answer what was never sent.
        assert!(answer(room, &id, &stored.id, &live).is_err());

        Meeting::update(room, &id, Utc::now(), |draft| {
            draft.set_subject("Atlas", "Two?")
        })?;
        let next = ask(room, &id, &live)?;
        assert_ne!(next.id, stored.id);
        assert!(Store::new(room).requests()?[0].dismissed);
        Ok(())
    }

    #[test]
    fn only_a_draft_left_to_the_leader_is_asked_about() -> Result<()> {
        let room = tempfile::tempdir()?;
        let room = room.path();
        let live = leader("codex", "s");
        let id = draft(room, "One?")?;
        Meeting::update(room, &id, Utc::now(), |draft| {
            draft.set_setup(Setup::default())
        })?;
        assert!(ask(room, &id, &live).is_err());
        assert!(Store::new(room).requests()?.is_empty());
        Ok(())
    }

    #[test]
    fn seats_are_read_from_any_reply() {
        assert_eq!(seats(EXAMPLE), [("codex".to_owned(), None)]);
        for bad in ["", "no", "[]", r#"{"guests": 1}"#, r#"{"guests": [1]}"#] {
            assert!(seats(bad).is_empty(), "{bad}");
        }
    }
}
