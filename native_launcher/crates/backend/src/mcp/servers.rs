//! The nested MCP servers' store (`mcp_plugins/store.py`): the `mcp_servers` rows of
//! `ducky.db` (`store::misc`), the bundled catalog seeded into them, one enabled HTTP
//! server per host:port, the Settings rows and connection editor, and `${SECRET:NAME}`
//! values read from the saved keys.
//!
//! The pure parts take the rows and the catalog; the `async` ones read and write the store.
//! ponytail: the one-time migration of the old `mcp_plugins/<id>/plugin.json` folders has
//! no port (a store with no rows starts from the catalog), and a retired server's old
//! folder is left to the maintenance sweep (`mcp_plugins` is one of its leftover roots).

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use super::bridge_proxy::normalize_server_id;
use crate::store::pyjson::{pystr, sorted, truthy};
use crate::store::Store;

const PLUGIN_MANIFEST: &str = "plugin.json";
/// Connection keys (Cursor's) and `disabled`; everything else on a block is Ducky's.
const CONN_KEYS: &[&str] = &["type", "command", "args", "env", "url", "headers", "disabled"];
const META_KEYS: &[&str] = &[
    "label", "description", "tool_prefix", "intents", "kind", "tags", "version", "health_probe_tool", "setup_steps", "requirements_note",
    "destructive_tools", "default_enabled",
];
/// Ids that now ship only as Store desktop plugins.
const MOVED_TO_DESKTOP_PLUGIN: &[&str] = &["blender"];
/// Kept first when two enabled HTTP servers share a port.
const PORT_CONFLICT_KEEP_IDS: &[&str] = &["unreal-mcp"];
const WINDOWS: bool = cfg!(windows);

static SECRET_REF: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\$\{SECRET:([A-Za-z0-9_]+)\}$").expect("a secret pattern"));
static SECRET_ANY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$\{SECRET:([A-Za-z0-9_]+)\}").expect("a secret pattern"));
static NOT_NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^A-Z0-9_]+").expect("a name pattern"));

/// `str(x or "")`.
fn text(value: &Value) -> String {
    if truthy(value) {
        pystr(value)
    } else {
        String::new()
    }
}

/// `list(x or [])`.
fn as_list(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.clone()),
        Value::Object(map) => Value::Array(map.keys().map(|k| json!(k)).collect()),
        v if !truthy(v) => json!([]),
        Value::String(s) => Value::Array(s.chars().map(|c| json!(c.to_string())).collect()),
        other => Value::Array(vec![other.clone()]),
    }
}

/// `int(x or default)`; None where Python's `int` would raise.
fn int_or(value: &Value, default: i64) -> Option<i64> {
    match value {
        v if !truthy(v) => Some(default),
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f.trunc() as i64)),
        Value::Bool(true) => Some(1),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// [`int_or`], `default` where Python would raise.
fn int(value: &Value, default: i64) -> i64 {
    int_or(value, default).unwrap_or(default)
}

/// `str.title()`: each run of letters capitalised.
fn title(text: &str) -> String {
    let mut out = String::new();
    let mut after_letter = false;
    for ch in text.chars() {
        if ch.is_alphabetic() {
            if after_letter {
                out.extend(ch.to_lowercase());
            } else {
                out.extend(ch.to_uppercase());
            }
            after_letter = true;
        } else {
            out.push(ch);
            after_letter = false;
        }
    }
    out
}

/// `http_bind_key`: an HTTP(S) URL as `host:port`; path and query never matter.
pub fn http_bind_key(url: &str) -> Option<String> {
    let raw = url.trim();
    if raw.is_empty() {
        return None;
    }
    let raw = if raw.contains("://") { raw.to_string() } else { format!("http://{raw}") };
    let (scheme, rest) = raw.split_once("://")?;
    let scheme = if scheme.is_empty() { "http".to_string() } else { scheme.to_lowercase() };
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let netloc = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let hostinfo = netloc.rsplit_once('@').map_or(netloc, |(_, h)| h);
    let (host, port) = match hostinfo.strip_prefix('[') {
        Some(v6) => {
            let (host, after) = v6.split_once(']')?;
            (host, after.strip_prefix(':').unwrap_or_default())
        }
        None => hostinfo.split_once(':').unwrap_or((hostinfo, "")),
    };
    let mut host = host.to_lowercase();
    if host.is_empty() {
        return None;
    }
    if host == "localhost" || host == "::1" {
        host = "127.0.0.1".into();
    }
    let port: u32 = match port {
        "" => 0,
        digits => digits.parse().ok().filter(|p| *p <= 65_535)?,
    };
    let port = if port != 0 {
        port
    } else if scheme == "https" {
        443
    } else {
        80
    };
    Some(format!("{host}:{port}"))
}

fn enabled(block: &Value) -> bool {
    block["disabled"] != true
}

/// `_block_http_bind`: an HTTP / SSE block's `host:port`.
pub fn block_http_bind(block: &Value) -> Option<String> {
    let transport = text(&block["type"]).trim().to_lowercase();
    let url = text(&block["url"]).trim().to_string();
    if transport == "stdio" {
        return None;
    }
    if transport == "http" || transport == "sse" || (!url.is_empty() && transport.is_empty()) {
        return http_bind_key(&url);
    }
    None
}

