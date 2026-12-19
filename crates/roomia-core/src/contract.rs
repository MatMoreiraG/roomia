//! Comms revamp C12 (design D4): what each adapter can do, read before a call spends anything.
//! One row per built-in adapter, with where each fact comes from: the adapter code that enforces
//! it, a probe that confirmed it, or an assumption still waiting for a probe. The call preflight
//! refuses from this table before a job exists, instead of letting the adapter fail the job.

use serde::Serialize;

use crate::{
    instances::Agent,
    roles::{Capabilities, Role, default_role},
};

/// How a read-only call (intern, or `read_only`) is enforced for this CLI.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadOnly {
    /// The CLI has its own read-only mode, and roomia's sandbox adds to it.
    Native,
    /// Roomia requires its own sandbox for read-only calls, even with `sandbox = 'off'`.
    SandboxOnly,
}

/// The output that ends a call.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Finish {
    /// A final event (Claude's `result`): the reply is kept and a lingering CLI is stopped
    /// after a grace period.
    ResultEvent,
    /// The process exit.
    Exit,
}

/// Where a fact in the table comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// Enforced or measured by roomia's adapter code (named in the note).
    Code,
    /// Confirmed by a probe against the real CLI (named in the note).
    Verified,
    /// Not yet probed.
    Assumed,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct Evidence {
    pub field: &'static str,
    pub source: Source,
    pub note: &'static str,
}

#[derive(Clone, Debug, Serialize)]
pub struct Contract {
    pub adapter: &'static str,
    /// The CLI can run headless with its shell tool off, so roles without a shell can call it.
    pub shell_off: bool,
    pub read_only: ReadOnly,
    /// The lowest role a call may have: roles below it are refused before a job exists.
    pub min_role: Role,
    /// The highest role the agent gets without asking when routing.toml sets none.
    pub max_role: Role,
    /// roomia stops a call that is about to cross the account's quota cap while it runs.
    pub live_quota_guard: bool,
    pub finish_signal: Finish,
    /// Tokens every call pays before the prompt (system prompt and tools), when measured.
    pub fixed_overhead_tokens: Option<u64>,
    pub evidence: &'static [Evidence],
}

const fn fact(field: &'static str, source: Source, note: &'static str) -> Evidence {
    Evidence {
        field,
        source,
        note,
    }
}

const SHELL_OFF_REFUSED: Evidence = fact(
    "shell_off",
    Source::Code,
    "the adapter refuses a role without a free shell (ensure_role)",
);
const SANDBOX_ONLY: Evidence = fact(
    "read_only",
    Source::Code,
    "adapter::role_command_with passes native = false",
);
const EXIT_ONLY: Evidence = fact(
    "finish_signal",
    Source::Code,
    "the call waits for process exit, even after a final event",
);

const MEASURED_GUARD: Evidence = fact(
    "live_quota_guard",
    Source::Code,
    "share_watch runs for measured accounts",
);
const CLAUDE: &[Evidence] = &[
    fact(
        "finish_signal",
        Source::Code,
        "comms C1: the result event ends the call, 30 s exit grace",
    ),
    MEASURED_GUARD,
];
const CODEX: &[Evidence] = &[MEASURED_GUARD, EXIT_ONLY];
const AGY: &[Evidence] = &[
    fact(
        "fixed_overhead_tokens",
        Source::Verified,
        "comms audit: about 11k tokens per call before the prompt",
    ),
    fact(
        "live_quota_guard",
        Source::Code,
        "share_watch, from externally refreshed readings only",
    ),
    EXIT_ONLY,
];

/// The contract of `agent`.
pub fn of(agent: Agent) -> Contract {
    let name = agent.name();
    let (shell_off, read_only, live_quota_guard, finish_signal, fixed_overhead_tokens, evidence): (
        bool,
        ReadOnly,
        bool,
        Finish,
        Option<u64>,
        &'static [Evidence],
    ) = match agent {
        Agent::Claude => (
            true,
            ReadOnly::Native,
            true,
            Finish::ResultEvent,
            None,
            CLAUDE,
        ),
        Agent::Codex => (true, ReadOnly::Native, true, Finish::Exit, None, CODEX),
        Agent::Agy => (
            true,
            ReadOnly::Native,
            true,
            Finish::Exit,
            Some(11_000),
            AGY,
        ),
        Agent::Opencode | Agent::Copilot | Agent::Local => (
            true,
            ReadOnly::SandboxOnly,
            false,
            Finish::Exit,
            None,
            &[SANDBOX_ONLY, EXIT_ONLY],
        ),
        Agent::Cursor | Agent::Devin => (
            false,
            ReadOnly::SandboxOnly,
            false,
            Finish::Exit,
            None,
            &[SHELL_OFF_REFUSED, SANDBOX_ONLY, EXIT_ONLY],
        ),
    };
    Contract {
        adapter: name,
        shell_off,
        read_only,
        min_role: if shell_off {
            Role::Viewer
        } else {
            Role::Operator
        },
        max_role: default_role(name),
        live_quota_guard,
        finish_signal,
        fixed_overhead_tokens,
        evidence,
    }
}

/// Rough tokens of a prompt: four bytes a token, rounded up.
pub fn prompt_tokens(prompt: &str) -> u64 {
    (prompt.len() as u64).div_ceil(4)
}

