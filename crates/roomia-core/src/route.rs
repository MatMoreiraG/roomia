use std::{collections::BTreeMap, fs, io, path::Path, str::FromStr, time::Duration};

use anyhow::{Context, Error, Result, bail, ensure};
use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::{
    adapter::Effort,
    call_policy::{
        Continue, Mode, Overrides, PromptOptions, RoomPolicy, SessionOptions, parse_duration,
        parse_session, quoted, without_comment,
    },
    platform::SandboxMode,
    quota::{Quota, Reading},
};

pub(crate) const DEFAULT_CONFIG: &str = r#"# Higher weights are preferred. Quota headroom breaks weight ties.
# Supported tiers are "junior" and "senior". Omitted settings use defaults.

[opencode]
tiers = ["junior"]
enabled = true
weight = 3
sandbox = "required"

[local]
tiers = ["junior"]
weight = 2

[codex]
tiers = ["junior", "senior"]
enabled = true
weight = 2

[agy]
tiers = ["junior", "senior"]
enabled = true
weight = 1

[claude]
tiers = ["senior"]
enabled = true
weight = 1
"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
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
}

pub struct Settings(BTreeMap<String, Strength>, SandboxMode);

impl Default for Settings {
    fn default() -> Self {
        use Tier::{Junior, Senior};
        Self(
            [
                ("opencode", vec![Junior], 3),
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
                    },
                )
            })
            .collect(),
            SandboxMode::Required,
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

    pub(crate) fn opencode_sandbox(&self) -> SandboxMode {
        self.1
    }

    // Parse the routing file's schema, including multiline tier arrays.
    fn parse(text: &str) -> Result<Self> {
        let mut settings = Self::default();
        let mut section = None;
        let lines = text
            .lines()
            .enumerate()
            .map(|(index, line)| (index + 1, without_comment(line).trim()));
        let mut lines = lines.filter(|(_, line)| !line.is_empty());
        while let Some((number, line)) = lines.next() {
            let mut apply = || -> Result<()> {
                if let Some(name) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                    let name = name.trim();
                    ensure!(settings.0.contains_key(name), "unknown adapter {name}");
                    section = Some(name);
                    return Ok(());
                }
                let (key, value) = line.split_once('=').context("expected key = value")?;
                let (key, value) = (key.trim(), value.trim());
                let name = section.context("expected an adapter section")?;
                let strength = settings.0.get_mut(name).context("unknown adapter")?;
                match key {
                    "sandbox" if name == "opencode" => {
                        settings.1 = match value {
                            "\"required\"" | "'required'" => SandboxMode::Required,
                            "\"best-effort\"" | "'best-effort'" => SandboxMode::BestEffort,
                            "\"off\"" | "'off'" => SandboxMode::Off,
                            _ => bail!("sandbox must be \"required\", \"best-effort\" or \"off\""),
                        };
                    }
                    "icon" => {
                        let icon = quoted(value)?;
                        ensure!(
                            !icon.trim().is_empty() && !icon.chars().any(char::is_control),
                            "icon must be nonempty and contain no control characters"
                        );
                        strength.icon = Some(icon);
                    }
                    "backend" if name == "local" => {
                        strength.backend = match quoted(value)?.as_str() {
                            "llamacpp" => LocalBackend::Llamacpp,
                            "lmstudio" => LocalBackend::Lmstudio,
                            _ => bail!("local backend must be llamacpp or lmstudio"),
                        };
                    }
                    "model" => strength.model = Some(quoted(value)?),
                    "effort" => strength.effort = Some(quoted(value)?.parse()?),
                    "args" => {
                        let mut array = value.to_owned();
                        while array.starts_with('[') && !array.ends_with(']') {
                            array.push(' ');
                            array.push_str(lines.next().context("unclosed args array")?.1);
                        }
                        strength.args =
                            parse_args(&array).context("args must be an array of strings")?;
                    }
                    "timeout" => strength.calls.timeout = Some(parse_duration(&quoted(value)?)?),
                    "hard_timeout" => {
                        strength.calls.hard_timeout = Some(parse_duration(&quoted(value)?)?)
                    }
                    "mode" => strength.calls.mode = Some(quoted(value)?.parse()?),
                    "session" => strength.calls.resume = Some(parse_session(value)?),
                    "max_context" => strength.calls.max_context = Some(value.parse()?),
                    "on_max_context" => {
                        strength.calls.on_max_context = Some(quoted(value)?.parse()?)
                    }
                    "notes" => strength.calls.notes = Some(quoted(value)?.parse()?),
                    "reply_lines" => strength.calls.reply_lines = Some(value.parse()?),
                    "enabled" => strength.enabled = value.parse()?,
                    "weight" => strength.weight = value.parse()?,
                    "tiers" => {
                        let mut array = value.to_owned();
                        while !array.ends_with(']') {
                            array.push_str(lines.next().context("unclosed tiers array")?.1);
                        }
                        let items = array
                            .strip_prefix('[')
                            .and_then(|s| s.strip_suffix(']'))
                            .context("expected a tiers array")?;
                        strength.tiers = items
                            .trim()
                            .trim_end_matches(',')
                            .split(',')
                            .filter(|_| !items.trim().is_empty())
                            .map(|item| {
                                let item = item.trim();
                                let tier = item
                                    .strip_prefix('"')
                                    .and_then(|s| s.strip_suffix('"'))
                                    .or_else(|| {
                                        item.strip_prefix('\'').and_then(|s| s.strip_suffix('\''))
                                    })
                                    .context("expected a quoted tier")?;
                                tier.parse()
                            })
                            .collect::<Result<_>>()?;
                    }
                    _ => bail!("unknown setting {key}"),
                }
                Ok(())
            };
            apply().with_context(|| format!("line {number}"))?;
        }
        Ok(settings)
    }
}

fn parse_args(array: &str) -> Result<Vec<String>> {
    let mut rest = array
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .context("expected a bracketed array")?
        .trim();
    let mut args = Vec::new();
    while !rest.is_empty() {
        let (arg, tail) = if let Some(literal) = rest.strip_prefix('\'') {
            let (arg, tail) = literal
                .split_once('\'')
                .context("unclosed argument string")?;
            (arg.to_owned(), tail)
        } else {
            let mut values = serde_json::Deserializer::from_str(rest).into_iter::<String>();
            let arg = values.next().context("expected a string argument")??;
            (arg, &rest[values.byte_offset()..])
        };
        ensure!(!arg.contains('\0'), "argument contains a NUL byte");
        args.push(arg);
        let tail = tail.trim_start();
        if tail.is_empty() {
            break;
        }
        rest = tail
            .strip_prefix(',')
            .context("expected a comma after argument")?
            .trim_start();
    }
    Ok(args)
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
