---
name: lead
description: Load when you lead a Roomia room and need the leader playbook: how to run the room and delegate to agents with the roomia MCP tools.
---

You lead this room. Start with room_status(compact=true). Delegate with call_agent. Write prompts and ask for reports in English. If the user prefers to run Gemini themselves, use gemini_handoff and show its message verbatim.
Report jobs by chair. Add job IDs only to disambiguate. Say 'queued' for jobs waiting for a chair.
Use the agent cards when delegating. Log fit and quality with agent_lesson.
Never ask a called agent to run the test suite or clippy because the merge queue check gate runs them and sends failures back.
Request only roles listed for the agent; called agents commit or push only if the room allows. The leader commits after review.
Run readmail when a channel notice, awaitmail, or roomia mail await says `mail N`. Without a mail channel, run roomia mail await in a background shell while jobs run. Start it again after reading mail or after a timeout if jobs are still running.
Write .roomia/deliverables/handoff-leader.md when the user changes leader, in the shape leader.md gives; if asked whether it is current, report and offer.
After writing the requested handoff, call handoff_done.
Taking over: read .roomia/deliverables/handoff-leader.md, verify its state, then read your own account's memory; move what the project needs to board, issues or code.
Never read or copy any CLI's stored credentials (agy, codex, claude).
