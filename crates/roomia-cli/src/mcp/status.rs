use super::*;

/// A call is refused once a 5 h or weekly window reads this much used. Caps in `budgets.toml`
/// are how the owner keeps a reserve; this only stops a window that is already exhausted.
const QUOTA_STOP_PERCENT: f32 = 100.0;

pub(crate) fn check_quota(quota: &Quota) -> Result<()> {
    quota.check_limited()?;
    for window in &quota.windows {
        let used = match window.used {
            Reading::Exact(value) | Reading::Estimate(value) | Reading::Range(value, _) => value,
            Reading::Limited => continue,
            Reading::Unknown => continue,
        };
        if (window.is_five_hour() || window.is_weekly()) && used >= QUOTA_STOP_PERCENT {
            let reset = window
                .resets_at
                .map_or_else(|| "unknown".into(), |time| time.to_rfc3339());
            bail!(
                "{} {} quota is {}; reset time: {reset}",
                quota.agent,
                window.name,
                window.used
            );
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StatusSection {
    Jobs,
    Chairs,
    Unread,
    Queue,
}

impl StatusSection {
    const VALID: &str = "jobs, chairs, unread, queue";

    fn parse(name: &str) -> Result<Self> {
        match name {
            "jobs" => Ok(Self::Jobs),
            "chairs" => Ok(Self::Chairs),
            "unread" => Ok(Self::Unread),
            "queue" => Ok(Self::Queue),
            other => bail!(
                "unknown section {other:?}; valid sections are: {}",
                Self::VALID
            ),
        }
    }
}

pub(super) fn parse_status_sections(value: Option<&Value>) -> Result<Option<Vec<StatusSection>>> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let items = value.as_array().with_context(|| {
        format!(
            "sections must be an array of section names ({})",
            StatusSection::VALID
        )
    })?;
    items
        .iter()
        .map(|item| {
            let name = item.as_str().with_context(|| {
                format!(
                    "sections must contain only strings ({})",
                    StatusSection::VALID
                )
            })?;
            StatusSection::parse(name)
        })
        .collect::<Result<Vec<_>>>()
        .map(Some)
}

fn reading_upper_used(reading: Reading) -> Option<f32> {
    match reading {
        Reading::Exact(value) | Reading::Estimate(value) | Reading::Range(_, value) => Some(value),
        Reading::Limited => Some(100.0),
        Reading::Unknown => None,
    }
}

fn status_cap_alerts(view: &RoomView, now: DateTime<Utc>) -> Vec<Value> {
    let mut alerts = Vec::new();
    for group in &view.quotas {
        if let Some(error) = group.quota.limits.error() {
            alerts.push(json!({
                "account": group.account,
                "kind": "refused_cap",
                "message": format!("{}: invalid quota limits: {error}", group.account),
            }));
        }
        if let Some(warning) = group.quota.limits.warning() {
            alerts.push(json!({
                "account": group.account,
                "kind": "cap_warning",
                "message": format!("{}: {warning}", group.account),
            }));
        }
        let windows = instances::account_windows(&group.quota, &group.providers, now);
        for window in &windows {
            if window.resets_at.is_some_and(|reset| reset <= now) {
                continue;
            }
            if let Some(limit) = group.quota.limit_for(window) {
                if limit.reached(window.used) {
                    alerts.push(json!({
                        "account": group.account,
                        "window": window.name,
                        "kind": "refused_cap",
                        "cap": limit.cap,
                        "message": format!(
                            "{}: quota cap reached ({})",
                            group.account,
                            limit.display(window)
                        ),
                    }));
                } else if limit.ask.is_some_and(|ask| {
                    reading_upper_used(window.used).is_some_and(|used| used >= f32::from(ask))
                }) {
                    alerts.push(json!({
                        "account": group.account,
                        "window": window.name,
                        "kind": "ask_reached",
                        "ask": limit.ask,
                        "cap": limit.cap,
                        "message": format!(
                            "{}: quota ask level reached ({})",
                            group.account,
                            limit.display(window)
                        ),
                    }));
                }
            } else if matches!(window.used, Reading::Limited)
                || ((window.is_five_hour() || window.is_weekly())
                    && reading_upper_used(window.used)
                        .is_some_and(|used| used >= QUOTA_STOP_PERCENT))
            {
                alerts.push(json!({
                    "account": group.account,
                    "window": window.name,
                    "kind": "refused_cap",
                    "message": format!(
                        "{}: {} quota is {}",
                        group.account, window.name, window.used
                    ),
                }));
            }
        }
    }
    alerts
}

fn status_warnings(room: &Room, view: &RoomView, cap_alerts: &[Value]) -> Vec<String> {
    let mut warnings = Vec::new();
    if !view.trusted {
        warnings.push(trust::notice(room));
    }
    for alert in cap_alerts {
        if alert["kind"] == "refused_cap"
            && let Some(message) = alert["message"].as_str()
        {
            warnings.push(message.to_owned());
        }
    }
    let mut seen = HashSet::new();
    let mut blocked = 0usize;
    let mut failed = 0usize;
    for job in view.jobs.iter().chain(view.unread.iter()) {
        if !seen.insert(job.id.as_str()) {
            continue;
        }
        match job.status {
            Status::Blocked => blocked += 1,
            Status::Failed | Status::Timeout => failed += 1,
            Status::LimitHit | Status::StoppedAtLimit => {
                warnings.push(format!("{}: stopped or refused at limit", job.id));
            }
            _ => {}
        }
        for warning in &job.warnings {
            warnings.push(format!("{}: {warning}", job.id));
        }
        if let Ok(raw) = std::fs::read(room.path().join("jobs").join(format!("{}.json", job.id)))
            && let Ok(record) = serde_json::from_slice::<Value>(&raw)
            && let Some(reason) = record["role_downgraded"].as_str()
        {
            warnings.push(format!("{}: role downgraded ({reason})", job.id));
        }
    }
    if blocked > 0 || failed > 0 {
        let mut parts = Vec::new();
        if blocked > 0 {
            parts.push(format!(
                "{blocked} blocked {}",
                if blocked == 1 { "job" } else { "jobs" }
            ));
        }
        if failed > 0 {
            parts.push(format!(
                "{failed} failed {}",
                if failed == 1 { "job" } else { "jobs" }
            ));
        }
        warnings.push(parts.join(", "));
    }
    if let Some(issue) = &view.leader_issue {
        warnings.push(issue.clone());
    }
    for issue in &view.account_issues {
        warnings.push(format!("{}: {}", issue.account, issue.error));
    }
    warnings
}

pub(super) fn room_status(
    room: &Room,
    compact: bool,
    n: usize,
    sections: Option<&[StatusSection]>,
) -> Result<Value> {
    let now = Utc::now();
    // Refresh reconciles and reads the jobs under the same lock.
    let view = RoomView::build(
        room,
        &ViewOptions {
            mode: ViewMode::Refresh,
            now,
            progress_bytes: 0,
        },
    )?;
    if let Some(sections) = sections {
        let mut reply = Map::new();
        for section in sections {
            match section {
                StatusSection::Jobs => {
                    let jobs: Vec<_> = view
                        .jobs
                        .iter()
                        .filter(|job| !compact || job.status.pending())
                        .map(view_json::job_entry)
                        .collect();
                    reply.insert("jobs".into(), json!(jobs));
                }
                StatusSection::Chairs => {
                    reply.insert("chairs".into(), json!(view.chairs.total));
                }
                StatusSection::Unread => {
                    let unread: Vec<_> = view
                        .unread
                        .iter()
                        .take(10)
                        .map(|job| view_json::unread_entry(job, now))
                        .collect();
                    reply.insert("unread_jobs".into(), json!(unread));
                }
                StatusSection::Queue => {
                    let merge_queue = match &view.merge_queue {
                        Ok(queue) => json!(queue),
                        Err(error) => json!({"error": error}),
                    };
                    reply.insert("merge_queue".into(), merge_queue);
                }
            }
        }
        let cap_alerts = status_cap_alerts(&view, now);
        let warnings = status_warnings(room, &view, &cap_alerts);
        reply.insert("cap_alerts".into(), json!(cap_alerts));
        reply.insert("warnings".into(), json!(warnings));
        return Ok(Value::Object(reply));
    }
    let mut permissions = agent_roles(room)?;
    permissions
        .as_object_mut()
        .expect("agent status is an object")
        .extend(view_json::status_fields(&view, compact, now));
    if compact {
        permissions["board_path"] = json!(room.path().join("board.md"));
        permissions["minutes_path"] = json!(room.path().join("minutes.md"));
        permissions["unread_jobs"] = json!(
            view.unread
                .iter()
                .take(10)
                .map(|job| view_json::unread_entry(job, now))
                .collect::<Vec<_>>()
        );
    } else {
        permissions["board"] = room.read_board()?.into();
        permissions["minutes"] = room.recent_minutes(n)?.into();
    }
    Ok(permissions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use roomia_core::quota::Window;

    #[test]
    fn room_status_includes_the_merge_queue_in_both_modes() {
        crate::with_test_home(
            "mcp::status::tests::room_status_includes_the_merge_queue_in_both_modes",
            |home| {
                let room = Room::init(home.join("room")).unwrap();
                let connection = Connection {
                    called_agent: true,
                    ..Connection::default()
                };
                for compact in [false, true] {
                    let params = json!({"name": "room_status", "arguments": {"compact": compact}});
                    let status = call_tool(&room, &params, &connection, &|_| {}).unwrap();
                    assert_eq!(
                        status["merge_queue"],
                        json!({
                            "length": 0, "testing": null, "parked": [],
                            "landed_outside_count": 0, "job_records": 0,
                            "landed_outside_share": null,
                        })
                    );
                    assert!(!home.join("state/roomia/workspaces").exists());
                }
            },
        );
    }

    #[test]
    fn quota_range_uses_the_low_end() {
        let mut quota = Quota {
            agent: "agy".into(),
            windows: vec![Window {
                name: "Weekly".into(),
                used: Reading::Range(99.9, 100.0),
                resets_at: None,
                read_at: None,
                credits: None,
            }],
            limits: Default::default(),
            plan: None,
            error: None,
        };
        assert!(check_quota(&quota).is_ok());
        quota.windows[0].used = Reading::Range(100.0, 100.0);
        assert!(
            check_quota(&quota)
                .unwrap_err()
                .to_string()
                .contains("reset time: unknown")
        );
        quota.windows[0].used = Reading::Unknown;
        assert!(check_quota(&quota).is_ok());
    }

    #[test]
    fn check_quota_checks_family_five_hour_windows() {
        let quota = Quota {
            agent: "agy".into(),
            windows: vec![Window {
                name: "5 h Gemini".into(),
                used: Reading::Exact(100.0),
                resets_at: None,
                read_at: None,
                credits: None,
            }],
            limits: Default::default(),
            plan: Some("AI Pro or Ultra".into()),
            error: None,
        };
        assert!(
            check_quota(&quota)
                .unwrap_err()
                .to_string()
                .contains("5 h Gemini quota is")
        );
    }
}
