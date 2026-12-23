//! Workflow panel methods that were still Python-only (`panel_api_automations.py`), and the
//! scheduler's start. The spaces provider's answers and a space's sync rounds come from the
//! plugin host ([`store::host_call`]); everything else happens here.

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::Path;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Map, Value};

use sha2::{Digest, Sha256};

use crate::api::settings::failed;
use crate::api::{Api, Method, Reach};
use crate::port_window::pick::{self, ALL_FILES};
use crate::store::account::{self, LOCAL as SIGNED_OUT, LOCKED};
use crate::store::plugin_data::{self, Item, Write};
use crate::store::pyjson::{dumps, truthy};
use crate::store::{automations, seal, workflows as runtime, Store};
use crate::workflows::graph::text;
use crate::workflows::nodes::files::{file_ref, kind_of, with_url};
use crate::workflows::store::{self, refused, DOC_PLUGIN, FOLDERS_KEY, NO_PERMISSION};
use crate::workflows::{bundles, scheduler};

type Fields = Map<String, Value>;

const LOCKED_REASON: &str = "Waiting for your account's data key. Read-only until you're back online.";
const DOC_FIELDS: [&str; 8] = ["id", "name", "description", "enabled", "folder", "graph", "updated", "created_by"];
const FOLDERS_MAX: usize = 2000;

/// The methods, by their `api_contract.json` names.
pub fn methods() -> HashMap<&'static str, Method> {
    macro_rules! table {
        ($($name:literal => $function:ident,)*) => {
            HashMap::from([$(($name, Method { run: |api, args| Box::pin($function(api, args)), reach: Reach::Anyone }),)*])
        };
    }
    table! {
        "workflow_owners" => workflow_owners,
        "workflow_sync" => workflow_sync,
        "import_local_workflows" => import_local_workflows,
        "copy_workflow_folder" => copy_workflow_folder,
        "pick_workflow_files" => pick_workflow_files,
        "pick_workflow_folder" => pick_workflow_folder,
    }
}

/// Under the parity tests only: `/__rs/automations/tick` runs one scheduler tick now.
pub fn routes(api: Arc<Api>) -> Router {
    if std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_none() {
        return Router::new();
    }
    Router::new().route(
        "/__rs/automations/{what}",
        post(move |Path(what): Path<String>, Json(_body): Json<Value>| {
            let api = api.clone();
            async move {
                Json(match what.as_str() {
                    "tick" => scheduler::tick(&api).await.map_or_else(|why| json!({"error": why}), |started| json!({"started": started})),
                    _ => json!({"error": format!("no probe {what}")}),
                })
            }
        }),
    )
}

fn answer(outcome: Result<Value, String>) -> Result<Value, String> {
    outcome.or_else(refused)
}

/// `owned.local_import_count`: workflows made while signed out, offered to the account.
async fn local_import_count(api: &Api, account: &str) -> Result<usize, String> {
    if account == SIGNED_OUT {
        return Ok(0);
    }
    let under = Item { account: SIGNED_OUT.into(), scope: "personal".into(), plugin: DOC_PLUGIN.into(), kind: "doc".into(), key: String::new() };
    let rows = plugin_data::rows(store::store(api).await?, under, false).await.map_err(|e| e.to_string())?;
    Ok(rows.iter().filter(|row| text(row.get("key")) != FOLDERS_KEY).count())
}

/// What the spaces provider says about workflow owners (`workflow_spaces` in the plugin
/// host). With no host running no provider is loaded: spaces off, its default labels.
async fn provider_info(refresh: bool) -> Value {
    store::host_call("workflow_spaces", json!({"refresh": refresh}))
        .await
        .unwrap_or_else(|_| json!({"enabled": false, "kindLabel": "space", "pausedLabel": "Paused", "refusals": {}, "resetContents": {}}))
}