fn prefer_keep(a: &str, b: &str, servers: &Map<String, Value>) -> String {
    let keep = |id: &str| PORT_CONFLICT_KEEP_IDS.contains(&id);
    if keep(a) != keep(b) {
        return if keep(a) { a } else { b }.to_string();
    }
    let kind = |id: &str| servers.get(id).map(|b| text(&b["kind"])).unwrap_or_default();
    let (ka, kb) = (kind(a), kind(b));
    if (ka == "catalog") != (kb == "catalog") {
        return if ka == "catalog" { a } else { b }.to_string();
    }
    a.min(b).to_string()
}

/// `find_enabled_http_port_conflicts`: each `host:port` more than one enabled server
/// uses, with those ids sorted, in the order the binds first appear.
pub fn find_conflicts(servers: &Map<String, Value>) -> Vec<(String, Vec<String>)> {
    let mut by_bind: Vec<(String, Vec<String>)> = Vec::new();
    for (sid, block) in servers {
        if !block.is_object() || !enabled(block) {
            continue;
        }
        let Some(bind) = block_http_bind(block) else { continue };
        match by_bind.iter_mut().find(|(b, _)| *b == bind) {
            Some((_, ids)) => ids.push(sid.clone()),
            None => by_bind.push((bind, vec![sid.clone()])),
        }
    }
    by_bind
        .into_iter()
        .filter(|(_, ids)| ids.len() > 1)
        .map(|(bind, mut ids)| {
            ids.sort();
            (bind, ids)
        })
        .collect()
}

/// `heal_http_port_conflicts`: every server but one on a shared port turned off.
pub fn heal_conflicts(servers: &mut Map<String, Value>) -> Vec<String> {
    let mut messages = Vec::new();
    for (bind, ids) in find_conflicts(servers) {
        let keep = ids[1..].iter().fold(ids[0].clone(), |keep, sid| prefer_keep(&keep, sid, servers));
        for sid in ids.iter().filter(|sid| **sid != keep) {
            servers[sid.as_str()]["disabled"] = json!(true);
            messages.push(format!("Disabled '{sid}' — same TCP port as '{keep}' ({bind}). Only one nested HTTP/SSE MCP may use a host:port."));
        }
    }
    messages
}

/// `http_port_conflict_message`: why `enabling` can't be turned on, if another enabled
/// server uses its port.
pub fn conflict_message(enabling: &str, servers: &Map<String, Value>, treat_as_enabled: bool) -> Option<String> {
    let block = servers.get(enabling).filter(|b| b.is_object())?;
    let mut probe = block.clone();
    if treat_as_enabled {
        probe.as_object_mut()?.remove("disabled");
    }
    let bind = block_http_bind(&probe)?;
    let others: Vec<String> = servers
        .iter()
        .filter(|(sid, other)| sid.as_str() != enabling && other.is_object() && enabled(other) && block_http_bind(other).as_deref() == Some(bind.as_str()))
        .map(|(sid, other)| format!("{} ({sid})", if truthy(&other["label"]) { pystr(&other["label"]) } else { sid.clone() }))
        .collect();
    if others.is_empty() {
        return None;
    }
    Some(format!(
        "Cannot enable '{enabling}' — port {bind} is already used by {}. Disable the other server first, or change one URL (Epic: Editor Preferences → Model Context Protocol port).",
        others.join(", ")
    ))
}

/// `_format_port_conflict_save_error`.
pub fn conflict_save_error(conflicts: &[(String, Vec<String>)]) -> String {
    let mut parts: Vec<String> = conflicts.iter().map(|(bind, ids)| format!("{bind}: {}", ids.join(", "))).collect();
    parts.sort();
    format!(
        "Multiple enabled HTTP/SSE MCP servers share the same TCP port. Only one may be enabled per host:port. Conflicts: {}. Disable extras or change a URL before saving.",
        parts.join("; ")
    )
}

/// `normalize_transport`.
pub fn normalize_transport(raw: &Value) -> Result<&'static str, String> {
    if raw.is_null() || raw == "" || raw == "stdio" {
        return Ok("stdio");
    }
    match pystr(raw).trim().to_lowercase().as_str() {
        "http" | "streamable-http" | "streamable_http" | "streamablehttp" | "streamable" => Ok("http"),
        "sse" => Ok("sse"),
        _ => Err(format!("Unsupported server type: {}", pystr(raw))),
    }
}

/// The secret names `${SECRET:NAME}` refs in `values` read.
pub fn secret_names<'a>(values: impl IntoIterator<Item = &'a Value>) -> BTreeSet<String> {
    values.into_iter().flat_map(|v| SECRET_ANY.captures_iter(&pystr(v)).map(|c| c[1].to_string()).collect::<Vec<_>>()).collect()
}

/// `_resolve_env_value`: a `${SECRET:NAME}` ref, whole or inside the value, as the secret.
pub fn resolve_env_value(value: &str, secret: &dyn Fn(&str) -> String) -> String {
    if let Some(hit) = SECRET_REF.captures(value.trim()) {
        return secret(&hit[1]);
    }
    if !value.contains("${SECRET:") {
        return value.to_string();
    }
    SECRET_ANY.replace_all(value, |hit: &regex::Captures| secret(&hit[1])).into_owned()
}

