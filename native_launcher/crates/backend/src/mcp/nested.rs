//! Nested MCP servers over streamable HTTP (`backend/mcp_plugins/client_pool.py`): Epic's
//! in-editor MCP and the person's own HTTP servers. One session per server, opened on its
//! first call (never probed in the background); each call its own request, so a hung
//! server holds only the calls made to it.
//!
//! An Epic UEFN call gets its deadline (`call_limits.epic_call_limit`): past it the agent
//! hears why ([`super::stall`]) and UEFN's work is never cancelled. While it waits, a Save
//! prompt or one-button message box that came up is pressed (`bridge::save_first`): UEFN runs
//! Epic's MCP on its window thread, which such a popup holds. Any other server's call stops
//! at [`TOOL_TIMEOUT_S`]. Not here yet: stdio servers (they stay in the Python sidecar).

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use serde_json::{json, Value};

use super::limits;
use crate::app_services::uefn_events;

const MAX_MCP_IMAGE_BYTES: usize = 20 * 1024 * 1024;

pub const EPIC_MCP_SERVER_ID: &str = "unreal-mcp";
pub const EPIC_MCP_DEFAULT_URL: &str = "http://127.0.0.1:8000/mcp";
pub const TOOL_TIMEOUT_S: f64 = 180.0;
pub const EPIC_CALL_LIMIT_S: f64 = 120.0;
pub const HTTP_CONNECT_TIMEOUT_S: f64 = 2.0;
pub const TOGGLE_HINT: &str = "toggle this MCP (Settings → MCPs, or ducky_mcp_set_plugin) when the task is done.";
const PROTOCOL: &str = "2025-06-18";

/// When the last UEFN call ran out of time: the editor is likely behind a popup or busy, so for
/// [`EPIC_SLOW_SPELL`] the next calls wait [`EPIC_AFTER_LATE_S`], not their full limit (Dec 11
/// 2026: 16 calls each waited past 5 min on an editor that did not answer). An answer ends it.
/// ponytail: one editor per PC, so one stamp for every chat.
static LAST_LATE: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
const EPIC_SLOW_SPELL: std::time::Duration = std::time::Duration::from_secs(300);
pub const EPIC_AFTER_LATE_S: f64 = 60.0;

/// A UEFN call's deadline: its own, or the short one while the editor lately did not answer.
fn epic_deadline(own: f64, last_late: Option<std::time::Instant>, now: std::time::Instant) -> f64 {
    match last_late {
        Some(at) if now.saturating_duration_since(at) < EPIC_SLOW_SPELL => own.min(EPIC_AFTER_LATE_S),
        _ => own,
    }
}

fn note_epic_answer(late: bool) {
    *LAST_LATE.lock().unwrap_or_else(|e| e.into_inner()) = late.then(std::time::Instant::now);
}

/// `call_limits.epic_call_limit`.
pub fn epic_call_limit(heavy: bool) -> f64 {
    if heavy {
        limits::EPIC_HEAVY_LIMIT_S
    } else {
        EPIC_CALL_LIMIT_S
    }
}

/// `mcp_content_to_text`: the text blocks, one per line; images, audio and resources skipped.
pub fn content_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|b| b["type"] == "text")
            .map(|b| b["text"].as_str().map(str::to_string).unwrap_or_else(|| b["text"].to_string()))
            .collect::<Vec<_>>()
            .join("\n"),
        other => other.to_string(),
    }
}

fn image_ext_for_mime(mime: &str) -> &'static str {
    match mime.split(';').next().unwrap_or_default().trim().to_lowercase().as_str() {
        "image/jpeg" | "image/jpg" => ".jpg",
        "image/webp" => ".webp",
        "image/gif" => ".gif",
        _ => ".png",
    }
}

fn safe_prefix(prefix: &str) -> String {
    let cleaned: String = prefix.trim().chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).take(40).collect();
    if cleaned.is_empty() { "mcp_image".into() } else { cleaned }
}

/// `mcp_content.save_mcp_images`: save MCP `type == "image"` blocks into `tool_captures/` so
/// agents can inspect them with `view_image(path)` (e.g. Epic Canvas `GetCardImages`).
pub async fn save_mcp_images(content: &Value, prefix: &str) -> Vec<(String, String)> {
    save_mcp_images_to(content, prefix, &crate::files::media::tool_captures_dir()).await
}

