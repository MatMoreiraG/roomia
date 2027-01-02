use std::path::Path;

use anyhow::{Context, Result, ensure};
use chrono::Utc;
use roomia_core::{
    adapter::{Config, SecretEnv},
    adapters::{cursor, devin},
    instances::Instance,
    quota::{self, Budgets, Quota},
    route::Settings,
};

use crate::{
    Agent,
    account::{self, Account},
    executable,
};

pub trait InstanceLogin {
    fn bind_login(&self, config: &mut Config) -> Result<()>;
    fn login(&self, yes: bool) -> Result<()>;
}

impl InstanceLogin for Instance {
    fn bind_login(&self, config: &mut Config) -> Result<()> {
        if let Some(name) = self.login().filter(|_| self.dir().is_some()) {
            let mut account =
                account::find(name)?.with_context(|| format!("account {name} no longer exists"))?;
            ensure!(
                account.service == self.adapter().name()
                    && roomia_core::platform::os::fs::canonicalize(&account.dir)
                        .ok()
                        .as_deref()
                        == self.dir(),
                "account {name} changed; retry the call"
            );
            account.dir = self
                .dir()
                .map(Path::to_owned)
                .context("registered account has no config_dir")?;
            config.env = SecretEnv(account::env(&account)?);
        }
        if self.dir().is_some() {
            config.env_remove = account::AUTH_VARS
                .iter()
                .map(|name| (*name).to_owned())
                .collect();
        }
        for account in account::all() {
            if let Some(dir) = self.dir()
                && let Ok(other) = roomia_core::platform::os::fs::canonicalize(&account.dir)
            {
                ensure!(
                    (dir == other && self.adapter().name() == account.service)
                        || (!dir.starts_with(&other) && !other.starts_with(dir)),
                    "config_dir overlaps registered account {}",
                    account.name
                );
            }
            // Aliases and `~/.SERVICE-NAME` hold logins too.
            config.hidden_account_dirs.extend(account.session_dirs());
        }
        Ok(())
    }

    fn login(&self, yes: bool) -> Result<()> {
        if let Some(login) = self.login() {
            return account::login(login);
        }
        account::login_manual(
            &Account {
                name: self.name().to_owned(),
                service: self.adapter().name().into(),
                dir: self
                    .dir()
                    .map(Path::to_owned)
                    .context("login needs an isolated config_dir")?,
                auth: "login".into(),
                scoped: false,
                aliases: Vec::new(),
                order: None,
            },
            yes,
        )
    }
}

pub fn refresh_quotas(
    room: &Path,
    workspace: &Path,
    settings: &Settings,
    instances: &[Instance],
) -> Result<()> {
    if let Some(agy) = instances
        .iter()
        .find(|instance| instance.adapter() == Agent::Agy)
        && executable(workspace, "agy".as_ref())
        && agy
            .quota(room, settings, &Budgets::load(Some(room)))
            .check_reported_caps(Default::default(), Utc::now())
            .is_ok()
    {
        // The refresh reads the free `/usage` screen; a failure leaves the old reading in place.
        if let Err(error) = quota::refresh_agy(&Config::default().home, room) {
            eprintln!("warning: agy quota refresh failed: {error:#}");
        }
    }
    // Cursor and Devin: read their usage screens when the saved reading is older than its
    // interval. A failure is saved with the reading and shown in the quota, so it is not an
    // error here.
    let home = Config::default().home;
    let usable = |adapter: Agent, cli: &str| {
        instances
            .iter()
            .find(|instance| instance.adapter() == adapter)
            .is_some_and(|instance| {
                executable(workspace, cli.as_ref())
                    && instance
                        .quota(room, settings, &Budgets::load(Some(room)))
                        .check_reported_caps(Default::default(), Utc::now())
                        .is_ok()
            })
    };
    if usable(Agent::Cursor, cursor::CLI) {
        let _ = quota::refresh_cursor(&home);
    }
    if usable(Agent::Devin, devin::CLI) {
        let _ = quota::refresh_devin(&home, workspace);
    }
    Ok(())
}

/// A reading this old, or none at all, is refreshed. So is one on which a cap would refuse a call,
/// such as a recent reading taken before its window reset.
const STALE_AFTER: chrono::TimeDelta = roomia_core::quota::STALE_READING;

/// The settings in `settings.json`, or the defaults when it cannot be read.
pub(crate) fn general_settings() -> roomia_core::settings::Settings {
    roomia_core::settings::SettingsFile::load_default()
        .map(|file| file.settings().clone())
        .unwrap_or_default()
}

