//! The checks a meeting's guests pass at Start.
//!
//! A guest has no list of paths of its own: the paths it may edit are those of the role it
//! runs under, so a guest allowed to edit needs workspace scope from [`Guest::permissions`].

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use roomia_i18n::t;

use super::{Actor, Guest, Meeting, check_guests, permissions::Permissions};
use crate::{adapter::Effort, instances::Agent, roles::Policy, route::Settings};

/// What the caller's catalog says now about one account and model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Participant {
    pub account: String,
    /// Matches [`super::Seat::model`], `None` included.
    pub model: Option<String>,
    /// The adapter resolved for the account.
    pub adapter: Agent,
    /// Why it cannot be seated, such as a blocked model or a cooldown; `None` if it can.
    pub unavailable: Option<String>,
    /// The efforts that can be chosen for it; empty if it takes none.
    pub efforts: Vec<Effort>,
}

impl Meeting {
    /// Check every guest and return their permissions in the order of the setup.
    /// `participants` needs one entry for each account and model seated.
    pub fn check_start(
        &self,
        participants: &[Participant],
        settings: &Settings,
        policy: &Policy,
    ) -> Result<Vec<Permissions>> {
        let guests = &self.setup.guests;
        ensure!(!guests.is_empty(), "the meeting has no guest");
        let permissions = check_all(guests, participants, settings, policy)?;
        for guest in guests {
            let account = &guest.runs_on.account;
            ensure!(
                settings.conversation(account),
                "{}",
                t(
                    "meeting.guest_needs_conversation",
                    "Guest {seat} cannot speak because {account} does not allow conversations. Set conversation = true in its routing table."
                )
                .replace("{seat}", &guest.seat.to_string())
                .replace("{account}", account)
            );
        }
        Ok(permissions)
    }

    /// [`Meeting::start`] after [`Meeting::check_start`]; a refusal leaves the meeting as it was.
    pub fn start_checked(
        &mut self,
        actor: Actor,
        participants: &[Participant],
        settings: &Settings,
        policy: &Policy,
        now: DateTime<Utc>,
    ) -> Result<Vec<Permissions>> {
        let permissions = self.check_start(participants, settings, policy)?;
        self.start(actor, now)?;
        Ok(permissions)
    }
}

/// The checks of [`Meeting::check_start`] on guests that may not be seated yet.
pub(super) fn check_all(
    guests: &[Guest],
    participants: &[Participant],
    settings: &Settings,
    policy: &Policy,
) -> Result<Vec<Permissions>> {
    check_guests(guests)?;
    guests
        .iter()
        .map(|guest| {
            check_guest(guest, participants, settings, policy)
                .with_context(|| format!("guest {} ({})", guest.seat, guest.role))
        })
        .collect()
}

