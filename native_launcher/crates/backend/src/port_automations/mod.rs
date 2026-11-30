//! Workflow panel methods that were still Python-only (`panel_api_automations.py`), and the
//! scheduler's start. Local workflows only, like [`crate::workflows::store`]: an account
//! that keeps a shared space's copy is refused by `store::scope` (the spaces provider is
//! still Python's).

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::Path;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Map, Value};

use crate::api::{Api, Method, Reach};
use crate::store::account::LOCAL as SIGNED_OUT;
use crate::store::plugin_data::{self, Item};
use crate::store::pyjson::truthy;
use crate::workflows::graph::{normalize_folder, text};
use crate::workflows::nodes::files::{file_ref, kind_of, with_url};
use crate::workflows::store::{self, refused, DOC_PLUGIN, FOLDERS_KEY, LOCAL};
use crate::workflows::{bundles, scheduler};

type Fields = Map<String, Value>;

const NO_WINDOW: &str = "No window to open the picker from";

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

/// `scheduler.start_scheduler` at app start. Two schedulers would start each due workflow
/// twice, so Rust's runs only once the launcher names it (`DUCKY_WORKFLOW_SCHEDULER=rust`).
pub fn start(api: Arc<Api>) {
    if std::env::var("DUCKY_WORKFLOW_SCHEDULER").is_ok_and(|who| who == "rust") {
        scheduler::start_scheduler(api);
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

/// `shared.owners` / `refresh_spaces`: Local with its folders. ponytail: no spaces
/// provider here, so `spacesEnabled` is false and `kindLabel` the stand-in's "space".
async fn workflow_owners(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    answer(
        async {
            let scope = store::scope(&api).await?;
            let mut local = scope.owner();
            local["folders"] = json!(store::folders_of(&api, LOCAL, &[]).await?);
            let count = local_import_count(&api, &scope.account).await?;
            Ok(json!({"ok": true, "owners": [local], "signedIn": scope.account != SIGNED_OUT, "spacesEnabled": false, "kindLabel": "space", "localImport": count}))
        }
        .await,
    )
}

/// `shared.sync`: with no shared space on this PC there is nothing to sync.
async fn workflow_sync(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    answer(
        async {
            store::scope(&api).await?;
            if text(args.get("space_id")).trim().is_empty() {
                Ok(json!({"ok": true, "started": false}))
            } else {
                Ok(json!({"ok": false, "started": false, "error": "That space isn't on this PC."}))
            }
        }
        .await,
    )
}

/// `shared.import_local`. ponytail: moving signed-out docs into an account (reseal, run
/// log, versions) stays in Python; refused here when there is something to move.
async fn import_local_workflows(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    answer(
        async {
            let scope = store::scope(&api).await?;
            if local_import_count(&api, &scope.account).await? > 0 {
                return Err("Workflows made while signed out are still moved by the Python backend.".into());
            }
            Ok(json!({"ok": true, "moved": 0}))
        }
        .await,
    )
}

/// `_owner_key` + `owned.scope_for`: Local is the only owner here.
fn owner_key(raw: Option<&Value>) -> Result<String, String> {
    let key = Some(text(raw).trim().to_string()).filter(|k| !k.is_empty()).unwrap_or_else(|| LOCAL.into());
    if key == LOCAL || key == "personal" { Ok(key) } else { Err(format!("unknown workflow owner: {key}")) }
}

fn join(parent: &str, rel: &str) -> String {
    let raw = if !parent.is_empty() && !rel.is_empty() { format!("{parent}/{rel}") } else if parent.is_empty() { rel.to_string() } else { parent.to_string() };
    normalize_folder(Some(&json!(raw)))
}

/// `bundles.free_folder`: `parent/name`, or `parent/name (2)` and so on when it is taken.
async fn free_folder(api: &Api, owner: &str, parent: &str, name: &str) -> Result<String, String> {
    let taken = store::folders_of(api, owner, &store::all_workflows(api).await?).await?;
    let base = Some(normalize_folder(Some(&json!(name.replace(['/', '\\'], " "))))).filter(|b| !b.is_empty()).unwrap_or_else(|| "Imported".into());
    let mut path = join(parent, &base);
    let mut n = 2;
    while taken.contains(&path) {
        let suffix = format!(" ({n})");
        let head: String = base.chars().take(64usize.saturating_sub(suffix.chars().count())).collect();
        path = join(parent, &format!("{}{suffix}", head.trim_end()));
        n += 1;
    }
    Ok(path)
}

/// `bundles.copy_folder`: a whole folder tree copied (new ids, Run workflow steps
/// re-pointed, code approvals carried) or moved inside Local.
async fn copy_workflow_folder(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    answer(
        async {
            let (from, to) = (owner_key(args.get("owner_from"))?, owner_key(args.get("owner_to"))?);
            let src = normalize_folder(args.get("path"));
            if src.is_empty() {
                return Err("Choose a folder to copy".to_string());
            }
            let parent = normalize_folder(args.get("parent_path"));
            if args.get("move").is_some_and(truthy) && from == to {
                let here = src.rsplit_once('/').map_or("", |(head, _)| head);
                if parent == here {
                    return Ok(json!({"ok": true, "folder": src, "owner": to, "outside": [], "workflows": [], "moved": 0}));
                }
                let dst = free_folder(&api, &to, &parent, src.rsplit('/').next().unwrap_or_default()).await?;
                let moved = store::move_workflow_folder(api.clone(), json!({"path": src, "new_path": dst, "owner": from}).as_object().cloned().unwrap_or_default()).await?;
                if moved["ok"] != true {
                    return Ok(moved);
                }
                return Ok(json!({"ok": true, "folder": dst, "owner": to, "outside": [], "workflows": [], "moved": moved["moved"]}));
            }
            let Some(bundle) = bundles::export_folder(&api, &from, &src).await? else {
                return Ok(json!({"ok": false, "error": "folder not found"}));
            };
            // ponytail: a move to another owner needs a second owner, and Local is the only one here.
            let mut out = bundles::import_bundle(&api, &bundle, &to, &parent, None).await?;
            for row in out["workflows"].as_array().cloned().unwrap_or_default() {
                let (old, new) = (text(row.get("key")), text(row.get("id")));
                let Some(copied) = store::get_workflow(&api, &new).await? else { continue };
                for node in copied["graph"]["nodes"].as_array().into_iter().flatten().filter(|n| n["type"] == store::CODE_TYPE) {
                    let (nid, sha) = (text(node.get("id")), text(node["config"].get("code_sha")));
                    if !sha.is_empty() && store::code_approved(&api, &old, &nid, &sha).await {
                        store::approve_code(&api, &new, &nid, &sha, "copy").await?;
                    }
                }
            }
            out["ok"] = json!(true);
            out["moved"] = json!(0);
            Ok(out)
        }
        .await,
    )
}

/// Input nodes' file picker: an answer an agent queued (`queue_file_pick`), else the
/// window's dialog. ponytail: this process has no window, so it answers as Python does
/// without one; keep the route on Python until the window process opens the dialog.
async fn pick_workflow_files(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let kind = Some(text(args.get("accept"))).filter(|k| !k.is_empty()).unwrap_or_else(|| "any".into());
    let Some(queued) = crate::api::app_info::picker::take_queued_pick() else {
        return Ok(json!({"ok": false, "error": NO_WINDOW, "files": []}));
    };
    let take = if args.get("multiple").is_some_and(truthy) { queued.len() } else { queued.len().min(1) };
    let data_dir = api.repos.data_dir();
    let files: Vec<Value> = queued[..take]
        .iter()
        .map(|path| with_url(data_dir, &file_ref(path, &if kind != "any" { kind.clone() } else { kind_of(path, "file") })))
        .collect();
    Ok(json!({"ok": true, "files": files}))
}

/// Save file nodes' folder picker: see [`pick_workflow_files`].
async fn pick_workflow_folder(_api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    Ok(json!({"ok": false, "error": NO_WINDOW, "folder": ""}))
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

    #[test]
    fn owners_are_local_only() {
        assert_eq!(owner_key(None).unwrap(), "local");
        assert_eq!(owner_key(Some(&json!(" personal "))).unwrap(), "personal");
        assert_eq!(owner_key(Some(&json!("space-1"))).unwrap_err(), "unknown workflow owner: space-1");
        assert_eq!(join("", "A"), "A");
        assert_eq!(join("A", "B"), "A/B");
    }
}
