//! Agent identities and the status colour used by chair icons.

use super::{jobs, room::JobState};
use crate::theme::{Color, Theme};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentIcon {
    Claude,
    Codex,
    Agy,
    OpenCode,
    Copilot,
    Cursor,
    Devin,
    Local,
    Generic,
}

pub fn agent_icon(program: &str) -> AgentIcon {
    match program.to_ascii_lowercase().as_str() {
        "claude" => AgentIcon::Claude,
        "codex" => AgentIcon::Codex,
        "agy" => AgentIcon::Agy,
        "opencode" => AgentIcon::OpenCode,
        "copilot" => AgentIcon::Copilot,
        "cursor" => AgentIcon::Cursor,
        "devin" => AgentIcon::Devin,
        "local" => AgentIcon::Local,
        _ => AgentIcon::Generic,
    }
}

pub fn chair_icon(
    program: Option<&str>,
    state: Option<JobState>,
    theme: &Theme,
) -> (AgentIcon, Color) {
    let Some(program) = program else {
        return (AgentIcon::Generic, theme.colors.neutral);
    };
    let color = match state {
        Some(JobState::Finished(status)) => jobs::Dot::of(status).color(theme),
        Some(state) => jobs::state_colors(theme, state).0,
        None => theme.colors.neutral,
    };
    (agent_icon(program), color)
}

#[cfg(test)]
mod tests {
    use roomia_core::jobs::Status;

    use super::*;

    #[test]
    fn maps_each_supported_agent_to_a_distinct_icon() {
        let mapped = [
            ("claude", AgentIcon::Claude),
            ("codex", AgentIcon::Codex),
            ("agy", AgentIcon::Agy),
            ("opencode", AgentIcon::OpenCode),
            ("copilot", AgentIcon::Copilot),
            ("cursor", AgentIcon::Cursor),
            ("devin", AgentIcon::Devin),
            ("local", AgentIcon::Local),
        ];
        for (program, expected) in mapped {
            assert_eq!(agent_icon(program), expected);
        }
        assert_eq!(agent_icon("CLAUDE"), AgentIcon::Claude);
        assert_eq!(agent_icon("unknown"), AgentIcon::Generic);
    }

    #[test]
    fn chair_icons_keep_the_agent_and_follow_job_state_colours() {
        let theme = Theme::default();
        assert_eq!(
            chair_icon(None, None, &theme),
            (AgentIcon::Generic, theme.colors.neutral)
        );
        assert_eq!(
            chair_icon(
                Some("claude"),
                Some(JobState::Finished(Status::Done)),
                &theme
            ),
            (AgentIcon::Claude, theme.colors.good)
        );
        assert_eq!(
            chair_icon(
                Some("codex"),
                Some(JobState::Finished(Status::Failed)),
                &theme
            ),
            (AgentIcon::Codex, theme.colors.bad)
        );
        assert_eq!(
            chair_icon(Some("agy"), Some(JobState::Working), &theme),
            (
                AgentIcon::Agy,
                jobs::state_colors(&theme, JobState::Working).0
            )
        );
    }
}