/// The block for this OS: `server`, else `server_windows` / `server_unix`.
fn os_block(manifest: &Value, server_first: bool) -> Option<&Value> {
    let own = manifest.get(if WINDOWS { "server_windows" } else { "server_unix" }).filter(|b| b.is_object());
    let shared = manifest.get("server").filter(|b| b.is_object());
    if server_first {
        shared.or(own)
    } else {
        own.or(shared)
    }
}

/// `resolve_server_block`: the connection for this OS, its secrets read.
pub fn resolve_server_block(manifest: &Value, secret: &dyn Fn(&str) -> String) -> Result<Value, String> {
    let block = os_block(manifest, true).ok_or("server config missing connection block")?;
    let transport = normalize_transport(&block["type"])?;
    let pairs = |key: &str| -> Map<String, Value> { block[key].as_object().into_iter().flatten().map(|(k, v)| (k.clone(), json!(resolve_env_value(&pystr(v), secret)))).collect() };
    if transport != "stdio" {
        let url = text(&block["url"]).trim().to_string();
        if url.is_empty() {
            return Err(format!("server.url is required for {transport} transport"));
        }
        return Ok(json!({"type": transport, "url": url, "headers": pairs("headers")}));
    }
    let command = text(&block["command"]).trim().to_string();
    if command.is_empty() {
        return Err("server.command is required".into());
    }
    let args: Vec<String> = match &block["args"] {
        Value::Null => Vec::new(),
        Value::Array(items) => items.iter().map(pystr).collect(),
        _ => return Err("server.args must be a list".into()),
    };
    Ok(json!({"type": "stdio", "command": command, "args": args, "env": pairs("env")}))
}

/// `_manifest_transport`.
pub fn manifest_transport(manifest: &Value) -> &'static str {
    ["server", "server_windows", "server_unix"].iter().find_map(|k| manifest.get(*k).filter(|b| b.is_object())).map_or("stdio", |b| normalize_transport(&b["type"]).unwrap_or("stdio"))
}

/// `validate_mcp_config`: `{"mcpServers": …}` with each id normalized; `resolve` also
/// checks each connection.
pub fn validate_config(data: &Value, resolve: bool) -> Result<Map<String, Value>, String> {
    let root = data.as_object().ok_or("mcp.json root must be an object")?;
    let raw = match root.get("mcpServers") {
        None | Some(Value::Null) => return Ok(Map::new()),
        Some(Value::Object(raw)) => raw,
        Some(_) => return Err("mcpServers must be an object".into()),
    };
    let mut servers = Map::new();
    for (key, block) in raw {
        let sid = normalize_server_id(key)?;
        let Some(fields) = block.as_object() else { return Err(format!("mcpServers.{sid} must be an object")) };
        servers.insert(sid.clone(), block.clone());
        if resolve {
            let server: Map<String, Value> = fields.iter().filter(|(k, _)| *k != "disabled").map(|(k, v)| (k.clone(), v.clone())).collect();
            resolve_server_block(&json!({"id": sid, "server": server}), &|_| String::new()).map_err(|e| format!("mcpServers.{sid}: {e}"))?;
        }
    }
    Ok(servers)
}

/// `_server_block_from_legacy_manifest`: this OS's block first, then `server`.
fn legacy_block(manifest: &Value) -> Result<Map<String, Value>, String> {
    os_block(manifest, false).and_then(Value::as_object).cloned().ok_or_else(|| "manifest missing server block".to_string())
}

/// `_catalog_ui_meta`: a bundled catalog entry's labels, kept on its row.
fn catalog_ui_meta(manifest: &Value) -> Map<String, Value> {
    let label = if truthy(&manifest["label"]) { pystr(&manifest["label"]) } else { text(&manifest["id"]) };
    let mut out = Map::from_iter([
        ("kind".to_string(), json!("catalog")),
        ("label".to_string(), json!(label.trim())),
        ("description".to_string(), json!(text(&manifest["description"]).trim())),
        ("tool_prefix".to_string(), json!(text(&manifest["tool_prefix"]).trim())),
    ]);
    if truthy(&manifest["tags"]) {
        out.insert("tags".into(), as_list(&manifest["tags"]));
    }
    if let Some(version) = Some(&manifest["version"]).filter(|v| !v.is_null()).and_then(|v| int_or(v, 0)) {
        out.insert("version".into(), json!(version));
    }
    out.retain(|_, v| truthy(v));
    out
}

/// `_seed_catalog_into_servers`: each catalog id present; its labels refreshed and its
/// missing connection keys filled, the user's own connection kept.
pub fn seed_catalog(servers: &mut Map<String, Value>, catalog: &[Value]) {
    for manifest in catalog {
        let Ok(pid) = normalize_server_id(text(&manifest["id"]).trim()) else { continue };
        let Ok(default_block) = legacy_block(manifest) else { continue };
        let meta = catalog_ui_meta(manifest);
        match servers.get_mut(&pid).and_then(Value::as_object_mut) {
            Some(existing) => {
                for (key, value) in default_block {
                    existing.entry(key).or_insert(value);
                }
                existing.extend(meta);
            }
            None => {
                let mut block = default_block;
                block.extend(meta);
                if !truthy(&manifest["default_enabled"]) {
                    block.insert("disabled".into(), json!(true));
                }
                servers.insert(pid, Value::Object(block));
            }
        }
    }
}

