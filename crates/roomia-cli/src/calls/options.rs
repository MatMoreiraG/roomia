use super::*;

pub(crate) type ApprovalPrompt<'a> =
    dyn Fn(&Room, &call_approval::Request) -> Result<call_approval::State> + 'a;

#[derive(Default)]
pub struct Options<'a> {
    /// The optional `goal`, `decided`, `limits`, `where` and `done` of the call, added to the
    /// task before anything reads it.
    pub brief: Brief,
    /// Only a leader's MCP connection can supply an inline human prompt.
    pub approval_prompt: Option<&'a ApprovalPrompt<'a>>,
    pub approvals: Approvals,
    pub model: Option<String>,
    /// Set only by a leader's `call_agent` and by `roomia call` outside a job: such a call gets
    /// the menu of models when it names none. Roomia's own callers (backlog worker, garden,
    /// automatic review, plan dispatch) and called agents leave it unset: a call that
    /// names no model runs on the CLI's own.
    pub leader: Option<menu::Ask>,
    /// The model and effort come from a row of the menu: no default fills a missing effort.
    pub exact: bool,
    /// The job a leader's call continues or starts from; it runs on that job's model.
    pub kept: Option<jobs::JobModel>,
    /// Why the named model and effort are needed; required when either is not marked direct.
    pub model_reason: Option<String>,
    /// The call is a meeting guest's turn: what its job changes waits for explicit review (#319).
    pub meeting_guest: bool,
    /// Why a role above the agent's highest role is needed; required for that approval.
    pub role_reason: Option<String>,
    /// Why a timeout above the role's default time limit is needed; required for that approval.
    pub caps_reason: Option<String>,
    /// Why a follow-up turn past a conversation's round-trip limit is needed (#249); required for
    /// that approval when the conversation's `on_limit` is `ask`.
    pub conversation_reason: Option<String>,
    pub allow_unknown_model: bool,
    /// Roomia's own callers (backlog worker, gardener, plan dispatch) leave this and `preset`
    /// unset, so they take routing.toml's effort and never need a
    /// `model_reason` for it. A caller that sets either must also be able to give a reason.
    pub effort: Option<String>,
    /// Sets max_context, reply lines, effort and timeout together; a value passed wins.
    pub preset: Option<CallPreset>,
    /// `max_context` for this call only; wins over the preset and the room. 0 means no limit.
    pub max_context: Option<u64>,
    /// Accept a new session with a summary when a named job's session is over `max_context`.
    pub fresh: bool,
    pub estimate: Option<f64>,
    pub override_quota_prediction: bool,
    pub worktree: Option<bool>,
    pub read_only: bool,
    /// The reply is for a program to parse (`call_agent` `report: false`, `--no-report`): the
    /// prompt keeps the reply footer instead of asking for the report.
    pub no_report: bool,
    /// The task is a packet roomia built (`vault explain`): source held as data, with the whole
    /// form of the reply. It is not read as a request, and the room's line limit and pointer to
    /// its notes are left out, so they cannot spoil the reply.
    pub packet: bool,
    /// Roomia's own callers (plan dispatch, garden, backlog worker) leave this unset (`None`),
    /// so they never hit `caps_reason` (#218).
    pub timeout: Option<Duration>,
    pub background: Option<bool>,
    pub tier: Option<Tier>,
    /// Kind of work for auto routing; matches `routes` in routing.toml (not the permission `role`).
    pub kind: Option<String>,
    pub mcp: bool,
    /// A leader waits on this call (`roomia call`, MCP `call_agent`, plan dispatch): at a quota
    /// ask level it files an approval request for the app and waits up to 60 s for the answer.
    /// Any other call at the ask level is refused without a request.
    pub interactive: bool,
    pub decision: Option<Value>,
    pub continuation: Option<Continue>,
    /// The job whose saved work the call's checkout starts from (C13). Separate from
    /// `continuation`, which only picks the session; the two can be combined.
    pub from_saved: Option<String>,
    pub role: Option<String>,
    pub plan: Option<PlanMembership>,
    pub paths: Vec<String>,
    /// The file access the call declared (`--edit/--move/--read`, MCP `access`, #227),
    /// already validated against the workspace.
    pub access: Option<roomia_core::access::JobAccess>,
    /// Check the call as a real one would (role, model, effort, quota caps, preflight, paths)
    /// and return what would happen. No job, no approval card, no agent run, no quota spent;
    /// quota is read from cached files only.
    pub dry_run: bool,
    /// The leader's MCP session, set only on a leader's `call_agent` (never for a called agent):
    /// the call is refused once when the agent's card text changed since it was last read
    /// (`[leader] card_read_minutes`).
    pub leader_session: Option<String>,
    /// Shell command patterns a senior call expects to run (`cargo fmt*`), checked (#247).
    pub expected_shell: Vec<String>,
    /// A senior call's one-line reason for open investigation instead of a list, checked.
    pub shell_free: Option<String>,
    /// The call comes from `call_agent` or `roomia call`, which take `expected_shell`: a senior
    /// call that declares neither a list nor `shell_free` runs as junior when the agent can.
    pub shell_rule: bool,
    /// Read-only call that keeps its chair for follow-up turns (#249): with `continue` naming
    /// a job it is one turn of that job's open conversation, without it the call opens one.
    pub conversation: bool,
    /// The worker folder a Claude or Codex call runs with (#330); `None` is `default`.
    pub worker: Option<String>,
    /// Additional warnings from the caller (such as calling the leader's own account) attached to
    /// the job and its receipt.
    pub extra_warnings: Vec<String>,
}

