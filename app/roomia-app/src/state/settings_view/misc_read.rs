use super::*;

impl MiscSource {
    pub fn read(&self) -> MiscRead {
        let room = self.room.as_deref().map(room_folder);
        let path = if self.tab == MiscTab::Debug {
            self.theme
                .clone()
                .map(Some)
                .context("HOME or XDG_CONFIG_HOME is required to save the theme")
        } else {
            self.tab.path(room.as_deref())
        };
        let mut watches = Vec::new();
        let mut watch = |path| {
            let mut file = FileWatch::new(Some(path));
            file.changed();
            watches.push(file);
        };
        if let Ok(Some(path)) = &path {
            watch(path.clone());
            if self.tab == MiscTab::Budgets {
                watch(path.with_file_name("budgets"));
                if let Ok(path) = trust::path() {
                    watch(path);
                }
            }
        }
        // The Display names rows come from the account registry too, so a change there rereads.
        if self.tab == MiscTab::Names
            && let Ok(path) = accounts::store()
        {
            watch(path);
        }
        if matches!(self.tab, MiscTab::Budgets | MiscTab::Routing) {
            if let Ok(path) = accounts::store() {
                watch(path);
            }
            if self.tab == MiscTab::Routing
                && let Some(settings_path) = settings::path()
            {
                watch(settings_path);
            }
            if let Some(room) = &room {
                watch(room.join("room.toml"));
                if self.tab == MiscTab::Budgets {
                    watch(room.join("routing.toml"));
                } else if let (Ok(dir), Ok(text)) = (
                    profile::dir(),
                    std::fs::read_to_string(room.join("room.toml")),
                ) && let Ok(Some(name)) = profile::room_profile(&text)
                {
                    watch(dir.join(format!("{name}.toml")));
                }
            }
        }
        let read = (|| {
            let path = path.as_ref().map_err(|error| anyhow!("{error:#}"))?;
            match self.tab {
                MiscTab::Budgets => read_budgets(
                    path.as_deref().context("No budget file path.")?,
                    room.as_deref(),
                )
                .map(MiscData::Editable),
                MiscTab::Routing => read_routing(room.as_deref()).map(MiscData::Editable),
                MiscTab::Debug => {
                    read_debug(path.as_deref().context("No theme path.")?).map(MiscData::Editable)
                }
                MiscTab::Names => read_names().map(MiscData::Editable),
                MiscTab::Trust => Ok(MiscData::Trusted(trust::entries()?.into_iter().collect())),
            }
        })();
        MiscRead {
            path: path.ok().flatten(),
            data: read.map_err(|error| format!("{error:#}")),
            watches,
            read_at: Instant::now(),
        }
    }
}

fn read_debug(path: &Path) -> anyhow::Result<MiscEditable> {
    let file = settings::TomlFile::load(path)?;
    let rows: Vec<MiscRow> = DEBUG_FIELDS
        .iter()
        .map(|field| MiscRow {
            // A key in the file can be reset away.
            resettable: file.get(field.key).is_some(),
            // Anything but a true boolean reads as off.
            ..MiscRow::plain(
                *field,
                field.key.to_owned(),
                file.get(field.key)
                    .and_then(|item| item.as_bool())
                    .unwrap_or(false)
                    .to_string(),
                true,
            )
        })
        .collect();
    Ok(MiscEditable {
        groups: vec![MiscGroup {
            name: words::debug_options().into(),
            note: None,
            rows,
            windows: Vec::new(),
            pin_mark: None,
        }],
        notices: Vec::new(),
        file: MiscFile::Debug(Box::new(file)),
    })
}

/// The row every Display names entry shares; the account id is the row's key.
pub(super) fn name_row() -> Row {
    Row {
        key: "name",
        label: words::display_name(),
        kind: RowKind::Text,
        restart: false,
        help: words::display_name_help(),
        advanced: false,
        default: "",
        unit: "",
    }
}

fn read_names() -> anyhow::Result<MiscEditable> {
    let names = Names::load();
    let rows = name_rows(&name_row_ids(), &names);
    let note = rows
        .is_empty()
        .then(|| words::no_agent_or_account().to_owned());
    Ok(MiscEditable {
        groups: vec![MiscGroup {
            name: words::agents_and_accounts().into(),
            note,
            rows,
            windows: Vec::new(),
            pin_mark: None,
        }],
        notices: Vec::new(),
        file: MiscFile::Names,
    })
}

