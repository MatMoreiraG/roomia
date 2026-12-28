//! Pure data for the Usage → Budgets page: one row per account and window, where each value
//! comes from, paired cap/ask validation and notices for keys the budget reader ignores.
//! Nothing here touches the disk or GPUI; the rules mirror `roomia_core::quota` (limits.rs
//! `Budgets::limit`, `validate_window_budget`, and route.rs `account_limits`).

use chrono::{DateTime, Utc};
use roomia_core::quota::{BudgetsFile, Period};
use roomia_i18n::t;

/// User-facing strings of the Budgets page, routed through `roomia_i18n::t` like the Models page.
pub mod text {
    use super::t;

    pub fn cap_label() -> &'static str {
        t("settings.budgets.cap", "Cap")
    }

    pub fn cap_help() -> &'static str {
        t(
            "settings.budgets.cap_help",
            "Stop delegated calls at this usage percentage (1–100). No approval passes it.",
        )
    }

    pub fn ask_label() -> &'static str {
        t("settings.budgets.ask", "Ask at")
    }

    pub fn ask_help() -> &'static str {
        t(
            "settings.budgets.ask_help",
            "Ask for approval before starting a call once usage reaches this percentage (below the cap).",
        )
    }

    pub fn empty_help() -> &'static str {
        t(
            "settings.budgets.empty_help",
            "Leave empty for no budget limit.",
        )
    }

    pub fn save() -> &'static str {
        t("settings.budgets.save", "Save")
    }

    pub fn effective() -> &'static str {
        t("settings.budgets.effective", "Effective")
    }

    pub fn none() -> &'static str {
        t("settings.budgets.none", "no budget")
    }

    pub fn from_global() -> &'static str {
        t("settings.budgets.from_global", "from budgets.toml")
    }

    pub fn from_room_expires() -> &'static str {
        t(
            "settings.budgets.from_room_expires",
            "from this room, expires",
        )
    }

    pub fn from_room_no_expiry() -> &'static str {
        t(
            "settings.budgets.from_room_no_expiry",
            "from this room, no expiry",
        )
    }

    pub fn from_routing() -> &'static str {
        t("settings.budgets.from_routing", "from routing.toml")
    }

    pub fn built_in() -> &'static str {
        t("settings.budgets.built_in", "built-in default: no budget")
    }

    pub fn ignored_untrusted() -> &'static str {
        t(
            "settings.budgets.ignored_untrusted",
            "ignored: untrusted room",
        )
    }

    pub fn notices_heading() -> &'static str {
        t(
            "settings.budgets.notices_heading",
            "Keys the budget reader ignores",
        )
    }

    pub fn whole_number() -> &'static str {
        t("settings.budgets.whole_number", "must be a whole number")
    }
}

/// Cap and ask text typed on one window, not saved yet. `None` is a field left alone, which
/// keeps the value in the file; `Some("")` clears it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BudgetDraft {
    pub account: String,
    pub period: Period,
    pub cap: Option<String>,
    pub ask: Option<String>,
}

impl BudgetDraft {
    pub fn is(&self, account: &str, period: Period) -> bool {
        self.account == account && self.period == period
    }
}

/// One typed percent: empty is no value; anything but a whole number is refused.
pub fn parse_percent(text: &str) -> Result<Option<i64>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    text.parse()
        .map(Some)
        .map_err(|_| text::whole_number().to_owned())
}

/// Saves both keys of one window with a single `set_window` call, after `validate_pair` accepts
/// them. A refused pair leaves the file untouched.
pub fn save_pair(
    file: &mut BudgetsFile,
    account: &str,
    period: Period,
    cap: Option<i64>,
    ask: Option<i64>,
) -> anyhow::Result<()> {
    let (cap, ask) = validate_pair(period, cap, ask).map_err(|message| anyhow::anyhow!(message))?;
    file.set_window(account, period, ask, cap)?;
    Ok(())
}