/// What a `dry_run` call collects instead of acting: every refusal (not only the first) and
/// every approval the real call would wait for.
#[derive(Default)]
pub(super) struct DryRun {
    pub(super) role: Option<Role>,
    pub(super) role_refusal: Option<String>,
    pub(super) refusals: Vec<String>,
    pub(super) asks: Vec<String>,
    pub(super) shell: ShellNote,
}

impl DryRun {
    pub(super) fn refuse(&mut self, error: &anyhow::Error) {
        let text = format!("{error:#}");
        if !self.refusals.contains(&text) {
            self.refusals.push(text);
        }
    }

    /// A dry run records the refusal and goes on; a real call fails with it.
    pub(super) fn refuse_or_fail(dry: &mut Option<Self>, error: anyhow::Error) -> Result<()> {
        match dry.as_mut() {
            Some(dry) => dry.refuse(&error),
            None => return Err(error),
        }
        Ok(())
    }

    // Only the primary preview collects failures. Dispatch and fallbacks still
    // stop at the first failure, without turning an invalid attempt into a grant.
    pub(super) fn check<T>(preview: Option<&mut Self>, result: Result<T>) -> Result<Option<T>> {
        match (preview, result) {
            (Some(dry), Err(error)) => {
                dry.refuse(&error);
                Ok(None)
            }
            (_, result) => result.map(Some),
        }
    }

    pub(super) fn result(
        self,
        attempts: &[Attempt],
        preflight: Vec<crate::preflight::Check>,
        contract: Option<Value>,
        background: bool,
        warnings: Vec<String>,
    ) -> Value {
        let role_check = self
            .role_refusal
            .as_deref()
            .or(self.shell.role_downgraded.as_deref())
            .unwrap_or("accepted");
        let mut result = json!({
            "dry_run": true,
            "role_check": role_check,
            "agent": attempts.first().map(Attempt::instance_name),
            "would_start": self.refusals.is_empty() && !attempts.is_empty(),
            "refusals": self.refusals,
            "asks": self.asks,
            "preflight": preflight,
            "contract": contract,
            "background": background,
            "attempts": attempts.iter().map(|attempt| json!({
                "agent": attempt.instance_name(),
                "adapter": attempt.agent.name(),
                "role": attempt.config.role,
                "model": attempt.config.model,
                "effort": attempt.config.effort.map(Effort::name),
                "read_only": attempt.config.read_only,
                "fallback_only_on_limit": attempt.limit_only,
                "worker": attempt.config.worker.as_ref().and_then(WorkerCall::record),
            })).collect::<Vec<_>>(),
            "warnings": warnings,
            "note": "Dry run: no job was created, no agent ran and no quota was spent.",
        });
        self.shell.add_to(&mut result);
        result
    }
}

/// What the expected_shell rule (#247) did to a senior call that declared neither a list nor
/// `shell_free`: ran it as junior, or, on an agent that cannot run as junior, kept it senior and
/// noted that no list was given.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct ShellNote {
    pub(super) role_downgraded: Option<String>,
    pub(super) shell_undeclared: Option<String>,
}

impl ShellNote {
    pub(super) fn add_to(&self, result: &mut Value) {
        if let Some(reason) = &self.role_downgraded {
            result["role_downgraded"] = reason.as_str().into();
        }
        if let Some(note) = &self.shell_undeclared {
            result["shell_undeclared"] = note.as_str().into();
        }
    }
}

