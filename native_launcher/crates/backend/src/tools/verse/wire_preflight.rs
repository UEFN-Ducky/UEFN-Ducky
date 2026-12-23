//! Wiring preflight (`backend/tools/verse/wire_preflight.py`): a wire/set call that fails
//! because the Verse class was not built yet ("STALE REFLECTION", "no compiled hash", …)
//! compiles once, reloads the listener, waits until `get_verse_editables` shows that field
//! readable, then retries ONCE. `[WinError 10054]` means the build started: the same wait,
//! no extra compile. "Unknown Verse field" is a stale listener copy: resync, retry once.
//!
//! A field still stale after that is locked: further calls on the same device and field
//! answer at once (no compile, no editor, no ledger row) until `get_verse_editables` shows
//! it readable.
//!
//! The editor, the build and the clock come from a [`Host`]; [`Editor`] is the real one.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use serde_json::{json, Map, Value};

use crate::files::paths::pyrepr;
use crate::store::pyjson::{dumps, dumps_ascii, pystr, repr, truthy};

pub const STALE_MARKERS: [&str; 5] = ["STALE REFLECTION", "no compiled hash", "Verse behavior not found", "Verse class not found", "not found under _Verse. Recompile"];
pub const AUTO_RECOVERED: &str = "compiled + reloaded listener";
pub const AUTO_RESYNCED: &str = "resynced listener";
pub const UNKNOWN_FIELD_MARKER: &str = "Unknown Verse field";
pub const NEXT_FIX_ERRORS: &str = "fix the Verse errors, then retry";
pub const NEXT_OPEN_UEFN: &str = "Open the project in UEFN and run workspace_compile_verse, then retry once";
pub const NEXT_STALE_LOCKED: &str = "Hashes still missing after one compile+reload. Call get_verse_editables on THIS SAME device. Do NOT call wire_* again until readable is true. Do not compile-loop. Do not place a second copy of the device. Check the field is still @editable in the .verse; do not refactor the class to avoid it.";
pub const NEXT_UNKNOWN_FIELD: &str = "Field is not on this device's Script. Call get_verse_editables on THIS SAME device and use an exact key. Do not compile. Do not retry this field on this actor.";
pub const HASH_WAIT_S: f64 = 90.0;
pub const HASH_POLL_S: f64 = 3.0;
pub const HASH_POLL_MAX_S: f64 = 8.0;

/// (actor ident, field) to its last error; the ident is the lower-case path or its tail.
static STALE: LazyLock<Mutex<HashMap<(String, String), String>>> = LazyLock::new(Mutex::default);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn is_stale_reflection_error(text: &str) -> bool {
    let low = text.to_lowercase();
    !text.is_empty() && STALE_MARKERS.iter().any(|m| low.contains(&m.to_lowercase()))
}

/// A stale listener copy's hash cache miss, not a missing Verse field.
pub fn is_unknown_verse_field_error(text: &str) -> bool {
    !text.is_empty() && text.to_lowercase().contains(&UNKNOWN_FIELD_MARKER.to_lowercase())
}

/// The Workflow RPC died because UEFN tore the socket down to start a Verse build.
pub fn is_build_started_error(text: &str) -> bool {
    let low = text.to_lowercase();
    text.contains("10054") || low.contains("connection reset") || low.contains("forcibly closed") || low.contains("previous link task did not complete")
}

fn editable_info<'a>(payload: &'a Value, field: &str) -> Option<&'a Value> {
    let editables = payload.get("editables")?.as_object()?;
    if let Some(info) = editables.get(field).filter(|i| i.is_object()) {
        return Some(info);
    }
    let key = field.to_lowercase();
    editables.iter().find(|(name, info)| name.to_lowercase() == key && info.is_object()).map(|(_, info)| info)
}

fn editable_keys(payload: Option<&Value>) -> Vec<String> {
    payload.and_then(|p| p.get("editables")).and_then(Value::as_object).map(|e| e.keys().cloned().collect()).unwrap_or_default()
}

pub fn similar_fields(field: &str, keys: &[String]) -> Vec<String> {
    let fl = field.to_lowercase();
    if fl.is_empty() {
        return Vec::new();
    }
    keys.iter().filter(|k| k.to_lowercase().contains(&fl) || fl.contains(&k.to_lowercase())).cloned().collect()
}

