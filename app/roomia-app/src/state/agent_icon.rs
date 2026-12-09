//! Agent identities and the status colour used by chair icons.

use super::{
    jobs,
    room::{JobState, program_of},
};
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
    /// Claude's own starburst (the AI's logo, not the Claude Code tool).
    ClaudeAi,
    /// Gemini's own four-point sparkle (the AI's logo, not the Antigravity tool).
    GeminiAi,
}

/// Which logo an agent shows: the CLI/tool's or the AI's own. The Appearance setting
/// `icons.AGENT = "cli" | "ai"` maps to this through [`IconStyle::parse`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IconStyle {
    Cli,
    Ai,
}

// Read by the Appearance settings tab, which is not built yet.
#[allow(dead_code)]
impl IconStyle {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "cli" => Some(Self::Cli),
            "ai" => Some(Self::Ai),
            _ => None,
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::Cli => "cli",
            Self::Ai => "ai",
        }
    }
}

/// The style an agent shows without a setting: the AI's own logo for Claude, Codex and Gemini,
/// the tool's logo for the others.
pub fn default_style(agent: &str) -> IconStyle {
    match program_of(&agent.to_ascii_lowercase()) {
        "claude" | "codex" | "agy" | "gemini" => IconStyle::Ai,
        _ => IconStyle::Cli,
    }
}

/// The icon for an agent instance name (`claude2` is Claude, `gemini` is agy) in `style`.
pub fn agent_icon(agent: &str, style: IconStyle) -> AgentIcon {
    let agent = agent.to_ascii_lowercase();
    match (program_of(&agent), style) {
        ("claude", IconStyle::Ai) => AgentIcon::ClaudeAi,
        ("agy" | "gemini", IconStyle::Ai) => AgentIcon::GeminiAi,
        ("claude", IconStyle::Cli) => AgentIcon::Claude,
        ("codex", _) => AgentIcon::Codex,
        ("agy" | "gemini", IconStyle::Cli) => AgentIcon::Agy,
        ("opencode", _) => AgentIcon::OpenCode,
        ("copilot", _) => AgentIcon::Copilot,
        ("cursor", _) => AgentIcon::Cursor,
        ("devin", _) => AgentIcon::Devin,
        ("local", _) => AgentIcon::Local,
        _ => AgentIcon::Generic,
    }
}

/// What a chair tile draws in its icon slot: a plain dot for a free chair, else the agent's logo.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChairGlyph {
    Free,
    Agent(AgentIcon),
}

pub fn chair_icon(
    program: Option<&str>,
    state: Option<JobState>,
    theme: &Theme,
) -> (ChairGlyph, Color) {
    let Some(program) = program else {
        return (ChairGlyph::Free, theme.colors.neutral);
    };
    let color = match state {
        Some(JobState::Finished(status)) => jobs::Dot::of(status).color(theme),
        Some(state) => jobs::state_colors(theme, state).0,
        None => theme.colors.neutral,
    };
    (
        ChairGlyph::Agent(agent_icon(program, default_style(program))),
        color,
    )
}

#[cfg(test)]
mod tests {
    use roomia_core::jobs::Status;

    use super::*;

    const INSTALLED: [&str; 11] = [
        "claude", "claude2", "claude3", "codex", "agy", "gemini", "opencode", "copilot", "cursor",
        "devin", "local",
    ];

    #[test]
    fn every_installed_agent_has_an_icon_in_both_styles() {
        for agent in INSTALLED {
            for style in [IconStyle::Cli, IconStyle::Ai] {
                assert_ne!(
                    agent_icon(agent, style),
                    AgentIcon::Generic,
                    "{agent} in {style:?}"
                );
            }
        }
        assert_eq!(agent_icon("unknown", IconStyle::Cli), AgentIcon::Generic);
    }

    #[test]
    fn claude_accounts_share_the_claude_logo_not_a_sparkle() {
        for agent in ["claude", "claude2", "claude3", "CLAUDE"] {
            assert_eq!(agent_icon(agent, IconStyle::Ai), AgentIcon::ClaudeAi);
            assert_eq!(agent_icon(agent, IconStyle::Cli), AgentIcon::Claude);
        }
    }

    #[test]
    fn default_style_is_the_ai_logo_for_claude_codex_and_gemini() {
        for agent in ["claude", "claude2", "codex", "agy", "gemini"] {
            assert_eq!(default_style(agent), IconStyle::Ai, "{agent}");
        }
        for agent in ["opencode", "copilot", "cursor", "devin", "local"] {
            assert_eq!(default_style(agent), IconStyle::Cli, "{agent}");
        }
    }

    #[test]
    fn icon_style_round_trips_its_settings_key() {
        for style in [IconStyle::Cli, IconStyle::Ai] {
            assert_eq!(IconStyle::parse(style.key()), Some(style));
        }
        assert_eq!(IconStyle::parse("other"), None);
    }

    #[test]
    fn chair_icons_keep_the_agent_and_follow_job_state_colours() {
        let theme = Theme::default();
        // A free chair shows a plain dot, not the four-point star that reads as Gemini's.
        assert_eq!(
            chair_icon(None, None, &theme),
            (ChairGlyph::Free, theme.colors.neutral)
        );
        assert_eq!(
            chair_icon(None, Some(JobState::Working), &theme).0,
            ChairGlyph::Free
        );
        assert_eq!(
            chair_icon(
                Some("claude"),
                Some(JobState::Finished(Status::Done)),
                &theme
            ),
            (ChairGlyph::Agent(AgentIcon::ClaudeAi), theme.colors.good)
        );
        assert_eq!(
            chair_icon(
                Some("codex"),
                Some(JobState::Finished(Status::Failed)),
                &theme
            ),
            (ChairGlyph::Agent(AgentIcon::Codex), theme.colors.bad)
        );
        assert_eq!(
            chair_icon(Some("agy"), Some(JobState::Working), &theme),
            (
                ChairGlyph::Agent(AgentIcon::GeminiAi),
                jobs::state_colors(&theme, JobState::Working).0
            )
        );
    }
}
