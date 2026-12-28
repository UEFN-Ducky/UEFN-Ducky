//! The request/response broker between UI-driving tools and the windows
//! (`frontend/ui_web/ui_rpc.py`, `ui_rpc_stale.py`).
//!
//! A tool's request ([`submit`]) is pushed to the windows as a `ui_rpc_request` event; a
//! window does the work (navigate, list targets, a spotlight, a question card) and answers
//! through `ui_rpc_respond` ([`respond`]), which wakes the caller's [`wait`]. Requests that
//! show something go to the window the person last used ([`mark_active`], [`ack`]); when
//! it does not take one in time every window gets it and the first to [`claim`] runs it.
//! A desktop spotlight ([`window_show`]) is drawn by the launcher, not a window: its request
//! waits here the same way and the launcher's `__spotlight_closed` answers it.
//!
//! An `ask_user` question is never swept and survives a restart: the open ones are kept in
//! ducky.db's `meta` row `ui_rpc:questions`, as Python keeps them, until a real answer, a
//! stop ([`drop_for_conv`]) or the chat moving past them (deleted, or a newer user turn).
//!
//! ponytail: Python also tells a chat's agent host when its question opens or closes
//! (`_tell_host`); add it with the agent host in Rust. The windows' calls and the
//! `/__panel_rpc` endpoint must move together: the broker lives in one process.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex as StdMutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use tokio::sync::{watch, Mutex};

use crate::api::settings::failed;
use crate::api::Api;
use crate::store::pyjson::{dumps, pystr, truthy};
use crate::store::{kv, Store};

/// Ordinary requests expire when their caller vanishes; questions are never swept.
pub const MAX_TTL: Duration = Duration::from_secs(15 * 60);
/// Methods that show something on screen: only the active window answers them.
pub const WINDOW_METHODS: [&str; 5] = ["show", "walkthrough_run", "tour_workflow", "navigate", "list_targets"];
pub const FREE_TEXT_NOTE: &str = crate::agent::turn::questions::FREE_TEXT_NOTE;
const QUESTIONS_KEY: &str = "ui_rpc:questions";
const DELETED_CHAT: &str = "deleted_chat:";
/// How long after its last leg a caller still counts as waiting (the gap between legs).
const CALLER_GAP: Duration = Duration::from_secs(5);
/// The launcher's answer to a desktop spotlight: `[request_id, result]`.
pub const SPOTLIGHT_CLOSED: &str = "__spotlight_closed";

/// Counts a caller inside [`wait`]; leaving (or being dropped) stamps the slot.
struct Waiting(Arc<Slot>);

impl Drop for Waiting {
    fn drop(&mut self) {
        self.0.touch();
        self.0.waiters.fetch_sub(1, Ordering::SeqCst);
    }
}

pub struct Slot {
    pub conv_id: String,
    pub method: String,
    pub params: Map<String, Value>,
    pub asked_at: f64,
    created: StdMutex<Instant>,
    /// Calls inside [`wait`] right now: a question with none has lost its ask call.
    waiters: AtomicUsize,
    result: StdMutex<Option<Value>>,
    done: watch::Sender<bool>,
    acked: watch::Sender<bool>,
}

impl Slot {
    fn new(conv_id: String, method: &str, params: Map<String, Value>, asked_at: f64) -> Arc<Slot> {
        Arc::new(Slot {
            conv_id,
            method: method.into(),
            params,
            asked_at,
            created: StdMutex::new(Instant::now()),
            waiters: AtomicUsize::new(0),
            result: StdMutex::new(None),
            done: watch::channel(false).0,
            acked: watch::channel(false).0,
        })
    }

    fn is_done(&self) -> bool {
        *self.done.borrow()
    }

    fn is_acked(&self) -> bool {
        *self.acked.borrow()
    }

    fn open_question(&self) -> bool {
        self.method == "ask_user" && !self.is_done()
    }

    fn finish(&self, result: Value) {
        *self.result.lock().unwrap_or_else(PoisonError::into_inner) = Some(result);
        self.done.send_replace(true);
    }

    fn touch(&self) {
        *self.created.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
    }

    fn age(&self) -> Duration {
        self.created.lock().unwrap_or_else(PoisonError::into_inner).elapsed()
    }

    /// Its caller is in [`wait`], or left it a moment ago (between two legs).
    fn has_caller(&self) -> bool {
        self.waiters.load(Ordering::SeqCst) > 0 || self.age() < CALLER_GAP
    }