/// The budget windows `limits.rs` knows (`Period::ALL`, which is private there). Monthly does
/// not exist in the core. Whether an adapter supports a window is `Period::supported`.
pub const PERIODS: [Period; 2] = [Period::FiveHour, Period::Weekly];

/// The windows an adapter has budgets for (agy has no 5 h window).
pub fn periods_for(adapter: &str) -> Vec<Period> {
    PERIODS
        .into_iter()
        .filter(|period| period.supported(adapter))
        .collect()
}

/// Where the effective value of a row comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Provenance {
    /// `budgets.toml` (or the legacy `budgets` file).
    Global,
    /// A trusted, unexpired `[limits.<account>]` in `room.toml`; `until` is the file's text.
    RoomOverride { until: Option<String> },
    /// `routing.toml` lowers the cap (or supplies it when nothing else does).
    RoutingCap,
    /// Nothing is configured, so the built-in default applies: no budget.
    BuiltInDefault,
    /// `room.toml` has an override, but the room is not trusted, so the reader skips it.
    IgnoredUntrusted { room_cap: Option<u8> },
}

impl Provenance {
    /// The short line that says where the effective value comes from.
    pub fn text(&self) -> String {
        match self {
            Self::Global => text::from_global().to_owned(),
            Self::RoomOverride { until: Some(until) } => {
                format!("{} {until}", text::from_room_expires())
            }
            Self::RoomOverride { until: None } => text::from_room_no_expiry().to_owned(),
            Self::RoutingCap => text::from_routing().to_owned(),
            Self::BuiltInDefault => text::built_in().to_owned(),
            Self::IgnoredUntrusted { .. } => text::ignored_untrusted().to_owned(),
        }
    }
}