/// One editable row per account id, showing the name `names` gives it (the id itself when the
/// account was never renamed).
pub(super) fn name_rows(ids: &[String], names: &Names) -> Vec<MiscRow> {
    ids.iter()
        .map(|id| MiscRow::plain(name_row(), id.clone(), names.show(id).to_owned(), true))
        .collect()
}

/// The account ids a display name can be set for, in `roomia account` order: the installed
/// built-in agents, then the registered accounts.
fn name_row_ids() -> Vec<String> {
    installed_agents()
        .into_iter()
        .chain(accounts::all().into_iter().map(|account| account.name))
        .collect()
}

/// Every id `roomia account rename` accepts: all built-in agents, installed or not, and the
/// registered accounts.
pub(super) fn account_ids() -> Vec<String> {
    route::Settings::default()
        .agents()
        .map(str::to_owned)
        .chain(accounts::all().into_iter().map(|account| account.name))
        .collect()
}

/// The built-in agents whose commands are on PATH.
pub(super) fn installed_agents() -> Vec<String> {
    let settings = route::Settings::default();
    let workspace = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    settings
        .agents()
        .filter(|name| {
            instances::Instance::resolve_at(&workspace, &settings, name)
                .is_ok_and(|instance| instance.commands_found(&workspace))
        })
        .map(str::to_owned)
        .collect()
}

fn read_budgets(path: &Path, room: Option<&Path>) -> anyhow::Result<MiscEditable> {
    let file = BudgetsFile::load(path)?;
    let budgets = Budgets::load(room);
    let routing = room.map(route::Settings::load).transpose();
    let mut accounts = BTreeMap::new();
    if let (Some(room), Ok(Some(settings))) = (room, &routing) {
        for instance in instances::quota_instances_or_skip(room, settings, &mut Vec::new()) {
            accounts
                .entry(instance.account_name().to_owned())
                .or_insert_with(|| {
                    (
                        instance.adapter().name().to_owned(),
                        instance.dir().map(Path::to_owned),
                    )
                });
        }
    }
    for account in accounts::all() {
        accounts
            .entry(account.name)
            .or_insert((account.service, Some(account.dir)));
    }
    for adapter in ["claude", "codex", "agy"] {
        let dir = quota::primary_dir(adapter);
        let name = dir
            .as_deref()
            .and_then(|dir| instances::registered_name(adapter, dir))
            .unwrap_or_else(|| adapter.to_owned());
        accounts
            .entry(name)
            .or_insert_with(|| (adapter.to_owned(), dir));
    }
    for name in file.budgets().accounts().chain(budgets.accounts()) {
        accounts.entry(name.to_owned()).or_default();
    }
    let room_text = room.and_then(|room| std::fs::read_to_string(room.join("room.toml")).ok());
    let room_limits = room_text
        .as_deref()
        .and_then(|text| text.parse::<toml::Table>().ok());
    // A room that writes limits and is not trusted has its overrides skipped by the reader.
    let trusted = room_limits
        .as_ref()
        .is_none_or(|table| !table.contains_key("limits"))
        || room
            .and_then(|room| Room::open(room).ok())
            .and_then(|room| trust::is_trusted(&room).ok())
            .unwrap_or(false);
    let room_cap = |account: &str, period: Period| -> Option<u8> {
        let value = room_limits
            .as_ref()?
            .get("limits")?
            .get(account)?
            .get(format!("{}_cap", period.key()))?
            .as_integer()?;
        u8::try_from(value).ok()
    };
    let groups = accounts
        .into_iter()
        .map(|(name, (adapter, dir))| {
            let limits = match (room, &routing) {
                (Some(room), Ok(Some(settings))) => {
                    Some(settings.account_limits(room, &adapter, &name, dir.as_deref(), &budgets))
                }
                _ => None,
            };
            let note = budgets
                .error(&name)
                .or_else(|| budgets.warning(&name))
                .map(str::to_owned);
            let periods = if adapter.is_empty() {
                settings_budgets::PERIODS.to_vec()
            } else {
                settings_budgets::periods_for(&adapter)
            };
            let windows = periods
                .into_iter()
                .map(|period| {
                    let applied = limits.as_ref().and_then(|limits| limits.for_period(period));
                    let live = budgets.room_override(&name, period);
                    let inputs = BudgetInputs {
                        general_cap: file.budgets().cap(&name, period),
                        general_ask: file.budgets().ask(&name, period),
                        room: match live {
                            Some(cap) => Some(RoomInput {
                                cap,
                                until_text: applied.and_then(|limit| limit.until.clone()),
                                until: None,
                            }),
                            // A written override the reader skipped: only an untrusted room
                            // counts, since an expired one just falls back.
                            None if !trusted => room_cap(&name, period).map(|cap| RoomInput {
                                cap,
                                until_text: None,
                                until: None,
                            }),
                            None => None,
                        },
                        trusted: live.is_some() || trusted,
                        routing_cap: applied
                            .filter(|limit| limit.routing_cap.is_some())
                            .map(|limit| limit.cap),
                    };
                    BudgetRow::resolve(&name, period, &inputs, Utc::now())
                })
                .collect();
            MiscGroup {
                name,
                note,
                rows: Vec::new(),
                windows,
                pin_mark: None,
            }
        })
        .collect();
    let budget_text = std::fs::read_to_string(file.path()).unwrap_or_default();
    let budget_name = file
        .path()
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("budgets.toml");
    let mut files = vec![(budget_name, budget_text.as_str())];
    if let Some(text) = room_text.as_deref() {
        files.push(("room.toml", text));
    }
    let notices = settings_budgets::ignored_key_notices(&files);
    Ok(MiscEditable {
        file: MiscFile::Budgets(Box::new(file)),
        notices,
        groups,
    })
}

