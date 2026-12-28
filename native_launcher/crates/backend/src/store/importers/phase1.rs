//! Phase 1 (`importers/phase1.py`): settings, secrets, recent projects, workspace state,
//! cache docs, plugin cache and prefs. Each reads its legacy file(s), writes the rows that
//! aren't there yet, checks what it wrote and moves the source under `legacy/<store>/`.
#![allow(clippy::disallowed_methods)] // every file call below runs inside `blocking`

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::LazyLock;

use serde_json::{json, Map, Value};

use super::{children, load, read_json, to_legacy, with_ext};
use crate::agent::providers::secrets::OsSeal;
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
    let mut values: Fields = data.into_iter().filter(|(k, v)| !api_key_field(k) && DEFAULTS.contains_key(k) && !v.is_null()).collect();
    values.extend(settings.load_fields().await?); // saved since: newer than the file
    settings.replace_all(values.clone(), DEFAULTS.clone()).await?;
    let non_default: Fields = values.into_iter().filter(|(k, v)| !DEFAULTS.get(k).is_some_and(|d| py_eq(d, v))).collect();
    if !py_eq(&Value::Object(settings.load_fields().await?), &Value::Object(non_default.clone())) {
        return Err(Error("settings import verification failed".into()));
    }
    to_legacy(root, path, "settings").await?;
    Ok(json!({"source": source, "found": true, "fields": non_default.len()}))
}

/// `secrets._deserialize_keys`: `UMCP`, version 1, then the sealed JSON of every key.
fn legacy_keys(os: OsSeal, data: &[u8]) -> Result<BTreeMap<String, String>> {
    if data.len() < 5 || &data[..4] != b"UMCP" || data[4] != 1 {
        return Err(Error("Invalid credentials file".into()));
    }
    let raw = os.unprotect(&data[5..])?;
    let Ok(Value::Object(parsed)) = serde_json::from_slice(&raw) else {
        return Err(Error("Invalid credentials payload".into()));
    };
    Ok(parsed.iter().filter(|(_, v)| truthy(v)).map(|(k, v)| (k.clone(), pystr(v))).collect())
}

