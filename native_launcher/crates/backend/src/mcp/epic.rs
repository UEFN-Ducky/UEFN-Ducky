//! Epic's in-editor MCP (`mcp_plugins/epic.py`): which editor holds its port, why it is
//! offline and the steps that bring it up.
//!
//! UEFN and Unreal Editor 5.8+ ship the same plugin (server `unreal-mcp`, same default
//! port), so the process that owns the port decides which editor Ducky talks to: island
//! work never goes to Unreal Editor, Unreal project work never goes to UEFN. Unreal Editor
//! belongs on its own port ([`UNREAL_EDITOR_MCP_PORT`]).
//!
//! [`probe`] is a TCP connect only (never an MCP `initialize`), cached [`PROBE_CACHE_S`]: the
//! ports are looked at in the order the work would use them, and the first that fits ends
//! the look. [`target`] and [`uefn_target`] say from that answer where a call goes, so none
//! reaches the other editor or another program on the port.
//! ponytail: off Windows and Linux the port's owner is unknown, so any editor is accepted.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::nested::{EPIC_MCP_DEFAULT_URL, EPIC_MCP_SERVER_ID};
use crate::app_services::uefn_events;

pub const UNREAL_EDITOR_MCP_PORT: u16 = 8001;
pub const EDITOR_UEFN: &str = "uefn";
pub const EDITOR_UNREAL: &str = "unreal";
pub const PROBE_TIMEOUT_S: f64 = 0.75;
pub const PROBE_CACHE_S: f64 = 5.0;
const OWNER_CACHE_S: f64 = 30.0;
const LOOPBACK_HOSTS: [&str; 3] = ["127.0.0.1", "localhost", "::1"];