fn actor_idents(actor_path: &str) -> Vec<String> {
    let raw = actor_path.trim().to_lowercase();
    if raw.is_empty() {
        return Vec::new();
    }
    let tail = raw.rsplit('.').next().unwrap_or_default().to_string();
    if tail != raw { vec![raw, tail] } else { vec![raw] }
}

fn field_key(field: &str) -> String {
    field.trim().to_lowercase()
}

/// Tests only.
pub fn reset_stale_locks() {
    lock(&STALE).clear();
}

pub fn stale_lock_reason(actor_path: &str, field: &str) -> Option<String> {
    let key = field_key(field);
    if key.is_empty() {
        return None;
    }
    let locks = lock(&STALE);
    actor_idents(actor_path).into_iter().find_map(|ident| locks.get(&(ident, key.clone())).filter(|hit| !hit.is_empty()).cloned())
}

pub fn lock_stale_field(actor_path: &str, field: &str, error: &str) {
    let (key, idents) = (field_key(field), actor_idents(actor_path));
    if key.is_empty() || idents.is_empty() {
        return;
    }
    let mut locks = lock(&STALE);
    for ident in idents {
        locks.insert((ident, key.clone()), error.to_string());
    }
}

pub fn unlock_stale_field(actor_path: &str, field: &str) {
    let key = field_key(field);
    if key.is_empty() {
        return;
    }
    let mut locks = lock(&STALE);
    for ident in actor_idents(actor_path) {
        locks.remove(&(ident, key.clone()));
    }
}

/// Clear the locks of fields that now have a compiled hash.
pub fn note_resolved_fields(actor_path: &str, fields: &[&str]) {
    for name in fields.iter().filter(|n| !n.is_empty()) {
        unlock_stale_field(actor_path, name);
    }
}

fn stale_locked(tool: &str, error: &str) -> Value {
    json!({"ok": false, "tool": tool, "error": error, "stale_locked": true, "next": NEXT_STALE_LOCKED})
}

/// `error_text`: the error text when `result` is an error envelope (an object, a string
/// holding one, or an `ERROR:` line), else None.
pub fn error_text(result: &Value) -> Option<String> {
    match result {
        Value::Object(map) => {
            let is = |k: &str, b: bool| map.get(k) == Some(&Value::Bool(b));
            let failed = is("ok", false) || is("success", false) || (map.get("error").is_some_and(truthy) && !is("ok", true) && !is("success", true));
            failed.then(|| dumps(result))
        }
        Value::String(text) => {
            let stripped = text.trim();
            if stripped.starts_with("ERROR:") {
                return Some(stripped.to_string());
            }
            serde_json::from_str::<Value>(stripped).ok().filter(Value::is_object).and_then(|obj| error_text(&obj))
        }
        _ => None,
    }
}

/// `add_field`: `key` added to an object result, or to a string holding one.
pub fn add_field(result: Value, key: &str, value: Value) -> Value {
    match result {
        Value::Object(mut map) => {
            map.insert(key.into(), value);
            Value::Object(map)
        }
        Value::String(text) => match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(mut obj)) => {
                obj.insert(key.into(), value);
                Value::String(dumps(&Value::Object(obj)))
            }
            _ => Value::String(text),
        },
        other => other,
    }
}

/// What a retry needs from outside.
#[allow(async_fn_in_trait)]
pub trait Host {
    /// `get_verse_editables` of the actor (no wiring hints); None when it can't be read.
    async fn editables(&self, actor_path: &str) -> Option<Value>;
    /// `workspace_compile_verse`'s payload; Err is the error it raised.
    async fn compile(&self) -> Result<Value, String>;
    async fn reload(&self) -> String;
    /// The listener copied fresh from this build, then reloaded.
    async fn resync(&self) -> String;
    async fn sleep(&self, seconds: f64);
    fn now(&self) -> f64;
    async fn record_failure(&self, tool: &str, message: &str);
}

/// `field_readable_on_device`.
pub async fn field_readable(host: &impl Host, actor_path: &str, field: &str) -> bool {
    if actor_path.is_empty() || field.is_empty() {
        return true;
    }
    let Some(payload) = host.editables(actor_path).await else { return false };
    let readable = payload.get("all_readable").is_some_and(truthy) || editable_info(&payload, field).is_some_and(|i| i.get("readable") == Some(&Value::Bool(true)));
    if readable {
        note_resolved_fields(actor_path, &[field]);
    }
    readable
}

