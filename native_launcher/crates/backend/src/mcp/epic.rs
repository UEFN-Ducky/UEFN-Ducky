//! Epic's in-editor MCP (`mcp_plugins/epic.py`): which editor holds its port, why it is
//! offline and the steps that bring it up.
//!
//! UEFN and Unreal Editor 5.8+ ship the same plugin (server `unreal-mcp`, same default
//! port), so the process that owns the port decides which editor Ducky talks to: island
//! work never goes to Unreal Editor, Unreal project work never goes to UEFN. Unreal Editor
//! belongs on its own port ([`UNREAL_EDITOR_MCP_PORT`]).
//!
//! [`probe`] is a TCP connect only (never an MCP `initialize`), cached [`PROBE_CACHE_S`].
//! ponytail: no `uefn_events.epic_status` here (the header's Epic event has no Rust port
//! yet), and off Windows and Linux the port's owner is unknown, so any editor is accepted.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::nested::{EPIC_MCP_DEFAULT_URL, EPIC_MCP_SERVER_ID};

pub const UNREAL_EDITOR_MCP_PORT: u16 = 8001;
pub const EDITOR_UEFN: &str = "uefn";
pub const EDITOR_UNREAL: &str = "unreal";
pub const PROBE_TIMEOUT_S: f64 = 0.75;
pub const PROBE_CACHE_S: f64 = 5.0;
const OWNER_CACHE_S: f64 = 30.0;
const LOOPBACK_HOSTS: [&str; 3] = ["127.0.0.1", "localhost", "::1"];

pub const EPIC_MCP_SETUP_STEPS: [&str; 4] = [
    "Enable this island in Ducky. That turns on Python and starts Epic MCP.",
    "Open the project in UEFN (restart once if Epic MCP is still off).",
    "In Settings → MCPs keep only one HTTP server on port 8000 (UEFN MCP (Epic) / unreal-mcp). Disable any duplicate custom entry on the same port.",
    "If port 8000 is taken by something else, set Editor Preferences → Model Context Protocol port, then Settings → MCPs unreal-mcp URL to match.",
];

pub const UNREAL_MCP_SETUP_STEPS: [&str; 3] = [
    "In Unreal Editor 5.8 or newer: Edit → Plugins → enable \"Unreal MCP\" and \"All Toolsets\", then restart the editor.",
    "Type ModelContextProtocol.StartServer in the editor console. Ducky finds the server on port 8000 or 8001; no client config files are needed.",
    "Once connected, Ducky moves Unreal Editor's MCP to port 8001 and turns on Auto Start Server, so after one restart it starts by itself and never blocks UEFN on 8000.",
];

pub const UNREAL_MOVED_NOTE: &str =
    "Unreal Editor is on UEFN's port 8000. Ducky set it to 8001: restart Unreal Editor once and both editors can run together.";

/// Ducky tools that duplicate Epic's four toolsets.
pub const EPIC_PRUNED_DUCKY_TOOLS: [&str; 23] = [
    "list_entities", "get_entity_info", "list_scene_component_classes", "get_selected_entities", "select_entities", "create_entity",
    "set_entity_transform", "add_entity_component", "remove_entity_component", "set_entity_component_property",
    "get_entity_component_property", "rename_entity", "set_entity_parent", "duplicate_entity", "destroy_entity", "find_devices",
    "inspect_creative_device", "set_creative_device_fields", "list_creative_devices", "get_device_settings", "set_device_settings",
    "play_in_editor", "stop_pie",
];

/// 43.x `describe_toolset`; 44.00 `describe_toolsets` and `describe_tools`.
const EPIC_READ_TOOLS: [&str; 4] = ["list_toolsets", "describe_toolset", "describe_toolsets", "describe_tools"];
const EPIC_READ_PREFIXES: [&str; 9] = ["list", "get", "describe", "find", "search", "query", "is", "has", "does"];
const EPIC_READ_INNER: [&str; 1] = ["ExportGraph"];