/// `shared.owners` / `refresh_spaces`: Local, then each shared space with its folders,
/// its sync line and its web page.
async fn workflow_owners(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    answer(
        async {
            let info = provider_info(args.get("refresh").is_some_and(truthy)).await;
            let s = store::store(&api).await?;
            let scope = store::scope(&api).await?;
            let mut owners = Vec::new();
            for owner in store::owners(&api).await? {
                let mut view = owner.owner();
                let id = text(view.get("id"));
                view["folders"] = json!(store::folders_of(&api, &id, &[]).await?);
                if view["kind"] == "shared" {
                    let refusal = text(info["refusals"].get(id.as_str()));
                    if view["reason"] == NO_PERMISSION && !refusal.is_empty() {
                        view["reason"] = json!(refusal);
                    }
                    (view["kindLabel"], view["pausedLabel"]) = (info["kindLabel"].clone(), info["pausedLabel"].clone());
                    let sync = plugin_data::sync_get(s, owner.account.clone(), id.clone()).await.map_err(failed)?;
                    let at = sync.get("synced_at").and_then(Value::as_f64).unwrap_or(0.0);
                    view["sync"] = json!({
                        "state": view["state"],
                        "error": text(sync.get("error")),
                        "syncedAt": if at > 0.0 { json!(at) } else { Value::Null },
                        "pending": plugin_data::count_dirty(s, owner.account.clone(), id.clone(), None).await.map_err(failed)?,
                        "members": sync.get("members").and_then(Value::as_i64).unwrap_or(0),
                    });
                    view["slug"] = json!(runtime::web_slug(s, owner.account.clone(), id.clone()).await.map_err(failed)?);
                    if view["state"] == "reset" {
                        view["resetContents"] = info["resetContents"].get(id.as_str()).cloned().unwrap_or_else(|| json!([]));
                    }
                }
                owners.push(view);
            }
            let count = local_import_count(&api, &scope.account).await?;
            Ok(json!({"ok": true, "owners": owners, "signedIn": scope.account != SIGNED_OUT, "spacesEnabled": truthy(&info["enabled"]), "kindLabel": info["kindLabel"], "localImport": count}))
        }
        .await,
    )
}

/// `shared.sync`: one round per listed space. A named space (Save, Update online) runs now
/// and queues that space's workflows first, so a saved copy goes up even when an earlier
/// round had given up on it; otherwise the rounds run in the background.
async fn workflow_sync(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    answer(
        async {
            let s = store::store(&api).await?;
            let mut targets: Vec<(String, String)> = store::owners(&api).await?.iter().filter(|o| o.owner()["kind"] == "shared").map(|o| (o.account.clone(), text(o.owner().get("id")))).collect();
            let want = text(args.get("space_id")).trim().to_string();
            if !want.is_empty() {
                targets.retain(|(_, space)| *space == want);
                if targets.is_empty() {
                    return Ok(json!({"ok": false, "started": false, "error": "That space isn't on this PC."}));
                }
            }
            if targets.is_empty() {
                return Ok(json!({"ok": true, "started": false}));
            }
            if want.is_empty() && !args.get("upload").is_some_and(truthy) {
                let (api, force) = (api.clone(), args.get("force").is_some_and(truthy));
                let spaces: Vec<String> = targets.into_iter().map(|(_, space)| space).collect();
                tokio::spawn(async move {
                    if store::sync_rounds(&spaces, force).await.0 {
                        store::announce(&api);
                    }
                });
                return Ok(json!({"ok": true, "started": true}));
            }
            for (account, space) in &targets {
                // A reset copy stays as it is until the person picks Upload or Clear my copy.
                if text(plugin_data::sync_get(s, account.clone(), space.clone()).await.map_err(failed)?.get("state")) != "reset" {
                    plugin_data::mark_plugin_dirty(s, account.clone(), space.clone(), DOC_PLUGIN.into()).await.map_err(failed)?;
                }
            }
            let spaces: Vec<String> = targets.into_iter().map(|(_, space)| space).collect();
            let (_, errors) = store::sync_rounds(&spaces, true).await;
            store::announce(&api);
            let message = errors.join("; ");
            Ok(json!({"ok": message.is_empty(), "started": true, "error": message}))
        }
        .await,
    )
}

/// `shared.import_local`: the workflows made while signed out on this PC move into the
/// signed-in account's Local, with their run log, saved versions and folders.
async fn import_local_workflows(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    answer(
        async {
            store::scope(&api).await?;
            let s = store::store(&api).await?;
            let who = account::current(s).await.map_err(failed)?;
            if who.id == SIGNED_OUT {
                return Ok(json!({"ok": true, "moved": 0}));
            }
            let mine = match account::entropy(s, api.repos.data_dir()).await {
                Ok((_, entropy)) => entropy,
                Err(err) if err.0 == LOCKED => return Err(LOCKED_REASON.into()),
                Err(err) => return Err(err.0),
            };
            let moved = import_local(s, &who.id, &mine).await?;
            if moved > 0 {
                store::announce(&api);
            }
            Ok(json!({"ok": true, "moved": moved}))
        }
        .await,
    )
}

fn item(account: &str, key: &str) -> Item {
    Item { account: account.into(), scope: "personal".into(), plugin: DOC_PLUGIN.into(), kind: "doc".into(), key: key.into() }
}

fn open(stored: &str, entropy: &[u8]) -> Option<Value> {
    serde_json::from_str(&seal::open_text(stored, entropy).ok()?).ok()
}

