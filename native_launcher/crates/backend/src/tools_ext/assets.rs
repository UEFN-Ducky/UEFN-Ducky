//! `uefn/assets.py`'s tools that are more than one send: `list_assets` and `search_assets`
//! refuse the Content Drawer's "Fortnite" gallery, which is no Asset Registry mount;
//! `delete_asset` remembers the editor's refusals and drops Lore's pending add of a gone
//! asset; `delete_project_folder` drops the tree's pending adds after the delete. Both
//! drops run after the answer ([`queue_lore`]).

use std::collections::HashMap;
use std::path::Path;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::store::pyjson::{pystr, truthy};
use crate::tools::core::{answer, arg_bool, arg_str, tool_json, REPOS};
use crate::tools::Run;
use crate::tools_uefn::spec::{coerce, params, send, Arg, Simple, Ty, R, V};
use crate::files::editor::{drop_lore_orphans_with, Lore};
use crate::verse_editor::lore_host;

pub fn tools() -> HashMap<&'static str, Run> {
    HashMap::from([
        ("list_assets", (|args, who| Box::pin(gallery_checked(&LIST_ASSETS, args, who))) as Run),
        ("search_assets", |args, who| Box::pin(gallery_checked(&SEARCH_ASSETS, args, who))),
        ("delete_asset", |args, who| Box::pin(delete_asset(args, who))),
        ("delete_project_folder", |args, who| Box::pin(delete_project_folder(args, who))),
    ])
}

const PRETTY: Arg = Arg { name: "pretty", ty: Ty::Bool, nullable: false, default: Some("false") };

static LIST_ASSETS: Simple = Simple {
    name: "list_assets",
    command: "list_assets",
    timeout: None,
    args: &[
        Arg { name: "directory", ty: Ty::Str, nullable: false, default: Some("\"/Game/\"") },
        Arg { name: "recursive", ty: Ty::Bool, nullable: false, default: Some("true") },
        Arg { name: "class_filter", ty: Ty::Str, nullable: false, default: Some("\"\"") },
        Arg { name: "offset", ty: Ty::Int, nullable: false, default: Some("0") },
        Arg { name: "limit", ty: Ty::Int, nullable: true, default: Some("200") },
        Arg { name: "fields", ty: Ty::ListStr, nullable: true, default: Some("null") },
        PRETTY,
    ],
    params: &[
        ("directory", V::Arg("directory"), R::Always),
        ("recursive", V::Arg("recursive"), R::Always),
        ("class_filter", V::Arg("class_filter"), R::Always),
        ("offset", V::Arg("offset"), R::Always),
        ("limit", V::Arg("limit"), R::IfNotNone),
        ("fields", V::Arg("fields"), R::IfTruthy),
    ],
};

static SEARCH_ASSETS: Simple = Simple {
    name: "search_assets",
    command: "search_assets",
    timeout: None,
    args: &[
        Arg { name: "search", ty: Ty::Str, nullable: false, default: Some("\"\"") },
        Arg { name: "class_name", ty: Ty::Str, nullable: false, default: Some("\"\"") },
        Arg { name: "directory", ty: Ty::Str, nullable: false, default: Some("\"/Game/\"") },
        Arg { name: "recursive", ty: Ty::Bool, nullable: false, default: Some("true") },
        Arg { name: "offset", ty: Ty::Int, nullable: false, default: Some("0") },
        Arg { name: "limit", ty: Ty::Int, nullable: true, default: Some("50") },
        Arg { name: "fields", ty: Ty::ListStr, nullable: true, default: Some("null") },
        PRETTY,
    ],
    params: &[
        ("search", V::Arg("search"), R::Always),
        ("class_name", V::Arg("class_name"), R::Always),
        ("directory", V::Arg("directory"), R::Always),
        ("recursive", V::Arg("recursive"), R::Always),
        ("offset", V::Arg("offset"), R::Always),
        ("limit", V::Arg("limit"), R::IfNotNone),
        ("fields", V::Arg("fields"), R::IfTruthy),
    ],
};

/// `_fortnite_ui_gallery_hint`: Content Drawer "Fortnite" is a UI gallery, not a mount.
pub fn fortnite_ui_gallery_hint(directory: &str) -> Option<&'static str> {
    let d = directory.trim_end_matches('/').to_lowercase();
    (d == "/fortnite" || d.starts_with("/fortnite/")).then_some(
        "Content Drawer \"Fortnite → Props/Prefabs/Devices\" is a UI gallery, not directory=\"/Fortnite\" (empty). Search under /Game/Creative — e.g. /Game/Creative/BuildingActors/Walls|Floors|Props, /Game/Creative/Sets/<Theme>, /Game/Creative/Devices. Load skill_read_subskill(\"leveldesign\", \"content_catalog\").",
    )
}