/// A URL's parts as `urlparse` splits them: (scheme, netloc, the rest).
fn split_url(url: &str) -> (&str, &str, &str) {
    let (scheme, after) = match url.find("://") {
        Some(at) if !url[..at].is_empty() && url[..at].chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c)) => (&url[..at], &url[at + 3..]),
        _ => ("", url),
    };
    if scheme.is_empty() {
        return ("", "", url);
    }
    let end = after.find(['/', '?', '#']).unwrap_or(after.len());
    (scheme, &after[..end], &after[end..])
}

/// `urlparse(...).hostname` (lowercased; None when empty) and the port text.
fn host_info(netloc: &str) -> (Option<String>, &str) {
    let info = netloc.rsplit_once('@').map_or(netloc, |(_, h)| h);
    let (host, port) = match info.split_once('[') {
        Some((_, bracketed)) => {
            let (host, rest) = bracketed.split_once(']').unwrap_or((bracketed, ""));
            (host, rest.split_once(':').map_or("", |(_, p)| p))
        }
        None => info.split_once(':').unwrap_or((info, "")),
    };
    (Some(host.to_lowercase()).filter(|h| !h.is_empty()), port)
}

/// `_host_port`: the host (127.0.0.1 when none) and port (443 for https, else 80, when none).
pub fn host_port(url: &str) -> (String, u16) {
    let (scheme, netloc, _) = split_url(url);
    let (host, port) = host_info(netloc);
    let host = host.unwrap_or_else(|| "127.0.0.1".into());
    match port.parse::<u16>().ok().filter(|p| *p != 0) {
        Some(port) => (host, port),
        None => (host, if scheme.eq_ignore_ascii_case("https") { 443 } else { 80 }),
    }
}

/// `with_port`: the URL on another port (user info dropped, as `urlparse._replace` does).
pub fn with_port(url: &str, port: u16) -> String {
    let (scheme, netloc, rest) = split_url(url);
    let host = host_info(netloc).0.unwrap_or_else(|| "127.0.0.1".into());
    let head = if scheme.is_empty() { String::new() } else { format!("{scheme}:") };
    format!("{head}//{host}:{port}{rest}")
}

/// `epic_mcp_url` for the row's URL: UEFN's, a row on Unreal Editor's port meaning UEFN's.
pub fn uefn_url(row_url: &str) -> String {
    let url = row_url.trim();
    if url.is_empty() {
        return EPIC_MCP_DEFAULT_URL.into();
    }
    if host_port(url).1 == UNREAL_EDITOR_MCP_PORT {
        return with_port(url, host_port(EPIC_MCP_DEFAULT_URL).1);
    }
    url.into()
}

/// `uefn` / `unreal` for an editor's image name, `other` for any other program, "" unknown.
pub fn editor_of_process(name: &str) -> &'static str {
    let low = name.trim().to_lowercase();
    if low.is_empty() {
        ""
    } else if low.starts_with("unrealeditorfortnite") {
        EDITOR_UEFN
    } else if low.starts_with("unrealeditor") {
        EDITOR_UNREAL
    } else {
        "other"
    }
}

pub fn editor_label(editor: &str) -> &'static str {
    if editor == EDITOR_UNREAL {
        "Unreal Editor"
    } else {
        "UEFN"
    }
}

#[allow(clippy::disallowed_methods)]
fn has_file(root: &Path, ending: &str) -> bool {
    std::fs::read_dir(root).into_iter().flatten().flatten().any(|e| e.file_name().to_string_lossy().ends_with(ending) && e.path().is_file())
}

/// `expected_editor`: `uefn` for an island, `unreal` for an Unreal Engine project, "" either.
/// Reads the folder: call from `spawn_blocking`.
#[allow(clippy::disallowed_methods)]
pub fn expected_editor(project_root: &str) -> &'static str {
    let root = project_root.trim();
    if root.is_empty() {
        return "";
    }
    let root = Path::new(root);
    if crate::api::project_paths::has_uefnproject(root) {
        EDITOR_UEFN
    } else if root.is_dir() && has_file(root, ".uproject") {
        EDITOR_UNREAL
    } else {
        ""
    }
}

