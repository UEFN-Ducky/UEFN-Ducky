//! The UEFN listener status (`bridge/status.py` `fetch_listener_status` and
//! `lag/listener_status_cache.py`): online, wedged, busy, uptime and the island match, from
//! the listener's GET health alone (a POST queues on the editor's game thread).
//!
//! A read never fetches: `get_listener_status` returns the last status at once, and only a
//! refresh fetches, in the background. Many refreshes at once start one fetch; a refresh
//! during a fetch runs one more. Each result reaches the window as a `listener_status` push.

use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Map, Value};

use super::listener::listener;
use crate::api::project_paths::{has_uefnproject, project_root_path};
use crate::api::{Api, Method, Reach};

/// GET ok and `tick_age_sec` above this while not busy: the Slate tick stopped (wedged).
const WEDGE_TICK_AGE_S: f64 = 10.0;
const HEALTH_TIMEOUT_S: f64 = 2.0;
/// Content mounts that mean no island map is open, never a mismatch.
const RESERVED_MOUNTS: [&str; 3] = ["temp", "game", "engine"];

/// Health answers in a row with a stale tick (two make it wedged).
static STALE_STREAK: AtomicU32 = AtomicU32::new(0);

#[derive(Default)]
struct Cache {
    value: Option<Value>,
    inflight: bool,
    again: bool,
    /// The last island the listener named, for the health answers that name none.
    project: Option<Value>,
}

static CACHE: Mutex<Cache> = Mutex::new(Cache { value: None, inflight: false, again: false, project: None });

fn cache() -> std::sync::MutexGuard<'static, Cache> {
    CACHE.lock().unwrap_or_else(|e| e.into_inner())
}

/// The app's version (`frontend.__version__`), never this crate's.
fn version() -> String {
    std::env::var("UEFN_DUCKY_APP_VERSION").ok().filter(|v| !v.trim().is_empty()).unwrap_or_else(|| crate::api::site::app_version().into())
}

/// `attach_plugin_connections`' rows, empty when no plugin added any.
/// ponytail: plugin rows (Blender, Adobe…, the team's people) come with the plugin host's port.
fn with_plugin_rows(mut status: Value) -> Value {
    for key in ["plugin_connections", "plugin_people"] {
        if status.get(key).is_none() {
            status[key] = json!([]);
        }
    }
    status
}

/// Nothing checked UEFN yet: not "Offline".
fn placeholder() -> Value {
    json!({"online": false, "wedged": false, "busy": false, "version": version(), "uptime_sec": 0, "status_text": "Not checked",
           "unchecked": true, "uefn_project_dir": "", "uefn_project_name": "", "project_match": true, "port": listener().port()})
}

fn uptime_text(sec: f64) -> String {
    let sec = sec.max(0.0) as u64;
    let (h, m, s) = (sec / 3600, sec % 3600 / 60, sec % 60);
    if h > 0 { format!("{h}h {m:02}m {s:02}s") } else { format!("{m}m {s:02}s") }
}

fn norm(path: &str) -> String {
    let raw = path.trim();
    if raw.is_empty() {
        return String::new();
    }
    project_root_path(raw).map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| raw.to_string())
}

fn fold(path: &str) -> String {
    let p = if cfg!(windows) { path.replace('/', "\\").to_lowercase() } else { path.to_string() };
    p.trim_end_matches(std::path::MAIN_SEPARATOR).to_string()
}

/// One path is the other or lies inside it.
pub(crate) fn same_or_nested(a: &str, b: &str) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    let (a, b, sep) = (fold(a), fold(b), std::path::MAIN_SEPARATOR);
    a == b || a.starts_with(&format!("{b}{sep}")) || b.starts_with(&format!("{a}{sep}"))
}

fn is_uplugin(path: &Path) -> bool {
    path.is_file() && path.extension().is_some_and(|e| e.to_string_lossy().eq_ignore_ascii_case("uplugin"))
}