pub(crate) fn is_stale(quota: &Quota, now: chrono::DateTime<Utc>) -> bool {
    quota.windows.is_empty()
        || quota.unverified_cap(now).is_some()
        || quota.windows.iter().any(|window| {
            window.resets_at.is_some_and(|reset| reset <= now)
                || window.read_at.is_none_or(|read| now - read >= STALE_AFTER)
        })
}

/// Instances of one adapter with a stale reading, one per underlying account.
fn stale_accounts(
    adapter: Agent,
    instances: &[Instance],
    quota: impl Fn(&Instance) -> Quota,
    now: chrono::DateTime<Utc>,
    force: bool,
) -> Vec<&Instance> {
    let mut seen = Vec::new();
    instances
        .iter()
        .filter(|instance| instance.adapter() == adapter)
        .filter(|instance| {
            let key = instance.quota_key();
            let fresh = seen.contains(&key);
            seen.push(key);
            !fresh && (force || is_stale(&quota(instance), now))
        })
        .collect()
}

/// With `force`, every account counts as stale, so a manual refresh is not skipped by the
/// 30-minute rule. Refresh each stale Claude account (a minimal paid call) and Codex account
/// (its app-server, no model call). Returns one line per Claude or Codex account (and per
/// other adapter when `named`); one failure never stops the rest.
pub fn refresh_accounts(
    path: &Path,
    workspace: &Path,
    settings: &Settings,
    instances: &[Instance],
    named: bool,
    force: bool,
) -> Vec<String> {
    refresh_accounts_with(path, settings, instances, named, force, |adapter| {
        let home = Config::default().home;
        match adapter {
            Agent::Agy => quota::refresh_agy_forced(&home, path),
            Agent::Cursor => quota::refresh_cursor_forced(&home),
            _ => quota::refresh_devin_forced(&home, workspace),
        }
    })
}