/// `ensure_mcp_config` on the rows read (None = the store had none): the catalog seeded,
/// retired and stale catalog servers dropped, port conflicts healed; and whether it changed.
pub fn ensure(current: Option<Map<String, Value>>, catalog: &[Value]) -> (Map<String, Value>, bool) {
    let first = current.is_none();
    let mut servers = current.unwrap_or_default();
    let before = sorted(&Value::Object(servers.clone()));
    seed_catalog(&mut servers, catalog);
    servers.retain(|sid, _| normalize_server_id(sid).map_or(true, |n| !MOVED_TO_DESKTOP_PLUGIN.contains(&n.as_str())));
    if !first {
        let bundled: BTreeSet<String> = catalog.iter().filter(|m| truthy(&m["id"])).filter_map(|m| normalize_server_id(&pystr(&m["id"])).ok()).collect();
        servers.retain(|sid, block| text(&block["kind"]) != "catalog" || bundled.contains(sid));
    }
    heal_conflicts(&mut servers);
    let changed = first || sorted(&Value::Object(servers.clone())) != before;
    (servers, changed)
}

/// `_manifest_from_server_block`: the plugin.json-shaped manifest the pool and the UI read.
pub fn manifest_from_block(pid: &str, block: &Value, catalog: Option<&Value>) -> Value {
    let mut conn: Map<String, Value> = block.as_object().into_iter().flatten().filter(|(k, _)| CONN_KEYS.contains(&k.as_str()) && *k != "disabled").map(|(k, v)| (k.clone(), v.clone())).collect();
    if !conn.contains_key("type") {
        let kind = if truthy(conn.get("command").unwrap_or(&Value::Null)) || !truthy(conn.get("url").unwrap_or(&Value::Null)) { "stdio" } else { "http" };
        conn.insert("type".into(), json!(kind));
    }
    if let Some(Value::Object(catalog)) = catalog {
        let mut manifest = catalog.clone();
        manifest.insert("id".into(), json!(pid));
        manifest.insert("kind".into(), json!("catalog"));
        manifest.insert("server".into(), Value::Object(conn));
        manifest.remove("server_windows");
        manifest.remove("server_unix");
        return Value::Object(manifest);
    }
    let label = if truthy(&block["label"]) { pystr(&block["label"]) } else { title(&pid.replace('_', " ")) };
    json!({
        "id": pid, "label": label, "description": text(&block["description"]), "version": int(&block["version"], 1),
        "kind": if truthy(&block["kind"]) { pystr(&block["kind"]) } else { "custom".into() },
        "tags": as_list(&block["tags"]), "server": conn,
        "tool_prefix": if truthy(&block["tool_prefix"]) { pystr(&block["tool_prefix"]) } else { pid.to_string() },
        "intents": as_list(&block["intents"]), "default_enabled": truthy(&block["default_enabled"]),
        "requirements_note": text(&block["requirements_note"]), "setup_steps": as_list(&block["setup_steps"]),
        "health_probe_tool": block.get("health_probe_tool").cloned().unwrap_or(Value::Null),
        "destructive_tools": as_list(&block["destructive_tools"]),
    })
}

/// `get_enabled_plugin_ids`.
pub fn enabled_ids(servers: &Map<String, Value>) -> Vec<String> {
    servers.iter().filter(|(_, b)| b.is_object() && b["disabled"] != true).map(|(sid, _)| sid.clone()).collect()
}

/// `list_mcp_servers`' rows, by id; `catalog(id)` = that id's bundled entry.
pub fn rows(servers: &Map<String, Value>, catalog: &dyn Fn(&str) -> Option<Value>, path: &str) -> Vec<Value> {
    let on: BTreeSet<String> = enabled_ids(servers).into_iter().collect();
    let conflicts: Vec<String> = find_conflicts(servers).into_iter().map(|(bind, _)| bind).collect();
    let mut owners: HashMap<String, Vec<String>> = HashMap::new();
    for (sid, block) in servers.iter().filter(|(_, b)| b.is_object()) {
        if let Some(bind) = block_http_bind(block) {
            owners.entry(bind).or_default().push(sid.clone());
        }
    }
    let mut ids: Vec<&String> = servers.keys().collect();
    ids.sort();
    let mut out = Vec::new();
    for sid in ids {
        let block = &servers[sid.as_str()];
        if !block.is_object() {
            continue;
        }
        let manifest = manifest_from_block(sid, block, catalog(sid).as_ref());
        let bind = block_http_bind(block);
        let peers: Vec<String> = bind.as_ref().map(|b| owners[b].iter().filter(|o| *o != sid).cloned().collect()).unwrap_or_default();
        let enabled_peers: Vec<String> = peers.iter().filter(|p| on.contains(*p)).cloned().collect();
        let with = if enabled_peers.is_empty() { peers } else { enabled_peers };
        let is_on = on.contains(sid);
        let s = |key: &str, default: &str| if truthy(&manifest[key]) { pystr(&manifest[key]) } else { default.to_string() };
        out.push(json!({
            "id": sid, "label": s("label", sid), "description": s("description", ""), "version": int(&manifest["version"], 0),
            "kind": s("kind", "custom"), "transport": manifest_transport(&manifest), "tags": as_list(&manifest["tags"]), "enabled": is_on,
            "default_enabled": truthy(&manifest["default_enabled"]), "requirements_note": s("requirements_note", ""),
            "setup_steps": as_list(&manifest["setup_steps"]), "tool_prefix": s("tool_prefix", sid), "intents": as_list(&manifest["intents"]),
            "path": path, "url": text(&block["url"]).trim(), "http_bind": bind.clone().unwrap_or_default(),
            "port_conflict": bind.as_ref().is_some_and(|b| conflicts.contains(b)) && is_on,
            "enable_blocked_by_port": !is_on && bind.is_some() && with.iter().any(|p| on.contains(p)),
            "port_conflict_with": with,
        }));
    }
    out
}

