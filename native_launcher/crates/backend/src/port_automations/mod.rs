//! Workflow panel methods that were still Python-only (`panel_api_automations.py`), and the
//! scheduler's start. The owner list, sync rounds and anything that changes a shared
//! space go to the plugin host's store ([`store::in_space`]): it holds the spaces provider.

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::Path;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Map, Value};

use sha2::{Digest, Sha256};

use crate::api::settings::failed;
use crate::api::{Api, Method, Reach};
use crate::port_window::shell;
use crate::store::account::{self, LOCAL as SIGNED_OUT, LOCKED};
use crate::store::plugin_data::{self, Item, Write};
use crate::store::pyjson::{dumps, truthy};
use crate::store::{automations, seal, workflows as runtime, Store};
use crate::workflows::graph::{normalize_folder, text};
use crate::workflows::nodes::files::{file_ref, kind_of, with_url};
use crate::workflows::store::{self, refused, DOC_PLUGIN, FOLDERS_KEY, LOCAL};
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

/// `shared.owners` / `refresh_spaces`: the plugin host's answer (sync lines, the
/// provider's labels). While no host answers: every owner this PC lists, with its folders.
async fn workflow_owners(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    answer(
        async {
            let scope = store::scope(&api).await?;
            if let Ok(out) = store::in_space("owners", json!({"refresh": args.get("refresh").is_some_and(truthy)})).await {
                return Ok(out);
            }
            let mut owners = Vec::new();
            for owner in store::owners(&api).await? {
                let mut view = owner.owner();
                view["folders"] = json!(store::folders_of(&api, &text(view.get("id")), &[]).await?);
                owners.push(view);
            }
            let count = local_import_count(&api, &scope.account).await?;
            Ok(json!({"ok": true, "owners": owners, "signedIn": scope.account != SIGNED_OUT, "spacesEnabled": false, "kindLabel": "space", "localImport": count}))
        }
        .await,
    )
}

/// `shared.sync`: the plugin host's rounds. With no host running nothing can sync.
async fn workflow_sync(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    answer(
        async {
            store::scope(&api).await?;
            if crate::plugins::pool().is_none() {
                return Ok(if text(args.get("space_id")).trim().is_empty() {
                    json!({"ok": true, "started": false})
                } else {
                    json!({"ok": false, "started": false, "error": "That space isn't on this PC."})
                });
            }
            let asked = json!({"force": args.get("force").is_some_and(truthy), "space_id": text(args.get("space_id")), "upload": args.get("upload").is_some_and(truthy)});
            Ok(store::in_space("sync", asked).await.unwrap_or_else(|why| json!({"ok": false, "started": false, "error": why})))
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

/// `_owner_key` + `owned.scope_for`: Local (`local`, `personal`) or a space id.
fn owner_key(raw: Option<&Value>) -> Result<String, String> {
    let key = Some(text(raw).trim().to_string()).filter(|k| !k.is_empty()).unwrap_or_else(|| LOCAL.into());
    store::is_local(&key).map(|_| key)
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
            if !store::owner_is_local(&api, &from).await? || !store::owner_is_local(&api, &to).await? {
                let asked = json!({"owner_from": from, "path": src, "owner_to": to, "parent_path": parent, "move": args.get("move").is_some_and(truthy)});
                let out = store::in_space("copy_folder", asked).await?;
                store::announce(&api);
                return Ok(out);
            }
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

/// Input nodes' file picker: an answer an agent queued here (`queue_file_pick`), else the
/// desktop shell's window dialog (`port_window::shell::forward`); a shell that is down or
/// refuses answers as Python's picker does when its dialog fails.
async fn pick_workflow_files(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let kind = Some(text(args.get("accept"))).filter(|k| !k.is_empty()).unwrap_or_else(|| "any".into());
    let Some(queued) = crate::api::app_info::picker::take_queued_pick() else {
        return Ok(shell::forward("pick_workflow_files", args).await.unwrap_or_else(|why| json!({"ok": false, "error": why, "files": []})));
    };
    let take = if args.get("multiple").is_some_and(truthy) { queued.len() } else { queued.len().min(1) };
    let data_dir = api.repos.data_dir();
    let files: Vec<Value> = queued[..take]
        .iter()
        .map(|path| with_url(data_dir, &file_ref(path, &if kind != "any" { kind.clone() } else { kind_of(path, "file") })))
        .collect();
    Ok(json!({"ok": true, "files": files}))
}

/// Save file nodes' folder picker: the desktop shell's dialog.
async fn pick_workflow_folder(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    Ok(shell::forward("pick_workflow_folder", args).await.unwrap_or_else(|why| json!({"ok": false, "error": why, "folder": ""})))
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
    fn owners_are_local_or_a_space() {
        assert_eq!(owner_key(None).unwrap(), "local");
        assert_eq!(owner_key(Some(&json!(" personal "))).unwrap(), "personal");
        assert_eq!(owner_key(Some(&json!("space-1"))).unwrap(), "space-1");
        assert_eq!(owner_key(Some(&json!("no/space"))).unwrap_err(), "unknown workflow owner: no/space");
        assert_eq!(join("", "A"), "A");
        assert_eq!(join("A", "B"), "A/B");
    }
}
