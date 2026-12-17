//! Chat and Ducky sync between your UEFN Duckies (`frontend/ducky_sync.py`), peer to peer
//! through the sealed link (`crate::ducky_link`); the site relays ciphertext only.
//!
//! - Duckies (agent profiles) sync both ways, the copy changed last wins
//!   (`store::duckies::save_synced`); nothing is archived or removed by a sync.
//! - Chats stay on the Ducky they started on; every other Ducky keeps a read-only copy
//!   of each one's newest rows (`store::ducky_mirrors`).
//! - This Ducky pulls from the reachable others every few minutes, and when asked.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::sync::Notify;

use crate::api::Api;
use crate::ducky_link;
use crate::store::account::LOCAL;
use crate::store::duckies::{self, Who};
use crate::store::ducky_mirrors::{self, Chat};
use crate::store::pyjson::{float, pystr, truthy};
use crate::store::Store;
use crate::workflows::services::method;

type Fields = Map<String, Value>;

const SYNC_EVERY: Duration = Duration::from_secs(180);
const ROWS_KEPT: i64 = 60;
const CHATS_LISTED: usize = 200;
const CHATS_PER_ROUND: usize = 8;
const TEXT_KEPT: usize = 4_000;
const TOOL_TEXT_KEPT: usize = 300;
/// A chat's rows as one answer: the sealed link takes ~48 KB of compressed ciphertext.
const ROWS_TEXT_BUDGET: usize = 120_000;
const CALL_TIMEOUT_S: f64 = 30.0;

static STARTED: AtomicBool = AtomicBool::new(false);
static WAKE: LazyLock<Notify> = LazyLock::new(Notify::new);
/// Why the last round couldn't sync a Ducky, by its key.
static LAST_ERRORS: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Default::default);

/// `str(value or "")`.
fn text(row: &Value, key: &str) -> String {
    row.get(key).filter(|value| truthy(value)).map(pystr).unwrap_or_default()
}

/// `float(value or 0)`.
fn number(row: &Value, key: &str) -> f64 {
    row.get(key).filter(|value| truthy(value)).and_then(float).unwrap_or(0.0)
}

