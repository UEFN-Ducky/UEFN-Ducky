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
//!
//! Ducky's own turns push through [`send`]: a [`Live`] keeps what a chat no window shows
//! streamed, so a chat opened mid-turn gets its whole text at once. A coding agent's turn
//! is batched in the plugin host (`frontend/agent_host/batching.py`) before it gets here.

use std::collections::HashSet;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::api::Api;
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

    /// No chat waits or runs: nothing for the loop to do until the next event.
    pub fn is_idle(&self) -> bool {
        self.chats.is_empty()
    }

    fn tracks(&self, conv_id: &str) -> bool {
        self.chats.iter().any(|(c, _)| c == conv_id)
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

// ---- the windows' side of Ducky's own turns --------------------------------------------

/// What one hidden chat may hold. Past either, its oldest finished tool calls go: the saved
/// copy the chat loads when opened has them, and the windows' backlog (`api/push.rs`) is
/// not flooded by one long hidden turn.
const HELD_MAX_EVENTS: usize = 200;
const HELD_MAX_BYTES: usize = 1024 * 1024;

/// A hidden chat's events in order, text joined as it comes, and about how many bytes.
struct Held {
    conv_id: String,
    events: Vec<Value>,
    bytes: usize,
}

fn weight(event: &Value) -> usize {
    match event.get("type").and_then(Value::as_str) {
        Some("text_delta" | "thinking") => 64 + event.get("text").and_then(Value::as_str).map_or(0, str::len),
        _ => event.to_string().len(),
    }
}

impl Held {
    fn push(&mut self, event: &Value) {
        let kind = s(event.get("type"));
        if let Some(last) = self.events.last_mut() {
            let same_run = last.get("conv_id") == event.get("conv_id") && last.get("run_id") == event.get("run_id");
            if same_run && (kind == "text_delta" || kind == "thinking") && s(last.get("type")) == kind {
                let text = s(event.get("text"));
                self.bytes += text.len();
                // Added in place: a long hidden reply is not copied again for each word.
                match last.get_mut("text") {
                    Some(Value::String(so_far)) => so_far.push_str(&text),
                    _ => last["text"] = json!(text),
                }
                return;
            }
            if same_run && kind == "status" && s(last.get("type")) == "status" {
                self.bytes = self.bytes.saturating_sub(weight(last)) + weight(event);
                *last = event.clone();
                return;
            }
        }
        self.bytes += weight(event);
        self.events.push(event.clone());
        while self.events.len() > HELD_MAX_EVENTS || self.bytes > HELD_MAX_BYTES {
            let Some(end) = self.first_finished_tools() else { break };
            for dropped in self.events.drain(..=end) {
                self.bytes = self.bytes.saturating_sub(weight(&dropped));
            }
        }
    }

    /// The end of the oldest stretch whose every tool call is done: the `tool_done` that
    /// leaves none running. Text after the last such call (still being written) is never in it.
    fn first_finished_tools(&self) -> Option<usize> {
        let mut running: Vec<String> = Vec::new();
        for (i, event) in self.events.iter().enumerate() {
            let id = s(event.get("tool").and_then(|t| t.get("id")));
            match event.get("type").and_then(Value::as_str) {
                Some("tool") => running.push(id),
                Some("tool_done") => {
                    if let Some(at) = running.iter().position(|r| *r == id) {
                        running.remove(at);
                    } else {
                        running.pop();
                    }
                    if running.is_empty() {
                        return Some(i);
                    }
                }
                _ => {}
            }
        }
        None
    }
}

/// A [`Batcher`] plus what each hidden chat streamed meanwhile. The batcher sends a hidden
/// chat nothing but its status line; its text, thinking and tool rows wait here, and go
/// out joined, in order, before the chat's next other event (an error, a question, its
/// end) or as soon as a window shows it.
pub struct Live {
    batcher: Batcher,
    /// None: every chat is on screen.
    visible: Option<HashSet<String>>,
    held: Vec<Held>,
}

impl Default for Live {
    fn default() -> Self {
        Live { batcher: Batcher::new(10.0, 1.0), visible: None, held: Vec::new() }
    }
}

impl Live {
    fn shown(&self, conv_id: &str) -> bool {
        self.visible.as_ref().is_none_or(|ids| ids.contains(conv_id))
    }

    fn hold(&mut self, conv_id: &str, event: &Value) {
        let i = match self.held.iter().position(|h| h.conv_id == conv_id) {
            Some(i) => i,
            None => {
                self.held.push(Held { conv_id: conv_id.to_string(), events: Vec::new(), bytes: 0 });
                self.held.len() - 1
            }
        };
        self.held[i].push(event);
    }

    fn release(&mut self, conv_id: &str, out: &mut Emitted) {
        if let Some(i) = self.held.iter().position(|h| h.conv_id == conv_id) {
            let held = self.held.remove(i);
            out.push((held.conv_id, held.events));
        }
    }

    /// Something waits: text for its slot, a busy chat's status line, a hidden chat's text.
    pub fn is_idle(&self) -> bool {
        self.batcher.is_idle() && self.held.is_empty()
    }

    pub fn feed(&mut self, event: &Value, now: f64) -> Emitted {
        let conv_id = s(event.get("conv_id"));
        let kind = s(event.get("type"));
        let mut out = Emitted::new();
        if !self.shown(&conv_id) {
            if HIDDEN_FOLD_TYPES.contains(&kind.as_str()) {
                self.hold(&conv_id, event);
            } else {
                self.release(&conv_id, &mut out);
            }
        }
        out.extend(self.batcher.feed(event, now));
        out
    }

    /// The chats the windows show now: a chat just opened gets what it streamed while hidden.
    pub fn set_visible(&mut self, chat_ids: Option<Vec<String>>, now: f64) -> Emitted {
        self.visible = chat_ids.clone().map(|ids| ids.into_iter().collect());
        let mut out = Emitted::new();
        let opened: Vec<String> = self.held.iter().map(|h| h.conv_id.clone()).filter(|c| self.shown(c)).collect();
        for conv_id in opened {
            self.release(&conv_id, &mut out);
        }
        out.extend(self.batcher.set_visible(chat_ids, now));
        out
    }

    pub fn flush_due(&mut self, now: f64) -> Emitted {
        let mut out = self.batcher.flush_due(now);
        // A hidden turn that went quiet without an end: its text goes rather than waits forever.
        let dropped: Vec<String> = self.held.iter().map(|h| h.conv_id.clone()).filter(|c| !self.batcher.tracks(c)).collect();
        for conv_id in dropped {
            self.release(&conv_id, &mut out);
        }
        out
    }

    pub fn flush(&mut self, now: f64) -> Emitted {
        let mut out = Emitted::new();
        for conv_id in self.held.iter().map(|h| h.conv_id.clone()).collect::<Vec<_>>() {
            self.release(&conv_id, &mut out);
        }
        out.extend(self.batcher.flush(now));
        out
    }
}

/// The loop's cadence while something waits (Python's host loop: about every 50 ms).
const TICK: Duration = Duration::from_millis(50);

/// Every window's [`Live`], and whether its loop runs.
static LIVE: LazyLock<Mutex<(Live, bool)>> = LazyLock::new(Mutex::default);
static CLOCK: LazyLock<Instant> = LazyLock::new(Instant::now);

fn clock() -> f64 {
    CLOCK.elapsed().as_secs_f64()
}

type Publish<'a> = &'a mut dyn FnMut(Vec<Value>);

/// Callers still hold [`LIVE`]: a batch computed earlier can never be published after a
/// later one (a tick's older text after the turn's end). `Api::publish` never blocks and
/// never calls back here.
fn emit(out: Emitted, publish: Publish) {
    let events: Vec<Value> = out.into_iter().flat_map(|(_, events)| events).collect();
    if !events.is_empty() {
        publish(events);
    }
}

/// One push of a turn of Ducky's own to the windows: text in at most 10 batches a second,
/// a hidden chat's as one status line a second, everything else at once after what waits.
pub fn send(api: &Api, push: Value) {
    let handle = api.handle();
    let start = send_with(&push, handle.is_some(), &mut |events: Vec<Value>| api.publish(events));
    if let (true, Some(api)) = (start, handle) {
        tokio::spawn(tick(api));
    }
}

/// True when the loop must start.
fn send_with(push: &Value, can_tick: bool, publish: Publish) -> bool {
    let now = clock();
    let mut live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    let mut out = live.0.feed(push, now);
    let start = !live.1 && !live.0.is_idle();
    if !can_tick {
        // No runtime handle to tick on: nothing may wait for a loop that never runs.
        out.extend(live.0.flush(now));
    } else if start {
        live.1 = true;
    }
    emit(out, publish);
    start
}

/// The windows show `chat_ids` now (None: every chat); what waits for them goes.
pub fn set_visible(api: &Api, chat_ids: Option<Vec<String>>) {
    set_visible_with(chat_ids, &mut |events: Vec<Value>| api.publish(events));
}

fn set_visible_with(chat_ids: Option<Vec<String>>, publish: Publish) {
    let mut live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    let out = live.0.set_visible(chat_ids, clock());
    emit(out, publish);
}

/// Sends what is due every [`TICK`] until nothing waits.
async fn tick(api: Arc<Api>) {
    loop {
        tokio::time::sleep(TICK).await;
        if !tick_once(&mut |events: Vec<Value>| api.publish(events)) {
            return;
        }
    }
}

/// One look at what is due; false when nothing waits any more.
fn tick_once(publish: Publish) -> bool {
    let mut live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    let out = live.0.flush_due(clock());
    live.1 = !live.0.is_idle();
    emit(out, publish);
    live.1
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

    fn word(n: usize) -> Value {
        json!({"type": "text_delta", "conv_id": "c", "run_id": "r", "text": format!("w{n} ")})
    }

    fn end() -> Value {
        json!({"type": "agent_stopped", "conv_id": "c", "run_id": "r", "reason": "done"})
    }

    /// Every event sent, in order, one list per batch.
    fn sent(out: Emitted, into: &mut Vec<Vec<Value>>) {
        into.extend(out.into_iter().map(|(_, events)| events));
    }

    fn text_batches(batches: &[Vec<Value>]) -> Vec<&Vec<Value>> {
        batches.iter().filter(|b| b.iter().any(|e| e["type"] == "text_delta")).collect()
    }

    fn all_text(batches: &[Vec<Value>]) -> String {
        batches.iter().flatten().filter(|e| e["type"] == "text_delta").map(|e| e["text"].as_str().unwrap_or_default()).collect()
    }

    /// 100 words in one second, the loop looking after each, then the turn's end.
    fn hundred_words(live: &mut Live) -> Vec<Vec<Value>> {
        let mut batches = Vec::new();
        for n in 0..100 {
            let t = n as f64 * 0.01;
            sent(live.feed(&word(n), t), &mut batches);
            sent(live.flush_due(t), &mut batches);
        }
        sent(live.feed(&end(), 1.0), &mut batches);
        batches
    }

    #[test]
    fn a_shown_chat_gets_about_ten_pushes_a_second_holding_the_whole_text() {
        let mut live = Live::default();
        let batches = hundred_words(&mut live);
        let texts = text_batches(&batches).len();
        assert!((8..=11).contains(&texts), "{texts} text pushes");
        let want: String = (0..100).map(|n| format!("w{n} ")).collect();
        assert_eq!(all_text(&batches), want);
        assert_eq!(batches.last().unwrap().last().unwrap(), &end(), "the end goes last, after the text");
        assert!(live.is_idle(), "the end of a turn leaves nothing waiting");
    }

    #[test]
    fn a_hidden_chat_gets_its_text_once_at_the_end() {
        let mut live = Live::default();
        live.set_visible(Some(vec!["other".into()]), 0.0);
        let batches = hundred_words(&mut live);
        let texts = text_batches(&batches);
        assert!((1..=2).contains(&texts.len()), "{} text pushes", texts.len());
        let want: String = (0..100).map(|n| format!("w{n} ")).collect();
        assert_eq!(all_text(&batches), want);
        assert_eq!(batches.last().unwrap().last().unwrap(), &end());
        assert!(live.is_idle());
    }

    #[test]
    fn a_hidden_chat_opened_mid_turn_gets_its_whole_text_at_once() {
        let mut live = Live::default();
        let mut batches = Vec::new();
        sent(live.set_visible(Some(vec![]), 0.0), &mut batches);
        for n in 0..50 {
            sent(live.feed(&word(n), n as f64 * 0.01), &mut batches);
        }
        assert!(text_batches(&batches).is_empty(), "no text while hidden");
        let opened = live.set_visible(Some(vec!["c".into()]), 0.5);
        assert_eq!(opened.len(), 1);
        assert_eq!(opened[0].1, vec![json!({"type": "text_delta", "conv_id": "c", "run_id": "r", "text": (0..50).map(|n| format!("w{n} ")).collect::<String>()})]);
        sent(opened, &mut batches);
        sent(live.feed(&word(50), 0.6), &mut batches);
        sent(live.flush_due(0.8), &mut batches);
        assert!(all_text(&batches).ends_with("w49 w50 "), "{}", all_text(&batches));
    }

    #[tokio::test]
    async fn a_turns_push_waits_for_its_slot_and_its_end_sends_it() {
        let dir = std::env::temp_dir().join(format!("ducky-batching-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let api = Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), std::collections::HashMap::new());
        let conv = format!("c-{}", crate::api::uuid4());
        send(&api, json!({"type": "text_delta", "conv_id": conv, "text": "hi"}));
        assert!(LIVE.lock().unwrap().0.batcher.tracks(&conv), "the text waits for its slot");
        send(&api, json!({"type": "agent_stopped", "conv_id": conv, "run_id": "r", "reason": "done"}));
        let live = LIVE.lock().unwrap();
        assert!(!live.0.batcher.tracks(&conv) && live.0.held.iter().all(|h| h.conv_id != conv), "nothing of the turn waits after its end");
        drop(live);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_tool_row_or_an_error_sends_what_waits_first_in_order() {
        let tool = json!({"type": "tool", "conv_id": "c", "run_id": "r", "tool": {"name": "spawn"}});
        let error = json!({"type": "error", "conv_id": "c", "run_id": "r", "text": "boom"});
        for hidden in [false, true] {
            let mut live = Live::default();
            if hidden {
                live.set_visible(Some(vec![]), 0.0);
            }
            let mut batches = Vec::new();
            sent(live.feed(&word(1), 0.0), &mut batches);
            sent(live.feed(&tool, 0.01), &mut batches);
            sent(live.feed(&word(2), 0.02), &mut batches);
            sent(live.feed(&error, 0.03), &mut batches);
            let kinds: Vec<String> = batches.iter().flatten().filter(|e| e["heartbeat"] != true).map(|e| pystr(&e["type"])).collect();
            assert_eq!(kinds, ["text_delta", "tool", "text_delta", "error"], "hidden={hidden}");
            assert!(!live.batcher.has_pending() && live.held.is_empty(), "hidden={hidden}");
        }
    }

    fn tool(n: usize) -> Value {
        json!({"type": "tool", "conv_id": "c", "run_id": "r", "tool": {"id": format!("t{n}"), "name": "read"}})
    }

    fn tool_done(n: usize, text: &str) -> Value {
        json!({"type": "tool_done", "conv_id": "c", "run_id": "r", "success": true, "text": text, "tool": {"id": format!("t{n}"), "name": "read"}})
    }

    #[test]
    fn a_long_hidden_turn_holds_at_most_its_cap_and_keeps_the_text_in_progress() {
        for result in ["ok".to_string(), "x".repeat(20_000)] {
            let mut live = Live::default();
            live.set_visible(Some(vec![]), 0.0);
            for n in 0..500 {
                live.feed(&word(n), 0.0);
                live.feed(&tool(n), 0.0);
                live.feed(&tool_done(n, &result), 0.0);
            }
            for n in 500..520 {
                live.feed(&word(n), 0.0);
            }
            let held = &live.held[0];
            assert!(held.events.len() <= HELD_MAX_EVENTS, "{} events held", held.events.len());
            assert!(held.bytes <= HELD_MAX_BYTES, "{} bytes held", held.bytes);
            let want: String = (500..520).map(|n| format!("w{n} ")).collect();
            assert_eq!(held.events.last().unwrap()["text"], want, "the text still being written stays whole");
            let first = &held.events[0];
            assert!(first["type"] == "text_delta" || first["type"] == "tool", "a group goes whole, never half: {first}");
            let opened = live.set_visible(Some(vec!["c".into()]), 1.0);
            assert_eq!(opened[0].1.last().unwrap()["text"], want);
        }
    }

    #[test]
    fn a_running_tool_call_is_never_dropped_from_what_a_hidden_chat_holds() {
        let mut live = Live::default();
        live.set_visible(Some(vec![]), 0.0);
        live.feed(&tool(9999), 0.0);
        for n in 0..300 {
            live.feed(&tool(n), 0.0);
            live.feed(&tool_done(n, "ok"), 0.0);
        }
        assert_eq!(live.held[0].events[0], tool(9999), "nothing finished before a running call");
    }

    #[test]
    fn every_batch_is_published_while_the_lock_is_held() {
        let conv = format!("c-{}", crate::api::uuid4());
        let mut published = 0;
        let mut check = |events: Vec<Value>| {
            assert!(LIVE.try_lock().is_err(), "published after the lock was let go: {events:?}");
            published += 1;
        };
        // Other tests share LIVE: the loop looks a bounded number of times, and only the
        // error (sent at once, shown or not) must be published.
        send_with(&json!({"type": "text_delta", "conv_id": conv, "run_id": "r", "text": "hi"}), true, &mut check);
        std::thread::sleep(Duration::from_millis(150));
        tick_once(&mut check);
        send_with(&json!({"type": "error", "conv_id": conv, "run_id": "r", "text": "boom"}), false, &mut check);
        for _ in 0..10 {
            if !tick_once(&mut check) {
                break;
            }
        }
        assert!(published >= 1, "{published} batches");
    }
}
