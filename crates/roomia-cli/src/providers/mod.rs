//! Integrations specific to each provider. Shared code dispatches here by the agent's adapter name
//! and stays neutral; a program's own flags, files and protocol details live in its folder.

pub(crate) mod agy;
pub(crate) mod claude_code;
pub(crate) mod codex;
pub(crate) mod copilot;
pub(crate) mod devin;
pub(crate) mod opencode;
