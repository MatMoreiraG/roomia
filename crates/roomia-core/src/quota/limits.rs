use std::{
    collections::BTreeMap,
    env, fs, io,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::Serialize;

use super::{Reading, Window};

#[derive(Clone, Copy, Debug)]
pub(crate) enum Period {
    Weekly,
    FiveHour,
}

impl Period {
    const ALL: [Self; 2] = [Self::Weekly, Self::FiveHour];

    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Weekly => "weekly",
            Self::FiveHour => "five_hour",
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Weekly => "Weekly",
            Self::FiveHour => "5 h",
        }
    }

    pub(crate) fn supported(self, adapter: &str) -> bool {
        matches!(adapter, "claude" | "codex") || adapter == "agy" && matches!(self, Self::Weekly)
    }
}

pub fn config_root() -> Option<PathBuf> {
    env::var_os("XDG_CONFIG_HOME")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .map(|path| path.join("roomia"))
}

#[derive(Clone, Debug, Default)]
pub struct Budgets {
    path: PathBuf,
    accounts: BTreeMap<String, [u8; 2]>,
}

impl Budgets {
    pub fn load() -> Result<Self> {
        let Some(path) = config_root().map(|dir| dir.join("budgets")) else {
            return Ok(Self::default());
        };
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
        };
        let mut accounts = BTreeMap::new();
        for (line, text) in text.lines().enumerate() {
            let text = text.split('#').next().unwrap_or_default();
            let mut fields = text.split_whitespace();
            let Some(name) = fields.next() else { continue };
            let parse = || -> Result<[u8; 2]> {
                let mut fields = fields;
                let mut values = [100; 2];
                for (value, period) in values.iter_mut().zip(Period::ALL) {
                    let key = period.key();
                    *value = fields
                        .next()
                        .and_then(|field| field.parse::<u8>().ok())
                        .filter(|value| *value <= 100)
                        .with_context(|| {
                            format!("{name} {key} must be an integer from 0 to 100")
                        })?;
                }
                ensure!(
                    fields.next().is_none(),
                    "expected name weekly_cap five_hour_cap"
                );
                Ok(values)
            };
            let values = parse().with_context(|| format!("{}:{}", path.display(), line + 1))?;
            ensure!(
                accounts.insert(name.to_owned(), values).is_none(),
                "{}:{}: duplicate budget for {name}",
                path.display(),
                line + 1
            );
        }
        Ok(Self { path, accounts })
    }

    pub(crate) fn limit(&self, account: &str, period: Period) -> Option<Limit> {
        let percent = self.accounts.get(account)?[period as usize];
        Some(Limit {
            percent,
            key: format!("{account} {}", period.key()),
            path: self.path.clone(),
        })
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Limit {
    pub percent: u8,
    pub key: String,
    pub path: PathBuf,
}

#[derive(Clone, Debug, Default)]
pub struct Limits(pub(crate) Vec<(Period, Limit)>);

impl Limits {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn for_window(&self, window: &Window) -> Option<&Limit> {
        self.0
            .iter()
            .find_map(|(period, limit)| (period.label() == window.name).then_some(limit))
    }

    pub(crate) fn missing_windows<'a>(
        &'a self,
        windows: &'a [Window],
    ) -> impl Iterator<Item = Window> + 'a {
        self.0
            .iter()
            .filter(|(period, _)| !windows.iter().any(|window| window.name == period.label()))
            .map(|(period, _)| Window {
                name: period.label().into(),
                used: Reading::Unknown,
                resets_at: None,
                read_at: None,
                credits: None,
            })
    }

    pub(crate) fn periods() -> impl Iterator<Item = Period> {
        Period::ALL.into_iter()
    }
}

impl Limit {
    pub(crate) fn routing(path: &Path, instance: &str, period: Period, percent: u8) -> Self {
        Self {
            percent,
            key: format!("{instance}.limits.{}", period.key()),
            path: path.join("routing.toml"),
        }
    }

    pub fn reached(&self, reading: Reading) -> bool {
        self.percent == 0
            || self.percent < 100
                && reading
                    .minimum_used()
                    .is_some_and(|used| used >= f32::from(self.percent))
    }

