//! What each agent's CLI cannot do, as data. One entry per rule: the agent, the kind of choice
//! (role, effort or model), the values it locks and a one-sentence reason. Only a combination
//! that cannot work gets an entry; a role that merely limits tools stays free. The call refusals
//! and the Settings padlock rows read this table, so the reason is written once.

use crate::plans;
use crate::roles::Role;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Role,
    Effort,
    Model,
    Sandbox,
}

/// The values an entry locks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Locked {
    /// These roles.
    Roles(&'static [Role]),
    /// Any effort.
    AnyEffort,
    /// Any effort, on the Free plan with this model.
    EffortOnFreeWith(&'static str),
    /// On the Free plan, a model `plans::refused_on_plan` refuses (the paid ones the research
    /// lists; a model it does not list goes through).
    PaidModelsOnFree,
    /// The call runs only with the enforced sandbox.
    SandboxRequired,
}

#[derive(Clone, Copy, Debug)]
pub struct Limit {
    pub agent: &'static str,
    pub kind: Kind,
    pub locked: Locked,
    pub reason: &'static str,
}

const SHELL: &str = "The CLI cannot turn its shell off in a headless call, so a role without a \
                     shell cannot run.";
const NO_EFFORT: &str = "The CLI takes a model id only and has no effort setting.";

pub const LIMITS: &[Limit] = &[
    Limit {
        agent: "agy",
        kind: Kind::Role,
        locked: Locked::Roles(&[Role::Contributor]),
        reason: "Headless agy needs skipped permissions to use tools, so no role can promise it has no shell.",
    },
    Limit {
        agent: "agy",
        kind: Kind::Effort,
        locked: Locked::AnyEffort,
        reason: "The effort is part of the agy model name, and the CLI refuses --effort next to it.",
    },
    Limit {
        agent: "cursor",
        kind: Kind::Role,
        locked: Locked::Roles(&[Role::Viewer, Role::Contributor]),
        reason: SHELL,
    },
    Limit {
        agent: "cursor",
        kind: Kind::Effort,
        locked: Locked::AnyEffort,
        reason: NO_EFFORT,
    },
    Limit {
        agent: "devin",
        kind: Kind::Role,
        locked: Locked::Roles(&[Role::Viewer, Role::Contributor]),
        reason: SHELL,
    },
    Limit {
        agent: "devin",
        kind: Kind::Effort,
        locked: Locked::AnyEffort,
        reason: NO_EFFORT,
    },
    Limit {
        agent: "devin",
        kind: Kind::Model,
        locked: Locked::PaidModelsOnFree,
        reason: "The Free plan runs only the free Devin models.",
    },
    Limit {
        agent: "devin",
        kind: Kind::Sandbox,
        locked: Locked::SandboxRequired,
        reason: "Devin runs with every tool approved, so it only works inside the sandbox.",
    },
    Limit {
        agent: "opencode",
        kind: Kind::Effort,
        locked: Locked::AnyEffort,
        reason: "The CLI fails with Variant unavailable when the model has no such variant.",
    },
    Limit {
        agent: "copilot",
        kind: Kind::Effort,
        locked: Locked::EffortOnFreeWith("auto"),
        reason: "The auto model has no effort setting.",
    },
    Limit {
        agent: "local",
        kind: Kind::Role,
        locked: Locked::Roles(&[Role::Contributor, Role::Operator]),
        reason: "A local model has no tools, so a role above intern changes nothing.",
    },
];

fn of(agent: &str, kind: Kind) -> impl Iterator<Item = &'static Limit> + '_ {
    LIMITS
        .iter()
        .filter(move |limit| limit.agent == agent && limit.kind == kind)
}

/// The entry that locks `role` for `agent`.
pub fn role_lock(agent: &str, role: Role) -> Option<&'static Limit> {
    of(agent, Kind::Role)
        .find(|limit| matches!(limit.locked, Locked::Roles(roles) if roles.contains(&role)))
}

