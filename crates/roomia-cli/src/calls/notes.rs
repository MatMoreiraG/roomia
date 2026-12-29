use super::*;

/// A small role's token warning threshold is easy for one review of a large diff to pass; say
/// so before the job starts instead of after it warns.
pub(super) fn token_cap_note(room: &Room, attempt: &Attempt, task: &str) -> Option<String> {
    let role = attempt.config.role.as_deref()?;
    let policy = roomia_core::roles::Policy::load(room).ok()?;
    let capabilities = policy.capabilities(role).ok()?;
    small_cap_note(role, capabilities.max_tokens, task.chars().count() > 1_500)
}

/// The job just started shares its agent with a running one while other installed agents hold no
/// chair: the leader should see that before it queues more work behind the busy one.
pub(super) fn busy_agent_note(
    room: &Room,
    jobs: &Jobs,
    agent: &str,
    started: &Value,
) -> Option<String> {
    let id = started["id"].as_str().unwrap_or_default();
    let ahead = jobs
        .seated_for(agent)
        .ok()?
        .into_iter()
        .filter(|label| !label.starts_with(id))
        .count();
    if ahead == 0 {
        return None;
    }
    let settings = Settings::load(room.path()).ok()?;
    let idle: Vec<String> = instances::all(room, &settings)
        .ok()?
        .into_iter()
        .filter(|instance| instance.installed(room) && instance.name() != agent)
        .filter(|instance| {
            jobs.seated_for(instance.name())
                .is_ok_and(|seated| seated.is_empty())
        })
        .map(|instance| instance.name().to_owned())
        .collect();
    idle_agents_note(agent, ahead, &idle)
}

fn idle_agents_note(agent: &str, ahead: usize, idle: &[String]) -> Option<String> {
    (ahead > 0 && !idle.is_empty()).then(|| {
        format!(
            "{agent} already has {ahead} running; idle now: {}. Check route or quota before queuing more behind {agent}.",
            idle.join(", ")
        )
    })
}

/// A role limited to the deliverables folder cannot write to a path the brief names elsewhere;
/// the agent has once written to the repository root instead. Say so before the job starts.
pub(super) fn output_path_note(room: &Room, attempt: &Attempt, task: &str) -> Option<String> {
    let role = attempt.config.role.as_deref()?;
    let scope = if attempt.config.read_only {
        EditScope::ReadOnly
    } else {
        roles::Policy::load(room)
            .ok()?
            .capabilities(role)
            .ok()?
            .scope()
    };
    outside_deliverables(role, scope, task)
}

fn outside_deliverables(role: &str, scope: EditScope, task: &str) -> Option<String> {
    if scope == EditScope::Workspace {
        return None;
    }
    let path = roomia_core::jobs::brief_output_path(task)?;
    let allowed = path.starts_with(".roomia/deliverables") || path.starts_with("deliverables/");
    (scope == EditScope::ReadOnly || !allowed).then(|| {
        if scope == EditScope::ReadOnly {
            format!("This {role} call is read-only, but the brief asks it to write to {path}.")
        } else {
            format!(
                "Role {role} can write only under .roomia/deliverables, but the brief asks it to write to {path}."
            )
        }
    })
}

fn small_cap_note(role: &str, cap: u64, long_task: bool) -> Option<String> {
    (cap <= SMALL_ROLE_TOKEN_CAP).then(|| {
        if long_task {
            format!(
                "Long task (>1500 characters): role {role} passes its {cap} weighted-token warning threshold; a large review may not fit, use junior or senior, or split it."
            )
        } else {
            format!(
                "Role {role} passes its {cap} weighted-token warning threshold; a large review may not fit, use junior or senior, or split it."
            )
        }
    })
}

/// A review only reads code and writes a report. A leader once sent one as senior,
/// hit the approval gate, and relaunched it as intern; point at the
/// lighter role before that happens.
pub(super) fn review_role_note(
    settings: &Settings,
    policy: &roles::Policy,
    agent: &str,
    role: &str,
    task: &str,
    kind: Option<&str>,
    paths: &[String],
) -> Option<String> {
    if !is_review_work(task, kind, paths) {
        return None;
    }
    let scope = |name: &str| policy.capabilities(name).ok().map(|caps| caps.scope());
    let allowed = settings.agent_roles(agent, policy).ok()?.allowed_roles;
    lighter_role_note(
        role,
        scope(role)?,
        allowed
            .iter()
            .filter_map(|name| Some((name.as_str(), scope(name)?))),
    )
}