    /// Wait up to `timeout` for the answer: whether it came.
    async fn wait_done(&self, timeout: Duration) -> bool {
        let mut done = self.done.subscribe();
        tokio::time::timeout(timeout, done.wait_for(|d| *d)).await.is_ok() || self.is_done()
    }
}

#[derive(Default)]
struct Broker {
    /// Request id -> its slot, oldest first (Python's dict order).
    pending: Vec<(String, Arc<Slot>)>,
    active: String,
    restored: bool,
}

impl Broker {
    fn get(&self, rid: &str) -> Option<Arc<Slot>> {
        self.pending.iter().find(|(id, _)| id == rid).map(|(_, slot)| Arc::clone(slot))
    }

    fn pop(&mut self, rid: &str) -> Option<Arc<Slot>> {
        let at = self.pending.iter().position(|(id, _)| id == rid)?;
        Some(self.pending.remove(at).1)
    }

    fn finish(&mut self, rid: &str, result: Value) {
        if let Some(slot) = self.pop(rid) {
            slot.finish(result);
        }
    }

    fn open_questions<'a>(&'a self, conv_id: &'a str) -> impl Iterator<Item = &'a Arc<Slot>> + 'a {
        self.pending.iter().map(|(_, slot)| slot).filter(move |slot| slot.conv_id == conv_id && slot.open_question())
    }
}

static BROKER: LazyLock<Mutex<Broker>> = LazyLock::new(Default::default);

