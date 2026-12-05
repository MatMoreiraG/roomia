//! The parts of a Claude Code status report shown in the leader pane.

use serde_json::Value;

#[derive(Debug, PartialEq, Eq)]
pub struct LeaderStatus {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub context: Option<Usage>,
    pub five_hour: Option<Usage>,
}

impl LeaderStatus {
    pub fn parse(json: &[u8]) -> Option<Self> {
        let input: Value = serde_json::from_slice(json).ok()?;
        let status = Self {
            model: text(&input["model"]["display_name"]),
            effort: text(&input["effort"]["level"]),
            context: Usage::from_json(&input["context_window"]["used_percentage"]),
            five_hour: Usage::from_json(&input["rate_limits"]["five_hour"]["used_percentage"]),
        };
        (status.model.is_some()
            || status.effort.is_some()
            || status.context.is_some()
            || status.five_hour.is_some())
        .then_some(status)
    }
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
        let used = value.as_f64()?;
        Some(Self {
            // Match printf "%.0f", including ties.
            percent: used.round_ties_even() as i64,
        })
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