/// [`refresh_accounts`] with `forced` as the manual refresh of agy, Cursor and Devin. Those read
/// the one login of the user's home whatever the instance, so each runs once however many room
/// instances use it.
fn refresh_accounts_with(
    path: &Path,
    settings: &Settings,
    instances: &[Instance],
    named: bool,
    force: bool,
    forced: impl Fn(Agent) -> Result<()>,
) -> Vec<String> {
    let budgets = Budgets::load(Some(path));
    let now = Utc::now();
    let quota = |i: &Instance| i.quota(path, settings, &budgets);
    let stale: Vec<_> = [Agent::Claude, Agent::Codex]
        .into_iter()
        .flat_map(|adapter| stale_accounts(adapter, instances, quota, now, force))
        .collect();
    let mut lines = Vec::new();
    let mut home_logins = Vec::new();
    for instance in instances {
        let name = instance.account_name();
        let adapter = instance.adapter();
        if matches!(adapter, Agent::Agy | Agent::Cursor | Agent::Devin) {
            if home_logins.contains(&adapter) {
                if force || named {
                    lines.push(format!("{name}: shares an account refreshed above"));
                }
                continue;
            }
            home_logins.push(adapter);
        }
        if adapter == Agent::Agy {
            if force {
                lines.push(match forced(adapter) {
                    Ok(()) => format!("{name}: refreshed"),
                    Err(error) => format!("{name}: not refreshed: {error:#}"),
                });
            }
            continue;
        } else if matches!(adapter, Agent::Cursor | Agent::Devin) {
            // `refresh_quotas` already read it if it was past its interval; `--force` reads now.
            let result = force.then(|| forced(adapter));
            match result {
                Some(Ok(())) => lines.push(format!("{name}: refreshed")),
                Some(Err(error)) => lines.push(format!("{name}: not refreshed: {error:#}")),
                None if named => lines.push(format!(
                    "{name}: read again when older than its interval; --force reads it now"
                )),
                None => {}
            }
        } else if !matches!(instance.adapter(), Agent::Claude | Agent::Codex) {
            if named {
                lines.push(format!("{name}: refresh is not supported for this agent"));
            }
        } else if !stale.iter().any(|s| s.quota_key() == instance.quota_key()) {
            lines.push(format!("{name}: reading is fresh, not refreshed"));
        } else if !stale.iter().any(|s| s.name() == instance.name()) {
            lines.push(format!("{name}: shares an account refreshed above"));
        } else {
            let mut config = Config::default();
            instance.configure(&mut config);
            let result = instance.bind_login(&mut config).and_then(|()| {
                if instance.adapter() == Agent::Codex {
                    roomia_core::adapters::codex::refresh_quota(&config)
                } else {
                    roomia_core::adapters::claude::refresh_quota(&config)
                }
            });
            lines.push(match result {
                Ok(()) => format!("{name}: refreshed"),
                Err(error) => format!("{name}: not refreshed: {error:#}"),
            });
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use chrono::TimeDelta;
    use roomia_core::quota::{Limits, Reading, Window};

    use super::*;

    #[test]
    fn selects_only_stale_claude_instances() {
        crate::with_test_home(
            "instances::tests::selects_only_stale_claude_instances",
            |home| {
                let now = Utc::now();
                let quota = |name: &str, age: Option<TimeDelta>| Quota {
                    agent: name.into(),
                    windows: vec![Window {
                        name: "5 h".into(),
                        used: Reading::Exact(10.0),
                        resets_at: None,
                        read_at: age.map(|age| now - age),
                        credits: None,
                    }],
                    limits: Limits::default(),
                    plan: None,
                    error: None,
                };
                let all = [
                    ("claude1", "claude"),
                    ("claude2", "claude"),
                    ("claude3", "claude"),
                    ("codex1", "codex"),
                ]
                .map(|(name, adapter)| {
                    std::fs::create_dir(home.join(name)).unwrap();
                    let settings = Settings::parse_at(
                        &format!("[{name}]\nadapter = {adapter:?}\nconfig_dir = {name:?}\n"),
                        home,
                    )
                    .unwrap();
                    Instance::resolve_at(home, &settings, name).unwrap()
                });
                let picked = stale_accounts(
                    Agent::Claude,
                    &all,
                    |instance| match instance.name() {
                        "claude1" => quota("claude", Some(TimeDelta::minutes(29))),
                        "claude2" => quota("claude2", Some(TimeDelta::minutes(30))),
                        "claude3" => quota("claude3", None),
                        _ => quota("codex", Some(TimeDelta::hours(9))),
                    },
                    now,
                    false,
                );
                let names: Vec<_> = picked.iter().map(|i| i.name()).collect();
                assert_eq!(names, ["claude2", "claude3"]);
                let forced = stale_accounts(
                    Agent::Claude,
                    &all,
                    |_| quota("claude", Some(TimeDelta::minutes(1))),
                    now,
                    true,
                );
                let names: Vec<_> = forced.iter().map(|i| i.name()).collect();
                assert_eq!(names, ["claude1", "claude2", "claude3"]);
            },
        );
    }

    #[test]
    fn a_recent_reading_from_before_the_reset_is_stale_when_capped() {
        crate::with_test_home(
            "instances::tests::a_recent_reading_from_before_the_reset_is_stale_when_capped",
            |_| {
                quota::set_budget("claude", quota::Period::FiveHour, None, 90).unwrap();
                let now = Utc::now();
                let mut reading = Quota {
                    agent: "claude".into(),
                    windows: vec![Window {
                        name: "5 h".into(),
                        used: Reading::Exact(10.0),
                        resets_at: Some(now),
                        read_at: Some(now - TimeDelta::minutes(5)),
                        credits: None,
                    }],
                    limits: Budgets::load(None).effective("claude", "claude"),
                    plan: None,
                    error: None,
                };
                let refusal = reading.check_caps(Default::default(), now).unwrap_err();
                assert!(refusal.to_string().contains("predates the window reset"));
                assert!(is_stale(&reading, now));

                reading.windows[0].resets_at = Some(now + TimeDelta::hours(1));
                reading.check_caps(Default::default(), now).unwrap();
                assert!(!is_stale(&reading, now));
            },
        );
    }

    #[test]
    fn a_forced_refresh_runs_each_home_login_once() {
        crate::with_test_home(
            "instances::tests::a_forced_refresh_runs_each_home_login_once",
            |home| {
                let settings = Settings::parse_at(
                    "[cursor2]\nadapter = 'cursor'\n[devin2]\nadapter = 'devin'\n",
                    home,
                )
                .unwrap();
                let all = ["cursor", "cursor2", "devin", "devin2"]
                    .map(|name| Instance::resolve_at(home, &settings, name).unwrap());
                let runs = std::cell::RefCell::new(Vec::new());
                let lines = refresh_accounts_with(home, &settings, &all, true, true, |adapter| {
                    runs.borrow_mut().push(adapter);
                    Ok(())
                });
                assert_eq!(*runs.borrow(), [Agent::Cursor, Agent::Devin]);
                assert_eq!(
                    lines,
                    [
                        "cursor: refreshed",
                        "cursor: shares an account refreshed above",
                        "devin: refreshed",
                        "devin: shares an account refreshed above",
                    ]
                );
            },
        );
    }
}
