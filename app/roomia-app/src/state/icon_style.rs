//! The icon an agent shows, with the logo style the theme's `[icons]` table picks for it
//! (`icons.AGENT = "cli" | "ai"`).
//!
//! This is a stub. The icon audit (job 8g3v5) is rewriting `agent_icon.rs` to expose
//! `agent_icon(agent, style)` with the default style of each agent. Until that lands the style is
//! read but every style draws today's icon. When it lands, [`icon`] passes the style on (falling
//! back to that job's default when the theme gives none) and the chair icon uses it too.

use super::agent_icon::{self, AgentIcon};
use crate::theme::Theme;

/// The icon for an agent: `account` is the name the user gave it (`claude2`), `program` the CLI
/// behind it (`claude`).
pub fn icon(theme: &Theme, account: &str, program: &str) -> AgentIcon {
    let _style = theme.icon_style(account, program);
    agent_icon::agent_icon(program)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_style_in_the_theme_keeps_the_agent_icon() {
        let theme = Theme::parse("[icons]\nclaude2 = \"ai\"\ncodex = \"cli\"\n").unwrap();
        assert_eq!(icon(&theme, "claude2", "claude"), AgentIcon::Claude);
        assert_eq!(icon(&theme, "work", "codex"), AgentIcon::Codex);
        assert_eq!(icon(&Theme::default(), "x", "unknown"), AgentIcon::Generic);
    }
}
