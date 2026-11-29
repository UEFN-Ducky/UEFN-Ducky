//! A plugin's cache documents and UI prefs (`frontend/ui_web/plugin_host_api.py`
//! `cache_*` / `prefs_*`): `plugin_kv` rows of the signed-in account, each sealed for it,
//! in the scope the plugin's data lives in. A space whose access was lost hides its rows
//! (read-only) until access comes back.
//!
//! ponytail: which scope that is (links, a shared space's provider, a plugin test's
//! sandbox, legacy claims) stays the sidecar's: [`plugin_cache_where`] asks it, then the
//! rows and their sealing are done here. When the sidecar is on the `files` rollback, names
//! another account, or Rust has no data key yet, the call goes to the sidecar as before.

use std::collections::HashMap;
use std::sync::Arc;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use serde_json::{json, Map, Value};

use super::panel_methods::{forward, Route};
use super::{pool, PANEL_LIMIT};
use crate::api::{Api, Method, Reach};
use crate::store::plugin_kv::{self, Owner};
use crate::store::pyjson::dumps;
use crate::store::{account, seal, Store};

type Fields = Map<String, Value>;

/// Where one plugin's rows are: `(account, scope)`, and `closed` when that space was lost.
#[derive(Clone, Debug, PartialEq)]
pub struct Where {
    pub account: String,
    pub scope: String,
    pub closed: bool,
}

impl Where {
    fn owner(&self, plugin: &str) -> Owner {
        Owner { account: self.account.clone(), scope: self.scope.clone(), plugin_id: plugin.into() }
    }
}

/// `_safe_plugin_id`.
pub fn safe_plugin_id(plugin: &str) -> Result<String, String> {
    let pid: String = plugin.trim().to_lowercase().chars().filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '_' || *c == '-').take(64).collect();
    if pid.is_empty() {
        return Err("plugin_id required".into());
    }
    Ok(pid)
}

/// `re.sub(r"[^\w.\-]+", "_", text.strip()).strip("._-")`.
// ponytail: `\w` as Rust's alphanumeric; Python leaves out a few combining marks Rust counts.
fn key_chars(text: &str) -> String {
    let mut out = String::new();
    let mut run = false;
    for c in text.trim().chars() {
        if c.is_alphanumeric() || matches!(c, '_' | '.' | '-') {
            out.push(c);
            run = false;
        } else if !run {
            out.push('_');
            run = true;
        }
    }
    out.trim_matches(|c| matches!(c, '.' | '_' | '-')).to_string()
}

/// `_safe_key`.
pub fn safe_key(key: &str) -> Result<String, String> {
    let k: String = key_chars(key).chars().take(64).collect();
    if k.is_empty() {
        return Err("key required".into());
    }
    Ok(k)
}

fn closed_error(plugin: &str) -> String {
    format!("{plugin}: access to this space was lost. Its data on this PC is locked.")
}

/// `_unseal`: a stored row as a map: sealed, legacy DPAPI (`encrypted`, before sealing) or
/// legacy plain. Unreadable → empty.
fn unseal(value: &Value, encrypted: bool, entropy: &[u8]) -> Fields {
    let raw = match value {
        Value::String(text) if seal::is_sealed(text) => seal::open_text(text, entropy).ok().and_then(|t| serde_json::from_str(&t).ok()),
        Value::String(text) if encrypted => {
            BASE64.decode(text).ok().and_then(|blob| seal::unprotect_secret(&blob).ok()).and_then(|t| serde_json::from_str(&t).ok())
        }
        other => Some(other.clone()),
    };
    match raw {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    }
}

fn seal_doc(data: &Value, entropy: &[u8]) -> Result<String, String> {
    seal::seal_text(&dumps(data), entropy).map_err(|e| e.to_string())
}

/// The prefs values kept: true, numbers, text, and `None` when `null_ok`.
fn pref_slot(slot: &Fields, null_ok: bool) -> Fields {
    slot.iter().filter(|(_, v)| matches!(v, Value::Bool(_) | Value::Number(_) | Value::String(_)) || (null_ok && v.is_null())).map(|(k, v)| (k.clone(), v.clone())).collect()
}

pub async fn cache_get(store: &Store, entropy: &[u8], at: &Where, plugin: &str, key: &str) -> Result<Fields, String> {
    if at.closed {
        return Ok(Map::new());
    }
    let (value, encrypted) = plugin_kv::get(store, at.owner(plugin), key.into()).await.map_err(|e| e.to_string())?;
    Ok(unseal(&value, encrypted, entropy))
}

