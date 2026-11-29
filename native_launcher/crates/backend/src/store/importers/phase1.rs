//! Phase 1 (`importers/phase1.py`): settings, secrets, recent projects, workspace state,
//! cache docs, plugin cache and prefs. Each reads its legacy file(s), writes rows, checks
//! what it wrote and moves the source under `legacy/<store>/`.
#![allow(clippy::disallowed_methods)] // every file call below runs inside `blocking`

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::LazyLock;

use serde_json::{json, Map, Value};

use super::{children, load, read_json, to_legacy, with_ext};
use crate::api::project_paths::project_slug;
use crate::store::plugin_kv::{self, Owner, PREFS_KEY, UNCLAIMED};
use crate::store::pyjson::{py_eq, pystr, truthy};
use crate::store::settings::{Fields, Settings};
use crate::store::{blocking, kv, projects, seal, secrets, Error, Result, Store};

/// `PanelSettings().to_json_dict()`: every known field and its default.
static DEFAULTS: LazyLock<Fields> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../../../../../ducky_app/frontend/settings_defaults.json")).expect("settings_defaults.json")
});

/// `secrets.reject_api_key_fields`: a key never rides in the settings file.
fn api_key_field(name: &str) -> bool {
    ["anthropic_api_key", "openai_api_key", "google_api_key", "api_key", "gemini_api_key"].contains(&name) || name.ends_with("_api_key")
}

pub async fn import_settings(settings: &Settings, root: &Path) -> Result<Value> {
    let path = root.join("panel_settings.json");
    let source = path.to_string_lossy().into_owned();
    let Some(Value::Object(data)) = load(path.clone()).await? else {
        return Ok(json!({"source": source, "found": false}));
    };
    let values: Fields = data.into_iter().filter(|(k, v)| !api_key_field(k) && DEFAULTS.contains_key(k) && !v.is_null()).collect();
    settings.replace_all(values.clone(), DEFAULTS.clone()).await?;
    let non_default: Fields = values.into_iter().filter(|(k, v)| !DEFAULTS.get(k).is_some_and(|d| py_eq(d, v))).collect();
    if !py_eq(&Value::Object(settings.load_fields().await?), &Value::Object(non_default.clone())) {
        return Err(Error("settings import verification failed".into()));
    }
    to_legacy(root, path, "settings").await?;
    Ok(json!({"source": source, "found": true, "fields": non_default.len()}))
}

/// `secrets._deserialize_keys`: `UMCP`, version 1, then the sealed JSON of every key.
fn legacy_keys(data: &[u8]) -> Result<BTreeMap<String, String>> {
    if data.len() < 5 || &data[..4] != b"UMCP" || data[4] != 1 {
        return Err(Error("Invalid credentials file".into()));
    }
    let raw = seal::unprotect(&data[5..], Some(b""))?;
    let Ok(Value::Object(parsed)) = serde_json::from_slice(&raw) else {
        return Err(Error("Invalid credentials payload".into()));
    };
    Ok(parsed.iter().filter(|(_, v)| truthy(v)).map(|(k, v)| (k.clone(), pystr(v))).collect())
}

pub async fn import_secrets(store: &Store, root: &Path) -> Result<Value> {
    let path = root.join("credentials.dat");
    let source = path.to_string_lossy().into_owned();
    let p = path.clone();
    let Some(bytes) = blocking(move || Ok(p.is_file().then(|| std::fs::read(&p).ok()).flatten())).await? else {
        return Ok(json!({"source": source, "found": false}));
    };
    let Ok(keys) = legacy_keys(&bytes) else {
        return Ok(json!({"source": source, "found": true, "error": "unreadable; left in place"}));
    };
    let blobs = keys.iter().map(|(name, value)| Ok((name.clone(), seal::protect_secret(value)?))).collect::<Result<Vec<_>>>()?;
    secrets::replace_all(store, blobs).await?;
    let back = secrets::all_blobs(store).await?.into_iter().map(|(name, blob)| Ok((name, seal::unprotect_secret(&blob)?))).collect::<Result<BTreeMap<_, _>>>()?;
    if back != keys {
        return Err(Error("secrets import verification failed".into()));
    }
    to_legacy(root, path, "secrets").await?;
    Ok(json!({"source": source, "found": true, "names": keys.keys().collect::<Vec<_>>()}))
}

pub async fn import_recent_projects(store: &Store, root: &Path) -> Result<Value> {
    let path = root.join("recent_projects.json");
    let source = path.to_string_lossy().into_owned();
    let raw = match load(path.clone()).await? {
        Some(Value::Object(data)) => data.get("projects").cloned(),
        other => other,
    };
    let Some(Value::Array(raw)) = raw else {
        return Ok(json!({"source": source, "found": false}));
    };
    let mut paths: Vec<String> = Vec::new();
    for item in raw {
        // Python checks the unstripped text against the stripped ones it kept.
        if let Value::String(item) = item {
            if !item.trim().is_empty() && !paths.contains(&item) {
                paths.push(item.trim().to_string());
            }
        }
    }
    let kept: Vec<String> = paths.iter().take(projects::MAX_RECENT as usize).cloned().collect();
    projects::replace_recent(store, kept.iter().map(|p| (project_slug(p), p.clone())).collect()).await?;
    if projects::recent_paths(store, projects::MAX_RECENT).await? != kept {
        return Err(Error("recent projects import verification failed".into()));
    }
    to_legacy(root, path, "projects").await?;
    Ok(json!({"source": source, "found": true, "count": paths.len()}))
}

