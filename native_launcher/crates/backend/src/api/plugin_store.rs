//! The Store tab's reads (`panel_api_store.py`): the plugins installed on this PC, the
//! catalog and a Store item's version notes.
//!
//! Install, update and remove are `plugins::tools`'s: the plugin host does the
//! download (`duckyos_store_download`) and the uninstall (`uninstall_uefn_plugin`).

#[path = "plugin_store_catalog.rs"]
mod catalog;
pub(super) mod installed;

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Map, Value};

use super::settings::load;
use super::site::{collect, Collect};
use super::Api;
use crate::store::kv;
use crate::store::pyjson::{py_eq, pystr, truthy};

type Fields = Map<String, Value>;

/// `str(value or "").strip()`.
fn stripped(value: Option<&Value>) -> String {
    value.filter(|value| truthy(value)).map(pystr).unwrap_or_default().trim().to_string()
}

/// The installed desktop plugins. A workflow pack's nodes and templates are counted, not
/// listed: they were most of the answer and the Store tab never reads them.
pub async fn list_uefn_plugins(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    let settings = match load(&api).await {
        Ok(settings) => settings,
        Err(error) => return Ok(json!({"ok": false, "error": error, "plugins": []})),
    };
    let (enabled, trusted) = (settings.get("enabled_uefn_plugins").clone(), settings.get("trusted_local_uefn_plugins").clone());
    let root = api.repos.data_dir().join("uefn_plugins");
    let mut plugins = tokio::task::spawn_blocking(move || installed::list(&root, &enabled, &trusted)).await.map_err(|stopped| stopped.to_string())?;
    for row in &mut plugins {
        if let Some(Value::Object(packs)) = row["contributes"].get_mut("automations") {
            for rows in packs.values_mut() {
                match rows {
                    Value::Array(list) => *rows = list.len().into(),
                    Value::Object(named) => *rows = named.len().into(),
                    _ => {}
                }
            }
        }
    }
    Ok(json!({"ok": true, "plugins": plugins}))
}

/// A Store item's public version notes (`store_item_versions`). The site is asked only
/// when there is no copy here or `latest_version` is not the copy's; offline answers the copy.
pub async fn duckyos_store_versions(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let (slug, want) = (stripped(args.get("slug")), stripped(args.get("latest_version")));
    if slug.is_empty() {
        return Ok(json!({"ok": false, "error": "slug required", "code": "bad_request", "versions": []}));
    }
    // The copy is a cache: a store that can't be read or written only means asking again.
    let (store, key) = (api.repos.store().await.ok(), format!("patch_notes:item:{slug}"));
    let kept = match store {
        Some(store) => kv::get_doc(store, "cache_docs", key.clone()).await.ok().flatten(),
        None => None,
    };
    let cached = kept.as_ref().filter(|doc| doc["versions"].is_array()).map(|doc| (stripped_version(doc), &doc["versions"]));
    if let Some((version, versions)) = &cached {
        if want.is_empty() || *version == want {
            return Ok(json!({"ok": true, "slug": slug, "versions": versions, "cached": true}));
        }
    }
    let ask = Collect {
        plugin: "uefn-ducky-store",
        event: "item-versions",
        unavailable_code: "store_unavailable",
        error_code: "store_error",
        allow_anonymous: true,
        timeout: Duration::from_secs(20),
        retries: 0,
    };
    let payload = match collect(&api, ask, &json!({"slug": slug})).await {
        Ok(payload) => payload,
        Err(refused) => {
            return Ok(match cached {
                Some((_, versions)) => json!({"ok": true, "slug": slug, "versions": versions, "cached": true, "error": refused.message, "code": refused.code}),
                None => json!({"ok": false, "error": refused.message, "code": refused.code, "versions": []}),
            })
        }
    };
    let rows = payload.get("versions").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    let note = |row: &Value| {
        let (version, created) = (stripped(row.get("version")), stripped(row.get("created_at")));
        let created = if created.is_empty() { Value::Null } else { created.into() };
        (row.is_object() && !version.is_empty()).then(|| json!({"version": version, "changelog": stripped(row.get("changelog")), "created_at": created}))
    };
    let versions: Vec<Value> = rows.iter().filter_map(note).collect();
    let newest = versions.first().map(|row| pystr(&row["version"])).unwrap_or_default();
    let doc = json!({"version": if want.is_empty() { newest } else { want }, "versions": versions});
    // The check runs every 10 minutes per window and nearly always gets the same notes.
    if let Some(store) = store.filter(|_| !kept.as_ref().is_some_and(|kept| py_eq(kept, &doc))) {
        let _ = kv::set_doc(store, "cache_docs", key, doc.clone()).await;
    }
    Ok(json!({"ok": true, "slug": slug, "versions": doc["versions"]}))
}

/// Who this PC is signed in as (`account_key`), `""` signed out or unreadable.
async fn account_now(api: &Api) -> String {
    let Ok(store) = api.repos.store().await else { return String::new() };
    crate::store::account::login(store).await.map(|login| crate::store::account::key_of(&login)).unwrap_or_default()
}

/// The catalog with its `etag`. A caller passing the etag of the copy it holds gets
/// `{ok, unchanged, etag, account}` while nothing changed: the catalog carries every icon.
pub async fn duckyos_store_catalog(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let since = args.get("etag").filter(|etag| truthy(etag)).map(pystr).unwrap_or_default();
    let account = account_now(&api).await;
    let settings = load(&api).await.ok();
    let setting = |name: &str| settings.as_ref().map(|settings| settings.get(name).clone()).unwrap_or_default();
    let (enabled, trusted) = (setting("enabled_uefn_plugins"), setting("trusted_local_uefn_plugins"));
    let denied_packs = setting("default_disabled_packs").as_array().map(|ids| ids.iter().map(pystr).collect()).unwrap_or_default();
    let root = api.repos.data_dir().join("uefn_plugins");
    let plugins = tokio::task::spawn_blocking(move || installed::list(&root, &enabled, &trusted)).await.unwrap_or_default();
    let pass = crate::search::indexer::pass(&api.repos).await;
    let mut result = catalog::store_catalog(&api, &account, catalog::Local { plugins, pass, denied_packs }).await;
    let now = account_now(&api).await;
    if now != account {
        // Signed in or out mid-fetch: this copy is the previous account's.
        result = json!({"ok": false, "error": "Account changed", "code": "account_changed", "items": []});
    }
    let result = catalog::kept(&api, result, &now).await;
    if !result.is_object() || result.get("ok") == Some(&Value::Bool(false)) {
        return Ok(result);
    }
    let mut tagged = result;
    tagged["etag"] = Value::Null;
    let etag = crate::plugins::reply_etag(&crate::plugins::encode_reply(&tagged));
    if !since.is_empty() && since == etag {
        return Ok(json!({"ok": true, "unchanged": true, "etag": etag, "account": tagged["account"]}));
    }
    tagged["etag"] = etag.into();
    Ok(tagged)
}

/// `str(doc.get("version") or "")` of a kept copy.
fn stripped_version(doc: &Value) -> String {
    if truthy(&doc["version"]) {
        pystr(&doc["version"])
    } else {
        String::new()
    }
}