/// `_mask`: enough of a key to recognise it, never the key ("Bearer ••••9f2c").
pub fn mask(value: &str) -> String {
    let text = value.trim();
    if text.is_empty() {
        return String::new();
    }
    if let Some((scheme, rest)) = text.split_once(' ') {
        if !rest.is_empty() && !scheme.is_empty() && scheme.chars().all(char::is_alphabetic) && scheme.chars().count() <= 10 {
            return format!("{scheme} {}", mask(rest));
        }
    }
    let chars: Vec<char> = text.chars().collect();
    if chars.len() > 8 {
        format!("••••{}", chars[chars.len() - 4..].iter().collect::<String>())
    } else {
        "••••".into()
    }
}

/// `_secret_name_for`: the key a typed header / env value is saved under.
pub fn secret_name_for(server_id: &str, key: &str) -> String {
    NOT_NAME.replace_all(&format!("MCP_{server_id}_{key}").to_uppercase(), "_").trim_matches('_').to_string()
}

fn pairs_key(transport: &str) -> &'static str {
    if transport == "stdio" {
        "env"
    } else {
        "headers"
    }
}

/// `connection_view`: a server's connection for the editor; values only as masked hints.
pub fn connection_view(pid: &str, manifest: Option<&Value>, secret: &dyn Fn(&str) -> String) -> Result<Value, String> {
    let Some(manifest) = manifest.filter(|m| m["server"].is_object()) else { return Ok(json!({"ok": false, "error": format!("MCP server not found: {pid}")})) };
    let block = &manifest["server"];
    let transport = normalize_transport(&block["type"])?;
    let values: Vec<Value> = block[pairs_key(transport)]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(key, raw)| {
            let text = pystr(raw);
            let reference = SECRET_ANY.captures(&text).map(|c| c[1].to_string()).unwrap_or_default();
            let resolved = resolve_env_value(&text, secret);
            json!({"name": key, "secret": reference, "has_value": !resolved.trim().is_empty(), "masked": mask(&resolved)})
        })
        .collect();
    let kind = if truthy(&manifest["kind"]) { pystr(&manifest["kind"]) } else { "custom".into() };
    let args: Vec<String> = block["args"].as_array().into_iter().flatten().map(pystr).collect();
    Ok(json!({
        "ok": true, "server_id": pid, "kind": kind, "editable": kind != "catalog", "transport": transport,
        "url": text(&block["url"]), "command": text(&block["command"]), "args": args, "values": values,
        "values_label": if transport == "stdio" { "Environment" } else { "Headers" },
    }))
}

/// `update_connection` without its saves: the new manifest and the keys to save, or the
/// answer that stops it.
pub fn plan_connection(pid: &str, mut manifest: Value, transport: &str, url: &str, command: &str, args: &[String], values: &[Value]) -> Result<(Value, Vec<(String, String)>), Value> {
    let old = manifest["server"].as_object().cloned().unwrap_or_default();
    let old_type = normalize_transport(old.get("type").unwrap_or(&Value::Null)).map_err(|e| json!({"ok": false, "error": e}))?;
    let catalog = text(&manifest["kind"]) == "catalog";
    let new_type = if catalog { old_type } else { normalize_transport(&json!(transport)).map_err(|e| json!({"ok": false, "error": e}))? };
    let old_pairs = old.get(pairs_key(old_type)).and_then(Value::as_object).cloned().unwrap_or_default();
    let (mut pairs, mut keys) = (Map::new(), Vec::new());
    for row in values {
        let name = text(&row["name"]).trim().to_string();
        if name.is_empty() {
            continue;
        }
        let source = if truthy(&row["from"]) { pystr(&row["from"]) } else { name.clone() };
        let typed = text(&row["value"]);
        if !typed.trim().is_empty() {
            let prior = old_pairs.get(&source).map(text).unwrap_or_default();
            let secret = SECRET_ANY.captures(&prior).map(|c| c[1].to_string()).unwrap_or_else(|| secret_name_for(pid, &name));
            keys.push((secret.clone(), typed.trim().to_string()));
            pairs.insert(name, json!(format!("${{SECRET:{secret}}}")));
        } else if truthy(&row["keep"]) && old_pairs.contains_key(&source) {
            pairs.insert(name, json!(pystr(&old_pairs[&source])));
        }
    }
    let mut block = old;
    if catalog {
        block.insert(pairs_key(old_type).into(), Value::Object(pairs));
    } else if new_type != "stdio" {
        if url.trim().is_empty() {
            return Err(json!({"ok": false, "error": "A URL is required for an HTTP / SSE server."}));
        }
        block.retain(|k, _| !["command", "args", "env", "cwd"].contains(&k.as_str()));
        block.extend([("type".to_string(), json!(new_type)), ("url".to_string(), json!(url.trim())), ("headers".to_string(), Value::Object(pairs))]);
    } else {
        if command.trim().is_empty() {
            return Err(json!({"ok": false, "error": "A command is required for a stdio server."}));
        }
        block.retain(|k, _| k != "url" && k != "headers");
        let args: Vec<&String> = args.iter().filter(|a| !a.trim().is_empty()).collect();
        block.extend([("type".to_string(), json!("stdio")), ("command".to_string(), json!(command.trim())), ("args".to_string(), json!(args)), ("env".to_string(), Value::Object(pairs))]);
    }
    manifest["server"] = Value::Object(block);
    Ok((manifest, keys))
}

