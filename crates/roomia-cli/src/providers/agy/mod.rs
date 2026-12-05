//! agy (Antigravity): the leader launch and the Gemini handoff hint on quota refusals.

pub(crate) mod lead;

use anyhow::Result;
use roomia_core::{instances::Agent, quota::GEMINI_HANDOFF_HINT as AGY_QUOTA_SUGGESTION};

/// A quota refusal for agy, with the suggestion to hand the work to the user's Gemini instead;
/// other agents' results pass unchanged.
pub(crate) fn quota_refusal(result: Result<()>, agent: Agent) -> Result<()> {
    result.map_err(|error| {
        if agent == Agent::Agy {
            anyhow::anyhow!("{error} {AGY_QUOTA_SUGGESTION}")
        } else {
            error
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agy_quota_refusals_suggest_gemini_handoff_without_changing_other_agents() {
        let refusal = || anyhow::anyhow!("agy weekly quota exhausted");
        assert_eq!(
            quota_refusal(Err(refusal()), Agent::Agy)
                .unwrap_err()
                .to_string(),
            format!("agy weekly quota exhausted {AGY_QUOTA_SUGGESTION}")
        );
        assert_eq!(
            quota_refusal(Err(refusal()), Agent::Codex)
                .unwrap_err()
                .to_string(),
            "agy weekly quota exhausted"
        );
    }
}
