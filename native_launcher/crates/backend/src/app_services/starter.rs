//! The first-run setup's state (`frontend/starter_llm_gateways.py`): which screen a new
//! user is on, the gateway plugins on disk and the starter bundle the setup installs.
//! The install itself (`install_popular_plugins`) stays with the Store.
#![allow(clippy::disallowed_methods)] // the folder reads run inside spawn_blocking

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Map, Value};
use tokio::sync::Mutex;

use crate::api::settings::load;
use crate::api::Api;
use crate::store::pyjson::{pystr, truthy};

type Fields = Map<String, Value>;

const ACCOUNT: &str = "account";
const GATEWAYS: [&str; 4] = ["anthropic", "openai", "google", "cursor"];
const AI: [&str; 1] = ["ducky-auto"];
const UEFN: [&str; 4] = ["uefn", "playtester", "typesafe", "uefn-asset-viewer"];
const CREATE: [&str; 6] = ["blender", "forge", "meshy", "tripo", "adobe", "island-media-kit"];
/// `POPULAR_PLUGIN_SLUGS` with `STARTER_PLUGIN_LABELS`, in install order.
const BUNDLE: [(&str, &str); 19] = [
    ("account", "Ducky Account"),
    ("anthropic", "Anthropic"),
    ("openai", "OpenAI"),
    ("google", "Google"),
    ("cursor", "Cursor"),
    ("ducky-auto", "Ducky Auto"),
    ("uefn", "UEFN"),
    ("playtester", "Play Tester"),
    ("typesafe", "TypeSafe"),
    ("uefn-asset-viewer", "UEFN Asset Viewer"),
    ("blender", "Blender"),
    ("forge", "Ducky Forge"),
    ("meshy", "Meshy"),
    ("tripo", "Tripo"),
    ("adobe", "Adobe"),
    ("island-media-kit", "Island Media Kit"),
    ("browser", "Web Browser"),
    ("translation", "Translation"),
    ("piper", "Pipe voices"),
];
const SETUP_STEPS: [&str; 5] = ["welcome", "plugins", "ai", "defaults", "rating"];
const GATEWAY_KEYS: [&str; 4] = ["llm.providers", "llm_providers", "llm.coding_agents", "llm_coding_agents"];

/// `_STATE`: one read-change-save of `first_run_setup` at a time.
static STATE: Mutex<()> = Mutex::const_new(());

/// `normalize_plugin_id`.
/// ponytail: a copy of `api::plugin_store::installed::plugin_id`, private to `api`; point
/// here at it once that module is `pub(crate)`.
fn plugin_id(raw: &str) -> Option<String> {
    let id = raw.trim().to_lowercase().replace(' ', "_");
    let mut bytes = id.bytes();
    let ok = bytes.next().is_some_and(|first| first.is_ascii_lowercase()) && id.len() <= 64 && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
    ok.then_some(id)
}

fn manifest(folder: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(folder.join("plugin.json")).ok()?).ok()
}

/// The plugin folders of `root`, sorted by name as `sorted(root.iterdir())` does.
fn folders(root: &Path) -> Vec<(String, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(root) else { return Vec::new() };
    let mut found: Vec<(String, PathBuf)> = entries.flatten().map(|entry| (entry.file_name().to_string_lossy().into_owned(), entry.path())).filter(|(_, path)| path.is_dir() && path.join("plugin.json").is_file()).collect();
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found.into_iter().filter_map(|(name, path)| Some((plugin_id(&name)?, path))).collect()
}

/// `installed_gateway_ids`: the installed plugins whose manifest registers an LLM gateway.
pub fn gateway_ids(root: &Path) -> Vec<String> {
    let gateway = |data: &Value| data["contributes"].is_object() && GATEWAY_KEYS.iter().any(|key| data["contributes"].get(*key).is_some_and(truthy));
    folders(root).into_iter().filter(|(_, path)| manifest(path).is_some_and(|data| gateway(&data))).map(|(id, _)| id).collect()
}

fn group(slug: &str) -> &'static str {
    if slug == ACCOUNT || GATEWAYS.contains(&slug) || AI.contains(&slug) {
        "ai"
    } else if UEFN.contains(&slug) {
        "uefn"
    } else if CREATE.contains(&slug) {
        "create"
    } else {
        "extras"
    }
}

/// `starter_plugins`: the bundle, with what is on disk now (`is_plugin_installed`: a
/// manifest that reads as an object).
pub fn bundle(root: &Path) -> Vec<Value> {
    let installed = |slug: &str| manifest(&root.join(slug)).is_some_and(|data| data.is_object());
    BUNDLE.iter().map(|(slug, label)| json!({"slug": slug, "label": label, "group": group(slug), "installed": installed(slug)})).collect()
}

async fn save(api: &Api, key: &str, value: Value) -> Result<(), String> {
    let settings = api.repos.settings().await.map_err(|e| e.0)?;
    settings.save_fields(Fields::from_iter([(key.to_string(), value)]), Fields::new(), None).await.map(drop).map_err(|e| e.0)
}