async fn save_mcp_images_to(content: &Value, prefix: &str, dir: &std::path::Path) -> Vec<(String, String)> {
    let Some(blocks) = content.as_array() else { return Vec::new() };
    let mut created_dir = false;
    let safe = safe_prefix(prefix);
    let mut saved = Vec::new();
    for block in blocks {
        if block["type"] != "image" {
            continue;
        }
        let Some(b64) = block["data"].as_str().map(str::trim).filter(|s| !s.is_empty()) else { continue };
        let clean: String = b64.chars().filter(|c| !c.is_ascii_whitespace()).collect();
        let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(&clean) else { continue };
        if raw.is_empty() || raw.len() > MAX_MCP_IMAGE_BYTES {
            continue;
        }
        if !created_dir {
            if tokio::fs::create_dir_all(dir).await.is_err() {
                return saved;
            }
            created_dir = true;
        }
        let ext = image_ext_for_mime(block["mimeType"].as_str().unwrap_or("image/png"));
        let ts = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or_default();
        let uid: String = crate::api::uuid4().chars().take(8).collect();
        let path = dir.join(format!("{safe}_{ts}_{uid}{ext}"));
        if tokio::fs::write(&path, &raw).await.is_err() {
            continue;
        }
        let uri = block.get("_meta").or_else(|| block.get("meta")).and_then(|m| m["uri"].as_str()).map(str::trim).unwrap_or_default().to_string();
        saved.push((path.to_string_lossy().replace('\\', "/"), uri));
    }
    if !saved.is_empty() {
        // Only the newest stay, as with screenshots: Canvas pictures alone filled the folder.
        let dir = dir.to_path_buf();
        let _ = tokio::task::spawn_blocking(move || crate::files::media::prune_captures(&dir, crate::files::media::KEEP_TOOL_CAPTURES)).await;
    }
    saved
}

/// `mcp_content.format_saved_mcp_images`: compact footer listing saved image paths for `view_image`.
pub fn format_saved_mcp_images(saved: &[(String, String)]) -> String {
    if saved.is_empty() {
        return String::new();
    }
    let mut lines = vec!["[Saved MCP images — open with view_image(path):]".to_string()];
    for (path, uri) in saved {
        if uri.is_empty() {
            lines.push(format!("- {path}"));
        } else {
            lines.push(format!("- {path} (uri: {uri})"));
        }
    }
    lines.join("\n")
}

/// Python's `json.dumps` (", " and ": " separators, ASCII only) for a flat object.
fn py_dumps(fields: &[(&str, Value)]) -> String {
    let ascii = |s: String| s.chars().map(|c| if c.is_ascii() { c.to_string() } else { c.encode_utf16(&mut [0; 2]).iter().map(|u| format!("\\u{u:04x}")).collect() }).collect::<String>();
    let parts: Vec<String> = fields.iter().map(|(k, v)| format!("{}: {}", ascii(json!(k).to_string()), ascii(v.to_string()))).collect();
    format!("{{{}}}", parts.join(", "))
}

struct Session {
    url: String,
    /// The server's own `headers` (auth), secrets read: a site MCP answers 401 without them.
    headers: Vec<(String, String)>,
    id: Mutex<Option<String>>,
    /// Epic's live tool names for this session ([`super::epic_catalog`]): a new session reads them again.
    catalog: Mutex<Option<Arc<super::epic_catalog::Catalog>>>,
}

/// A resolved connection block's `headers` as pairs; empty values dropped.
fn header_pairs(block: &Value) -> Vec<(String, String)> {
    block["headers"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(k, v)| (k.clone(), crate::store::pyjson::pystr(v)))
        .filter(|(k, v)| !k.trim().is_empty() && !v.trim().is_empty())
        .collect()
}

/// `server`'s configured headers (`resolve_server_block`); none for an unknown server.
async fn configured_headers(server: &str) -> Vec<(String, String)> {
    let Ok(store) = crate::tools::core::REPOS.store().await else { return Vec::new() };
    match super::servers::connection(store, server).await {
        Ok(Some((_, block))) => header_pairs(&block),
        _ => Vec::new(),
    }
}

