//! The parts of a Claude Code status report shown in the leader pane.

use std::path::{Path, PathBuf};

use serde_json::Value;

#[derive(Debug, PartialEq, Eq)]
pub struct LeaderStatus {
    /// The conversation file of the reporting session (see [`session_transcript`]).
    pub transcript: Option<PathBuf>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub context: Option<Usage>,
    /// `context` is measured against the auto-compact window, not the model's.
    pub compact_window: bool,
    pub five_hour: Option<Usage>,
}

impl LeaderStatus {
    pub fn parse(json: &[u8]) -> Option<Self> {
        let input: Value = serde_json::from_slice(json).ok()?;
        let against_window = compact_window_usage(&input);
        let status = Self {
            transcript: session_transcript(&input),
            model: text(&input["model"]["display_name"]),
            effort: text(&input["effort"]["level"]),
            compact_window: against_window.is_some(),
            context: against_window
                .or_else(|| Usage::from_json(&input["context_window"]["used_percentage"])),
            five_hour: Usage::from_json(&input["rate_limits"]["five_hour"]["used_percentage"]),
        };
        (status.transcript.is_some()
            || status.model.is_some()
            || status.effort.is_some()
            || status.context.is_some()
            || status.five_hour.is_some())
        .then_some(status)
    }

    /// The meter's figure: what is left of the window when `context` is measured against the
    /// auto-compact one (see `compact_window`), else the share of the model's window in use.
    pub fn context_text(&self) -> Option<String> {
        let percent = self.context?.percent;
        Some(if self.compact_window {
            roomia_i18n::t(
                "center.compact_window_left",
                "{left}% left to compact window",
            )
            .replace("{left}", &(100 - percent).max(0).to_string())
        } else {
            format!("{percent}%")
        })
    }
}

/// The context in use as a share of the auto-compact window. With the window `roomia statusline`
/// adds to the report, it is worked out from the token count. Without it, only Claude Code
/// 2.1.336 and newer give `used_percentage` against that window (against the model's whole
/// window when auto-compact is off); older versions always give it against the model's.
fn compact_window_usage(input: &Value) -> Option<Usage> {
    let context = &input["context_window"];
    let Some(window) = input.get("roomia_auto_compact_window") else {
        return reports_compact_share(input)
            .then(|| Usage::from_json(&context["used_percentage"]))
            .flatten();
    };
    let mut window = window.as_u64()?;
    if let Some(size) = context["context_window_size"].as_u64() {
        window = window.min(size);
    }
    let tokens = context["total_input_tokens"].as_u64()?;
    (window > 0).then(|| Usage::rounded(tokens as f64 * 100.0 / window as f64))
}

/// Whether the report's `version` is 2.1.336 or newer. A version that is missing or not three
/// numbers counts as older.
fn reports_compact_share(input: &Value) -> bool {
    let Some(version) = input["version"].as_str() else {
        return false;
    };
    let parts: Option<Vec<u64>> = version.split('.').map(|part| part.parse().ok()).collect();
    match parts.as_deref() {
        Some(&[major, minor, patch]) => (major, minor, patch) >= (2, 1, 336),
        _ => false,
    }
}

/// The only file the chat view follows: the `transcript_path` of the report, when it is an
/// absolute `SESSION.jsonl` named after the report's own `session_id`. Any other path, such as
/// another file of the CLI's account folder, is refused.
fn session_transcript(input: &Value) -> Option<PathBuf> {
    let session = input["session_id"].as_str().filter(|id| !id.is_empty())?;
    let path = Path::new(input["transcript_path"].as_str()?);
    let named = path.file_name()?.to_str()?.strip_suffix(".jsonl")? == session;
    (path.is_absolute() && named).then(|| path.to_owned())
}