/// `project_kind.is_island_identity` (both the status match and `_resolve_project_root_arg`):
/// the live mount is one of the island's names (its `.uefnproject` plugins and title, its
/// `.uplugin` stems, flat and under `Plugins/*/`, its folder). Blocking: it reads the island.
#[allow(clippy::disallowed_methods)] // a few small reads of one island folder
pub(crate) fn is_island_identity(root: &Path, mount: &str) -> bool {
    let needle = mount.trim().to_lowercase();
    let mut names = vec![root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()];
    // The old layout: `<root>/Plugins/<plugin>/<plugin>.uplugin`.
    for plugin in std::fs::read_dir(root.join("Plugins")).into_iter().flatten().flatten() {
        for entry in std::fs::read_dir(plugin.path()).into_iter().flatten().flatten() {
            if is_uplugin(&entry.path()) {
                names.extend(entry.path().file_stem().map(|s| s.to_string_lossy().into_owned()));
            }
        }
    }
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let path = entry.path();
        let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
        if ext == "uplugin" {
            names.extend(path.file_stem().map(|s| s.to_string_lossy().into_owned()));
        } else if ext == "uefnproject" {
            let bytes = std::fs::read(&path).unwrap_or_default();
            let data: Value = serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes)).unwrap_or_default();
            names.extend(data["title"].as_str().map(String::from));
            names.extend(data["plugins"].as_array().into_iter().flatten().filter_map(|p| p["name"].as_str().map(String::from)));
        }
    }
    !needle.is_empty() && names.iter().any(|n| n.trim().to_lowercase() == needle)
}

/// `_project_from_health`: (dir, name, match) from GET health.
fn project_from_health(health: &Value, selected_root: &str) -> (String, String, bool) {
    let s = |k: &str| health[k].as_str().unwrap_or_default().trim().to_string();
    let mut name = s("project_name");
    if RESERVED_MOUNTS.contains(&name.to_lowercase().as_str()) {
        name.clear();
    }
    let dir = Some(s("project_dir")).filter(|d| !d.is_empty()).map(|d| norm(&d)).unwrap_or_default();
    let selected = norm(selected_root);
    let mut matched = true;
    // A folder project is not an island, so UEFN having one open is no mismatch.
    if !name.is_empty() && !selected.is_empty() && has_uefnproject(Path::new(&selected)) {
        let island_dir = s("island_dir");
        matched = (!island_dir.is_empty() && same_or_nested(&norm(&island_dir), &selected)) || is_island_identity(Path::new(&selected), &name);
    }
    (dir, name, matched)
}

