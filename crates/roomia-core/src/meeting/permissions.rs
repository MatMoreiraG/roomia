//! Meeting guests run with at most the junior role. The role on the guest's card
//! describes their part in the discussion and never grants permissions. A guest that does not
//! edit runs as intern where its adapter cannot run as junior.

use anyhow::{Result, bail, ensure};

use super::Guest;
use crate::{
    agent_limits, contract,
    instances::Agent,
    roles::{Capabilities, EditScope, Policy, Role},
    route::Settings,
};

#[derive(Clone, Debug)]
pub struct Permissions {
    /// Pass this role explicitly when launching the guest, even for read-only turns.
    pub role: Role,
    pub capabilities: Capabilities,
}

/// Takes the shell and the room writes from the role of a guest's call, or refuses the call when
/// the adapter cannot enforce that. Every attempt of a guest's job goes through here, also one
/// that resumes it. Without room writes the call always gets the required sandbox.
pub(crate) fn restrict(
    account: &str,
    adapter: Agent,
    role: Role,
    capabilities: &mut Capabilities,
) -> Result<()> {
    let contract = contract::of(adapter);
    ensure!(
        contract.shell_off,
        "{account} cannot be a meeting guest: {} cannot turn its shell off",
        contract.adapter
    );
    ensure!(
        role <= Role::Contributor,
        "{account} cannot be a meeting guest as {role}: a guest runs with at most the {} role",
        Role::Contributor
    );
    capabilities.shell.clear();
    capabilities.room_writes = false;
    Ok(())
}

impl Guest {
    /// Check the adapter resolved for this account against the room's role policy.
    /// Permission to edit only allows preparing changes. [`super::Meeting::add_turn`]
    /// keeps them pending until the person answers.
    pub fn permissions(
        &self,
        adapter: Agent,
        settings: &Settings,
        policy: &Policy,
    ) -> Result<Permissions> {
        let account = &self.runs_on.account;
        let contract = contract::of(adapter);
        ensure!(
            settings
                .adapter(account)
                .is_none_or(|name| name == contract.adapter),
            "{account} does not use the {} adapter",
            contract.adapter
        );
        let grant = settings.authorize_role(policy, account, contract.adapter, None)?;
        let mut role = grant.role.min(Role::Contributor);
        // Speaking needs no more than reading, so a locked junior role is not asked for.
        if !self.can_edit && agent_limits::role_lock(contract.adapter, role).is_some() {
            role = Role::Viewer;
        }
        let mut capabilities = policy.of(role).clone();
        restrict(account, adapter, role, &mut capabilities)?;
        if let Some(limit) = agent_limits::role_lock(contract.adapter, role) {
            bail!("{account} cannot run as {role}: {}", limit.reason);
        }

        if self.can_edit {
            ensure!(
                capabilities.scope() == EditScope::Workspace,
                "{account} cannot edit workspace files as {role}"
            );
        } else {
            capabilities.restrict_to_read_only();
        }
        Ok(Permissions { role, capabilities })
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::meeting::Seat;

    fn guest(account: &str, can_edit: bool) -> Guest {
        Guest {
            seat: 1,
            runs_on: Seat {
                account: account.into(),
                model: None,
                effort: None,
            },
            role: "Critic".into(),
            instructions: String::new(),
            can_edit,
        }
    }

    #[test]
    fn senior_account_runs_as_junior_without_shell_or_room_writes() -> Result<()> {
        let settings = Settings::parse_at("[codex]\nrole = 'senior'", Path::new("."))?;
        let policy = Policy::from_table(toml::from_str("[roles]\nsenior = true")?, true)?;
        for can_edit in [false, true] {
            let permissions =
                guest("codex", can_edit).permissions(Agent::Codex, &settings, &policy)?;
            assert_eq!(permissions.role, Role::Contributor);
            let caps = permissions.capabilities;
            assert!(caps.shell.is_empty());
            assert!(!caps.room_writes);
            if can_edit {
                assert_eq!(caps.scope(), EditScope::Workspace);
            } else {
                assert_eq!(caps.scope(), EditScope::ReadOnly);
                assert!(caps.can.is_empty());
            }
        }
        Ok(())
    }

    #[test]
    fn card_role_and_edit_toggle_cannot_raise_an_interns_permissions() -> Result<()> {
        let settings = Settings::parse_at(
            "[review]\nadapter = 'claude'\nrole = 'intern'",
            Path::new("."),
        )?;
        let policy = Policy::from_table(Default::default(), true)?;
        let mut guest = guest("review", false);
        guest.role = "senior".into();
        let permissions = guest.permissions(Agent::Claude, &settings, &policy)?;
        assert_eq!(permissions.role, Role::Viewer);
        assert_eq!(permissions.capabilities.scope(), EditScope::ReadOnly);
        guest.can_edit = true;
        assert!(
            guest
                .permissions(Agent::Claude, &settings, &policy)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn a_guest_that_does_not_edit_is_not_asked_for_a_locked_junior_role() -> Result<()> {
        let settings = Settings::parse_at("[agy]\nrole = 'junior'", Path::new("."))?;
        let policy = Policy::from_table(Default::default(), true)?;
        let permissions = guest("agy", false).permissions(Agent::Agy, &settings, &policy)?;
        assert_eq!(permissions.role, Role::Viewer);
        assert_eq!(permissions.capabilities.scope(), EditScope::ReadOnly);
        assert!(permissions.capabilities.shell.is_empty());
        let error = guest("agy", true)
            .permissions(Agent::Agy, &settings, &policy)
            .unwrap_err();
        assert!(error.to_string().contains("junior"), "{error}");
        Ok(())
    }

    #[test]
    fn a_read_only_turn_still_requires_shell_enforcement() -> Result<()> {
        let settings = Settings::parse_at("[agy]\nrole = 'junior'", Path::new("."))?;
        let policy = Policy::from_table(Default::default(), true)?;
        for adapter in [Agent::Cursor, Agent::Devin] {
            let guest = guest(adapter.name(), false);
            assert!(guest.permissions(adapter, &settings, &policy).is_err());
        }
        assert!(
            guest("cursor", false)
                .permissions(Agent::Codex, &settings, &policy)
                .is_err()
        );
        Ok(())
    }
}