/// `owned._seal`.
fn seal_json(value: &Value, entropy: &[u8]) -> Result<String, String> {
    seal::seal_text(&dumps(value), entropy).map_err(failed)
}

/// `owned.write` / `write_folders` in a Local scope: the doc sealed, unless it is unchanged.
async fn put_doc(s: &Store, account: &str, key: &str, raw: Vec<u8>, entropy: &[u8]) -> Result<(), String> {
    let sha: String = Sha256::digest(&raw).iter().map(|b| format!("{b:02x}")).collect();
    let it = item(account, key);
    let old = plugin_data::get(s, it.clone()).await.map_err(failed)?;
    if old.is_some_and(|o| !o.get("deleted").is_some_and(truthy) && o.get("sha256").and_then(Value::as_str) == Some(sha.as_str())) {
        return Ok(());
    }
    let plain = String::from_utf8(raw).map_err(|e| e.to_string())?;
    let value = seal::seal_text(&plain, entropy).map_err(failed)?;
    plugin_data::put(s, it, Write { value: Some(value), size: plain.len() as i64, sha256: sha, ..Default::default() }).await.map_err(failed)
}

/// `owned.folders`: an owner's folder list as stored.
async fn folders(s: &Store, account: &str, entropy: &[u8]) -> Result<Vec<String>, String> {
    let row = plugin_data::get(s, item(account, FOLDERS_KEY)).await.map_err(failed)?;
    let doc = row.filter(|r| !r.get("deleted").is_some_and(truthy)).and_then(|r| open(r.get("value")?.as_str()?, entropy));
    Ok(doc.and_then(|d| d["folders"].as_array().cloned()).into_iter().flatten().filter_map(|p| p.as_str().map(str::to_string)).collect())
}

/// `owned.import_local`. ponytail: no save lock around it (Python has none either).
async fn import_local(s: &Store, aid: &str, mine: &[u8]) -> Result<usize, String> {
    let theirs = seal::account_entropy(None);
    let rows = plugin_data::rows(s, item(SIGNED_OUT, ""), true).await.map_err(failed)?;
    let mut moved = 0;
    for row in rows.iter().filter(|r| text(r.get("key")) != FOLDERS_KEY) {
        let wid = text(row.get("key"));
        let Some(Value::Object(doc)) = row.get("value").and_then(Value::as_str).and_then(|v| open(v, &theirs)) else { continue };
        // `_body`: the synced part (`created_by` only when set), under the row's id.
        let mut body = Map::new();
        for key in DOC_FIELDS {
            let value = if key == "id" { json!(wid) } else { doc.get(key).cloned().unwrap_or(Value::Null) };
            if key != "created_by" || truthy(&value) {
                body.insert(key.into(), value);
            }
        }
        put_doc(s, aid, &wid, store::encode_doc(&Value::Object(body)), mine).await?;
        let old = runtime::runtime_get(s, SIGNED_OUT.into(), wid.clone()).await.map_err(failed)?;
        let kept = open(&text(old.get("runs")), &theirs).and_then(|v| v.as_array().cloned()).unwrap_or_default();
        let runs = if kept.is_empty() { String::new() } else { seal_json(&Value::Array(kept), mine)? };
        let fields = json!({"runs": runs, "last_run": old["last_run"], "run_here": old["run_here"]});
        runtime::runtime_put(s, aid.into(), wid.clone(), fields.as_object().cloned().unwrap_or_default()).await.map_err(failed)?;
        // `_move_versions`: each saved copy re-sealed for the account.
        let mut converted = Vec::new();
        for (version, stored) in automations::version_rows(s, wid.clone()).await.map_err(failed)? {
            let doc = if seal::is_sealed(&stored) { open(&stored, &theirs) } else { serde_json::from_str(&stored).ok() };
            if let Some(doc) = doc.filter(Value::is_object) {
                converted.push((version, seal_json(&doc, mine)?));
            }
        }
        automations::reseal_versions(s, wid.clone(), wid.clone(), converted).await.map_err(failed)?;
        plugin_data::remove(s, item(SIGNED_OUT, &wid), false, None, String::new()).await.map_err(failed)?;
        runtime::runtime_delete(s, SIGNED_OUT.into(), vec![wid]).await.map_err(failed)?;
        moved += 1;
    }
    let left = folders(s, SIGNED_OUT, &theirs).await?;
    if !left.is_empty() {
        let mut merged = folders(s, aid, mine).await?;
        for path in left {
            if !merged.contains(&path) {
                merged.push(path);
            }
        }
        merged.truncate(FOLDERS_MAX);
        put_doc(s, aid, FOLDERS_KEY, store::encode_doc(&json!({"folders": merged})), mine).await?;
        plugin_data::remove(s, item(SIGNED_OUT, FOLDERS_KEY), false, None, String::new()).await.map_err(failed)?;
    }
    Ok(moved)
}

