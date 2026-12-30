use roomia_core::leaders::{WakeClass, wake_class};
use roomia_i18n::t;

use crate::state::wake::DeliveryStage;

pub fn remove_from_layout() -> &'static str {
    t("center.remove_from_layout", "Remove from layout")
}
pub fn end_session() -> &'static str {
    t("center.end_session", "End session")
}
pub fn one_chair_working() -> &'static str {
    t("center.one_chair_working", "1 chair is working")
}
pub fn chairs_working(count: usize) -> String {
    t("center.chairs_working", "{count} chairs are working").replace("{count}", &count.to_string())
}
pub fn end_session_warning(chairs: &str) -> String {
    t(
        "center.end_session_warning",
        "{chairs}. Ending the session can interrupt inline jobs. Detached jobs keep running.",
    )
    .replace("{chairs}", chairs)
}
pub fn chairs_meta(name: &str, total: usize, busy: usize) -> String {
    t(
        "center.chairs_meta",
        "{name} · {total} chairs · {busy} working",
    )
    .replace("{name}", name)
    .replace("{total}", &total.to_string())
    .replace("{busy}", &busy.to_string())
}
pub fn chairs_waiting_review(count: usize) -> String {
    t(
        "center.chairs_waiting_review",
        "{count} waiting for leader review",
    )
    .replace("{count}", &count.to_string())
}
pub fn chairs_testing(count: usize) -> String {
    t("center.chairs_testing", "{count} testing").replace("{count}", &count.to_string())
}
pub fn open_chairs() -> &'static str {
    t("center.open_chairs", "Open chairs")
}
pub fn collapse_chairs() -> &'static str {
    t("center.collapse_chairs", "Collapse chairs")
}
pub fn expand_leader() -> &'static str {
    t("center.expand_leader", "Expand leader")
}
pub fn rail_working(count: usize) -> String {
    t("center.rail_working", "{count} working").replace("{count}", &count.to_string())
}
pub fn drop_open_room() -> &'static str {
    t("center.drop_open_room", "Open room")
}
pub fn drop_split_left() -> &'static str {
    t("center.drop_split_left", "Split left")
}
pub fn drop_split_right() -> &'static str {
    t("center.drop_split_right", "Split right")
}
pub fn drop_above() -> &'static str {
    t("center.drop_above", "Above")
}
pub fn drop_below() -> &'static str {
    t("center.drop_below", "Below")
}
pub fn leader_process_unknown() -> &'static str {
    t(
        "center.leader_process_unknown",
        "The leader’s terminal process is unknown.",
    )
}
pub fn restore_pane(name: &str) -> String {
    t("center.restore_pane", "Restore {name}").replace("{name}", name)
}
pub fn restore_pane_full(name: &str) -> String {
    t(
        "center.restore_pane_full",
        "Close or minimize a pane to restore {name}",
    )
    .replace("{name}", name)
}
pub fn merge_queue() -> &'static str {
    t("center.merge_queue", "Merge queue")
}
pub fn switch_leader() -> &'static str {
    t("center.switch_leader", "Switch leader")
}
pub fn no_room_selected() -> &'static str {
    t("center.no_room_selected", "No room selected")
}
pub fn no_room_hint() -> &'static str {
    t(
        "center.no_room_hint",
        "Click a room in the sidebar to see it here.",
    )
}
pub fn no_rooms_hint() -> &'static str {
    t(
        "center.no_rooms_hint",
        "Create a room for a project folder, or open one you already have.",
    )
}
pub fn no_leader_set() -> &'static str {
    t("center.no_leader_set", "no leader set")
}
pub fn leader_unreadable() -> &'static str {
    t("center.leader_unreadable", "leader setting unreadable")
}
pub fn busy_pill(count: usize) -> String {
    t("center.busy_pill", "{count} busy").replace("{count}", &count.to_string())
}
pub fn leader_running_elsewhere() -> &'static str {
    t(
        "center.leader_running_elsewhere",
        "leader running elsewhere",
    )
}
pub fn idle_mail() -> &'static str {
    t("center.idle_mail", "idle, unread mail")
}
pub fn idle_mail_tip() -> &'static str {
    t(
        "center.idle_mail_tip",
        "The leader’s terminal is quiet and its mail is unread. Type in the terminal to ask it to read the mail.",
    )
}
pub fn wake_pending() -> &'static str {
    t("center.wake_pending", "wake pending")
}
pub fn wake_failed() -> &'static str {
    t("center.wake_failed", "wake failed")
}
pub fn wake_unavailable() -> &'static str {
    t("center.wake_unavailable", "wake unavailable")
}
pub fn wake_failed_tip(reason: &str) -> String {
    t(
        "center.wake_failed_tip",
        "Mail is waiting and the leader could not be woken: {reason}",
    )
    .replace("{reason}", reason)
}
/// Tooltip of the leader's status line: how this leader is woken and how far the newest
/// wake got. Only Codex and OpenCode wakes are sent, and so tracked, by the app.
pub fn wake_tip(program: &str, unavailable: bool, delivery: Option<DeliveryStage>) -> String {
    let (mechanism, tracked) = match (program, wake_class(program)) {
        _ if unavailable => (t("center.wake_via_none", "none"), false),
        ("codex", _) => (t("center.wake_via_codex", "codex queue"), true),
        ("opencode", _) => (t("center.wake_via_opencode", "OpenCode server"), true),
        ("claude", _) => (
            t(
                "center.wake_via_claude",
                "Claude Code job channel, if enabled",
            ),
            false,
        ),
        (_, WakeClass::Recurring) => (
            t("center.wake_via_shell", "the leader’s background mail wait"),
            false,
        ),
        (_, WakeClass::CompletionBased) => (
            t(
                "center.wake_via_subagent",
                "the leader’s background subagent",
            ),
            false,
        ),
        _ => (t("center.wake_via_none", "none"), false),
    };
    if !tracked {
        return t(
            "center.wake_tip_untracked",
            "Wake: {mechanism}. The app does not track its delivery.",
        )
        .replace("{mechanism}", mechanism);
    }
    let state = match delivery {
        None => t("center.wake_delivery_none", "nothing sent yet"),
        Some(DeliveryStage::Queued) => t("center.wake_delivery_queued", "queued, not sent"),
        Some(DeliveryStage::Requested) => {
            t("center.wake_delivery_requested", "requested, not confirmed")
        }
        Some(DeliveryStage::Confirmed) => t("center.wake_delivery_confirmed", "confirmed"),
        Some(DeliveryStage::Consumed) => t("center.wake_delivery_consumed", "consumed"),
        Some(DeliveryStage::Failed) => t("center.wake_delivery_failed", "failed"),
    };
    t(
        "center.wake_tip",
        "Wake: {mechanism}. Last delivery: {state}.",
    )
    .replace("{mechanism}", mechanism)
    .replace("{state}", state)
}
pub fn leader_exit(exit: &str) -> String {
    t("center.leader_exit", "leader {exit}").replace("{exit}", exit)
}
pub fn no_live_jobs() -> &'static str {
    t("center.no_live_jobs", "no live jobs")
}
pub fn minimize_pane() -> &'static str {
    t("center.minimize_pane", "Minimize pane")
}
pub fn close_pane() -> &'static str {
    t("center.close_pane", "Close pane")
}
pub fn last_pane_stays_open() -> &'static str {
    t("center.last_pane_stays_open", "The last pane stays open")
}
pub fn reading_room() -> &'static str {
    t("center.reading_room", "Reading the room...")
}
pub fn room_unreadable() -> &'static str {
    t("center.room_unreadable", "Could not read the room:")
}
pub fn restart_if_updated() -> &'static str {
    t(
        "center.restart_if_updated",
        "If Roomia was just updated, restart the app.",
    )
}
pub fn ending_session() -> &'static str {
    t("center.ending_session", "Ending session…")
}
pub fn handoff_timed_out() -> &'static str {
    t("center.handoff_timed_out", "No handoff yet")
}
pub fn switching_leader() -> &'static str {
    t("center.switching_leader", "Switching leader...")
}
pub fn switch_leader_failed() -> &'static str {
    t("center.switch_leader_failed", "Could not switch leader")
}
pub fn waiting_handoff(account: &str) -> String {
    t(
        "center.waiting_handoff",
        "Waiting for {account}'s handoff...",
    )
    .replace("{account}", account)
}
pub fn cancel() -> &'static str {
    t("center.cancel", "Cancel")
}
pub fn switch_now() -> &'static str {
    t("center.switch_now", "Switch now")
}
pub fn switch_leader_of(name: &str) -> String {
    t("center.switch_leader_of", "Switch leader of {name}").replace("{name}", name)
}
pub fn provider_default() -> &'static str {
    t("center.provider_default", "provider default")
}
pub fn current_leader() -> &'static str {
    t("center.current_leader", "current")
}
pub fn switch_leader_help() -> &'static str {
    t(
        "center.switch_leader_help",
        "The current leader writes the handoff, then the new leader starts with it already read.",
    )
}
pub fn leader_configured(account: &str, program: &str) -> String {
    t(
        "center.leader_configured",
        "{account} ({program}), from the room settings",
    )
    .replace("{account}", account)
    .replace("{program}", program)
}
pub fn leader_none_settings() -> &'static str {
    t(
        "center.leader_none_settings",
        "none set in the room settings",
    )
}
pub fn leader_problem(problem: &str) -> String {
    t("center.leader_problem", "unreadable: {problem}").replace("{problem}", problem)
}
pub fn not_read() -> &'static str {
    t("center.not_read", "Not read")
}
pub fn fact_workspace() -> &'static str {
    t("center.fact_workspace", "Workspace")
}
pub fn fact_room_folder() -> &'static str {
    t("center.fact_room_folder", "Room folder")
}
pub fn fact_leader() -> &'static str {
    t("center.fact_leader", "Leader")
}
pub fn fact_profile() -> &'static str {
    t("center.fact_profile", "Profile")
}
pub fn none() -> &'static str {
    t("center.none", "none")
}
pub fn fact_trusted() -> &'static str {
    t("center.fact_trusted", "Trusted")
}
pub fn yes() -> &'static str {
    t("center.yes", "yes")
}
pub fn no() -> &'static str {
    t("center.no", "no")
}
pub fn fact_chairs() -> &'static str {
    t("center.fact_chairs", "Chairs")
}
pub fn fact_leader_session() -> &'static str {
    t("center.fact_leader_session", "Leader session")
}
pub fn fact_leader_today() -> &'static str {
    t("center.fact_leader_today", "Active today")
}
pub fn fact_leader_week() -> &'static str {
    t("center.fact_leader_week", "Active 7 days")
}
pub fn fact_leader_tokens() -> &'static str {
    t("center.fact_leader_tokens", "Leader tokens")
}
pub fn claude_code_only() -> &'static str {
    t("center.claude_code_only", "Claude Code only")
}
pub fn leader_tokens(input: &str, cached: &str, output: &str) -> String {
    t(
        "center.leader_tokens",
        "{input} in · {cached} cached · {output} out",
    )
    .replace("{input}", input)
    .replace("{cached}", cached)
    .replace("{output}", output)
}
pub fn chairs_busy_of_total(busy: usize, total: usize) -> String {
    t("center.chairs_busy_of_total", "{busy} of {total} busy")
        .replace("{busy}", &busy.to_string())
        .replace("{total}", &total.to_string())
}
pub fn no_unfinished_jobs() -> &'static str {
    t("center.no_unfinished_jobs", "No unfinished jobs.")
}
pub fn unfinished_jobs(count: usize) -> String {
    t("center.unfinished_jobs", "Unfinished jobs ({count})").replace("{count}", &count.to_string())
}
pub fn unread_suffix(count: usize) -> String {
    t("center.unread_suffix", " · {count} unread").replace("{count}", &count.to_string())
}
pub fn no_chairs_configured() -> &'static str {
    t(
        "center.no_chairs_configured",
        "This room has no chairs configured.",
    )
}
pub fn select_room_chairs() -> &'static str {
    t(
        "center.select_room_chairs",
        "Select a room to see its chairs.",
    )
}
pub fn chair_number(number: usize) -> String {
    t("center.chair_number", "chair {number}").replace("{number}", &number.to_string())
}
pub fn chair_available() -> &'static str {
    t("center.chair_available", "Available")
}
pub fn chair_free() -> &'static str {
    t("center.chair_free", "free")
}
pub fn freeing_chair() -> &'static str {
    t("center.freeing_chair", "freeing the chair…")
}
pub fn cancelling() -> &'static str {
    t("center.cancelling", "cancelling…")
}
pub fn cancel_job_tip() -> &'static str {
    t("center.cancel_job_tip", "Cancel this job")
}
pub fn clear_chair_tip() -> &'static str {
    t("center.clear_chair_tip", "Clear this result from the chair")
}
pub fn cancel_job_question() -> &'static str {
    t("center.cancel_job_question", "Cancel this job?")
}
pub fn cancel_job_button() -> &'static str {
    t("center.cancel_job_button", "Cancel job")
}
pub fn keep_job_button() -> &'static str {
    t("center.keep_job_button", "Keep")
}
pub fn waiting_for_data() -> &'static str {
    t("center.waiting_for_data", "waiting for data")
}

#[cfg(test)]
mod pane_tests {
    use super::super::words;
    use crate::state::wake::DeliveryStage;

    #[test]
    fn wake_tip_names_the_mechanism_and_only_the_states_the_app_tracks() {
        assert_eq!(
            words::wake_tip("codex", false, None),
            "Wake: codex queue. Last delivery: nothing sent yet."
        );
        for (stage, state) in [
            (DeliveryStage::Requested, "requested, not confirmed"),
            (DeliveryStage::Confirmed, "confirmed"),
            (DeliveryStage::Consumed, "consumed"),
        ] {
            assert_eq!(
                words::wake_tip("opencode", false, Some(stage)),
                format!("Wake: OpenCode server. Last delivery: {state}.")
            );
        }
        assert_eq!(
            words::wake_tip("claude", false, None),
            "Wake: Claude Code job channel, if enabled. The app does not track its delivery."
        );
        assert_eq!(
            words::wake_tip("opencode", true, None),
            "Wake: none. The app does not track its delivery."
        );
    }
}
