//! The guests a leader suggests for a draft the person left to it.
//!
//! The leader answers with one JSON object and nothing else:
//!
//! ```json
//! {"guests": [{"account": "codex", "model": null, "effort": "high", "role": "Critic",
//!              "instructions": "Find a failure mode.", "can_edit": false}]}
//! ```
//!
//! `model`, `effort` and `can_edit` may be left out. Seats are numbered in the order given.
//! A suggestion starts nothing: the person can change it with [`Meeting::set_setup`], and only
//! their [`Meeting::start_checked`] opens the meeting.

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use super::{Guest, Meeting, Seat, Status, validate, validate::Participant};
use crate::{adapter::Effort, roles::Policy, route::Settings};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    guests: Vec<ReplyGuest>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplyGuest {
    account: String,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<Effort>,
    role: String,
    instructions: String,
    #[serde(default)]
    can_edit: bool,
}

/// Guests that passed the checks of Start when the leader's reply was read.
#[derive(Clone, Debug, PartialEq)]
pub struct Proposal {
    guests: Vec<Guest>,
}

impl Proposal {
    /// Read the leader's reply. One bad guest refuses the whole proposal.
    /// `participants` is the catalog of [`Meeting::check_start`].
    pub fn parse(
        reply: &str,
        participants: &[Participant],
        settings: &Settings,
        policy: &Policy,
    ) -> Result<Self> {
        let reply: Reply =
            serde_json::from_str(reply).context("the proposal is not the expected JSON")?;
        ensure!(!reply.guests.is_empty(), "propose at least one guest");
        let guests: Vec<Guest> = (1..=u8::MAX)
            .zip(reply.guests)
            .map(|(seat, guest)| Guest {
                seat,
                runs_on: Seat {
                    account: guest.account,
                    model: guest.model,
                    effort: guest.effort,
                },
                role: guest.role.trim().to_owned(),
                instructions: guest.instructions,
                can_edit: guest.can_edit,
            })
            .collect();
        validate::check_all(&guests, participants, settings, policy)?;
        Ok(Self { guests })
    }

    pub fn guests(&self) -> &[Guest] {
        &self.guests
    }
}

impl Meeting {
    /// Put the leader's guests on a draft left to the leader, for the person to check.
    /// Refused once the meeting is proposed, so a late reply cannot undo the person's changes.
    pub fn suggest(&mut self, proposal: Proposal) -> Result<()> {
        self.expect(&[Status::Draft], "suggest guests")?;
        ensure!(
            self.setup.leader_chooses,
            "the person did not ask the leader to choose the guests"
        );
        self.propose(proposal.guests)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use chrono::Utc;

    use super::*;
    use crate::{instances::Agent, meeting::Setup};

    const GUEST: &str = r#"{"account": "codex", "effort": "high", "role": "Critic",
        "instructions": "Find a failure mode."}"#;

    fn parse(reply: &str) -> Result<Proposal> {
        let participant = Participant {
            account: "codex".into(),
            model: None,
            adapter: Agent::Codex,
            unavailable: None,
            efforts: vec![Effort::High],
        };
        let settings = Settings::parse_at("", Path::new("."))?;
        let policy = Policy::from_table(Default::default(), true)?;
        Proposal::parse(reply, &[participant], &settings, &policy)
    }

    fn reply(guests: &[&str]) -> String {
        format!(r#"{{"guests": [{}]}}"#, guests.join(","))
    }

    fn draft(leader_chooses: bool) -> Result<Meeting> {
        let mut meeting = Meeting::draft("m".into(), "Atlas", "What ships first?", Utc::now());
        meeting.set_setup(Setup {
            leader_chooses,
            ..Setup::default()
        })?;
        Ok(meeting)
    }

    #[test]
    fn a_reply_fills_the_draft_without_starting_it() -> Result<()> {
        let mut meeting = draft(true)?;
        meeting.suggest(parse(&reply(&[GUEST, GUEST]))?)?;
        assert_eq!(meeting.status(), Status::Proposed);
        assert_eq!(meeting.round(), 0);
        let seats: Vec<u8> = meeting.setup().guests.iter().map(|g| g.seat).collect();
        assert_eq!(seats, [1, 2]);
        assert!(!meeting.setup().guests[0].can_edit);
        Ok(())
    }

    #[test]
    fn replies_that_are_not_exactly_right_are_refused() {
        let refused = [
            "Here are the guests.".to_owned(),
            format!("```json\n{}\n```", reply(&[GUEST])),
            reply(&[]),
            reply(&[GUEST; 4]),
            reply(&[GUEST, &GUEST.replace("codex", "nobody")]),
            reply(&[&GUEST.replace("high", "max")]),
            reply(&[&GUEST.replace("Critic", " ")]),
            reply(&[&GUEST.replace("Find a failure mode.", "")]),
            reply(&[&GUEST.replace(r#""role""#, r#""seat": 9, "role""#)]),
        ];
        for text in refused {
            assert!(parse(&text).is_err(), "{text}");
        }
    }

    #[test]
    fn the_person_keeps_control_of_the_setup() -> Result<()> {
        let proposal = parse(&reply(&[GUEST]))?;

        let mut chosen = draft(false)?;
        assert!(chosen.suggest(proposal.clone()).is_err());
        assert!(chosen.setup().guests.is_empty());

        let mut meeting = draft(true)?;
        meeting.suggest(proposal.clone())?;
        let mut setup = meeting.setup().clone();
        setup.guests[0].role = "Designer".into();
        meeting.set_setup(setup)?;
        assert!(meeting.suggest(proposal).is_err());
        assert_eq!(meeting.setup().guests[0].role, "Designer");
        Ok(())
    }
}
