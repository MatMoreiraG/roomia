//! The icon an agent shows, with the logo style the theme's `[icons]` table picks for it
//! (`icons.AGENT = "cli" | "ai"`). Without an entry the agent's default style applies
//! (`agent_icon::default_style`).

use super::agent_icon::{self, AgentIcon};
use crate::theme::Theme;

/// The icon for an agent: `account` is the name the user gave it (`claude2`), `program` the CLI
/// behind it (`claude`).
pub fn icon(theme: &Theme, account: &str, program: &str) -> AgentIcon {
    let style = theme
        .icon_style(account, program)
        .unwrap_or_else(|| agent_icon::default_style(program));
    agent_icon::agent_icon(program, style)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_style_in_the_theme_picks_the_logo() {
        let theme = Theme::parse("[icons]\nclaude2 = \"ai\"\nclaude = \"cli\"\n").unwrap();
        assert_eq!(icon(&theme, "claude2", "claude"), AgentIcon::ClaudeAi);
        assert_eq!(icon(&theme, "claude", "claude"), AgentIcon::Claude);
        assert_eq!(icon(&theme, "work", "codex"), AgentIcon::Codex);
        assert_eq!(icon(&Theme::default(), "x", "unknown"), AgentIcon::Generic);
    }
}