/// Every role locked for `agent`, lowest first, with the reason of the first entry.
pub fn locked_roles(agent: &str) -> Option<(Vec<Role>, &'static str)> {
    let roles: Vec<Role> = Role::ALL
        .into_iter()
        .filter(|role| role_lock(agent, *role).is_some())
        .collect();
    let reason = role_lock(agent, *roles.first()?)?.reason;
    Some((roles, reason))
}

/// The entry that makes `agent` run only inside the enforced sandbox.
pub fn sandbox_lock(agent: &str) -> Option<&'static Limit> {
    of(agent, Kind::Sandbox).next()
}

/// The entry that locks an effort for `agent` with `model`. `plan` is `None` when the plan is
/// not known; a rule that depends on the plan then applies.
pub fn effort_lock(agent: &str, plan: Option<&str>, model: Option<&str>) -> Option<&'static Limit> {
    of(agent, Kind::Effort).find(|limit| match limit.locked {
        Locked::AnyEffort => true,
        Locked::EffortOnFreeWith(only) => {
            plan.is_none_or(|plan| plan == "Free") && model.is_none_or(|model| model == only)
        }
        _ => false,
    })
}

/// The entry that locks `model` for `agent` on `plan`.
pub fn model_lock(agent: &str, plan: &str, model: &str) -> Option<&'static Limit> {
    of(agent, Kind::Model).find(|limit| {
        limit.locked == Locked::PaidModelsOnFree && plans::refused_on_plan(plan, agent, model)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn locked(agent: &str) -> Vec<&'static str> {
        locked_roles(agent)
            .map(|(roles, _)| roles.iter().map(|role| role.name()).collect())
            .unwrap_or_default()
    }

    #[test]
    fn each_agent_locks_its_roles_efforts_and_models() {
        // (agent, locked roles, a role that stays open)
        for (agent, roles, open) in [
            ("agy", &["junior"][..], Some(Role::Operator)),
            ("cursor", &["intern", "junior"], Some(Role::Operator)),
            ("devin", &["intern", "junior"], None),
            ("opencode", &[], None),
            ("local", &["junior", "senior"], Some(Role::Viewer)),
        ] {
            assert_eq!(locked(agent), roles, "{agent}");
            if let Some(role) = open {
                assert!(role_lock(agent, role).is_none(), "{agent}");
            }
        }
        assert!(locked_roles("opencode").is_none());
        // (agent, plan, model, effort is locked)
        for (agent, plan, model, is_locked) in [
            ("agy", None, Some("gemini-4-hydrogen-high"), true),
            ("cursor", Some("Pro"), Some("auto"), true),
            ("devin", None, None, true),
            ("opencode", None, Some("any"), true),
            // Copilot: only on the Free plan with `auto`.
            ("copilot", Some("Free"), Some("auto"), true),
            ("copilot", Some("Pro"), Some("auto"), false),
            ("copilot", Some("Free"), Some("gpt-5"), false),
        ] {
            assert_eq!(
                effort_lock(agent, plan, model).is_some(),
                is_locked,
                "{agent} {plan:?} {model:?}"
            );
        }
        // Devin's paid models are locked on the Free plan.
        for (plan, model, is_locked) in [
            ("Free", "swe-2-flash", false),
            ("Free", "claude-sonnet-4", true),
            ("Pro", "claude-sonnet-4", false),
        ] {
            assert_eq!(
                model_lock("devin", plan, model).is_some(),
                is_locked,
                "{plan} {model}"
            );
        }
    }

    #[test]
    fn devin_requires_the_sandbox_and_the_others_do_not() {
        let lock = sandbox_lock("devin").unwrap();
        assert_eq!(lock.locked, Locked::SandboxRequired);
        assert!(lock.reason.contains("only works inside the sandbox"));
        for agent in ["agy", "cursor", "codex", "claude", "local"] {
            assert!(sandbox_lock(agent).is_none(), "{agent}");
        }
    }

    #[test]
    fn codex_and_claude_have_no_entry() {
        assert!(
            LIMITS
                .iter()
                .all(|l| l.agent != "codex" && l.agent != "claude")
        );
    }
}
