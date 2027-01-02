//! Minutes in markdown, written from the recorded turns and events of a meeting.
//!
//! The text depends only on the record: no clock and no agent. Usage events are left out.

use std::collections::BTreeSet;

use super::{
    Approval, Meeting, Seat, Speaker, Status, Turn, TurnKind,
    events::{Event, EventKind, FinishAction, HandAction},
    rounds::Phase,
};

impl Meeting {
    /// Build the minutes. This saves nothing; see [`Meeting::set_minutes`].
    pub fn generate_minutes(&self) -> String {
        let mut out = if self.title.is_empty() {
            "# Minutes\n".to_owned()
        } else {
            format!("# Minutes: {}\n", self.title)
        };
        out.push_str(&format!("\n## Topic\n\n{}\n", self.topic));
        self.write_participants(&mut out);
        self.write_rounds(&mut out);
        self.write_conclusion(&mut out);
        out
    }

    fn write_participants(&self, out: &mut String) {
        out.push_str("\n## Participants\n\n");
        // The person may have left after speaking.
        let person = self.setup.include_person
            || self
                .turns
                .iter()
                .any(|turn| turn.speaker == Speaker::Person)
            || !self.priority_inputs().is_empty();
        if person {
            out.push_str("- Person\n");
        }
        if let Some(leader) = &self.leader {
            out.push_str(&format!("- Leader: {}\n", describe(leader)));
        }
        for guest in &self.setup.guests {
            out.push_str(&format!(
                "- {}: {}\n",
                self.name(Speaker::Guest(guest.seat)),
                describe(&guest.runs_on)
            ));
        }
    }

    fn write_rounds(&self, out: &mut String) {
        let entries = self.entries();
        let mut rounds: BTreeSet<u32> = entries.iter().map(|(round, _)| *round).collect();
        if self.round > 0 {
            rounds.insert(self.round);
        }
        // Only the current round can be unfinished: the next one opens after it is complete.
        let unfinished = match self.status {
            Status::Running => self.phase() != Some(Phase::Complete),
            _ => self.incomplete,
        };
        for round in rounds {
            out.push_str(&format!("\n## Round {round}\n\n"));
            for (_, entry) in entries.iter().filter(|(of, _)| *of == round) {
                out.push_str(entry);
            }
            if unfinished && round == self.round {
                out.push_str("\n_Round incomplete._\n");
            }
        }
    }

    fn write_conclusion(&self, out: &mut String) {
        out.push_str("\n## Conclusion\n\n");
        // Only a concluded meeting that had started can be archived with a round.
        let concluded =
            self.status == Status::Concluded || (self.status == Status::Archived && self.round > 0);
        out.push_str(match (concluded, self.incomplete) {
            (false, _) => "The meeting has not concluded.\n",
            (true, true) => "Concluded before the last round was over.\n",
            (true, false) => "Concluded.\n",
        });
        let Some(plan) = &self.plan else {
            return;
        };
        let approval = match plan.approval {
            Approval::Pending => "waits for the person",
            Approval::Approved => "approved by the person",
            Approval::Rejected => "rejected by the person",
        };
        out.push('\n');
        out.push_str(&item(&format!("Decision ({approval})"), &plan.decision));
        for (index, step) in plan.steps.iter().enumerate() {
            let owner = step
                .owner
                .map_or_else(String::new, |owner| format!(" ({})", self.name(owner)));
            out.push_str(&item(&format!("Step {}{owner}", index + 1), &step.text));
        }
    }

    /// The lines of the rounds with their round number, in the order they happened. A message
    /// recorded both as a turn and as an event appears once.
    fn entries(&self) -> Vec<(u32, String)> {
        let mut used = vec![false; self.turns.len()];
        let matched: Vec<Option<usize>> = self
            .events
            .iter()
            .map(|event| {
                let EventKind::Speaker { speaker, text } = &event.kind else {
                    return None;
                };
                let index = (0..self.turns.len()).find(|&index| {
                    let turn = &self.turns[index];
                    !used[index]
                        && turn.kind == TurnKind::Message
                        && turn.round == event.round
                        && turn.speaker == *speaker
                        && turn.at == event.at
                        && turn.text == *text
                })?;
                used[index] = true;
                Some(index)
            })
            .collect();

        let mut entries = Vec::new();
        let mut alone = self
            .turns
            .iter()
            .zip(used)
            .filter_map(|(turn, used)| (!used).then_some(turn))
            .peekable();
        for (event, turn) in self.events.iter().zip(matched) {
            let n = turn.map(|index| self.turns[index].n);
            while let Some(earlier) =
                alone.next_if(|other| other.at < event.at || n.is_some_and(|n| other.n < n))
            {
                entries.push((earlier.round, self.turn_entry(earlier)));
            }
            if let Some(entry) = self.event_entry(event) {
                entries.push((event.round, entry));
            }
        }
        entries.extend(alone.map(|turn| (turn.round, self.turn_entry(turn))));
        entries
    }