fn cut(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

/// The signed-in account, or none while signed out (`_account`).
async fn signed_in(api: &Api) -> Option<(&Store, Who)> {
    let who = api.repos.who().await.ok().filter(|who| !who.id.is_empty() && who.id != LOCAL)?;
    Some((api.repos.store().await.ok()?, who))
}

// --------------------------------------------------------------------- answering

/// `duckies_for_sync`: this Ducky's edited shipped and custom duckies, deleted ones out.
async fn duckies_for_sync(api: &Api) -> Result<Value, String> {
    let (store, who) = (api.repos.store().await.map_err(|e| e.0)?, api.repos.who().await.map_err(|e| e.0)?);
    let rows = duckies::list_all(store, who, false).await.map_err(|e| e.0)?;
    let keep = |row: &&Value| ["custom", "bundled"].contains(&row["kind"].as_str().unwrap_or_default()) && truthy(&row["data"]);
    Ok(rows.iter().filter(keep).map(|row| json!({"id": row["id"], "kind": row["kind"], "data": row["data"], "archived": row["archived"], "updated": row["updated"]})).collect())
}

/// `chats_for_sync`: this Ducky's chats, newest first, small.
async fn chats_for_sync(api: &Arc<Api>) -> Result<Value, String> {
    let listed = method(api, "list_all_conversations", json!({"all_projects": true})).await?;
    let mut rows: Vec<&Value> = listed.as_array().into_iter().flatten().filter(|row| row.is_object() && row.get("id").is_some_and(truthy)).collect();
    rows.sort_by(|a, b| number(b, "updated").total_cmp(&number(a, "updated")));
    let project = |row: &Value| Some(text(row, "project_name")).filter(|name| !name.is_empty()).unwrap_or_else(|| text(row, "project_slug"));
    Ok(rows
        .iter()
        .take(CHATS_LISTED)
        .map(|row| json!({"id": pystr(&row["id"]), "title": text(row, "title"), "updated": number(row, "updated"), "project": project(row), "ducky": text(row, "ducky_name")}))
        .collect())
}

/// `rows_for_sync`: one chat's newest rows, slim, oldest dropped until they fit one answer.
async fn rows_for_sync(api: &Arc<Api>, conv_id: &str) -> Result<Value, String> {
    let mut rows = slim_rows(&method(api, "load_messages", json!({"conv_id": conv_id, "limit": ROWS_KEPT})).await?);
    let size = |rows: &[Value]| rows.iter().map(|row| row["text"].as_str().unwrap_or_default().chars().count()).sum::<usize>();
    while !rows.is_empty() && size(&rows) > ROWS_TEXT_BUDGET {
        rows.remove(0);
    }
    Ok(rows.into())
}

/// The link calls another Ducky asks of this one (`ducky_sync_duckies`, `_chats`,
/// `_rows`): none of them is a panel method.
pub async fn answer(api: &Arc<Api>, name: &str, args: &Value) -> Option<Result<Value, String>> {
    Some(match name {
        "ducky_sync_duckies" => duckies_for_sync(api).await,
        "ducky_sync_chats" => chats_for_sync(api).await,
        "ducky_sync_rows" => rows_for_sync(api, &text(args, "conv_id")).await,
        _ => return None,
    })
}

// ----------------------------------------------------------------------- pulling

/// `slim_rows`: chat rows as a read-only copy keeps them, text capped.
pub fn slim_rows(rows: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    for row in rows.as_array().into_iter().flatten().filter(|row| row.is_object()) {
        let role = text(row, "role");
        let said = row["text"].as_str().unwrap_or_default();
        let id = row.get("id").cloned().unwrap_or(Value::Null);
        if role == "tool" {
            out.push(json!({"id": id, "role": "tool", "text": cut(said, TOOL_TEXT_KEPT)}));
        } else if !said.trim().is_empty() {
            out.push(json!({"id": id, "role": if role.is_empty() { "assistant".to_string() } else { role }, "text": cut(said, TEXT_KEPT)}));
        }
    }
    out
}

/// `apply_duckies`: the other Ducky's duckies that changed there last. How many changed.
async fn apply_duckies(store: &Store, who: &Who, rows: &Value) -> usize {
    let mut changed = 0;
    for row in rows.as_array().into_iter().flatten().filter(|row| row.is_object()) {
        let (id, kind, data) = (text(row, "id"), text(row, "kind"), &row["data"]);
        if id.is_empty() || !["custom", "bundled"].contains(&kind.as_str()) || !data.is_object() || !truthy(data) {
            continue;
        }
        // Archived over there doesn't turn up here; one already here keeps its own state.
        if row.get("archived").is_some_and(truthy) && matches!(duckies::get(store, who.clone(), id.clone()).await, Ok(None)) {
            continue;
        }
        if duckies::save_synced(store, who.clone(), id, kind, data.clone(), number(row, "updated")).await.unwrap_or(false) {
            changed += 1;
        }
    }
    changed
}

/// `sync_with`: one round with one other Ducky: its duckies, then its changed chats.
async fn sync_with(api: &Arc<Api>, peer: &Value) -> Value {
    let key = text(peer, "keyId");
    let name = Some(text(peer, "name")).filter(|name| !name.is_empty()).unwrap_or_else(|| "UEFN Ducky".into());
    let Some((store, who)) = signed_in(api).await.filter(|_| !key.is_empty()) else { return json!({"ok": false, "key": key, "error": "signed out"}) };
    let mut out = json!({"ok": true, "key": key, "ducky": name, "duckies": 0, "chats": 0});
    let got = ducky_link::call(api, &key, "ducky_sync_duckies", &json!({}), CALL_TIMEOUT_S).await;
    // An older Ducky without duckies sync still shares its chats.
    if got.get("ok").is_some_and(truthy) {
        out["duckies"] = apply_duckies(store, &who, &got["result"]).await.into();
    }
    let listed = ducky_link::call(api, &key, "ducky_sync_chats", &json!({}), CALL_TIMEOUT_S).await;
    if !listed.get("ok").is_some_and(truthy) {
        out["ok"] = false.into();
        out["error"] = [&listed, &got].iter().find_map(|answer| answer.get("error").filter(|error| truthy(error)).cloned()).unwrap_or(Value::Null);
        return out;
    }
    let (mut need, mut seen) = (Vec::new(), Vec::new());
    for row in listed["result"].as_array().into_iter().flatten().filter(|row| row.is_object() && row.get("id").is_some_and(truthy)) {
        let (conv_id, updated) = (pystr(&row["id"]), number(row, "updated"));
        if !seen.contains(&conv_id) {
            seen.push(conv_id.clone());
        }
        let chat = Chat { ducky: key.clone(), conv_id: conv_id.clone() };
        if ducky_mirrors::note_chat(store, who.clone(), chat, text(row, "title"), updated).await.unwrap_or(false) {
            need.push((updated, conv_id));
        }
    }
    // Only when it listed everything it has: a short list would hide older copies.
    if seen.len() < CHATS_LISTED {
        let _ = ducky_mirrors::mark_gone(store, who.id.clone(), key.clone(), seen).await;
    }
    need.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    let mut pulled = 0;
    for (updated, conv_id) in need.into_iter().take(CHATS_PER_ROUND) {
        let answer = ducky_link::call(api, &key, "ducky_sync_rows", &json!({"conv_id": conv_id}), CALL_TIMEOUT_S).await;
        if answer.get("ok").is_some_and(truthy) {
            let chat = Chat { ducky: key.clone(), conv_id };
            if ducky_mirrors::put_rows(store, who.clone(), chat, slim_rows(&answer["result"]), updated).await.is_ok() {
                pulled += 1;
            }
        }
    }
    out["chats"] = pulled.into();
    let _ = ducky_mirrors::note_peer(store, who.id.clone(), key, name).await;
    out
}

/// `prune_removed`: drop the copies of Duckies no longer on the account. Trusts only a
/// full list (one that names this Ducky too).
async fn prune_removed(store: &Store, who: &Who, devices: &[Value]) -> usize {
    if !devices.iter().any(|device| device.get("mine").is_some_and(truthy)) {
        return 0;
    }
    let keys: HashSet<String> = devices.iter().map(|device| text(device, "keyId")).collect();
    let peers = ducky_mirrors::peers(store, who.clone()).await.unwrap_or_default();
    let gone: Vec<String> = peers.iter().map(|peer| pystr(&peer["ducky"])).filter(|key| !keys.contains(key)).collect();
    for key in &gone {
        let _ = ducky_mirrors::forget_peer(store, who.id.clone(), key.clone()).await;
    }
    gone.len()
}

/// `sync_round`: every other Ducky of the account that's reachable now, one by one.
pub async fn sync_round(api: &Arc<Api>) -> Vec<Value> {
    let Some((store, who)) = signed_in(api).await else { return Vec::new() };
    let listed = ducky_link::ducky_link_list(Arc::clone(api), Fields::new()).await.unwrap_or_default();
    let devices: Vec<Value> = listed["devices"].as_array().into_iter().flatten().filter(|device| device.is_object()).cloned().collect();
    prune_removed(store, &who, &devices).await;
    let mut results = Vec::new();
    for device in devices.iter().filter(|device| device.get("live").is_some_and(truthy) && !device.get("mine").is_some_and(truthy)) {
        results.push(sync_with(api, device).await);
    }
    let errors = results
        .iter()
        .filter(|result| !result.get("ok").is_some_and(truthy) && result.get("key").is_some_and(truthy))
        .map(|result| (pystr(&result["key"]), Some(text(result, "error")).filter(|error| !error.is_empty()).unwrap_or_else(|| "didn't answer".into())))
        .collect();
    *LAST_ERRORS.lock().unwrap_or_else(|held| held.into_inner()) = errors;
    results
}

/// `start`: pull from the other Duckies every few minutes, and at once when woken. A
/// round while signed out does nothing.
/// ponytail: one loop for the process's life (Python stops it at sign-out; a signed-out
/// round costs one account read).
pub fn start(api: Arc<Api>) {
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    // A weak handle, as keep::start_ticker: the loop never keeps the app alive on its own,
    // and ends once the app is gone.
    let api = Arc::downgrade(&api);
    tokio::spawn(async move {
        loop {
            let Some(app) = api.upgrade() else { return };
            sync_round(&app).await;
            drop(app);
            tokio::select! {
                _ = tokio::time::sleep(SYNC_EVERY) => {}
                _ = WAKE.notified() => {}
            }
        }
    });
}

// ------------------------------------------------------------------ panel methods

fn arg(args: &Fields, key: &str) -> String {
    args.get(key).filter(|value| truthy(value)).map(pystr).unwrap_or_default()
}

/// Your other UEFN Duckies' chats as copied here (no rows), for the sidebar.
pub async fn ducky_sync_list(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    let duckies = match signed_in(&api).await {
        Some((store, who)) => match ducky_mirrors::peers(store, who).await {
            Ok(peers) => peers,
            Err(error) => return Ok(json!({"ok": false, "error": error.0, "duckies": []})),
        },
        None => Vec::new(),
    };
    let errors = LAST_ERRORS.lock().unwrap_or_else(|held| held.into_inner()).clone();
    Ok(json!({"ok": true, "duckies": duckies, "errors": errors}))
}

/// The read-only copy of one of another Ducky's chats: its newest rows.
pub async fn ducky_sync_copy(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let copy = match signed_in(&api).await {
        Some((store, who)) => ducky_mirrors::rows(store, who, Chat { ducky: arg(&args, "key_id"), conv_id: arg(&args, "chat_id") }).await.map_err(|e| e.0)?,
        None => None,
    };
    Ok(match copy {
        Some(Value::Object(mut copy)) => {
            copy.insert("ok".into(), true.into());
            Value::Object(copy)
        }
        _ => json!({"ok": false, "error": "No copy of that chat here yet."}),
    })
}

/// Pull from your other UEFN Duckies now instead of at the next round.
pub async fn ducky_sync_now(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    start(api);
    WAKE.notify_one();
    Ok(json!({"ok": true}))
}

/// Remove one of your other UEFN Duckies: sign that PC out of the account and drop its
/// chat copies here. Its own chats stay on that PC.
pub async fn ducky_sync_forget(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let key = arg(&args, "key_id").trim().to_string();
    if key.is_empty() {
        return Ok(json!({"ok": false, "error": "Pick one of your UEFN Duckies."}));
    }
    let revoked = crate::api::account::duckyos_revoke_pc(Arc::clone(&api), Fields::from_iter([("key_id".to_string(), json!(key))])).await.unwrap_or_else(|error| json!({"ok": false, "error": error}));
    let dropped = match signed_in(&api).await {
        Some((store, who)) => ducky_mirrors::forget_peer(store, who.id, key).await.map_err(|e| e.0)?,
        None => 0,
    };
    // Already gone from the account still clears the copies; the revoke error is told.
    let revoke_error = if revoked.get("ok").is_none_or(truthy) { String::new() } else { text(&revoked, "error") };
    Ok(json!({"ok": true, "dropped": dropped, "revoke_error": revoke_error}))
}