/// The expected_shell rule (#247) for one agent of the call: what it did, and the role the call
/// then asks for. A senior call that declared no shell use runs as junior where the agent can.
/// A role the policy refuses is left to the normal role check.
pub(super) fn shell_role<'a>(
    settings: &Settings,
    roles: &roles::Policy,
    options: &'a Options<'_>,
    agent: &str,
    adapter: &str,
) -> (ShellNote, Option<&'a str>) {
    let shell = settings
        .authorize_role(roles, agent, adapter, options.role.as_deref())
        .map(|grant| shell_rule(options, agent, adapter, grant.role))
        .unwrap_or_default();
    let role = match shell.role_downgraded {
        Some(_) => Some(Role::Contributor.name()),
        None => options.role.as_deref(),
    };
    (shell, role)
}

/// The expected_shell rule for one agent of the call. `granted` is the role the call would get:
/// the one it names, or the agent's default. Intern and junior calls ignore the rule.
fn shell_rule(options: &Options<'_>, agent: &str, adapter: &str, granted: Role) -> ShellNote {
    if !options.shell_rule
        || granted != Role::Operator
        || !options.expected_shell.is_empty()
        || options.shell_free.is_some()
    {
        return ShellNote::default();
    }
    if roomia_core::agent_limits::role_lock(adapter, Role::Contributor).is_some() {
        return ShellNote {
            role_downgraded: None,
            shell_undeclared: Some(format!(
                "No expected_shell or shell_free was given; {agent} cannot run as junior, so the call stays senior."
            )),
        };
    }
    let source = if options.role.is_some() {
        "role senior"
    } else {
        "the agent's default role, senior,"
    };
    ShellNote {
        role_downgraded: Some(format!(
            "Runs as junior: {source} needs expected_shell or shell_free, and neither was given."
        )),
        shell_undeclared: None,
    }
}

/// Normalize a `model_reason`: trim, keep at most two lines and 300 characters.
pub fn clean_model_reason(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lines = trimmed.lines().take(2).collect::<Vec<_>>().join("\n");
    let cleaned: String = lines.chars().take(300).collect();
    (!cleaned.trim().is_empty()).then_some(cleaned)
}

/// The reason a call gives for its model and effort.
pub(super) fn written_reason(options: &Options<'_>) -> Option<String> {
    options.model_reason.as_deref().and_then(clean_model_reason)
}

pub enum PlanMembership {
    Task(roomia_core::plan::TaskRef),
    Outside(String),
}

impl PlanMembership {
    const MCP_HELP: &str = r#"Plan is optional. To link the call to a plan task, set plan to {"id":"PLAN_ID","task":1}. Use plan_dispatch to start ready tasks from a plan."#;
    const CLI_HELP: &str = "--plan is optional. To link the call to a plan task, pass --plan PLAN_ID:TASK. Use plan_dispatch (roomia plan dispatch) to start ready tasks from a plan.";

    /// No plan, or a plan of `none`, is a call outside any plan. A single-line reason is
    /// recorded; no prefix is needed.
    pub fn from_mcp(plan: &Value, reason: Option<&str>) -> Result<Option<Self>> {
        if plan.is_null() || plan.as_str() == Some("none") {
            return Ok(Self::outside(reason));
        }
        let link: roomia_core::plan::TaskRef = serde_json::from_value(plan.clone())
            .map_err(|_| anyhow::anyhow!("Invalid plan. {}", Self::MCP_HELP))?;
        ensure!(link.task > 0, "plan task must be a positive task number");
        Ok(Some(Self::Task(link)))
    }

    pub fn from_cli(plan: Option<&str>, reason: Option<&str>) -> Result<Option<Self>> {
        let Some(plan) = plan.filter(|plan| *plan != "none") else {
            return Ok(Self::outside(reason));
        };
        let (id, task) = plan
            .split_once(':')
            .and_then(|(id, task)| Some((id, task.parse::<usize>().ok()?)))
            .filter(|(id, task)| !id.is_empty() && *task > 0)
            .with_context(|| format!("Invalid plan. {}", Self::CLI_HELP))?;
        Ok(Some(Self::Task(roomia_core::plan::TaskRef {
            id: id.to_owned(),
            task,
        })))
    }