fn read_routing(room: Option<&Path>) -> anyhow::Result<MiscEditable> {
    let registered: Vec<String> = accounts::all()
        .into_iter()
        .map(|account| account.name)
        .collect();
    read_routing_with(room, settings::path().as_deref(), &registered)
}

/// The kinds of request a standing approval answers, with their row's label.
pub(super) fn approval_kinds() -> [(ApprovalKind, &'static str); 4] {
    [
        (ApprovalKind::QuotaAsk, words::approval_quota()),
        (ApprovalKind::Role, words::approval_role()),
        (ApprovalKind::Caps, words::approval_caps()),
        (
            ApprovalKind::ConversationLimit,
            words::approval_conversation(),
        ),
    ]
}

/// An agent's advanced rows of settings.json: its chairs over all rooms, the status line's model
/// and the standing approvals.
fn agent_rows(name: &str, file: Option<&SettingsFile>) -> Vec<MiscRow> {
    let row = |key: &'static str, label: &'static str, kind: RowKind, help: &'static str| Row {
        key,
        label,
        kind,
        restart: false,
        help,
        advanced: true,
        default: "",
        unit: "",
    };
    let saved = |row: Row, key: String, value: Option<String>, unset: &str| MiscRow {
        resettable: value.is_some(),
        ..MiscRow::plain(
            row,
            key,
            value.unwrap_or_else(|| unset.to_owned()),
            file.is_some(),
        )
    };
    let settings = file.map(SettingsFile::settings);
    let mut rows = vec![
        saved(
            row(
                "chairs_total",
                words::chairs_everywhere(),
                RowKind::Whole,
                words::chairs_everywhere_help(),
            ),
            format!("chairs.{name}"),
            settings
                .and_then(|settings| settings.chairs.get(name))
                .map(ToString::to_string),
            "",
        ),
        saved(
            row(
                "default_model",
                words::default_model(),
                RowKind::Text,
                words::default_model_help(),
            ),
            format!("statusline.default_models.{name}"),
            settings.and_then(|settings| settings.statusline.default_models.get(name).cloned()),
            "",
        ),
    ];
    rows.extend(approval_kinds().map(|(kind, label)| {
        let decision = settings
            .and_then(|settings| settings.approvals.accounts.get(name)?.get(kind.name()))
            .map(|decision| match decision {
                ApprovalTimeout::Allow => "allow".to_owned(),
                ApprovalTimeout::Deny => "deny".to_owned(),
            });
        saved(
            row(
                "approval",
                label,
                RowKind::Choice(&["ask", "allow", "deny"]),
                words::approval_help(),
            ),
            format!("approvals.accounts.{name}.{}", kind.name()),
            decision,
            "ask",
        )
    }));
    rows
}

