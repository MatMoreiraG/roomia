use super::*;

/// A single row edit. An empty optional value removes the override.
#[derive(Clone, Debug, PartialEq)]
pub struct MiscAction {
    pub key: String,
    pub value: Option<toml::Value>,
}

impl MiscAction {
    /// The save of one budget window: cap and ask threshold written together, or the window
    /// removed when both are empty.
    pub fn budget_pair(account: &str, period: Period, cap: Option<i64>, ask: Option<i64>) -> Self {
        let mut table = toml::Table::new();
        if let Some(cap) = cap {
            table.insert("cap".into(), toml::Value::Integer(cap));
        }
        if let Some(ask) = ask {
            table.insert("ask".into(), toml::Value::Integer(ask));
        }
        Self {
            key: format!("{account}.{}", period.key()),
            value: Some(toml::Value::Table(table)),
        }
    }

    pub fn from_text(tab: MiscTab, key: &str, row: Row, text: &str) -> anyhow::Result<Self> {
        let text = text.trim();
        let value = match (tab, row.key, text.is_empty()) {
            (_, _, true) if row.kind != RowKind::List => None,
            (MiscTab::Routing, "models", _) if text == "any" => Some(text.into()),
            (MiscTab::Routing, "limits.five_hour" | "limits.weekly", _) if text == "none" => {
                Some(text.into())
            }
            (MiscTab::Routing, "args" | "models", _) => {
                let value = leader::value_from_text(text);
                ensure!(
                    value
                        .as_array()
                        .is_some_and(|items| items.iter().all(toml::Value::is_str)),
                    "Enter a TOML array of strings, for example [\"first\", \"second\"]."
                );
                Some(value)
            }
            _ if row.kind == RowKind::Whole => Some(toml::Value::Integer(
                text.parse().context("Enter a whole number.")?,
            )),
            _ => Some(
                Value::parse(row.kind, text)
                    .map_err(|error| anyhow!(error))?
                    .to_toml_value(),
            ),
        };
        Ok(Self {
            key: key.to_owned(),
            value,
        })
    }

    /// The agents this edit would leave senior without a sandbox and without a recorded
    /// confirmation, with the room files the edit was made on (`None`: read them at the save).
    /// `None` when the edit is no role edit or nothing needs asking.
    pub fn senior_gate(
        &self,
        page: &MiscEditable,
        keep_mine: bool,
    ) -> anyhow::Result<Option<(Vec<String>, Option<Seen>)>> {
        let edit = PendingEdit::Routing(self.clone());
        let MiscFile::Routing {
            room: Some((room, seen)),
            ..
        } = &page.file
        else {
            return Ok(None);
        };
        if edit.senior_scope().is_none() {
            return Ok(None);
        }
        let seen = if keep_mine { None } else { Some(seen.clone()) };
        let read = match &seen {
            Some(seen) => seen.clone(),
            None => Seen::read(room)?,
        };
        let agents = senior_gate(room, &read, &edit)?;
        Ok((!agents.is_empty()).then_some((agents, seen)))
    }