/// The refusal of a role without a shell for an agent whose CLI cannot turn its shell off; the
/// reason is the `agent_limits` one.
pub(crate) fn shell_refusal(adapter: &str, role_name: &str) -> String {
    let reason = crate::agent_limits::role_lock(adapter, crate::roles::Role::Viewer)
        .map_or("", |limit| limit.reason);
    format!(
        "{adapter}: the {role_name} role has no shell. {reason} For reviews, call it as senior with read_only: true if shell access is allowed. Otherwise choose a different agent."
    )
}

/// Role locks still apply when routing raises the ceiling or the call has approval.
pub fn role_refusal(adapter: &str, role: Role) -> Option<String> {
    let limit = crate::agent_limits::role_lock(adapter, role)?;
    let retry = match adapter {
        "cursor" | "devin" => return Some(shell_refusal(adapter, role.name())),
        "agy" => {
            "Use role: intern with all input inline, or role: senior inside the required sandbox for tools."
        }
        "local" => "Use role: intern and omit continue. Read agent_manual for local.",
        _ => "Check agent_manual for a supported role.",
    };
    Some(format!(
        "{adapter} cannot run as {role}. {} {retry}",
        limit.reason
    ))
}

impl Contract {
    /// Every reason this contract refuses a call with `role` (named `role_name`) and a prompt
    /// of `prompt` before it starts; empty when the call may go on. Spends nothing.
    pub fn refusals(&self, role_name: &str, role: &Capabilities, prompt: &str) -> Vec<String> {
        let mut refusals = Vec::new();
        if !self.shell_off && !role.unrestricted_shell() {
            refusals.push(shell_refusal(self.adapter, role_name));
        } else if let Ok(name) = role_name.parse()
            && let Some(reason) = role_refusal(self.adapter, name)
        {
            refusals.push(reason);
        }
        if let Some(overhead) = self.fixed_overhead_tokens {
            let predicted = overhead + prompt_tokens(prompt);
            let cap = role.hard_max_tokens.unwrap_or(role.max_tokens);
            if predicted >= cap {
                refusals.push(format!(
                    "{}: about {predicted} tokens before any work ({overhead} fixed per call plus \
                     the prompt) reach the {role_name} role's cap of {cap}; shorten the prompt \
                     or use a higher role",
                    self.adapter
                ));
            }
        }
        refusals
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::roles::Policy;

    fn policy() -> anyhow::Result<Policy> {
        Policy::from_table(toml::from_str("[roles]\nsenior = true\n")?, true)
    }

    /// The table of cases per adapter (comms C12): every built-in adapter against every role,
    /// checked from the contract alone, so nothing runs and nothing is spent.
    #[test]
    fn every_adapter_and_role_gets_the_expected_preflight_answer() -> anyhow::Result<()> {
        let policy = policy()?;
        // (adapter, intern, junior, senior): whether a short prompt may start.
        let cases = [
            (Agent::Codex, true, true, true),
            (Agent::Claude, true, true, true),
            (Agent::Agy, true, false, true),
            (Agent::Opencode, true, true, true),
            (Agent::Copilot, true, true, true),
            (Agent::Cursor, false, false, true),
            (Agent::Devin, false, false, true),
            (Agent::Local, true, false, false),
        ];
        assert_eq!(cases.len(), Agent::ALL.len(), "a new adapter needs a row");
        for (agent, intern, junior, senior) in cases {
            let contract = of(agent);
            for (role, expected) in Role::ALL.into_iter().zip([intern, junior, senior]) {
                let caps = policy.capabilities(role.name())?;
                let refusals = contract.refusals(role.name(), caps, "Fix the parser");
                assert_eq!(
                    refusals.is_empty(),
                    expected,
                    "{} as {}: {refusals:?}",
                    agent.name(),
                    role.name()
                );
                if !expected && !contract.shell_off {
                    assert!(refusals[0].contains("cannot turn its shell off"));
                    assert!(role < contract.min_role);
                } else if !expected {
                    assert!(refusals[0].contains("role: intern"));
                }
            }
            // Cursor and Devin need senior but default to junior, so every call to them asks
            // for approval until routing.toml raises the ceiling.
            assert_eq!(
                contract.min_role <= contract.max_role,
                contract.shell_off,
                "{}",
                agent.name()
            );
            assert_eq!(
                contract.read_only == ReadOnly::Native,
                !matches!(
                    agent,
                    Agent::Opencode | Agent::Copilot | Agent::Cursor | Agent::Devin | Agent::Local
                ),
                "{}: read_only must match the sandbox's native flag",
                agent.name()
            );
            assert!(
                contract
                    .evidence
                    .iter()
                    .all(|evidence| !evidence.note.is_empty()),
                "{}",
                agent.name()
            );
        }
        Ok(())
    }

    #[test]
    fn a_intern_prompt_that_would_reach_the_token_cap_with_agy_overhead_is_refused()
    -> anyhow::Result<()> {
        let policy = policy()?;
        let intern = policy.capabilities("intern")?;
        let cap = intern.hard_max_tokens.unwrap_or(intern.max_tokens);
        let long = "x".repeat(((cap - 11_000) * 4) as usize);
        let refusals = of(Agent::Agy).refusals("intern", intern, &long);
        assert_eq!(refusals.len(), 1, "{refusals:?}");
        assert!(refusals[0].contains("11000 fixed per call"));
        // The same prompt fits a senior's cap, and an adapter with no measured overhead.
        let senior = policy.capabilities("senior")?;
        assert!(of(Agent::Agy).refusals("senior", senior, &long).is_empty());
        assert!(
            of(Agent::Codex)
                .refusals("intern", intern, &long)
                .is_empty()
        );
        Ok(())
    }
}
