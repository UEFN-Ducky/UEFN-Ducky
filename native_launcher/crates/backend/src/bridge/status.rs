//! The UEFN listener status (`bridge/status.py` `fetch_listener_status` and
//! `lag/listener_status_cache.py`): online, wedged, busy, uptime and the island match, from
//! the listener's GET health alone (a POST queues on the editor's game thread). Beside it:
//! Epic's MCP as the probe finds it (`mcp::epic`: which editor holds the port, why it is
//! off and the steps that turn it on) and what the selected project's own files say.
//!
//! A read never fetches: `get_listener_status` returns the last status at once, and only a
//! refresh fetches, in the background. Many refreshes at once start one fetch; a refresh
//! during a fetch runs one more. The header reads the status again on its own timer.
//!
//! The plugins' rows (Blender, Adobe…, the team's people) are added at each read, never kept
//! in the UEFN status: the last rows at once, asked again from the plugin hosts behind it.

use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use super::listener::listener;
use crate::api::project_paths::{has_uefnproject, island_mount_name, project_root_path};
use crate::api::{Api, Method, Reach};
use crate::mcp::epic;
use crate::mcp::nested::EPIC_MCP_DEFAULT_URL;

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

/// The plugin host's op that answers `attach_plugin_connections`' two lists.
pub const PLUGIN_ROWS_OP: &str = "plugin_connections";
/// While somebody reads, the hosts are asked at most this often (`_CONNECTION_CACHE_TTL_S`
/// keeps each plugin's own probe as long).
const PLUGIN_ROWS_EVERY: Duration = Duration::from_secs(30);
/// A host that doesn't answer in this long keeps its last rows.
const PLUGIN_ROWS_WAIT: Duration = Duration::from_secs(5);

/// One host's answer, on its way.
type Asked = Pin<Box<dyn Future<Output = Result<Value, String>> + Send>>;

/// Each plugin host's last rows, and when they were last asked for.
#[derive(Default)]
struct PluginRows {
    /// (host: "" for the shared one, else its plugin; Connections rows; Online sections), in
    /// the order the hosts first answered.
    hosts: Vec<(String, Vec<Value>, Vec<Value>)>,
    asked: Option<Instant>,
    asking: bool,
}

impl PluginRows {
    /// A host's answer replaces its rows; one that failed or timed out keeps its last.
    fn keep(&mut self, host: &str, answer: Result<Value, String>) {
        let Ok(answer) = answer else { return };
        let list = |key: &str| answer[key].as_array().cloned().unwrap_or_default();
        let row = (host.to_string(), list("plugin_connections"), list("plugin_people"));
        match self.hosts.iter_mut().find(|(at, _, _)| at == host) {
            Some(slot) => *slot = row,
            None => self.hosts.push(row),
        }
    }

    /// Every host's rows, joined.
    fn joined(&self) -> (Value, Value) {
        let connections: Vec<Value> = self.hosts.iter().flat_map(|(_, rows, _)| rows.iter().cloned()).collect();
        let people: Vec<Value> = self.hosts.iter().flat_map(|(_, _, sections)| sections.iter().cloned()).collect();
        (Value::Array(connections), Value::Array(people))
    }

    /// Whether to ask now: never beside a running ask, and at most every [`PLUGIN_ROWS_EVERY`].
    fn start_ask(&mut self, now: Instant) -> bool {
        if self.asking || self.asked.is_some_and(|at| now.saturating_duration_since(at) < PLUGIN_ROWS_EVERY) {
            return false;
        }
        self.asking = true;
        self.asked = Some(now);
        true
    }
}

type Rows = Arc<Mutex<PluginRows>>;

static PLUGIN_ROWS: LazyLock<Rows> = LazyLock::new(Rows::default);

fn held(rows: &Rows) -> MutexGuard<'_, PluginRows> {
    rows.lock().unwrap_or_else(|e| e.into_inner())
}

/// `status` with the plugins' rows as they were last heard (empty before any answer); the
/// hosts are asked again behind this read when it is time. Never waits, never asks UEFN.
pub(crate) fn with_plugin_rows(status: Value) -> Value {
    ask_behind(&PLUGIN_ROWS, pool_asks);
    rows_into(&PLUGIN_ROWS, status)
}

fn rows_into(rows: &Rows, mut status: Value) -> Value {
    let (connections, people) = held(rows).joined();
    if status.is_object() {
        status["plugin_connections"] = connections;
        status["plugin_people"] = people;
    }
    status
}

