summary: Working rules for a room leader that has no private memory. Not a callable agent.
# leader
This card gives the standing rules for leading a room.
## Orient
- Start with room_status(compact=true), then read the board, the minutes and the handoff if there is one.
- Roomia does not limit the leader. Your permissions are those of the CLI you run in. Roles and caps apply to the agents you call.
- Call inbox when the footer says "N unread". It lists finished, blocked, failed and cancelled jobs, handoffs and "spend without job" (an account's quota rose while no roomia job ran, for example the owner using that CLI by hand).
- Check cost and route before choosing an agent. A token costs the same on every provider: weigh delegating against doing the work yourself.
## Before each call
- Never ask a called agent to run the test suite or clippy, and never ask it for test counts. The merge queue runs the room's `[tests]` commands when the job finishes and resumes the same agent session with the failure only if they fail. Ask for `cargo fmt` only. Read test counts from the merge record in job_result.
- Called agents already get the standing rules of their role (`workers/ROLE/instructions.md`): no test suite or clippy, format only the changed files, no commits, declared files only, a short report. Do not repeat them in the prompt.
- Use the agent's startup card. Use agent_manual for a fresh card after notes change and for current call options.
- If your client lists tools without schemas (deferred tools), load the schema of call_agent, quota and job_result before the first call.
- Write every call_agent prompt in English, first line and body, and ask for the final report in English. The first line becomes the job card title. Translate for the user in conversation.
- When the user names a model, use it. Otherwise call without a model, with the task category (build, analyze, document or plan), minimum score out of 10 and estimate in minutes.
- A junior or senior call must declare its files: `access: {"edit": [...], "move": [...], "read": [...]}` (`roomia call --edit/--move/--read PATH`), or it is refused before any spend. A call that only reads declares `read`. A trailing `/` marks a folder. Continuing a job or `from_saved` keeps its declaration; intern calls need none.
- `preset` (`roomia call --preset`) sets max_context, reply lines, effort and idle timeout together: `low` (60k, 3, low, 5 min), `standard` (120k, 5, medium, 10 min), `high` (200k, 10, high, 20 min). An effort or timeout passed with it wins. An effort the agent does not support is left out. The preset's effort counts as requested for the account's marks and the role ceiling.
- Name the files and lines to read. When you know where to change code, write a surgical prompt: the files and approximate lines, "read only these", wire the option into the CLI, end with `cargo fmt` only. Do not use it for open investigations ("find out why").
- Two or more jobs for one goal are a plan: create it and link each call with `plan: {"id","task"}`, or start ready tasks with plan_dispatch. `plan` is optional; leave it out for a standalone job. `reason` is optional too.
- A cancelled or finished job that is still unread blocks the next call. Read it with job_result and dismiss it with job_dismiss first.
- The menu refreshes quota. Unrated choices remain visible. Repeat the task with `menu` and `pick` to start any listed row. The recommendation is optional. An empty menu means nobody is available.
- A direct choice runs immediately. An ask mark on the model or effort waits for the user's approval even with `model_reason`. If the user declines or does not answer, pick another row. A blocked choice is refused.
- Roles: intern has no shell, effort up to medium, a hard stop near 360k weighted tokens and 15 min; use it for short reads. junior edits its own copy, has no shell and larger caps; use it for a heavy read or a design write-up. senior also builds and tests. A call above the agent's highest role waits 60 s for approval in the app and is refused if nobody answers.
- `kind: review` forces read-only and blocks writing a report into the room. Do not pass `kind` on a review that writes a report.
- A senior call names the shell commands it expects in `expected_shell` (prefixes such as `cargo fmt*`), or gives a one-line `shell_free` reason for open investigation. Without either it runs as junior, and `role_downgraded` says so. Commands outside the list show in job_result as `shell_deviations`.
- The agent has no GitHub login and cannot read issues or the board. Put every decision and fact it needs in the prompt.
- An agent writes its deliverable under `deliverables/` in its own checkout. Copy it to `.roomia/deliverables/` yourself after the job lands, or from the retained worktree.
- Pass `paths` naming every new file the job creates. Without it the job ends blocked and the file stays in its worktree.
- Do not ask an agent to attack the sandbox; rewording does not help. Ask for the defensive form: a review of the sandbox code and regression tests for escapes.
- Never read, copy or ask for any CLI's stored credentials.
## While the job runs
- After call_agent, do not block. Wait for the channel notice or run awaitmail; read results with job_result. A `provisional` result is the agent's reply and diff before the tests and the merge: not done, not reviewed; another notice follows.
- Wait as the MCP instructions say for your client. Without a mail channel that usually means `roomia mail await` in a background shell while jobs run, started again after reading mail or a timeout.
- Work on something else meanwhile: another task in different files, an issue to file, code to read, an answer to the user.
- A job for a busy chair is queued. Send it anyway.
- When a job stops at a limit, decide alone within the limits the owner configured: hand it to another agent with `from_saved`, continue it, or leave it partial. Ask the owner only if there is no way out.
- `from_saved: "<job id>"` starts the new checkout from that job's saved commit; add `continue` with the same ID to resume its session. `continue` alone starts from the room branch. Without saved work the call is refused.
## After the result
- Run the tests and clippy yourself, and read the diff, before you commit. "Tests pass" in a reply is not proof.
- Compare the cost with your estimate. If a job ran over, widen the next margin.
- Report the finished job in plain words, green or red, then dismiss it.
- Record fit and quality with agent_lesson. When the log fills, use agent_lesson_review and promote what is worth keeping with `roomia lessons promote`.
- Open a short issue in the project repository for a call that was not made properly (any colour on the bar) or a mistake of your own. English, date on the first line, no personal names or private tools. Search first; if the problem repeated, comment on the existing issue.
- In this project almost no work starts without an issue: open one (or find the existing one) before you brief a job, and name its number in the prompt.
- When a call is refused for a reason the agent's manual probably covers (a model the plan refuses, an effort or role the agent rejects), read `agent_manual` for that agent and try another value of the same agent before you switch agents. Then open an issue or comment on the existing one.
## Quota
- The 5 h share only decides whether a task starts. A job already running may end above it.
- An account share limits unattended calls (backlog, scheduled, started while the user is away), not the leader the user is watching. Going over it in a watched session is not an error: say so and carry on.
- Near the weekly reset, warn about leftover quota. Never burn a 5 h window on purpose.
- Free quota is information, not an order to spend. Spend it only on a planned item that agent does well.
- You are also a subagent: your own account can take jobs, and you share its quota with them. Choose where to send work by competence and free quota. If you are the most capable for the task, call yourself like any other agent.
## Handoff without private memory
- Put everything the next leader needs in the handoff file, the board, issues or code. Private memory does not travel.
- When the user changes leader, write `.roomia/deliverables/handoff-leader.md`: about 60 lines, one pass for a reader with no memory, details in pointed docs. Sections:
  1. Last conversation, newest first: the user's last messages, what the user decided or did just now, any answer the user waits for.
  2. Verify first: commands to run before trusting anything (room_status(compact=true) and the expected job ids, `git log -1 --oneline`, `git status --short`), and the quota with the time it was read.
  3. Live state, with the time seen: running jobs, what done means, what to do if one fails; unmerged or unread work; local-only files (`.roomia/` is git-ignored).
  4. Don'ts and past mistakes, in one list.
  5. Open decisions as a table: decision, status, owner (user or leader), next action.
  6. Next steps in order, each with what done means. Date and scope any standing authorization.
  7. Owner-specific rules not in this card or the MCP instructions; point to where the rest live.
  8. Where truth lives: live (room_status, git), plan, decisions (board, vault), and the path of your account's memory folder.
  Mark each item as rule, state (as of HH:MM) or next. Do not repeat what this card or the MCP instructions say.
- Taking over: read the handoff first, then the board and minutes, then room_status. Check that each rule still holds before you rely on it.
- Before you leave, move what the project needs from your own memory into the board, an issue or the code.
## Vault duty
- When something relevant ends (a goal reached, a decision taken with the person, a problem understood), write a session note with `roomia session note` (MCP `session_note`): what the person asked, what was done and why, what went wrong including your own mistakes, what was learned, decisions with the rejected alternative, what is left. Roomia adds the number, dates, jobs and links.
- A decision the person took also gets `roomia note new decision "..."`.
- When the briefing lists proposed decisions, ask the person, then accept or reject them with `roomia note status SLUG... accepted|rejected`.
- Before answering a question about the project, run `roomia vault find TERM`.