/// `fetch_listener_status`. `epic_url`: the Epic MCP whose port says "MCP online".
/// ponytail: the Epic probe is a TCP connect (no `epic_mcp_enabled`, port owner or setup
/// steps); UEFN beta access, the island mount and the plugin rows
/// are not read here.
pub async fn fetch(selected_root: &str, epic_url: &str) -> Value {
    let client = listener();
    let running = super::island_host::uefn_running().await;
    // `listener_get_health`: no UEFN process, no connection.
    let health = if running { client.health(HEALTH_TIMEOUT_S).await.filter(|h| h["status"] == "ok") } else { None };
    let h = health.clone().unwrap_or_default();
    let online = health.is_some();
    let busy = online && h["busy"].as_bool().unwrap_or(false);
    let tick_age = if online { h["tick_age_sec"].as_f64() } else { None };
    let current = if online { h["current_command"].as_str().unwrap_or_default().to_string() } else { String::new() };
    let in_window = if online { h["in_window_sec"].as_f64().unwrap_or(0.0) } else { 0.0 };
    let stale = online && !busy && tick_age.is_some_and(|age| age > WEDGE_TICK_AGE_S);
    let wedged = if stale {
        STALE_STREAK.fetch_add(1, Ordering::Relaxed) + 1 >= 2
    } else {
        STALE_STREAK.store(0, Ordering::Relaxed);
        false
    };
    let uptime = if online { h["uptime_sec"].as_f64().unwrap_or(0.0) } else { 0.0 };
    let uefn_open = online || running;
    let epic_online = super::revive::epic_online(epic_url).await;

    let mut text = if wedged {
        "Listener wedged — call reload_listener once, then stay on workspace_*".to_string()
    } else if busy {
        let cmd = if current.is_empty() { String::new() } else { format!(" · {current}") };
        if in_window >= 3.0 {
            format!("Online · held by a UEFN popup for {in_window:.0} s{cmd}: call uefn_popups, then uefn_popup_press")
        } else {
            format!("Online · busy (editor command running{cmd})")
        }
    } else if online && uptime != 0.0 {
        format!("Online · up {}", uptime_text(uptime))
    } else if online {
        "Online".into()
    } else if uefn_open {
        "Offline — UEFN is open; Ducky links to it by itself about a minute after the island loads".into()
    } else {
        "Offline — open UEFN + deploy listener".into()
    };
    text.push_str(if epic_online { " · UEFN MCP online" } else { " · UEFN MCP offline" });

    let selected = norm(selected_root);
    let (mut dir, mut name, mut matched) = (String::new(), String::new(), true);
    if online {
        (dir, name, matched) = project_from_health(&h, selected_root);
        let mut c = cache();
        if !name.is_empty() || !dir.is_empty() {
            c.project = Some(json!({"selected_root": selected, "dir": dir, "name": name, "match": matched}));
        } else if let Some(p) = c.project.as_ref().filter(|p| p["selected_root"] == selected.as_str()) {
            (dir, name, matched) = (p["dir"].as_str().unwrap_or_default().into(), p["name"].as_str().unwrap_or_default().into(), p["match"] != false);
        }
    }
    json!({
        "online": online, "wedged": wedged, "busy": busy, "version": version(), "uptime_sec": uptime, "status_text": text,
        "uefn_project_dir": dir, "uefn_project_name": name, "project_match": matched, "selected_project_mount": "",
        "port": client.port(), "tick_age_sec": tick_age, "current_command": current, "in_window_sec": in_window,
        "uefn_running": uefn_open, "epic_mcp_online": epic_online, "epic_mcp_reason": "", "epic_mcp_url": epic_url,
        "epic_mcp_editor": "", "epic_mcp_setup_steps": [], "epic_mcp_note": "", "uefn_python_editor_scripting": false,
        "uefn_mcp_toolsets": false, "python_and_toolsets": false, "listener_init_race": false, "beta_access_note": "",
    })
}

/// A project switch drops the cached island and the stale-tick streak.
pub fn forget_project() {
    cache().project = None;
    STALE_STREAK.store(0, Ordering::Relaxed);
}

/// The last fetched status, or None before any fetch. Never contacts UEFN.
pub fn last_status() -> Option<Value> {
    cache().value.clone()
}

/// Fetch now in the background; a refresh during a fetch runs one more after it.
pub fn refresh(api: Arc<Api>, epic_url: &'static str) {
    {
        let mut c = cache();
        if c.inflight {
            c.again = true;
            return;
        }
        c.inflight = true;
    }
    tokio::spawn(async move {
        loop {
            let root = settings_root(&api).await;
            let result = with_plugin_rows(fetch(&root, epic_url).await);
            sweep_inits(&api, &root).await;
            crate::panel_rest::presence::note_listener_online(result["online"] == true);
            let mode = if result["wedged"] == true { "wedged" } else if result["online"] == true { "online" } else { "offline" };
            crate::api::usage_events::uefn_mode(&api, mode, result["uefn_running"].as_bool()).await;
            let again = {
                let mut c = cache();
                c.value = Some(result.clone());
                let again = std::mem::take(&mut c.again);
                c.inflight = again;
                again
            };
            api.publish(vec![json!({"type": "listener_status", "status": result})]);
            if !again {
                return;
            }
        }
    });
}

/// When each island was last swept: once a minute per island, for the whole process.
static SWEPT: Mutex<Vec<(String, std::time::Instant)>> = Mutex::new(Vec::new());

