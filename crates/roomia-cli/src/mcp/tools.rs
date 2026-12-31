use super::*;

pub(crate) fn tools(room: &Room) -> Vec<Value> {
    let settings = Settings::load(room.path()).unwrap_or_default();
    let mut names: Vec<String> = instances::names(&settings).map(str::to_owned).collect();
    names.extend(
        crate::account::all()
            .into_iter()
            .filter(|account| !account.scoped && settings.adapter(&account.name).is_none())
            .map(|account| account.name),
    );
    // The names the user chose come first; the ids stay valid so older replies still work.
    let shown = Names::load();
    let renamed: Vec<String> = names
        .iter()
        .map(|id| shown.show(id).to_owned())
        .filter(|name| !names.contains(name))
        .collect();
    names.splice(0..0, renamed);
    let agent = json!({"type": "string", "enum": names});
    names.insert(0, "auto".into());
    let call_agent = json!({"type": "string", "enum": names, "default": "auto"});
    let role = json!({"type": "string", "enum": roles::Role::ALL.map(roles::Role::name), "description": "An intern reads the workspace and writes its own report. A junior can also edit its own copy and has no shell. A senior can also build and test. Omit the role for the agent's default. Above the agent's highest role (room_status max_role) unless the user set a standing policy, the call waits up to 60 s for the user's approval in the leader terminal, the Roomia app or another user terminal with `roomia approvals answer`. A denial refuses it, so do not repeat it; with no answer it is refused. A disabled role is refused outright."});
    let string = json!({"type": "string"});
    let kind = json!({"type": "string", "description": "Kind of work such as review or explain; auto routing uses only agents that list it in routes."});
    let job = json!({"type": ["string", "integer"], "description": "Chair number such as 3, finished chair such as 3F or 3X, or a job ID."});
    let effort = json!({"type": "string", "description": "Reasoning effort. See agent_manual for the agent’s supported values."});
    let preset = json!({"type": "string", "enum": CALL_PRESETS.map(|preset| preset.name), "description": "Sets max_context, reply lines, effort and timeout together. An effort or timeout passed with it wins; an effort the agent does not support is left out."});
    let max_context = json!({"type": "integer", "minimum": 0, "description": "Context token limit for this call only; 0 means no limit."});
    let fresh = json!({"type": "boolean", "description": "With continue naming a job over max_context, start again with a summary."});
    let session = json!({"type": "number", "exclusiveMinimum": 0, "description": "Hours you expect your session to go on."});
    let reason = json!({"type": "string", "description": "One or two lines explaining why you are delegating or why you need this model. Kept with the job."});
    let tool = |name: &str, description: &str, properties: Value, required: &[&str]| {
        json!({
            "name": name,
            "description": description,
            "inputSchema": {"type": "object", "properties": properties, "required": required}
        })
    };
    let role_reason = json!({"type": "string", "description": "One or two lines explaining why a role above the agent's highest role is needed. Opens a 60 s approval request unless the user set a standing policy. The user answers it in the leader terminal, the Roomia app or another user terminal with `roomia approvals answer`; refused without it."});
    let caps_reason = json!({"type": "string", "description": "One or two lines explaining why a timeout longer than the role's default time limit (15m for intern, 60m for junior and senior) is needed. Opens a 60 s approval request unless the user set a standing policy. The user answers it in the Roomia app or with `roomia approvals` in the user's own terminal (never yours; cancelled if denied; with no answer it is refused); refused without it."});
    let conversation_reason = json!({"type": "string", "description": "One or two lines explaining why a follow-up turn past the conversation's round-trip limit is needed. Only for a conversation whose conversation_on_limit is ask: it opens a 60 s approval request unless the user set a standing policy. The user answers it in the Roomia app or with `roomia approvals` in the user's own terminal (never yours; cancelled if denied; with no answer it is refused); refused without it."});
    let call_reason = json!({"type": "string", "description": "Optional. Why you are making the call. Kept with the job."});
    let model_reason = json!({"type": "string", "description": "Optional explanation kept with the job and shown to the user. A model or effort marked ask waits for user approval. Blocked choices are refused."});
    let mut call = tool(
        "call_agent",
        "Delegate a task to an agent, which does the work (route only previews the pick; job_result reads a finished job). Never ask a called agent to run the test suite or clippy because the merge queue runs them and sends failures back. Calls start fresh by default. Set continue to true for the latest session, or pass a job ID or prefix. Set from_saved to a stopped job's ID to start from its saved work. Use plan_dispatch to start ready tasks from a plan. Use gemini_handoff if the user prefers to run Gemini themselves. Unless the user named a model, pass category and score without a model for a menu. This refreshes quota (a stale Claude reading costs a small Haiku call). No job starts until you pick a row. A junior or senior call must declare the files the job may edit, move or read with access ({edit, move, read} arrays of workspace paths; a call that only reads declares read), or it is refused before any spend; continue with a job ID and from_saved take that job's declaration, and intern calls need none. The receipt and room_status show it. Returns a short receipt with a one-line cost_summary and any warnings; pass full_estimate or dry_run for the full cost_estimate.",
        json!({"agent": call_agent, "task": string, "role": role, "model": string, "model_reason": model_reason, "role_reason": role_reason, "caps_reason": caps_reason, "conversation_reason": conversation_reason, "allow_unknown_model": {"type": "boolean", "description": "Use a model missing from the provider cache. Room-configured model lists still apply."}, "effort": effort, "preset": preset, "max_context": max_context, "fresh": fresh, "estimate": {"type": "number", "exclusiveMinimum": 0, "description": "Estimated job duration in minutes."}, "override_quota_prediction": {"type": "boolean", "description": "Override the 5 h sizing prediction. The cap still applies."}, "worktree": {"type": "boolean", "description": "Override the room's Git worktree setting for this call."}, "read_only": {"type": "boolean", "description": "Forbid workspace and room writes while keeping the role's shell permissions. Also applies automatically when kind is review."}, "report": {"type": "boolean", "description": "Default true: the final reply is the agent's report (Done, Left...), filed as the job's vault note. Pass false when a program parses the reply, such as 'reply with only the block'."}, "kind": kind, "timeout": {"type": "string", "description": "Stop the call after this long without CLI output, such as 10m or 2h. Longer than the role's default time limit (15m for intern, 60m for junior and senior) needs caps_reason."}, "background": {"type": "boolean", "description": "Default true: the call returns once the job starts or is queued, with its ID and chair. Pass false to wait for the result in the foreground. A sync mode does not hold a call with continue: only false does. Clients with a tool call deadline such as agy always run jobs in the background."}, "continue": {"type": ["boolean", "string"], "description": "Resume an agent session only; the checkout still starts from the room branch."}, "conversation": {"type": "boolean", "description": "Read-only call that keeps its chair for follow-up turns (#249). Alone it opens a conversation on the new job; with continue naming a job it sends the next turn to that job's open conversation, which must be read-only; at its round-trip limit it needs conversation_reason when the conversation's on_limit is ask, and a cancel limit ends the conversation."}, "from_saved": {"type": "string", "description": "Job ID or prefix of a job stopped at a limit: this call's checkout starts from that job's saved commit. Combine with continue to resume its session, or start fresh on any agent. Refused before any spend when the job has no saved work."}, "worker": {"type": "string", "description": "For Claude and Codex calls: the worker folder (instructions, permissions, MCP servers, skills) the agent runs with, by name. Looked up in the room's .roomia/workers, then in workers of roomia's config folder; the folder of the role, else default, is used when omitted. Refused before any spend when unknown. Until the account's worker login is signed in only its instructions apply; the job's worker field says what was used."}, "session_hours": session, "reason": call_reason, "paths": {"type": "array", "items": string}, "access": {"type": "object", "description": "Required for a junior or senior call (the role it ends up with, the default included), optional for intern. Declared file access for the job: workspace paths (a trailing / marks a folder) the job may edit, move or rename, or only read. At most 200 entries across the three lists; a path in both move and edit counts as move, and edits of Cargo.lock, crates/NOTES.md, docs/themes.md or a mod.rs are recorded as shared.", "properties": {"edit": {"type": "array", "items": string}, "move": {"type": "array", "items": string}, "read": {"type": "array", "items": string}}}, "expected_shell": {"type": "array", "items": string, "description": "For a senior call: the shell commands the agent is expected to run, as prefixes with a trailing * such as \"cargo fmt*\" or \"git log*\". A senior call with neither expected_shell nor shell_free runs as junior when the agent accepts junior (role_downgraded says so). Commands outside the list are recorded as shell_deviations where the agent's output shows them; nothing is stopped. Intern and junior calls ignore it."}, "shell_free": {"type": "string", "description": "Instead of expected_shell: a one-line reason for open investigation with no list. Keeps the call senior and is kept with the job."}, "dry_run": {"type": "boolean", "description": "Check the call without starting it: role, model, effort, quota caps, preflight (agent installed, logged in, quota readable, room checkout clean), unread lock and paths. Returns role_check (accepted, the role refusal, or why a senior call without expected_shell runs as junior), all refusals, required approvals and the capability contract. Codex includes shell_enforced_off. No job, no approval card, no spend."}, "full_estimate": {"type": "boolean", "description": "Include the full multi-line cost_estimate text in the reply; by default only a one-line cost_summary is returned."}}),
        // `task` or `goal` is needed; `tool_call_agent` checks it, as a top-level `anyOf` is
        // refused by some model APIs.
        &[],
    );
    // Added one by one: in the `json!` above they pass the macro recursion limit.
    let properties = &mut call["inputSchema"]["properties"];
    properties["task"] = json!({"type": "string", "description": "The task in free text, passed to the agent as written. Required unless goal is given."});
    properties["goal"] = json!({"type": "string", "description": "Optional. What the job must achieve. Each of goal, decided, limits, where and done is added to the prompt under its own label, after task; send only what you know."});
    properties["decided"] = json!({"type": "array", "items": string, "description": "Optional. What is already decided, with rejected alternatives, author and reason when known."});
    properties["limits"] =
        json!({"type": "string", "description": "Optional. Restrictions on this job."});
    properties["where"] = json!({"type": "string", "description": "Optional. The files or places that matter and why."});
    properties["done"] = json!({"type": "string", "description": "Optional. What must be true when the job is finished."});
    properties["category"] = json!({"type": "string", "enum": ["build", "analyze", "document", "plan"], "description": "Kind of task, for the menu."});
    properties["level"] = json!({"type": "integer", "enum": [1, 2, 3], "description": "Size for a skilled person: 15 minutes, an hour, four hours."});
    properties["score"] = json!({"type": "integer", "minimum": 0, "maximum": 10, "description": "Minimum score out of 10 for the category. Unrated models remain eligible. The recommended row is a suggestion. Use the named model when the user specifies one."});
    properties["menu"] = json!({"type": "string", "description": "Menu id, with pick."});
    properties["pick"] = json!({"type": "integer", "minimum": 1, "description": "Row of that menu to start; send the same task."});
    properties["menu_page"] =
        json!({"type": "integer", "minimum": 1, "description": "Page of the menu."});
    vec![
        tool(
            "room_status",
            "Read room state; pass compact for a short view or sections (jobs, chairs, unread, queue) for only those sections plus cap alerts and actionable warnings.",
            json!({
                "n": {"type": "integer", "minimum": 0, "default": DEFAULT_MINUTES},
                "compact": {"type": "boolean", "default": false},
                "sections": {
                    "type": "array",
                    "items": {"type": "string", "enum": ["jobs", "chairs", "unread", "queue"]},
                    "description": "Return only the named sections plus cap alerts and actionable warnings, omitting quota windows and role tables."
                }
            }),
            &[],
        ),
        call,
        tool(
            "agent_manual",
            "Read the agent manual index or a card. Use agent leader for the leader's dispatch rules.",
            json!({"agent": string}),
            &[],
        ),
        tool(
            "agent_lesson",
            "Add one sentence about an agent's fit or quality to this room's lesson log. Job measurements are filled in from the latest completed job or a selected job.",
            json!({"agent": agent, "lesson": string, "job": {"type": "string", "description": "Job ID or prefix."}}),
            &["agent", "lesson"],
        ),
        tool(
            "agent_lesson_review",
            "List an agent's lessons by recurrence alongside its current card. Archive and reset the log if it is over the room's line limit.",
            json!({"agent": agent}),
            &["agent"],
        ),
        tool(
            "backlog_approve",
            "Ask the user to approve the current contents of a queued backlog file. Use all for every currently queued file.",
            json!({"file": string}),
            &["file"],
        ),
        tool(
            "cost",
            "Show recorded model usage grouped by job or agent.",
            json!({"since": string, "by": {"type": "string", "enum": ["job", "agent"], "default": "job"}}),
            &[],
        ),
        tool(
            "gemini_handoff",
            "Prepare a manual Gemini task. Show the returned message to the user verbatim.",
            json!({"task": string}),
            &["task"],
        ),
        tool(
            "job_status",
            "Read job status and recent output.",
            json!({"id": job}),
            &[],
        ),
        tool(
            "job_result",
            "Read a finished job's reply, usage, and cost comparison. Before a writing job lands, gives its reply and diff marked provisional (not tested). Use full for the complete reply and diagnostics. Use note to explain an overrun.",
            json!({"id": job, "note": string, "full": {"type": "boolean", "default": false}}),
            &["id"],
        ),
        tool(
            "job_review_diff",
            "Leader only. Read the full diff of the commit waiting for your review, or of a landed job. The response contains the receipt required by job_review_approve and job_mark_reviewed.",
            json!({"id": job}),
            &["id"],
        ),
        tool(
            "job_mark_reviewed",
            "Leader only. Mark a job you reviewed, before or after it landed, with the receipt from job_review_diff. It approves and lands nothing; the user's own mark is separate.",
            json!({"id": job, "receipt": string}),
            &["id", "receipt"],
        ),
        tool(
            "job_review_approve",
            "Leader only. Approve the commit from job_review_diff with its receipt and your reason. The approved job enters the merge queue and the call returns at once; a notice follows when it lands or stops.",
            json!({"id": job, "receipt": string, "reason": string}),
            &["id", "receipt", "reason"],
        ),
        tool(
            "job_review_send_back",
            "Leader only. Resume a job waiting for review in the same checkout and session with your note, in its chair if that is free. The call returns at once; a notice follows when the job is back in review or stops.",
            json!({"id": job, "note": string}),
            &["id", "note"],
        ),
        tool(
            "job_review_reject",
            "Leader only. Reject the changes with a reason, free the chair and leave saved work. The reply's next_steps lists what to do next.",
            json!({"id": job, "reason": string}),
            &["id", "reason"],
        ),
        tool(
            "inbox",
            "Leader only. Read the room's events you have not received yet: jobs that finished, were blocked, failed or were cancelled, handoffs, and spend warnings. Spend warnings are grouped by account within each page. Each event is delivered once, across restarts too; jobs whose result you already read are listed by ID only. Read a job's full result with job_result.",
            json!({"limit": {"type": "integer", "minimum": 1, "maximum": MAX_INBOX_EVENTS, "default": DEFAULT_INBOX_EVENTS}}),
            &[],
        ),
        tool(
            "readmail",
            "Leader only. Read your unread mail: the job, spend and other notices roomia put in your mailbox, in order, then they count as read. Replies `no mail` when there is none. Run it when a notice says `mail N`. While mail is unread, every other tool except job_cancel returns the mail first instead of running; mail that only holds provisional results comes with the reply of a call that does run.",
            json!({}),
            &[],
        ),
        tool(
            "awaitmail",
            "Leader only. Wait up to 30 seconds for unread mail. Returns `mail N` immediately if mail is pending, or `no mail` on timeout. Run readmail to read it.",
            json!({}),
            &[],
        ),
        tool(
            "meeting_answer",
            "Leader only. Answer a meeting question that came in your mail. Pass the request id and your answer as the one JSON object the question shows.",
            json!({"request": string, "answer": {"type": "object"}}),
            &["request", "answer"],
        ),
        tool(
            "job_cancel",
            "Cancel a queued or running job.",
            json!({"id": job}),
            &["id"],
        ),
        tool(
            "job_salvage",
            "Leader only. Save the work of a job that failed, timed out or hit a limit: seal its kept checkout and send it through the merge queue and its tests like a finished job. Its partial reply becomes the job's reply. To let the agent finish instead, call_agent with continue set to the job ID.",
            json!({"id": job}),
            &["id"],
        ),
        tool(
            "merge_close",
            "Leader only. Close a parked or blocked job as accepted without landing anything, with the reason recorded in its merge outcome. For a job whose branch adds nothing or whose work is not wanted.",
            json!({"id": job, "reason": {"type": "string", "description": "Why nothing needs to land."}}),
            &["id", "reason"],
        ),
        tool(
            "merge_ack",
            "Leader only. Acknowledge a job whose work landed outside the merge queue (room_status merge_queue.landed_outside), with a short note. The app and room_status stop listing it; roomia status --all still does. Set job to the ID of a job you fixed by hand (the landing must be a hand landing): it is closed as accepted, frees its chair, shows once in unread results, and its note gets your note and the hand-made diff.",
            json!({"id": job, "note": {"type": "string", "description": "Short note: why the landing is fine."}, "job": job}),
            &["id", "note"],
        ),
        tool(
            "job_continue",
            "Leader only. Resume the session of a job that failed, timed out or hit a limit, telling the agent where it was cut off, so it finishes instead of starting over. Runs as call_agent with continue set to the job ID (same checks, quota and chairs); other call_agent arguments such as background or effort pass through. A job in its own checkout starts from the room branch: for a job stopped at a limit pass from_saved set to its ID, otherwise job_salvage first if the agent should see its earlier edits.",
            json!({"id": job, "task": {"type": "string", "description": "Extra instructions after the cut-off note."}, "from_saved": {"type": "string", "description": "Start the checkout from this job's saved work (usually the same ID)."}, "background": {"type": "boolean", "description": "As in call_agent, return once the job starts by default. Pass false to wait unless the client requires background calls."}, "effort": string, "preset": preset, "max_context": max_context, "fresh": fresh, "plan": string, "reason": string, "access": {"type": "object", "description": "As in call_agent. Omit to keep the job's own declaration; a junior or senior job that declared none needs it.", "properties": {"edit": {"type": "array", "items": string}, "move": {"type": "array", "items": string}, "read": {"type": "array", "items": string}}}, "dry_run": {"type": "boolean"}}),
            &["id"],
        ),
        tool(
            "job_dismiss",
            "Leader only. Clear a finished job from unread results. In auto mode, the job line follows its usual timer. \
             Set dismiss = \"leader\" under [statusline] to remove the job line immediately.",
            json!({"id": job}),
            &["id"],
        ),
        json!({
            "name": "handoff_done",
            "description": "Leader only. Mark the requested leader handoff ready after writing it and clearing unread finished jobs.",
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false},
        }),
        tool(
            "route",
            "Preview which agent would take a task without calling any; use call_agent to actually delegate. Each ranked agent carries a defaults object: the model and effort a call gets by default, the agent's default and highest role, and that role's token and time budget.",
            json!({"task": string, "kind": kind, "session_hours": session, "reason": reason}),
            &["task"],
        ),
        tool(
            "plan",
            "Propose a split of a goal over files or folders into tasks that touch different paths, with an agent and estimate each (no model call, nothing dispatched; advisory, so ask again or link a direct call to a task). With id instead, show where that plan's tasks stand.",
            json!({"goal": string, "paths": {"type": "array", "items": string, "minItems": 1, "maxItems": roomia_core::plan::MAX_PATHS}, "kind": kind, "max_tasks": {"type": "integer", "minimum": 1, "maximum": roomia_core::plan::MAX_TASKS, "description": "Default: the room's chairs."}, "id": string}),
            &[],
        ),
        tool(
            "plan_dispatch",
            "Start a plan's ready tasks as background jobs, each in its own checkout landing through the merge queue. Call again after earlier tasks land to start the ones ordered after them.",
            json!({"id": string, "tasks": {"type": "array", "items": {"type": "integer", "minimum": 1}, "description": "Only these task numbers."}, "agents": {"type": "object", "additionalProperties": agent, "description": "Task number to agent, replacing the proposal."}}),
            &["id"],
        ),
        tool(
            "quota",
            "Read quota usage and reset times.",
            json!({"agent": agent, "refresh": {"type": "boolean", "description": "Refresh readings 30 minutes old or more. A Claude account gets a minimal paid call (one word, no context), which spends tokens; a Codex account is asked through its CLI app-server, which spends none. Use only when a stale reading matters. Not supported for other agents except agy, which refreshes on its own."}}),
            &[],
        ),
        tool(
            "append_minutes",
            "Append an entry to the room minutes.",
            json!({"author": string, "text": string}),
            &["author", "text"],
        ),
        tool(
            "write_board",
            "Replace the room board.",
            json!({"text": string}),
            &["text"],
        ),
        tool(
            "open_command",
            "Get the shell command to resume an agent interactively. For Claude and Codex use call_agent with continue set to the job ID.",
            json!({"agent": agent}),
            &["agent"],
        ),
        tool(
            "profile_change",
            "Leader only. Change a room setting that the room's profile marks 'leader may change' (room_status profile.leader_may_change). The change is logged with what, when, why and who, and the room still follows its profile. A fixed setting is refused with the reason; quota, trust and commit or push permission are never changeable.",
            json!({"setting": {"type": "string", "description": "Such as room.chairs or routing.claude.weight."}, "value": {"description": "The new value: a number, boolean, string or array."}, "reason": {"type": "string", "description": "Why, in one line. Kept in the change log."}}),
            &["setting", "value", "reason"],
        ),
        tool(
            "session_note",
            "Leader only. Write this leader session's note in the room's vault: what happened since the previous note. Roomia adds the number, dates, leader, run and the jobs this run dispatched. Give at least one section. Returns the note's path.",
            json!({"asked": {"type": "string", "description": "What the person asked."}, "done": {"type": "string", "description": "What was done and why."}, "went_wrong": {"type": "string", "description": "What went wrong, the leader's own mistakes included."}, "learned": {"type": "string", "description": "What was learned."}, "decisions": {"type": "string", "description": "Decisions taken, with the alternative rejected."}, "left": {"type": "string", "description": "What is left pending."}}),
            &[],
        ),
        tool(
            "vault_find",
            "Find the vault notes a term names or contains (a note, path, alias or word). Returns at most 600 bytes of pointers.",
            json!({"term": {"type": "string", "description": "What to look up."}}),
            &["term"],
        ),
        tool(
            "vault_log",
            "List the sessions in the vault's log, newest first, optionally filtered.",
            json!({"agent": {"type": "string", "description": "Agent id, account or leader of the session."}, "about": {"type": "string", "description": "A note name or any form of it (path, alias, term)."}, "outcome": string, "since": {"type": "string", "description": "YYYY-MM-DD; sessions started on or after it."}}),
            &[],
        ),
    ]
}