pub async fn cache_set(store: &Store, entropy: &[u8], at: &Where, plugin: &str, key: &str, data: &Value) -> Result<(), String> {
    if at.closed {
        return Err(closed_error(plugin));
    }
    let payload = if data.is_object() { data.clone() } else { json!({}) };
    let sealed = seal_doc(&payload, entropy)?;
    plugin_kv::set(store, at.owner(plugin), key.into(), Value::Null, Some(sealed)).await.map_err(|e| e.to_string())
}

/// `cache_clear`: `""` all of them, `prefix*` the keys starting so, else that key.
pub async fn cache_clear(store: &Store, at: &Where, plugin: &str, key: &str) -> Result<Value, String> {
    if at.closed {
        return Ok(json!({"ok": false, "error": closed_error(plugin), "cleared": []}));
    }
    let raw = key.trim();
    let of = at.owner(plugin);
    let failed = |e: crate::store::Error| e.to_string();
    let cleared = if raw.is_empty() {
        plugin_kv::delete_prefix(store, of, String::new()).await.map_err(failed)?
    } else if let Some(stem) = raw.strip_suffix('*') {
        let prefix = key_chars(stem);
        if prefix.is_empty() {
            return Err("prefix required".into());
        }
        plugin_kv::delete_prefix(store, of, prefix).await.map_err(failed)?
    } else {
        let k = safe_key(raw)?;
        if plugin_kv::delete(store, of, k.clone()).await.map_err(failed)? { vec![k] } else { Vec::new() }
    };
    Ok(json!({"ok": true, "cleared": cleared}))
}

/// `prefs_all_get`: every plugin's prefs. `local` is the account's Local scope; `moved` the
/// plugins whose data lives in another scope (`_scoped_prefs`).
pub async fn prefs_all_get(store: &Store, entropy: &[u8], local: &Where, moved: &HashMap<String, Where>) -> Result<Fields, String> {
    let failed = |e: crate::store::Error| e.to_string();
    let mut rows = plugin_kv::all_prefs(store, local.account.clone(), local.scope.clone()).await.map_err(failed)?;
    let mut by_scope: HashMap<String, Fields> = HashMap::new();
    for (pid, at) in moved {
        rows.remove(pid);
        if at.closed {
            continue;
        }
        if !by_scope.contains_key(&at.scope) {
            by_scope.insert(at.scope.clone(), plugin_kv::all_prefs(store, at.account.clone(), at.scope.clone()).await.map_err(failed)?);
        }
        if let Some(row) = by_scope[&at.scope].get(pid) {
            rows.insert(pid.clone(), row.clone());
        }
    }
    let mut out = Map::new();
    for (pid, row) in rows {
        let (value, encrypted) = (row[0].as_str().unwrap_or_default(), row[1] == true);
        let stored = if encrypted {
            json!(value)
        } else {
            match serde_json::from_str(value) {
                Ok(plain) => plain, // a row from before sealing
                Err(_) => continue,
            }
        };
        out.insert(pid, Value::Object(pref_slot(&unseal(&stored, encrypted, entropy), true)));
    }
    Ok(out)
}

/// `prefs_plugin_set`: one plugin's slot written, the others kept. `at` is where that
/// plugin's prefs live. Answers `{ok, prefs}` with every plugin's.
pub async fn prefs_plugin_set(store: &Store, entropy: &[u8], mut bag: Fields, at: &Where, plugin: &str, prefs: &Fields) -> Result<Value, String> {
    let slot = pref_slot(prefs, false);
    if at.closed {
        bag.remove(plugin); // a lost space's prefs stay locked as they were
    } else {
        let sealed = seal_doc(&Value::Object(slot.clone()), entropy)?;
        plugin_kv::set_prefs(store, at.owner(plugin), sealed).await.map_err(|e| e.to_string())?;
        bag.insert(plugin.into(), Value::Object(slot));
    }
    Ok(json!({"ok": true, "prefs": bag}))
}

// --- the panel methods

/// What the sidecar answered: rows in the database at these places, or `None` to send the
/// whole call to it.
enum Asked {
    One(Where),
    Every(Where, HashMap<String, Where>),
}

fn where_of(answer: &Value, account: &str) -> Where {
    Where { account: account.into(), scope: answer["scope"].as_str().unwrap_or_default().into(), closed: answer["closed"] == true }
}