/// `update_mcp_server_manifest`'s new row: the manifest's connection, its labels unless it
/// is a catalog server, and the old row's on/off.
pub fn block_from_manifest(pid: &str, manifest: &Value, existing: Option<&Value>) -> Result<Map<String, Value>, String> {
    // Python reads a missing row as `{}`, so a new server starts on.
    let disabled = existing.filter(|e| e.is_object()).is_some_and(|e| truthy(&e["disabled"]));
    let mut block = match legacy_block(manifest) {
        Ok(block) => block,
        Err(e) => manifest["server"].as_object().cloned().ok_or(e)?,
    };
    let kind = if truthy(&manifest["kind"]) { pystr(&manifest["kind"]) } else { "custom".into() };
    if kind != "catalog" {
        for key in META_KEYS {
            if let Some(value) = manifest.get(*key) {
                block.insert(key.to_string(), value.clone());
            }
        }
        block.insert("kind".into(), json!("custom"));
        block.insert("label".into(), json!(if truthy(&manifest["label"]) { pystr(&manifest["label"]) } else { pid.to_string() }));
    }
    if disabled {
        block.insert("disabled".into(), json!(true));
    } else {
        block.remove("disabled");
    }
    Ok(block)
}

/// `create_mcp_server`'s new row (off until enabled); the id is checked by the caller.
#[allow(clippy::too_many_arguments)]
pub fn new_block(pid: &str, label: &str, description: &str, command: &str, args: &Value, env: &Value, tool_prefix: &str, intents: &Value, transport: &str, url: &str, headers: &Value) -> Result<Map<String, Value>, String> {
    let ttype = normalize_transport(&json!(transport))?;
    let label = if label.trim().is_empty() { title(&pid.replace('_', " ")) } else { label.trim().to_string() };
    let prefix = if tool_prefix.is_empty() { pid } else { tool_prefix }.trim().to_string();
    let object = |v: &Value| v.as_object().cloned().map(Value::Object).unwrap_or(json!({}));
    let block = if ttype != "stdio" {
        if url.trim().is_empty() {
            return Err("url is required for http/sse transport".into());
        }
        json!({"type": ttype, "url": url.trim(), "headers": object(headers), "disabled": true, "kind": "custom", "label": label, "description": description.trim(), "tool_prefix": prefix, "intents": as_list(intents)})
    } else {
        if command.trim().is_empty() {
            return Err("command is required".into());
        }
        json!({"type": "stdio", "command": command.trim(), "args": as_list(args), "env": object(env), "disabled": true, "kind": "custom", "label": label, "description": description.trim(), "tool_prefix": prefix, "intents": as_list(intents)})
    };
    Ok(block.as_object().cloned().unwrap_or_default())
}

// ---- the store ------------------------------------------------------------------------

/// `bundled_mcp_plugins_dir`: the app's `frontend/mcp_plugins`.
pub fn bundled_dir() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(exe_dir) = std::env::current_exe().ok().and_then(|exe| exe.parent().map(Path::to_path_buf)) {
        candidates.push(crate::bundle_dir(&exe_dir).join("frontend").join("mcp_plugins"));
        candidates.push(exe_dir.join("frontend").join("mcp_plugins"));
    }
    candidates.push(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../ducky_app/frontend/mcp_plugins"));
    candidates.into_iter().find(|p| p.is_dir())
}

#[allow(clippy::disallowed_methods)]
fn read_object(path: &Path) -> Option<Value> {
    std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).filter(|v| v.is_object() && truthy(v))
}

/// `_list_bundled_catalog_manifests`: each catalog `plugin.json`, by folder name.
#[allow(clippy::disallowed_methods)]
pub fn bundled_catalog(dir: Option<&Path>) -> Vec<Value> {
    let Some(dir) = dir else { return Vec::new() };
    let mut children: Vec<PathBuf> = std::fs::read_dir(dir).map(|it| it.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect()).unwrap_or_default();
    children.sort();
    children.iter().filter_map(|c| read_object(&c.join(PLUGIN_MANIFEST))).filter(|m| !truthy(&m["kind"]) || m["kind"] == "catalog").collect()
}

/// `_load_bundled_catalog`: one id's bundled entry.
/// ponytail: found by its `id` in the catalog list, not read from `<dir>/<id>/plugin.json`;
/// each bundled folder is named for its id.
pub fn bundled_entry(catalog: &[Value], pid: &str) -> Option<Value> {
    catalog.iter().find(|m| m["id"] == pid).cloned()
}

/// The bundled catalog, read off the async threads.
async fn catalog() -> Vec<Value> {
    tokio::task::spawn_blocking(|| bundled_catalog(bundled_dir().as_deref())).await.unwrap_or_default()
}

/// Where the export `mcp.json` goes (`mcp_config_path`).
pub fn config_path() -> PathBuf {
    crate::app_data_dir().join("mcp.json")
}

