# Agent icons

`src/state/agent_icon.rs` chooses the icon, `src/views/widgets.rs` (`draw_agent_icon`) draws it as stroked
polygons on a 14×14 grid. There are no SVG assets in the app.

## Choosing: `agent_icon(agent, IconStyle)`

`agent` is the instance name; `program_of` maps `claude2` and `claude3` to `claude` and `gemini` to agy.
`IconStyle::Cli` is the tool's logo, `IconStyle::Ai` is the AI's own. `default_style(agent)` is `Ai` for
Claude, Codex and Gemini/agy, `Cli` for the rest. `IconStyle::parse` / `key` read and write the planned
setting `icons.AGENT = "cli" | "ai"`; the Settings tab is not built yet.

| Agent | Cli | Ai | Default |
| --- | --- | --- | --- |
| claude, claude2, claude3 | `Claude` (old four-point diamond, placeholder) | `ClaudeAi` (starburst) | Ai |
| codex | `Codex` (hexagon, placeholder) | same as Cli (OpenAI blossom missing) | Ai |
| agy, gemini | `Agy` (sparkle with plus) | `GeminiAi` (four-point sparkle) | Ai |
| opencode, copilot, cursor, devin, local | own glyph, placeholder | same as Cli | Cli |

## Before this change

Every Claude account (`claude`, `claude2`, `claude3`) drew `AgentIcon::Claude`, a four-point diamond that
reads as the Gemini sparkle. The leader dropdown passed the account name straight to the old
`agent_icon(program)`, so `claude2` there fell to `Generic` (another diamond).

## Status of the logos

The web was not reachable in the session that made this change (WebFetch, WebSearch and curl were
denied), so no official logo asset was downloaded. The glyphs are hand-drawn approximations, not the
vendors' marks. `ClaudeAi` follows the shape of Claude's starburst only loosely.

To finish, take these sources, add each SVG as its own file with its URL in a comment, and draw it filled:

- Claude, Claude Code, OpenAI/Codex, Gemini, GitHub Copilot, Cursor: simple-icons
  (https://github.com/simple-icons/simple-icons, `icons/*.svg`, CC0 for the files; the marks belong to their owners)
  or lobehub icons (https://github.com/lobehub/lobe-icons, `@lobehub/icons-static-svg`).
- Antigravity, OpenCode, Devin: lobehub icons, or the vendors' brand pages.
- local: a generic chip or llama.

The marks are used only to label the matching tool inside the owner's own app.