    /// Saves the edit.
    pub fn run(&self, page: &MiscEditable, keep_mine: bool) -> anyhow::Result<()> {
        match &page.file {
            MiscFile::Debug(file) => {
                let mut file = if keep_mine {
                    settings::TomlFile::load(file.path())?
                } else {
                    (**file).clone()
                };
                let check = |text: &str| crate::theme::Theme::parse(text).map(drop);
                match &self.value {
                    Some(toml::Value::Boolean(flag)) => file.set(&self.key, (*flag).into(), check),
                    Some(_) => Err(SaveError::Invalid(words::use_true_or_false().into())),
                    None => file.unset(&self.key, check),
                }?;
                Ok(())
            }
            MiscFile::Names => {
                // The row's key is the account id; an empty name shows the id again, which is
                // what `roomia account rename` writes for it.
                let name = self
                    .value
                    .as_ref()
                    .map(|value| value.as_str().context("Display name must be text."))
                    .transpose()?
                    .unwrap_or(self.key.as_str());
                roomia_core::names::rename(&self.key, name, &account_ids())
            }
            MiscFile::Budgets(file) => {
                let mut file = if keep_mine {
                    BudgetsFile::load(file.path())?
                } else {
                    (**file).clone()
                };
                self.save_budget(&mut file)
            }
            MiscFile::Routing {
                room,
                settings_file,
            } => {
                let in_settings = [
                    "above_default.",
                    "chairs.",
                    "statusline.default_models.",
                    "approvals.accounts.",
                ]
                .iter()
                .any(|prefix| self.key.starts_with(prefix));
                if in_settings {
                    let file = settings_file
                        .as_deref()
                        .context("HOME or XDG_CONFIG_HOME is required to save settings.json")?;
                    let mut file = if keep_mine {
                        settings::SettingsFile::load(file.path())?
                    } else {
                        file.clone()
                    };
                    if let Some(approval) = self.key.strip_prefix("approvals.accounts.") {
                        let (account, kind) = approval
                            .rsplit_once('.')
                            .context("Missing approval kind.")?;
                        let (kind, _) = approval_kinds()
                            .into_iter()
                            .find(|(known, _)| known.name() == kind)
                            .context("Unknown approval kind.")?;
                        let decision = match self.value.as_ref().and_then(toml::Value::as_str) {
                            None | Some("ask") => None,
                            Some("allow") => Some(ApprovalTimeout::Allow),
                            Some("deny") => Some(ApprovalTimeout::Deny),
                            Some(_) => return Err(anyhow!("Use ask, allow or deny.")),
                        };
                        file.set_approval_policy(account, kind, decision)?;
                    } else if let Some(value) = &self.value {
                        file.set(&self.key, serde_json::to_value(value)?)?;
                    } else {
                        file.unset(&self.key)?;
                    }
                    return Ok(());
                }
                let (room, seen) = room
                    .as_ref()
                    .context("No room selected in the main window.")?;
                let fresh;
                let seen = if keep_mine {
                    fresh = Seen::read(room)?;
                    &fresh
                } else {
                    seen
                };
                if let Some(value) = &self.value {
                    custom::set_one(room, &self.key, value.clone(), seen, custom::BY_APP)?;
                } else {
                    custom::unset_routing(room, &self.key, seen, custom::BY_APP)?;
                }
                if let Some(profile) = leader::room_profile_of(room)? {
                    let difference = custom::compare(room, &profile, account_dir)?;
                    custom::record(room, &difference)?;
                }
                Ok(())
            }
        }
    }

    pub(super) fn save_budget(&self, file: &mut BudgetsFile) -> anyhow::Result<()> {
        if file.changed_on_disk()? {
            return Err(SaveError::ChangedOnDisk.into());
        }
        let (account, field) = self.key.split_once('.').context("Missing budget field.")?;
        // A window key (`account.weekly`) carries both values: one save writes the pair.
        if let Ok(period) = Period::parse(field) {
            let table = self
                .value
                .as_ref()
                .and_then(toml::Value::as_table)
                .context("Missing budget pair.")?;
            let value = |key| table.get(key).and_then(toml::Value::as_integer);
            return settings_budgets::save_pair(file, account, period, value("cap"), value("ask"));
        }
        let (period, editing_ask) = budget_field(field).context("Unknown budget field.")?;
        let percent = |suffix, editing| {
            let key = format!("{}_{suffix}", period.key());
            let integer = if editing {
                self.value.as_ref().map(toml::Value::as_integer)
            } else {
                file.configured(account, &key)
                    .map(toml_edit::Value::as_integer)
            };
            integer.map(|value| budget_percent(&key, value)).transpose()
        };
        let ask = percent("ask", editing_ask)?;
        let cap = percent("cap", !editing_ask)?;
        file.set_window(account, period, ask, cap)?;
        Ok(())
    }
}

/// Sets `conversation = true` for `account` in the room's routing.toml, as its Routing row does.
pub fn allow_conversation(room: &Path, account: &str) -> anyhow::Result<()> {
    let page = MiscEditable {
        notices: Vec::new(),
        groups: Vec::new(),
        file: MiscFile::Routing {
            room: Some((room.to_owned(), Seen::read(room)?)),
            settings_file: None,
        },
    };
    MiscAction {
        key: format!("routing.{account}.conversation"),
        value: Some(toml::Value::Boolean(true)),
    }
    .run(&page, false)
}

pub(super) fn budget_percent(key: &str, value: Option<i64>) -> anyhow::Result<u8> {
    value
        .and_then(|value| u8::try_from(value).ok())
        .with_context(|| format!("{key} must be an integer from 1 to 100"))
}