/// Every saved key the refs in `values` name (`get_key_fresh`, else the environment).
async fn secrets(store: &Store, values: Vec<Value>) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for name in secret_names(&values) {
        let saved = crate::agent::providers::secrets::get_key(store, &name).await.ok().flatten().filter(|k| !k.is_empty());
        out.insert(name.clone(), saved.or_else(|| std::env::var(&name).ok()).unwrap_or_default());
    }
    out
}

fn pair_values(manifest: &Value) -> Vec<Value> {
    let block = &manifest["server"];
    ["headers", "env"].iter().flat_map(|k| block[*k].as_object().into_iter().flatten().map(|(_, v)| v.clone())).collect()
}

/// `load_mcp_config`: the rows, seeded and healed (and saved when that changed them).
/// Read, seed and save in one write transaction: a save that lands meanwhile is never undone.
pub async fn load(store: &Store) -> Result<Map<String, Value>, String> {
    let catalog: Vec<Value> = catalog().await.to_vec();
    let (servers, changed) = crate::store::misc::mcp_servers_update(store, move |current| {
        let (servers, changed) = ensure(Some(current), &catalog);
        (changed.then(|| object_rows(&servers)), (servers, changed))
    })
    .await
    .map_err(|e| e.0)?;
    if changed {
        export(&servers).await;
    }
    Ok(validate_config(&json!({"mcpServers": servers}), false).unwrap_or_default())
}

fn object_rows(servers: &Map<String, Value>) -> Map<String, Value> {
    servers.iter().filter(|(_, b)| b.is_object()).map(|(k, v)| (k.clone(), v.clone())).collect()
}

/// The export for support and Open folder; never read back.
async fn export(servers: &Map<String, Value>) {
    let doc = Map::from_iter([("mcpServers".to_string(), Value::Object(servers.clone()))]);
    let _ = tokio::fs::write(config_path(), crate::plugins::store::manifest_text(&doc)).await;
}

async fn write(store: &Store, servers: &Map<String, Value>) -> Result<(), String> {
    crate::store::misc::mcp_servers_replace(store, object_rows(servers)).await.map_err(|e| e.0)?;
    export(servers).await;
    Ok(())
}

/// `save_mcp_config`: checked, refused when two enabled HTTP servers share a port.
pub async fn save(store: &Store, servers: &Map<String, Value>) -> Result<(), String> {
    let servers = validate_config(&json!({"mcpServers": servers}), true)?;
    let conflicts = find_conflicts(&servers);
    if !conflicts.is_empty() {
        return Err(conflict_save_error(&conflicts));
    }
    write(store, &servers).await?;
    // Python's follow-ups: the tool lists and the Epic probe are read again. `tools/list`
    // reads the stored rows each time, so this is its nested-proxy sync.
    super::dispatch::forget_lists();
    super::epic::invalidate();
    Ok(())
}

/// `list_mcp_servers`.
pub async fn list(store: &Store) -> Result<Vec<Value>, String> {
    let servers = load(store).await?;
    let catalog = catalog().await;
    let path = config_path().to_string_lossy().into_owned();
    Ok(rows(&servers, &|sid| bundled_entry(&catalog, sid), &path))
}

/// `load_plugin_manifest`.
pub async fn manifest(store: &Store, server_id: &str) -> Result<Option<Value>, String> {
    let pid = normalize_server_id(server_id)?;
    let servers = load(store).await?;
    let entry = bundled_entry(&catalog().await, &pid);
    Ok(match servers.get(&pid).filter(|b| b.is_object()) {
        Some(block) => Some(manifest_from_block(&pid, block, entry.as_ref())),
        None => entry,
    })
}

/// `list_mcp_plugin_manifests`: every stored server's manifest, sorted by id.
pub async fn manifests(store: &Store) -> Result<Vec<Value>, String> {
    let servers = load(store).await?;
    let catalog = catalog().await;
    Ok(servers.iter().filter(|(_, b)| b.is_object()).map(|(pid, block)| manifest_from_block(pid, block, bundled_entry(&catalog, pid).as_ref())).collect())
}

/// A server's manifest and its connection with its secrets read (`resolve_server_block`);
/// None when there is no such server.
pub async fn connection(store: &Store, server_id: &str) -> Result<Option<(Value, Value)>, String> {
    let Some(found) = manifest(store, server_id).await? else { return Ok(None) };
    let keys = secrets(store, pair_values(&found)).await;
    let block = resolve_server_block(&found, &|name| keys.get(name).cloned().unwrap_or_default())?;
    Ok(Some((found, block)))
}

/// `set_mcp_server_enabled`.
pub async fn set_enabled(store: &Store, server_id: &str, on: bool) -> Result<Value, String> {
    let pid = normalize_server_id(server_id)?;
    let mut servers = load(store).await?;
    if !servers.get(&pid).is_some_and(Value::is_object) {
        return Err(format!("MCP server not found: {pid}"));
    }
    if on {
        if let Some(conflict) = conflict_message(&pid, &servers, true) {
            // Python reads the saved rows again (`get_enabled_plugin_ids`): their order, not the seeded one.
            let saved = load(store).await?;
            return Ok(json!({"ok": false, "error": conflict, "plugin_id": pid, "server_id": pid, "enabled": false, "port_conflict": true, "enabled_mcp_plugins": enabled_ids(&saved)}));
        }
        if let Some(block) = servers[pid.as_str()].as_object_mut() {
            block.remove("disabled");
        }
    } else {
        servers[pid.as_str()]["disabled"] = json!(true);
    }
    save(store, &servers).await?;
    if !on {
        super::nested::pool().forget(&pid);
    }
    // Python reads the saved rows again here too: ducky.db's order, not the seeded one.
    let saved = load(store).await?;
    Ok(json!({"ok": true, "plugin_id": pid, "server_id": pid, "enabled": on, "enabled_mcp_plugins": enabled_ids(&saved)}))
}