async fn gallery_checked(row: &'static Simple, args: Value, identity: Value) -> Value {
    let pretty = arg_bool(&args, "pretty");
    let out = async {
        let sent = params(row, &args)?;
        let directory = sent["directory"].as_str().unwrap_or_default().to_string();
        if let Some(hint) = fortnite_ui_gallery_hint(&directory) {
            let refused = json!({"error": "invalid_directory", "directory": directory, "hint": hint, "assets": [], "count": 0});
            return Ok(tool_json(&refused, pretty));
        }
        Ok(tool_json(&send(&identity, row.command, &sent, row.timeout).await?, pretty))
    };
    answer(row.name, out.await)
}

/// `_panel_project_root`: the island picked in Ducky, "" when none or unreadable.
async fn panel_project_root() -> String {
    let Ok(settings) = REPOS.settings().await else { return String::new() };
    settings.load_fields().await.map(|f| pystr(f.get("uefn_project_root").unwrap_or(&Value::Null)).trim().to_string()).unwrap_or_default()
}

/// Lore's clean-up of what a delete removed (`prefix`), queued on the island's one
/// clean-up: Lore's status scans the whole island and has no time limit, so it never holds
/// the answer. `lore` None is Lore's library.
fn queue_lore(root: &str, prefix: String, lore: Option<Lore>) -> Value {
    if root.is_empty() {
        return json!({"skipped": "no_project"});
    }
    if drop_lore_orphans_with(Path::new(root), &[prefix], lore) { json!({"ok": true, "queued": true}) } else { json!({"skipped": "no_lore"}) }
}

/// `_SAME_ANSWER_S`: a refusal repeated inside this is "nothing changed".
const SAME_ANSWER: Duration = Duration::from_secs(600);

/// `_said_no`: (chat, asset path) -> (when, how many times in a row) the editor said no.
/// ponytail: one process-wide map, pruned past 500 keys as Python's.
static SAID_NO: LazyLock<Mutex<HashMap<(String, String), (Instant, u32)>>> = LazyLock::new(Default::default);

fn chat_key(identity: &Value, asset_path: &str) -> (String, String) {
    (arg_str(identity, "conv_id"), asset_path.trim().trim_end_matches('/').to_lowercase())
}

/// `_no_answer`: the answer for a delete the editor refused, or None when `error` is no
/// refusal (UEFN closed, a timeout), which stays an error.
fn no_answer(identity: &Value, asset_path: &str, error: &str, now: Instant) -> Option<Value> {
    let line = error.lines().map(str::trim).find(|line| line.contains("Refused:"))?;
    let reason = line[line.find("Refused:")? + "Refused:".len()..].trim();
    let key = chat_key(identity, asset_path);
    let mut said = SAID_NO.lock().unwrap_or_else(|e| e.into_inner());
    let times = match said.get(&key) {
        Some((at, times)) if now.duration_since(*at) < SAME_ANSWER => times + 1,
        _ => 1,
    };
    said.insert(key, (now, times));
    if said.len() > 500 {
        said.retain(|_, (at, _)| now.duration_since(*at) < SAME_ANSWER);
    }
    let hint = if times > 1 {
        format!("Asked {times} times, same answer: nothing changed since the last try. Stop asking; relink what uses it first, or leave it and tell the person.")
    } else {
        "Relink or fix what still uses it, then ask once more. If the person did not ask for this delete, leave it.".to_string()
    };
    Some(json!({"ok": false, "fail": "refused", "asset_path": asset_path, "error": reason, "hint": hint}))
}

/// [`no_answer`] twice for `{conv_id, asset_path, error}`, for the parity test.
pub fn probe_no_answer(body: &Value) -> Value {
    let who = json!({"conv_id": body["conv_id"]});
    let (path, error) = (pystr(&body["asset_path"]), pystr(&body["error"]));
    let now = Instant::now();
    json!([no_answer(&who, &path, &error, now), no_answer(&who, &path, &error, now + Duration::from_secs(1))])
}

fn with_lore(result: Value, lore: Value) -> Value {
    let mut out: Map<String, Value> = result.as_object().cloned().unwrap_or_default();
    out.insert("lore".into(), lore);
    Value::Object(out)
}

fn ok_of(result: &Value) -> bool {
    result.get("ok").is_some_and(truthy)
}

const ASSET_PATH: Arg = Arg { name: "asset_path", ty: Ty::Str, nullable: false, default: None };
const DIRECTORY: Arg = Arg { name: "directory", ty: Ty::Str, nullable: false, default: None };

