use std::{collections::BTreeMap, fs, io, path::Path, str::FromStr, time::Duration};

use anyhow::{Context, Error, Result, bail, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::{
    adapter::Effort,
    call_policy::{
        Continue, Mode, Overrides, PromptOptions, RoomPolicy, SessionOptions, field, known_fields,
        parsed,
    },
    platform::SandboxMode,
    quota::{Quota, Reading},
    roles::{self, AgentRoles},
    room::Room,
    workspace::Access,
};

pub(crate) const DEFAULT_CONFIG: &str = r#"# Higher weights are preferred. Quota headroom breaks weight ties.
# Supported tiers are "junior" and "senior". Omitted settings use defaults.
# Agents inherit calls settings from room.toml unless overridden here.
# An omitted model or effort uses the provider default unless noted.
# An omitted icon uses the provider's built-in status line icon.

[opencode]
# role = "junior"
# default_role = "junior"  # when role = "auto"
# max_role = "junior"
# lock_role = false
# roles = ["intern", "junior"]  # optional explicit lock
# args = []
# workspace = "exclusive"
# tiers = ["junior"]
# enabled = true
# weight = 3
# sandbox = "required"

[copilot]
# role = "junior"
# default_role = "junior"
# max_role = "junior"
# lock_role = false
# roles = ["intern", "junior"]
# args = []
# workspace = "exclusive"
# tiers = ["junior"]
# enabled = true
# weight = 2
# sandbox = "required"

[local]
# roles = ["intern"]  # optional explicit lock
# role = "intern"
# default_role = "intern"
# max_role = "intern"
# lock_role = false
# args = []
# workspace = "exclusive"
# backend = "llamacpp"
# sandbox = "required"  # otherwise inherits the OpenCode setting
# tiers = ["junior"]
# weight = 2

[codex]
# roles = ["intern", "junior", "senior"]  # optional explicit lock
# role = "senior"
# default_role = "senior"
# max_role = "senior"
# lock_role = false
# args = []
# workspace = "shared"
# sandbox = "required"
# tiers = ["junior", "senior"]
# enabled = true
# weight = 2

[agy]
# roles = ["intern", "junior", "senior"]  # optional explicit lock
# role = "senior"
# default_role = "senior"
# max_role = "senior"
# lock_role = false
# args = []
# workspace = "shared"
# sandbox = "required"
# tiers = ["junior", "senior"]
# enabled = true
# weight = 1

[claude]
# roles = ["intern", "junior", "senior"]  # optional explicit lock
# role = "senior"
# default_role = "senior"
# max_role = "senior"
# lock_role = false
# args = []
# workspace = "shared"
# sandbox = "required"
# tiers = ["senior"]
# enabled = true
# weight = 1
"#;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    Junior,
    Senior,
}

impl FromStr for Tier {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "junior" => Ok(Self::Junior),
            "senior" => Ok(Self::Senior),
            _ => bail!("tier must be junior or senior"),
        }
    }
}

impl Tier {
    pub fn name(self) -> &'static str {
        match self {
            Self::Junior => "junior",
            Self::Senior => "senior",
        }
    }
}