    fn turn_entry(&self, turn: &Turn) -> String {
        let name = self.name(turn.speaker);
        let label = match turn.kind {
            TurnKind::Message => name,
            TurnKind::CheckRequest => format!("Check requested by {name}"),
            TurnKind::CommandResult => format!("Command result from {name}"),
            TurnKind::HandsReviewed => format!("Hands reviewed by {name}"),
            TurnKind::Decision => format!("Decision by {name}"),
        };
        item(&label, &turn.text)
    }

    /// `None` for events that have no line of their own.
    fn event_entry(&self, event: &Event) -> Option<String> {
        Some(match &event.kind {
            EventKind::Speaker { speaker, text } => item(&self.name(*speaker), text),
            EventKind::Priority { text } => item("Person (priority)", text),
            EventKind::Hand {
                seat,
                action,
                reason,
            } => {
                let guest = self.name(Speaker::Guest(*seat));
                let label = match action {
                    HandAction::Raise => format!("{guest} raised a hand"),
                    HandAction::Admit => format!("Leader admitted the hand of {guest}"),
                    HandAction::Defer => format!("Leader deferred the hand of {guest}"),
                    HandAction::Decline => format!("Leader declined the hand of {guest}"),
                    HandAction::Withdraw => format!("{guest} lowered their hand"),
                };
                item(&label, reason)
            }
            EventKind::Finish { seat, action } => {
                let guest = self.name(Speaker::Guest(*seat));
                let label = match action {
                    FinishAction::Request => format!("{guest} asked to finish"),
                    FinishAction::Allow => format!("Leader let {guest} go on"),
                    FinishAction::Decline => {
                        format!("Leader declined the finish request of {guest}")
                    }
                };
                item(&label, "")
            }
            EventKind::Skip { seat, reason } => {
                let guest = self.name(Speaker::Guest(*seat));
                item(&format!("Roomia skipped {guest}"), reason)
            }
            EventKind::CheckRequest { speaker, command } => {
                let mut entry = item(&format!("Check requested by {}", self.name(*speaker)), "");
                entry.push_str(&block(command));
                let mut answered = false;
                for result in &self.events {
                    if let EventKind::CheckResult {
                        request_id,
                        output,
                        exit_code,
                    } = &result.kind
                        && *request_id == event.id
                    {
                        answered = true;
                        entry.push_str(&format!("\n  Result ({}):\n", exit(*exit_code)));
                        entry.push_str(&block(output));
                    }
                }
                if !answered {
                    entry.push_str("\n  No result recorded.\n");
                }
                entry
            }
            EventKind::CheckResult {
                request_id,
                output,
                exit_code,
            } => {
                let asked = self
                    .event(request_id)
                    .is_some_and(|request| matches!(request.kind, EventKind::CheckRequest { .. }));
                if asked {
                    return None;
                }
                let label = format!("Result of an unrecorded check ({})", exit(*exit_code));
                item(&label, "") + &block(output)
            }
            EventKind::Decision { speaker, text } => {
                item(&format!("Decision by {}", self.name(*speaker)), text)
            }
            EventKind::Pass { .. } | EventKind::Usage { .. } => return None,
        })
    }

    fn name(&self, speaker: Speaker) -> String {
        match speaker {
            Speaker::Person => "Person".to_owned(),
            Speaker::Leader => "Leader".to_owned(),
            Speaker::Roomia => "Roomia".to_owned(),
            Speaker::Guest(seat) => self
                .setup
                .guests
                .iter()
                .find(|guest| guest.seat == seat)
                .map_or_else(
                    || format!("Guest {seat}"),
                    |guest| format!("Guest {seat} ({})", guest.role),
                ),
        }
    }
}

fn describe(seat: &Seat) -> String {
    let mut parts = vec![seat.account.as_str()];
    parts.extend(seat.model.as_deref());
    parts.extend(seat.effort.map(|effort| effort.name()));
    parts.join(", ")
}

fn exit(code: Option<i32>) -> String {
    code.map_or_else(|| "no exit code".to_owned(), |code| format!("exit {code}"))
}

/// A list item; the further lines of `text` stay inside it.
fn item(label: &str, text: &str) -> String {
    let mut lines = text.trim().lines();
    let mut out = match lines.next() {
        Some(first) => format!("- **{label}:** {first}\n"),
        None => format!("- **{label}**\n"),
    };
    for line in lines {
        out.push_str(&format!("  {line}\n"));
    }
    out
}

/// A fenced block inside a list item, with a fence that `text` cannot close.
fn block(text: &str) -> String {
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest.max(2) + 1);
    let mut out = format!("\n  {fence}text\n");
    for line in text.trim_end().lines() {
        out.push_str(&format!("  {line}\n"));
    }
    out.push_str(&format!("  {fence}\n"));
    out
}

#[cfg(test)]
mod tests {
    use anyhow::Result;
    use chrono::{DateTime, Utc};