/// `bundles.copy_folder`: a whole folder tree copied (new ids, Run workflow steps
/// re-pointed, code approvals carried) or moved, between any owners.
async fn copy_workflow_folder(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    answer(
        async {
            let arg = |name: &str| text(args.get(name));
            let mut out = bundles::copy_folder(&api, &arg("owner_from"), &arg("path"), &arg("owner_to"), &arg("parent_path"), args.get("move").is_some_and(truthy)).await?;
            out["ok"] = json!(true);
            Ok(out)
        }
        .await,
    )
}

const NO_WINDOW: &str = "No window to open the picker from";

/// What the file dialog lists for what a node takes (`FILE_FILTERS`), and always every file.
fn filters(kind: &str) -> Vec<&'static str> {
    let own = match kind {
        "image" => "Images (*.png;*.jpg;*.jpeg;*.webp;*.gif;*.bmp;*.tga;*.tif;*.tiff;*.exr)",
        "audio" => "Audio (*.mp3;*.wav;*.ogg;*.m4a;*.flac;*.webm)",
        "video" => "Video (*.mp4;*.mov;*.webm;*.mkv;*.avi)",
        "mesh" => "3D models (*.fbx;*.glb;*.gltf;*.obj;*.usd;*.usda;*.usdz;*.stl;*.ply;*.blend)",
        "pdf" => "PDF documents (*.pdf)",
        "svg" => "SVG (*.svg)",
        _ => return vec![ALL_FILES],
    };
    vec![own, ALL_FILES]
}

/// The file picker of input nodes, plugin panels and Move to Linux: an answer an agent
/// queued here (`queue_file_pick`), else the window's own dialog.
async fn pick_workflow_files(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let kind = Some(text(args.get("accept"))).filter(|k| !k.is_empty()).unwrap_or_else(|| "any".into());
    let several = args.get("multiple").is_some_and(truthy);
    let picked = match crate::api::app_info::picker::take_queued_pick() {
        Some(queued) => queued.into_iter().take(if several { usize::MAX } else { 1 }).collect(),
        None => match pick::dialog(json!([pick::OPEN, "", several, "", filters(&kind)])).await {
            Some(paths) => paths,
            None => return Ok(json!({"ok": false, "error": NO_WINDOW, "files": []})),
        },
    };
    let data_dir = api.repos.data_dir();
    let files: Vec<Value> = picked.iter().map(|path| with_url(data_dir, &file_ref(path, &if kind != "any" { kind.clone() } else { kind_of(path, "file") }))).collect();
    Ok(json!({"ok": true, "files": files}))
}

/// The folder picker of save-file nodes, plugin panels and Move to Linux. "" when cancelled.
async fn pick_workflow_folder(_api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    Ok(match pick::dialog(json!([pick::FOLDER])).await {
        Some(paths) => json!({"ok": true, "folder": paths.into_iter().next().unwrap_or_default()}),
        None => json!({"ok": false, "error": NO_WINDOW, "folder": ""}),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_method_is_in_the_contract() {
        for name in methods().keys() {
            assert!(crate::api::router::in_contract(name), "{name} is not in api_contract.json");
        }
    }

    /// The dialog refuses a filter it can't read and then shows nothing at all.
    #[test]
    fn the_dialog_reads_every_filter() {
        for kind in ["image", "audio", "video", "mesh", "pdf", "svg", "any", "new kind"] {
            let asked = dialogs::DialogRequest::from_args(&json!([pick::OPEN, "", true, "", filters(kind)])).unwrap_or_else(|why| panic!("{kind}: {why}"));
            assert!(asked.allow_multiple && asked.kind == dialogs::DialogKind::Open);
            assert_eq!(asked.filters.last().map(|f| f.spec.as_str()), Some("*.*"), "{kind}: every file can be picked");
        }
    }

    #[test]
    fn with_no_plugin_host_no_provider_answers() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let info = rt.block_on(provider_info(true));
        assert_eq!((info["enabled"].clone(), info["kindLabel"].clone(), info["refusals"].clone()), (json!(false), json!("space"), json!({})));
        let (changed, errors) = rt.block_on(store::sync_rounds(&["team1".into()], true));
        assert!(!changed);
        assert_eq!(errors, ["The plugin host is not running, so shared spaces can't change right now."]);
    }
}