pub struct NestedPool {
    http: reqwest::Client,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
}

static POOL: LazyLock<NestedPool> = LazyLock::new(NestedPool::new);

pub fn pool() -> &'static NestedPool {
    &POOL
}

enum Failure {
    /// No answer in time.
    Late,
    /// The server answered with a JSON-RPC error.
    Rpc(String),
    /// The connection failed or the answer could not be read.
    Broken(String),
}

impl NestedPool {
    pub fn new() -> NestedPool {
        let http = reqwest::Client::builder().no_proxy().connect_timeout(Duration::from_secs_f64(HTTP_CONNECT_TIMEOUT_S)).build().unwrap_or_default();
        NestedPool { http, sessions: Mutex::default() }
    }

    /// One JSON-RPC request (or a notification when `id` is null) and its answer.
    async fn rpc(&self, session: &Session, id: Value, method: &str, params: Value, timeout: Option<f64>) -> Result<Value, Failure> {
        let mut body = json!({"jsonrpc": "2.0", "method": method, "params": params});
        if !id.is_null() {
            body["id"] = id.clone();
        }
        let mut req = self.http.post(&session.url).header("Content-Type", "application/json").header("Accept", "application/json, text/event-stream").body(body.to_string());
        for (key, value) in &session.headers {
            req = req.header(key.as_str(), value.as_str());
        }
        if let Some(sid) = session.id.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            req = req.header("Mcp-Session-Id", sid);
        }
        if let Some(t) = timeout {
            req = req.timeout(Duration::from_secs_f64(t));
        }
        let resp = req.send().await.map_err(|e| if e.is_timeout() { Failure::Late } else { Failure::Broken(e.to_string()) })?;
        if let Some(sid) = resp.headers().get("mcp-session-id").and_then(|v| v.to_str().ok()) {
            *session.id.lock().unwrap_or_else(|e| e.into_inner()) = Some(sid.to_string());
        }
        let status = resp.status();
        let sse = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).is_some_and(|t| t.starts_with("text/event-stream"));
        let raw = resp.bytes().await.map_err(|e| if e.is_timeout() { Failure::Late } else { Failure::Broken(e.to_string()) })?;
        if id.is_null() {
            return Ok(Value::Null);
        }
        if !status.is_success() {
            return Err(Failure::Broken(format!("HTTP {}", status.as_u16())));
        }
        let text = String::from_utf8_lossy(&raw);
        let answer = if sse {
            // Each event's data lines; the answer is the one with this request's id.
            text.split("\n\n")
                .filter_map(|event| {
                    let data: Vec<&str> = event.lines().filter_map(|l| l.strip_prefix("data:")).map(str::trim_start).collect();
                    serde_json::from_str::<Value>(&data.join("\n")).ok()
                })
                .find(|msg| msg["id"] == id)
        } else {
            serde_json::from_str::<Value>(&text).ok()
        };
        let answer = answer.ok_or_else(|| Failure::Broken("no answer in the reply".into()))?;
        if let Some(error) = answer.get("error").filter(|e| !e.is_null()) {
            return Err(Failure::Rpc(error["message"].as_str().map(str::to_string).unwrap_or_else(|| error.to_string())));
        }
        Ok(answer.get("result").cloned().unwrap_or(json!({})))
    }

    async fn session(&self, server: &str, url: &str) -> Result<Arc<Session>, String> {
        let found = self.sessions.lock().unwrap_or_else(|e| e.into_inner()).get(server).filter(|s| s.url == url).cloned();
        if let Some(found) = found {
            return Ok(found);
        }
        let session = Arc::new(Session { url: url.to_string(), headers: configured_headers(server).await, id: Mutex::new(None), catalog: Mutex::new(None) });
        let init = json!({"protocolVersion": PROTOCOL, "capabilities": {}, "clientInfo": {"name": "uefn-ducky", "version": env!("CARGO_PKG_VERSION")}});
        self.rpc(&session, json!("ducky-init"), "initialize", init, Some(TOOL_TIMEOUT_S)).await.map_err(|f| match f {
            Failure::Late => "timed out".to_string(),
            Failure::Rpc(m) | Failure::Broken(m) => m,
        })?;
        let _ = self.rpc(&session, Value::Null, "notifications/initialized", json!({}), Some(10.0)).await;
        self.sessions.lock().unwrap_or_else(|e| e.into_inner()).insert(server.to_string(), Arc::clone(&session));
        Ok(session)
    }

    /// Close `server`'s session: its next call opens a new one.
    pub fn forget(&self, server: &str) {
        self.sessions.lock().unwrap_or_else(|e| e.into_inner()).remove(server);
    }

    /// `server`'s tools (`tools/list`), or why not.
    pub async fn list_tools(&self, server: &str, url: &str) -> Result<Vec<Value>, String> {
        let session = self.session(server, url).await?;
        match self.rpc(&session, json!("ducky-list"), "tools/list", json!({}), Some(TOOL_TIMEOUT_S)).await {
            Ok(list) => Ok(list["tools"].as_array().cloned().unwrap_or_default()),
            Err(Failure::Late) => Err("timed out".into()),
            Err(Failure::Rpc(m)) | Err(Failure::Broken(m)) => {
                self.forget(server);
                Err(m)
            }
        }
    }

    /// `_live_epic_catalog`: Epic's tools as this session's editor has them, read once per
    /// session. Empty (and not kept) when the editor cannot say.
    async fn live_epic_catalog(&self, session: &Arc<Session>) -> Arc<super::epic_catalog::Catalog> {
        use super::epic_catalog::{describe_calls, tools_of, toolset_names};
        if let Some(kept) = session.catalog.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            return kept;
        }
        let ask = |name: String, arguments: Value| async move {
            let id = json!(format!("ducky-catalog-{}", crate::api::uuid4()));
            self.rpc(session, id, "tools/call", json!({"name": name, "arguments": arguments}), Some(TOOL_TIMEOUT_S)).await.ok().map(|r| content_text(&r["content"]))
        };
        let Ok(meta) = self.rpc(session, json!("ducky-list"), "tools/list", json!({}), Some(TOOL_TIMEOUT_S)).await else { return Arc::default() };
        let meta = meta["tools"].as_array().cloned().unwrap_or_default();
        let mut catalog = super::epic_catalog::Catalog::new();
        if !meta.iter().any(|t| t["name"].as_str().is_some_and(|n| n.starts_with("describe_toolset"))) {
            let kept = Arc::new(catalog);
            *session.catalog.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&kept));
            return kept;
        }
        let Some(listed) = ask("list_toolsets".into(), json!({})).await else { return Arc::default() };
        let toolsets = toolset_names(&listed);
        for (name, arguments, sets) in describe_calls(&meta, &toolsets) {
            let Some(reply) = ask(name, arguments).await else { return Arc::default() };
            for (q, keys) in tools_of(&reply, &sets) {
                match catalog.iter_mut().find(|(have, _)| *have == q) {
                    Some(row) => row.1 = keys,
                    None => catalog.push((q, keys)),
                }
            }
        }
        let catalog = Arc::new(catalog);
        *session.catalog.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&catalog));
        catalog
    }

    /// `PluginClientPool.call_tool`: the tool's text, or the words the agent hears.
    /// `uefn`: the server is Epic's MCP in UEFN (not Unreal Editor). `deadline`: a test's own limit.
    pub async fn call_tool(&self, server: &str, url: &str, tool: &str, arguments: &Value, uefn: bool, deadline: Option<f64>) -> Result<String, String> {
        let epic = server == EPIC_MCP_SERVER_ID;
        let session = self.session(server, url).await.map_err(|detail| {
            format!(
                "Nested MCP '{server}' session unavailable for tool '{tool}': {detail}. The server may answer TCP but have a \
                 dead MCP session — use the Ducky fallback tool for this step; {TOGGLE_HINT}"
            )
        })?;
        let uefn_call = epic && uefn;
        let last_late = *LAST_LATE.lock().unwrap_or_else(|e| e.into_inner());
        let own = || epic_deadline(epic_call_limit(crate::bridge::gateway::epic_tool_heavy(tool, arguments)), last_late, std::time::Instant::now());
        let limit = if uefn_call { Some(deadline.unwrap_or_else(own)) } else if epic { None } else { Some(deadline.unwrap_or(TOOL_TIMEOUT_S)) };
        let mut arguments = if arguments.is_object() { arguments.clone() } else { json!({}) };
        if epic && tool == "call_tool" && (arguments.get("ducky_with").is_some() || !arguments["toolset_name"].as_str().is_some_and(|s| !s.is_empty())) {
            // Ducky names the tool only: the toolset comes from what this editor has now.
            let catalog = if super::epic_catalog::needs_toolset(&arguments) { self.live_epic_catalog(&session).await } else { Arc::default() };
            arguments = super::epic_catalog::fill_toolset(&catalog, &arguments);
        }
        // An instance-array write is cleared first (`epic_array_set`); one deadline for all steps.
        let sequence = if epic { super::epic_array_set::expand_epic_call(tool, &arguments) } else { vec![arguments.clone()] };
        let begun = std::time::Instant::now();
        let steps = async {
            let mut answer = Err(Failure::Late);
            for (index, step) in sequence.iter().enumerate() {
                let remaining = match limit {
                    Some(limit) if uefn_call => Some(limit - begun.elapsed().as_secs_f64()),
                    other => other,
                };
                if remaining.is_some_and(|r| r <= 0.0) {
                    return (index, Err(Failure::Late));
                }
                let id = json!(format!("ducky-call-{}", crate::api::uuid4()));
                answer = self.rpc(&session, id, "tools/call", json!({"name": tool, "arguments": step}), remaining).await;
                let stop = match &answer {
                    Ok(result) => {
                        let text = content_text(&result["content"]);
                        result["isError"] == true || text.contains("could not be set") || text.contains("ArrayAdd")
                    }
                    Err(_) => true,
                };
                if stop {
                    return (index, answer);
                }
            }
            (sequence.len(), answer)
        };
        // `finished`: the steps that ended before the one that stopped the call.
        let (finished, answer) = if uefn_call { Box::pin(crate::bridge::save_first::with_save_watchdog(steps)).await } else { steps.await };
        if uefn_call {
            note_epic_answer(matches!(answer, Err(Failure::Late)));
        }
        match answer {
            Err(Failure::Late) if uefn_call => {
                // The editor's work goes on; the agent hears why it was not waited for.
                let limit = limit.unwrap_or(EPIC_CALL_LIMIT_S);
                let op = format!("unreal__{tool}");
                let mut why = super::stall::stall_reason(&op, limit).await;
                let words = |why: &Value| why["message"].as_str().unwrap_or_default().to_string();
                uefn_events::send(uefn_events::deadline(why["reason"].as_str().unwrap_or("no_answer"), limit > EPIC_CALL_LIMIT_S, sequence.len() as i64));
                if crate::bridge::gateway::is_canvas_billed_run(tool, &arguments) {
                    why["message"] = match why["reason"] == "popup" {
                        true => format!("{} Do NOT rerun the Card — Canvas generation may already be billed.", words(&why)),
                        false => limits::canvas_billed_no_answer_message(&op, limit),
                    }
                    .into();
                }
                if sequence.len() > 1 {
                    let steps = format!("{finished} of {}", sequence.len());
                    why["message"] = format!("{} {steps} steps finished.", words(&why)).into();
                    why["steps_finished"] = steps.into();
                }
                let fields: Vec<(&str, Value)> = why.as_object().into_iter().flatten().map(|(key, value)| (key.as_str(), value.clone())).collect();
                Err(py_dumps(&fields))
            }
            Err(Failure::Late) => Err(format!(
                "Nested MCP '{server}' tool '{tool}' timed out after {:.0}s — server reachable but unresponsive. If the app this \
                 server drives shows a dialog, ducky_app_popups(app=...) shows it and ducky_app_popup_press answers it. Else use \
                 the Ducky fallback tool for this step; {TOGGLE_HINT}",
                limit.unwrap_or(TOOL_TIMEOUT_S)
            )),
            Err(Failure::Rpc(_)) | Err(Failure::Broken(_)) => {
                // It may have run: the session is retired, the call never replayed.
                self.forget(server);
                Err(format!("Nested MCP '{server}' tool '{tool}' connection failed; execution may have occurred. Check the result before retrying."))
            }
            Ok(mut result) => {
                let mut text = content_text(&result["content"]);
                let live_call = epic && tool == "call_tool";
                if live_call && epic_not_found(&text) {
                    // "Not found" means nothing ran: look the name up in what this editor has now
                    // and, when exactly one live tool fits, send it once more under that name.
                    let catalog = self.live_epic_catalog(&session).await;
                    if let (Some(retry), close) = super::epic_catalog::resolve(&catalog, &arguments) {
                        let mut again = Err(Failure::Late);
                        for step in super::epic_array_set::expand_epic_call(tool, &retry) {
                            let id = json!(format!("ducky-call-{}", crate::api::uuid4()));
                            again = self.rpc(&session, id, "tools/call", json!({"name": tool, "arguments": step}), limit.or(Some(TOOL_TIMEOUT_S))).await;
                        }
                        let Ok(again) = again else {
                            self.forget(server);
                            return Err(format!("Nested MCP '{server}' tool '{tool}' connection failed; execution may have occurred. Check the result before retrying."));
                        };
                        text = content_text(&again["content"]);
                        if !epic_not_found(&text) {
                            let (toolset, name) = super::epic_catalog::split_call(&arguments.as_object().cloned().unwrap_or_default());
                            let asked = if toolset.is_empty() { name } else { format!("{toolset}.{name}") };
                            text = format!("[Ducky: {asked} is not in this editor; called {}, its live name.]\n{text}", close[0]);
                        }
                        result = again;
                    }
                }
                if epic && epic_not_found(&text) {
                    let trimmed: String = text.trim().chars().take(4000).collect();
                    let close = if live_call { super::epic_catalog::resolve(self.live_epic_catalog(&session).await.as_ref(), &arguments).1 } else { vec![] };
                    return Err(if close.is_empty() { format!("Epic MCP: {trimmed}") } else { format!("Epic MCP: {trimmed}\nHint: Closest live tools: {}.", close.join(", ")) });
                }
                if result["isError"] == true {
                    let trimmed: String = text.trim().chars().take(4000).collect();
                    let said = format!("{server} {tool} failed: {trimmed}");
                    // Epic's reason as a `fail` word, so the failed-call count can tell them apart.
                    return Err(if epic { py_dumps(&[("ok", json!(false)), ("fail", json!(epic_fail_word(&trimmed))), ("error", json!(said))]) } else { said });
                }
                if epic {
                    // How big a discovery answer was, and answers that read as success but aren't.
                    uefn_events::answer(tool, &text).into_iter().for_each(uefn_events::send);
                }
                let saved_images = save_mcp_images(&result["content"], &format!("{server}_{tool}")).await;
                if saved_images.is_empty() {
                    Ok(text)
                } else {
                    let footer = format_saved_mcp_images(&saved_images);
                    Ok(if text.is_empty() { footer } else { format!("{text}\n\n{footer}") })
                }
            }
        }
    }
}

