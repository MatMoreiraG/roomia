use super::*;

#[derive(Default)]
pub(super) struct Connection {
    /// A client deadline rules out waiting for a job. The 30-second awaitmail still fits.
    pub(super) client_call_seconds: Option<u64>,
    pub(super) called_agent: bool,
    pub(super) claude_channel: bool,
    pub(super) polls: Mutex<JobPolls>,
    pub(super) elicitation: Elicitation,
    pub(super) asked_trust: Mutex<bool>,
    pub(super) sent_trust_notice: AtomicBool,
    /// The MCP client name from initialize, which tells the leader's adapter.
    pub(super) client: Mutex<Option<String>>,
    /// The posture the leader last saw on this connection, and when.
    pub(super) shown: Mutex<Option<(Mode, DateTime<Utc>)>>,
    /// The event seqs the last inbox footer on this connection counted.
    pub(super) footer_shown: Mutex<Vec<u64>>,
    /// Serialize replies.
    pub(super) replies: Mutex<()>,
    /// Set by initialize: only a client that connected properly leads and gets reminders.
    pub(super) initialized: AtomicBool,
    pub(super) closed: AtomicBool,
    /// Names this leader session in `card-reads.json`.
    pub(super) session: String,
}

impl Connection {
    pub(super) fn claude_channel(&self) -> bool {
        self.claude_channel && job_channel::client_takes_it(self.client().as_deref())
    }

    pub(super) fn client(&self) -> Option<String> {
        lock(&self.client).clone()
    }

    fn shown(&self, mode: Mode) {
        *lock(&self.shown) = Some((mode, Utc::now()));
    }

    pub(super) fn brief(&self, room: &Room) -> Option<String> {
        let (posture, text) = briefing::brief(room, self.client().as_deref()).ok()?;
        self.shown(posture.mode);
        Some(text)
    }

    /// One line on the leader's posture for a tool reply, when it changed since the leader last
    /// saw it or has not been shown for a while. Called agents do not lead and get none, nor does
    /// a raw client that never initialized.
    pub(super) fn reminder(&self, room: &Room) -> Option<String> {
        if self.called_agent || !self.initialized.load(Ordering::Relaxed) {
            return None;
        }
        let (posture, rules) = briefing::posture(room, self.client().as_deref()).ok()?;
        let mut shown = lock(&self.shown);
        let now = Utc::now();
        let line = posture::reminder(&posture, *shown, &rules, now)?;
        *shown = Some((posture.mode, now));
        Some(line)
    }

    /// The inbox footer: unread events past the leader's cursor, on a tool reply when they
    /// differ from those of the last footer on this connection, leaving out the job results this
    /// reply delivers (`id X` selectors). Called agents do not lead and get none.
    pub(super) fn inbox(&self, room: &Room, delivered: &[String]) -> Option<String> {
        if self.called_agent {
            return None;
        }
        let jobs = Jobs::new(room);
        // `[merge] unanswered_review`, for leaders with no channel watch; a failure leaves the
        // reviews waiting.
        let _ = jobs.answer_unanswered(room, Utc::now(), None);
        let mut inbox = jobs.inbox(false).ok()?;
        inbox.unread.retain(|event| {
            event.job.as_ref().is_none_or(|id| {
                !delivered
                    .iter()
                    .any(|selector| selector.strip_prefix("id ") == Some(id))
            })
        });
        let footer = inbox.footer(Utc::now())?;
        let unread: Vec<u64> = inbox.unread.iter().map(|event| event.seq).collect();
        let mut shown = lock(&self.footer_shown);
        if *shown == unread {
            return None;
        }
        *shown = unread;
        Some(footer)
    }

    pub(super) fn ask(&self, message: &str, write: &impl Fn(Option<Value>)) -> Option<bool> {
        if self.called_agent {
            return None;
        }
        self.elicitation.ask(message, write)
    }

    pub(super) fn approve(
        &self,
        room: &Room,
        request: &roomia_core::call_approval::Request,
        write: &impl Fn(Option<Value>),
    ) -> Result<roomia_core::call_approval::State> {
        let message = crate::approval_card(
            room.path(),
            request,
            &Names::load(),
            &roomia_core::settings::Approvals::default(),
        );
        self.elicitation
            .approve(room.path(), request, &message, write)
    }

    pub(super) fn ensure_trust(&self, room: &Room, write: &impl Fn(Option<Value>)) -> Result<bool> {
        let mut asked = lock(&self.asked_trust);
        if trust::is_trusted(room)? {
            return Ok(true);
        }
        if !*asked {
            *asked = true;
            let workspace = roomia_core::platform::os::fs::canonicalize(room.workspace())?;
            if self.ask(&trust::question(&workspace), write) == Some(true) {
                trust::set(&workspace, true)?;
                return trust::is_trusted(room);
            }
        }
        Ok(false)
    }
}