    use super::*;
    use crate::meeting::{Actor, Guest, NewTurn, Setup, Step, hands::HandDecision};

    fn now() -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000, 0).unwrap()
    }

    fn running() -> Result<Meeting> {
        let seat = |account: &str| Seat {
            account: account.into(),
            model: None,
            effort: None,
        };
        let mut meeting = Meeting::draft("m".into(), "Atlas", "Lock order", now());
        meeting.set_leader(seat("claude"))?;
        meeting.set_setup(Setup {
            guests: vec![Guest {
                seat: 1,
                runs_on: seat("codex"),
                role: "Critic".into(),
                instructions: String::new(),
                can_edit: false,
            }],
            ..Setup::default()
        })?;
        meeting.start(Actor::Person, now())?;
        Ok(meeting)
    }

    fn say(meeting: &mut Meeting, id: &str, speaker: Speaker, text: &str) -> Result<u64> {
        let turn = NewTurn {
            speaker,
            kind: TurnKind::Message,
            text: text.into(),
            job: None,
            edited: false,
        };
        meeting.speak(id, turn, now())
    }

    #[test]
    fn a_concluded_meeting_reads_in_order() -> Result<()> {
        let mut meeting = running()?;
        say(&mut meeting, "l", Speaker::Leader, "Open")?;
        meeting.record_priority_input(Actor::Person, "p", "Mind macOS", now())?;
        meeting.add_event(
            "c",
            EventKind::CheckRequest {
                speaker: Speaker::Guest(1),
                command: "pwd".into(),
            },
            now(),
        )?;
        say(&mut meeting, "a", Speaker::Guest(1), "First\nSecond")?;
        meeting.add_event(
            "r",
            EventKind::CheckResult {
                request_id: "c".into(),
                output: "/repo".into(),
                exit_code: Some(0),
            },
            now(),
        )?;
        meeting.request_finish("f", 1, now())?;
        meeting.answer_finish(Actor::Leader, "no", 1, false, now())?;
        meeting.raise_hand("h", 1, "Locks", now())?;
        let admit = HandDecision {
            seat: 1,
            action: HandAction::Decline,
            note: "Later".into(),
        };
        meeting.decide_hands(Actor::Leader, "d", &[admit], now())?;
        meeting.propose_plan(
            "Ship",
            vec![Step {
                text: "Test".into(),
                owner: Some(Speaker::Guest(1)),
            }],
        )?;
        meeting.conclude(false, now())?;

        let expected = "\
# Minutes: Atlas

## Topic

Lock order

## Participants

- Person
- Leader: claude
- Guest 1 (Critic): codex

## Round 1

- **Leader:** Open
- **Person (priority):** Mind macOS
- **Check requested by Guest 1 (Critic)**

  ```text
  pwd
  ```

  Result (exit 0):

  ```text
  /repo
  ```
- **Guest 1 (Critic):** First
  Second
- **Guest 1 (Critic) asked to finish**
- **Leader declined the finish request of Guest 1 (Critic)**
- **Guest 1 (Critic) raised a hand:** Locks
- **Leader declined the hand of Guest 1 (Critic):** Later

## Conclusion

Concluded.

- **Decision (waits for the person):** Ship
- **Step 1 (Guest 1 (Critic)):** Test
";
        assert_eq!(meeting.generate_minutes(), expected);
        Ok(())
    }

    #[test]
    fn unfinished_rounds_are_marked() -> Result<()> {
        let mut meeting = running()?;
        say(&mut meeting, "l", Speaker::Leader, "Open")?;
        let text = meeting.generate_minutes();
        assert!(text.contains("_Round incomplete._"));
        assert!(text.contains("The meeting has not concluded."));

        say(&mut meeting, "a", Speaker::Guest(1), "Done")?;
        assert!(!meeting.generate_minutes().contains("_Round incomplete._"));

        meeting.open_round(Actor::Leader, 2, now())?;
        meeting.conclude_rounds(Actor::Leader, now())?;
        let text = meeting.generate_minutes();
        assert!(text.contains("## Round 2\n\n\n_Round incomplete._"));
        assert!(text.contains("Concluded before the last round was over."));
        assert_eq!(text.matches("_Round incomplete._").count(), 1);
        Ok(())
    }

    #[test]
    fn a_turn_without_an_event_keeps_its_place() -> Result<()> {
        let mut meeting = running()?;
        say(&mut meeting, "l", Speaker::Leader, "Open")?;
        let turn = NewTurn {
            speaker: Speaker::Person,
            kind: TurnKind::Message,
            text: "Aside".into(),
            job: None,
            edited: false,
        };
        meeting.add_turn(turn, now())?;
        say(&mut meeting, "a", Speaker::Guest(1), "Done")?;
        let text = meeting.generate_minutes();
        assert!(
            text.contains(
                "- **Leader:** Open\n- **Person:** Aside\n- **Guest 1 (Critic):** Done\n"
            )
        );
        Ok(())
    }
}