/// The status's island sweep: Ducky's init put back on the selected island and every known
/// one (a Fortnite update or a refused write is healed), at most once a minute.
async fn sweep_inits(api: &Api, root: &str) {
    let Ok(island) = super::deploy::resolve_root(Path::new(root.trim())) else { return };
    if root.trim().is_empty() || !has_uefnproject(&island) {
        return;
    }
    let key = island.to_string_lossy().to_lowercase();
    {
        let mut swept = SWEPT.lock().unwrap_or_else(|e| e.into_inner());
        if swept.iter().any(|(k, at)| *k == key && at.elapsed().as_secs_f64() < 60.0) {
            return;
        }
        swept.retain(|(k, _)| *k != key);
        swept.push((key, std::time::Instant::now()));
    }
    let known = super::deploy::known_roots(api).await;
    let _ = tokio::task::spawn_blocking(move || super::deploy::refresh_inits(&island, &known)).await;
}

async fn settings_root(api: &Api) -> String {
    let fields = match api.repos.settings().await {
        Ok(settings) => settings.load_fields().await.unwrap_or_default(),
        Err(_) => Map::new(),
    };
    fields.get("uefn_project_root").and_then(Value::as_str).unwrap_or_default().to_string()
}

/// `get_listener_status(refresh=False)`: the last status at once; `refresh` also fetches.
async fn get_listener_status(api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    if crate::store::pyjson::truthy(args.get("refresh").unwrap_or(&Value::Null)) {
        refresh(Arc::clone(&api), crate::mcp::nested::EPIC_MCP_DEFAULT_URL);
    }
    Ok(with_plugin_rows(last_status().unwrap_or_else(placeholder)))
}

pub fn methods() -> Vec<(&'static str, Method)> {
    vec![("get_listener_status", Method { run: |api, args| Box::pin(get_listener_status(api, args)), reach: Reach::Anyone })]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_status_names_the_apps_version_and_empty_plugin_rows() {
        let status = with_plugin_rows(json!({"version": crate::api::site::app_version(), "plugin_connections": [1]}));
        assert_eq!((&status["plugin_connections"], &status["plugin_people"]), (&json!([1]), &json!([])));
        assert_ne!(crate::api::site::app_version(), env!("CARGO_PKG_VERSION"));
        if std::env::var("UEFN_DUCKY_APP_VERSION").is_err() {
            assert_eq!(version(), crate::api::site::app_version());
        }
    }

    #[test]
    fn uptime_reads_like_python() {
        assert_eq!((uptime_text(65.0), uptime_text(3725.0)), ("1m 05s".to_string(), "1h 02m 05s".to_string()));
    }

    #[test]
    fn a_nested_path_is_the_same_island() {
        let sep = std::path::MAIN_SEPARATOR;
        let (root, inner) = (format!("{sep}a{sep}Island"), format!("{sep}a{sep}Island{sep}Plugins{sep}X"));
        assert!(same_or_nested(&root, &inner) && same_or_nested(&inner, &root));
        assert!(!same_or_nested(&root, &format!("{sep}a{sep}Island2")));
    }

    #[test]
    fn every_name_the_island_declares_matches_its_nested_plugins_too() {
        let root = std::env::temp_dir().join(format!("ducky-identity-{}", crate::api::uuid4())).join("OldIsland");
        std::fs::create_dir_all(root.join("Plugins").join("DarkPlugin")).unwrap();
        std::fs::write(root.join("OldIsland.uefnproject"), "\u{feff}{\"title\": \"My Title\", \"plugins\": [{\"name\": \"86ef-guid\", \"bIsRoot\": true}]}").unwrap();
        std::fs::write(root.join("Flat.uplugin"), "{}").unwrap();
        std::fs::write(root.join("Plugins").join("DarkPlugin").join("DarkPlugin.uplugin"), "{}").unwrap();
        for (name, hit) in [("86ef-guid", true), ("my title", true), ("OldIsland", true), ("Flat", true), ("darkplugin", true), ("Plugins", false), ("", false)] {
            assert_eq!(is_island_identity(&root, name), hit, "{name}");
        }
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }
}
