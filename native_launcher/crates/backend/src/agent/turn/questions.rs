//! A turn's ask_user questions (`frontend/ui_web/ui_rpc.py`, `ui_rpc_stale.py`).
//!
//! An unanswered question is saved in `meta` (`ui_rpc:questions`, the same document Python
//! writes) as soon as it is asked, so it survives a window reload and a backend restart;
//! it ends only with a real answer, the person's Stop, or its chat moving past it.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::OptionalExtension;
use serde_json::{json, Map, Value};
use tokio::sync::{watch, Mutex};

use super::run::Cancel;
use crate::store::pyjson::{dumps, float, pystr, truthy};
use crate::store::{kv, Result, Store};

pub const KEY: &str = "ui_rpc:questions";
pub const FREE_TEXT_NOTE: &str = "The person replied in their own words instead of picking an option. \
Those words are their answer: if they asked something or changed the subject, answer that and end your turn; \
do not ask the same question again.";
const STOPPED: &str = "Stopped by the person.";
const STALE: &str = "The chat moved past this question.";

struct Slot {
    rid: String,
    conv_id: String,
    params: Map<String, Value>,
    asked_at: f64,
    answer: watch::Sender<Option<Value>>,
}

#[derive(Default)]
struct Book {
    restored: Option<PathBuf>,
    /// Open questions, oldest asked first in the order they were added.
    open: Vec<Slot>,
}

// ponytail: one lock for every chat's questions; asks are rare and each holds it for one save.
static BOOK: LazyLock<Mutex<Book>> = LazyLock::new(Mutex::default);

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

fn slot(rid: String, params: Map<String, Value>, asked_at: f64) -> Slot {
    let conv_id = params.get("conv_id").filter(|v| truthy(v)).map(pystr).unwrap_or_default().trim().to_string();
    Slot { rid, conv_id, params, asked_at, answer: watch::channel(None).0 }
}

impl Book {
    /// Load the saved questions once per database, dropping the stale ones.
    async fn restore(&mut self, store: &Store, dir: &Path) -> Result<()> {
        if self.restored.as_deref() == Some(dir) {
            return Ok(());
        }
        let saved = kv::meta_get(store, KEY.into()).await?.and_then(|s| serde_json::from_str::<Map<String, Value>>(&s).ok()).unwrap_or_default();
        self.open.clear();
        for (rid, params) in saved {
            let mut params = params.as_object().cloned().unwrap_or_default();
            // ponytail: entries saved before asked_at was kept count as asked at 0 (any later turn drops them)
            let asked_at = params.remove("_asked_at").as_ref().filter(|v| truthy(v)).and_then(float).unwrap_or(0.0);
            self.open.push(slot(rid, params, asked_at));
        }
        self.restored = Some(dir.to_path_buf());
        if self.drop_stale(store).await {
            self.save(store, "").await?;
        }
        Ok(())
    }

    async fn drop_stale(&mut self, store: &Store) -> bool {
        let asked: Vec<(String, String, f64)> = self.open.iter().map(|s| (s.rid.clone(), s.conv_id.clone(), s.asked_at)).collect();
        let gone = store.readers.read(move |conn| Ok(asked.into_iter().filter(|(_, conv, at)| is_stale(conn, conv, *at)).map(|(rid, ..)| rid).collect::<Vec<_>>())).await.unwrap_or_default();
        for rid in &gone {
            self.finish(rid, json!({"ok": false, "stale": true, "error": STALE}));
        }
        !gone.is_empty()
    }

    fn finish(&mut self, rid: &str, result: Value) {
        if let Some(at) = self.open.iter().position(|s| s.rid == rid) {
            let _ = self.open.remove(at).answer.send(Some(result));
        }
    }

    async fn save(&self, store: &Store, exclude: &str) -> Result<()> {
        let mut saved = Map::new();
        for s in self.open.iter().filter(|s| s.rid != exclude) {
            let mut params = s.params.clone();
            params.insert("_asked_at".into(), json!(s.asked_at));
            saved.insert(s.rid.clone(), Value::Object(params));
        }
        kv::meta_set(store, KEY.into(), dumps(&Value::Object(saved))).await
    }

    fn of(&self, conv_id: &str) -> impl Iterator<Item = &Slot> {
        let conv_id = conv_id.trim().to_string();
        self.open.iter().filter(move |s| !conv_id.is_empty() && s.conv_id == conv_id)
    }
}

/// The chat was deleted, or has a user turn newer than the question. A failed read keeps it.
fn is_stale(conn: &rusqlite::Connection, conv_id: &str, asked_at: f64) -> bool {
    if conv_id.is_empty() {
        return false;
    }
    let read = || -> rusqlite::Result<bool> {
        if conn.prepare("SELECT 1 FROM workspace_state WHERE key=?1")?.exists([format!("deleted_chat:{conv_id}")])? {
            return Ok(true);
        }
        let newest: Option<f64> = conn.query_row("SELECT max(ts) FROM messages WHERE conv_id=?1 AND role='user'", [conv_id], |r| r.get(0)).optional()?.flatten();
        let newest = newest.unwrap_or(0.0);
        // Panel rows may carry Date.now() milliseconds.
        Ok((if newest > 1e11 { newest / 1000.0 } else { newest }) > asked_at)
    };
    read().unwrap_or(false)
}