/// Ask every host `asks` gives, each on its own: one that hangs holds only its own rows.
fn ask_behind(rows: &Rows, asks: impl FnOnce() -> Vec<(String, Asked)>) {
    if tokio::runtime::Handle::try_current().is_err() || !held(rows).start_ask(Instant::now()) {
        return;
    }
    let (asks, rows) = (asks(), Arc::clone(rows));
    tokio::spawn(async move {
        let each: Vec<_> = asks
            .into_iter()
            .map(|(host, ask)| {
                let rows = Arc::clone(&rows);
                tokio::spawn(async move {
                    let answer = ask.await;
                    held(&rows).keep(&host, answer);
                })
            })
            .collect();
        for one in each {
            let _ = one.await;
        }
        held(&rows).asking = false;
    });
}

/// The plugin hosts that run now: the shared one and each isolated plugin's. A host that
/// isn't running is never started for this; its last rows stand.
fn pool_asks() -> Vec<(String, Asked)> {
    let Some(pool) = crate::plugins::pool() else { return Vec::new() };
    let hosts = std::iter::once((String::new(), Arc::clone(&pool.shared))).chain(pool.own.iter().map(|(id, host)| (id.clone(), Arc::clone(host))));
    // `request`, not `call`: asking for rows is no use of the host, so it still idles out.
    hosts.filter(|(_, host)| host.running()).map(|(id, host)| (id, Box::pin(async move { host.request(PLUGIN_ROWS_OP, json!({}), PLUGIN_ROWS_WAIT).await }) as Asked)).collect()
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

/// What the selected project's own files say.
#[derive(Default)]
struct Selected {
    /// An Unreal Engine project: its editor is Unreal Editor, and it never uses the listener.
    unreal: bool,
    /// The island's Beta Access switch for Python Editor Scripting.
    python: bool,
    /// What to do when Python is off beside an old Toolsets switch.
    note: String,
    /// The name UEFN mounts the island's content under: the other side of `project_match`.
    mount: String,
}

/// Blocking: it reads the project folder.
fn selected_project(selected_root: &str) -> Selected {
    let root = selected_root.trim();
    if root.is_empty() {
        return Selected::default();
    }
    let beta = crate::app_services::uefn_beta::read(root);
    let (python, toolsets) = (beta["python_editor_scripting"] == true, beta["uefn_mcp_toolsets"] == true);
    // The old Toolsets switch is not in the status: UEFN's MCP runs without it, and agents that
    // read it "off" stopped and told the person to enable a setting UEFN no longer has.
    let base = project_root_path(root).unwrap_or_else(|_| std::path::PathBuf::from(root));
    Selected {
        unreal: epic::expected_editor(root) == epic::EDITOR_UNREAL,
        python,
        note: if toolsets && !python { beta["agent_note"].as_str().unwrap_or_default().to_string() } else { String::new() },
        mount: if has_uefnproject(&base) { island_mount_name(&base) } else { String::new() },
    }
}

/// The status text's Epic part: which editor's MCP it is, and why it is off.
fn epic_words(online: bool, reason: &str, editor: &str, unreal_project: bool) -> String {
    let held = epic::editor_label(editor);
    // No editor on the port: the one this project's work belongs in.
    let wanted = epic::editor_label(if editor.is_empty() && unreal_project { epic::EDITOR_UNREAL } else { editor });
    match (online, reason) {
        (true, _) => format!(" · {held} MCP online"),
        (_, "other_editor") => format!(" · MCP port held by {held}"),
        (_, "port_taken") => " · MCP port taken by another program".into(),
        (_, "disabled") => format!(" · {wanted} MCP disabled (Settings → MCPs)"),
        _ => format!(" · {wanted} MCP offline"),
    }
}

/// `fetch_listener_status`. `epic_url`: Epic's own address means the stored server, found by
/// the probe; any other is a test's stand-in, looked at alone.
pub async fn fetch(selected_root: &str, epic_url: &str) -> Value {
    let found = if epic_url == EPIC_MCP_DEFAULT_URL {
        epic::probe(Some(selected_root).filter(|root| !root.trim().is_empty()), epic::PROBE_CACHE_S).await
    } else {
        epic::probe_stand_in(selected_root, epic_url, "").await
    };
    fetch_with(selected_root, found).await
}

/// [`fetch`] beside a given answer of Epic's probe.
/// ponytail: the plugin rows are not read here. `listener_init_race` is never set: the old
/// flag called every enabled island's normal minute of linking a race, and the header then
/// showed that instead of what to do.
pub async fn fetch_with(selected_root: &str, found: Value) -> Value {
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
    let root = selected_root.to_string();
    let project = tokio::task::spawn_blocking(move || selected_project(&root)).await.unwrap_or_default();
    let said = |key: &str| found[key].as_str().unwrap_or_default().to_string();
    let (epic_online, reason, editor) = (found["epic_mcp_online"] == true, said("epic_mcp_reason"), said("epic_mcp_editor"));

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
    } else if project.unreal {
        "Unreal project".into()
    } else if uefn_open {
        "Offline — UEFN is open; Ducky links to it by itself about a minute after the island loads".into()
    } else {
        "Offline — open UEFN + deploy listener".into()
    };
    text.push_str(&epic_words(epic_online, &reason, &editor, project.unreal));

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
        "uefn_project_dir": dir, "uefn_project_name": name, "project_match": matched, "selected_project_mount": project.mount,
        "port": client.port(), "tick_age_sec": tick_age, "current_command": current, "in_window_sec": in_window,
        "uefn_running": uefn_open, "epic_mcp_online": epic_online, "epic_mcp_reason": reason, "epic_mcp_url": said("epic_mcp_url"),
        "epic_mcp_editor": editor, "epic_mcp_setup_steps": found["epic_mcp_setup_steps"].as_array().cloned().unwrap_or_default(),
        "epic_mcp_note": said("epic_mcp_note"), "uefn_python_editor_scripting": project.python,
        "listener_init_race": false, "beta_access_note": project.note,
    })
}

