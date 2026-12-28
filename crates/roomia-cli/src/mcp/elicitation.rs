use std::{
    collections::HashMap,
    sync::{Mutex, mpsc},
    time::Duration,
};

struct Pending<'a> {
    owner: &'a Elicitation,
    id: String,
    receiver: mpsc::Receiver<Value>,
    write: &'a dyn Fn(Option<Value>),
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        // Still listed means no reply came, so the client may be showing the form.
        if super::lock(&self.owner.0)
            .pending
            .remove(&self.id)
            .is_some()
        {
            (self.write)(Some(json!({
                "jsonrpc": "2.0", "method": "notifications/cancelled",
                "params": {"requestId": self.id, "reason": "No longer waiting for this answer."}
            })));
        }
    }
}

fn decision(reply: &Value) -> Option<bool> {
    let result = &reply["result"];
    match result["action"].as_str()? {
        "accept" => result["content"]["confirm"].as_bool(),
        "decline" => Some(false),
        _ => None,
    }
}

use serde_json::{Value, json};

#[derive(Default)]
pub(super) struct Elicitation(Mutex<State>);

#[derive(Default)]
struct State {
    form: bool,
    closed: bool,
    next: u64,
    pending: HashMap<String, mpsc::Sender<Value>>,
}

impl Elicitation {
    pub(super) fn initialize(&self, version: &str, params: &Value) {
        let form = params["capabilities"]["elicitation"]
            .as_object()
            .is_some_and(|spec| spec.is_empty() || spec.get("form").is_some_and(Value::is_object));
        super::lock(&self.0).form = form && matches!(version, "2025-11-25" | "2025-06-18");
    }

    fn start<'a>(
        &'a self,
        message: &str,
        write: &'a impl Fn(Option<Value>),
    ) -> Option<Pending<'a>> {
        let (sender, receiver) = mpsc::channel();
        let id = {
            let mut state = super::lock(&self.0);
            if !state.form || state.closed {
                return None;
            }
            state.next += 1;
            let id = format!("roomia-elicitation-{}", state.next);
            state.pending.insert(id.clone(), sender);
            id
        };
        write(Some(json!({
            "jsonrpc": "2.0", "id": id, "method": "elicitation/create",
            "params": {
                "message": message,
                "requestedSchema": {
                    "type": "object",
                    "properties": {"confirm": {"type":"boolean", "title":"Approve"}},
                    "required":["confirm"],
                }
            }
        })));
        Some(Pending {
            owner: self,
            id,
            receiver,
            write,
        })
    }

    pub(super) fn ask(&self, message: &str, write: &impl Fn(Option<Value>)) -> Option<bool> {
        let pending = self.start(message, write)?;
        decision(
            &pending
                .receiver
                .recv_timeout(Duration::from_secs(120))
                .ok()?,
        )
    }

    pub(super) fn approve(
        &self,
        room: &std::path::Path,
        request: &roomia_core::call_approval::Request,
        message: &str,
        write: &impl Fn(Option<Value>),
    ) -> anyhow::Result<roomia_core::call_approval::State> {
        use roomia_core::call_approval::{self, Answer};

        let Some(pending) = self.start(message, write) else {
            return call_approval::wait(room, request);
        };
        call_approval::wait_with(room, request, || {
            let reply = pending.receiver.try_recv().ok()?;
            decision(&reply).map(|yes| if yes { Answer::Approve } else { Answer::Deny })
        })
    }

    pub(super) fn response(&self, response: Value) {
        if response["jsonrpc"] == "2.0"
            && let Some(id) = response["id"].as_str()
            && let Some(sender) = super::lock(&self.0).pending.remove(id)
        {
            let _ = sender.send(response);
        }
    }

    pub(super) fn close(&self) {
        let mut state = super::lock(&self.0);
        state.closed = true;
        state.pending.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use roomia_core::call_approval::{self, Answer, State};

    #[test]
    fn the_first_answer_wins_and_late_form_replies_are_ignored() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let forms = Elicitation::default();
        forms.initialize(
            "2025-11-25",
            &json!({"capabilities":{"elicitation":{"form":{}}}}),
        );
        for app_first in [true, false] {
            let request = crate::file_approval(room, call_approval::WAIT);
            let reply = |message: Option<Value>| {
                let message = message.unwrap();
                assert_eq!(message["method"], "elicitation/create");
                if app_first {
                    call_approval::answer(room, &request.id, Answer::Deny, "app").unwrap();
                }
                forms.response(json!({
                    "jsonrpc": "2.0", "id": message["id"],
                    "result": {"action":"accept", "content":{"confirm":true}}
                }));
            };
            let result = forms.approve(room, &request, "Approve this call?", &reply)?;
            let saved = call_approval::read(room, &request.id)?.unwrap();
            assert_eq!(
                result,
                if app_first {
                    State::Denied
                } else {
                    State::Approved
                }
            );
            assert_eq!(
                saved.answered_by.as_deref(),
                Some(if app_first { "app" } else { "mcp" })
            );
            assert!(super::super::lock(&forms.0).pending.is_empty());
        }
        Ok(())
    }

    #[test]
    fn a_form_left_without_a_reply_is_cancelled() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let forms = Elicitation::default();
        forms.initialize("2025-11-25", &json!({"capabilities":{"elicitation":{}}}));
        for answered_in_app in [true, false] {
            let wait = if answered_in_app {
                call_approval::WAIT
            } else {
                chrono::TimeDelta::milliseconds(50)
            };
            let request = crate::file_approval(room, wait);
            let sent = Mutex::new(Vec::new());
            let write = |message: Option<Value>| {
                let message = message.unwrap();
                if answered_in_app && message["method"] == "elicitation/create" {
                    call_approval::answer(room, &request.id, Answer::Approve, "app").unwrap();
                }
                super::super::lock(&sent).push(message);
            };
            let result = forms.approve(room, &request, "Approve this call?", &write)?;
            assert_eq!(
                result,
                if answered_in_app {
                    State::Approved
                } else {
                    State::Expired
                }
            );
            let sent = super::super::lock(&sent);
            assert_eq!(sent.len(), 2, "{sent:?}");
            assert_eq!(sent[1]["method"], "notifications/cancelled");
            assert_eq!(sent[1]["params"]["requestId"], sent[0]["id"]);
            assert!(sent[1].get("id").is_none());
            assert!(super::super::lock(&forms.0).pending.is_empty());
        }
        Ok(())
    }
}
