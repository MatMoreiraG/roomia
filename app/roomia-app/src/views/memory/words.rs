use roomia_i18n::t;

use crate::state::memory::thousands;

pub fn title() -> &'static str {
    t("memory.title", "Memory")
}
pub fn view_notes() -> &'static str {
    t("memory.view_notes", "Notes")
}
pub fn view_bulletin() -> &'static str {
    t("memory.view_bulletin", "Bulletin")
}
pub fn view_graph() -> &'static str {
    t("memory.view_graph", "Graph")
}
pub fn view_wiki() -> &'static str {
    t("memory.view_wiki", "Wiki")
}
pub fn list() -> &'static str {
    t("memory.list", "List")
}
pub fn new_note() -> &'static str {
    t("memory.new_note", "New note")
}
pub fn new_note_disabled_tip() -> &'static str {
    t(
        "memory.new_note_disabled_tip",
        "Save or close the current editor first.",
    )
}
pub fn note_title_placeholder() -> &'static str {
    t("memory.note_title_placeholder", "Title of the new note")
}
pub fn note_title_hint() -> &'static str {
    t(
        "memory.note_title_hint",
        "Enter creates the note, Esc cancels.",
    )
}
pub fn reading_vault() -> &'static str {
    t("memory.reading_vault", "Reading vault…")
}
pub fn copy_path() -> &'static str {
    t("memory.copy_path", "Copy path")
}
pub fn close() -> &'static str {
    t("memory.close", "Close")
}
pub fn vault_actions() -> &'static str {
    t("memory.vault_actions", "Vault actions")
}
pub fn open_obsidian() -> &'static str {
    t("memory.open_obsidian", "Open this vault in Obsidian")
}
pub fn obsidian_not_installed() -> &'static str {
    t(
        "memory.obsidian_not_installed",
        "Obsidian is not installed.",
    )
}
pub fn update_summaries() -> &'static str {
    t("memory.update_summaries", "Update summaries")
}
pub fn update_notes() -> &'static str {
    t("memory.update_notes", "Update notes")
}
pub fn verify_notes() -> &'static str {
    t("memory.verify_notes", "Verify notes")
}
pub fn about_summaries() -> &'static str {
    t(
        "memory.about_summaries",
        "Roomia writes one page per day and one per agent from your past sessions. Nothing is sent to an AI and your notes are not changed.",
    )
}
pub fn about_update_notes() -> &'static str {
    t(
        "memory.about_update_notes",
        "Each note describes a part of your code. When the code changes, the note gets old. An AI reads the code and writes these notes again.",
    )
}
pub fn about_verify_notes() -> &'static str {
    t(
        "memory.about_verify_notes",
        "A second AI compares notes with the code. It checks a sample: every decision and about one in ten of the other notes. A good note is marked as verified. A wrong one goes back to be written again.",
    )
}
pub fn day_pages() -> &'static str {
    t("memory.day_pages", "Day pages")
}
pub fn agent_pages() -> &'static str {
    t("memory.agent_pages", "Agent pages")
}
pub fn page_count(count: usize) -> String {
    match count {
        1 => t("memory.page_count_one", "1 page").to_owned(),
        _ => t("memory.page_count", "{count} pages").replace("{count}", &thousands(count as u64)),
    }
}
pub fn empty_notes() -> &'static str {
    t("memory.empty_notes", "Empty notes")
}
pub fn code_changed_notes() -> &'static str {
    t("memory.code_changed_notes", "Notes whose code changed")
}
pub fn note_count(count: usize) -> String {
    match count {
        1 => t("memory.note_count_one", "1 note").to_owned(),
        _ => t("memory.note_count", "{count} notes").replace("{count}", &thousands(count as u64)),
    }
}
pub fn how_many() -> &'static str {
    t("memory.how_many", "How many")
}
pub fn count_all(count: usize) -> String {
    t("memory.count_all", "All {count}").replace("{count}", &thousands(count as u64))
}
pub fn count_oldest(count: usize) -> String {
    t("memory.count_oldest", "The {count} oldest").replace("{count}", &thousands(count as u64))
}
pub fn count_none() -> &'static str {
    t("memory.count_none", "None")
}
pub fn written_by() -> &'static str {
    t("memory.written_by", "Written by")
}
pub fn checked_by() -> &'static str {
    t("memory.checked_by", "Checked by")
}
pub fn choose_checker() -> &'static str {
    t("memory.choose_checker", "Choose who checks")
}
pub fn about_tokens(tokens: &str) -> String {
    t("memory.about_tokens", "About {tokens} tokens").replace("{tokens}", tokens)
}
pub fn about_tokens_over_budget(tokens: &str, left: &str) -> String {
    t(
        "memory.about_tokens_over_budget",
        "About {tokens} tokens, over today's budget ({left} left)",
    )
    .replace("{tokens}", tokens)
    .replace("{left}", left)
}
pub fn no_budget_for_a_note(left: &str) -> String {
    t(
        "memory.no_budget_for_a_note",
        "Today's token budget has no room for a note ({left} left).",
    )
    .replace("{left}", left)
}
pub fn never_checked() -> &'static str {
    t("memory.never_checked", "Never checked")
}
pub fn changed_since_check() -> &'static str {
    t("memory.changed_since_check", "Changed since the last check")
}
pub fn select_category() -> &'static str {
    t("memory.select_category", "Select at least one category.")
}
pub fn free() -> &'static str {
    t("memory.free", "Free")
}
pub fn start_rebuild() -> &'static str {
    t("memory.start_rebuild", "Rebuild")
}
pub fn rebuilding_summaries() -> &'static str {
    t("memory.rebuilding_summaries", "Rebuilding summary pages…")
}
pub fn nothing_to_rebuild() -> &'static str {
    t("memory.nothing_to_rebuild", "Nothing to rebuild")
}
pub fn start_writing() -> &'static str {
    t("memory.start_writing", "Start writing")
}
pub fn start_checking() -> &'static str {
    t("memory.start_checking", "Start checking")
}
pub fn computing_plan() -> &'static str {
    t(
        "memory.computing_plan",
        "Computing the plan (no agent is called)...",
    )
}
pub fn refresh_needs_setup() -> &'static str {
    t(
        "memory.refresh_needs_setup",
        "This room has no file inventory. Building it also updates the generated parts of your notes. No agent is called.",
    )
}
pub fn build_notes() -> &'static str {
    t("memory.build_notes", "Build and show plan")
}
pub fn refreshing_progress(done: &str, count: &str) -> String {
    t(
        "memory.refreshing_progress",
        "Refreshing: {done} of {count} notes done",
    )
    .replace("{done}", done)
    .replace("{count}", count)
}
pub fn tokens_spent(tokens: &str) -> String {
    t("memory.tokens_spent", "{tokens} tokens spent so far").replace("{tokens}", tokens)
}
pub fn nothing_to_refresh() -> &'static str {
    t("memory.nothing_to_refresh", "Nothing to refresh")
}
pub fn cancel() -> &'static str {
    t("memory.cancel", "Cancel")
}
pub fn no_vault_route_agent() -> &'static str {
    t(
        "memory.no_vault_route_agent",
        "No agent lists routes = [\"vault\"] in routing.toml",
    )
}
pub fn all() -> &'static str {
    t("memory.all", "All")
}
pub fn anchor_lost() -> &'static str {
    t(
        "memory.stale_anchor_lost",
        "anchor lost: the code it points to is gone",
    )
}
pub fn staleness_unknown() -> &'static str {
    t(
        "memory.stale_unknown",
        "unknown: nothing to compare its code with",
    )
}
pub fn not_tied_to_code() -> &'static str {
    t(
        "memory.not_tied_to_code",
        "not tied to code, nothing checks it",
    )
}
pub fn reviewing_progress(done: &str, count: &str) -> String {
    t(
        "memory.reviewing_progress",
        "Reviewing: {done} of {count} notes reviewed",
    )
    .replace("{done}", done)
    .replace("{count}", count)
}
pub fn nothing_to_review() -> &'static str {
    t("memory.nothing_to_review", "Nothing to review")
}
pub fn agent_no_quota(agent: &str) -> String {
    t("memory.agent_no_quota", "{agent} (no quota)").replace("{agent}", agent)
}
pub fn agent_leader_suffix() -> &'static str {
    t("memory.agent_leader_suffix", " (leader)")
}
pub fn model_cli_default() -> &'static str {
    t("memory.model_cli_default", "CLI default")
}
pub fn writer_routed() -> &'static str {
    t("memory.writer_routed", "Automatic")
}
pub fn no_reviewer_agent() -> &'static str {
    t(
        "memory.no_reviewer_agent",
        "No installed, enabled agent to review with",
    )
}
pub fn model() -> &'static str {
    t("memory.model", "Model:")
}
pub fn find_note_placeholder() -> &'static str {
    t("memory.find_note_placeholder", "Find a note")
}
pub fn recent_notes() -> &'static str {
    t("memory.recent_notes", "Recent notes")
}
pub fn no_notes_opened() -> &'static str {
    t("memory.no_notes_opened", "No notes opened yet.")
}
pub fn no_note_matches() -> &'static str {
    t("memory.no_note_matches", "No note matches.")
}
pub fn missing_notes() -> &'static str {
    t("memory.missing_notes", "Missing notes")
}
pub fn missing_note_detail(count: &dyn std::fmt::Display) -> String {
    t(
        "memory.missing_note_detail",
        "linked from {count} notes, no note explains it",
    )
    .replace("{count}", &count.to_string())
}
pub fn search_notes_placeholder() -> &'static str {
    t("memory.search_notes_placeholder", "Search notes")
}
pub fn searching_bodies() -> &'static str {
    t("memory.searching_bodies", "Searching note bodies…")
}
pub fn filter_about_placeholder() -> &'static str {
    t(
        "memory.filter_about_placeholder",
        "Filter about (file, concept, term)…",
    )
}
pub fn agent_label() -> &'static str {
    t("memory.agent_label", "Agent:")
}
pub fn outcome_label() -> &'static str {
    t("memory.outcome_label", "Outcome:")
}
pub fn clear() -> &'static str {
    t("memory.clear", "Clear")
}
pub fn no_sessions() -> &'static str {
    t("memory.no_sessions", "No sessions recorded yet.")
}
pub fn no_matching_sessions() -> &'static str {
    t(
        "memory.no_matching_sessions",
        "No sessions match these filters.",
    )
}
pub fn select_or_create() -> &'static str {
    t(
        "memory.select_or_create",
        "Select a note or create a new one.",
    )
}
pub fn reading_note() -> &'static str {
    t("memory.reading_note", "Reading note…")
}
pub fn edit_note() -> &'static str {
    t("memory.edit_note", "Edit note")
}
pub fn no_backlinks() -> &'static str {
    t("memory.no_backlinks", "No backlinks.")
}
pub fn back() -> &'static str {
    t("memory.back", "← Back")
}
pub fn unverified() -> &'static str {
    t("memory.unverified", "unverified")
}
pub fn linked_from() -> &'static str {
    t("memory.linked_from", "Linked from")
}
pub fn affects_title() -> &'static str {
    t("memory.affects_title", "What this affects")
}
pub fn affects_title_of(file: &str) -> String {
    t("memory.affects_title_of", "What this affects: {file}").replace("{file}", file)
}
pub fn affects_reading() -> &'static str {
    t("memory.affects_reading", "Reading the project…")
}
pub fn affects_failed(error: &str) -> String {
    t("memory.affects_failed", "Could not be read: {error}").replace("{error}", error)
}
pub fn affects_untied() -> &'static str {
    t(
        "memory.affects_untied",
        "Not tied to code, nothing checks it",
    )
}
pub fn affects_little(lines: Option<usize>) -> String {
    match lines {
        Some(1) => t("memory.affects_little_line", "Changed a little: 1 line").to_owned(),
        Some(count) => t(
            "memory.affects_little_lines",
            "Changed a little: {count} lines",
        )
        .replace("{count}", &count.to_string()),
        None => t("memory.affects_little", "Changed a little").to_owned(),
    }
}
pub fn affects_needs_look(reason: &str) -> String {
    t("memory.affects_needs_look", "Needs a look: {reason}").replace("{reason}", reason)
}
pub fn affects_changed(path: &str, lines: Option<usize>) -> String {
    match lines {
        Some(1) => t("memory.affects_changed_line", "1 line of {path} changed").to_owned(),
        Some(count) => t(
            "memory.affects_changed_lines",
            "{count} lines of {path} changed",
        )
        .replace("{count}", &count.to_string()),
        None => t("memory.affects_changed", "{path} changed").to_owned(),
    }
    .replace("{path}", path)
}
pub fn affects_gone(path: &str) -> String {
    t("memory.affects_gone", "{path} is gone").replace("{path}", path)
}
pub fn affects_unknown(path: &str) -> String {
    t(
        "memory.affects_unknown",
        "nothing to compare {path} with, so changes are not seen",
    )
    .replace("{path}", path)
}
pub fn affects_used_by() -> &'static str {
    t(
        "memory.affects_used_by",
        "Used by (imports only; other kinds of use are not seen)",
    )
}
pub fn affects_further(count: usize) -> String {
    match count {
        1 => t("memory.affects_further_one", "and 1 more file uses those").to_owned(),
        _ => t("memory.affects_further", "and {count} more files use those")
            .replace("{count}", &count.to_string()),
    }
}
pub fn affects_tests() -> &'static str {
    t(
        "memory.affects_tests",
        "Tests that use it (not a coverage measure)",
    )
}
pub fn affects_inside() -> &'static str {
    t("memory.affects_inside", "Inside this file")
}
pub fn affects_command(command: &str) -> String {
    t(
        "memory.affects_command",
        "A job that changes this file is tested with: {command}",
    )
    .replace("{command}", command)
}
pub fn affects_no_command() -> &'static str {
    t(
        "memory.affects_no_command",
        "Test command for a job that changes this file: none found",
    )
}
pub fn affects_untrusted() -> &'static str {
    t(
        "memory.affects_untrusted",
        "The workspace is not trusted, so jobs land without running it",
    )
}
pub fn affects_decisions() -> &'static str {
    t("memory.affects_decisions", "Decisions, rules and problems")
}
pub fn affects_tied() -> &'static str {
    t("memory.affects_tied", "Tied to or linking to this file")
}
pub fn affects_room_rules() -> &'static str {
    t("memory.affects_room_rules", "Room rules (apply everywhere)")
}
pub fn affects_none(what: &str) -> String {
    t("memory.affects_none", "{what}: none found").replace("{what}", what)
}
pub fn affects_none_found() -> &'static str {
    t("memory.affects_none_found", "none found")
}
pub fn saving() -> &'static str {
    t("memory.saving", "Saving…")
}
pub fn save() -> &'static str {
    t("memory.save", "Save")
}
pub fn no_notes_yet() -> &'static str {
    t("memory.no_notes_yet", "No notes yet")
}
pub fn select_room_before_creating() -> &'static str {
    t(
        "memory.select_room_before_creating",
        "Select a room before creating a note.",
    )
}
pub fn mark_wrong() -> &'static str {
    t("memory.mark_wrong", "Mark wrong")
}
pub fn mark_outdated() -> &'static str {
    t("memory.mark_outdated", "Mark outdated")
}
pub fn comment() -> &'static str {
    t("memory.comment", "Comment")
}
pub fn comment_placeholder() -> &'static str {
    t("memory.comment_placeholder", "Write a comment")
}
pub fn comment_saved(comment: &str) -> String {
    t("memory.comment_saved", "Comment saved: {comment}").replace("{comment}", comment)
}
pub fn comment_failed(error: &str) -> String {
    t(
        "memory.comment_failed",
        "Could not save the comment: {error}",
    )
    .replace("{error}", error)
}
pub fn comment_unavailable() -> &'static str {
    t(
        "memory.comment_unavailable",
        "This note does not take comments.",
    )
}
pub fn copy_to_user_note() -> &'static str {
    t("memory.copy_to_user_note", "Copy to user note")
}
pub fn action_unavailable() -> &'static str {
    t(
        "memory.action_unavailable",
        "This action is not available yet.",
    )
}