fn agent_role_setting(fields: Option<&toml::Table>) -> AgentRoleSetting {
    let text = |key: &str| {
        fields
            .and_then(|table| table.get(key))
            .and_then(toml::Value::as_str)
            .map(str::to_owned)
    };
    let roles = fields
        .and_then(|table| table.get("roles"))
        .and_then(toml::Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(toml::Value::as_str)
                .map(str::to_owned)
                .collect()
        });
    AgentRoleSetting {
        role: text("role"),
        default_role: text("default_role"),
        max_role: text("max_role"),
        roles,
    }
}

pub(super) fn read_routing_with(
    room: Option<&Path>,
    settings_path: Option<&Path>,
    registered_accounts: &[String],
) -> anyhow::Result<MiscEditable> {
    let settings_file = settings_path
        .map(settings::SettingsFile::load)
        .transpose()?
        .map(Box::new);

    // Build a map from registered account name to adapter (service)
    let registered_adapters: BTreeMap<String, String> = accounts::all()
        .into_iter()
        .map(|account| (account.name, account.service))
        .collect();

    let (seen, table, routing_settings, markers, mut accounts) = if let Some(room) = room {
        let seen = Seen::read(room)?;
        let mut document: toml_edit::DocumentMut = seen
            .routing_text()
            .parse()
            .context("reading routing.toml")?;
        roomia_core::roles::canonicalize_routing(document.as_table_mut());
        let table: toml::Table =
            toml::from_str(&document.to_string()).context("reading routing.toml")?;
        let routing_settings = route::Settings::parse_at(seen.routing_text(), room)?;
        let profile = profile::room_profile(seen.room_text())?
            .map(|name| Profile::load(&name))
            .transpose()?;
        let difference = profile
            .as_ref()
            .map(|profile| custom::compare(room, profile, account_dir))
            .transpose()?;
        let mut accounts: BTreeSet<_> = routing_settings.agents().map(str::to_owned).collect();
        let mut markers = BTreeMap::new();
        if let Some(difference) = difference {
            for (changes, marker) in [
                (difference.custom, words::marker_custom()),
                (difference.leader, words::marker_custom()),
            ] {
                for setting in changes {
                    if setting
                        .path
                        .first()
                        .is_some_and(|section| section == "routing")
                    {
                        accounts.insert(setting.path[1].clone());
                        markers.insert(setting.name(), marker);
                    }
                }
            }
        }
        (
            Some((room.to_owned(), seen)),
            Some(table),
            Some(routing_settings),
            markers,
            accounts,
        )
    } else {
        let defaults = route::Settings::default();
        let accounts: BTreeSet<_> = defaults.agents().map(str::to_owned).collect();
        (None, None, None, BTreeMap::new(), accounts)
    };

    for account in registered_accounts {
        accounts.insert(account.clone());
    }

    let role_policy = room
        .and_then(|room| Room::open(room).ok())
        .and_then(|opened| roles::Policy::load(&opened).ok());
    let roles_policy = RolesPolicy {
        senior: role_policy
            .as_ref()
            .map_or(roles::SENIOR_DEFAULT, |policy| policy.senior),
    };
    let trusted = role_policy.as_ref().is_some_and(|policy| policy.trusted);
    let pin_state = settings_models::load_pin_state(room);
    let groups = accounts
        .into_iter()
        .map(|name| {
            let mut rows: Vec<MiscRow> = ABOVE_DEFAULT_FIELDS
                .iter()
                .map(|field| {
                    let kind = field.key.strip_prefix("above_default.").unwrap_or_default();
                    let key = format!("above_default.{name}.{kind}");
                    let saved = settings_file
                        .as_ref()
                        .and_then(|file| file.explicit(&key))
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or(field.default)
                        .to_owned();
                    MiscRow::plain(*field, key, saved, settings_file.is_some())
                })
                .collect();

            if let Some(settings) = &routing_settings {
                let adapter = settings.adapter(&name);
                // For extra accounts not in routing.toml, use the registered account's adapter
                let effective_adapter = adapter
                    .map(str::to_owned)
                    .or_else(|| registered_adapters.get(&name).cloned());
                let fields = table
                    .as_ref()
                    .and_then(|table| table.get(&name))
                    .and_then(toml::Value::as_table);
                let adapter_for_fields = effective_adapter.as_deref().unwrap_or(&name);
                rows.extend(
                    routing_fields(adapter_for_fields)
                        .map(|field| {
                            let key = format!("routing.{name}.{}", field.key);
                            let marker = markers.get(&key).copied();
                            let raw = fields.and_then(|fields| match field.key.split_once('.') {
                                Some((parent, child)) => fields.get(parent)?.get(child),
                                None => fields.get(field.key),
                            });
                            let value = match (field.key, raw) {
                                ("adapter", _) => effective_adapter.unwrap_or_default(),
                                ("config_dir", _) => settings
                                    .config_dir(&name)
                                    .map_or_else(String::new, |dir| dir.display().to_string()),
                                ("models" | "args", Some(raw)) if raw.is_array() => raw.to_string(),
                                ("monthly_cap" | "pace_credits", Some(raw)) => raw.to_string(),
                                (_, Some(raw)) => room_value(Some(raw)),
                                ("tiers", None) => {
                                    if let Some((tiers, _, _)) = settings.ranking(&name) {
                                        tiers
                                            .iter()
                                            .map(|tier| tier.name())
                                            .collect::<Vec<_>>()
                                            .join(", ")
                                    } else if let Some(adapter) = effective_adapter.as_deref() {
                                        route::Settings::default_tiers(adapter)
                                            .map_or_else(String::new, |tiers| {
                                                tiers
                                                    .iter()
                                                    .map(|tier| tier.name())
                                                    .collect::<Vec<_>>()
                                                    .join(", ")
                                            })
                                    } else {
                                        String::new()
                                    }
                                }
                                ("enabled", None) => {
                                    if let Some((_, enabled, _)) = settings.ranking(&name) {
                                        enabled.to_string()
                                    } else if let Some(adapter) = effective_adapter.as_deref() {
                                        route::Settings::default_enabled(adapter)
                                            .unwrap_or(true)
                                            .to_string()
                                    } else {
                                        "true".to_string()
                                    }
                                }
                                ("weight", None) => {
                                    if let Some((_, _, weight)) = settings.ranking(&name) {
                                        weight.to_string()
                                    } else if let Some(adapter) = effective_adapter.as_deref() {
                                        route::Settings::default_weight(adapter)
                                            .map_or_else(String::new, |w| w.to_string())
                                    } else {
                                        String::new()
                                    }
                                }
                                ("role", None) => {
                                    if let Some(adapter) = effective_adapter.as_deref() {
                                        route::Settings::default_role_name(adapter).unwrap_or_default()
                                    } else {
                                        String::new()
                                    }
                                }
                                ("sandbox", None) => {
                                    if let Some(adapter) = effective_adapter.as_deref() {
                                        route::Settings::default_sandbox_str(adapter).unwrap_or_default()
                                    } else {
                                        String::new()
                                    }
                                }
                                _ => String::new(),
                            };
                            let (field, role_menu) = if field.key == "role" {
                                let menu = RoleMenu::new(
                                    &AgentRoleInput {
                                        agent: &name,
                                        adapter: adapter_for_fields,
                                        setting: agent_role_setting(fields),
                                    },
                                    roles_policy,
                                    trusted,
                                );
                                (
                                    Row {
                                        label: settings_roles::text::highest_role_label(),
                                        help: settings_roles::text::highest_role_help(),
                                        ..field
                                    },
                                    Some(menu),
                                )
                            } else {
                                (field, None)
                            };
                            MiscRow {
                                marker,
                                resettable: field.advanced && raw.is_some(),
                                role: role_menu,
                                ..MiscRow::plain(
                                    field,
                                    key,
                                    value,
                                    effective_adapter.is_some()
                                        && !matches!(field.key, "adapter" | "config_dir"),
                                )
                            }
                        })
                        .filter(|row| effective_adapter.is_some() || row.marker.is_some()),
                );
            }
            rows.extend(agent_rows(&name, settings_file.as_deref()));
            let pin_mark = if pin_state.pinned.contains(&name) {
                Some(PinMark::Pinned)
            } else {
                pin_state
                    .reservations
                    .get(&name)
                    .cloned()
                    .map(PinMark::Reserved)
            };
            MiscGroup {
                name,
                note: None,
                rows,
                windows: Vec::new(),
                pin_mark,
            }
        })
        .collect();
    Ok(MiscEditable {
        notices: Vec::new(),
        file: MiscFile::Routing {
            room: seen,
            settings_file,
        },
        groups,
    })
}