fn text(value: &Value) -> Option<String> {
    let text = value.as_str()?;
    (!text.trim().is_empty()).then(|| text.to_owned())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Usage {
    pub percent: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Green,
    Amber,
    Red,
}

impl Usage {
    fn from_json(value: &Value) -> Option<Self> {
        value.as_f64().map(Self::rounded)
    }

    fn rounded(used: f64) -> Self {
        Self {
            // Match printf "%.0f", including ties.
            percent: used.round_ties_even() as i64,
        }
    }

    pub fn level(self) -> Level {
        match self.percent {
            ..50 => Level::Green,
            50..75 => Level::Amber,
            _ => Level::Red,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_leaders_fields_and_rounds_percentages() {
        let status = LeaderStatus::parse(
            br#"{
                "model": {"display_name": "Opus"},
                "effort": {"level": "high"},
                "context_window": {"used_percentage": 48.5},
                "rate_limits": {"five_hour": {"used_percentage": 74.5}}
            }"#,
        )
        .unwrap();
        assert_eq!(status.model.as_deref(), Some("Opus"));
        assert_eq!(status.effort.as_deref(), Some("high"));
        assert_eq!(status.context, Some(Usage { percent: 48 }));
        assert_eq!(status.five_hour, Some(Usage { percent: 74 }));
    }

    #[test]
    fn missing_fields_stay_missing_and_zero_is_a_reading() {
        let status = LeaderStatus::parse(
            br#"{
                "model": {"id": "opus"},
                "effort": {"level": ""},
                "context_window": {"used_percentage": 0},
                "rate_limits": {"five_hour": {"resets_at": 123}}
            }"#,
        )
        .unwrap();
        assert_eq!(status.model, None);
        assert_eq!(status.effort, None);
        assert_eq!(status.context, Some(Usage { percent: 0 }));
        assert_eq!(status.five_hour, None);
        for input in ["", "{}", "{", "null", r#"{"model":{"display_name":123}}"#] {
            assert_eq!(LeaderStatus::parse(input.as_bytes()), None);
        }
    }

    #[test]
    fn a_known_compact_window_replaces_the_share_of_the_whole_window() {
        let parse = |extra: &str| {
            let report = format!(
                r#"{{{extra}"context_window": {{
                    "total_input_tokens": 292116,
                    "context_window_size": 1000000,
                    "used_percentage": 29
                }}}}"#
            );
            LeaderStatus::parse(report.as_bytes()).unwrap()
        };

        let unknown = parse("");
        assert!(!unknown.compact_window);
        assert_eq!(unknown.context_text().as_deref(), Some("29%"));

        let known = parse(r#""roomia_auto_compact_window": 300000,"#);
        assert!(known.compact_window);
        assert_eq!(known.context, Some(Usage { percent: 97 }));
        assert_eq!(
            known.context_text().as_deref(),
            Some("3% left to compact window")
        );

        let past = parse(r#""roomia_auto_compact_window": 200000,"#);
        assert_eq!(
            past.context_text().as_deref(),
            Some("0% left to compact window")
        );

        // A window over the model's cannot put compaction further away.
        let larger = parse(r#""roomia_auto_compact_window": 2000000,"#);
        assert_eq!(larger.context, Some(Usage { percent: 29 }));
    }

    #[test]
    fn a_window_without_a_token_count_keeps_the_reported_share() {
        let status = LeaderStatus::parse(
            br#"{"roomia_auto_compact_window": 300000,
                "context_window": {"used_percentage": 29}}"#,
        )
        .unwrap();
        assert!(!status.compact_window);
        assert_eq!(status.context_text().as_deref(), Some("29%"));
    }

    #[test]
    fn newer_versions_report_the_share_of_the_compact_window() {
        let parse = |extra: &str| {
            let report = format!(
                r#"{{{extra}"context_window": {{
                    "total_input_tokens": 150000,
                    "context_window_size": 1000000,
                    "used_percentage": 50
                }}}}"#
            );
            LeaderStatus::parse(report.as_bytes()).unwrap()
        };

        for version in ["2.1.336", "2.1.1000", "2.2.0", "2.10.0", "10.0.0"] {
            let status = parse(&format!(r#""version": "{version}","#));
            assert!(status.compact_window, "{version}");
            assert_eq!(status.context, Some(Usage { percent: 50 }), "{version}");
            assert_eq!(
                status.context_text().as_deref(),
                Some("50% left to compact window"),
                "{version}"
            );
        }

        for version in ["2.1.335", "2.1.99", "2.0.999", "1.9.400", "2.1", "new", ""] {
            let status = parse(&format!(r#""version": "{version}","#));
            assert!(!status.compact_window, "{version}");
            assert_eq!(status.context_text().as_deref(), Some("50%"), "{version}");
        }
        assert!(!parse("").compact_window);

        // The window `roomia statusline` adds still decides when it is there.
        let added = parse(r#""version": "2.1.336", "roomia_auto_compact_window": 200000,"#);
        assert!(added.compact_window);
        assert_eq!(added.context, Some(Usage { percent: 75 }));

        let unread =
            LeaderStatus::parse(br#"{"version": "2.1.336", "model": {"display_name": "Opus"}}"#)
                .unwrap();
        assert!(!unread.compact_window);
        assert_eq!(unread.context, None);
    }

    #[test]
    fn only_the_reporting_sessions_own_transcript_is_followed() {
        // A path without a drive is not absolute on Windows.
        let root = if cfg!(windows) { "C:" } else { "" };
        let transcript = |session: &str, path: &str| {
            session_transcript(&serde_json::json!({
                "session_id": session,
                "transcript_path": path,
            }))
        };
        let own = format!("{root}/home/u/.claude/projects/p/s-1.jsonl");
        assert_eq!(transcript("s-1", &own), Some(PathBuf::from(&own)));
        for (session, path) in [
            ("s-1", "/home/u/.claude/projects/p/s-2.jsonl"),
            ("s-1", "/home/u/.claude/.credentials.json"),
            ("s-1", "/home/u/.claude/history.jsonl"),
            ("s-1", "s-1.jsonl"),
            ("s-1", "/home/u/.claude/projects/p/s-1"),
            ("", "/home/u/.claude/projects/p/.jsonl"),
            ("s-1", ""),
        ] {
            let path = if path.starts_with('/') {
                format!("{root}{path}")
            } else {
                path.to_owned()
            };
            assert_eq!(transcript(session, &path), None, "{session} {path}");
        }
        let followed = format!("{root}/t/a.jsonl");
        let input = serde_json::json!({"session_id": "a", "transcript_path": followed});
        let status = LeaderStatus::parse(input.to_string().as_bytes()).unwrap();
        assert_eq!(status.transcript, Some(PathBuf::from(&followed)));
    }

    #[test]
    fn colours_follow_the_displayed_percentage() {
        for (json, expected, level) in [
            ("49.4", 49, Level::Green),
            ("49.5", 50, Level::Amber),
            ("74.4", 74, Level::Amber),
            ("74.6", 75, Level::Red),
            ("100", 100, Level::Red),
        ] {
            let value = serde_json::from_str(json).unwrap();
            let usage = Usage::from_json(&value).unwrap();
            assert_eq!(usage.percent, expected);
            assert_eq!(usage.level(), level);
        }
    }
}