    /// Like [`Limit::reached`], counting `ahead` more points of use that are expected before the
    /// next reading.
    pub(crate) fn reached_by(&self, reading: Reading, ahead: f32) -> bool {
        self.percent == 0
            || self.percent < 100
                && reading
                    .minimum_used()
                    .is_some_and(|used| used + ahead >= f32::from(self.percent))
    }

    pub fn share_used(&self, reading: Reading) -> Option<f32> {
        let used = reading.minimum_used()?;
        (self.percent > 0).then(|| 100.0 * used / f32::from(self.percent))
    }

    pub fn display(&self, window: &Window) -> String {
        let share = self.percent;
        let reading = match window.used {
            Reading::Exact(value) => format!("{value:.0}%"),
            Reading::Estimate(value) => format!("~{value:.0}%"),
            Reading::Range(low, high) => format!("~{:.0}–{:.0}%", low.floor(), high.ceil()),
            Reading::Limited => "100%".into(),
            Reading::Unknown => "unknown".into(),
        };
        let name = if window.name == "Weekly" {
            "weekly"
        } else {
            "5 h"
        };
        let mut display = format!("{name} {reading} of your {share}% share");
        if share > 0 {
            match window.used {
                Reading::Range(low, high) => {
                    let scale = 100.0 / f32::from(share);
                    display.push_str(&format!(
                        " used ({:.0}–{:.0}%)",
                        (low * scale).floor(),
                        (high * scale).ceil()
                    ));
                }
                _ => {
                    if let Some(relative) = self.share_used(window.used) {
                        display.push_str(&format!(" used ({relative:.0}%)"));
                    }
                }
            }
        }
        if matches!(window.used, Reading::Estimate(_) | Reading::Range(..)) {
            display.push_str(" (estimate)");
        }
        if self.reached(window.used) {
            display.push_str(" · limit reached (reserved for you)");
        }
        display
    }
}

#[derive(Debug)]
pub struct LimitReached(pub(crate) String);

impl std::fmt::Display for LimitReached {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for LimitReached {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{quota::quota, route::Settings};

    #[test]
    fn estimated_readings_use_the_current_usage_and_unknown_does_not_block() -> Result<()> {
        let room = tempfile::tempdir()?;
        fs::write(
            room.path().join("routing.toml"),
            "[agy]\nlimits = { weekly = 10 }",
        )?;
        let settings = Settings::load(room.path())?;
        let limits = settings.account_limits(room.path(), "agy", "agy", None, &Budgets::default());
        let mut quota = quota("agy", vec![], None, None).with_limits(limits);
        assert_eq!(quota.windows[0].used, Reading::Unknown);
        quota.check_limits()?;
        quota.windows[0].used = Reading::Exact(4.0);
        let label =
            |quota: &crate::quota::Quota| quota.display(&quota.windows[0], chrono::Utc::now());
        assert_eq!(label(&quota), "weekly 4% of your 10% share used (40%)");
        quota.windows[0].used = Reading::Estimate(9.9);
        assert!(label(&quota).contains("(estimate)"));
        quota.check_limits()?;
        quota.windows[0].used = Reading::Estimate(10.0);
        let error = quota.check_limits().unwrap_err().to_string();
        assert!(error.contains("(estimate)") && error.contains("agy.limits.weekly"));
        Ok(())
    }

    #[test]
    fn validates_routing_window_names_and_percentages() -> Result<()> {
        let room = tempfile::tempdir()?;
        let path = room.path().join("routing.toml");
        fs::write(&path, "[codex]\nlimits = { five_hour = 0, weekly = 100 }")?;
        Settings::load(room.path())?;
        for (adapter, entry, key) in [
            ("claude", "month = 50", "month"),
            ("agy", "five_hour = 50", "five_hour"),
            ("codex", "weekly = -1", "weekly"),
            ("codex", "weekly = 101", "weekly"),
            ("codex", "weekly = '50'", "weekly"),
        ] {
            fs::write(&path, format!("[{adapter}]\nlimits = {{ {entry} }}"))?;
            let error = Settings::load(room.path()).err().unwrap();
            let message = format!("{error:#}");
            assert!(message.contains("routing.toml") && message.contains(&format!("limits.{key}")));
        }
        Ok(())
    }
}