async fn delete_asset(args: Value, identity: Value) -> Value {
    let pretty = arg_bool(&args, "pretty");
    let out = async {
        let asset_path = pystr(&coerce(&ASSET_PATH, args.get("asset_path"))?);
        let result = match send(&identity, "delete_asset", &json!({"asset_path": asset_path}), None).await {
            Ok(result) => result,
            Err(err) => return no_answer(&identity, &asset_path, &err, Instant::now()).map(|a| tool_json(&a, pretty)).ok_or(err),
        };
        if !ok_of(&result) {
            return Ok(tool_json(&result, pretty));
        }
        SAID_NO.lock().unwrap_or_else(|e| e.into_inner()).remove(&chat_key(&identity, &asset_path));
        // `_lore_after_gone`: the asset's file is gone, so its pending add is an orphan.
        let gone = queue_lore(&panel_project_root().await, lore_host::content_rel_from_asset_path(&asset_path), None);
        Ok(tool_json(&with_lore(result, gone), pretty))
    };
    answer("delete_asset", out.await)
}

async fn delete_project_folder(args: Value, identity: Value) -> Value {
    let pretty = arg_bool(&args, "pretty");
    let out = async {
        let directory = pystr(&coerce(&DIRECTORY, args.get("directory"))?);
        let root = panel_project_root().await;
        let rel = lore_host::content_rel_from_asset_path(&directory);
        let folder = if rel.to_lowercase().ends_with(".uasset") { rel[..rel.len() - ".uasset".len()].to_string() } else { rel };
        let lored = !root.is_empty() && lore_host::has_lore(&root);
        // UEFN's delete goes first and alone: Lore drops the tree's pending adds after it,
        // once its files are gone, never while UEFN waits.
        let result = send(&identity, "delete_project_folder", &json!({"directory": directory}), None).await?;
        if ok_of(&result) && lored {
            return Ok(tool_json(&with_lore(result, queue_lore(&root, folder, None)), pretty));
        }
        Ok(tool_json(&result, pretty))
    };
    answer("delete_project_folder", out.await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_is_remembered_per_chat_and_asset() {
        let who = json!({"conv_id": "c-refusal"});
        let t0 = Instant::now();
        let err = "Listener error: x\n  Refused: still referenced by /Game/B  ";
        let first = no_answer(&who, "/Game/A/", err, t0).unwrap();
        assert_eq!(first["error"], "still referenced by /Game/B");
        assert_eq!(first["fail"], "refused");
        assert!(first["hint"].as_str().unwrap().starts_with("Relink"));
        let again = no_answer(&who, "/game/a", err, t0 + Duration::from_secs(5)).unwrap();
        assert!(again["hint"].as_str().unwrap().starts_with("Asked 2 times"));
        let later = no_answer(&who, "/Game/A", err, t0 + Duration::from_secs(700)).unwrap();
        assert!(later["hint"].as_str().unwrap().starts_with("Relink"));
        assert!(no_answer(&who, "/Game/A", "UEFN listener is offline", t0).is_none());
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn an_asset_delete_answers_while_the_clean_up_hangs() {
        use crate::files::editor::{tests::StuckLore, wait_lore_tidy};
        let root = std::env::temp_dir().join(format!("ducky-assets-tidy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".lore")).unwrap();
        let island = root.to_string_lossy().into_owned();
        let (lore, let_go) = StuckLore::stuck();
        let started = Instant::now();
        assert_eq!(queue_lore(&island, "Content/Rocks/Rock.uasset".into(), Some(lore.clone() as Lore)), json!({"ok": true, "queued": true}));
        lore.wait_called();
        // A folder delete while the first clean-up hangs answers too, and shares the next one.
        assert_eq!(queue_lore(&island, "Content/Trees".into(), Some(lore.clone() as Lore)), json!({"ok": true, "queued": true}));
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
        assert!(!wait_lore_tidy(&root, Duration::from_millis(50)));
        drop(let_go);
        assert!(wait_lore_tidy(&root, Duration::from_secs(5)));
        assert_eq!(lore.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(queue_lore("", "Content/X".into(), None), json!({"skipped": "no_project"}));
        let _ = std::fs::remove_dir_all(root.join(".lore"));
        assert_eq!(queue_lore(&island, "Content/X".into(), None), json!({"skipped": "no_lore"}));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn only_the_fortnite_gallery_gets_the_hint() {
        for dir in ["/Fortnite", "/fortnite/", "/Fortnite/Props"] {
            assert!(fortnite_ui_gallery_hint(dir).is_some(), "{dir}");
        }
        for dir in ["/Game/", "/FortniteGame", "/Game/Fortnite"] {
            assert!(fortnite_ui_gallery_hint(dir).is_none(), "{dir}");
        }
    }

    #[test]
    fn defaults_match_the_python_signatures() {
        let sent = params(&SEARCH_ASSETS, &json!({"search": "Wall"})).unwrap();
        assert_eq!(sent, json!({"search": "Wall", "class_name": "", "directory": "/Game/", "recursive": true, "offset": 0, "limit": 50}));
        let sent = params(&LIST_ASSETS, &json!({"limit": null, "fields": ["name"]})).unwrap();
        assert_eq!(sent, json!({"directory": "/Game/", "recursive": true, "class_filter": "", "offset": 0, "fields": ["name"]}));
    }
}
