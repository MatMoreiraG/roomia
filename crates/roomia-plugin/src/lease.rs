//! Pure boot and in-session checks for dangerous grants. The caller records
//! fresh successful checks with `Grants::renew` for non-revoked plugins only.
//! Offline authorization never changes a check time or a grant.

use chrono::{DateTime, Utc};

use crate::{
    grants::Grants,
    manifest::{DANGEROUS, Manifest},
};

/// Information for one row in the authorization window.
#[derive(Debug)]
pub struct Affected<'a> {
    /// Installed identity and scopes to show the user.
    pub plugin: &'a Manifest,
    /// Only dangerous permissions with matching consent for this module.
    pub permissions: Vec<&'static str>,
    /// Whole days since this installation's last successful check.
    pub days_since_last_check: u64,
}

/// An advisory result. Checking has no runtime side effects.
#[derive(Debug)]
#[must_use]
pub enum Outcome<'a> {
    /// No dangerous grants need authorization.
    Valid,
    /// Ask the user before continuing at their own risk.
    Expired {
        /// Age of the oldest affected check.
        days_since_last_check: u64,
        /// Only installations whose dangerous grants have expired.
        plugins: Vec<Affected<'a>>,
    },
}

impl<'a> Outcome<'a> {
    /// Ask at most once for this decision. The caller enforces the answer.
    #[must_use]
    pub fn authorized(&self, ask: impl FnOnce(u64, &[Affected<'a>]) -> bool) -> bool {
        match self {
            Self::Valid => true,
            Self::Expired {
                days_since_last_check,
                plugins,
            } => ask(*days_since_last_check, plugins),
        }
    }
}

/// Check each stored lease against its manifest limit (default three days).
/// Supply the greatest clock reading previously observed, retained across
/// boots. On first observation use `now`. A clock regression requires consent
/// even if the clock still reads later than the last successful check.
pub fn check<'a>(
    installed: &'a [Manifest],
    grants: &Grants,
    now: DateTime<Utc>,
    latest_seen: DateTime<Utc>,
) -> Outcome<'a> {
    let mut plugins = Vec::new();
    for plugin in installed {
        let Some(lease) = grants.lease(plugin) else {
            continue;
        };
        if now >= latest_seen && !grants.lease_expired(plugin, now) {
            continue;
        }
        let permissions: Vec<_> = DANGEROUS
            .iter()
            .copied()
            .filter(|permission| grants.has_consent(plugin, permission))
            .collect();
        if !permissions.is_empty() {
            let elapsed = now.max(latest_seen).signed_duration_since(lease.last_check);
            plugins.push(Affected {
                plugin,
                permissions,
                days_since_last_check: elapsed.num_days().max(0) as u64,
            });
        }
    }
    match plugins.iter().map(|p| p.days_since_last_check).max() {
        Some(days_since_last_check) => Outcome::Expired {
            days_since_last_check,
            plugins,
        },
        None => Outcome::Valid,
    }
}