/// `_blocked_steps`.
pub fn blocked_steps(reason: &str, expected: &str, editor: &str, port: u16, process: &str) -> Vec<String> {
    if reason == "port_taken" {
        return vec![
            format!("Port {port} is used by {process}, not an Unreal editor, so the editor's MCP could not start there."),
            format!(
                "Close {process}, or set the editor's Server Port Number (Editor Preferences → General → Model Context Protocol) to a free \
                 port and Settings → MCPs → unreal-mcp URL to match."
            ),
        ];
    }
    if expected == EDITOR_UNREAL {
        return vec![
            format!("Port {port} is held by UEFN, not Unreal Editor, so Ducky sends no Unreal project work there."),
            format!("Start Unreal Editor's MCP (ModelContextProtocol.StartServer in its console); Ducky looks for it on port {UNREAL_EDITOR_MCP_PORT}."),
        ];
    }
    vec![
        format!("Port {port} is held by {}, not UEFN, so Ducky sends no island work there.", editor_label(editor)),
        UNREAL_MOVED_NOTE.into(),
        "Then type ModelContextProtocol.StartServer in UEFN's console, or reopen the island, so UEFN's MCP takes the port.".into(),
    ]
}

/// The probe's decision (`probe_epic_mcp` past its cache). `answer(url)`: None when nothing
/// answers there (or no editor runs on this PC), else the image name of the program
/// listening ("" when not this PC or unknown).
pub fn decide(expected: &str, uefn: &str, enabled: bool, answer: &mut dyn FnMut(&str) -> Option<String>) -> Value {
    let unreal = with_port(uefn, UNREAL_EDITOR_MCP_PORT);
    // Islands only ever look at UEFN's port; Unreal projects try Unreal's port first.
    let candidates: Vec<String> = match expected {
        EDITOR_UEFN => vec![uefn.into()],
        EDITOR_UNREAL => vec![unreal, uefn.into()],
        _ => vec![uefn.into(), unreal],
    };
    let mut blocked: Option<(String, &str, &str, String)> = None;
    let mut picked: Option<(String, &str, String)> = None;
    if enabled {
        for url in &candidates {
            let Some(process) = answer(url) else { continue };
            match editor_of_process(&process) {
                "other" => blocked = blocked.or(Some((url.clone(), "port_taken", "", process))),
                found if !found.is_empty() && !expected.is_empty() && found != expected => blocked = blocked.or(Some((url.clone(), "other_editor", found, process))),
                found => {
                    picked = Some((url.clone(), found, process));
                    break;
                }
            }
        }
    }
    let (url, reason, editor, process) = match (picked, blocked) {
        (Some((url, editor, process)), _) => (url, "", editor, process),
        (None, Some(blocked)) => blocked,
        (None, None) => (candidates[0].clone(), if enabled { "unreachable" } else { "disabled" }, "", String::new()),
    };
    let port = host_port(&url).1;
    let steps: Vec<String> = match reason {
        "" => Vec::new(),
        "disabled" | "unreachable" if expected == EDITOR_UNREAL => UNREAL_MCP_SETUP_STEPS.iter().map(|s| s.to_string()).collect(),
        "disabled" | "unreachable" => EPIC_MCP_SETUP_STEPS.iter().map(|s| s.to_string()).collect(),
        _ => blocked_steps(reason, expected, editor, port, &process),
    };
    json!({
        "epic_mcp_online": reason.is_empty(),
        "epic_mcp_reason": reason,
        "epic_mcp_url": url,
        "epic_mcp_editor": editor,
        "epic_mcp_setup_steps": steps,
        // Unreal Editor on another port than its own: the pool moves it, the person restarts it once.
        "epic_mcp_note": if editor == EDITOR_UNREAL && port != UNREAL_EDITOR_MCP_PORT { UNREAL_MOVED_NOTE } else { "" },
    })
}