/// Raw inputs for one account and window, as the readers see them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BudgetInputs {
    pub general_cap: Option<u8>,
    pub general_ask: Option<u8>,
    pub room: Option<RoomInput>,
    /// Whether the room is trusted (`roomia trust`).
    pub trusted: bool,
    pub routing_cap: Option<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoomInput {
    pub cap: u8,
    /// The `until` text as written, kept for display.
    pub until_text: Option<String>,
    pub until: Option<DateTime<Utc>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Effective {
    pub cap: u8,
    pub ask: Option<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BudgetRow {
    pub account: String,
    pub period: Period,
    /// The cap written in `budgets.toml`.
    pub cap: Option<u8>,
    /// The ask threshold written in `budgets.toml`.
    pub ask: Option<u8>,
    /// What the app enforces; `None` when there is no budget.
    pub effective: Option<Effective>,
    pub provenance: Provenance,
    /// One plain line saying why the effective value is what it is.
    pub explanation: String,
}

impl BudgetRow {
    /// Whether this window has an active limit or non-default provenance worth displaying under
    /// the inputs. A plain unset window with no budget needs no repeated default line.
    pub fn has_status_line(&self) -> bool {
        self.effective.is_some() || self.provenance != Provenance::BuiltInDefault
    }

    /// Resolves one row the way `Budgets::limit` and `Settings::account_limits` do: an unexpired
    /// override of a trusted room replaces the cap (the ask stays only below it), then a lower
    /// `routing.toml` cap wins and removes an ask that is not below it.
    pub fn resolve(
        account: &str,
        period: Period,
        inputs: &BudgetInputs,
        now: DateTime<Utc>,
    ) -> Self {
        let room = inputs.room.as_ref();
        let live_room = room
            .filter(|_| inputs.trusted)
            .filter(|room| room.until.is_none_or(|until| until > now));
        let base = match live_room {
            Some(room) => Some((
                room.cap,
                inputs.general_ask.filter(|&ask| ask < room.cap),
                Provenance::RoomOverride {
                    until: room.until_text.clone(),
                },
            )),
            None => inputs
                .general_cap
                .map(|cap| (cap, inputs.general_ask, Provenance::Global)),
        };
        let resolved = match (base, inputs.routing_cap) {
            (Some((cap, ask, _)), Some(routing)) if routing < cap => Some((
                routing,
                ask.filter(|&ask| ask < routing),
                Provenance::RoutingCap,
            )),
            (Some(base), _) => Some(base),
            (None, Some(routing)) => Some((routing, None, Provenance::RoutingCap)),
            (None, None) => None,
        };
        let ignored = room.filter(|_| !inputs.trusted);
        let (effective, provenance) = match resolved {
            Some((cap, ask, provenance)) => (Some(Effective { cap, ask }), provenance),
            None => (None, Provenance::BuiltInDefault),
        };
        let provenance = match ignored {
            Some(room) => Provenance::IgnoredUntrusted {
                room_cap: Some(room.cap),
            },
            None => provenance,
        };
        let explanation = explain(&provenance, effective, inputs, period);
        Self {
            account: account.to_owned(),
            period,
            cap: inputs.general_cap,
            ask: inputs.general_ask,
            effective,
            provenance,
            explanation,
        }
    }
}

fn explain(
    provenance: &Provenance,
    effective: Option<Effective>,
    inputs: &BudgetInputs,
    period: Period,
) -> String {
    let window = period.label();
    match (provenance, effective) {
        (Provenance::Global, Some(value)) => format!(
            "{window} cap {}% comes from budgets.toml{}.",
            value.cap,
            ask_part(value)
        ),
        (Provenance::RoomOverride { until }, Some(value)) => match until {
            Some(until) => format!(
                "This room sets the {window} cap to {}% until {until}; budgets.toml applies afterwards.",
                value.cap
            ),
            None => format!(
                "This room sets the {window} cap to {}% with no expiry.",
                value.cap
            ),
        },
        (Provenance::RoutingCap, Some(value)) => format!(
            "routing.toml limits the {window} cap to {}%, below the budget{}.",
            value.cap,
            if inputs.general_ask.is_some_and(|ask| ask >= value.cap) {
                ", so the ask threshold is dropped"
            } else {
                ""
            }
        ),
        (Provenance::IgnoredUntrusted { room_cap }, value) => {
            let ignored = room_cap.map_or(String::new(), |cap| format!(" ({cap}%)"));
            match value {
                Some(value) => format!(
                    "The room override{ignored} is ignored until the room is trusted; the {window} cap stays {}%.",
                    value.cap
                ),
                None => format!(
                    "The room override{ignored} is ignored until the room is trusted; there is no {window} budget."
                ),
            }
        }
        _ => format!("No {window} budget is set, so usage is not limited."),
    }
}

fn ask_part(value: Effective) -> String {
    value
        .ask
        .map_or(String::new(), |ask| format!(", asking from {ask}%"))
}

fn percent(prefix: &str, suffix: &str, value: i64) -> Result<u8, String> {
    u8::try_from(value).map_err(|_| format!("{prefix}_{suffix} must be an integer from 1 to 100"))
}

/// Checks a cap and ask threshold together, with the rules `BudgetsFile::set_window` applies:
/// the cap is 1–100, an ask needs a cap, and the ask is at least 1 and below the cap. An empty
/// pair is valid (it removes the window). The UI saves both values with one `set_window` call.
pub fn validate_pair(
    period: Period,
    cap: Option<i64>,
    ask: Option<i64>,
) -> Result<(Option<u8>, Option<u8>), String> {
    let prefix = period.key();
    let cap = cap.map(|value| percent(prefix, "cap", value)).transpose()?;
    let ask = ask.map(|value| percent(prefix, "ask", value)).transpose()?;
    if let Some(cap) = cap
        && !(1..=100).contains(&cap)
    {
        return Err(format!(
            "{prefix}_cap: cap must be from 1 to 100 (got {cap})"
        ));
    }
    if let Some(ask) = ask {
        let Some(cap) = cap else {
            return Err(format!("{prefix}_ask requires {prefix}_cap"));
        };
        if ask < 1 {
            return Err(format!("{prefix}_ask must be at least 1 (got {ask})"));
        }
        if ask >= cap {
            return Err(format!(
                "{prefix}_ask ({ask}) must be less than {prefix}_cap ({cap})"
            ));
        }
    }
    Ok((cap, ask))
}

/// Notices for keys the budget reader accepts but never uses. `files` is `(file name, text)` for
/// `budgets.toml` and each `room.toml`. The reader takes ask thresholds from `budgets.toml`
/// only and uses a room's caps and `until` only, so room-level `ask` keys and a bare `ask` do
/// nothing.
pub fn ignored_key_notices(files: &[(&str, &str)]) -> Vec<String> {
    let mut notices = Vec::new();
    for (file, text) in files {
        let Ok(table) = text.parse::<toml::Table>() else {
            continue;
        };
        if file.ends_with("room.toml") {
            let Some(limits) = table.get("limits").and_then(toml::Value::as_table) else {
                continue;
            };
            for (account, entry) in limits {
                let Some(entry) = entry.as_table() else {
                    continue;
                };
                for key in ["ask", "weekly_ask", "five_hour_ask"] {
                    if entry.contains_key(key) {
                        notices.push(format!(
                            "{file}: [limits.{account}] {key} is ignored; ask thresholds are read from budgets.toml only."
                        ));
                    }
                }
                if entry.contains_key("until")
                    && !entry.contains_key("weekly_cap")
                    && !entry.contains_key("five_hour_cap")
                {
                    notices.push(format!(
                        "{file}: [limits.{account}] until has no effect without weekly_cap or five_hour_cap."
                    ));
                }
            }
        } else {
            for (account, entry) in &table {
                if entry
                    .as_table()
                    .is_some_and(|entry| entry.contains_key("ask"))
                {
                    notices.push(format!(
                        "{file}: [{account}] ask is ignored; use weekly_ask or five_hour_ask."
                    ));
                }
            }
        }
    }
    notices
}

#[cfg(test)]
mod tests {
    use chrono::Duration;
    use roomia_core::quota::BudgetsFile;

    use super::*;

    fn room(cap: u8, until: Option<DateTime<Utc>>) -> Option<RoomInput> {
        Some(RoomInput {
            cap,
            until_text: until.map(|time| time.to_rfc3339()),
            until,
        })
    }

    fn row(inputs: &BudgetInputs) -> BudgetRow {
        BudgetRow::resolve("claude", Period::Weekly, inputs, Utc::now())
    }

    #[test]
    fn lists_the_periods_the_core_supports() {
        assert_eq!(PERIODS.map(Period::key), ["five_hour", "weekly"]);
        assert_eq!(periods_for("agy"), [Period::Weekly]);
        assert_eq!(periods_for("claude").len(), 2);
    }

    #[test]
    fn built_in_default_means_no_budget() {
        let row = row(&BudgetInputs::default());
        assert_eq!(row.provenance, Provenance::BuiltInDefault);
        assert_eq!(row.effective, None);
        assert!(!row.has_status_line());
        assert!(row.explanation.contains("not limited"));
    }

    #[test]
    fn status_line_shows_when_budget_or_ignored_override_exists() {
        let configured = row(&BudgetInputs {
            general_cap: Some(80),
            trusted: true,
            ..BudgetInputs::default()
        });
        assert!(configured.has_status_line());
        let ignored = row(&BudgetInputs {
            room: room(50, None),
            trusted: false,
            ..BudgetInputs::default()
        });
        assert_eq!(ignored.effective, None);
        assert!(ignored.has_status_line());
    }

    #[test]
    fn global_values_apply_with_their_ask() {
        let row = row(&BudgetInputs {
            general_cap: Some(80),
            general_ask: Some(60),
            trusted: true,
            ..BudgetInputs::default()
        });
        assert_eq!(row.provenance, Provenance::Global);
        assert_eq!(
            row.effective,
            Some(Effective {
                cap: 80,
                ask: Some(60)
            })
        );
        assert!(row.explanation.contains("budgets.toml"));
    }

    #[test]
    fn room_override_replaces_the_cap_and_keeps_a_lower_ask() {
        let until = Utc::now() + Duration::hours(2);
        let mut inputs = BudgetInputs {
            general_cap: Some(80),
            general_ask: Some(60),
            room: room(50, Some(until)),
            trusted: true,
            ..BudgetInputs::default()
        };
        let row = row(&inputs);
        assert!(matches!(
            row.provenance,
            Provenance::RoomOverride { until: Some(_) }
        ));
        assert_eq!(row.effective, Some(Effective { cap: 50, ask: None }));
        assert!(row.explanation.contains("until"));
        inputs.room = room(70, None);
        let row = self::row(&inputs);
        assert_eq!(row.effective.unwrap().ask, Some(60));
        assert!(row.explanation.contains("no expiry"));
    }

    #[test]
    fn expired_room_override_falls_back_to_global() {
        let row = row(&BudgetInputs {
            general_cap: Some(80),
            room: room(50, Some(Utc::now() - Duration::minutes(1))),
            trusted: true,
            ..BudgetInputs::default()
        });
        assert_eq!(row.provenance, Provenance::Global);
        assert_eq!(row.effective.unwrap().cap, 80);
    }

    #[test]
    fn untrusted_room_override_is_ignored() {
        let row = row(&BudgetInputs {
            general_cap: Some(80),
            room: room(50, None),
            trusted: false,
            ..BudgetInputs::default()
        });
        assert_eq!(
            row.provenance,
            Provenance::IgnoredUntrusted { room_cap: Some(50) }
        );
        assert_eq!(row.effective.unwrap().cap, 80);
        assert!(row.explanation.contains("ignored"));
    }

    #[test]
    fn routing_cap_lowers_the_cap_and_removes_an_ask_that_is_not_below_it() {
        let inputs = BudgetInputs {
            general_cap: Some(80),
            general_ask: Some(60),
            routing_cap: Some(50),
            trusted: true,
            ..BudgetInputs::default()
        };
        let lowered = row(&inputs);
        assert_eq!(lowered.provenance, Provenance::RoutingCap);
        assert_eq!(lowered.effective.unwrap().ask, None);
        assert!(lowered.explanation.contains("ask threshold is dropped"));
        let kept = row(&BudgetInputs {
            routing_cap: Some(70),
            ..inputs.clone()
        });
        assert_eq!(kept.effective.unwrap().ask, Some(60));
        // A higher routing cap changes nothing; with no budget it supplies the cap.
        let higher = row(&BudgetInputs {
            routing_cap: Some(90),
            ..inputs
        });
        assert_eq!(higher.provenance, Provenance::Global);
        let alone = row(&BudgetInputs {
            routing_cap: Some(40),
            ..BudgetInputs::default()
        });
        assert_eq!(alone.provenance, Provenance::RoutingCap);
        assert_eq!(alone.effective.unwrap().cap, 40);
    }

    #[test]
    fn pair_validation_matches_the_save_path() -> anyhow::Result<()> {
        assert_eq!(
            validate_pair(Period::Weekly, Some(80), Some(60)),
            Ok((Some(80), Some(60)))
        );
        assert_eq!(validate_pair(Period::Weekly, None, None), Ok((None, None)));
        let cases = [
            (Some(0), None),
            (Some(101), None),
            (Some(-1), None),
            (None, Some(10)),
            (Some(70), Some(0)),
            (Some(70), Some(70)),
            (Some(70), Some(90)),
        ];
        let dir = tempfile::tempdir()?;
        let mut file = BudgetsFile::load(&dir.path().join("budgets.toml"))?;
        for (cap, ask) in cases {
            let ours = validate_pair(Period::FiveHour, cap, ask).unwrap_err();
            // Values outside u8 are rejected by the app's `budget_percent` before the core.
            if let (Some(cap), ask) = (cap, ask)
                && let (Ok(cap), Ok(ask)) = (u8::try_from(cap), ask.map(u8::try_from).transpose())
            {
                let core = file
                    .set_window("codex", Period::FiveHour, ask, Some(cap))
                    .unwrap_err()
                    .to_string();
                assert!(
                    core.contains(ours.trim_start_matches("five_hour_cap: ")),
                    "{core} vs {ours}"
                );
            }
            assert!(!ours.is_empty());
        }
        assert!(
            validate_pair(Period::Weekly, Some(70), Some(70))
                .unwrap_err()
                .contains("must be less than")
        );
        Ok(())
    }

    #[test]
    fn provenance_text_names_each_source() {
        assert_eq!(Provenance::Global.text(), "from budgets.toml");
        assert_eq!(
            Provenance::RoomOverride {
                until: Some("2099-01-01T00:00".into())
            }
            .text(),
            "from this room, expires 2099-01-01T00:00"
        );
        assert_eq!(
            Provenance::RoomOverride { until: None }.text(),
            "from this room, no expiry"
        );
        assert_eq!(Provenance::RoutingCap.text(), "from routing.toml");
        assert_eq!(
            Provenance::BuiltInDefault.text(),
            "built-in default: no budget"
        );
        assert_eq!(
            Provenance::IgnoredUntrusted { room_cap: Some(50) }.text(),
            "ignored: untrusted room"
        );
    }

    #[test]
    fn a_refused_pair_leaves_the_file_unchanged() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("budgets.toml");
        let mut file = BudgetsFile::load(&path)?;
        save_pair(&mut file, "codex", Period::Weekly, Some(80), Some(60))?;
        let before = std::fs::read_to_string(&path)?;
        for (cap, ask) in [(Some(70), Some(70)), (None, Some(10)), (Some(101), None)] {
            let error = save_pair(&mut file, "codex", Period::Weekly, cap, ask).unwrap_err();
            assert!(!error.to_string().is_empty());
            assert_eq!(std::fs::read_to_string(&path)?, before);
        }
        assert_eq!(file.budgets().cap("codex", Period::Weekly), Some(80));
        Ok(())
    }

    #[test]
    fn a_valid_pair_writes_both_keys() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("budgets.toml");
        let mut file = BudgetsFile::load(&path)?;
        save_pair(&mut file, "codex", Period::FiveHour, Some(90), Some(70))?;
        let text = std::fs::read_to_string(&path)?;
        assert!(text.contains("five_hour_cap = 90"), "{text}");
        assert!(text.contains("five_hour_ask = 70"), "{text}");
        // Clearing both removes the window.
        save_pair(&mut file, "codex", Period::FiveHour, None, None)?;
        assert!(!std::fs::read_to_string(&path)?.contains("five_hour"));
        assert_eq!(parse_percent(" 7 "), Ok(Some(7)));
        assert_eq!(parse_percent(""), Ok(None));
        assert!(parse_percent("x").is_err());
        Ok(())
    }

    #[test]
    fn notices_name_the_file_and_key() {
        let room = "[limits.claude]\nweekly_cap = 50\nweekly_ask = 40\n\n[limits.codex]\nuntil = \"2099-01-01T00:00\"\n";
        let budgets = "[claude]\nask = 50\nweekly_cap = 80\n";
        let notices = ignored_key_notices(&[("budgets.toml", budgets), ("room.toml", room)]);
        assert_eq!(notices.len(), 3, "{notices:?}");
        assert!(notices[0].contains("budgets.toml") && notices[0].contains("[claude] ask"));
        assert!(notices[1].contains("room.toml") && notices[1].contains("weekly_ask"));
        assert!(notices[2].contains("[limits.codex] until"));
        assert!(ignored_key_notices(&[("room.toml", "not toml [")]).is_empty());
    }
}
