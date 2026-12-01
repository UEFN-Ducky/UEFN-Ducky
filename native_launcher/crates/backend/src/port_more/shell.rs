//! The panel's "show it to me" calls that are not window calls: a data folder or a project
//! path in the file manager, the download page, a Windows Settings page, an asset in UEFN;
//! and the open project's header row, the import drop target, the first-run question.
//!
//! Openers go through `panel_rest::os::launch`, which records instead of running under the
//! tests (`/__rs/os/opened`), so parity compares what would have opened.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::{json, Value};

use super::{project_root, text, Fields, Out};
use crate::api::chats::tools::flavor;
use crate::api::file_kinds::file_name;
use crate::api::project_paths::{documents_dir, island_mount_name, normalize, project_slug, under, UEFN};
use crate::files::paths::pyrepr;
use crate::api::Api;
use crate::bridge::listener::listener;
use crate::panel_rest::os::{explorer_argv, launch};

/// `os.startfile(folder)` after `mkdir(parents=True, exist_ok=True)`.
#[allow(clippy::disallowed_methods)] // run by spawn_blocking
fn open_folder(folder: PathBuf) {
    let _ = std::fs::create_dir_all(&folder);
    let opener = if cfg!(windows) { "explorer" } else if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    launch(vec![opener.into(), folder.to_string_lossy().into_owned()], None);
}

/// `open_path_in_explorer`: a file selected in its folder, a folder opened, nothing when gone.
fn reveal(path: &str) {
    if let Some(argv) = explorer_argv(path) {
        launch(argv, None);
    }
}

async fn blocking(work: impl FnOnce() + Send + 'static) -> Out {
    tokio::task::spawn_blocking(work).await.map_err(|e| e.to_string())?;
    Ok(Value::Null)
}

pub(super) async fn open_appdata(api: Arc<Api>, _args: Fields) -> Out {
    let dir = api.repos.data_dir().to_path_buf();
    blocking(move || open_folder(dir)).await
}

pub(super) async fn open_custom_duckies_folder(api: Arc<Api>, _args: Fields) -> Out {
    let dir = api.repos.data_dir().join("duckies");
    blocking(move || open_folder(dir)).await
}

pub(super) async fn open_skill_pack_folder(api: Arc<Api>, args: Fields) -> Out {
    let dir = api.repos.data_dir().join("skill_packs").join(text(&args, "pack_id"));
    blocking(move || open_folder(dir)).await
}

pub(super) async fn open_uefn_plugins_folder(api: Arc<Api>, _args: Fields) -> Out {
    let dir = api.repos.data_dir().join("uefn_plugins");
    blocking(move || {
        #[allow(clippy::disallowed_methods)] // on the blocking thread
        let _ = std::fs::create_dir_all(&dir);
        reveal(&dir.to_string_lossy());
    })
    .await
}

/// The folder that holds `mcp.json`, the file selected in it on Windows.
/// ponytail: Python seeds `mcp.json` first; Rust keeps the servers in ducky.db, so a
/// missing file just opens the folder.
pub(super) async fn open_mcp_plugins_folder(api: Arc<Api>, _args: Fields) -> Out {
    let dir = api.repos.data_dir().to_path_buf();
    blocking(move || {
        let config = dir.join("mcp.json");
        if cfg!(windows) && config.is_file() {
            launch(vec!["explorer".into(), "/select,".into(), config.to_string_lossy().into_owned()], None);
        } else {
            open_folder(dir);
        }
    })
    .await
}

pub(super) async fn open_project_path_in_explorer(api: Arc<Api>, args: Fields) -> Out {
    let path = crate::api::project_files::resolve_file_path(&api, text(&args, "relative_path")).await?;
    blocking(move || reveal(&path.to_string_lossy())).await
}