    fn outside(reason: Option<&str>) -> Option<Self> {
        // The record and the lists show the reason on one line: keep its first.
        let reason = reason?.lines().next()?.trim();
        let reason = roomia_core::call_policy::validate_outside_plan_reason(reason).ok()?;
        Some(Self::Outside(reason.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell_call(role: Option<&str>, expected: &[&str], free: Option<&str>) -> Options<'static> {
        Options {
            role: role.map(str::to_owned),
            expected_shell: expected.iter().map(|item| (*item).to_owned()).collect(),
            shell_free: free.map(str::to_owned),
            shell_rule: true,
            ..Options::default()
        }
    }

    /// No agent is senior by default, so these tests raise the ceiling in routing.toml.
    fn senior_settings(dir: &std::path::Path) -> Result<Settings> {
        Settings::parse_at(
            "[codex]\nrole = 'senior'\n[claude]\nrole = 'senior'\n[cursor]\nrole = 'senior'\n[devin]\nrole = 'senior'\n",
            dir,
        )
    }

    #[test]
    fn a_senior_call_without_expected_shell_runs_as_junior_and_says_so() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let _state = crate::temp_state();
        let room = Room::init(dir.path())?;
        let settings = senior_settings(dir.path())?;
        let mut roles = roles::Policy::load(&room)?;
        // An untrusted folder ignores a ceiling above the built-in one.
        roles.trusted = true;
        if !roles.senior {
            return Ok(());
        }
        // Senior by name and senior as the agent's default both run as junior.
        for options in [
            shell_call(Some("senior"), &[], None),
            shell_call(None, &[], None),
        ] {
            let (note, role) = shell_role(&settings, &roles, &options, "claude", "claude");
            assert_eq!(role, Some("junior"));
            let reason = note.role_downgraded.as_deref().unwrap();
            assert!(reason.starts_with("Runs as junior"), "{reason}");
            assert_eq!(note.shell_undeclared, None);
            let mut response = json!({});
            note.add_to(&mut response);
            assert_eq!(response["role_downgraded"], reason);
        }
        // The dry run's role_check shows the same reason.
        let (note, _) = shell_role(
            &settings,
            &roles,
            &shell_call(None, &[], None),
            "codex",
            "codex",
        );
        let dry = DryRun {
            shell: note.clone(),
            ..DryRun::default()
        }
        .result(&[], Vec::new(), None, false, Vec::new());
        assert_eq!(dry["role_check"], note.role_downgraded.clone().unwrap());
        assert_eq!(dry["role_downgraded"], note.role_downgraded.unwrap());
        Ok(())
    }

    #[test]
    fn a_senior_call_with_a_list_or_shell_free_stays_senior() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let _state = crate::temp_state();
        let room = Room::init(dir.path())?;
        let settings = senior_settings(dir.path())?;
        let mut roles = roles::Policy::load(&room)?;
        // An untrusted folder ignores a ceiling above the built-in one.
        roles.trusted = true;
        if !roles.senior {
            return Ok(());
        }
        let listed = shell_call(Some("senior"), &["cargo fmt*", "git log*"], None);
        assert_eq!(
            shell_role(&settings, &roles, &listed, "codex", "codex"),
            (ShellNote::default(), Some("senior"))
        );
        let free = shell_call(None, &[], Some("open investigation of a flaky test"));
        assert_eq!(
            shell_role(&settings, &roles, &free, "claude", "claude"),
            (ShellNote::default(), None)
        );
        // Intern and junior ignore the rule, and so do calls from plan dispatch or the garden.
        let junior = shell_call(Some("junior"), &[], None);
        assert_eq!(
            shell_role(&settings, &roles, &junior, "claude", "claude"),
            (ShellNote::default(), Some("junior"))
        );
        let dispatch = Options {
            role: Some("senior".into()),
            ..Options::default()
        };
        assert_eq!(
            shell_role(&settings, &roles, &dispatch, "claude", "claude"),
            (ShellNote::default(), Some("senior"))
        );
        Ok(())
    }

    #[test]
    fn a_senior_only_agent_is_not_downgraded_and_the_missing_list_is_noted() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let _state = crate::temp_state();
        let room = Room::init(dir.path())?;
        let settings = senior_settings(dir.path())?;
        let mut roles = roles::Policy::load(&room)?;
        // An untrusted folder ignores a ceiling above the built-in one.
        roles.trusted = true;
        if !roles.senior {
            return Ok(());
        }
        let undeclared = shell_call(None, &[], None);
        for agent in ["cursor", "devin"] {
            let (note, role) = shell_role(&settings, &roles, &undeclared, agent, agent);
            assert_eq!(role, None, "{agent}");
            assert_eq!(note.role_downgraded, None, "{agent}");
            let undeclared = note.shell_undeclared.as_deref().unwrap();
            assert!(undeclared.contains("cannot run as junior"), "{undeclared}");
            let mut response = json!({});
            note.add_to(&mut response);
            assert_eq!(response["shell_undeclared"], undeclared);
            assert!(response.get("role_downgraded").is_none());
        }
        Ok(())
    }
}