/// The one thing an agent does next, from a status ([`fetch`]'s answer); "" when all works.
/// Several fields have to be read together for it, and agents read one of them wrong and gave up.
pub fn next_step(status: &Value) -> String {
    if status["wedged"] == true {
        return "The listener is stuck: call reload_listener once, then stay on workspace_* tools.".into();
    }
    let uefn_open = status["uefn_running"] == true;
    let epic_step = epic::next_step(status, uefn_open);
    if !epic_step.is_empty() {
        return epic_step;
    }
    if status["online"] == true {
        return match status["project_match"] == false {
            true => "UEFN has another island open than the one selected in Ducky, and editor tools change the open one. If the task is \
                     for the selected island, call ducky_restart_uefn (it asks the person)."
                .into(),
            false => String::new(),
        };
    }
    match uefn_open && status["epic_mcp_editor"] != epic::EDITOR_UNREAL {
        true => "unreal__* tools work now (through ducky_call_tool when they are not in your list). For Ducky's own editor tools call \
                 reload_listener once: it links the open UEFN again."
            .into(),
        false => String::new(),
    }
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

/// The mode the window was last told: its tray icon and its windows' icons show it.
static TOLD: Mutex<&str> = Mutex::new("");

/// True when `mode` is news for the window.
fn is_new(told: &Mutex<&'static str>, mode: &'static str) -> bool {
    std::mem::replace(&mut *told.lock().unwrap_or_else(|e| e.into_inner()), mode) != mode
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
            let result = fetch(&root, epic_url).await;
            sweep_inits(&api, &root).await;
            crate::panel_rest::presence::note_listener_online(result["online"] == true);
            let mode = if result["wedged"] == true { "wedged" } else if result["online"] == true { "online" } else { "offline" };
            if is_new(&TOLD, mode) {
                crate::launcher_event("uefn_mode", json!({"mode": mode}));
            }
            crate::api::usage_events::uefn_mode(&api, mode, result["uefn_running"].as_bool()).await;
            let again = {
                let mut c = cache();
                c.value = Some(result);
                let again = std::mem::take(&mut c.again);
                c.inflight = again;
                again
            };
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
    fn the_window_hears_a_connection_state_once() {
        let told = Mutex::new("");
        let news: Vec<bool> = ["offline", "offline", "online", "online", "wedged", "online"].map(|mode| is_new(&told, mode)).into();
        assert_eq!(news, [true, false, true, false, true, true]);
    }

    #[test]
    fn the_status_names_the_apps_version_and_empty_plugin_rows_before_any_host_answered() {
        let status = rows_into(&Rows::default(), json!({"version": crate::api::site::app_version(), "plugin_connections": [1]}));
        assert_eq!((&status["plugin_connections"], &status["plugin_people"]), (&json!([]), &json!([])), "never a row kept in the UEFN status");
        assert_ne!(crate::api::site::app_version(), env!("CARGO_PKG_VERSION"));
        if std::env::var("UEFN_DUCKY_APP_VERSION").is_err() {
            assert_eq!(version(), crate::api::site::app_version());
        }
    }

    #[test]
    fn the_text_says_which_editors_mcp_it_is_and_why_it_is_off() {
        assert_eq!(epic_words(true, "", "uefn", false), " · UEFN MCP online");
        assert_eq!(epic_words(true, "", "unreal", false), " · Unreal Editor MCP online");
        assert_eq!(epic_words(true, "", "", true), " · UEFN MCP online", "an unknown editor on the port reads as before");
        assert_eq!(epic_words(false, "other_editor", "unreal", false), " · MCP port held by Unreal Editor");
        assert_eq!(epic_words(false, "other_editor", "uefn", true), " · MCP port held by UEFN");
        assert_eq!(epic_words(false, "port_taken", "", false), " · MCP port taken by another program");
        assert_eq!(epic_words(false, "disabled", "", false), " · UEFN MCP disabled (Settings → MCPs)");
        assert_eq!(epic_words(false, "unreachable", "", false), " · UEFN MCP offline");
        assert_eq!(epic_words(false, "unreachable", "", true), " · Unreal Editor MCP offline");
    }

    #[test]
    fn the_next_step_reads_the_whole_status_so_an_agent_need_not() {
        let mut status = json!({"online": true, "wedged": false, "project_match": true, "uefn_running": true, "epic_mcp_online": true, "epic_mcp_editor": "uefn",
                                "epic_mcp_setup_steps": []});
        assert_eq!(next_step(&status), "", "all works");
        status["project_match"] = json!(false);
        assert!(next_step(&status).starts_with("UEFN has another island open"));
        status["online"] = json!(false);
        assert!(next_step(&status).contains("reload_listener once") && next_step(&status).starts_with("unreal__* tools work now"));
        status["epic_mcp_editor"] = json!("unreal");
        assert_eq!(next_step(&status), "", "an Unreal project never uses the listener");
        status["epic_mcp_online"] = json!(false);
        status["epic_mcp_reason"] = json!("unreachable");
        status["epic_mcp_setup_steps"] = json!(epic::EPIC_MCP_SETUP_STEPS);
        assert!(next_step(&status).starts_with("UEFN is open but its MCP does not answer."));
        status["uefn_running"] = json!(false);
        assert!(next_step(&status).starts_with("UEFN is closed."));
        status["wedged"] = json!(true);
        assert!(next_step(&status).starts_with("The listener is stuck"));
    }

    #[test]
    fn the_selected_projects_files_say_its_switches_its_mount_and_its_editor() {
        let base = std::env::temp_dir().join(format!("ducky-selected-{}", crate::api::uuid4()));
        let (island, game) = (base.join("Isle"), base.join("Game"));
        std::fs::create_dir_all(&island).unwrap();
        std::fs::create_dir_all(&game).unwrap();
        std::fs::write(game.join("Game.uproject"), "{}").unwrap();
        let write = |switches: Value| {
            let project = json!({"plugins": [{"name": "mount-guid", "bIsRoot": true}], "dataSets": {"experimental": switches}});
            std::fs::write(island.join("Isle.uefnproject"), project.to_string()).unwrap();
            selected_project(&island.to_string_lossy())
        };
        // Python alone is an enabled island's normal state: nothing to say about the old Toolsets switch.
        let python_only = write(json!({"pythonExperimental": {"bEnablePythonForProject": true}}));
        assert!(python_only.python && python_only.note.is_empty() && !python_only.unreal);
        assert_eq!(python_only.mount, "mount-guid");
        let toolsets_only = write(json!({"toolsets": {"bEnableToolsetsForProject": true}}));
        assert!(!toolsets_only.python && toolsets_only.note.contains("enable Python Editor Scripting"), "the listener needs Python");
        let both = write(json!({"pythonExperimental": {"bEnablePythonForProject": true}, "toolsets": {"bEnableToolsetsForProject": true}}));
        assert!(both.python && both.note.is_empty());
        let neither = write(json!({}));
        assert!(!neither.python && neither.note.is_empty());
        let unreal = selected_project(&game.to_string_lossy());
        assert!(unreal.unreal && unreal.mount.is_empty() && !unreal.python);
        assert!(!selected_project("  ").unreal);
        let _ = std::fs::remove_dir_all(base);
    }

    fn answer(connections: Value, people: Value) -> Result<Value, String> {
        Ok(json!({"plugin_connections": connections, "plugin_people": people}))
    }

    fn ready(host: &str, said: Result<Value, String>) -> (String, Asked) {
        (host.to_string(), Box::pin(async move { said }))
    }

    /// Until `done` holds or 2 s pass.
    async fn until(rows: &Rows, done: impl Fn(&PluginRows) -> bool) {
        let waited = tokio::time::timeout(Duration::from_secs(2), async {
            while !done(&held(rows)) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        waited.await.expect("the hosts' answers arrive");
    }

    #[test]
    fn rows_from_two_hosts_are_joined_and_a_failed_answer_keeps_the_last() {
        let rows = Rows::default();
        let blender = json!({"id": "blender", "label": "Blender MCP", "online": true, "detail": "Connected · localhost:9876"});
        let adobe = json!({"id": "adobe", "label": "Photoshop", "online": false});
        let team = json!({"id": "team", "label": "Team", "people": [{"id": "a", "name": "Ana", "online": true}]});
        held(&rows).keep("", answer(json!([blender]), json!([team])));
        held(&rows).keep("adobe", answer(json!([adobe]), json!([])));
        let status = rows_into(&rows, json!({"online": true}));
        assert_eq!(status["plugin_connections"], json!([blender, adobe]));
        assert_eq!(status["plugin_people"], json!([team]));
        assert_eq!(status["online"], true);
        held(&rows).keep("adobe", Err("the plugin host did not answer plugin_connections in 5 s".into()));
        assert_eq!(rows_into(&rows, json!({}))["plugin_connections"], json!([blender, adobe]), "its last rows stand");
        held(&rows).keep("adobe", answer(json!([]), json!([])));
        assert_eq!(rows_into(&rows, json!({}))["plugin_connections"], json!([blender]), "an answer with none clears them");
    }

    #[tokio::test]
    async fn a_host_that_fails_or_hangs_doesnt_hold_the_status_back() {
        let rows = Rows::default();
        let blender = json!({"id": "blender", "online": true});
        let stuck: (String, Asked) = ("stuck".into(), Box::pin(std::future::pending()));
        let asks = vec![stuck, ready("broken", Err("the plugin host stopped".into())), ready("", answer(json!([blender]), json!([])))];
        let started = Instant::now();
        ask_behind(&rows, move || asks);
        let first = rows_into(&rows, json!({"online": false}));
        assert!(started.elapsed() < Duration::from_millis(200), "the read waits on no host");
        assert_eq!(first["plugin_connections"], json!([]), "nothing heard yet: empty");
        until(&rows, |r| !r.hosts.is_empty()).await;
        assert_eq!(rows_into(&rows, json!({}))["plugin_connections"], json!([blender]), "the answering host's rows, beside the stuck one");
        assert!(held(&rows).asking, "the stuck host still holds its own ask");
        let mut asked_again = false;
        ask_behind(&rows, || {
            asked_again = true;
            Vec::new()
        });
        assert!(!asked_again, "no second ask beside a running one");
    }

    #[tokio::test]
    async fn blender_opened_later_shows_at_the_next_read() {
        let rows = Rows::default();
        ask_behind(&rows, || vec![ready("", answer(json!([]), json!([])))]);
        until(&rows, |r| !r.asking).await;
        assert_eq!(rows_into(&rows, json!({}))["plugin_connections"], json!([]));
        // Within 30 s the hosts are not asked again.
        let mut asked = false;
        ask_behind(&rows, || {
            asked = true;
            Vec::new()
        });
        assert!(!asked, "at most every 30 s");
        // Blender is opened; the next read past the 30 s asks, and the read after it shows it.
        held(&rows).asked = Instant::now().checked_sub(PLUGIN_ROWS_EVERY);
        let blender = json!({"id": "blender", "online": true, "detail": "Connected · localhost:9876"});
        let said = blender.clone();
        ask_behind(&rows, move || vec![ready("", answer(json!([said]), json!([])))]);
        until(&rows, |r| !r.asking).await;
        assert_eq!(rows_into(&rows, json!({}))["plugin_connections"], json!([blender]));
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