fn check_guest(
    guest: &Guest,
    participants: &[Participant],
    settings: &Settings,
    policy: &Policy,
) -> Result<Permissions> {
    ensure!(
        !guest.instructions.trim().is_empty(),
        "the guest has no instructions"
    );
    // A process argument cannot carry it.
    ensure!(
        !guest.instructions.contains('\0'),
        "the instructions have a NUL character"
    );
    let seat = &guest.runs_on;
    let model = seat.model.as_deref().unwrap_or("the default model");
    let participant = participants
        .iter()
        .find(|entry| entry.account == seat.account && entry.model == seat.model)
        .with_context(|| format!("{} with {model} is not in the catalog", seat.account))?;
    if let Some(reason) = &participant.unavailable {
        bail!("{} with {model} is unavailable: {reason}", seat.account);
    }
    let permissions = guest.permissions(participant.adapter, settings, policy)?;
    if let Some(effort) = seat.effort {
        ensure!(
            participant.efforts.contains(&effort),
            "{} with {model} does not offer {} effort",
            seat.account,
            effort.name()
        );
        let ceiling = permissions.capabilities.max_effort;
        ensure!(
            effort.allowed_by(participant.adapter.name(), ceiling),
            "{} effort is above the {} allowed as {}",
            effort.name(),
            ceiling.name(),
            permissions.role
        );
    }
    Ok(permissions)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::meeting::{Seat, Setup, Status};

    const ROUTING: &str = "[codex]\nconversation = true";

    fn guest() -> Guest {
        Guest {
            seat: 1,
            runs_on: Seat {
                account: "codex".into(),
                model: None,
                effort: Some(Effort::High),
            },
            role: "Critic".into(),
            instructions: "Find a failure mode.".into(),
            can_edit: false,
        }
    }

    fn participant() -> Participant {
        Participant {
            account: "codex".into(),
            model: None,
            adapter: Agent::Codex,
            unavailable: None,
            efforts: vec![Effort::Medium, Effort::High],
        }
    }

    fn meeting(guests: Vec<Guest>) -> Result<Meeting> {
        let mut meeting = Meeting::draft("m".into(), "Atlas", "What ships first?", Utc::now());
        meeting.set_leader(guest().runs_on)?;
        meeting.set_setup(Setup {
            guests,
            ..Setup::default()
        })?;
        Ok(meeting)
    }

    /// Start a meeting of one guest under `routing` and report whether it was accepted.
    fn starts(guest: Guest, participants: &[Participant], routing: &str) -> Result<bool> {
        let settings = Settings::parse_at(routing, Path::new("."))?;
        let policy = Policy::from_table(Default::default(), true)?;
        let mut meeting = meeting(vec![guest])?;
        let accepted = meeting
            .start_checked(Actor::Person, participants, &settings, &policy, Utc::now())
            .is_ok();
        let status = if accepted {
            Status::Running
        } else {
            Status::Draft
        };
        assert_eq!(meeting.status(), status);
        Ok(accepted)
    }

    #[test]
    fn an_available_guest_starts_the_meeting() -> Result<()> {
        assert!(starts(guest(), &[participant()], ROUTING)?);
        let mut editor = guest();
        editor.can_edit = true;
        assert!(starts(editor, &[participant()], ROUTING)?);
        Ok(())
    }

    #[test]
    fn start_explains_why_a_guest_cannot_converse() -> Result<()> {
        let policy = Policy::from_table(Default::default(), true)?;
        for routing in ["", "[codex]\nconversation = false"] {
            let settings = Settings::parse_at(routing, Path::new("."))?;
            let mut meeting = meeting(vec![guest()])?;
            let error = meeting
                .start_checked(
                    Actor::Person,
                    &[participant()],
                    &settings,
                    &policy,
                    Utc::now(),
                )
                .unwrap_err();
            assert!(error.to_string().contains("codex"));
            assert!(error.to_string().contains("conversation = true"));
            assert_eq!(meeting.status(), Status::Draft);
        }
        Ok(())
    }

    #[test]
    fn start_needs_a_guest() -> Result<()> {
        let settings = Settings::parse_at("", Path::new("."))?;
        let policy = Policy::from_table(Default::default(), true)?;
        let meeting = meeting(Vec::new())?;
        assert!(meeting.check_start(&[], &settings, &policy).is_err());
        Ok(())
    }

    #[test]
    fn availability_effort_and_instructions_are_checked() -> Result<()> {
        assert!(!starts(guest(), &[], ROUTING)?);

        let mut cooling = participant();
        cooling.unavailable = Some("cooldown".into());
        assert!(!starts(guest(), &[cooling], ROUTING)?);

        let mut low = participant();
        low.efforts = vec![Effort::Medium];
        assert!(!starts(guest(), &[low], ROUTING)?);

        let mut blank = guest();
        blank.instructions = "  ".into();
        assert!(!starts(blank, &[participant()], ROUTING)?);
        Ok(())
    }

    #[test]
    fn the_role_limits_edits_and_effort() -> Result<()> {
        let intern = "[codex]\nconversation = true\nrole = 'intern'";
        // An intern stops at medium effort and edits deliverables only.
        assert!(!starts(guest(), &[participant()], intern)?);
        let mut medium = guest();
        medium.runs_on.effort = Some(Effort::Medium);
        assert!(starts(medium.clone(), &[participant()], intern)?);
        medium.can_edit = true;
        assert!(!starts(medium, &[participant()], intern)?);
        Ok(())
    }
}