/// `wait_for_field_hash`: polls until the field is readable or [`HASH_WAIT_S`] passes.
pub async fn wait_for_field_hash(host: &impl Host, actor_path: &str, field: &str) -> bool {
    if actor_path.is_empty() || field.is_empty() {
        return true;
    }
    let deadline = host.now() + HASH_WAIT_S;
    let mut delay = HASH_POLL_S;
    loop {
        if field_readable(host, actor_path, field).await {
            return true;
        }
        let remaining = deadline - host.now();
        if remaining <= 0.0 {
            return false;
        }
        let wait = delay.min(remaining);
        if wait > 0.0 {
            host.sleep(wait).await;
        }
        delay = HASH_POLL_MAX_S.min(delay + 1.0);
    }
}

/// The wire call: its result (an object or a JSON string), or the error it raised.
pub type Called = Result<Value, String>;

struct Target<'a> {
    tool: &'a str,
    actor_path: &'a str,
    field: &'a str,
}

async fn one_retry<F, Fut>(call: &mut F, t: &Target<'_>, tag: &str) -> Called
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Called>,
{
    let retried = match call().await {
        Ok(retried) => retried,
        Err(err2) if is_stale_reflection_error(&err2) => {
            lock_stale_field(t.actor_path, t.field, &err2);
            return Ok(stale_locked(t.tool, &err2));
        }
        Err(raised) => return Err(raised),
    };
    if let Some(err2) = error_text(&retried).filter(|e| is_stale_reflection_error(e)) {
        lock_stale_field(t.actor_path, t.field, &err2);
        return Ok(stale_locked(t.tool, &err2));
    }
    if !t.actor_path.is_empty() && !t.field.is_empty() {
        unlock_stale_field(t.actor_path, t.field);
    }
    Ok(add_field(retried, "auto_recovered", json!(tag)))
}

async fn wait_then_retry<F, Fut>(host: &impl Host, call: &mut F, t: &Target<'_>, err: &str) -> Called
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Called>,
{
    if !wait_for_field_hash(host, t.actor_path, t.field).await {
        lock_stale_field(t.actor_path, t.field, err);
        return Ok(stale_locked(t.tool, err));
    }
    one_retry(call, t, AUTO_RECOVERED).await
}

/// After one resync: a key missing from the Script locks the field, else the retry's own
/// answer (or its error) stands.
async fn unknown_field_after_resync(host: &impl Host, t: &Target<'_>, retried: Called) -> Called {
    if !t.actor_path.is_empty() && !t.field.is_empty() {
        let payload = host.editables(t.actor_path).await;
        let keys = editable_keys(payload.as_ref());
        if payload.as_ref().is_some_and(|p| editable_info(p, t.field).is_none()) {
            let similar = similar_fields(t.field, &keys);
            let first: Vec<String> = keys.iter().take(20).cloned().collect();
            let mut msg = format!("Unknown Verse field {} — not on this device's Script. Actual fields: {}", pyrepr(t.field), repr(&json!(first)));
            if !similar.is_empty() {
                msg.push_str(&format!(". Similar: {}", repr(&json!(similar))));
            }
            lock_stale_field(t.actor_path, t.field, &msg);
            return Ok(json!({"ok": false, "tool": t.tool, "error": msg, "stale_locked": true, "fields": keys, "similar": similar, "next": NEXT_UNKNOWN_FIELD}));
        }
    }
    retried
}

/// `int(compile_info.get("numErrors") or 0)`, 0 when it is no number.
fn num_errors(value: Option<&Value>) -> i64 {
    match value {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)).unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0),
        Some(Value::Bool(b)) => *b as i64,
        _ => 0,
    }
}

