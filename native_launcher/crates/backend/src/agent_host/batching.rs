//! Turn events to the panel: text joined to at most 10 batches per second per chat
//! (`frontend/agent_host/batching.py`).
//!
//! Text, thinking and status lines wait for the chat's next slot; anything else (tool
//! start/done, errors, turn end) goes at once, after the text before it. Chats not on screen
//! (`set_visible`) get no text, only one status line per second: the running tool and how
//! long it has run, or the wait the turn itself named. An error or turn end stops a chat's
//! status line, and so do 2 minutes with no event or a tool call past 30 minutes.
//!
//! ponytail: the clock is the caller's (`now`, seconds) and every call returns the batches
//! it emits as `(conv_id, events)`; the caller holds the lock and sends them. Python's
//! `wake` event is the caller's own notify.

use std::collections::HashSet;

use serde_json::{json, Value};

use crate::store::pyjson::{pystr, truthy};

const FOLD_TYPES: [&str; 3] = ["text_delta", "thinking", "status"];
const HIDDEN_FOLD_TYPES: [&str; 5] = ["text_delta", "thinking", "status", "tool", "tool_done"];
const END_TYPES: [&str; 1] = ["agent_stopped"];
const QUIET_TYPES: [&str; 2] = ["agent_stopped", "error"];
pub const SILENT_AFTER_S: f64 = 120.0;
pub const TOOL_CAP_S: f64 = 1800.0;

pub type Emitted = Vec<(String, Vec<Value>)>;