/// A question asked: `(request_id, the ui_rpc_request push event, its answer)`.
pub async fn ask(store: &Store, dir: &Path, params: Map<String, Value>) -> Result<(String, Value, watch::Receiver<Option<Value>>)> {
    let rid = crate::api::uuid4().replace('-', "");
    let mut book = BOOK.lock().await;
    book.restore(store, dir).await?;
    let asked = slot(rid.clone(), params.clone(), now());
    let answer = asked.answer.subscribe();
    book.open.push(asked);
    if let Err(e) = book.save(store, "").await {
        book.open.pop();
        return Err(e);
    }
    let event = json!({"type": "ui_rpc_request", "request_id": rid, "method": "ask_user", "params": params});
    Ok((rid, event, answer))
}

/// Load the saved questions again on next use, as a freshly started backend does.
pub async fn forget() {
    let mut book = BOOK.lock().await;
    book.restored = None;
    book.open.clear();
}

/// An open question's answer, for a caller that only has its id (asked before a restart).
pub async fn answer_of(store: &Store, dir: &Path, rid: &str) -> Result<Option<watch::Receiver<Option<Value>>>> {
    let mut book = BOOK.lock().await;
    book.restore(store, dir).await?;
    Ok(book.open.iter().find(|s| s.rid == rid).map(|s| s.answer.subscribe()))
}

/// Wait up to `timeout` for the answer; None while it is still open.
pub async fn wait(answer: &mut watch::Receiver<Option<Value>>, timeout: Duration) -> Option<Value> {
    tokio::time::timeout(timeout, answer.wait_for(Option::is_some)).await.ok()?.ok().and_then(|v| v.clone())
}

/// The person typed a reply in the composer: it answers every question still open.
fn with_free_text(questions: &[Value], payload: &Map<String, Value>, text: &str) -> Value {
    let mut answers = payload.get("answers").and_then(Value::as_object).cloned().unwrap_or_default();
    let reply = json!({"selected": [], "text": text, "free_text": true});
    let fallback = [json!({"id": "reply"})];
    for question in if questions.is_empty() { &fallback[..] } else { questions } {
        let qid = question.get("id").map(pystr).unwrap_or_else(|| "None".into());
        if answers.get(&qid).is_some_and(|a| a.is_object() && !a.get("skipped").is_some_and(truthy)) {
            continue;
        }
        let takes_text = question.get("allow_free_text").is_none_or(truthy) || !question.get("options").is_some_and(truthy);
        let mut answer = reply.clone();
        if !takes_text {
            answer["selected"] = json!(["other"]);
        }
        answers.insert(qid, answer);
    }
    let mut out = payload.clone();
    out.insert("ok".into(), json!(true));
    out.insert("answers".into(), Value::Object(answers));
    out.insert("free_text".into(), json!(text));
    out.insert("note".into(), json!(FREE_TEXT_NOTE));
    Value::Object(out)
}

/// A real answer: ok, and every question answered (a required one not skipped or empty).
fn is_answer(questions: &[Value], payload: &Value) -> bool {
    let Some(answers) = payload.get("answers").and_then(Value::as_object).filter(|a| !a.is_empty()) else { return false };
    if !payload.get("ok").is_some_and(truthy) {
        return false;
    }
    questions.iter().all(|q| {
        let Some(answer) = answers.get(&q.get("id").map(pystr).unwrap_or_else(|| "None".into())).filter(|a| a.is_object()) else { return false };
        let required = q.get("required").is_none_or(truthy);
        let filled = answer.get("selected").is_some_and(truthy) || answer.get("text").is_some_and(|t| truthy(t) && !pystr(t).trim().is_empty());
        !required || (!answer.get("skipped").is_some_and(truthy) && filled)
    })
}

/// The panel's answer (`free_text`: typed in the composer). False when it is not an answer
/// or the question already ended: the first real answer wins, and is saved before it wakes
/// the turn.
pub async fn respond(store: &Store, dir: &Path, rid: &str, payload: Value, free_text: &str) -> Result<bool> {
    let mut book = BOOK.lock().await;
    book.restore(store, dir).await?;
    let Some(asked) = book.open.iter().find(|s| s.rid == rid) else { return Ok(false) };
    let questions = asked.params.get("questions").and_then(Value::as_array).cloned().unwrap_or_default();
    let typed = if free_text.is_empty() { payload.get("free_text").filter(|v| truthy(v)).map(pystr).unwrap_or_default() } else { free_text.to_string() };
    let typed = typed.trim();
    let payload = match payload.as_object() {
        Some(p) if !typed.is_empty() => with_free_text(&questions, p, typed),
        None if !typed.is_empty() => with_free_text(&questions, &Map::new(), typed),
        _ => payload,
    };
    if !is_answer(&questions, &payload) {
        return Ok(false);
    }
    book.save(store, rid).await?;
    book.finish(rid, payload);
    Ok(true)
}