fn now_s() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn as_object(value: &Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

/// A dict key as `json.dumps` writes it (`None` -> `"null"`, `1` -> `"1"`).
/// ponytail: Python keys an answer by the question's id as it is; ids are strings in
/// practice, so a number id matches its text here.
fn json_key(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

// ------------------------------------------------------------------ kept questions

async fn store(api: &Api) -> Result<&Store, String> {
    api.repos.store().await.map_err(failed)
}

/// The open questions, as saved: `{rid: {...params, _asked_at}}`.
async fn save_questions(api: &Api, broker: &Broker, exclude: &str) -> Result<(), String> {
    let mut saved = Map::new();
    for (rid, slot) in &broker.pending {
        if rid != exclude && slot.open_question() {
            let mut row = slot.params.clone();
            row.insert("_asked_at".into(), json!(slot.asked_at));
            saved.insert(rid.clone(), row.into());
        }
    }
    kv::meta_set(store(api).await?, QUESTIONS_KEY.into(), dumps(&Value::Object(saved))).await.map_err(failed)
}

/// Load the unanswered questions once per process.
async fn restore(api: &Api, broker: &mut Broker) -> Result<(), String> {
    if broker.restored {
        return Ok(());
    }
    let text = kv::meta_get(store(api).await?, QUESTIONS_KEY.into()).await.map_err(failed)?;
    let saved: Value = serde_json::from_str(text.as_deref().unwrap_or("{}")).map_err(|e| e.to_string())?;
    broker.pending.clear();
    for (rid, params) in as_object(&saved) {
        let mut params = as_object(&params);
        // Entries saved before asked_at was kept count as asked at 0.
        let asked_at = params.shift_remove("_asked_at").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let conv_id = params.get("conv_id").filter(|v| truthy(v)).map(pystr).unwrap_or_default();
        broker.pending.push((rid, Slot::new(conv_id, "ask_user", params, asked_at)));
    }
    broker.restored = true;
    if !drop_stale(api, broker, "").await.is_empty() {
        save_questions(api, broker, "").await?;
    }
    Ok(())
}

/// `ui_rpc_stale.is_stale`: the chat is gone, or has a user turn newer than the question.
/// Any failure keeps the question.
async fn is_stale(api: &Api, conv_id: &str, asked_at: f64) -> bool {
    if conv_id.is_empty() {
        return false;
    }
    let Ok(store) = store(api).await else { return false };
    let conv = conv_id.to_string();
    let read = store
        .readers
        .read(move |conn| {
            let deleted = conn.prepare("SELECT 1 FROM workspace_state WHERE key=?1")?.exists([format!("{DELETED_CHAT}{conv}")])?;
            let newest: Option<f64> = conn.query_row("SELECT max(ts) FROM messages WHERE conv_id=?1 AND role='user'", [&conv], |r| r.get(0))?;
            Ok((deleted, newest.unwrap_or(0.0)))
        })
        .await;
    match read {
        Ok((true, _)) => true,
        // Panel rows may carry Date.now() milliseconds.
        Ok((false, ts)) => (if ts > 1e11 { ts / 1000.0 } else { ts }) > asked_at,
        Err(_) => false,
    }
}

/// End the stale questions, of one chat (`conv_id`) or of all (`""`).
async fn drop_stale(api: &Api, broker: &mut Broker, conv_id: &str) -> Vec<String> {
    let mut gone = Vec::new();
    for (rid, slot) in &broker.pending {
        if slot.open_question() && (conv_id.is_empty() || slot.conv_id == conv_id) && is_stale(api, &slot.conv_id, slot.asked_at).await {
            gone.push(rid.clone());
        }
    }
    for rid in &gone {
        broker.finish(rid, json!({"ok": false, "stale": true, "error": "The chat moved past this question."}));
    }
    gone
}

// ------------------------------------------------------------------ the broker

/// A window says the person is using it (or, closing, that it is gone).
pub async fn mark_active(client_id: &str, active: bool) {
    let cid = client_id.trim();
    let mut broker = BROKER.lock().await;
    if active && !cid.is_empty() {
        broker.active = cid.into();
    } else if !active && !cid.is_empty() && broker.active == cid {
        broker.active.clear();
    }
}

/// The window that should answer `method` (`""` = any).
pub async fn window_for(method: &str) -> String {
    let broker = BROKER.lock().await;
    if WINDOW_METHODS.contains(&method) { broker.active.clone() } else { String::new() }
}

/// A window took the request (it answers when done).
pub async fn ack(request_id: &str) -> bool {
    let Some(slot) = BROKER.lock().await.get(request_id) else { return false };
    slot.acked.send_replace(true);
    true
}

/// The first window to claim a request sent to every window runs it.
pub async fn claim(request_id: &str) -> bool {
    let broker = BROKER.lock().await;
    let Some(slot) = broker.get(request_id) else { return false };
    if slot.is_acked() || slot.is_done() {
        return false;
    }
    slot.acked.send_replace(true);
    true
}

/// Whether a window took the request (or already answered) within `timeout`.
pub async fn wait_ack(request_id: &str, timeout: Duration) -> bool {
    let Some(slot) = BROKER.lock().await.get(request_id) else { return true };
    let (mut acked, mut done) = (slot.acked.subscribe(), slot.done.subscribe());
    let either = async {
        tokio::select! {
            _ = acked.wait_for(|a| *a) => {}
            _ = done.wait_for(|d| *d) => {}
        }
    };
    let _ = tokio::time::timeout(timeout, either).await;
    slot.is_acked() || slot.is_done()
}

/// Register a request: `(request_id, the ui_rpc_request event to push)`.
pub async fn submit(api: &Api, method: &str, params: &Map<String, Value>) -> Result<(String, Value), String> {
    let request_id = crate::api::uuid4().replace('-', "");
    let conv_id = params.get("conv_id").filter(|v| truthy(v)).map(pystr).unwrap_or_default().trim().to_string();
    let mut broker = BROKER.lock().await;
    restore(api, &mut broker).await?;
    broker.pending.retain(|(_, slot)| slot.method == "ask_user" || slot.age() <= MAX_TTL);
    broker.pending.push((request_id.clone(), Slot::new(conv_id, method, params.clone(), now_s())));
    if method == "ask_user" {
        save_questions(api, &broker, "").await?;
        drop(broker);
        alert_question(api, params).await;
    }
    let event = json!({"type": "ui_rpc_request", "request_id": request_id, "method": method, "params": params});
    Ok((request_id, event))
}

/// `_alert_question`: an agent asks the person something, so a desktop alert says so. A
/// team member's question opens its lead's chat, where the person works with the team.
async fn alert_question(api: &Api, params: &Map<String, Value>) {
    let text = |key: &str| params.get(key).filter(|v| truthy(v)).map(pystr).unwrap_or_default().trim().to_string();
    let conv_id = Some(text("lead_conv_id")).filter(|c| !c.is_empty()).unwrap_or_else(|| text("conv_id"));
    let chat_title = if conv_id.is_empty() { String::new() } else { crate::agent::turn::agents::chat_meta(api, &conv_id).await.0 };
    crate::notify::alert(api, question_alert(params, &conv_id, &chat_title));
}

fn question_alert(params: &Map<String, Value>, conv_id: &str, chat_title: &str) -> crate::notify::Alert {
    let title = [chat_title, params.get("title").and_then(Value::as_str).unwrap_or_default()]
        .into_iter()
        .map(str::trim)
        .find(|t| !t.is_empty())
        .unwrap_or("UEFN Ducky")
        .to_string();
    let first = params.get("questions").and_then(Value::as_array).and_then(|q| q.first()).cloned().unwrap_or_default();
    let asker = if truthy(params.get("lead_conv_id").unwrap_or(&Value::Null)) { params.get("author").and_then(|a| a["name"].as_str()).unwrap_or_default().trim() } else { "" };
    let status = if asker.is_empty() { "Needs your answer.".to_string() } else { format!("{asker} needs your answer.") };
    let found = !chat_title.is_empty();
    crate::notify::Alert {
        title,
        status,
        level: "ask".into(),
        kind: if found { "chat".into() } else { String::new() },
        target_id: if found { conv_id.to_string() } else { String::new() },
        detail: first["prompt"].as_str().unwrap_or_default().to_string(),
    }
}

/// Up to `timeout` for the answer: the answer, `{"error"}` for an unknown id, or `None`
/// while it is still open (the caller asks again).
pub async fn wait(request_id: &str, timeout: Duration) -> Option<Value> {
    let Some(slot) = BROKER.lock().await.get(request_id) else { return Some(json!({"error": "unknown request_id"})) };
    slot.touch(); // keep-alive: the sweep drops idle requests, not polled ones
    slot.waiters.fetch_add(1, Ordering::SeqCst);
    let waiting = Waiting(Arc::clone(&slot));
    let answered = slot.wait_done(timeout).await;
    drop(waiting);
    if !answered {
        return None;
    }
    BROKER.lock().await.pop(request_id);
    let result = slot.result.lock().unwrap_or_else(PoisonError::into_inner).clone();
    Some(result.unwrap_or_else(|| json!({})))
}

/// The person typed a reply in the composer: it answers every question still open.
fn with_free_text(questions: &[Value], payload: &Map<String, Value>, text: &str) -> Map<String, Value> {
    let mut answers = payload.get("answers").map(as_object).unwrap_or_default();
    let reply = json!({"selected": [], "text": text, "free_text": true});
    let default = [json!({"id": "reply"})];
    for question in if questions.is_empty() { &default[..] } else { questions } {
        let qid = json_key(&question["id"]);
        if answers.get(&qid).is_some_and(|a| a.is_object() && !truthy(&a["skipped"])) {
            continue;
        }
        let takes_text = question.get("allow_free_text").is_none_or(truthy) || !truthy(&question["options"]);
        let mut answer = reply.clone();
        if !takes_text {
            answer["selected"] = json!(["other"]);
        }
        answers.insert(qid, answer);
    }
    let mut out = payload.clone();
    out.insert("ok".into(), true.into());
    out.insert("answers".into(), answers.into());
    out.insert("free_text".into(), text.into());
    out.insert("note".into(), FREE_TEXT_NOTE.into());
    out
}

/// A real answer to every required question.
fn answers_all(slot: &Slot, payload: &Map<String, Value>) -> bool {
    let Some(Value::Object(answers)) = payload.get("answers") else { return false };
    // Window shutdowns, transport errors and empty responses are not answers.
    if !payload.get("ok").is_some_and(truthy) || answers.is_empty() {
        return false;
    }
    for question in questions(slot) {
        let Some(Value::Object(answer)) = answers.get(&json_key(&question["id"])) else { return false };
        let given = answer.get("selected").is_some_and(truthy) || !answer.get("text").filter(|t| truthy(t)).map(pystr).unwrap_or_default().trim().is_empty();
        if question.get("required").is_none_or(truthy) && (answer.get("skipped").is_some_and(truthy) || !given) {
            return false;
        }
    }
    true
}

fn questions(slot: &Slot) -> Vec<Value> {
    slot.params.get("questions").filter(|q| truthy(q)).and_then(Value::as_array).cloned().unwrap_or_default()
}

/// A window's answer; `false` for an unknown, expired or already answered id (the first
/// answer wins), or a question that is not really answered.
pub async fn respond(api: &Api, request_id: &str, payload: &Value, free_text: &str) -> Result<bool, String> {
    let mut broker = BROKER.lock().await;
    restore(api, &mut broker).await?;
    let Some(slot) = broker.get(request_id) else { return Ok(false) };
    if slot.is_done() {
        return Ok(false);
    }
    let mut payload = as_object(payload);
    if slot.method == "ask_user" {
        let typed = if free_text.is_empty() { payload.get("free_text").filter(|t| truthy(t)).map(pystr).unwrap_or_default() } else { free_text.into() };
        let typed = typed.trim();
        if !typed.is_empty() {
            payload = with_free_text(&questions(&slot), &payload, typed);
        }
        // Cancel ends the question too: its card is gone, so waiting on would hang the turn.
        let cancelled = typed.is_empty() && payload.get("cancelled").is_some_and(truthy);
        if cancelled {
            payload.insert("ok".into(), false.into());
            payload.insert("error".into(), "The person cancelled this question and won't answer it.".into());
        } else if !answers_all(&slot, &payload) {
            return Ok(false);
        }
        // Saved before the caller wakes: a failed save never grants approval.
        save_questions(api, &broker, request_id).await?;
    }
    slot.finish(payload.into());
    Ok(true)
}

/// Nobody answered a question within the time its asker had: it ends with `why`, which is a
/// no. False: the person answered (or stopped the chat) first, and that counts.
pub async fn expire(api: &Api, request_id: &str, why: &str) -> bool {
    let broker = BROKER.lock().await;
    let Some(slot) = broker.get(request_id).filter(|slot| slot.open_question()) else { return false };
    slot.finish(json!({"ok": false, "expired": true, "error": why}));
    if let Err(err) = save_questions(api, &broker, "").await {
        tracing::warn!("an expired question stays in the saved list until the next one: {err}");
    }
    true
}

/// Drop an ordinary request; an unanswered question outlives its caller.
pub async fn cancel(request_id: &str) {
    let mut broker = BROKER.lock().await;
    if broker.get(request_id).is_some_and(|slot| slot.open_question()) {
        return;
    }
    broker.pop(request_id);
}

/// The person stopped this chat: its open questions end (callers wake `stopped`).
pub async fn drop_for_conv(api: &Api, conv_id: &str) -> Result<Vec<String>, String> {
    let mut broker = BROKER.lock().await;
    restore(api, &mut broker).await?;
    let rids: Vec<String> = broker.pending.iter().filter(|(_, s)| s.conv_id == conv_id && s.open_question()).map(|(rid, _)| rid.clone()).collect();
    for rid in &rids {
        broker.finish(rid, json!({"ok": false, "stopped": true, "error": "Stopped by the person."}));
    }
    if !rids.is_empty() {
        save_questions(api, &broker, "").await?;
    }
    Ok(rids)
}

/// Until every question in this chat has a real answer. The caller races it with its
/// own stop.
pub async fn wait_for_answers(api: &Api, conv_id: &str) -> Result<(), String> {
    loop {
        let first = {
            let mut broker = BROKER.lock().await;
            restore(api, &mut broker).await?;
            let first = broker.open_questions(conv_id).next().cloned();
            first
        };
        let Some(slot) = first else { return Ok(()) };
        slot.wait_done(Duration::from_millis(200)).await;
    }
}

/// An unanswered request (a question, a Show me) is bound to this chat.
pub async fn has_pending_for_conv(api: &Api, conv_id: &str) -> Result<bool, String> {
    let cid = conv_id.trim();
    if cid.is_empty() {
        return Ok(false);
    }
    let mut broker = BROKER.lock().await;
    restore(api, &mut broker).await?;
    Ok(broker.pending.iter().any(|(_, slot)| slot.conv_id == cid && !slot.is_done()))
}

/// The chat's oldest unanswered question: `{request_id, text, since}` (wall time).
pub async fn pending_question(api: &Api, conv_id: &str) -> Result<Option<Value>, String> {
    let cid = conv_id.trim();
    if cid.is_empty() {
        return Ok(None);
    }
    let mut broker = BROKER.lock().await;
    restore(api, &mut broker).await?;
    let mut oldest: Option<(&String, &Arc<Slot>)> = None;
    for (rid, slot) in &broker.pending {
        if slot.conv_id == cid && slot.open_question() && oldest.is_none_or(|(_, o)| slot.asked_at < o.asked_at) {
            oldest = Some((rid, slot));
        }
    }
    Ok(oldest.map(|(rid, slot)| {
        let first = questions(slot).first().cloned().filter(truthy).unwrap_or_else(|| json!({}));
        let text = [&first["prompt"], slot.params.get("title").unwrap_or(&Value::Null)].into_iter().find(|v| truthy(v)).map(pystr).unwrap_or_default();
        json!({"request_id": rid, "text": text, "since": slot.asked_at})
    }))
}

/// One bounded wait: whether this chat still needs an answer after it.
pub async fn question_gate(api: &Api, conv_id: &str, timeout: Duration) -> Result<bool, String> {
    let first = {
        let mut broker = BROKER.lock().await;
        restore(api, &mut broker).await?;
        // A newer user turn moved the chat past its question: nothing to wait for.
        if !drop_stale(api, &mut broker, conv_id).await.is_empty() {
            save_questions(api, &broker, "").await?;
        }
        let first = broker.open_questions(conv_id).next().cloned();
        first
    };
    if let Some(slot) = first {
        slot.wait_done(timeout).await;
    }
    Ok(BROKER.lock().await.open_questions(conv_id).next().is_some())
}

/// This chat's open question: `(asked_at, its ask call is still waiting)`.
pub async fn open_question(conv_id: &str) -> Option<(f64, bool)> {
    let broker = BROKER.lock().await;
    let mut open = broker.open_questions(conv_id);
    let first = open.next()?;
    let live = first.has_caller() || open.any(|slot| slot.has_caller());
    Some((first.asked_at, live))
}

/// Every open question as `(request_id, params)`, oldest first (a lead's answer reads them).
pub async fn open_question_list(api: &Api) -> Result<Vec<(String, Map<String, Value>)>, String> {
    let mut broker = BROKER.lock().await;
    restore(api, &mut broker).await?;
    Ok(broker.pending.iter().filter(|(_, slot)| slot.open_question()).map(|(rid, slot)| (rid.clone(), slot.params.clone())).collect())
}

/// The unanswered questions, for a window that reconnects or reloads.
pub async fn pending_questions(api: &Api) -> Result<Value, String> {
    let mut broker = BROKER.lock().await;
    restore(api, &mut broker).await?;
    if !drop_stale(api, &mut broker, "").await.is_empty() {
        save_questions(api, &broker, "").await?;
    }
    let open = broker.pending.iter().filter(|(_, slot)| slot.open_question());
    Ok(open.map(|(rid, slot)| json!({"type": "ui_rpc_request", "request_id": rid, "method": slot.method, "params": slot.params})).collect())
}

/// Register a `window_show` and hand it to the launcher; an answer it can give at once (no
/// launcher, not Windows) is in the slot already.
async fn open_window_show(api: &Api, params: &Map<String, Value>) -> Result<String, String> {
    let (request_id, _event) = submit(api, "window_show", params).await?;
    if let Some(answer) = crate::tools_window::spotlight::begin(&request_id, params) {
        respond(api, &request_id, &answer, "").await?;
    }
    Ok(request_id)
}

/// `/__panel_rpc`'s `window_show` (`panel_httpd`): the launcher draws the spotlight, and this
/// leg answers `{result}`, or `{pending, request_id}` for the caller to ask again with
/// `GET ?id=`.
pub async fn window_show(api: &Api, params: &Map<String, Value>, leg: Duration) -> Value {
    let request_id = match open_window_show(api, params).await {
        Ok(request_id) => request_id,
        Err(error) => return json!({"result": {"error": error}}),
    };
    match wait(&request_id, leg).await {
        Some(result) => json!({"result": result}),
        None => json!({"pending": true, "request_id": request_id}),
    }
}

/// `window_show` for a caller in this process: the launcher's answer within `budget`, else
/// `{"error": "timeout"}` as `panel_rpc` gives it.
pub async fn window_show_until(api: &Api, params: &Map<String, Value>, budget: Duration) -> Value {
    let request_id = match open_window_show(api, params).await {
        Ok(request_id) => request_id,
        Err(error) => return json!({"error": error}),
    };
    match wait(&request_id, budget).await {
        Some(result) => result,
        None => {
            cancel(&request_id).await;
            json!({"error": "timeout", "timed_out": true})
        }
    }
}

/// The launcher's call `name` with `args`: true when it was its spotlight answer, which then
/// went to the request waiting on it (an id nobody waits on any more is dropped).
pub async fn spotlight_answer(api: &Api, name: &str, args: &Value) -> bool {
    if name != SPOTLIGHT_CLOSED {
        return false;
    }
    let request_id = args.get(0).map(pystr).unwrap_or_default();
    let result = args.get(1).cloned().unwrap_or_else(|| json!({}));
    let _ = respond(api, request_id.trim(), &result, "").await;
    true
}

/// Tests: forget every request and read the kept questions again on the next call.
pub async fn reset() {
    *BROKER.lock().await = Broker::default();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_question_alerts_with_its_chat_and_first_prompt() {
        let params = as_object(&json!({"conv_id": "c1", "questions": [{"id": "go", "prompt": "Ship it?"}]}));
        let alert = question_alert(&params, "c1", "Smash island");
        assert_eq!((alert.title.as_str(), alert.status.as_str(), alert.level.as_str()), ("Smash island", "Needs your answer.", "ask"));
        assert_eq!((alert.kind.as_str(), alert.target_id.as_str(), alert.detail.as_str()), ("chat", "c1", "Ship it?"));
        // A team member asks through its lead's chat, by name.
        let member = as_object(&json!({"conv_id": "m1", "lead_conv_id": "lead", "author": {"name": "Verse ducky"}, "questions": []}));
        assert_eq!(question_alert(&member, "lead", "Team").status, "Verse ducky needs your answer.");
        // A chat that is gone opens nothing.
        let gone = question_alert(&params, "c1", "");
        assert_eq!((gone.title.as_str(), gone.kind.as_str(), gone.target_id.as_str()), ("UEFN Ducky", "", ""));
    }

    fn slot(questions: Value) -> Arc<Slot> {
        Slot::new("c".into(), "ask_user", as_object(&json!({"questions": questions})), 0.0)
    }

    #[test]
    fn a_question_needs_a_real_answer() {
        let one = slot(json!([{"id": "a"}, {"id": "b", "required": false}]));
        let answered = |payload: Value| answers_all(&one, &as_object(&payload));
        assert!(answered(json!({"ok": true, "answers": {"a": {"selected": ["x"]}, "b": {"skipped": true}}})));
        assert!(answered(json!({"ok": true, "answers": {"a": {"text": " hi "}, "b": {}}})));
        assert!(!answered(json!({"ok": true, "answers": {"a": {"text": "  "}, "b": {}}})));
        assert!(!answered(json!({"ok": true, "answers": {"a": {"selected": ["x"], "skipped": true}, "b": {}}})));
        assert!(!answered(json!({"ok": false, "answers": {"a": {"selected": ["x"]}, "b": {}}})));
        assert!(!answered(json!({"ok": true, "answers": {"a": {"selected": ["x"]}}})));
        assert!(!answered(json!({"ok": true, "answers": {}})));
    }

    #[tokio::test]
    async fn cancel_ends_the_question_so_its_turn_moves_on() {
        let dir = std::env::temp_dir().join(format!("ducky-ask-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let api = crate::api::Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), std::collections::HashMap::new());
        let params = as_object(&json!({"conv_id": "cancel-me", "questions": [{"id": "a", "prompt": "Pick?"}]}));
        let (rid, _) = submit(&api, "ask_user", &params).await.unwrap();
        let skipped = json!({"ok": true, "answers": {"a": {"selected": [], "text": "", "skipped": true}}, "skipped_all": true});
        assert!(!respond(&api, &rid, &skipped, "").await.unwrap(), "skipping is not an answer");
        let cancelled = json!({"ok": true, "answers": {"a": {"selected": [], "text": "", "skipped": true}}, "skipped_all": true, "cancelled": true});
        assert!(respond(&api, &rid, &cancelled, "").await.unwrap());
        let out = wait(&rid, Duration::from_secs(1)).await.unwrap();
        assert_eq!((out["ok"].clone(), out["cancelled"].clone()), (json!(false), json!(true)));
        assert!(pending_question(&api, "cancel-me").await.unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_expired_question_is_a_no_and_an_answer_before_it_counts() {
        let (api, dir) = test_api();
        let params = as_object(&json!({"conv_id": "late", "questions": [{"id": "a", "prompt": "Send?"}]}));
        let (rid, _) = submit(&api, "ask_user", &params).await.unwrap();
        assert!(expire(&api, &rid, "nobody answered").await);
        let yes = json!({"ok": true, "answers": {"a": {"selected": ["once"]}}});
        assert!(!respond(&api, &rid, &yes, "").await.unwrap(), "a click on the old card changes nothing");
        assert!(!expire(&api, &rid, "again").await);
        assert_eq!(wait(&rid, Duration::ZERO).await, Some(json!({"ok": false, "expired": true, "error": "nobody answered"})));
        assert!(pending_question(&api, "late").await.unwrap().is_none());
        let saved = kv::meta_get(store(&api).await.unwrap(), QUESTIONS_KEY.into()).await.unwrap().unwrap_or_default();
        assert!(!saved.contains(&rid), "it does not come back after a restart: {saved}");

        let (rid, _) = submit(&api, "ask_user", &params).await.unwrap();
        assert!(respond(&api, &rid, &yes, "").await.unwrap());
        assert!(!expire(&api, &rid, "nobody answered").await);
        assert_eq!(wait(&rid, Duration::ZERO).await, Some(yes));
        assert!(!expire(&api, "unknown", "x").await);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn test_api() -> (Arc<crate::api::Api>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("ducky-spot-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        (crate::api::Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), std::collections::HashMap::new()), dir)
    }

    fn sent() -> Vec<Value> {
        crate::tools_window::spotlight::launcher::SENT.with(|s| s.borrow_mut().drain(..).collect())
    }

    #[tokio::test]
    async fn a_spotlight_goes_to_the_launcher_and_its_answer_ends_the_wait() {
        let (api, dir) = test_api();
        let _ = sent();
        let params = as_object(&json!({"hwnd": 5, "window": "Notepad", "steps": [{"hwnd": 5}], "wait": true}));
        let leg = window_show(&api, &params, Duration::from_millis(20)).await;
        if cfg!(windows) {
            // Nobody answered within the leg: the caller asks again with this id.
            assert_eq!(leg["pending"], true);
            let rid = leg["request_id"].as_str().unwrap().to_string();
            let events = sent();
            assert_eq!(events.len(), 1);
            assert_eq!((events[0]["id"].as_str(), events[0]["window"].as_str()), (Some(rid.as_str()), Some("Notepad")));
            assert!(!spotlight_answer(&api, "__dialog_result", &json!([rid, {}])).await, "another call is not the spotlight's");
            let closed = json!({"ok": true, "shown": true, "hwnd": 5, "window": "Notepad", "step": 1, "steps": 1, "reason": "done"});
            assert!(spotlight_answer(&api, SPOTLIGHT_CLOSED, &json!([rid, closed])).await);
            assert_eq!(wait(&rid, Duration::from_secs(1)).await, Some(closed));
            // A late second answer finds nobody and changes nothing.
            assert!(spotlight_answer(&api, SPOTLIGHT_CLOSED, &json!([rid, {"shown": false}])).await);
        } else {
            assert_eq!(leg, json!({"result": {"ok": false, "error": crate::tools_window::spotlight::WINDOWS_ONLY}}));
            assert!(sent().is_empty(), "no launcher event where nothing draws it");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_spotlight_nobody_answers_times_out_as_panel_rpc_does() {
        let (api, dir) = test_api();
        let params = as_object(&json!({"steps": [{"hwnd": 5}]}));
        let out = window_show_until(&api, &params, Duration::from_millis(20)).await;
        if cfg!(windows) {
            assert_eq!(out, json!({"error": "timeout", "timed_out": true}));
        } else {
            assert_eq!(out["error"], crate::tools_window::spotlight::WINDOWS_ONLY);
        }
        let _ = sent();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn typed_words_answer_every_open_question() {
        let questions = [json!({"id": "a", "options": [1]}), json!({"id": "b", "options": [1], "allow_free_text": false}), json!({"id": "c"})];
        let payload = as_object(&json!({"answers": {"c": {"selected": ["k"]}}}));
        let out = with_free_text(&questions, &payload, "words");
        assert_eq!(out["answers"]["a"], json!({"selected": [], "text": "words", "free_text": true}));
        assert_eq!(out["answers"]["b"], json!({"selected": ["other"], "text": "words", "free_text": true}));
        assert_eq!(out["answers"]["c"], json!({"selected": ["k"]}));
        assert_eq!(out["note"], FREE_TEXT_NOTE);
        assert_eq!(with_free_text(&[], &Map::new(), "w")["answers"]["reply"]["text"], "w");
    }
}