/// `create_mcp_server`.
#[allow(clippy::too_many_arguments)]
pub async fn create(store: &Store, server_id: &str, label: &str, description: &str, command: &str, args: &Value, env: &Value, tool_prefix: &str, intents: &Value, transport: &str, url: &str, headers: &Value) -> Result<(), String> {
    let pid = normalize_server_id(server_id)?;
    if crate::agent::turn::categories::is_builtin_group(&pid) {
        return Err(format!("Reserved id (built-in tool group): {pid}"));
    }
    if pid == "uefn" {
        return Err("Reserved id: uefn".into());
    }
    let mut servers = load(store).await?;
    if servers.contains_key(&pid) {
        return Err(format!("Server already exists: {pid}"));
    }
    let block = new_block(&pid, label, description, command, args, env, tool_prefix, intents, transport, url, headers)?;
    servers.insert(pid, Value::Object(block));
    save(store, &servers).await
}

/// `update_mcp_server_manifest`: the next call opens the new connection.
pub async fn update_manifest(store: &Store, server_id: &str, manifest: &Value) -> Result<(), String> {
    let pid = normalize_server_id(server_id)?;
    let mut servers = load(store).await?;
    let block = block_from_manifest(&pid, manifest, servers.get(&pid))?;
    servers.insert(pid.clone(), Value::Object(block));
    save(store, &servers).await?;
    super::nested::pool().forget(&pid);
    Ok(())
}

/// `delete_mcp_server`: false when there is no such server; a catalog one is refused.
pub async fn delete(store: &Store, server_id: &str) -> Result<bool, String> {
    let pid = normalize_server_id(server_id)?;
    let mut servers = load(store).await?;
    let Some(block) = servers.get(&pid) else { return Ok(false) };
    let kind = text(&block["kind"]);
    if kind == "catalog" || (kind != "custom" && bundled_entry(&catalog().await, &pid).is_some()) {
        return Err("Cannot delete catalog server — disable it instead".into());
    }
    servers.remove(&pid);
    save(store, &servers).await?;
    super::nested::pool().forget(&pid);
    Ok(true)
}

/// `connection_view` on the store.
pub async fn view(store: &Store, server_id: &str) -> Result<Value, String> {
    let pid = normalize_server_id(server_id)?;
    let found = manifest(store, &pid).await?;
    let keys = secrets(store, found.as_ref().map(pair_values).unwrap_or_default()).await;
    connection_view(&pid, found.as_ref(), &|name| keys.get(name).cloned().unwrap_or_default())
}

/// `update_connection`: typed values saved as keys, the row rewritten, the new view.
pub async fn update_connection(store: &Store, server_id: &str, transport: &str, url: &str, command: &str, args: &[String], values: &[Value]) -> Result<Value, String> {
    let pid = normalize_server_id(server_id)?;
    let Some(found) = manifest(store, &pid).await?.filter(|m| m["server"].is_object()) else { return Ok(json!({"ok": false, "error": format!("MCP server not found: {pid}")})) };
    let (next, keys) = match plan_connection(&pid, found, transport, url, command, args, values) {
        Ok(planned) => planned,
        Err(answer) => return Ok(answer),
    };
    for (name, value) in keys {
        crate::agent::providers::secrets::set_key(store, &name, &value).await.map_err(|e| e.0)?;
    }
    update_manifest(store, &pid, &next).await?;
    view(store, &pid).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binds_ignore_paths_and_localhost_is_one_host() {
        assert_eq!(http_bind_key("http://localhost:8000/mcp").as_deref(), Some("127.0.0.1:8000"));
        assert_eq!(http_bind_key("127.0.0.1:8000/other").as_deref(), Some("127.0.0.1:8000"));
        assert_eq!(http_bind_key("https://Example.com").as_deref(), Some("example.com:443"));
        assert_eq!(http_bind_key("http://[::1]:9/x").as_deref(), Some("127.0.0.1:9"));
        assert_eq!(http_bind_key("ftp://x"), None);
    }

    #[test]
    fn a_shared_port_keeps_epic_and_turns_the_other_off() {
        let mut servers = json!({"zz": {"url": "http://127.0.0.1:8000/mcp"}, "unreal-mcp": {"type": "http", "url": "http://localhost:8000/mcp"}});
        let servers = servers.as_object_mut().expect("servers");
        let said = heal_conflicts(servers);
        assert_eq!(said.len(), 1);
        assert_eq!(servers["zz"]["disabled"], true);
        assert!(servers["unreal-mcp"].get("disabled").is_none());
    }

    #[test]
    fn masks_and_secret_names() {
        assert_eq!(mask("Bearer abcdefghij9f2c"), "Bearer ••••9f2c");
        assert_eq!(mask("short"), "••••");
        assert_eq!(secret_name_for("my-srv", "x-api key"), "MCP_MY_SRV_X_API_KEY");
        assert_eq!(title("my server2x"), "My Server2X");
    }
}