/// `epic_tool_mutating`: false for an Epic call that only reads the editor (`list_toolsets`,
/// a `call_tool` whose `tool_name` is a Get/List/Find...), true otherwise.
pub fn epic_tool_mutating(tool: &str, arguments: &Value) -> bool {
    if EPIC_READ_TOOLS.contains(&tool) {
        return false;
    }
    let name = if tool == "call_tool" { crate::store::pyjson::pystr(arguments.get("tool_name").filter(|v| crate::store::pyjson::truthy(v)).unwrap_or(&json!(""))) } else { tool.to_string() };
    let leaf = name.rsplit(['.', ':', '/']).next().unwrap_or_default().trim();
    if leaf.is_empty() {
        return true;
    }
    if EPIC_READ_INNER.contains(&leaf) {
        return false;
    }
    // The first word: up to the first `_` or lower-to-upper step.
    let chars: Vec<char> = leaf.chars().collect();
    let end = (1..chars.len()).find(|&i| chars[i] == '_' || (chars[i].is_ascii_uppercase() && (chars[i - 1].is_ascii_lowercase() || chars[i - 1].is_ascii_digit()))).unwrap_or(chars.len());
    let end = if chars.first() == Some(&'_') { 0 } else { end };
    let word: String = chars[..end].iter().collect::<String>().to_lowercase();
    !EPIC_READ_PREFIXES.contains(&word.as_str())
}

struct Probed {
    at: Instant,
    root: String,
    result: Value,
}

/// port -> (when, pid, start time, image name).
type Owners = HashMap<u16, (Instant, i64, f64, String)>;

static PROBED: LazyLock<Mutex<Option<Probed>>> = LazyLock::new(Mutex::default);
static OWNERS: LazyLock<Mutex<Owners>> = LazyLock::new(Mutex::default);

/// `invalidate_epic_mcp_probe`.
pub fn invalidate() {
    *PROBED.lock().unwrap_or_else(|e| e.into_inner()) = None;
    OWNERS.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

/// The image name of the program listening on `port` here, "" unknown; a cached owner only
/// counts while that same process runs. Walks every socket: call from `spawn_blocking`.
fn port_owner(port: u16, table: &crate::proc::Table) -> String {
    let mut owners = OWNERS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, pid, started, name)) = owners.get(&port) {
        if at.elapsed().as_secs_f64() < OWNER_CACHE_S && table.get(pid).is_some_and(|p| p.started == *started) {
            return name.clone();
        }
    }
    let pids: Vec<i64> = table.keys().copied().collect();
    let owner = crate::sandbox::programs::listening(&pids).into_iter().find(|(_, ports)| ports.contains(&port)).and_then(|(pid, _)| table.get(&pid));
    let (pid, started, name) = owner.map_or((0, 0.0, String::new()), |p| (p.pid, p.started, p.name.clone()));
    owners.insert(port, (Instant::now(), pid, started, name.clone()));
    name
}

async fn tcp_open(host: &str, port: u16) -> bool {
    let connect = tokio::net::TcpStream::connect((host.to_string(), port));
    matches!(tokio::time::timeout(Duration::from_secs_f64(PROBE_TIMEOUT_S), connect).await, Ok(Ok(_)))
}

/// The Epic row's state: (enabled, UEFN's URL).
async fn row() -> (bool, String) {
    let Ok(store) = crate::tools::core::REPOS.store().await else { return (false, EPIC_MCP_DEFAULT_URL.into()) };
    let enabled = super::servers::load(store).await.is_ok_and(|servers| super::servers::enabled_ids(&servers).iter().any(|id| id == EPIC_MCP_SERVER_ID));
    let manifest = super::servers::manifest(store, EPIC_MCP_SERVER_ID).await.ok().flatten();
    // Only headers and env carry `${SECRET:...}` refs: the URL reads the same unresolved.
    let url = manifest.and_then(|m| super::servers::resolve_server_block(&m, &|_| String::new()).ok()).and_then(|b| b.get("url").filter(|u| crate::store::pyjson::truthy(u)).map(crate::store::pyjson::pystr)).unwrap_or_default();
    (enabled, uefn_url(&url))
}