/// `plugin_cache_where` from the sidecar, and this backend's entropy for the same account.
async fn ask<'a>(api: &'a Api, plugin: Option<&str>) -> Option<(&'a Store, Vec<u8>, Asked)> {
    let pool = pool()?;
    let args = match plugin {
        Some(pid) => json!({"plugin_id": pid}),
        None => json!({"every": true}),
    };
    let asked = json!({"method": "plugin_cache_where", "args": args});
    let answer = match plugin {
        Some(pid) => pool.for_plugin(pid).call("panel_method", asked, PANEL_LIMIT).await,
        None => pool.shared.call("panel_method", asked, PANEL_LIMIT).await,
    }
    .ok()?;
    if answer["ok"] != true || answer["db"] != true {
        return None;
    }
    let store = api.repos.store().await.ok()?;
    let (me, entropy) = account::entropy(store, api.repos.data_dir()).await.ok()?;
    let named = answer["account"].as_str().unwrap_or_default();
    if me.id != named {
        return None;
    }
    let asked = match plugin {
        Some(_) => Asked::One(where_of(&answer, named)),
        None => {
            let moved = answer["moved"].as_object().map(|rows| rows.iter().map(|(pid, at)| (pid.clone(), where_of(at, named))).collect()).unwrap_or_default();
            Asked::Every(where_of(&answer, named), moved)
        }
    };
    Some((store, entropy, asked))
}

fn text(args: &Fields, name: &str) -> String {
    match args.get(name) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

async fn plugin_cache_get(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let failed = |error: String| json!({"ok": false, "error": error, "data": {}});
    let (pid, key) = match (safe_plugin_id(&text(&args, "plugin_id")), safe_key(&text(&args, "key"))) {
        (Ok(pid), Ok(key)) => (pid, key),
        (Err(error), _) | (_, Err(error)) => return Ok(failed(error)),
    };
    let Some((store, entropy, Asked::One(at))) = ask(&api, Some(&pid)).await else {
        return forward(Arc::clone(&api), "plugin_cache_get", Route::Plugin, args).await;
    };
    Ok(match cache_get(store, &entropy, &at, &pid, &key).await {
        Ok(data) => json!({"ok": true, "data": data}),
        Err(error) => failed(error),
    })
}

async fn plugin_cache_set(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let (pid, key) = match (safe_plugin_id(&text(&args, "plugin_id")), safe_key(&text(&args, "key"))) {
        (Ok(pid), Ok(key)) => (pid, key),
        (Err(error), _) | (_, Err(error)) => return Ok(json!({"ok": false, "error": error})),
    };
    let Some((store, entropy, Asked::One(at))) = ask(&api, Some(&pid)).await else {
        return forward(Arc::clone(&api), "plugin_cache_set", Route::Plugin, args).await;
    };
    let data = args.get("data").filter(|d| d.is_object()).cloned().unwrap_or_else(|| json!({}));
    Ok(match cache_set(store, &entropy, &at, &pid, &key, &data).await {
        Ok(()) => json!({"ok": true}),
        Err(error) => json!({"ok": false, "error": error}),
    })
}

async fn plugin_cache_clear(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let pid = match safe_plugin_id(&text(&args, "plugin_id")) {
        Ok(pid) => pid,
        Err(error) => return Ok(json!({"ok": false, "error": error})),
    };
    let Some((store, _, Asked::One(at))) = ask(&api, Some(&pid)).await else {
        return forward(Arc::clone(&api), "plugin_cache_clear", Route::Plugin, args).await;
    };
    Ok(cache_clear(store, &at, &pid, &text(&args, "key")).await.unwrap_or_else(|error| json!({"ok": false, "error": error})))
}

async fn plugin_prefs_get_all(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let Some((store, entropy, Asked::Every(local, moved))) = ask(&api, None).await else {
        return forward(Arc::clone(&api), "plugin_prefs_get_all", Route::Shared, args).await;
    };
    Ok(match prefs_all_get(store, &entropy, &local, &moved).await {
        Ok(prefs) => json!({"ok": true, "prefs": prefs}),
        Err(error) => json!({"ok": false, "error": error, "prefs": {}}),
    })
}

/// One write of the prefs bag at a time (`_PREFS_LOCK`).
static PREFS_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn plugin_prefs_set(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let pid = match safe_plugin_id(&text(&args, "plugin_id")) {
        Ok(pid) => pid,
        Err(error) => return Ok(json!({"ok": false, "error": error})),
    };
    let _one = PREFS_LOCK.lock().await;
    // The bag first, then this plugin's place, as `prefs_all_set` reads them.
    let every = ask(&api, None).await;
    let one = ask(&api, Some(&pid)).await;
    let (Some((store, entropy, Asked::Every(local, moved))), Some((_, _, Asked::One(at)))) = (every, one) else {
        return forward(Arc::clone(&api), "plugin_prefs_set", Route::Plugin, args).await;
    };
    let prefs = args.get("prefs").and_then(Value::as_object).cloned().unwrap_or_default();
    Ok(set_prefs_in(store, &entropy, &local, &moved, &at, &pid, &prefs).await.unwrap_or_else(|error| json!({"ok": false, "error": error})))
}

/// `prefs_all_set` for one plugin: the bag read, its slot replaced, the slot written.
async fn set_prefs_in(store: &Store, entropy: &[u8], local: &Where, moved: &HashMap<String, Where>, at: &Where, plugin: &str, prefs: &Fields) -> Result<Value, String> {
    let bag = prefs_all_get(store, entropy, local, moved).await?;
    prefs_plugin_set(store, entropy, bag, at, plugin, prefs).await
}

/// The panel calls answered here in place of the sidecar's.
pub fn methods() -> HashMap<&'static str, Method> {
    macro_rules! table {
        ($($name:ident,)*) => {
            HashMap::from([$((stringify!($name), Method { run: |api, args| Box::pin($name(api, args)), reach: Reach::Anyone }),)*])
        };
    }
    table! { plugin_cache_get, plugin_cache_set, plugin_cache_clear, plugin_prefs_get_all, plugin_prefs_set, }
}