/// A file that can't be read, or that nothing opens now (a locked keyring), is an error: the
/// import is not done, and the next start tries again.
pub async fn import_secrets(store: &Store, root: &Path) -> Result<Value> {
    let path = root.join("credentials.dat");
    let source = path.to_string_lossy().into_owned();
    let p = path.clone();
    let bytes = blocking(move || match std::fs::read(&p) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound || p.is_dir() => Ok(None),
        Err(e) => {
            eprintln!("reading credentials.dat failed: {e}");
            Err(Error("Ducky's old key file (credentials.dat) can't be read right now. Close what may be using it, then try again.".into()))
        }
    });
    let Some(bytes) = bytes.await? else {
        return Ok(json!({"source": source, "found": false}));
    };
    let os = OsSeal::of(store);
    let Some(keys) = blocking(move || os.open_or_never(|os| legacy_keys(os, &bytes))).await? else {
        return Ok(json!({"source": source, "found": true, "error": "unreadable; left in place"}));
    };
    // A key or login saved since is newer than the file's.
    let saved: Vec<String> = secrets::all_blobs(store).await?.into_iter().map(|(name, _)| name).collect();
    for (name, value) in keys.iter().filter(|(name, _)| !saved.contains(name)) {
        secrets::set_blob(store, name.clone(), seal::protect_secret(value)?).await?;
        let back = secrets::get_blob(store, name.clone()).await?.map(|blob| seal::unprotect_secret(&blob)).transpose()?;
        if back.as_ref() != Some(value) {
            return Err(Error("secrets import verification failed".into()));
        }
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
    let kept: Vec<(String, String)> = paths.iter().take(projects::MAX_RECENT as usize).map(|p| (project_slug(p), p.clone())).collect();
    projects::add_older(store, kept.clone()).await?;
    let known: Vec<String> = projects::kinds(store).await?.into_iter().map(|(slug, _)| slug).collect();
    if kept.iter().any(|(slug, _)| !known.contains(slug)) {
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
        // The launcher (`crates/bounds`) still keeps the windows' places in this file.
        if file != "window_bounds.json" {
            to_legacy(root, root.join(file), "workspace_state").await?;
        }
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
        for bad in [b"UMCP".as_slice(), b"XXXX\x01abc", b"UMCP\x02abc"] {
            assert!(legacy_keys(OsSeal::WORKS, bad).is_err());
        }
    }

    fn old_file(keys: &Value) -> Vec<u8> {
        [b"UMCP\x01".as_slice(), &seal::protect(keys.to_string().as_bytes(), Some(b"")).unwrap()].concat()
    }

    async fn done(store: &Store) -> bool {
        kv::meta_get(store, "imported:secrets".into()).await.unwrap().is_some()
    }

    /// The keyring is locked at the first start: the import waits, the start goes on, and who
    /// would make a new key for want of an old one hears why.
    #[tokio::test]
    async fn old_keys_that_do_not_open_now_come_in_at_a_later_start() {
        use crate::agent::providers::secrets::{set_key, stored_key, tests::{new_store, refuse}};
        let (root, store) = new_store("old-keys-locked");
        let file = root.join("credentials.dat");
        let bytes = old_file(&json!({"openai": "before", "remote_pc_key": "mine"}));
        std::fs::write(&file, &bytes).unwrap();
        refuse(&store, true);
        super::super::at_open(&store, &Settings::new(store.clone()), &root).await;
        assert!(!done(&store).await && std::fs::read(&file).unwrap() == bytes);
        assert!(stored_key(&store, "remote_pc_key").await.unwrap_err().0.contains("then try again."));
        assert!(secrets::all_blobs(&store).await.unwrap().is_empty());

        refuse(&store, false);
        set_key(&store, "openai", "since").await.unwrap();
        super::super::at_open(&store, &Settings::new(store.clone()), &root).await;
        assert!(done(&store).await && !file.exists());
        assert_eq!(stored_key(&store, "remote_pc_key").await.unwrap().as_deref(), Some("mine"));
        assert_eq!(stored_key(&store, "openai").await.unwrap().as_deref(), Some("since"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn an_old_key_file_another_program_holds_comes_in_at_the_next_try() {
        use crate::agent::providers::secrets::{stored_key, tests::new_store};
        let (root, store) = new_store("old-keys-held");
        let file = root.join("credentials.dat");
        std::fs::write(&file, old_file(&json!({"openai": "before"}))).unwrap();
        #[cfg(windows)]
        let held = std::os::windows::fs::OpenOptionsExt::share_mode(std::fs::OpenOptions::new().read(true), 0).open(&file).unwrap();
        #[cfg(unix)]
        let mode = |bits| std::fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(bits)).unwrap();
        #[cfg(unix)]
        mode(0o000);
        let why = super::super::ensure(&store, &root, "secrets").await.unwrap_err();
        assert!(why.0.contains("then try again.") && !done(&store).await, "{why}");
        #[cfg(windows)]
        drop(held);
        #[cfg(unix)]
        mode(0o600);
        // No restart needed: who asks for a key that isn't there tries the import again.
        assert_eq!(stored_key(&store, "openai").await.unwrap().as_deref(), Some("before"));
        assert!(done(&store).await);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn an_old_key_file_of_another_user_is_left_in_place_for_good() {
        use crate::agent::providers::secrets::tests::{new_store, ANOTHER_USERS};
        let (root, store) = new_store("old-keys-copied");
        std::fs::write(root.join("credentials.dat"), ANOTHER_USERS).unwrap();
        let report = super::super::ensure(&store, &root, "secrets").await.unwrap().unwrap();
        assert_eq!(report["error"], "unreadable; left in place");
        assert!(done(&store).await && std::fs::read(root.join("credentials.dat")).unwrap() == ANOTHER_USERS);
        let _ = std::fs::remove_dir_all(root);
    }

    /// Someone who already worked in the new app while their old files waited: what they saved
    /// there is newer and stays, the files fill the rest.
    #[tokio::test]
    async fn old_files_only_fill_what_was_not_saved_since() {
        let root = std::env::temp_dir().join(format!("ducky-old-fill-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&root).unwrap();
        crate::store::migrate::ensure(&root.join("ducky.db")).unwrap();
        let store = Store::open(&root.join("ducky.db")).unwrap();
        let settings = Settings::new(store.clone());
        secrets::set_blob(&store, "openai".into(), seal::protect_secret("since").unwrap()).await.unwrap();
        settings.save_fields(Fields::from_iter([("appearance_skin_id".to_string(), json!("glass"))]), DEFAULTS.clone(), None).await.unwrap();
        let open = projects::Open { slug: project_slug("C:/New"), path: "C:/New".into(), name: String::new(), when: Some(2000.0), kind: "folder".into() };
        projects::touch(&store, open).await.unwrap();
        projects::forget(&store, project_slug("C:/Removed"), "C:/Removed".into()).await.unwrap();

        let old = json!({"openai": "before", "anthropic": "before"}).to_string();
        std::fs::write(root.join("credentials.dat"), [b"UMCP\x01".as_slice(), &seal::protect(old.as_bytes(), Some(b"")).unwrap()].concat()).unwrap();
        std::fs::write(root.join("panel_settings.json"), r#"{"appearance_skin_id": "plain", "terminals_enabled": false}"#).unwrap();
        std::fs::write(root.join("recent_projects.json"), r#"{"projects": ["C:/Old", "C:/New", "C:/Removed"]}"#).unwrap();
        import_secrets(&store, &root).await.unwrap();
        import_settings(&settings, &root).await.unwrap();
        import_recent_projects(&store, &root).await.unwrap();

        let mut keys = Vec::new();
        for (name, blob) in secrets::all_blobs(&store).await.unwrap() {
            keys.push((name, seal::unprotect_secret(&blob).unwrap()));
        }
        assert_eq!(keys, [("anthropic".to_string(), "before".to_string()), ("openai".to_string(), "since".to_string())]);
        let fields = settings.load_fields().await.unwrap();
        assert_eq!((&fields["appearance_skin_id"], &fields["terminals_enabled"]), (&json!("glass"), &json!(false)));
        assert_eq!(projects::recent_paths(&store, 20).await.unwrap(), ["C:/New", "C:/Old"], "a removed project stays removed");
        for gone in ["credentials.dat", "panel_settings.json", "recent_projects.json"] {
            assert!(!root.join(gone).exists(), "{gone} was parked");
        }
        let _ = std::fs::remove_dir_all(root);
    }
}