/// `run_with_build_retry`: `call`, and on stale reflection one compile, the wait for the
/// hash and one retry. A recovered retry carries `auto_recovered`. Other failures come back
/// as they were (an `Err` is re-raised by the caller).
pub async fn run_with_build_retry<F, Fut>(host: &impl Host, mut call: F, tool: &str, actor_path: &str, field: &str) -> Called
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Called>,
{
    let t = Target { tool, actor_path, field };
    if let Some(locked) = stale_lock_reason(actor_path, field) {
        return Ok(stale_locked(tool, &locked));
    }
    let first = call().await;
    let err = match &first {
        Err(raised) => raised.clone(),
        Ok(result) => match error_text(result) {
            Some(err) => err,
            None => {
                if !actor_path.is_empty() && !field.is_empty() {
                    unlock_stale_field(actor_path, field);
                }
                return first;
            }
        },
    };
    host.record_failure(tool, &err).await;
    if is_unknown_verse_field_error(&err) {
        host.resync().await;
        return match call().await {
            Err(raised) => unknown_field_after_resync(host, &t, Err(raised)).await,
            Ok(retried) => match error_text(&retried) {
                None => Ok(add_field(retried, "auto_recovered", json!(AUTO_RESYNCED))),
                Some(err2) if is_unknown_verse_field_error(&err2) => unknown_field_after_resync(host, &t, Ok(retried)).await,
                Some(_) => Ok(retried),
            },
        };
    }
    if !is_stale_reflection_error(&err) {
        return first;
    }
    let payload = match host.compile().await {
        Ok(payload) => payload,
        Err(compile_err) if is_build_started_error(&compile_err) => {
            host.reload().await;
            return wait_then_retry(host, &mut call, &t, &err).await;
        }
        Err(compile_err) => return Ok(json!({"ok": false, "tool": tool, "error": err, "compile_error": compile_err, "next": NEXT_OPEN_UEFN})),
    };
    let info = payload.get("compile").filter(|c| c.is_object()).cloned().unwrap_or_else(|| json!({}));
    let started = is_build_started_error(&dumps_ascii(&payload));
    let errors = num_errors(info.get("numErrors").filter(|v| truthy(v)));
    let fix_errors = json!({"ok": false, "tool": tool, "error": err, "compile": info, "next": NEXT_FIX_ERRORS});
    if errors > 0 && !started {
        return Ok(fix_errors);
    }
    host.reload().await;
    if started || errors == 0 {
        return wait_then_retry(host, &mut call, &t, &err).await;
    }
    Ok(fix_errors)
}

/// The real host: this caller's listener, the Verse build tool, the clock, the stats log.
/// Used once the wire_* / set-field tools that wrap their call in the retry are ported.
#[allow(dead_code)]
pub struct Editor {
    pub identity: Value,
    pub started: Instant,
}

#[allow(dead_code)]
impl Editor {
    pub fn new(identity: &Value) -> Editor {
        Editor { identity: identity.clone(), started: Instant::now() }
    }

    async fn send(&self, command: &str, params: Value, timeout: f64) -> Result<Value, String> {
        crate::bridge::listener::listener().send_as(&self.identity, command, &params, timeout).await.map_err(|err| err.message().to_string())
    }
}

impl Host for Editor {
    async fn editables(&self, actor_path: &str) -> Option<Value> {
        let raw = self.send("get_verse_editables", json!({"actor_path": actor_path, "include_wiring_hints": false}), crate::bridge::listener::REQUEST_TIMEOUT_S).await.ok()?;
        let raw = match raw {
            Value::String(text) => serde_json::from_str(&text).ok()?,
            other => other,
        };
        raw.is_object().then_some(raw)
    }

    async fn compile(&self) -> Result<Value, String> {
        const TOOL: &str = "workspace_compile_verse";
        let called = crate::tools::run(TOOL, &json!({}), &self.identity).ok_or_else(|| format!("{TOOL} is not a Rust tool"))?;
        let out = called.await;
        let body = out["content"][0]["text"].as_str().unwrap_or_default().to_string();
        if out["isError"] == true {
            return Err(body);
        }
        Ok(serde_json::from_str::<Value>(&body).ok().filter(Value::is_object).unwrap_or_else(|| json!({"compile": {"raw": body}})))
    }

    async fn reload(&self) -> String {
        match self.send("reload_listener", json!({}), 120.0).await {
            Ok(Value::String(text)) => text,
            Ok(result) => crate::tools::core::tool_json(&result, false),
            Err(err) => format!("reload_listener failed: {err}"),
        }
    }

    /// `sync_listener_to_appdata`, then the reload: a listener that answers "Unknown Verse
    /// field" runs an older copy than this build ships.
    /// ponytail: `ship_listener` copies when the bytes differ and its stamp is older; Python's
    /// `force=True` copies even over a newer stamp.
    async fn resync(&self) -> String {
        let ship = async {
            match crate::bridge::island_host::app() {
                Some(api) => crate::bridge::deploy::ship_listener(api).await.map(Some),
                None => Ok(None),
            }
        };
        copy_then_reload(ship, self.reload()).await
    }