/// For the parity tests (`/__rs/plugins/host_cache/{function}`): the scope comes in as
/// `{account, scope, closed}`, `moved` as `{plugin: {scope, closed}}`.
pub async fn probe(store: &Store, data_dir: &std::path::Path, function: &str, body: &Value) -> Value {
    let answer = match account::entropy(store, data_dir).await {
        Ok((me, entropy)) if me.id == body["account"].as_str().unwrap_or_default() => run_probe(store, &entropy, function, body).await,
        _ => Err("the probe's account is not the signed-in one".to_string()),
    };
    match answer {
        Ok(result) => json!({"ok": true, "result": result}),
        Err(error) => json!({"ok": false, "error": error}),
    }
}

async fn run_probe(store: &Store, entropy: &[u8], function: &str, body: &Value) -> Result<Value, String> {
    let account = body["account"].as_str().unwrap_or_default().to_string();
    let at = where_of(body, &account);
    let moved: HashMap<String, Where> = body["moved"].as_object().map(|rows| rows.iter().map(|(pid, row)| (pid.clone(), where_of(row, &account))).collect()).unwrap_or_default();
    let text = |name: &str| body[name].as_str().unwrap_or_default().to_string();
    let pid = safe_plugin_id(&text("plugin_id"))?;
    match function {
        "cache_get" => cache_get(store, entropy, &at, &pid, &safe_key(&text("key"))?).await.map(Value::Object),
        "cache_set" => cache_set(store, entropy, &at, &pid, &safe_key(&text("key"))?, &body["data"]).await.map(|_| Value::Null),
        "cache_clear" => cache_clear(store, &at, &pid, &text("key")).await,
        "prefs_all_get" => prefs_all_get(store, entropy, &at, &moved).await.map(Value::Object),
        "prefs_plugin_set" => {
            let mine = moved.get(&pid).cloned().unwrap_or_else(|| at.clone());
            set_prefs_in(store, entropy, &at, &moved, &mine, &pid, &body["prefs"].as_object().cloned().unwrap_or_default()).await
        }
        _ => Err(format!("unknown function: {function}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_and_keys_are_cleaned_as_python_cleans_them() {
        assert_eq!(safe_plugin_id("  My-Plugin_1! ").unwrap(), "my-plugin_1");
        assert!(safe_plugin_id("!!").is_err());
        assert_eq!(safe_key(" Scottish Gaelic ").unwrap(), "Scottish_Gaelic");
        assert_eq!(safe_key("a//b..c").unwrap(), "a_b..c");
        assert_eq!(safe_key("._x_.").unwrap(), "x");
        assert!(safe_key("///").is_err());
        assert_eq!(safe_key(&"k".repeat(80)).unwrap().len(), 64);
    }

    #[test]
    fn prefs_keep_only_plain_values() {
        let slot = json!({"a": true, "b": 2, "c": "x", "d": null, "e": [1], "f": {}}).as_object().cloned().unwrap();
        assert_eq!(Value::Object(pref_slot(&slot, false)), json!({"a": true, "b": 2, "c": "x"}));
        assert_eq!(Value::Object(pref_slot(&slot, true)), json!({"a": true, "b": 2, "c": "x", "d": null}));
    }

    #[test]
    fn a_plain_or_unreadable_row_reads_as_python_reads_it() {
        assert_eq!(Value::Object(unseal(&json!({"x": 1}), false, b"local")), json!({"x": 1}));
        assert!(unseal(&json!("enc1:not-base64"), true, b"local").is_empty());
        assert!(unseal(&json!([1]), false, b"local").is_empty());
    }
}