/// `probe_epic_mcp`: `epic_mcp_online`, `_reason`, `_url`, `_editor`, `_setup_steps` and
/// `_note`. `project_root` (default: the panel's project) says which editor the work belongs
/// in; `ttl_s` how old a cached answer may be.
pub async fn probe(project_root: Option<&str>, ttl_s: f64) -> Value {
    if let Some(hit) = PROBED.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        if hit.at.elapsed().as_secs_f64() < ttl_s && project_root.is_none_or(|r| r.trim() == hit.root) {
            return hit.result.clone();
        }
    }
    let root = match project_root {
        Some(root) => root.trim().to_string(),
        None => match crate::bridge::island_host::app() {
            Some(api) => match crate::api::settings::load(api).await {
                Ok(loaded) => loaded.get("uefn_project_root").as_str().unwrap_or_default().trim().to_string(),
                Err(_) => String::new(),
            },
            None => String::new(),
        },
    };
    let (enabled, uefn) = row().await;
    let looked = root.clone();
    let (expected, table) = tokio::task::spawn_blocking(move || (expected_editor(&looked), crate::proc::table())).await.unwrap_or_default();
    // Epic's MCP on this PC can only be up while UEFN or Unreal Editor runs here.
    let editor_here = table.values().any(|p| p.name.to_lowercase().starts_with("unrealeditor"));
    let mut answers: HashMap<String, Option<String>> = HashMap::new();
    if enabled {
        for url in [uefn.clone(), with_port(&uefn, UNREAL_EDITOR_MCP_PORT)] {
            let (host, port) = host_port(&url);
            let local = LOOPBACK_HOSTS.contains(&host.as_str());
            let open = (!local || editor_here) && tcp_open(&host, port).await;
            let answer = match (open, local) {
                (false, _) => {
                    OWNERS.lock().unwrap_or_else(|e| e.into_inner()).remove(&port);
                    None
                }
                (true, false) => Some(String::new()),
                (true, true) => {
                    let table = table.clone();
                    Some(tokio::task::spawn_blocking(move || port_owner(port, &table)).await.unwrap_or_default())
                }
            };
            answers.insert(url, answer);
        }
    }
    // ponytail: both ports are looked at up front (Python stops at the first fit); the
    // decision is the same, a second closed port costs one more short connect.
    let result = decide(expected, &uefn, enabled, &mut |url| answers.get(url).cloned().flatten());
    *PROBED.lock().unwrap_or_else(|e| e.into_inner()) = Some(Probed { at: Instant::now(), root, result: result.clone() });
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_and_words() {
        assert_eq!(host_port("http://127.0.0.1:8000/mcp"), ("127.0.0.1".into(), 8000));
        assert_eq!(host_port("https://Example.com/x"), ("example.com".into(), 443));
        assert_eq!(with_port("http://u:p@LocalHost:8000/mcp?a=1", 8001), "http://localhost:8001/mcp?a=1");
        assert_eq!(uefn_url("http://127.0.0.1:8001/mcp"), "http://127.0.0.1:8000/mcp");
        assert!(!epic_tool_mutating("call_tool", &json!({"tool_name": "EditorToolset.LevelToolset.GetActors"})));
        assert!(!epic_tool_mutating("call_tool", &json!({"toolset_name": "CanvasToolset.CanvasToolset", "tool_name": "ExportGraph"})));
        assert!(epic_tool_mutating("call_tool", &json!({"toolset_name": "CanvasToolset.CanvasCardToolset", "tool_name": "RunCard"})));
        assert!(epic_tool_mutating("call_tool", &json!({"tool_name": "AddToSceneFromClass"})));
        assert!(!epic_tool_mutating("isReady", &json!({})));
        assert_eq!(editor_of_process("UnrealEditorFortnite-Win64-Shipping.exe"), EDITOR_UEFN);
    }
}