pub const EPIC_MCP_SETUP_STEPS: [&str; 4] = [
    "Enable this island in Ducky. That turns on Python and starts Epic MCP.",
    "Open the project in UEFN. Still off: press Start in UEFN's Editor Settings → MCP, or restart UEFN once.",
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

/// `epic._EPIC_READ_PREFIXES`: a tool whose first word is one of these only looks
/// (`list_toolsets`, `GetActors`, `ExportGraph`). From the live name's words, never a list of names.
const EPIC_READ_PREFIXES: [&str; 10] = ["list", "get", "describe", "find", "search", "query", "is", "has", "does", "export"];

/// The four tools the editor's MCP itself has, as its `tools/list` gives them; every toolset's
/// tool is called through them. They stand in until the editor has listed its own: while it
/// loads or is closed the names are found all the same, and a call says what to do. Without
/// them agents read "Unknown tool: unreal__list_toolsets" (Dec 22 2026, UEFN open) and stopped.
pub fn entry_tools() -> Vec<Value> {
    let names = |what: &str| json!({"type": "array", "items": {"type": "string"}, "description": what});
    vec![
        json!({
            "name": "list_toolsets", "description": "List all available toolsets with names and descriptions.",
            "inputSchema": {"type": "object", "properties": {}}, "annotations": {"readOnlyHint": true},
        }),
        json!({
            "name": "describe_toolsets",
            "description": "Get detailed information about one or more toolsets, including tool names and descriptions. Schemas are omitted by default.",
            "inputSchema": {"type": "object", "required": ["toolset_names"], "properties": {
                "toolset_names": names("Names of the toolsets to describe. Use list_toolsets to see available names."),
                "include_schemas": {"type": "boolean", "description": "Include input and output schemas. Defaults to false."},
            }},
            "annotations": {"readOnlyHint": true},
        }),
        json!({
            "name": "describe_tools",
            "description": "Get complete schemas for the listed tools. Use ToolsetName.ToolName for toolset tools, or a bare name for a top-level MCP tool.",
            "inputSchema": {"type": "object", "required": ["tool_names"], "properties": {"tool_names": names("The tools to describe.")}},
            "annotations": {"readOnlyHint": true},
        }),
        json!({
            "name": "call_tool",
            "description": "Call a tool by name. Use list_toolsets, describe_toolsets, and describe_tools to discover available tools and their input schemas.",
            "inputSchema": {"type": "object", "required": ["tool_name"], "properties": {
                "toolset_name": {"type": "string", "description": "Optional. Name of the toolset containing the tool."},
                "tool_name": {"type": "string", "description": "The tool's name, as describe_toolsets gives it."},
                "arguments": {"type": "object", "description": "Arguments to pass to the tool. Must match the tool's input schema. Defaults to an empty object."},
            }},
        }),
    ]
}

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

/// The ports a project's work looks at, in order: an island only UEFN's, an Unreal project
/// Unreal Editor's first.
fn candidates(expected: &str, uefn: &str) -> Vec<String> {
    let unreal = with_port(uefn, UNREAL_EDITOR_MCP_PORT);
    match expected {
        EDITOR_UEFN => vec![uefn.into()],
        EDITOR_UNREAL => vec![unreal, uefn.into()],
        _ => vec![uefn.into(), unreal],
    }
}

/// Whether the program listening is one `expected` work may go to (an unknown one is).
fn fits(expected: &str, process: &str) -> bool {
    match editor_of_process(process) {
        "other" => false,
        found => found.is_empty() || expected.is_empty() || found == expected,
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
    let candidates = candidates(expected, uefn);
    let mut blocked: Option<(String, &str, &str, String)> = None;
    let mut picked: Option<(String, &str, String)> = None;
    if enabled {
        for url in &candidates {
            let Some(process) = answer(url) else { continue };
            let found = editor_of_process(&process);
            if fits(expected, &process) {
                picked = Some((url.clone(), found, process));
                break;
            }
            // The first port that answered but does not fit.
            let (reason, editor) = if found == "other" { ("port_taken", "") } else { ("other_editor", found) };
            blocked = blocked.or(Some((url.clone(), reason, editor, process)));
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

/// What an agent does now while UEFN's MCP is off, from a probe's answer (or the status, which
/// has the same keys): one way out per cause, so nobody polls or repeats the call. "" online.
pub fn next_step(found: &Value, uefn_open: bool) -> String {
    if found["epic_mcp_online"] == true {
        return String::new();
    }
    let steps = &found["epic_mcp_setup_steps"];
    // Unreal Editor's steps and a held port's already name their one way out.
    if *steps != json!(EPIC_MCP_SETUP_STEPS) {
        return steps.as_array().into_iter().flatten().filter_map(Value::as_str).collect::<Vec<_>>().join(" ");
    }
    let step = if found["epic_mcp_reason"] == "disabled" {
        "UEFN's MCP is switched off in Ducky (Settings → MCPs). Ask the person, then call ducky_mcp_set_plugin(\"unreal-mcp\", true) and \
         try once more."
    } else if uefn_open {
        "UEFN is open but its MCP does not answer. While the island still loads, call ducky_wait_uefn_ready once. Still off: \
         exec_console_command(command=\"ModelContextProtocol.StartServer\") starts it, or the person presses Start in UEFN's Editor \
         Settings → MCP. Then check ducky_get_status once; if it is still off, tell the person and go on with work that needs no editor."
    } else {
        "UEFN is closed. Go on with everything that needs no editor (files, Verse, plans). For a step that needs it, call \
         ducky_launch_uefn (it asks the person), then ducky_wait_uefn_ready once."
    };
    step.into()
}

/// `epic_tool_mutating`: false for an Epic call that only reads the editor (`list_toolsets`,
/// a `call_tool` whose `tool_name` is a Get/List/Find...), true otherwise.
pub fn epic_tool_mutating(tool: &str, arguments: &Value) -> bool {
    let name = if tool == "call_tool" { crate::store::pyjson::pystr(arguments.get("tool_name").filter(|v| crate::store::pyjson::truthy(v)).unwrap_or(&json!(""))) } else { tool.to_string() };
    let leaf = name.rsplit(['.', ':', '/']).next().unwrap_or_default().trim();
    if leaf.is_empty() {
        return true;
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

/// The last probe's answer while it is under `max_age_s` old; never probes.
pub fn cached(max_age_s: f64) -> Option<Value> {
    let probed = PROBED.lock().unwrap_or_else(|e| e.into_inner());
    probed.as_ref().filter(|hit| hit.at.elapsed().as_secs_f64() < max_age_s).map(|hit| hit.result.clone())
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

/// A test never looks at this PC's editors or ports.
fn tested() -> bool {
    cfg!(test) || std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_some()
}

/// `probe_epic_mcp`: `epic_mcp_online`, `_reason`, `_url`, `_editor`, `_setup_steps` and
/// `_note`. `project_root` (default: the panel's project) says which editor the work belongs
/// in; `ttl_s` how old a cached answer may be. Under the tests nothing is looked at, so it
/// answers `unreachable` (a test's own Epic is [`probe_stand_in`]).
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
    let read = move || (expected_editor(&looked), if tested() { Default::default() } else { crate::proc::recent() });
    let (expected, table) = tokio::task::spawn_blocking(read).await.unwrap_or_default();
    // Epic's MCP on this PC can only be up while UEFN or Unreal Editor runs here.
    let editor_here = table.values().any(|p| p.name.to_lowercase().starts_with("unrealeditor"));
    let mut answers: HashMap<String, Option<String>> = HashMap::new();
    if enabled && !tested() {
        // In the order the work would use them, and the first port that fits ends the look:
        // an island's call never waits on Unreal Editor's port.
        for url in candidates(expected, &uefn) {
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
            let found = answer.as_deref().is_some_and(|process| fits(expected, process));
            answers.insert(url, answer);
            if found {
                break;
            }
        }
    }
    let result = decide(expected, &uefn, enabled, &mut |url| answers.get(url).cloned().flatten());
    *PROBED.lock().unwrap_or_else(|e| e.into_inner()) = Some(Probed { at: Instant::now(), root, result: result.clone() });
    // The port's state, once a day per state (an Unreal project's is not UEFN's to count).
    if expected != EDITOR_UNREAL && !tested() {
        if let Some(api) = crate::bridge::island_host::app() {
            if let Some(event) = uefn_events::epic_status(api, result["epic_mcp_reason"].as_str().unwrap_or_default()).await {
                uefn_events::send(event);
            }
        }
    }
    result
}

/// A caller's own stand-in for Epic's MCP (a test's): `url` alone is looked at, and `owner`
/// is the program taken to listen there ("" unknown, which any work accepts).
pub async fn probe_stand_in(project_root: &str, url: &str, owner: &str) -> Value {
    let root = project_root.trim().to_string();
    let expected = tokio::task::spawn_blocking(move || expected_editor(&root)).await.unwrap_or_default();
    let (host, port) = host_port(url);
    let open = tcp_open(&host, port).await;
    decide(expected, url, true, &mut |asked| (open && asked == url).then(|| owner.to_string()))
}

/// Where an Epic call goes, from a probe's answer: the URL, and whether the editor there is
/// UEFN (not Unreal Editor). Err: the steps, when the other editor or another program holds
/// the port, so no call reaches the wrong one. `row_url`: the stored server's, when the
/// answer names none.
pub fn route(found: &Value, row_url: &str) -> Result<(String, bool), String> {
    let said = |key: &str| found[key].as_str().unwrap_or_default();
    if matches!(said("epic_mcp_reason"), "other_editor" | "port_taken") {
        let steps: Vec<&str> = found["epic_mcp_setup_steps"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        return Err(if steps.is_empty() { "Epic MCP's port is held by another program.".into() } else { steps.join(" ") });
    }
    let url = Some(said("epic_mcp_url")).filter(|url| !url.is_empty()).unwrap_or(row_url);
    Ok((url.to_string(), said("epic_mcp_editor") != EDITOR_UNREAL))
}

/// [`route`] for the panel's project now. Unreal Editor found on UEFN's port is told to take
/// its own from its next start. A test's servers are called where their rows say.
pub async fn target(row_url: &str) -> Result<(String, bool), String> {
    if tested() {
        return Ok((row_url.to_string(), true));
    }
    let found = probe(None, PROBE_CACHE_S).await;
    let held = found["epic_mcp_url"].as_str().unwrap_or_default();
    if found["epic_mcp_editor"] == EDITOR_UNREAL && host_port(held).1 != UNREAL_EDITOR_MCP_PORT {
        move_unreal_editor(held);
    }
    route(&found, row_url)
}

/// Where Epic's tools are listed: its editor's port while that is up. None while it is off or
/// another program holds the port, so nothing connects there: on Windows a connect to a
/// closed local port takes two seconds, and every tool lookup made one while UEFN was
/// closed. A test's servers are listed where their rows say.
pub async fn listing_url(row_url: &str) -> Option<String> {
    if tested() {
        return Some(row_url.to_string());
    }
    let found = probe(None, PROBE_CACHE_S).await;
    (found["epic_mcp_online"] == true).then(|| found["epic_mcp_url"].as_str().unwrap_or(row_url).to_string())
}

/// UEFN's MCP for Ducky's own calls (the listener's restart, the Tester's census, Verse file
/// moves): its URL while it is up and the editor there is not Unreal Editor. `fresh`: look
/// now, not at the last answer.
pub async fn uefn_target(fresh: bool) -> Option<String> {
    if fresh {
        invalidate();
    }
    let found = probe(None, if fresh { 0.0 } else { PROBE_CACHE_S }).await;
    let up = found["epic_mcp_online"] == true && found["epic_mcp_editor"] != EDITOR_UNREAL;
    up.then(|| found["epic_mcp_url"].as_str().unwrap_or_default().to_string())
}

/// The Unreal Editor ports already told to move: one try each per run of the app.
static MOVED: LazyLock<Mutex<Vec<String>>> = LazyLock::new(Mutex::default);

/// `_move_unreal_editor_port`: Unreal Editor on another port than its own gets
/// [`UNREAL_EDITOR_MCP_PORT`] and Auto Start for its next launch, beside the call that found it.
fn move_unreal_editor(url: &str) {
    {
        let mut moved = MOVED.lock().unwrap_or_else(|e| e.into_inner());
        if moved.iter().any(|done| done == url) {
            return;
        }
        moved.push(url.to_string());
    }
    let (url, arguments) = (url.to_string(), move_call());
    tokio::spawn(async move {
        // Without All Toolsets the editor has no config tool; the note still tells the person.
        let call = Box::pin(super::nested::pool().call_tool(EPIC_MCP_SERVER_ID, &url, "call_tool", &arguments, false, None));
        let _ = tokio::time::timeout(Duration::from_secs(20), call).await;
    });
}

/// The call that moves Unreal Editor's MCP; the pool finds the live toolset that has the tool.
fn move_call() -> Value {
    let properties = json!({"serverPortNumber": UNREAL_EDITOR_MCP_PORT, "bAutoStartServer": true});
    json!({"tool_name": "SetSectionProperties", "arguments": {
        "containerName": "Editor", "categoryName": "General", "sectionName": "ModelContextProtocolSettings", "propertiesJson": properties.to_string(),
    }})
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
        assert!(!epic_tool_mutating("call_tool", &json!({"tool_name": "Some.Level.GetActors"})));
        assert!(!epic_tool_mutating("call_tool", &json!({"toolset_name": "Gen.Canvas", "tool_name": "ExportGraph"})));
        assert!(epic_tool_mutating("call_tool", &json!({"toolset_name": "Gen.Cards", "tool_name": "RunCard"})));
        assert!(!epic_tool_mutating("describe_toolsets", &json!({})));
        assert!(epic_tool_mutating("call_tool", &json!({"tool_name": "AddToSceneFromClass"})));
        assert!(!epic_tool_mutating("isReady", &json!({})));
        assert_eq!(editor_of_process("UnrealEditorFortnite-Win64-Shipping.exe"), EDITOR_UEFN);
    }

    const UEFN_URL: &str = "http://127.0.0.1:8000/mcp";
    const UNREAL_URL: &str = "http://127.0.0.1:8001/mcp";

    /// The probe's answer when `owners` (url, program) listen; `asked` gets each port looked at.
    fn found(expected: &str, owners: &[(&str, &str)], asked: &mut Vec<String>) -> Value {
        decide(expected, UEFN_URL, true, &mut |url| {
            asked.push(url.to_string());
            owners.iter().find(|(at, _)| *at == url).map(|(_, program)| program.to_string())
        })
    }

    #[test]
    fn a_call_goes_where_its_editor_is_and_never_to_the_wrong_program() {
        let mut asked = Vec::new();
        // UEFN on its port: an island's call goes there, and Unreal Editor's port is not looked at.
        let uefn = found(EDITOR_UEFN, &[(UEFN_URL, "UnrealEditorFortnite-Win64-Shipping.exe")], &mut asked);
        assert_eq!((route(&uefn, ""), asked.as_slice()), (Ok((UEFN_URL.to_string(), true)), [UEFN_URL.to_string()].as_slice()));
        // Unreal Editor on UEFN's port: an island's call is answered with the steps.
        let other = found(EDITOR_UEFN, &[(UEFN_URL, "UnrealEditor.exe")], &mut asked);
        let said = route(&other, UEFN_URL).unwrap_err();
        assert_eq!((&other["epic_mcp_online"], &other["epic_mcp_reason"], &other["epic_mcp_editor"]), (&json!(false), &json!("other_editor"), &json!(EDITOR_UNREAL)));
        assert!(said.starts_with("Port 8000 is held by Unreal Editor, not UEFN, so Ducky sends no island work there.") && said.contains(UNREAL_MOVED_NOTE), "{said}");
        // Another program on the port: its name, whatever the project.
        let taken = found("", &[(UEFN_URL, "python.exe")], &mut asked);
        assert_eq!(taken["epic_mcp_reason"], "port_taken");
        assert!(route(&taken, UEFN_URL).unwrap_err().starts_with("Port 8000 is used by python.exe, not an Unreal editor"));
        // An Unreal project finds Unreal Editor on its own port first, and not as a UEFN call.
        let unreal = found(EDITOR_UNREAL, &[(UNREAL_URL, "UnrealEditor.exe"), (UEFN_URL, "UnrealEditorFortnite.exe")], &mut asked);
        assert_eq!((route(&unreal, UEFN_URL), &unreal["epic_mcp_note"]), (Ok((UNREAL_URL.to_string(), false)), &json!("")));
        // Unreal Editor still on UEFN's port, no island open: used, and the note says it moves.
        let shared = found("", &[(UEFN_URL, "UnrealEditor.exe")], &mut asked);
        assert_eq!((route(&shared, UEFN_URL), &shared["epic_mcp_note"]), (Ok((UEFN_URL.to_string(), false)), &json!(UNREAL_MOVED_NOTE)));
    }

    #[test]
    fn nothing_on_the_port_says_unreachable_with_the_steps_that_turn_it_on() {
        let mut asked = Vec::new();
        let island = found(EDITOR_UEFN, &[], &mut asked);
        assert_eq!((&island["epic_mcp_online"], &island["epic_mcp_reason"]), (&json!(false), &json!("unreachable")));
        assert_eq!(island["epic_mcp_setup_steps"], json!(EPIC_MCP_SETUP_STEPS));
        // The call is still tried where the editor would be, and says so itself.
        assert_eq!(route(&island, "http://row/mcp"), Ok((UEFN_URL.to_string(), true)));
        let project = found(EDITOR_UNREAL, &[], &mut asked);
        assert_eq!((&project["epic_mcp_setup_steps"], &project["epic_mcp_url"]), (&json!(UNREAL_MCP_SETUP_STEPS), &json!(UNREAL_URL)));
        let off = decide(EDITOR_UEFN, UEFN_URL, false, &mut |_| Some(String::new()));
        assert_eq!((&off["epic_mcp_reason"], off["epic_mcp_setup_steps"].as_array().map(Vec::len)), (&json!("disabled"), Some(4)));
    }

    #[test]
    fn each_cause_has_its_own_next_step_and_a_working_mcp_has_none() {
        let mut asked = Vec::new();
        let up = found(EDITOR_UEFN, &[(UEFN_URL, "UnrealEditorFortnite-Win64-Shipping.exe")], &mut asked);
        assert_eq!(next_step(&up, true), "");
        let off = found(EDITOR_UEFN, &[], &mut asked);
        assert!(next_step(&off, false).starts_with("UEFN is closed.") && next_step(&off, false).contains("ducky_launch_uefn"));
        assert!(next_step(&off, true).starts_with("UEFN is open but its MCP does not answer.") && next_step(&off, true).contains("StartServer"));
        let disabled = decide(EDITOR_UEFN, UEFN_URL, false, &mut |_| None);
        assert!(next_step(&disabled, true).contains("ducky_mcp_set_plugin(\"unreal-mcp\", true)"));
        let taken = found(EDITOR_UEFN, &[(UEFN_URL, "python.exe")], &mut asked);
        assert!(next_step(&taken, true).starts_with("Port 8000 is used by python.exe"));
        assert_eq!(next_step(&found(EDITOR_UNREAL, &[], &mut asked), false), UNREAL_MCP_SETUP_STEPS.join(" "));
        // Every tool a step names is one an agent can call.
        let editor_tools = crate::tools::uefn_tools();
        for tool in ["ducky_mcp_set_plugin", "ducky_wait_uefn_ready", "exec_console_command", "ducky_get_status", "ducky_launch_uefn", "reload_listener", "ducky_restart_uefn"] {
            assert!(crate::tools::listing(tool).is_some() || editor_tools.contains_key(tool), "{tool} is not a tool");
        }
    }

    #[test]
    fn unreal_editor_is_moved_to_its_own_port_with_auto_start() {
        let call = move_call();
        assert_eq!((&call["tool_name"], &call["arguments"]["sectionName"]), (&json!("SetSectionProperties"), &json!("ModelContextProtocolSettings")));
        let properties: Value = serde_json::from_str(call["arguments"]["propertiesJson"].as_str().unwrap()).unwrap();
        assert_eq!(properties, json!({"serverPortNumber": 8001, "bAutoStartServer": true}));
        // No toolset named: the pool finds the live one that has the tool.
        assert!(crate::mcp::epic_catalog::needs_toolset(&call));
    }
}