/// Quiet when the call names `paths` to write or the task asks for edits.
fn is_review_work(task: &str, kind: Option<&str>, paths: &[String]) -> bool {
    if !paths.is_empty() {
        return false;
    }
    if kind == Some("review") {
        return true;
    }
    let lower = task.to_lowercase();
    let words: Vec<_> = lower.split(|c: char| !c.is_alphanumeric()).collect();
    let reads = words
        .iter()
        .any(|word| matches!(*word, "review" | "critique" | "audit"))
        || words.windows(2).any(|pair| pair == ["read", "only"]);
    let writes = words.iter().any(|word| {
        matches!(
            *word,
            "fix"
                | "fixes"
                | "implement"
                | "refactor"
                | "apply"
                | "commit"
                | "add"
                | "change"
                | "write"
                | "create"
                | "remove"
                | "update"
                | "rename"
                | "wire"
                | "drop"
        )
    });
    reads && !writes
}

/// `allowed` is ordered from the lowest role up, so the first one that cannot edit the
/// workspace is the one to suggest.
fn lighter_role_note<'a>(
    role: &str,
    scope: roles::EditScope,
    mut allowed: impl Iterator<Item = (&'a str, roles::EditScope)>,
) -> Option<String> {
    if scope != roles::EditScope::Workspace {
        return None;
    }
    let (lighter, _) = allowed.find(|(_, scope)| *scope != roles::EditScope::Workspace)?;
    Some(format!(
        "This reads as review work, and role {role} can edit the whole workspace. Role {lighter} can read the code and needs no approval; call it as {lighter}."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_work_on_an_editing_role_points_to_the_lighter_role() {
        use roomia_core::roles::EditScope::{Deliverables, Workspace};
        assert!(is_review_work(
            "Critique the plan in docs/plan.md",
            None,
            &[]
        ));
        assert!(is_review_work("Look over the diff", Some("review"), &[]));
        assert!(!is_review_work("Review the bug and fix it", None, &[]));
        assert!(!is_review_work("Add a flag to the CLI", None, &[]));
        // An edit task or a call with paths gets no warning; a review task does.
        assert!(!is_review_work(
            "Review the module and update its docs",
            None,
            &[]
        ));
        assert!(!is_review_work(
            "Audit the parser",
            None,
            &["src".to_owned()]
        ));
        assert!(is_review_work("Audit the parser", None, &[]));
        let allowed = || [("intern", Deliverables), ("junior", Workspace)].into_iter();
        let note = lighter_role_note("senior", Workspace, allowed()).unwrap();
        assert!(note.contains("role senior can edit"));
        assert!(note.contains("call it as intern"));
        assert_eq!(lighter_role_note("intern", Deliverables, allowed()), None);
        assert_eq!(
            lighter_role_note("senior", Workspace, [("junior", Workspace)].into_iter()),
            None
        );
    }

    #[test]
    fn review_work_is_not_pointed_at_a_role_the_adapter_contract_refuses() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let _state = crate::temp_state();
        let room = Room::init(dir.path())?;
        let policy = roles::Policy::load(&room)?;
        for adapter in ["devin", "cursor"] {
            assert!(
                review_role_note(
                    &Settings::default(),
                    &policy,
                    adapter,
                    "senior",
                    "review",
                    Some("review"),
                    &[]
                )
                .is_none()
            );
        }
        Ok(())
    }

    #[test]
    fn a_busy_agent_note_names_the_idle_ones_and_stays_quiet_otherwise() {
        let idle = vec!["copilot".to_owned(), "local".to_owned()];
        let note = idle_agents_note("claude3", 1, &idle).unwrap();
        assert!(note.contains("claude3 already has 1 running") && note.contains("copilot, local"));
        assert_eq!(idle_agents_note("claude3", 0, &idle), None);
        assert_eq!(idle_agents_note("claude3", 1, &[]), None);
    }

    #[test]
    fn an_output_path_the_role_cannot_write_is_flagged_before_the_call() {
        use roomia_core::roles::EditScope::{Deliverables, ReadOnly, Workspace};
        let outside = "Review it and write to docs/review.md when done.";
        assert!(
            outside_deliverables("intern", Deliverables, outside)
                .unwrap()
                .contains("docs/review.md")
        );
        assert!(
            outside_deliverables("intern", ReadOnly, outside)
                .unwrap()
                .contains("read-only")
        );
        assert!(
            outside_deliverables("senior", ReadOnly, "Write to `.roomia/deliverables/a.md`.")
                .unwrap()
                .contains("read-only")
        );
        assert_eq!(outside_deliverables("junior", Workspace, outside), None);
        assert_eq!(
            outside_deliverables(
                "intern",
                Deliverables,
                "Write to `.roomia/deliverables/a.md`."
            ),
            None
        );
        assert_eq!(
            outside_deliverables("intern", Deliverables, "Read crates/a.rs."),
            None
        );
    }

    #[test]
    fn only_small_role_caps_are_announced_before_the_call() {
        let note = small_cap_note("intern", 120_000, false).unwrap();
        assert!(note.contains("intern") && note.contains("120000"));
        assert_eq!(
            small_cap_note("intern", 120_000, true)
                .unwrap()
                .lines()
                .count(),
            1
        );
        assert_eq!(small_cap_note("senior", 3_000_000, false), None);
    }
}
