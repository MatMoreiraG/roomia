//! Claude Code: hooks and their client-specific input, the leader launch, extra account setup and
//! the finished-job notice channel.

pub(crate) mod account;
pub(crate) mod channel_plugin;
pub(crate) mod job_channel;
pub(crate) mod lead;
pub(crate) mod statusline;
mod transcript;

/// The leader's CLI when roomia runs inside a Claude Code session (`CLAUDECODE` is set).
pub(crate) fn running_leader() -> Option<&'static str> {
    std::env::var_os("CLAUDECODE").map(|_| "claude")
}