/// The person stopped the chat: its open questions end, their turns wake "stopped".
pub async fn drop_for_conv(store: &Store, dir: &Path, conv_id: &str) -> Result<Vec<String>> {
    let mut book = BOOK.lock().await;
    book.restore(store, dir).await?;
    let rids: Vec<String> = book.of(conv_id).map(|s| s.rid.clone()).collect();
    for rid in &rids {
        book.finish(rid, json!({"ok": false, "stopped": true, "error": STOPPED}));
    }
    if !rids.is_empty() {
        book.save(store, "").await?;
    }
    Ok(rids)
}

/// One question ends unanswered (its card could not be shown, or its asker stopped).
pub async fn drop_one(store: &Store, dir: &Path, rid: &str) -> Result<()> {
    let mut book = BOOK.lock().await;
    book.restore(store, dir).await?;
    if book.open.iter().any(|s| s.rid == rid) {
        book.finish(rid, json!({"ok": false, "stopped": true, "error": STOPPED}));
        book.save(store, "").await?;
    }
    Ok(())
}

/// The chat has a question waiting for the person.
pub async fn has_open(store: &Store, dir: &Path, conv_id: &str) -> Result<bool> {
    let mut book = BOOK.lock().await;
    book.restore(store, dir).await?;
    let open = book.of(conv_id).next().is_some();
    Ok(open)
}

/// The chat's oldest open question: `{request_id, text, since}`.
pub async fn pending_question(store: &Store, dir: &Path, conv_id: &str) -> Result<Option<Value>> {
    let mut book = BOOK.lock().await;
    book.restore(store, dir).await?;
    let Some(oldest) = book.of(conv_id).min_by(|a, b| a.asked_at.total_cmp(&b.asked_at)) else { return Ok(None) };
    let first = oldest.params.get("questions").and_then(|q| q.get(0)).cloned().unwrap_or(Value::Null);
    let text = [first.get("prompt"), oldest.params.get("title")].into_iter().flatten().find(|v| truthy(v)).map(pystr).unwrap_or_default();
    Ok(Some(json!({"request_id": oldest.rid, "text": text, "since": oldest.asked_at})))
}

/// Every open question as its `ui_rpc_request` event: what a reloaded window shows again.
pub async fn pending_questions(store: &Store, dir: &Path) -> Result<Vec<Value>> {
    let mut book = BOOK.lock().await;
    book.restore(store, dir).await?;
    if book.drop_stale(store).await {
        book.save(store, "").await?;
    }
    Ok(book.open.iter().map(|s| json!({"type": "ui_rpc_request", "request_id": s.rid, "method": "ask_user", "params": s.params})).collect())
}

/// Hold the turn until every question in the chat has ended; false when Stop came first.
pub async fn wait_for_answers(store: &Store, dir: &Path, conv_id: &str, cancel: &Cancel) -> Result<bool> {
    loop {
        let mut waiting = {
            let mut book = BOOK.lock().await;
            book.restore(store, dir).await?;
            let next = book.of(conv_id).next().map(|s| s.answer.subscribe());
            match next {
                Some(waiting) => waiting,
                None => return Ok(true),
            }
        };
        if cancel.is_set() {
            return Ok(false);
        }
        tokio::select! {
            _ = waiting.wait_for(Option::is_some) => {}
            _ = cancel.wait() => return Ok(false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(id: &str, extra: Value) -> Value {
        let mut q = json!({"id": id, "prompt": "Pick?"});
        q.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap_or_default());
        q
    }

    #[test]
    fn only_real_answers_count() {
        let qs = [q("a", json!({})), q("b", json!({"required": false}))];
        assert!(!is_answer(&qs, &json!({"ok": true, "answers": {}})));
        assert!(!is_answer(&qs, &json!({"ok": false, "answers": {"a": {"selected": ["x"]}, "b": {}}})));
        assert!(!is_answer(&qs, &json!({"ok": true, "answers": {"a": {"skipped": true, "selected": ["x"]}, "b": {}}})));
        assert!(!is_answer(&qs, &json!({"ok": true, "answers": {"a": {"text": "  "}, "b": {}}})));
        assert!(!is_answer(&qs, &json!({"ok": true, "answers": {"a": {"text": "yes"}}})));
        assert!(is_answer(&qs, &json!({"ok": true, "answers": {"a": {"text": "yes"}, "b": {"skipped": true}}})));
    }

    #[test]
    fn typed_text_answers_what_is_open() {
        let qs = [q("a", json!({"options": [{"id": "x"}], "allow_free_text": false})), q("b", json!({}))];
        let out = with_free_text(&qs, &Map::new(), "do it");
        assert_eq!(out["answers"]["a"], json!({"selected": ["other"], "text": "do it", "free_text": true}));
        assert_eq!(out["answers"]["b"]["selected"], json!([]));
        assert_eq!(out["note"], FREE_TEXT_NOTE);
        assert!(is_answer(&qs, &out));
    }
}