/// `starter_llm_onboard_pending`: a fresh install (no finished walkthrough, no plugin
/// beyond the starter gateways). A used PC is saved as seeded so it is worked out once.
/// ponytail: the same rule as `api::app_info::fresh_install`, which is private to `api`.
async fn fresh(api: &Api, root: PathBuf) -> bool {
    let Ok(settings) = load(api).await else { return false };
    if truthy(settings.get("starter_llm_gateways_seeded")) {
        return false;
    }
    let mut used: Vec<String> = settings.get("enabled_uefn_plugins").as_array().into_iter().flatten().map(|id| pystr(id).trim().to_lowercase()).filter(|id| !id.is_empty()).collect();
    used.extend(tokio::task::spawn_blocking(move || folders(&root).into_iter().map(|(id, _)| id).collect::<Vec<_>>()).await.unwrap_or_default());
    let fresh = !truthy(settings.get("walkthrough_completed")) && used.iter().all(|id| GATEWAYS.contains(&id.as_str()));
    if !fresh {
        let _ = save(api, "starter_llm_gateways_seeded", true.into()).await;
    }
    fresh
}

/// `_setup_open_state`: "" never needed, "open" / "open:<step>", "tour:<n>:<chat>", "done".
async fn open_state(api: &Api) -> String {
    let fresh = fresh(api, api.repos.data_dir().join("uefn_plugins")).await;
    let _held = STATE.lock().await;
    let Ok(settings) = load(api).await else { return String::new() };
    let mut state = pystr(settings.get("first_run_setup"));
    if state.is_empty() && fresh {
        state = "open".into();
        let _ = save(api, "first_run_setup", state.clone().into()).await;
    }
    if state.starts_with("tour:") && settings.get("walkthrough_completed").get("first.run").is_some_and(truthy) {
        state = "done".into();
        let _ = save(api, "first_run_setup", state.clone().into()).await;
    }
    state
}

/// `setup_resume`: the setup step on screen, or the first-run tour's step and chat.
fn resume(state: &str) -> Fields {
    let mut out = Fields::new();
    if let Some(rest) = state.strip_prefix("open") {
        let step = rest.split_once(':').map(|(_, step)| step).unwrap_or_default();
        out.insert("setup_step".into(), (if SETUP_STEPS.contains(&step) { step } else { "welcome" }).into());
    } else if state.starts_with("tour:") {
        let mut parts = state.splitn(3, ':').skip(1);
        let (n, chat_id) = (parts.next().unwrap_or_default(), parts.next().unwrap_or_default());
        let step = if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) { n.parse::<i64>().unwrap_or(0) } else { 0 };
        out.insert("first_run_tour".into(), json!({"step": step, "chat_id": chat_id}));
    }
    out
}

pub async fn starter_setup_status(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    let resume = resume(&open_state(&api).await);
    let root = api.repos.data_dir().join("uefn_plugins");
    let (gateway_ids, plugins) = match tokio::task::spawn_blocking(move || (gateway_ids(&root), bundle(&root))).await {
        Ok(found) => found,
        Err(error) => return Ok(json!({"ok": false, "pending_first_run": false, "gateway_ids": [], "error": error.to_string()})),
    };
    let mut out = json!({"ok": true, "pending_first_run": resume.contains_key("setup_step")});
    if let Some(map) = out.as_object_mut() {
        map.extend(resume);
    }
    out["gateway_ids"] = gateway_ids.into();
    out["plugins"] = plugins.into();
    Ok(out)
}

/// `save_setup_progress`: a setup step while the setup is open, the tour's step (a number)
/// while it runs. Never moves a finished setup back; `ok` false when the step does not fit.
pub async fn save_first_run_progress(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    Ok(match progress(&api, &args).await {
        Ok(saved) => json!({"ok": saved}),
        Err(error) => json!({"ok": false, "error": error}),
    })
}

async fn progress(api: &Api, args: &Fields) -> Result<bool, String> {
    let step = args.get("step").filter(|step| truthy(step)).map(pystr).unwrap_or_default().trim().to_string();
    let _held = STATE.lock().await;
    let current = pystr(load(api).await?.get("first_run_setup"));
    let next = if current.starts_with("open") && SETUP_STEPS.contains(&step.as_str()) {
        if step == "welcome" { "open".to_string() } else { format!("open:{step}") }
    } else if current.starts_with("tour:") && !step.is_empty() && step.bytes().all(|b| b.is_ascii_digit()) {
        let chat = current.splitn(3, ':').nth(2).unwrap_or_default();
        format!("tour:{}:{chat}", step.trim_start_matches('0').parse::<u64>().unwrap_or(0))
    } else {
        return Ok(false);
    };
    if next != current {
        save(api, "first_run_setup", next.into()).await?;
    }
    Ok(true)
}
