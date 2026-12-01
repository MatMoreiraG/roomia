use std::{
    collections::HashMap,
    sync::{Mutex, mpsc},
    time::Duration,
};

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
        self.0.lock().unwrap().form = form && matches!(version, "2025-11-25" | "2025-06-18");
    }

    pub(super) fn ask(&self, message: &str, write: &impl Fn(Option<Value>)) -> Option<bool> {
        let (sender, receiver) = mpsc::channel();
        let id = {
            let mut state = self.0.lock().unwrap();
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
        let reply = receiver.recv_timeout(Duration::from_secs(120)).ok();
        self.0.lock().unwrap().pending.remove(&id);
        let result = &reply?["result"];
        match result["action"].as_str()? {
            "accept" => result["content"]["confirm"].as_bool(),
            "decline" => Some(false),
            _ => None,
        }
    }

    pub(super) fn response(&self, response: Value) {
        if response["jsonrpc"] == "2.0"
            && let Some(id) = response["id"].as_str()
            && let Some(sender) = self.0.lock().unwrap().pending.remove(id)
        {
            let _ = sender.send(response);
        }
    }

    pub(super) fn close(&self) {
        let mut state = self.0.lock().unwrap();
        state.closed = true;
        state.pending.clear();
    }
}