pub async fn import_workspace_state(store: &Store, root: &Path) -> Result<Value> {
    let mut report = json!({"bounds": 0, "dock": 0, "editor": 0});
    for (file, prefix) in [("window_bounds.json", "bounds"), ("workspace_dock.json", "dock")] {
        let Some(Value::Object(doc)) = load(root.join(file)).await? else { continue };
        for (key, value) in doc {
            if value.is_object() {
                kv::set_doc(store, "workspace_state", format!("{prefix}:{key}"), value).await?;
                report[prefix] = json!(report[prefix].as_i64().unwrap_or(0) + 1);
            }
        }
        to_legacy(root, root.join(file), "workspace_state").await?;
    }
    let ws_root = root.join("workspace").join("projects");
    let editors = blocking(move || {
        Ok(ws_root.is_dir().then(|| {
            let docs = children(&ws_root).into_iter().filter(|child| child.is_dir());
            docs.filter_map(|child| match read_json(&child.join("editor.json")) {
                Some(doc @ Value::Object(_)) => Some((child.file_name().unwrap_or_default().to_string_lossy().into_owned(), doc)),
                _ => None,
            })
            .collect::<Vec<_>>()
        }))
    })
    .await?;
    if let Some(editors) = editors {
        for (name, doc) in editors {
            kv::set_doc(store, "workspace_state", format!("editor:{name}"), doc).await?;
            report["editor"] = json!(report["editor"].as_i64().unwrap_or(0) + 1);
        }
        to_legacy(root, root.join("workspace"), "workspace_state").await?;
    }
    Ok(report)
}

pub async fn import_cache_docs(store: &Store, root: &Path) -> Result<Value> {
    let mut report = Map::new();
    for (name, key) in [("models_cache.json", "models_cache"), ("mcp_command_manifest.json", "mcp_command_manifest")] {
        if let Some(doc @ Value::Object(_)) = load(root.join(name)).await? {
            kv::set_doc(store, "cache_docs", key.into(), doc).await?;
            report.insert(key.into(), json!(true));
            to_legacy(root, root.join(name), "cache_docs").await?;
        }
    }
    Ok(Value::Object(report))
}

/// Legacy files have no account: the first account to open plugin data claims them.
fn unclaimed(plugin_id: &str) -> Owner {
    Owner { account: UNCLAIMED.into(), scope: "personal".into(), plugin_id: plugin_id.into() }
}

pub async fn import_plugin_kv(store: &Store, root: &Path) -> Result<Value> {
    let mut report = json!({"cache_docs": 0, "prefs": 0});
    let cache_root = root.join("uefn_plugin_cache");
    let dir = cache_root.clone();
    let docs = blocking(move || {
        Ok(dir.is_dir().then(|| {
            let mut out = Vec::new();
            for plugin_dir in children(&dir).into_iter().filter(|p| p.is_dir()) {
                let plugin = plugin_dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
                for file in with_ext(&plugin_dir, "json") {
                    if let Some(doc @ Value::Object(_)) = read_json(&file) {
                        out.push((plugin.clone(), super::stem(&file), doc));
                    }
                }
            }
            out
        }))
    })
    .await?;
    if let Some(docs) = docs {
        for (plugin, key, doc) in docs {
            plugin_kv::set(store, unclaimed(&plugin), key, doc, None).await?;
            report["cache_docs"] = json!(report["cache_docs"].as_i64().unwrap_or(0) + 1);
        }
        to_legacy(root, cache_root, "plugin_kv").await?;
    }
    if let Some(Value::Object(prefs)) = load(root.join("uefn_plugin_prefs").join("all.json")).await? {
        for (pid, slot) in prefs {
            if slot.is_object() {
                // Plain until the claiming account's first unlock seals it.
                plugin_kv::set(store, unclaimed(&pid), PREFS_KEY.into(), slot, None).await?;
                report["prefs"] = json!(report["prefs"].as_i64().unwrap_or(0) + 1);
            }
        }
        to_legacy(root, root.join("uefn_plugin_prefs"), "plugin_kv").await?;
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_keys_never_count_as_settings() {
        assert!(api_key_field("api_key") && api_key_field("my_api_key") && !api_key_field("api_keys_hint"));
    }

    #[test]
    fn legacy_credentials_need_the_header() {
        assert!(legacy_keys(b"UMCP").is_err());
        assert!(legacy_keys(b"XXXX\x01abc").is_err());
        assert!(legacy_keys(b"UMCP\x02abc").is_err());
    }
}