/// `open_project_file`: a file in the open project (or an `abs:` workspace file) with its
/// default program.
pub(super) async fn open_project_file(api: Arc<Api>, args: Fields) -> Out {
    let rel = text(&args, "relative_path");
    let target = crate::api::project_files::resolve_file_path(&api, rel.clone()).await?;
    let root = project_root(&api).await;
    let abs = rel.trim().replace('\\', "/").to_lowercase().starts_with("abs:");
    tokio::task::spawn_blocking(move || {
        if !abs && (root.trim().is_empty() || !under(&target, Path::new(&root))) {
            return Err(format!("Path is outside the project: {}", pyrepr(&rel)));
        }
        if !target.is_file() {
            return Err(format!("Not a file: {rel}"));
        }
        let opener = if cfg!(windows) { "explorer" } else if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
        launch(vec![opener.into(), target.to_string_lossy().into_owned()], None);
        Ok(Value::Null)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// `webbrowser.open(download_page_url())`.
pub(super) async fn open_download_page(api: Arc<Api>, _args: Fields) -> Out {
    let base = crate::api::site::resolve_base_url(&api).await.map_err(|e| e.message)?;
    let url = format!("{}/download", base.trim_end_matches('/'));
    let argv: Vec<String> = if cfg!(windows) {
        vec!["rundll32".into(), "url.dll,FileProtocolHandler".into(), url]
    } else if cfg!(target_os = "macos") {
        vec!["open".into(), url]
    } else {
        vec!["xdg-open".into(), url]
    };
    blocking(move || {
        launch(argv, None);
    })
    .await
}

/// Reveal a Content asset in UEFN's Content Browser, under the island's content root.
pub(super) async fn open_asset_in_uefn(_api: Arc<Api>, args: Fields) -> Out {
    let package = crate::files::editor::content_package_rel(&text(&args, "relative_path"));
    let mut asset_path = format!("/Game/{package}");
    let info = match listener().send("", "get_project_info", &json!({}), 4.0).await {
        Ok(info) => info,
        Err(e) => return Ok(json!({"ok": false, "error": e.message(), "asset_path": asset_path})),
    };
    let root = info["content_root"].as_str().unwrap_or_default().trim().trim_end_matches('/').to_string();
    if !root.is_empty() {
        asset_path = format!("{root}/{package}");
    }
    let res = match listener().send("", "open_asset_in_uefn", &json!({"asset_path": asset_path}), 15.0).await {
        Ok(res) => res,
        Err(e) => return Ok(json!({"ok": false, "error": e.message(), "asset_path": asset_path})),
    };
    let (ok, opened) = match res.as_object() {
        Some(map) => (map.get("success").is_none_or(crate::store::pyjson::truthy), json!(map.get("opened").is_some_and(crate::store::pyjson::truthy))),
        None => (true, Value::Null),
    };
    Ok(json!({"ok": ok, "asset_path": asset_path, "opened": opened}))
}

/// `get_panel_project_info`: the open project's header row.
pub(super) async fn get_project_info(api: Arc<Api>, _args: Fields) -> Out {
    let (_settings, mut known) = crate::api::project_files::known(&api).await?;
    let root = normalize(&project_root(&api).await);
    tokio::task::spawn_blocking(move || {
        known.documents = documents_dir();
        let kind = known.kind(&root);
        let name = if root.trim().is_empty() { "No project".to_string() } else { Some(file_name(&root)).filter(|n| !n.is_empty()).unwrap_or_else(|| root.clone()) };
        let mount = if !root.is_empty() && kind == UEFN { island_mount_name(Path::new(&root)) } else { String::new() };
        json!({
            "path": root, "name": name, "slug": project_slug(&root), "kind": kind,
            "content_root": if kind == UEFN { "Content" } else { "." }, "mount": mount, "flavor": flavor(&known, &root),
        })
    })
    .await
    .map_err(|e| e.to_string())
}

/// The folder an OS file drag is over in the sidebar ("" = none).
static DROP_TARGET: Mutex<String> = Mutex::new(String::new());

pub(super) async fn set_import_drop_target(_api: Arc<Api>, args: Fields) -> Out {
    *DROP_TARGET.lock().unwrap_or_else(PoisonError::into_inner) = text(&args, "dest_parent_relative").trim().to_string();
    Ok(Value::Null)
}

pub(super) async fn read_import_drop_target(_api: Arc<Api>, _args: Fields) -> Out {
    Ok(json!(*DROP_TARGET.lock().unwrap_or_else(PoisonError::into_inner)))
}

/// `starter_llm_onboard_pending`: a seeded install is done; a used one is grandfathered
/// (and saved as seeded by `fresh_install`); a fresh one is pending.
pub(super) async fn starter_llm_onboard_pending(api: Arc<Api>, _args: Fields) -> Out {
    let seeded = crate::api::settings::load(&api).await.map(|s| crate::store::pyjson::truthy(s.get("starter_llm_gateways_seeded"))).unwrap_or(false);
    if seeded {
        return Ok(json!({"ok": true, "pending": false}));
    }
    if !crate::api::app_info::fresh_install(&api).await {
        return Ok(json!({"ok": true, "pending": false, "grandfathered": true}));
    }
    Ok(json!({"ok": true, "pending": true}))
}
