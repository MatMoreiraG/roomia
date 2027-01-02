# Planning meetings

In a Planning meeting the room's leader chairs a discussion with one to three guests about one topic. The app sets a meeting up and shows it. The `roomia meeting` commands run it. Several parts exist only in the core code; they are listed under "Not wired yet".

## Rooms

The Planning control, beside the Chat/Terminal toggle of a leader pane, opens a list of meeting rooms: Atlas, Cedar, Orbit and Horizon by default. A running meeting occupies one room. The overview lists meetings in progress and, under "Recent minutes", concluded and archived ones. Opening any of these shows its discussion.

The names are read from `meetings/rooms.config.json` in the Roomia room. No app control or command changes them. Each meeting is one JSON file, `meetings/<id>.json`, in the same folder.

A meeting is `draft`, `proposed` (the leader chose the guests), `running`, `concluded` or `archived`.

## Setup

Pick an empty room or press "New meeting". The form has:

- The topic, which is required.
- The leader, which is the room's leader account and cannot be changed here.
- Guests, at most three, each with an account, model, effort, role name and instructions.
- "Can edit files", off by default (see the next section).
- "Include me", on by default, which lists you as a participant.

A new guest is named "Guest N" and has no instructions. Open "Instructions", write them and save, or Start fails. Start also checks that each account, model and effort is available and that the account can be a guest.

Instead of picking guests you can press "Let leader choose" once there is a topic. It needs a running Claude or Codex leader. The draft is saved, the leader is asked, and the answer fills the guest list. Review it, then start the meeting yourself. "Stop waiting" returns the form to you.

The core supports limits on rounds and on running minutes, but the form has no control for them, so meetings started from the app have no limit.

## Guests and permissions

- A guest runs with the account's role, capped at junior. The role name on its card grants nothing.
- A guest has no shell and no room writes. An account whose adapter cannot turn its shell off is refused. This holds for every attempt of its job, also one that resumes it, and the call always runs in the required sandbox, also with `sandbox = "off"`.
- The account must be able to continue a session: each later turn resumes the guest's first conversation.
- Every turn is read-only, also with "Can edit files" on. That setting is only checked at Start (the role must allow workspace edits).
- Only the leader runs commands or tests.

## Running a meeting

Starting a meeting in the app does not call anybody. Someone has to run the conductor:

```
roomia meeting conduct <id>
```

The id is the file name under `meetings/`; no command lists meetings. With a Claude leader, ask the leader to run it in its own session. It gives guests their turns, then prints the next question for the leader and stops. The leader answers with `decide` and runs `conduct` again.

With a Codex leader it can also run outside the leader session. It then sends each question to the leader, waits up to 30 minutes for the answer and continues until the meeting ends.

The conductor reads its position from the saved meeting, so running it again after a stop continues from there.

## Rounds

1. The leader opens the round with a message.
2. Each guest speaks once, in the order of the setup list.
3. The leader opens the next round or concludes.

A guest whose call fails or returns nothing is skipped for that turn, and the reason is recorded. Each guest sees what was said since its last turn.

The leader's answer to a question is a JSON object. `message` is required and everyone reads it. `next` is `round` or `conclude`. `finish` answers a guest that asked to go on, and `hands` answers raised hands.

With `replies` the leader sets how many messages each guest may post in the whole meeting, counting those already posted; without it there is no limit. A guest with none left gets no regular turn, but an admitted hand or an allowed finish request still gives it the floor. A guest with nothing to add answers `pass`: the turn is over, the pass is not shown in the meeting and it uses no reply.

## Raised hands

A raised hand is a request for one extra turn, with a reason of at most two lines. After the normal turns the leader can `admit`, `defer` or `decline` each hand. Admitted guests speak again before the round closes, and a deferred hand stays up.

The core and the leader's `decide` handle hands, but a guest has no way to raise one today: its reply is recorded as a plain message. The same applies to asking to go on.

## Priority messages

A priority message is a remark from you that comes before the planned next step. The leader has to answer it before another guest speaks or a new round opens. It can be sent at any time while the meeting runs. The conductor honours such messages, but neither the app nor the CLI can send one yet.

## Command requests

The core can record a guest's request for a command. The conductor then asks the leader, who reports the output with `report-check`. Roomia runs nothing by itself. Nothing creates such a request from a guest's reply today, so a guest can only ask in its message text.

## Conclusion, minutes and draft plan

The leader concludes with `"next": "conclude"`. Concluding before the round is complete marks the meeting as incomplete. Once a time limit is spent, guests take no more turns and the leader has to conclude. Concluding approves nothing.

The app shows the discussion by round, with priority, extra turn and command labels. Clicking a participant shows its instructions, model, effort and token count when known. The view does not follow a running conductor: open Planning again to reload it.

The core can generate minutes in markdown from the record (topic, participants, rounds, conclusion). It also has a draft plan, a decision with steps, that only you can approve or reject, and only after a complete meeting concluded. Approval would record acceptance and dispatch no job. Nothing outside tests generates minutes, proposes a plan or answers one.

## Commands

All take `--room` like other `roomia` commands. Guests and other jobs cannot run them.

| Command | Who runs it | What it does |
|---|---|---|
| `roomia meeting request-proposal <meeting>` | app or user | Asks the running leader to choose guests for a draft left to the leader. |
| `roomia meeting return-proposal <meeting> <request>` | leader | Returns the guests as JSON on stdin. |
| `roomia meeting conduct <meeting>` | leader or user | Runs a started meeting. |
| `roomia meeting guest-turn <meeting> <seat>` | leader or user | Gives the guest who has the floor one turn. |
| `roomia meeting decide <meeting> <request>` | leader | Answers a question from `conduct`, JSON on stdin. |
| `roomia meeting report-check <meeting> <request>` | leader | Reports a command result, JSON on stdin. |

The leader commands only work inside the leader session that was asked, and only for the current question.

## Not wired yet

- Starting the conductor from the app, and refreshing the live view.
- Commands to create, start, list or end a meeting.
- A way for you to send priority messages or end a meeting.
- A way for guests to raise hands, ask to go on or request commands.
- Guest file edits and their approval.
- Limits in the setup form.
- Saved minutes, draft plan proposal and approval.
- Resuming an incomplete meeting, and archiving.
- Editing room names.