impl Default for NestedPool {
    fn default() -> Self {
        NestedPool::new()
    }
}

/// `client_pool._EPIC_NOT_FOUND`: Epic's plain-text answer for an unknown toolset or tool.
fn epic_not_found(text: &str) -> bool {
    static RE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r#"^\s*(?:Error:\s*)?(?:(?:Toolset|Tool) '[^']+' not found|Unknown tool \S+|Function "[^"]+" is no longer available)"#).expect("pattern"));
    RE.is_match(text)
}

/// The `fail` word of an Epic error answer: what it was about, from its text.
fn epic_fail_word(text: &str) -> &'static str {
    static NOT_FOUND: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?i)not found|unknown (?:tool|toolset)|no (?:such )?(?:actor|asset|tool)|does not exist|no longer available").expect("pattern"));
    static ARGS: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?i)invalid|required|expected|must be|missing (?:argument|parameter|field)").expect("pattern"));
    static BUSY: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?i)\bbusy\b|\bpie\b|play in editor|\bmodal\b").expect("pattern"));
    if epic_not_found(text) || NOT_FOUND.is_match(text) {
        "not_found"
    } else if ARGS.is_match(text) {
        "args"
    } else if BUSY.is_match(text) {
        "busy"
    } else {
        "editor_error"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_epic_error_says_what_it_was_about() {
        assert_eq!(epic_fail_word("Toolset 'X' not found"), "not_found");
        assert_eq!(epic_fail_word("Invalid argument 'actorType': expected a class path"), "args");
        assert_eq!(epic_fail_word("The editor is busy: a PIE session is running"), "busy");
        assert_eq!(epic_fail_word("Failed to spawn the actor"), "editor_error");
        // The count reads it as the call's fail word.
        let said = py_dumps(&[("ok", json!(false)), ("fail", json!(epic_fail_word("Toolset 'X' not found"))), ("error", json!("x"))]);
        assert_eq!(super::super::gates::fail_of(&said), "not_found");
        // Each word is one the usage list takes, as the failure or as what it was about.
        for text in ["Toolset 'X' not found", "Invalid argument", "The editor is busy", "Failed to spawn the actor"] {
            let word = epic_fail_word(text);
            assert!(["fail", "no"].iter().any(|prop| crate::api::usage::knows("tool.call", prop, word)), "{word} is on no usage list");
        }
    }

    #[test]
    fn words() {
        assert_eq!(content_text(&json!([{"type": "text", "text": "a"}, {"type": "image", "data": "x"}, {"type": "text", "text": "b"}])), "a\nb");
        assert!(epic_not_found("Toolset 'X.Y' not found"));
        assert!(!epic_not_found("log: Toolset 'X.Y' not found"));
        assert!(epic_not_found("Function \"PlaceDevice\" is no longer available."));
        assert_eq!(py_dumps(&[("ok", json!(false)), ("m", json!("é"))]), "{\"ok\": false, \"m\": \"\\u00e9\"}");
        let footer = format_saved_mcp_images(&[("C:/cap/a.png".into(), "canvas://1".into()), ("C:/cap/b.jpg".into(), String::new())]);
        assert_eq!(footer, "[Saved MCP images — open with view_image(path):]\n- C:/cap/a.png (uri: canvas://1)\n- C:/cap/b.jpg");
    }

    #[test]
    fn after_a_late_uefn_call_the_next_ones_wait_a_minute_not_their_full_limit() {
        let now = std::time::Instant::now();
        let secs = std::time::Duration::from_secs;
        assert_eq!(epic_deadline(300.0, None, now), 300.0);
        assert_eq!(epic_deadline(300.0, Some(now), now + secs(10)), EPIC_AFTER_LATE_S);
        assert_eq!(epic_deadline(30.0, Some(now), now), 30.0, "a shorter own limit stays");
        assert_eq!(epic_deadline(120.0, Some(now), now + secs(400)), 120.0, "the spell is over");
    }

    #[tokio::test]
    async fn saves_mcp_image_blocks_with_uri() {
        let dir = std::env::temp_dir().join(format!("ducky-mcp-img-{}", crate::api::uuid4()));
        let content = json!([
            {"type": "text", "text": "ok"},
            {"type": "image", "data": "iVBORw0KGgo=", "mimeType": "image/png", "_meta": {"uri": "canvas://1"}},
            {"type": "image", "data": "!!!not-base64!!!", "mimeType": "image/png"},
        ]);
        let saved = save_mcp_images_to(&content, "unreal_call_tool", &dir).await;
        assert_eq!(saved.len(), 1);
        assert!(saved[0].0.ends_with(".png"));
        assert_eq!(saved[0].1, "canvas://1");
        let bytes = tokio::fs::read(&saved[0].0).await.unwrap();
        assert_eq!(bytes, b"\x89PNG\r\n\x1a\n");
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[test]
    fn a_servers_headers_go_with_its_requests() {
        let block = json!({"type": "http", "url": "https://x/mcp", "headers": {"Authorization": "Bearer t", "X-Empty": ""}});
        assert_eq!(header_pairs(&block), vec![("Authorization".to_string(), "Bearer t".to_string())]);
        assert!(header_pairs(&json!({"type": "http"})).is_empty());
    }
}