    async fn sleep(&self, seconds: f64) {
        tokio::time::sleep(std::time::Duration::from_secs_f64(seconds)).await;
    }

    fn now(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
    }

    /// `verse_stats.record_tool_failure`: a `verse_stat` row; never breaks the tool.
    async fn record_failure(&self, tool: &str, message: &str) {
        let Ok(store) = crate::tools::core::REPOS.store().await else { return };
        let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or_default();
        let message: String = crate::api::privacy::scrub(message).chars().take(500).collect();
        let entry = json!({"ts": ts, "kind": "tool_failure", "tool": tool, "message": message});
        let _ = crate::store::events::insert(store, "verse_stat".into(), ts, "tool_failure".into(), tool.into(), entry).await;
    }
}

/// The listener copied (`ship`: whether anything changed, None outside the app), then
/// `reload`'s answer, with a failed copy named in front of it.
async fn copy_then_reload<S, R>(ship: S, reload: R) -> String
where
    S: std::future::Future<Output = Result<Option<bool>, String>>,
    R: std::future::Future<Output = String>,
{
    let copied = ship.await;
    let said = reload.await;
    match copied {
        Err(why) => format!("{why}. {said}"),
        Ok(_) => said,
    }
}

/// The parity probe's host: editables answered from a list (one per read, the last one
/// repeats), a build answer, a clock that moves on each sleep; it keeps what it was asked.
#[derive(Default)]
pub struct Scripted {
    pub editables: Vec<Option<Value>>,
    pub compile: Option<Result<Value, String>>,
    pub log: Mutex<Vec<String>>,
    pub clock: Mutex<f64>,
    reads: Mutex<usize>,
}

impl Host for Scripted {
    async fn editables(&self, actor_path: &str) -> Option<Value> {
        lock(&self.log).push(format!("editables {actor_path}"));
        let mut reads = lock(&self.reads);
        let at = (*reads).min(self.editables.len().saturating_sub(1));
        *reads += 1;
        self.editables.get(at).cloned().flatten()
    }
    async fn compile(&self) -> Result<Value, String> {
        lock(&self.log).push("compile".into());
        self.compile.clone().unwrap_or_else(|| Ok(json!({"compile": {"numErrors": 0}})))
    }
    async fn reload(&self) -> String {
        lock(&self.log).push("reload".into());
        String::new()
    }
    async fn resync(&self) -> String {
        lock(&self.log).push("resync".into());
        String::new()
    }
    async fn sleep(&self, seconds: f64) {
        *lock(&self.clock) += seconds;
    }
    fn now(&self) -> f64 {
        *lock(&self.clock)
    }
    async fn record_failure(&self, tool: &str, _message: &str) {
        lock(&self.log).push(format!("failure {tool}"));
    }
}