/// `str(value or "")`.
fn s(value: Option<&Value>) -> String {
    value.filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

/// `coalesce`: join adjacent text/thinking chunks of one run; a newer status line replaces the last.
pub fn coalesce(events: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for event in events {
        let current = event.clone();
        let kind = s(current.get("type"));
        if let Some(previous) = out.last_mut() {
            let same_run = previous.get("conv_id") == current.get("conv_id") && previous.get("run_id") == current.get("run_id");
            if same_run && (kind == "text_delta" || kind == "thinking") && s(previous.get("type")) == kind {
                let joined = s(previous.get("text")) + &s(current.get("text"));
                if let Some(map) = previous.as_object_mut() {
                    map.insert("text".into(), json!(joined));
                }
                continue;
            }
            if same_run && kind == "status" && s(previous.get("type")) == "status" {
                *previous = current;
                continue;
            }
        }
        out.push(current);
    }
    out
}

struct Chat {
    pending: Vec<Value>,
    due: f64,
    last_emit: f64,
    run_id: String,
    run_started: f64,
    tool: String,
    tool_started: f64,
    waiting: String,
    last_status: f64,
    last_event: f64,
    active: bool,
}

impl Chat {
    fn new() -> Self {
        Chat {
            pending: Vec::new(),
            due: 0.0,
            last_emit: f64::NEG_INFINITY,
            run_id: String::new(),
            run_started: 0.0,
            tool: String::new(),
            tool_started: 0.0,
            waiting: String::new(),
            last_status: f64::NEG_INFINITY,
            last_event: 0.0,
            active: false,
        }
    }
}

pub struct Batcher {
    gap: f64,
    status_every_s: f64,
    /// In first-seen order, as Python's dict.
    chats: Vec<(String, Chat)>,
    /// None: every chat is on screen.
    visible: Option<HashSet<String>>,
}

impl Batcher {
    pub fn new(per_second: f64, status_every_s: f64) -> Self {
        Batcher { gap: 1.0 / per_second, status_every_s, chats: Vec::new(), visible: None }
    }

    /// Text waits for its slot: the loop keeps its 50 ms cadence until it is sent.
    pub fn has_pending(&self) -> bool {
        self.chats.iter().any(|(_, chat)| !chat.pending.is_empty())
    }

    fn is_visible(&self, conv_id: &str) -> bool {
        match &self.visible {
            None => true,
            Some(ids) => ids.contains(conv_id),
        }
    }

    /// Chats on screen get live text; None means all. Text already waiting is sent first.
    pub fn set_visible(&mut self, chat_ids: Option<Vec<String>>, now: f64) -> Emitted {
        self.visible = chat_ids.map(|ids| ids.into_iter().collect());
        let mut out = Emitted::new();
        for i in 0..self.chats.len() {
            if !self.is_visible(&self.chats[i].0) {
                let (conv_id, chat) = &mut self.chats[i];
                flush_chat(conv_id, chat, now, &mut out);
                chat.last_status = f64::NEG_INFINITY;
            }
        }
        out
    }

    pub fn feed(&mut self, event: &Value, now: f64) -> Emitted {
        let conv_id = s(event.get("conv_id"));
        let kind = s(event.get("type"));
        let mut out = Emitted::new();
        let visible = self.is_visible(&conv_id);
        let i = match self.chats.iter().position(|(c, _)| *c == conv_id) {
            Some(i) => i,
            None => {
                self.chats.push((conv_id.clone(), Chat::new()));
                self.chats.len() - 1
            }
        };
        let (gap, every) = (self.gap, self.status_every_s);
        let chat = &mut self.chats[i].1;
        track(chat, event, &kind, now);
        if !visible {
            if HIDDEN_FOLD_TYPES.contains(&kind.as_str()) {
                if chat.active && now - chat.last_status >= every {
                    send_status(&conv_id, chat, now, &mut out);
                }
                return out;
            }
            chat.pending.push(event.clone());
            flush_chat(&conv_id, chat, now, &mut out);
        } else {
            if chat.pending.is_empty() {
                chat.due = now.max(chat.last_emit) + gap;
            }
            chat.pending.push(event.clone());
            if !FOLD_TYPES.contains(&kind.as_str()) {
                flush_chat(&conv_id, chat, now, &mut out);
            }
        }
        if END_TYPES.contains(&kind.as_str()) && chat.pending.is_empty() {
            self.chats.remove(i);
        }
        out
    }

    /// Send text whose slot has come, and the once-a-second status of hidden busy chats.
    pub fn flush_due(&mut self, now: f64) -> Emitted {
        let mut out = Emitted::new();
        let every = self.status_every_s;
        let mut i = 0;
        while i < self.chats.len() {
            let visible = self.is_visible(&self.chats[i].0);
            let (conv_id, chat) = &mut self.chats[i];
            if !chat.pending.is_empty() && now >= chat.due {
                flush_chat(conv_id, chat, now, &mut out);
            } else if chat.active && went_quiet(chat, now) {
                chat.active = false;
                chat.tool.clear();
            } else if chat.active && !visible && now - chat.last_status >= every {
                send_status(conv_id, chat, now, &mut out);
            }
            if !chat.active && chat.pending.is_empty() {
                self.chats.remove(i);
            } else {
                i += 1;
            }
        }
        out
    }

    /// Send everything waiting now (shutdown).
    pub fn flush(&mut self, now: f64) -> Emitted {
        let mut out = Emitted::new();
        for (conv_id, chat) in self.chats.iter_mut() {
            flush_chat(conv_id, chat, now, &mut out);
        }
        out
    }
}

fn went_quiet(chat: &Chat, now: f64) -> bool {
    if !chat.tool.is_empty() {
        return now - chat.tool_started > TOOL_CAP_S;
    }
    now - chat.last_event > SILENT_AFTER_S
}

fn track(chat: &mut Chat, event: &Value, kind: &str, now: f64) {
    let run_id = s(event.get("run_id"));
    if !run_id.is_empty() && run_id != chat.run_id {
        chat.run_id = run_id;
        chat.run_started = now;
        chat.tool.clear();
    }
    if QUIET_TYPES.contains(&kind) {
        chat.active = false;
        chat.tool.clear();
        return;
    }
    if !HIDDEN_FOLD_TYPES.contains(&kind) {
        return;
    }
    if !chat.active {
        chat.active = true;
        chat.run_started = now;
    }
    chat.last_event = now;
    chat.waiting = if kind == "status" && event.get("waiting").is_some_and(truthy) { s(event.get("text")) } else { String::new() };
    if kind == "tool" {
        let tool = event.get("tool").filter(|t| t.is_object());
        chat.tool = Some(s(tool.and_then(|t| t.get("name")))).filter(|n| !n.is_empty()).unwrap_or_else(|| "tool".into());
        chat.tool_started = now;
    } else if kind == "tool_done" {
        chat.tool.clear();
    }
}

fn flush_chat(conv_id: &str, chat: &mut Chat, now: f64, out: &mut Emitted) {
    if chat.pending.is_empty() {
        return;
    }
    let batch = coalesce(&std::mem::take(&mut chat.pending));
    chat.last_emit = now;
    out.push((conv_id.to_string(), batch));
}

fn send_status(conv_id: &str, chat: &mut Chat, now: f64, out: &mut Emitted) {
    chat.last_status = now;
    let since = if chat.tool.is_empty() { chat.run_started } else { chat.tool_started };
    let elapsed = ((now - since) as i64).max(0);
    let label = if chat.tool.is_empty() { "Working" } else { chat.tool.as_str() };
    let text = if chat.waiting.is_empty() { format!("{label} · {elapsed}s") } else { chat.waiting.clone() };
    out.push((
        conv_id.to_string(),
        vec![json!({
            "type": "status", "conv_id": conv_id, "run_id": chat.run_id, "text": text,
            "waiting": !chat.waiting.is_empty(), "tool": chat.tool, "elapsed_s": elapsed, "heartbeat": true,
        })],
    ));
}

/// The parity probe: `{"ops": [{"op": "feed", "event": {...}, "t": 0.0}, {"op": "flush_due", "t": 0.1},
/// {"op": "set_visible", "ids": [...] | null, "t": ...}, {"op": "flush", "t": ...}]}` →
/// every emitted `[conv_id, events]`, in order, and `has_pending` after each op.
pub fn probe(body: &Value) -> Value {
    let per_second = body["per_second"].as_f64().unwrap_or(10.0);
    let every = body["status_every_s"].as_f64().unwrap_or(1.0);
    let mut batcher = Batcher::new(per_second, every);
    let mut emits = Vec::new();
    let mut pending = Vec::new();
    for op in body["ops"].as_array().into_iter().flatten() {
        let now = op["t"].as_f64().unwrap_or(0.0);
        let out = match op["op"].as_str().unwrap_or_default() {
            "feed" => batcher.feed(&op["event"], now),
            "flush_due" => batcher.flush_due(now),
            "flush" => batcher.flush(now),
            "set_visible" => batcher.set_visible(op["ids"].as_array().map(|ids| ids.iter().map(pystr).collect()), now),
            other => return json!({"error": format!("unknown op {other}")}),
        };
        emits.extend(out.into_iter().map(|(conv, events)| json!([conv, events])));
        pending.push(batcher.has_pending());
    }
    json!({"emits": emits, "pending": pending})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_waits_for_its_slot_and_joins() {
        let mut b = Batcher::new(10.0, 1.0);
        let t = |text: &str| json!({"type": "text_delta", "conv_id": "c", "run_id": "r", "text": text});
        assert!(b.feed(&t("a"), 0.0).is_empty());
        assert!(b.feed(&t("b"), 0.05).is_empty());
        assert!(b.flush_due(0.05).is_empty());
        let out = b.flush_due(0.1);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].1, vec![t("ab")]);
    }

    #[test]
    fn hidden_chat_gets_one_status_a_second() {
        let mut b = Batcher::new(10.0, 1.0);
        b.set_visible(Some(vec![]), 0.0);
        let tool = json!({"type": "tool", "conv_id": "c", "run_id": "r", "tool": {"name": "spawn"}});
        let out = b.feed(&tool, 0.0);
        assert_eq!(out[0].1[0]["text"], "spawn · 0s");
        assert!(b.flush_due(0.5).is_empty());
        assert_eq!(b.flush_due(2.4)[0].1[0]["text"], "spawn · 2s");
    }
}
