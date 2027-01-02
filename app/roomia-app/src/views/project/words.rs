use roomia_i18n::t;

pub fn could_not_attribute_commits(error: &str) -> String {
    t(
        "project.could_not_attribute_commits",
        "Could not attribute commits: {error}",
    )
    .replace("{error}", error)
}
pub fn uncommitted() -> &'static str {
    t("project.uncommitted", "Uncommitted")
}
pub fn unknown_author() -> &'static str {
    t("project.unknown_author", "Unknown author")
}
pub fn age_just_now() -> &'static str {
    t("project.age_just_now", "just now")
}
pub fn age_year_one() -> &'static str {
    t("project.age_year_one", "1 year ago")
}
pub fn age_year_many(count: i64) -> String {
    t("project.age_year_many", "{count} years ago").replace("{count}", &count.to_string())
}
pub fn age_month_one() -> &'static str {
    t("project.age_month_one", "1 month ago")
}
pub fn age_month_many(count: i64) -> String {
    t("project.age_month_many", "{count} months ago").replace("{count}", &count.to_string())
}
pub fn age_day_one() -> &'static str {
    t("project.age_day_one", "1 day ago")
}
pub fn age_day_many(count: i64) -> String {
    t("project.age_day_many", "{count} days ago").replace("{count}", &count.to_string())
}
pub fn age_hour_one() -> &'static str {
    t("project.age_hour_one", "1 hour ago")
}
pub fn age_hour_many(count: i64) -> String {
    t("project.age_hour_many", "{count} hours ago").replace("{count}", &count.to_string())
}
pub fn age_minute_one() -> &'static str {
    t("project.age_minute_one", "1 minute ago")
}
pub fn age_minute_many(count: i64) -> String {
    t("project.age_minute_many", "{count} minutes ago").replace("{count}", &count.to_string())
}
pub fn copied_line(line: u32) -> String {
    t("project.copied_line", "Copied line {line}").replace("{line}", &line.to_string())
}
pub fn copied_path_line(path: &str, line: u32) -> String {
    t("project.copied_path_line", "Copied {path}:{line}")
        .replace("{path}", path)
        .replace("{line}", &line.to_string())
}
pub fn sub_files() -> &'static str {
    t("project.sub_files", "Files")
}
pub fn sub_changes() -> &'static str {
    t("project.sub_changes", "Changes")
}
pub fn sub_issues() -> &'static str {
    t("project.sub_issues", "Issues")
}
pub fn sub_prs() -> &'static str {
    t("project.sub_prs", "PRs")
}
pub fn sub_ci() -> &'static str {
    t("project.sub_ci", "CI")
}
pub fn sub_commits() -> &'static str {
    t("project.sub_commits", "Commits")
}
pub fn back_to_files() -> &'static str {
    t("project.back_to_files", "Back to files")
}
pub fn copy_file() -> &'static str {
    t("project.copy_file", "Copy file")
}
pub fn copy_selection() -> &'static str {
    t("project.copy_selection", "Copy selection")
}
pub fn copied_file(size: &str) -> String {
    t("project.copied_file", "Copied the whole file ({size})").replace("{size}", size)
}
pub fn copied_lines(first: u32, last: u32) -> String {
    t("project.copied_lines", "Copied lines {first}–{last}")
        .replace("{first}", &first.to_string())
        .replace("{last}", &last.to_string())
}
pub fn copy_binary() -> &'static str {
    t("project.copy_binary", "Binary file: nothing was copied")
}
pub fn copy_not_utf8() -> &'static str {
    t("project.copy_not_utf8", "Not UTF-8: nothing was copied")
}
pub fn copy_too_large(size: &str, limit: &str) -> String {
    t(
        "project.copy_too_large",
        "File is {size}, over the {limit} copy limit: nothing was copied",
    )
    .replace("{size}", size)
    .replace("{limit}", limit)
}
pub fn open_file() -> &'static str {
    t("project.open_file", "Open file")
}
pub fn open_in_editor() -> &'static str {
    t("project.open_in_editor", "Open in editor")
}
pub fn mode_code() -> &'static str {
    t("project.mode_code", "Code")
}
pub fn mode_blame() -> &'static str {
    t("project.mode_blame", "Blame")
}
pub fn lines_count(count: &str) -> String {
    t("project.lines_count", "{count} lines").replace("{count}", count)
}
pub fn large_file(size: &str, lines: &str) -> String {
    t(
        "project.large_file",
        "Large file ({size}): showing the first {lines} lines",
    )
    .replace("{size}", size)
    .replace("{lines}", lines)
}
pub fn binary_file() -> &'static str {
    t("project.binary_file", "Binary file")
}
pub fn image_file() -> &'static str {
    t("project.image_file", "Image")
}
pub fn shown_plain(reason: &str) -> String {
    t("project.shown_plain", "shown plain: {reason}").replace("{reason}", reason)
}
pub fn not_utf8() -> &'static str {
    t("project.not_utf8", "not UTF-8")
}
pub fn unknown_date() -> &'static str {
    t("project.unknown_date", "Unknown date")
}
pub fn unpin_job() -> &'static str {
    t("project.unpin_job", "Unpin job")
}
pub fn pin_job() -> &'static str {
    t("project.pin_job", "Pin job")
}
pub fn file_removed() -> &'static str {
    t(
        "project.file_removed",
        "This file was removed outside Roomia. Press Esc to go back.",
    )
}
pub fn file_empty() -> &'static str {
    t("project.file_empty", "This file is empty.")
}
pub fn blaming() -> &'static str {
    t("project.blaming", "Blaming...")
}
pub fn go_to_line(lines: usize) -> String {
    t("project.go_to_line", "Go to line (1–{lines}):").replace("{lines}", &lines.to_string())
}
pub fn binary_file_size(size: &str) -> String {
    t("project.binary_file_size", "Binary file · {size}").replace("{size}", size)
}
pub fn show_in_folder() -> &'static str {
    t("project.show_in_folder", "Show in folder")
}
pub fn image_failed() -> &'static str {
    t("project.image_failed", "This image could not be drawn.")
}
pub fn select_room() -> &'static str {
    t(
        "project.select_room",
        "Select a room to browse its project.",
    )
}
pub fn reading_room() -> &'static str {
    t("project.reading_room", "Reading the room…")
}
pub fn unavailable() -> &'static str {
    t(
        "project.unavailable",
        "Could not read the room's workspace.",
    )
}
pub fn reading_project() -> &'static str {
    t("project.reading_project", "Reading project…")
}
pub fn folder_empty() -> &'static str {
    t(
        "project.folder_empty",
        "This folder is empty. Work done by jobs appears here after it lands.",
    )
}
pub fn find_a_file() -> &'static str {
    t("project.find_a_file", "Find a file")
}
pub fn no_files_match() -> &'static str {
    t("project.no_files_match", "No files match.")
}
pub fn showing_up_to(cap: usize) -> String {
    t("project.showing_up_to", "Showing up to {cap} paths.").replace("{cap}", &cap.to_string())
}
pub fn workspace_unavailable() -> &'static str {
    t(
        "project.workspace_unavailable",
        "The project workspace is unavailable.",
    )
}
pub fn could_not_run_git(error: &str) -> String {
    t("project.could_not_run_git", "Could not run git: {error}").replace("{error}", error)
}
pub fn repo_ahead(count: u64) -> String {
    t("project.repo_ahead", "{count} ahead").replace("{count}", &count.to_string())
}
pub fn repo_behind(count: u64) -> String {
    t("project.repo_behind", "{count} behind").replace("{count}", &count.to_string())
}
pub fn repo_detached() -> &'static str {
    t("project.repo_detached", "Detached HEAD")
}
pub fn repo_empty() -> &'static str {
    t("project.repo_empty", "No commits")
}
pub fn repo_loading() -> &'static str {
    t("project.repo_loading", "Reading repository…")
}
pub fn repo_not_git() -> &'static str {
    t("project.repo_not_git", "Not a Git repository")
}
pub fn repo_unavailable() -> &'static str {
    t("project.repo_unavailable", "Repository unavailable")
}
pub fn repo_upstream_gone() -> &'static str {
    t("project.repo_upstream_gone", "upstream gone")
}
pub fn remotes_branches() -> &'static str {
    t("project.remotes_branches", "Branches")
}
pub fn remotes_fetch() -> &'static str {
    t("project.remotes_fetch", "Fetch")
}
pub fn remotes_push() -> &'static str {
    t("project.remotes_push", "Push")
}
pub fn remotes_close() -> &'static str {
    t("project.remotes_close", "Close")
}
pub fn remotes_working() -> &'static str {
    t("project.remotes_working", "Working…")
}
pub fn remotes_current() -> &'static str {
    t("project.remotes_current", "current")
}
pub fn remotes_switch() -> &'static str {
    t("project.remotes_switch", "Switch")
}
pub fn remotes_create() -> &'static str {
    t("project.remotes_create", "Create branch")
}
pub fn remotes_new_branch() -> &'static str {
    t("project.remotes_new_branch", "New branch name")
}
pub fn remotes_fast_forward() -> &'static str {
    t("project.remotes_fast_forward", "Fast-forward")
}
pub fn remotes_up_to_date() -> &'static str {
    t(
        "project.remotes_up_to_date",
        "Nothing to bring in from the upstream.",
    )
}
pub fn remotes_synced() -> &'static str {
    t("project.remotes_synced", "Branch fast-forwarded.")
}
pub fn remotes_confirm_push() -> &'static str {
    t("project.remotes_confirm_push", "Confirm push")
}
pub fn remotes_pushed() -> &'static str {
    t("project.remotes_pushed", "Push finished.")
}
pub fn remotes_nothing_to_push() -> &'static str {
    t("project.remotes_nothing_to_push", "Nothing to push.")
}
pub fn remotes_new_remote_branch() -> &'static str {
    t(
        "project.remotes_new_remote_branch",
        "This creates the branch on the remote.",
    )
}
pub fn remotes_sets_upstream() -> &'static str {
    t(
        "project.remotes_sets_upstream",
        "It also becomes the branch's upstream.",
    )
}
pub fn remotes_detached() -> &'static str {
    t(
        "project.remotes_detached",
        "HEAD is detached. Switch to a branch with Git first.",
    )
}
pub fn remotes_dirty() -> &'static str {
    t(
        "project.remotes_dirty",
        "The worktree has changes. Commit or stash them first.",
    )
}
pub fn remotes_diverged() -> &'static str {
    t(
        "project.remotes_diverged",
        "The branch and its upstream diverged. Integrate them yourself with Git.",
    )
}
pub fn remotes_more_one() -> &'static str {
    t("project.remotes_more_one", "and 1 more commit")
}
pub fn remotes_more_many(count: usize) -> String {
    t("project.remotes_more_many", "and {count} more commits")
        .replace("{count}", &count.to_string())
}
pub fn remotes_refused(error: &str) -> String {
    t("project.remotes_refused", "Refused: {error}").replace("{error}", error)
}
pub fn remotes_compare(branch: &str, upstream: &str, ahead: u64, behind: u64) -> String {
    t(
        "project.remotes_compare",
        "{branch} and {upstream}: {ahead} ahead, {behind} behind",
    )
    .replace("{branch}", branch)
    .replace("{upstream}", upstream)
    .replace("{ahead}", &ahead.to_string())
    .replace("{behind}", &behind.to_string())
}
pub fn remotes_push_to(branch: &str, remote: &str, destination: &str) -> String {
    t(
        "project.remotes_push_to",
        "Push {branch} to {remote}/{destination}",
    )
    .replace("{branch}", branch)
    .replace("{remote}", remote)
    .replace("{destination}", destination)
}