pub fn infer_tier(task: &str) -> Tier {
    let lower = task.to_lowercase();
    let words: Vec<_> = lower.split(|c: char| !c.is_alphanumeric()).collect();
    if words.iter().any(|word| {
        matches!(
            *word,
            "design"
                | "architecture"
                | "architectural"
                | "deadlock"
                | "deadlocks"
                | "security"
                | "unclear"
                | "ambiguous"
                | "ambiguity"
        )
    }) || words.contains(&"debug") && words.contains(&"race")
        || words.windows(2).any(|pair| pair == ["race", "condition"])
    {
        Tier::Senior
    } else {
        Tier::Junior
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LocalBackend {
    #[default]
    Llamacpp,
    Lmstudio,
}

#[derive(Debug, PartialEq, Eq)]
struct Strength {
    tiers: Vec<Tier>,
    enabled: bool,
    weight: i64,
    model: Option<String>,
    calls: Overrides,
    args: Vec<String>,
    effort: Option<Effort>,
    icon: Option<String>,
    backend: LocalBackend,
    workspace: Option<Access>,
    role: roles::Assignment,
    sandbox: Option<SandboxMode>,
}

pub struct Settings(BTreeMap<String, Strength>);

impl Default for Settings {
    fn default() -> Self {
        use Tier::{Junior, Senior};
        Self(
            [
                ("opencode", vec![Junior], 3),
                ("copilot", vec![Junior], 2),
                ("local", vec![Junior], 2),
                ("codex", vec![Junior, Senior], 2),
                ("agy", vec![Junior, Senior], 1),
                ("claude", vec![Senior], 1),
            ]
            .into_iter()
            .map(|(name, tiers, weight)| {
                (
                    name.into(),
                    Strength {
                        tiers,
                        enabled: true,
                        weight,
                        model: None,
                        calls: Overrides::default(),
                        args: Vec::new(),
                        effort: None,
                        icon: None,
                        backend: LocalBackend::default(),
                        workspace: None,
                        role: roles::Assignment::default(),
                        sandbox: None,
                    },
                )
            })
            .collect(),
        )
    }
}

impl Settings {
    pub fn load(room: &Path) -> Result<Self> {
        let path = room.join("routing.toml");
        match fs::read_to_string(&path) {
            Ok(text) => Self::parse(&text).with_context(|| format!("reading {}", path.display())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
        }
    }

    pub fn model(&self, agent: &str) -> Option<&str> {
        self.0.get(agent)?.model.as_deref().or(match agent {
            "local" => Some(crate::adapters::local::DEFAULT_MODEL),
            _ => None,
        })
    }

    pub fn icon(&self, agent: &str) -> Option<&str> {
        self.0.get(agent)?.icon.as_deref()
    }

    pub fn local_backend(&self) -> LocalBackend {
        self.0["local"].backend
    }

    pub fn args(&self, agent: &str) -> &[String] {
        self.0.get(agent).map_or(&[], |entry| &entry.args)
    }

    pub fn effort(&self, agent: &str) -> Option<Effort> {
        self.0.get(agent)?.effort
    }

    pub fn call_limits(&self, agent: &str, room: &RoomPolicy) -> (Duration, Duration, Mode) {
        let agent = self.0.get(agent).map(|strength| &strength.calls);
        let timeout = agent
            .and_then(|rules| rules.timeout)
            .unwrap_or(room.timeout);
        let mode = agent.and_then(|rules| rules.mode).unwrap_or(room.mode);
        let hard_timeout = agent
            .and_then(|rules| rules.hard_timeout)
            .unwrap_or(room.hard_timeout);
        (timeout, hard_timeout, mode)
    }

    pub fn call_prompt(&self, agent: &str, room: &RoomPolicy) -> PromptOptions {
        let Some(agent) = self.0.get(agent).map(|strength| &strength.calls) else {
            return room.prompt;
        };
        PromptOptions {
            notes: agent.notes.unwrap_or(room.prompt.notes),
            reply_lines: agent.reply_lines.unwrap_or(room.prompt.reply_lines),
        }
    }

    pub fn call_sessions(&self, agent: &str, room: &RoomPolicy) -> SessionOptions {
        let Some(agent) = self.0.get(agent).map(|strength| &strength.calls) else {
            return room.sessions.clone();
        };
        SessionOptions {
            continuation: agent
                .resume
                .map_or_else(|| room.sessions.continuation.clone(), Continue::Latest),
            max_context: agent.max_context.unwrap_or(room.sessions.max_context),
            on_max_context: agent.on_max_context.unwrap_or(room.sessions.on_max_context),
        }
    }

    pub(crate) fn sandbox_mode(&self, agent: &str, trusted: bool) -> SandboxMode {
        let default = SandboxMode::Required;
        if !trusted {
            return default;
        }
        self.0
            .get(agent)
            .and_then(|entry| entry.sandbox)
            .or_else(|| {
                (agent == "local")
                    .then_some(self.0["opencode"].sandbox)
                    .flatten()
            })
            .unwrap_or(default)
    }

    pub fn agent_roles(&self, agent: &str, policy: &roles::Policy) -> Result<AgentRoles> {
        let default = roles::Assignment::default();
        policy.agent(
            agent,
            self.0.get(agent).map_or(&default, |entry| &entry.role),
        )
    }

    pub fn authorize_role(
        &self,
        room: &Room,
        policy: &roles::Policy,
        agent: &str,
        requested: Option<&str>,
        ask: impl FnOnce(&str) -> Result<Option<bool>>,
    ) -> Result<String> {
        // Only resolve the assignment here. The execution path rechecks the live policy.
        Ok(self.resolve_role(room, policy, agent, requested, ask)?.name)
    }

    pub(crate) fn resolve_role(
        &self,
        room: &Room,
        policy: &roles::Policy,
        agent: &str,
        requested: Option<&str>,
        ask: impl FnOnce(&str) -> Result<Option<bool>>,
    ) -> Result<roles::Resolved> {
        let default = roles::Assignment::default();
        policy.resolve(
            room,
            agent,
            self.0.get(agent).map_or(&default, |entry| &entry.role),
            requested,
            ask,
        )
    }

    pub fn ignored_settings(&self, room: &RoomPolicy, roles: &roles::Policy) -> Vec<String> {
        if roles.trusted {
            return Vec::new();
        }
        let mut ignored = roles.ignored.clone();
        for (agent, entry) in &self.0 {
            entry.role.ignored(agent, &mut ignored);
            if !entry.args.is_empty() {
                ignored.push(format!("{agent}.args"));
            }
            if entry
                .sandbox
                .is_some_and(|mode| mode != self.sandbox_mode(agent, false))
            {
                ignored.push(format!("{agent}.sandbox"));
            }
            if roles::default_role(agent) != "senior" && entry.workspace == Some(Access::Shared) {
                ignored.push(format!("{agent}.workspace"));
            }
        }
        if room.default_junior == Access::Shared {
            ignored.push("workspace.default_junior".into());
        }
        ignored.push("backlog.verify".into());
        ignored
    }

    pub(crate) fn role_access(
        &self,
        agent: &str,
        room: &RoomPolicy,
        policy: &roles::Policy,
        role: &roles::Resolved,
    ) -> Access {
        let senior = role.capabilities.rank >= 2;
        let access = self
            .0
            .get(agent)
            .and_then(|entry| entry.workspace)
            .unwrap_or(if senior {
                room.default_senior
            } else {
                room.default_junior
            });
        if !policy.trusted && !senior {
            Access::Exclusive
        } else {
            access
        }
    }

    pub fn workspace_access(&self, agent: &str, room: &RoomPolicy) -> Access {
        let Some(strength) = self.0.get(agent) else {
            return room.default_junior;
        };
        strength
            .workspace
            .unwrap_or(if strength.tiers.contains(&Tier::Senior) {
                room.default_senior
            } else {
                room.default_junior
            })
    }

    fn parse(text: &str) -> Result<Self> {
        let mut settings = Self::default();
        let root: toml::Table = toml::from_str(text)?;
        for (name, value) in root {
            let strength = settings
                .0
                .get_mut(&name)
                .with_context(|| format!("unknown adapter {name}"))?;
            let apply = || -> Result<()> {
                let mut table: toml::Table = value.try_into()?;
                strength.sandbox = field(&mut table, "sandbox")?;
                if name == "local" {
                    strength.backend = field(&mut table, "backend")?.unwrap_or_default();
                }
                strength.calls = Overrides::take(&mut table)?;
                strength.icon = field::<String>(&mut table, "icon")?;
                if let Some(icon) = &strength.icon {
                    ensure!(
                        !icon.trim().is_empty() && !icon.chars().any(char::is_control),
                        "icon must be nonempty and contain no control characters"
                    );
                }
                strength.model = field(&mut table, "model")?;
                strength.effort = parsed(&mut table, "effort")?;
                strength.workspace = field(&mut table, "workspace")?;
                strength.role = roles::Assignment::take(&mut table)?;
                strength.args = field(&mut table, "args")
                    .context("args must be an array of strings")?
                    .unwrap_or_default();
                ensure!(
                    !strength.args.iter().any(|arg| arg.contains('\0')),
                    "args contains a NUL byte"
                );
                strength.enabled = field(&mut table, "enabled")?.unwrap_or(strength.enabled);
                strength.weight = field(&mut table, "weight")?.unwrap_or(strength.weight);
                if let Some(tiers) = field(&mut table, "tiers")? {
                    strength.tiers = tiers;
                }
                known_fields(&table, &name)
            };
            apply().with_context(|| format!("[{name}]"))?;
        }
        Ok(settings)
    }
}

#[derive(Debug, Serialize)]
pub struct Candidate {
    pub agent: String,
    pub model: Option<String>,
    pub weight: i64,
    /// None: no weekly reading. Unlimited for free models, unknown (ranked last) for paid ones.
    pub headroom_per_day: Option<f64>,
    pub free: bool,
}

impl Candidate {
    pub fn headroom_description(&self) -> String {
        self.headroom_per_day.map_or_else(
            || {
                if self.free {
                    format!(
                        "{}, unlimited headroom",
                        if self.agent == "local" {
                            "local"
                        } else {
                            "free"
                        }
                    )
                } else {
                    "unknown headroom (no quota reading yet)".into()
                }
            },
            |value| format!("{value:.1}%/day headroom"),
        )
    }
}

#[derive(Debug, Serialize)]
pub struct Decision {
    pub agent: String,
    pub model: Option<String>,
    pub reason: String,
    pub ranked: Vec<Candidate>,
}

pub fn route(
    task: &str,
    tier: Option<Tier>,
    quotas: &[Quota],
    settings: &Settings,
    now: DateTime<Utc>,
    local_available: impl Fn() -> bool,
) -> Result<Decision> {
    let tier = tier.unwrap_or_else(|| infer_tier(task));
    let mut ranked: Vec<_> = quotas
        .iter()
        .filter_map(|quota| {
            let strength = settings.0.get(&quota.agent)?;
            if !strength.enabled || !strength.tiers.contains(&tier) {
                return None;
            }
            if quota.agent == "local" && !local_available() {
                return None;
            }
            let mut headroom = None::<f64>;
            for window in &quota.windows {
                let used = match window.used {
                    Reading::Exact(used) | Reading::Range(_, used) => f64::from(used),
                    Reading::Unknown => continue,
                };
                let reset = window.resets_at.map(|reset| reset - now);
                match window.name.as_str() {
                    "5 h" if used >= 90.0 => return None,
                    "Weekly" if used >= 95.0 => return None,
                    "Weekly" => {
                        let days =
                            reset.map_or(7.0, |duration| duration.as_seconds_f64() / 86400.0);
                        let daily = (100.0 - used) / days.max(0.5);
                        headroom = Some(headroom.map_or(daily, |previous| previous.min(daily)));
                    }
                    _ => {}
                }
            }
            Some(Candidate {
                agent: quota.agent.clone(),
                model: settings.model(&quota.agent).map(str::to_owned),
                weight: strength.weight,
                headroom_per_day: headroom,
                free: matches!(quota.plan.as_deref(), Some("free" | "local")),
            })
        })
        .collect();
    // A paid agent whose quota was never read is ranked after the ones with known headroom (pessimistic).
    let score = |candidate: &Candidate| match candidate.headroom_per_day {
        Some(value) => value,
        None if candidate.free => f64::INFINITY,
        None => -1.0,
    };
    ranked.sort_by(|a, b| {
        b.weight
            .cmp(&a.weight)
            .then_with(|| score(b).total_cmp(&score(a)))
            .then_with(|| a.agent.cmp(&b.agent))
    });
    let chosen = ranked
        .first()
        .with_context(|| format!("no eligible installed adapter for a {} task", tier.name()))?;
    let details = if chosen.free {
        if chosen.agent == "local" {
            "local".into()
        } else {
            "free".into()
        }
    } else {
        chosen.headroom_description()
    };
    let mut reason = format!("{}: {} task, {details}", chosen.agent, tier.name());
    if let Some(next) = ranked.get(1) {
        if chosen.weight > next.weight {
            reason.push_str(&format!(
                "; weight {} vs {} {}",
                chosen.weight, next.agent, next.weight
            ));
        } else if score(chosen) > score(next) {
            reason.push_str(&format!(
                " vs {} {}",
                next.agent,
                next.headroom_description()
            ));
        }
    }
    Ok(Decision {
        agent: chosen.agent.clone(),
        model: chosen.model.clone(),
        reason,
        ranked,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{quota::Window, room::Room};

    #[test]
    fn workspace_role_defaults_and_agent_overrides() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let config = dir.path().join("room.toml");
        fs::write(
            &config,
            "[workspace]\ndefault_junior = 'shared'\ndefault_senior = 'exclusive'",
        )?;
        let policy = RoomPolicy::load(dir.path())?;
        let settings =
            Settings::parse("[opencode]\nworkspace = 'exclusive'\n[codex]\ntiers = ['junior']")?;
        assert_eq!(settings.workspace_access("codex", &policy), Access::Shared);
        assert_eq!(
            settings.workspace_access("claude", &policy),
            Access::Exclusive
        );
        assert_eq!(
            settings.workspace_access("opencode", &policy),
            Access::Exclusive
        );
        assert!(
            format!("{:#}", Settings::parse("[unknown]").err().unwrap())
                .contains("unknown adapter unknown")
        );
        assert!(
            format!(
                "{:#}",
                Settings::parse("[codex]\nworkspace = 'wrong'")
                    .err()
                    .unwrap()
            )
            .contains("workspace")
        );
        Ok(())
    }

    #[test]
    fn loads_extra_args_and_effort_with_file_context_on_errors() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("routing.toml");
        fs::write(
            &path,
            r#"
[codex]
args = [
    "--search",
    '--add-dir',
    "a,b # c",
    "-c",
    "name=\"quoted\"",
]
effort = "max"
"#,
        )?;
        let settings = Settings::load(dir.path())?;
        assert_eq!(
            settings.args("codex"),
            ["--search", "--add-dir", "a,b # c", "-c", "name=\"quoted\""]
        );
        assert_eq!(settings.effort("codex"), Some(Effort::Max));
        assert!(settings.args("claude").is_empty());
        assert_eq!(settings.effort("claude"), None);
        for (line, reason) in [
            ("args = [false]", "array of strings"),
            ("effort = 'ultra'", "unsupported effort"),
        ] {
            fs::write(&path, format!("[codex]\n{line}"))?;
            let error = format!("{:#}", Settings::load(dir.path()).err().unwrap());
            assert!(
                error.contains("routing.toml") && error.contains(reason),
                "{error}"
            );
        }
        Ok(())
    }

    #[test]
    fn infers_tiers_from_words_and_phrases() {
        for task in [
            "Design a storage layer",
            "Evaluate the ARCHITECTURE",
            "Debug a thread race",
            "Fix the deadlock",
            "Review security",
            "The requirements are unclear",
            "Resolve ambiguous behavior",
        ] {
            assert_eq!(infer_tier(task), Tier::Senior, "{task}");
        }
        assert_eq!(
            infer_tier("Rename designations and format files"),
            Tier::Junior
        );
    }

    #[test]
    fn ranks_with_weight_headroom_and_exhaustion() -> Result<()> {
        let settings = Settings::parse(
            "[agy]\nweight = 2\n[claude]\nweight = 10\ntiers = ['junior', 'senior']",
        )?;
        let now = DateTime::from_timestamp_secs(0).unwrap();
        let window = |name: &str, used, seconds| Window {
            name: name.into(),
            used,
            resets_at: DateTime::from_timestamp_secs(seconds),
            read_at: Some(now),
        };
        let quota = |agent: &str, windows, plan: Option<&str>| Quota {
            agent: agent.into(),
            windows,
            plan: plan.map(str::to_owned),
            error: None,
        };
        let mut quotas = [
            quota(
                "opencode",
                vec![window("Weekly", Reading::Unknown, 86400)],
                Some("free"),
            ),
            quota(
                "agy",
                vec![window("Weekly", Reading::Range(60.0, 85.0), 17280)],
                None,
            ),
            quota(
                "codex",
                vec![window("Weekly", Reading::Exact(65.0), 86400)],
                None,
            ),
            quota(
                "claude",
                vec![window("5 h", Reading::Range(87.0, 90.0), 3600)],
                None,
            ),
        ];
        let decision = route("Format files", None, &quotas, &settings, now, || true)?;
        assert_eq!(decision.agent, "opencode");
        assert!(decision.reason.contains("free"));
        let ranking: Vec<_> = decision
            .ranked
            .iter()
            .map(|candidate| (candidate.agent.as_str(), candidate.headroom_per_day))
            .collect();
        assert_eq!(
            ranking,
            [
                ("opencode", None),
                ("codex", Some(35.0)),
                ("agy", Some(30.0))
            ]
        );

        let decision = route(
            "Format files",
            Some(Tier::Senior),
            &quotas,
            &settings,
            now,
            || true,
        )?;
        assert_eq!(decision.agent, "codex");
        assert!(decision.reason.contains("35.0%/day"));
        quotas[2].windows[0].used = Reading::Exact(95.0);
        let decision = route("Design a cache", None, &quotas, &settings, now, || true)?;
        assert_eq!(decision.agent, "agy");
        assert_eq!(decision.ranked.len(), 1);

        // A paid agent whose quota was never read ranks after one with known headroom, at equal weight.
        let settings = Settings::parse("[agy]\nweight = 1\n[claude]\nweight = 1")?;
        let quotas = [
            quota("claude", Vec::new(), None),
            quota(
                "agy",
                vec![window("Weekly", Reading::Exact(90.0), 86400)],
                None,
            ),
        ];
        let decision = route("Design a cache", None, &quotas, &settings, now, || true)?;
        assert_eq!(decision.agent, "agy");
        assert!(
            decision.ranked[1]
                .headroom_description()
                .contains("unknown")
        );
        Ok(())
    }

    #[test]
    fn skips_local_when_power_check_fails() -> Result<()> {
        let quotas = [
            crate::adapters::local::quota(),
            crate::adapters::opencode::quota(),
        ];
        let settings = Settings::default();
        let now = Utc::now();
        let decision = route("format", None, &quotas, &settings, now, || false)?;
        assert_eq!(decision.agent, "opencode");
        assert_eq!(decision.ranked.len(), 1);
        let decision = route("format", None, &quotas, &settings, now, || true)?;
        assert_eq!(decision.agent, "opencode");
        assert_eq!(decision.ranked[1].agent, "local");
        assert!(decision.ranked[1].free);
        Ok(())
    }

    #[test]
    fn loads_defaults_and_preserves_room_overrides() -> Result<()> {
        let dir = tempfile::tempdir()?;
        assert_eq!(Settings::load(dir.path())?.model("opencode"), None);
        Room::init(dir.path())?;
        let settings = Settings::load(dir.path())?;
        assert_eq!(
            settings.model("opencode"),
            Some("opencode/deepseek-v4.1-flash-free")
        );
        assert_eq!(settings.model("codex"), None);
        fs::write(
            dir.path().join("routing.toml"),
            r#"
[opencode]
enabled = false # Temporarily unavailable

[claude]
tiers = [
    "junior",
    'senior',
]
weight = 5
model = 'example/claude' # Model override
"#,
        )?;
        Room::init(dir.path())?;
        let settings = Settings::load(dir.path())?;
        assert!(!settings.0["opencode"].enabled);
        assert_eq!(settings.model("opencode"), None);
        assert_eq!(settings.model("claude"), Some("example/claude"));
        assert_eq!(settings.0["claude"].weight, 5);
        assert_eq!(settings.0["claude"].tiers, [Tier::Junior, Tier::Senior]);
        assert_eq!(settings.0["codex"], Settings::default().0["codex"]);

        fs::remove_file(dir.path().join("routing.toml"))?;
        Room::open(dir.path())?.ensure_routing_config()?;
        assert_eq!(Settings::load(dir.path())?.0, Settings::default().0);
        Ok(())
    }
}