/// The parity probe: `{results: [answer | {"raise": text}], editables: [payload | null],
/// compile: payload | {"raise": text}, tool, actor_path, field, locks: [[actor, field,
/// error]]}` → `{out | raised, calls, log}`. The lock registry starts from `locks`.
pub async fn probe(body: &Value) -> Value {
    reset_stale_locks();
    for row in body["locks"].as_array().into_iter().flatten() {
        lock_stale_field(&pystr(&row[0]), &pystr(&row[1]), &pystr(&row[2]));
    }
    let answer = |v: &Value| match v.get("raise") {
        Some(text) if v.as_object().is_some_and(|m| m.len() == 1) => Err(pystr(text)),
        _ => Ok(v.clone()),
    };
    let results: Vec<Called> = body["results"].as_array().into_iter().flatten().map(answer).collect();
    let host = Scripted {
        editables: body["editables"].as_array().into_iter().flatten().map(|v| Some(v.clone()).filter(|v| !v.is_null())).collect(),
        compile: body.get("compile").filter(|c| !c.is_null()).map(answer),
        ..Scripted::default()
    };
    let calls = Mutex::new(0usize);
    let call = || {
        let mut n = lock(&calls);
        let at = (*n).min(results.len().saturating_sub(1));
        *n += 1;
        let next = results.get(at).cloned().unwrap_or(Ok(Value::Null));
        async move { next }
    };
    let out = run_with_build_retry(&host, call, &pystr(&body["tool"]), &pystr(&body["actor_path"]), &pystr(&body["field"])).await;
    let mut reply = Map::new();
    match out {
        Ok(value) => reply.insert("out".into(), value),
        Err(raised) => reply.insert("raised".into(), json!(raised)),
    };
    reply.insert("calls".into(), json!(*lock(&calls)));
    reply.insert("log".into(), json!(*lock(&host.log)));
    Value::Object(reply)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    fn run(body: serde_json::Value) -> serde_json::Value {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(super::probe(&body))
    }

    #[test]
    fn errors_are_read_from_objects_strings_and_error_lines() {
        assert_eq!(super::error_text(&json!({"ok": true, "error": "x"})), None);
        assert_eq!(super::error_text(&json!({"error": "x"})), Some("{\"error\": \"x\"}".into()));
        assert_eq!(super::error_text(&json!("  ERROR: no  ")), Some("ERROR: no".into()));
        assert_eq!(super::error_text(&json!("{\"success\": false}")), Some("{\"success\": false}".into()));
        assert_eq!(super::error_text(&json!("[1]")), None);
        assert_eq!(super::add_field(json!("{\"a\": 1}"), "b", json!(2)), json!("{\"a\": 1, \"b\": 2}"));
        assert_eq!(super::add_field(json!("text"), "b", json!(2)), json!("text"));
        assert!(super::is_build_started_error("[WinError 10054] An existing connection"));
        assert!(super::is_stale_reflection_error("no Compiled Hash for Door"));
    }

    // One test: the lock registry is global, so its cases never run side by side.
    #[test]
    fn a_stale_field_compiles_waits_retries_once_then_locks() {
        let stale = json!({"ok": false, "error": "STALE REFLECTION on Door"});
        let out = run(json!({"results": [stale, {"ok": true}], "editables": [{"editables": {"Door": {"readable": true}}}], "tool": "wire_x", "actor_path": "L.Dev_1", "field": "Door"}));
        assert_eq!(out["out"], json!({"ok": true, "auto_recovered": "compiled + reloaded listener"}));
        assert_eq!(out["log"], json!(["failure wire_x", "compile", "reload", "editables L.Dev_1"]));
        // Never readable: after the wait the field is locked and no retry runs.
        let out = run(json!({"results": [stale], "editables": [{"editables": {"Door": {"readable": false}}}], "tool": "wire_x", "actor_path": "L.Dev_1", "field": "Door"}));
        assert_eq!((&out["out"]["stale_locked"], &out["calls"]), (&json!(true), &json!(1)));
        assert_eq!(super::stale_lock_reason("dev_1", "door").as_deref(), Some("{\"ok\": false, \"error\": \"STALE REFLECTION on Door\"}"));
        // An unknown field resyncs once and names the real fields.
        let out = run(json!({"results": [{"raise": "Unknown Verse field 'Dor'"}], "editables": [{"editables": {"Door": {}, "Floor": {}}}], "tool": "wire_x", "actor_path": "A", "field": "oor"}));
        assert_eq!(out["out"]["error"], "Unknown Verse field 'oor' — not on this device's Script. Actual fields: ['Door', 'Floor']. Similar: ['Door', 'Floor']");
        assert_eq!(out["calls"], 2);
        let out = run(json!({"results": [{"raise": "boom"}], "tool": "wire_x"}));
        assert_eq!(out["raised"], "boom");
    }

    #[test]
    fn a_resync_copies_the_listener_before_it_reloads_and_names_a_failed_copy() {
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let order = std::sync::Mutex::new(Vec::new());
        let step = |name: &'static str| order.lock().unwrap().push(name);
        let reloaded = rt.block_on(super::copy_then_reload(
            async {
                step("copy");
                Ok(Some(true))
            },
            async {
                step("reload");
                "reloaded".to_string()
            },
        ));
        assert_eq!((reloaded, order.lock().unwrap().clone()), ("reloaded".to_string(), vec!["copy", "reload"]));
        let failed = rt.block_on(super::copy_then_reload(async { Err("listener sync failed: denied".to_string()) }, async { "reloaded".to_string() }));
        assert_eq!(failed, "listener sync failed: denied. reloaded");
        // Outside the app there is nothing to copy: the reload alone, as before.
        assert_eq!(rt.block_on(super::copy_then_reload(async { Ok(None) }, async { "reloaded".to_string() })), "reloaded");
    }
}
