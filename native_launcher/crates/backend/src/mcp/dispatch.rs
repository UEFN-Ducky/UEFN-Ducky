//! The tool dispatcher (`tools/panel/ducky_panel.py`): `ducky_get_tools` finds any tool by
//! name or words, and `ducky_call_tool` runs one by name.
//!
//! The catalog is every built-in tool (`tools::CONTRACT`, Python's and Rust's alike), each
//! Store plugin's tools (the plugin sidecars) and each enabled nested MCP server's tools
//! (HTTP and stdio) as `{prefix}__{tool}`, listed when a call asks, then each UEFN listener
//! command no tool covers, from the manifest kept from the listener's last answer.
//!
//! A call runs where its tool lives: the Rust tool table, a plugin sidecar or a nested
//! server, each behind the gates a direct call passes (`gates::before_with` / `after`); the
//! mode is judged once, against the tool being run, as Python judges it. A built-in tool
//! the Rust table does not have yet is a direct call on the Python tool server, which
//! applies its own gates.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::nested::{self, EPIC_MCP_SERVER_ID};
use super::passthrough::Upstream;
use super::{gates, server};
use crate::bridge::dynamic_tools;
use crate::bridge::listener::{listener, BridgeError, REQUEST_TIMEOUT_S};
use crate::agent::turn::toolsets::{mode_tool_block_reason, resolve_invented_tool_name, Catalog, EXCLUDED_TOOLS};
use crate::store::pyjson::{pystr, sorted, truthy};
use crate::tools::core::spill::inline_or_spill;
use crate::tools::core::{arg_bool, arg_int, arg_str, error, text, tool_json};
use crate::tools::panel::ask_first;
use crate::tools::{Called, Run};
use crate::workflows::grants;

const GET: &str = "ducky_get_tools";
const CALL: &str = "ducky_call_tool";
/// Old names kept callable through `ducky_call_tool` only; the value serves the call.
const HIDDEN_ALIASES: [(&str, &str); 2] = [("ducky_find_tools", GET), ("ducky_recycle_subagent", "ducky_recycle_member")];
/// `tool_spills.INLINE_MAX`.
const INLINE_MAX: usize = 12_000;
/// A nested server's list waits this long, then its last list stands in.
const LIST_WAIT: Duration = Duration::from_secs(5);
/// A stdio server that has never listed starts first; its saved list answers at once after.
const STDIO_LIST_WAIT: Duration = Duration::from_secs(30);
/// The search index answers within this, or the words alone do (its first search loads a model).
const INDEX_WAIT: Duration = Duration::from_secs(3);

const EMPTY_HINT: &str = "Pass name= or pattern= ? empty catalog dumps stall the IDE. Then invoke only if allowed in the current mode.";
const CALL_HINT: &str = "Call with ducky_call_tool(name, arguments). Always pass arguments.";
const UNAVAILABLE_HINT: &str = "Known tool is currently unavailable; wait for provider recovery before calling. ";
const PAGE_HINT: &str = "Call one with ducky_call_tool(name, arguments) if it is allowed and available. ? marks an optional argument; \
                         name=\"a, b\" gives those tools' full schemas. Use next_offset for more matches.";
const CLOSE_HINT: &str = "Pick one of close_matches, or search with pattern= instead. ";
// It said "Report the observed missing/offline capability": agents did, and stopped there.
const MISS_HINT: &str = "No match in the current catalog is not proof that a tool does not exist, and no reason to stop: search \
                         again with pattern= in other plain words, or ask skill_search for the recipe that names the tool. \
                         UEFN editor work needs no search: unreal__list_toolsets, then unreal__describe_toolsets, then \
                         unreal__call_tool, each through ducky_call_tool(name, arguments). While UEFN is not connected, \
                         ducky_get_status's next_step says what to do. connection_status is cached and may be out of date.";
const STATUS_UNKNOWN: &str = " Connection status could not be read; availability is unknown.";
// Each refusal names what it was about in words `usage_events::no_kind` reads (args, rule):
// ducky_call_tool's own refusals were the most failed tool, with no reason counted.
const TWICE: &str = "Invalid call: ducky_call_tool takes the tool itself: ducky_call_tool(name=\"set_workflow_folder\", arguments={\"workflow_id\": \"…\", \"folder\": \"…\"})";
const EMPTY_NAME: &str = "name must be a tool's name; it was empty";

fn excluded(tool: &str) -> String {
    format!("tool excluded: {tool} is not allowed through ducky_call_tool")
}

fn mode_blocked(reason: &str) -> String {
    format!("Not allowed in this chat's mode: {reason}")
}

static WORDS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^\W_]+").expect("a word pattern"));
/// Each nested server's last tool list.
static LISTED: LazyLock<Mutex<HashMap<String, Vec<Value>>>> = LazyLock::new(Mutex::default);
/// The nested servers whose last listing failed (until one answers again).
static FAILED: LazyLock<Mutex<BTreeSet<String>>> = LazyLock::new(Mutex::default);

/// Epic's tools in the catalog.
const EPIC_PREFIX: &str = "unreal__";
const NOT_LISTED_YET: &str = "UEFN's MCP answers but has not listed its tools yet: call this once more.";

/// Where a catalog tool runs.
#[derive(Clone)]
enum Home {
    Builtin,
    Plugin,
    Nested { server: String, url: String, tool: String },
    /// A stdio nested server, run by [`super::stdio::pool`]; `block` is its connection.
    Stdio { server: String, block: Value, tool: String },
    /// A UEFN listener command with no tool of its own; `params` are its manifest row's.
    Listener { params: Value },
}

/// One listener command's answer, as `Listener::send_as` gives it.
type Sending = Pin<Box<dyn Future<Output = Result<Value, BridgeError>> + Send>>;
/// How a listener command reaches UEFN: (caller, command, params).
type ListenerSend = fn(Value, String, Value) -> Sending;

fn to_listener(who: Value, command: String, params: Value) -> Sending {
    Box::pin(async move { listener().send_as(&who, &command, &params, REQUEST_TIMEOUT_S).await })
}

/// Each kept listener command that no tool already has: a real tool of the same name wins.
fn add_kept_commands(tools: &mut Tools, manifest: &[Value]) {
    let existing: HashSet<String> = tools.homes.keys().cloned().collect();
    for row in dynamic_tools::listings(manifest, &existing) {
        let name = pystr(&row["name"]);
        let params = manifest.iter().find(|cmd| pystr(&cmd["name"]) == name).map(|cmd| cmd["params"].clone()).unwrap_or(Value::Null);
        tools.add(row, Home::Listener { params });
    }
}

async fn listener_call(command: String, args: Value, params: Value, who: Value, send: ListenerSend) -> Value {
    let sent = command.clone();
    let answer = dynamic_tools::call_through(&command, &args, &params, move |asked| send(who, sent, asked)).await;
    // The preflight commands never get here: they run on the Python tool server.
    answer.unwrap_or_else(|| failed(&format!("{command} runs on Ducky's tool server, not here")))
}

/// The catalog: rows in order, and where each runs.
#[derive(Default)]
struct Tools {
    rows: Vec<Value>,
    homes: HashMap<String, Home>,
}

impl Tools {
    fn add(&mut self, row: Value, home: Home) {
        let Some(name) = row["name"].as_str().filter(|n| !n.is_empty() && !EXCLUDED_TOOLS.contains(n)).map(str::to_string) else { return };
        if let std::collections::hash_map::Entry::Vacant(e) = self.homes.entry(name) {
            e.insert(home);
            self.rows.push(row);
        }
    }

    fn catalog(&self) -> Catalog {
        self.rows.iter().map(|row| (pystr(&row["name"]), row.clone())).collect()
    }

    fn row(&self, name: &str) -> Option<&Value> {
        self.rows.iter().find(|row| row["name"] == name)
    }
}

/// The enabled HTTP nested servers: (id, url, tool prefix).
/// Stdio servers are [`stdio_servers`].
async fn nested_servers() -> Vec<(String, String, String)> {
    let Ok(store) = crate::tools::core::REPOS.store().await else { return Vec::new() };
    let Ok(servers) = crate::store::misc::mcp_servers_get(store).await else { return Vec::new() };
    servers
        .into_iter()
        .filter_map(|(id, block)| {
            let url = block["url"].as_str().unwrap_or_default().trim().to_string();
            let kind = block["type"].as_str().unwrap_or_default().trim().to_lowercase();
            if block["disabled"] == Value::Bool(true) || url.is_empty() || kind == "stdio" {
                return None;
            }
            let prefix = block["tool_prefix"].as_str().map(str::trim).filter(|p| !p.is_empty()).unwrap_or(&id).to_string();
            Some((id, url, prefix))
        })
        .collect()
}

/// `server`'s last tool list. Epic's is never empty: [`super::epic::entry_tools`] until its
/// editor listed some.
fn last_list(server: &str) -> Vec<Value> {
    let kept = LISTED.lock().unwrap_or_else(|e| e.into_inner()).get(server).cloned().unwrap_or_default();
    if kept.is_empty() && server == EPIC_MCP_SERVER_ID {
        return super::epic::entry_tools();
    }
    kept
}

async fn server_tools(server: String, url: String) -> Vec<Value> {
    // Epic's tools are listed where its editor is now; while it is off, its last list stands in.
    let url = if server == EPIC_MCP_SERVER_ID {
        let Some(url) = super::epic::listing_url(&url).await else { return last_list(&server) };
        url
    } else {
        url
    };
    match tokio::time::timeout(LIST_WAIT, nested::pool().list_tools(&server, &url)).await {
        Ok(Ok(tools)) => {
            FAILED.lock().unwrap_or_else(|e| e.into_inner()).remove(&server);
            LISTED.lock().unwrap_or_else(|e| e.into_inner()).insert(server.clone(), tools);
        }
        Ok(Err(_)) => {
            FAILED.lock().unwrap_or_else(|e| e.into_inner()).insert(server.clone());
        }
        // Slow is not down: the last list stands in and the status stays as it was.
        Err(_) => {}
    }
    last_list(&server)
}

/// The enabled stdio nested servers: (id, manifest, connection with its secrets read).
async fn stdio_servers() -> Vec<(String, Value, Value)> {
    let Ok(store) = crate::tools::core::REPOS.store().await else { return Vec::new() };
    let Ok(servers) = crate::store::misc::mcp_servers_get(store).await else { return Vec::new() };
    let mut out = Vec::new();
    for (id, block) in servers {
        let kind = block["type"].as_str().unwrap_or_default().trim().to_lowercase();
        if block["disabled"] == Value::Bool(true) || kind != "stdio" {
            continue;
        }
        if let Ok(Some((manifest, block))) = super::servers::connection(store, &id).await {
            let sid = Some(pystr(&manifest["id"])).filter(|s| !s.is_empty()).unwrap_or(id);
            out.push((sid, manifest, block));
        }
    }
    out
}

/// The arguments a nested tool gets, flat: a call shaped for the old `(params, pretty)` proxy
/// (`{"params": {...}}`) is opened up, unless the tool has a `params` argument of its own;
/// `pretty` goes unless it has that one. `row` is the tool's catalog row.
fn flat_args(row: Option<&Value>, args: Value) -> Value {
    let own = row.and_then(|r| r["inputSchema"]["properties"].as_object());
    let has = |key: &str| own.is_some_and(|p| p.contains_key(key));
    let Value::Object(mut map) = args else { return args };
    if !has("pretty") {
        map.remove("pretty");
    }
    if !has("params") && map.len() == 1 {
        match map.get("params") {
            Some(Value::Object(inner)) => return Value::Object(inner.clone()),
            Some(Value::Null) => return json!({}),
            _ => {}
        }
    }
    Value::Object(map)
}

/// A stdio row's own tool name: `{prefix}__` taken off.
fn stdio_tool(prefix: &str, name: &str) -> String {
    name.strip_prefix(&format!("{prefix}__")).filter(|_| !prefix.is_empty()).unwrap_or(name).to_string()
}

async fn stdio_call(server: String, block: Value, tool: String, args: Value) -> Value {
    match super::stdio::pool().call_tool(&server, &block, &tool, &args).await {
        Ok(out) => text(out),
        Err(why) => failed(&why),
    }
}

/// What [`LISTED`] holds, for the memory report.
pub fn held() -> usize {
    LISTED.lock().unwrap_or_else(|e| e.into_inner()).values().flatten().map(crate::api::reports::heap::held).sum()
}

/// Drop the nested servers' last lists (`invalidate_tools_cache`): a saved config lists anew.
pub(super) fn forget_lists() {
    LISTED.lock().unwrap_or_else(|e| e.into_inner()).clear();
    FAILED.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

/// Each enabled HTTP nested server's tools as `{prefix}__{tool}` rows, for `tools/list`;
/// every server lists at once, and one past [`LIST_WAIT`] gives its last list.
pub(super) async fn nested_rows() -> Vec<Value> {
    let listing: Vec<_> = nested_servers().await.into_iter().map(|(server, url, prefix)| (tokio::spawn(server_tools(server, url)), prefix)).collect();
    let mut out = Vec::new();
    for (work, prefix) in listing {
        for mut row in work.await.unwrap_or_default() {
            let Some(tool) = row["name"].as_str().filter(|t| !t.is_empty()).map(String::from) else { continue };
            if row.is_object() {
                row["name"] = json!(format!("{prefix}__{tool}"));
                out.push(row);
            }
        }
    }
    out
}

/// Every row `tools/list` gives: the app's tools, the desktop plugins', the HTTP nested servers'.
pub async fn tool_rows() -> Vec<Value> {
    gather().await.rows
}

/// `_owner_rows`: a catalog row with who provides it, as the search index's tool rows read it.
fn owned_row(tool: &Value) -> Value {
    let mut row = catalog_row(tool);
    let name = pystr(&row["name"]);
    let plugin = tool.get("plugin").or_else(|| tool.get("plugin_id")).filter(|v| truthy(v)).map(pystr).unwrap_or_default();
    row["owner_label"] = json!(match name.split_once("__") {
        Some((server, _)) => format!("MCP server: {server}"),
        None if !plugin.is_empty() => format!("Plugin: {plugin}"),
        None => "UEFN Ducky".into(),
    });
    if !plugin.is_empty() && !name.contains("__") {
        row["plugin_id"] = json!(plugin);
    }
    row
}

/// The catalog the search index keeps, from what this process holds already: the app's
/// tools, the plugin hosts', each nested server's last list and the kept UEFN commands. No
/// server is listed for it, so indexing never wakes one (Epic's is UEFN). None while no
/// plugin host is up: a catalog without their tools would drop their rows.
/// ponytail: a stdio server's tools are not indexed (their last list is the stdio pool's);
/// rows an earlier index has of one stay while it is on.
pub async fn index_catalog() -> Option<crate::search::indexer::ToolCatalog> {
    let pool = crate::plugins::pool()?;
    let mut tools = Tools::default();
    for row in crate::tools::offered() {
        tools.add(row, Home::Builtin);
    }
    for row in pool.list_tools().await {
        tools.add(row, Home::Plugin);
    }
    let listed = LISTED.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let mut enabled_prefixes = HashSet::new();
    for (server, url, prefix) in nested_servers().await {
        for mut row in listed.get(&server).cloned().unwrap_or_default() {
            let tool = pystr(&row["name"]);
            if tool.is_empty() || !row.is_object() {
                continue;
            }
            row["name"] = json!(format!("{prefix}__{tool}"));
            tools.add(row, Home::Nested { server: server.clone(), url: url.clone(), tool });
        }
        enabled_prefixes.insert(prefix);
    }
    for (_, manifest, _) in stdio_servers().await {
        enabled_prefixes.insert(super::registry::tool_prefix(&manifest));
    }
    add_kept_commands(&mut tools, &dynamic_tools::kept_manifest().await.unwrap_or_default());
    let revision = revision(&tools);
    Some(crate::search::indexer::ToolCatalog { rows: tools.rows.iter().map(owned_row).collect(), revision, enabled_prefixes })
}

fn runs_nested(tools: &Tools, name: &str) -> bool {
    matches!(tools.homes.get(name), Some(Home::Nested { .. } | Home::Stdio { .. }))
}

/// Whether `name` is a nested server's tool (`{prefix}__{tool}`): `tools/list` shows them,
/// but the tool server a direct call passes to never knew them. Epic's always are: while its
/// MCP is off [`call_with`] says why, where the tool server only knew "Unknown tool".
pub async fn is_nested_tool(name: &str) -> bool {
    name.starts_with(EPIC_PREFIX) || runs_nested(&gather().await, name)
}

/// Whether `name` is a kept UEFN listener command that no tool covers: `tools/list` shows it,
/// and the Python tool server knows it only while it runs.
pub async fn is_listener_tool(name: &str) -> bool {
    matches!(gather().await.homes.get(name), Some(Home::Listener { .. }))
}

async fn gather() -> Tools {
    let mut tools = Tools::default();
    for row in crate::tools::offered() {
        tools.add(row, Home::Builtin);
    }
    if let Some(pool) = crate::plugins::pool() {
        for row in pool.list_tools().await {
            tools.add(row, Home::Plugin);
        }
    }
    // Every server lists at once: a slow one holds only its own wait.
    let listing: Vec<_> = nested_servers().await.into_iter().map(|(server, url, prefix)| (tokio::spawn(server_tools(server.clone(), url.clone())), server, url, prefix)).collect();
    for (work, server, url, prefix) in listing {
        for mut row in work.await.unwrap_or_default() {
            let tool = row["name"].as_str().unwrap_or_default().to_string();
            if tool.is_empty() || !row.is_object() {
                continue;
            }
            row["name"] = json!(format!("{prefix}__{tool}"));
            tools.add(row, Home::Nested { server: server.clone(), url: url.clone(), tool });
        }
    }
    // Stdio servers (the Python sidecar's `client_pool` before): their rows are named already.
    let listing: Vec<_> = stdio_servers()
        .await
        .into_iter()
        .map(|(server, manifest, block)| {
            let (sid, m, b) = (server.clone(), manifest.clone(), block.clone());
            let work = tokio::spawn(async move { tokio::time::timeout(STDIO_LIST_WAIT, super::stdio::pool().list_tools(&sid, &m, &b)).await });
            (work, server, super::registry::tool_prefix(&manifest), block)
        })
        .collect();
    for (work, server, prefix, block) in listing {
        let rows = match work.await {
            Ok(Ok(Ok(rows))) => rows,
            _ => Vec::new(),
        };
        for row in rows {
            let name = pystr(&row["name"]);
            if name.is_empty() || !row.is_object() {
                continue;
            }
            tools.add(row, Home::Stdio { server: server.clone(), block: block.clone(), tool: stdio_tool(&prefix, &name) });
        }
    }
    // The kept manifest only: listing never asks UEFN.
    let kept = dynamic_tools::kept_manifest().await.unwrap_or_default();
    add_kept_commands(&mut tools, &kept);
    tools
}

/// `tool_catalog_row`: the discovery fields of one tool.
fn catalog_row(tool: &Value) -> Value {
    let given = |key: &str| tool.get(key).filter(|v| truthy(v)).map(pystr);
    let schema = match tool.get("inputSchema").filter(|s| !s.is_null()) {
        Some(schema) => schema.clone(),
        None => tool.get("parameters").cloned().unwrap_or(json!({"type": "object", "properties": {}})),
    };
    let meta = tool.get("meta").filter(|m| truthy(m)).or_else(|| tool.get("_meta").filter(|m| truthy(m))).cloned().unwrap_or(json!({}));
    let availability = meta.get("ducky_availability").filter(|a| a.is_object()).cloned().unwrap_or(json!({}));
    let from_availability = |key: &str| availability.get(key).filter(|v| truthy(v)).map(pystr);
    let aliases: Vec<Value> = tool["aliases"].as_array().into_iter().flatten().filter(|a| a.is_string()).cloned().collect();
    json!({
        "name": tool["name"].as_str().unwrap_or_default(),
        "description": given("description").unwrap_or_default(),
        "inputSchema": schema,
        "annotations": tool.get("annotations").cloned().unwrap_or(Value::Null),
        "aliases": aliases,
        "provider": tool.get("provider").cloned().unwrap_or(Value::Null),
        "connection_state": given("connection_state").or_else(|| from_availability("state")).unwrap_or_else(|| "unknown".into()),
        "reason": given("reason").or_else(|| from_availability("reason")).unwrap_or_default(),
        "source_revision": tool.get("revision").cloned().unwrap_or(Value::Null),
        "_meta": meta,
    })
}

/// `catalog_revision`: a hash of every row, names in order.
fn revision(tools: &Tools) -> String {
    let mut rows: Vec<Value> = tools.rows.iter().map(catalog_row).collect();
    rows.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    Sha256::digest(sorted(&Value::Array(rows)).to_string().as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

fn words(text: &str) -> BTreeSet<String> {
    WORDS.find_iter(&text.to_lowercase()).map(|m| m.as_str().to_string()).collect()
}

/// What a tool whose name starts with the query scores.
const NAMED: i32 = 800;

/// A query that is (the start of) a tool's name, not words: `ducky_plugin`.
fn by_name(query: &str) -> bool {
    query.contains('_') && !query.contains(char::is_whitespace)
}

/// A search row's first line of help.
const ABOUT_CHARS: usize = 220;

/// An argument's type in a word: `text`, `[object]`, `a|b`.
fn type_word(schema: &Value) -> String {
    if let Some(picks) = schema["enum"].as_array() {
        return picks.iter().map(pystr).collect::<Vec<_>>().join("|");
    }
    if let Some(any) = schema["anyOf"].as_array() {
        let kinds: Vec<String> = any.iter().map(type_word).filter(|kind| kind != "null").collect();
        return kinds.join("|");
    }
    match schema["type"].as_str() {
        Some("array") => format!("[{}]", type_word(&schema["items"])),
        Some(kind) => kind.to_string(),
        None => "any".into(),
    }
}

/// A tool's arguments in one line, the required ones first: `id: string, path: string, limit?: integer = 50`.
fn signature(schema: &Value) -> String {
    let required: HashSet<&str> = schema["required"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let mut args: Vec<(bool, String)> = schema["properties"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(name, _)| *name != "pretty")
        .map(|(name, spec)| {
            let must = required.contains(name.as_str());
            let default = spec.get("default").filter(|d| truthy(d)).map(|d| format!(" = {d}")).unwrap_or_default();
            (!must, format!("{name}{}: {}{default}", if must { "" } else { "?" }, type_word(spec)))
        })
        .collect();
    args.sort_by_key(|(optional, _)| *optional);
    args.into_iter().map(|(_, arg)| arg).collect::<Vec<_>>().join(", ")
}

/// A search's row: enough to pick the tool and call it. [`describe`] has everything.
fn short_row(tool: &Value, mode: &str, catalog: &Catalog) -> Value {
    let full = describe(tool, mode, catalog);
    let help = pystr(&full["description"]);
    let about = help.trim().split("\n\n").next().unwrap_or_default().split_whitespace().collect::<Vec<_>>().join(" ");
    let cut = if about.chars().count() > ABOUT_CHARS { about.chars().take(ABOUT_CHARS).collect::<String>() + "…" } else { about };
    let mut row = json!({"name": full["name"], "description": cut, "arguments": signature(&full["inputSchema"])});
    if full["connection_state"] == "unavailable" || full.get("allowed") == Some(&json!(false)) {
        row["unavailable"] = full["hint"].clone();
    }
    row
}

/// `search_tool_catalog`'s order: the name itself, the name it means, every word in the
/// name, every word anywhere. [`hits_first`] puts the search index's hits before it.
fn ranked(tools: &Tools, catalog: &Catalog, query: &str) -> Vec<String> {
    let query = query.trim();
    let resolved = if query.is_empty() || catalog.contains_key(query) { None } else { resolve_invented_tool_name(query, catalog) };
    let tokens = words(query);
    let mut hits: Vec<(i32, String)> = Vec::new();
    for row in &tools.rows {
        let name = row["name"].as_str().unwrap_or_default();
        let aliases: Vec<&str> = row["aliases"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let anywhere = words(&format!("{name} {} {}", row["description"].as_str().unwrap_or_default(), aliases.join(" ")));
        let score = if query == name {
            1000
        } else if resolved.as_deref() == Some(name) || aliases.contains(&query) {
            900
        } else if by_name(query) && name.starts_with(query) {
            NAMED
        } else if !tokens.is_empty() && tokens.is_subset(&words(name)) {
            700
        } else if !tokens.is_empty() && tokens.is_subset(&anywhere) {
            500
        } else {
            0
        };
        if query.is_empty() || score > 0 {
            hits.push((score, name.to_string()));
        }
    }
    hits.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    hits.into_iter().map(|(_, name)| name).collect()
}

/// The names closest to a name that is no tool: its words' matches, else the most words shared.
fn close(tools: &Tools, catalog: &Catalog, name: &str, limit: usize) -> Vec<String> {
    let mut names = ranked(tools, catalog, name);
    if names.is_empty() {
        let wanted: BTreeSet<String> = words(name).into_iter().filter(|w| w != "mcp" && w != "ducky").collect();
        let mut shared: Vec<(usize, String)> = tools
            .rows
            .iter()
            .filter_map(|row| {
                let tool = row["name"].as_str()?;
                let count = words(tool).intersection(&wanted).count();
                (count > 0).then(|| (count, tool.to_string()))
            })
            .collect();
        shared.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        names = shared.into_iter().map(|(_, tool)| tool).collect();
    }
    names.truncate(limit);
    names
}

/// The catalog's revision at the last discovery (`_note_catalog_revision`).
static SEEN: Mutex<String> = Mutex::new(String::new());

/// True when tools came, went or changed since `seen` (never at the first look).
fn moved(seen: &Mutex<String>, revision: &str) -> bool {
    let before = std::mem::replace(&mut *seen.lock().unwrap_or_else(|e| e.into_inner()), revision.to_string());
    !before.is_empty() && before != revision
}

/// The search index's hits (meaning and keywords) among the catalog's tools; none when the
/// index can't be read or takes too long, as it is a help and never a blocker.
async fn index_hits(tools: &Tools, text: &str, limit: usize) -> Vec<String> {
    let Ok(store) = crate::tools::core::REPOS.store().await else { return Vec::new() };
    let allowed: HashSet<String> = tools.rows.iter().filter_map(|row| row["name"].as_str().map(String::from)).collect();
    let search = crate::search::query::search_tools(store, text, allowed, limit);
    tokio::time::timeout(INDEX_WAIT, search).await.ok().and_then(Result::ok).unwrap_or_default()
}

/// `_ranked_tool_names`: the index's hits first, then the word matches it did not name.
fn hits_first(hits: Vec<String>, by_words: Vec<String>) -> Vec<String> {
    let mut seen: HashSet<String> = hits.iter().cloned().collect();
    let mut out = hits;
    out.extend(by_words.into_iter().filter(|name| seen.insert(name.clone())));
    out
}

/// The calling chat's mode, as the gates read it; "agent" outside the app's process.
async fn mode_of(identity: &Value) -> String {
    match crate::bridge::island_host::app() {
        Some(api) => gates::calling_mode(api, identity).await.unwrap_or_else(|_| "agent".into()),
        None => "agent".into(),
    }
}

/// `_mode_discovery`: in Ask and Plan mode, whether the tool may run.
fn mode_discovery(mode: &str, name: &str, catalog: &Catalog) -> Map<String, Value> {
    if mode != "ask" && mode != "plan" {
        return Map::new();
    }
    let reason = mode_tool_block_reason(mode, name, &json!({}), catalog, true);
    let title = if mode == "ask" { "Ask" } else { "Plan" };
    let allowed = reason.is_empty();
    let out = json!({
        "allowed": allowed,
        "mode": mode,
        "mode_reason": if allowed { format!("Allowed in {title} mode; dispatcher targets are checked at execution.") } else { reason.clone() },
        "hint": if allowed { "Call with ducky_call_tool(name, arguments) for an allowed target.".to_string() } else { reason },
    });
    out.as_object().cloned().unwrap_or_default()
}

fn describe(tool: &Value, mode: &str, catalog: &Catalog) -> Value {
    let mut row = catalog_row(tool);
    let name = pystr(&row["name"]);
    row["hint"] = json!(CALL_HINT);
    let discovery = mode_discovery(mode, &name, catalog);
    let reason = discovery.get("mode_reason").and_then(Value::as_str).unwrap_or_default().to_string();
    if let Value::Object(map) = &mut row {
        map.extend(discovery);
    }
    if row["connection_state"] == "unavailable" {
        row["hint"] = json!(format!("{UNAVAILABLE_HINT}{reason}"));
    }
    row
}

/// A described tool with its schema as `tools/list` sends it: no titles, no `pretty`.
fn lean(mut row: Value) -> Value {
    row["inputSchema"] = super::plugin_gate::lean_schema(&row["inputSchema"], false);
    row
}

/// `_discovery_cached_connections`: Epic's state from a probe answer under 5 s old; nothing
/// is probed for it. ponytail: Python also listed its plugin connections' cache, which this
/// process has no counterpart of.
fn connection_status(probed: Option<&Value>) -> Option<Value> {
    let probed = probed?;
    let online = probed["epic_mcp_online"].as_bool()?;
    let reason = probed["epic_mcp_reason"].as_str().filter(|r| ["", "disabled", "unreachable", "other_editor", "port_taken"].contains(r)).unwrap_or("unknown");
    Some(json!({"epic_mcp_online": online, "epic_mcp_reason": reason}))
}

/// `_discovery_miss_context`.
fn miss_context(prefix: &str) -> Map<String, Value> {
    let status = connection_status(super::epic::cached(5.0).as_ref());
    let unknown = if status.is_none() { STATUS_UNKNOWN } else { "" };
    Map::from_iter([("hint".to_string(), json!(format!("{prefix}{MISS_HINT}{unknown}"))), ("connection_status".to_string(), status.unwrap_or(Value::Null))])
}

/// `build_mcp_diagnostics`: the app's tool group and every stored nested server, with the
/// lists this process already has; nothing connects. A server whose last listing failed
/// reads offline, one with a live session connected.
/// ponytail: desktop plugin groups are not listed.
pub(crate) async fn diagnostics(server_id: &str, mode: &str) -> Value {
    let observed = async {
        let api = crate::bridge::island_host::app()?;
        let settings = crate::api::settings::load(api).await.ok()?;
        let disabled: Vec<String> = settings.get("disabled_builtin_toolsets").as_array().into_iter().flatten().map(pystr).collect();
        let stored = crate::store::misc::mcp_servers_get(api.repos.store().await.ok()?).await.ok()?;
        let mut inventories = LISTED.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let mut servers = crate::agent::turn::categories::builtin_group_rows(&disabled);
        for row in &servers {
            let group = pystr(&row["id"]);
            let tools = crate::tools::offered().into_iter().filter(|row| crate::agent::turn::categories::builtin_group_for_tool(row["name"].as_str().unwrap_or_default()) == Some(group.as_str()));
            inventories.insert(group.clone(), tools.collect());
        }
        servers.extend(stored.into_iter().map(|(id, block)| json!({"id": id, "enabled": block["disabled"] != true, "kind": "mcp"})));
        let failures = FAILED.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let connected = nested::pool().session_ids().into_iter().filter(|id| !failures.contains(id)).collect();
        Some(super::catalog::Observed { servers, inventories, failures, connected, complete: crate::plugins::pool().is_some(), ..Default::default() })
    };
    super::catalog::diagnostics_report(observed.await, server_id, mode)
}

fn int_or(args: &Value, key: &str, default: i64) -> Result<i64, String> {
    arg_int(args, key).map(|v| if v == 0 { default } else { v })
}

fn first_str(args: &Value, keys: &[&str]) -> String {
    keys.iter().map(|k| arg_str(args, k)).find(|v| !v.is_empty()).unwrap_or_default()
}

pub async fn ducky_get_tools(args: Value, who: Value) -> Value {
    let pretty = arg_bool(&args, "pretty");
    if arg_bool(&args, "diagnostics") {
        return text(tool_json(&diagnostics(&arg_str(&args, "server_id"), &mode_of(&who).await).await, pretty));
    }
    let (limit, offset) = match (int_or(&args, "limit", 10), arg_int(&args, "offset")) {
        (Ok(limit), Ok(offset)) => (limit.clamp(1, 50) as usize, offset.max(0) as usize),
        (Err(why), _) | (_, Err(why)) => return error(GET, why),
    };
    let (n, p) = (arg_str(&args, "name").trim().to_string(), arg_str(&args, "pattern").trim().to_string());
    let tools = gather().await;
    let revision = revision(&tools);
    // A plugin or server just switched on: its tools are found by meaning from the next search on.
    if moved(&SEEN, &revision) {
        if let Some(api) = crate::bridge::island_host::app() {
            crate::search::indexer::request_refresh(&api.repos);
        }
    }
    if n.is_empty() && p.is_empty() {
        let total = tools.rows.len();
        return text(tool_json(&json!({"count": total, "total": total, "revision": revision, "hint": EMPTY_HINT}), pretty));
    }
    let catalog = tools.catalog();
    let mode = mode_of(&who).await;
    if n.contains(',') {
        // Several tools' full schemas in one answer.
        let rows = n.split(',').map(str::trim).filter(|one| !one.is_empty()).take(20).map(|one| {
            let canonical = if catalog.contains_key(one) { Some(one.to_string()) } else { resolve_invented_tool_name(one, &catalog) };
            let row = canonical.as_deref().and_then(|c| tools.row(c));
            row.map_or_else(|| json!({"name": one, "found": false, "close_matches": close(&tools, &catalog, one, 3)}), |row| lean(describe(row, &mode, &catalog)))
        });
        return text(tool_json(&json!({"tools": rows.collect::<Vec<_>>(), "revision": revision}), pretty));
    }
    if !n.is_empty() {
        let canonical = if catalog.contains_key(&n) { Some(n.clone()) } else { resolve_invented_tool_name(&n, &catalog) };
        if let Some(row) = canonical.as_deref().and_then(|c| tools.row(c)) {
            let mut found = lean(describe(row, &mode, &catalog));
            found["revision"] = json!(revision);
            return text(tool_json(&found, pretty));
        }
        let mut near = hits_first(index_hits(&tools, &n, 10).await, close(&tools, &catalog, &n, 10));
        near.truncate(10);
        let mut miss = json!({"found": false, "name": n, "note": format!("tool not found in current catalog: {n}"), "close_matches": near, "revision": revision});
        if let Value::Object(map) = &mut miss {
            map.extend(miss_context(epic_call_line(&n).as_deref().unwrap_or(CLOSE_HINT)));
        }
        return text(tool_json(&miss, pretty));
    }
    let by_words = ranked(&tools, &catalog, &p);
    // The start of a name asks for the tools named so: they come before what the index finds.
    let named: Vec<String> = by_words.iter().filter(|name| by_name(&p) && name.starts_with(&p)).cloned().collect();
    let names = hits_first(named, hits_first(index_hits(&tools, &p, 50).await, by_words));
    let page: Vec<&String> = names.iter().skip(offset).take(limit).collect();
    let end = offset + page.len();
    let matches: Vec<Value> = page.iter().filter_map(|name| tools.row(name)).map(|row| short_row(row, &mode, &catalog)).collect();
    let mut out = json!({
        "pattern": p, "revision": revision, "total": names.len(), "count": page.len(), "offset": offset,
        "next_offset": if end < names.len() { json!(end) } else { Value::Null }, "matches": matches,
    });
    if let Value::Object(map) = &mut out {
        if names.is_empty() {
            map.extend(miss_context(""));
        } else {
            map.insert("hint".into(), json!(PAGE_HINT));
        }
    }
    text(tool_json(&out, pretty))
}

fn failed(message: &str) -> Value {
    json!({"content": [{"type": "text", "text": message}], "isError": true})
}

/// A plugin's tool, called by the agent `who` (or by a workflow's step, as [`grants::caller`]).
/// Sending a mail, trashing and sharing wait for the person's yes ([`ask_first`]), except in a
/// workflow the person or a trigger started.
pub(super) async fn plugin_call(tool: String, args: Value, who: Value) -> Value {
    let Some(pool) = crate::plugins::pool() else { return failed("the plugin host is not running") };
    let step = grants::in_workflow(&who);
    let who = if step { grants::caller(&who).await } else { who };
    if !(step && who.is_null()) {
        if let Err(why) = ask_first::approve(&who, &tool, &args).await {
            return failed(&why);
        }
    }
    match pool.call_tool(&tool, args, &who, crate::plugins::PANEL_LIMIT).await {
        Ok(Value::String(out)) => text(out),
        Ok(out) => text(tool_json(&out, false)),
        Err(why) => failed(&why),
    }
}

/// What an agent does now that UEFN's MCP did not answer; "" while it is online.
async fn uefn_next_step() -> String {
    let found = super::epic::probe(None, super::epic::PROBE_CACHE_S).await;
    super::epic::next_step(&found, crate::bridge::island_host::uefn_running().await)
}

/// The line for a guessed `unreal__X`: Epic's own tools have no `unreal__` name, they run
/// through `unreal__call_tool` (which finds the toolset itself).
fn epic_call_line(name: &str) -> Option<String> {
    let tool = name.strip_prefix(EPIC_PREFIX).filter(|tool| !tool.is_empty())?;
    Some(format!(
        "{name} is not a tool of its own: UEFN's tools run as ducky_call_tool(name=\"unreal__call_tool\", \
         arguments={{\"tool_name\": \"{tool}\", \"arguments\": {{...}}}}). unreal__list_toolsets, then \
         unreal__describe_toolsets, give the names this editor has. "
    ))
}

/// The answer to an `unreal__*` call while Epic's server is not in the catalog (switched off
/// in Ducky): "No tool has that name" sent agents looking for another name.
fn epic_not_listed(tool: &str, chat: &str, next: &str) -> Value {
    let error = nested::pool().unanswered(chat, format!("{tool} did not run: UEFN's MCP is not connected."));
    json!({"ok": false, "tool": tool, "error": error, "hint": if next.is_empty() { NOT_LISTED_YET } else { next }, "fail": "offline"})
}

async fn nested_call(server: String, url: String, tool: String, args: Value) -> Value {
    // Epic's MCP: where its editor is now and whether that is UEFN. A port held by the other
    // editor or another program answers with the steps, and nothing is sent there.
    let (url, uefn) = if server == EPIC_MCP_SERVER_ID {
        match super::epic::target(&url).await {
            Ok(found) => found,
            Err(steps) => return failed(&steps),
        }
    } else {
        (url, false)
    };
    let epic = server == EPIC_MCP_SERVER_ID;
    let answer = match super::pushes::Kind::of(&tool, &args).filter(|_| epic && uefn) {
        Some(kind) => super::pushes::shared(kind, server, url, tool, args).await,
        None => nested::pool().call_tool(&server, &url, &tool, &args, uefn, None).await,
    };
    match answer {
        Ok(out) => text(out),
        // No answer from the editor (its own answers are JSON): why, and what to do instead.
        Err(why) if epic && !why.starts_with('{') => failed(format!("{why}\n{}", uefn_next_step().await).trim_end()),
        Err(why) => failed(&why),
    }
}

/// A built-in tool only Python serves yet: a direct call on its tool server, under its gates.
async fn python_call(tool: &str, args: &Value, who: &Value) -> Value {
    let Ok(upstream) = Upstream::connect(&crate::app_data_dir(), who.clone()).await else { return failed(server::DOWN) };
    let id = json!(format!("ducky-rs-dispatch-{}", crate::api::uuid4()));
    let answer = match upstream.request(&id, "tools/call", &json!({"name": tool, "arguments": args})).await {
        Err(_) => failed(server::RESTARTED),
        Ok(frame) => match frame.get("error").filter(|e| !e.is_null()) {
            Some(why) => failed(why["message"].as_str().unwrap_or("the tool server refused this call")),
            None => frame.get("result").cloned().unwrap_or(json!({})),
        },
    };
    upstream.bye().await;
    answer
}

/// `_with_tool_note`.
fn with_note(data: String, note: &str) -> String {
    if note.is_empty() {
        return data;
    }
    match serde_json::from_str::<Value>(&data) {
        Ok(Value::Object(mut map)) => {
            map.insert("tool_note".into(), json!(note));
            tool_json(&Value::Object(map), false)
        }
        _ => data,
    }
}

/// `work` runs as the calling chat's: Epic failures are counted per chat, not across them.
/// A direct `unreal__*` call comes here too, through `ducky_call_tool`.
async fn in_chat<F: std::future::Future>(who: &Value, work: F) -> F::Output {
    nested::as_chat(who["conv_id"].as_str().unwrap_or_default().trim().to_string(), work).await
}

/// The answer `ducky_call_tool` gives for the tool's result.
async fn shaped(result: Value, ran: &str, note: &str, pretty: bool) -> Value {
    let body = nested::content_text(&result["content"]);
    let mut payload = if result["isError"] == Value::Bool(true) {
        let prefix = format!("Error executing tool {ran}: ");
        json!({"ok": false, "tool": ran, "error": body.strip_prefix(prefix.as_str()).unwrap_or(&body), "hint": ""})
    } else {
        let tool = ran.to_string();
        let data = tokio::task::spawn_blocking(move || inline_or_spill(&tool, body, INLINE_MAX)).await.unwrap_or_default();
        if data.trim().starts_with(['{', '[']) {
            return text(with_note(data, note));
        }
        json!({"ok": true, "tool": ran, "data": data})
    };
    if !note.is_empty() {
        payload["tool_note"] = json!(note);
    }
    text(tool_json(&payload, pretty))
}

pub async fn ducky_call_tool(args: Value, who: Value) -> Value {
    call_with(gather().await, args, who, to_listener).await
}

/// [`ducky_call_tool`] over a gathered catalog; `send` is how a listener command reaches UEFN.
async fn call_with(tools: Tools, args: Value, who: Value, send: ListenerSend) -> Value {
    let pretty = arg_bool(&args, "pretty");
    let mut tool_name = arg_str(&args, "name").trim().to_string();
    let mut arguments = args.get("arguments").cloned().unwrap_or(Value::Null);
    let catalog = tools.catalog();
    let mode = mode_of(&who).await;
    if mode != "agent" {
        let asked = json!({"name": args.get("name").cloned().unwrap_or(Value::Null), "arguments": arguments});
        let reason = mode_tool_block_reason(&mode, CALL, &asked, &catalog, false);
        if !reason.is_empty() {
            return text(tool_json(&json!({"ok": false, "tool": arg_str(&args, "name"), "error": mode_blocked(&reason)}), pretty));
        }
    }
    // A call wrapped twice (ducky_call_tool → ducky_call_tool → the tool) means the inner
    // tool; models also spell it {"tool": …, "args": …}.
    for _ in 0..3 {
        let inner = if arguments.is_object() { arguments.clone() } else { json!({}) };
        let inner_name = first_str(&inner, &["name", "tool", "tool_name"]).trim().to_string();
        if tool_name != CALL || inner_name.is_empty() {
            break;
        }
        tool_name = inner_name;
        arguments = ["arguments", "args", "input"].iter().find_map(|k| inner.get(*k).cloned()).unwrap_or(Value::Null);
    }
    if tool_name.is_empty() {
        return error(CALL, EMPTY_NAME);
    }
    let a = if arguments.is_object() { arguments } else { json!({}) };
    if tool_name == "ducky_find_tools" {
        return match (int_or(&a, "limit", 20), int_or(&a, "offset", 0)) {
            (Ok(limit), Ok(offset)) => ducky_get_tools(json!({"pattern": first_str(&a, &["query", "pattern"]), "limit": limit, "offset": offset, "pretty": pretty}), who).await,
            (Err(why), _) | (_, Err(why)) => error(CALL, why),
        };
    }
    let tool_name = HIDDEN_ALIASES.iter().find(|(old, _)| *old == tool_name).map_or(tool_name.clone(), |(_, new)| new.to_string());
    if tool_name == GET {
        // Agents reach for ducky_call_tool out of habit: answer it.
        return match (int_or(&a, "limit", 10), int_or(&a, "offset", 0)) {
            (Ok(limit), Ok(offset)) => {
                let asked = json!({
                    "name": arg_str(&a, "name"), "pattern": first_str(&a, &["pattern", "query"]), "limit": limit, "offset": offset,
                    "diagnostics": a.get("diagnostics").is_some_and(truthy), "server_id": arg_str(&a, "server_id"), "pretty": pretty,
                });
                ducky_get_tools(asked, who).await
            }
            (Err(why), _) | (_, Err(why)) => error(CALL, why),
        };
    }
    if tool_name == CALL {
        return error(CALL, TWICE);
    }
    if EXCLUDED_TOOLS.contains(&tool_name.as_str()) {
        return error(CALL, excluded(&tool_name));
    }
    if tool_name.starts_with(EPIC_PREFIX) && !tools.homes.keys().any(|name| name.starts_with(EPIC_PREFIX)) {
        let chat = who["conv_id"].as_str().unwrap_or_default().trim();
        return text(tool_json(&epic_not_listed(&tool_name, chat, &uefn_next_step().await), pretty));
    }
    let ran = if tools.homes.contains_key(&tool_name) { tool_name.clone() } else { resolve_invented_tool_name(&tool_name, &catalog).unwrap_or_else(|| tool_name.clone()) };
    // A guessed name that ran as the tool it meant: say so, or the model guesses again.
    let note = if ran != tool_name && !tool_name.starts_with("mcp") { format!("{tool_name} is not a tool: this ran {ran}. Use that name.") } else { String::new() };
    let Some(home) = tools.homes.get(&ran).cloned() else {
        if let Some(line) = epic_call_line(&ran) {
            return text(tool_json(&json!({"ok": false, "tool": ran, "error": format!("Unknown tool: {ran}"), "hint": line.trim_end(), "fail": "not_found"}), pretty));
        }
        let cleaned: Vec<String> = words(&ran).into_iter().filter(|w| w != "mcp" && w != "ducky").collect();
        let query = if cleaned.is_empty() { ran.clone() } else { cleaned.join(" ") };
        let closest = close(&tools, &catalog, &query, 3);
        let mut payload = json!({"ok": false, "tool": ran, "error": format!("Unknown tool: {ran}"), "hint": "", "fail": "not_found"});
        if !closest.is_empty() {
            payload["hint"] = json!(format!("No tool has that name. Closest: {}. Call one of them, or search with ducky_get_tools(pattern=...) in plain words.", closest.join(", ")));
            payload["close_matches"] = json!(closest);
        }
        return text(tool_json(&payload, pretty));
    };
    let work: Option<Called> = match home {
        Home::Builtin => crate::tools::panel::takeover::run(&ran, &a, &who),
        Home::Plugin => Some(Box::pin(plugin_call(ran.clone(), a.clone(), who.clone())) as Called),
        Home::Nested { server, url, tool } => Some(Box::pin(nested_call(server, url, tool, flat_args(tools.row(&ran), a.clone()))) as Called),
        Home::Stdio { server, block, tool } => Some(Box::pin(stdio_call(server, block, tool, flat_args(tools.row(&ran), a.clone()))) as Called),
        // The build-and-retry preflight is Python's: those pass through below.
        Home::Listener { .. } if dynamic_tools::PREFLIGHT_COMMANDS.contains(&ran.as_str()) => None,
        Home::Listener { params } => Some(Box::pin(listener_call(ran.clone(), a.clone(), params, who.clone(), send)) as Called),
    };
    // Two copies of every tool there is, 4 MB with one connected site: the call may now wait for
    // minutes (a run) or hours (a question to the person).
    drop((tools, catalog));
    let Some(work) = work else { return shaped(python_call(&ran, &a, &who).await, &ran, &note, pretty).await };
    let api = crate::bridge::island_host::app();
    if let Some(api) = api {
        // The mode was judged above, against this tool.
        if let Some(why) = gates::before_with(api, &ran, &who, |_| String::new()).await {
            return text(tool_json(&json!({"ok": false, "tool": ran, "error": why, "hint": ""}), pretty));
        }
    }
    let started = Instant::now();
    let result = in_chat(&who, work).await;
    if let Some(api) = api {
        gates::after(api, &ran, &a, &who, &result, started, false).await;
        gates::mark_inner_counted();
    }
    shaped(result, &ran, &note, pretty).await
}

/// Register: `ducky_get_tools` and `ducky_call_tool`.
pub fn tools() -> HashMap<&'static str, Run> {
    HashMap::from([(GET, (|args, who| Box::pin(ducky_get_tools(args, who))) as Run), (CALL, |args, who| Box::pin(ducky_call_tool(args, who)))])
}

/// Test route body: `{"servers"?: {id: block}}` replaces the nested servers first.
pub async fn probe(body: &Value) -> Value {
    if let Some(servers) = body["servers"].as_object() {
        if let Ok(store) = crate::tools::core::REPOS.store().await {
            let _ = crate::store::misc::mcp_servers_replace(store, servers.clone()).await;
        }
        forget_lists();
    }
    let args = body.get("args").cloned().unwrap_or(json!({}));
    let who = body.get("identity").cloned().unwrap_or(json!({}));
    match body["name"].as_str() {
        Some(GET) => ducky_get_tools(args, who).await,
        Some(CALL) => ducky_call_tool(args, who).await,
        _ => json!({"error": "not a dispatcher tool"}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog_of(names: &[&str]) -> (Tools, Catalog) {
        let mut tools = Tools::default();
        for name in names {
            tools.add(json!({"name": name, "description": format!("does {name}")}), Home::Builtin);
        }
        let catalog = tools.catalog();
        (tools, catalog)
    }

    #[test]
    fn names_rank_before_words_anywhere_and_excluded_tools_never_list() {
        let (tools, catalog) = catalog_of(&["workspace_read_file", "workspace_find", "file_outline", "shutdown"]);
        assert!(!tools.homes.contains_key("shutdown"));
        assert_eq!(ranked(&tools, &catalog, "workspace_read_file")[0], "workspace_read_file");
        assert_eq!(ranked(&tools, &catalog, "file"), vec!["file_outline", "workspace_read_file"]);
        assert_eq!(ranked(&tools, &catalog, "does find"), vec!["workspace_find"]);
        assert!(ranked(&tools, &catalog, "nothing").is_empty());
    }

    #[test]
    fn the_start_of_a_name_finds_the_tools_named_so_first() {
        let (tools, catalog) = catalog_of(&["ducky_mcp_set_plugin", "ducky_plugin_test", "ducky_plugin_apply"]);
        assert_eq!(ranked(&tools, &catalog, "ducky_plugin"), vec!["ducky_plugin_apply", "ducky_plugin_test", "ducky_mcp_set_plugin"]);
        assert!(!by_name("plugin") && !by_name("test a ducky_plugin"));
    }

    #[test]
    fn a_search_row_has_the_first_lines_and_the_arguments_in_one_line() {
        let schema = json!({"required": ["id"], "properties": {
            "changes": {"anyOf": [{"type": "array", "items": {"type": "object"}}, {"type": "null"}], "default": null},
            "id": {"type": "string"}, "limit": {"type": "integer", "default": 50}, "pretty": {"type": "boolean"}, "way": {"enum": ["in", "out"], "type": "string"}}});
        let tool = json!({"name": "x", "description": "Does x\nand y.\n\nMore about it.", "inputSchema": schema});
        let row = short_row(&tool, "agent", &Catalog::default());
        let (args, about) = (pystr(&row["arguments"]), pystr(&row["description"]));
        assert!(args.starts_with("id: string, ") && !args.contains("pretty"), "{args}");
        for part in ["changes?: [object]", "limit?: integer = 50", "way?: in|out"] {
            assert!(args.contains(part), "{args}");
        }
        assert_eq!((about.as_str(), row.as_object().unwrap().len()), ("Does x and y.", 3));
    }

    #[test]
    fn a_miss_gets_the_names_sharing_most_words() {
        let (tools, catalog) = catalog_of(&["project_memory_get", "project_memory_list", "web_fetch"]);
        assert_eq!(close(&tools, &catalog, "ducky memory get thing", 3), vec!["project_memory_get", "project_memory_list"]);
    }

    #[test]
    fn ask_mode_discovery_says_whether_a_tool_may_run() {
        let (_, catalog) = catalog_of(&["workspace_read_file", "workspace_write_file"]);
        assert!(mode_discovery("agent", "workspace_write_file", &catalog).is_empty());
        let read = mode_discovery("ask", "workspace_read_file", &catalog);
        assert_eq!(read["allowed"], true);
        assert_eq!(read["mode_reason"], "Allowed in Ask mode; dispatcher targets are checked at execution.");
        let write = mode_discovery("plan", "workspace_write_file", &catalog);
        assert_eq!(write["allowed"], false);
        assert_eq!(write["hint"], "blocked in Plan mode: tool is not a verified read operation");
    }

    #[test]
    fn a_catalog_row_has_every_discovery_field() {
        let row = catalog_row(&json!({"name": "x", "_meta": {"ducky_availability": {"state": "unavailable", "reason": "off"}}}));
        assert_eq!(row["inputSchema"], json!({"type": "object", "properties": {}}));
        assert_eq!((row["connection_state"].clone(), row["reason"].clone()), (json!("unavailable"), json!("off")));
        let keys: Vec<&String> = row.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["name", "description", "inputSchema", "annotations", "aliases", "provider", "connection_state", "reason", "source_revision", "_meta"]);
    }

    #[test]
    fn a_tool_note_joins_a_json_object_only() {
        assert_eq!(with_note("{\"a\":1}".into(), "n"), "{\"a\":1,\"tool_note\":\"n\"}");
        assert_eq!(with_note("[1]".into(), "n"), "[1]");
        assert_eq!(with_note("{\"a\":1}".into(), ""), "{\"a\":1}");
    }

    #[test]
    fn a_nested_servers_tool_is_told_from_the_apps_own() {
        let mut tools = Tools::default();
        tools.add(json!({"name": "site__forms_list"}), Home::Nested { server: "site".into(), url: "http://127.0.0.1:1/mcp".into(), tool: "forms_list".into() });
        tools.add(json!({"name": "workspace_find"}), Home::Builtin);
        assert!(runs_nested(&tools, "site__forms_list"));
        assert!(!runs_nested(&tools, "workspace_find") && !runs_nested(&tools, "nobody__x"));
    }

    #[test]
    fn each_own_refusal_counts_with_its_reason_word() {
        use crate::api::usage_events::no_kind;
        assert_eq!(no_kind(&format!("Error executing tool {CALL}: {TWICE}")), "args");
        assert_eq!(no_kind(&format!("Error executing tool {CALL}: {EMPTY_NAME}")), "args");
        assert_eq!(no_kind(&format!("Error executing tool {CALL}: {}", excluded("shutdown"))), "rule");
        assert_eq!(no_kind(&mode_blocked("blocked in Plan mode: tool is not a verified read operation")), "rule");
    }

    /// What the stand-in listener was sent: (caller, command, params).
    static SENT: Mutex<Vec<Value>> = Mutex::new(Vec::new());

    fn stand_in(who: Value, command: String, params: Value) -> Sending {
        Box::pin(async move {
            SENT.lock().unwrap().push(json!([who["conv_id"], command, params]));
            Ok(json!({"made": params["path"]}))
        })
    }

    fn with_kept_commands() -> Tools {
        let mut tools = Tools::default();
        tools.add(json!({"name": "workspace_find", "description": "finds files"}), Home::Builtin);
        let kept = [
            json!({"name": "make_thing", "doc": "Makes a thing.", "params": [{"name": "path"}]}),
            json!({"name": "workspace_find", "doc": "the listener's own copy"}),
        ];
        add_kept_commands(&mut tools, &kept);
        tools
    }

    #[tokio::test]
    async fn a_kept_listener_command_is_found_and_called_through_ducky_call_tool() {
        let tools = with_kept_commands();
        assert!(matches!(tools.homes.get("workspace_find"), Some(Home::Builtin)), "a real tool with the same name wins");
        assert!(ranked(&tools, &tools.catalog(), "make_thing").first().is_some_and(|n| n == "make_thing"), "ducky_get_tools finds it");
        let asked = json!({"name": "make_thing", "arguments": {"params": {"path": "/Game/A"}}});
        let out = call_with(tools, asked, json!({"conv_id": "chat-1"}), stand_in).await;
        let said: Value = serde_json::from_str(&nested::content_text(&out["content"])).unwrap();
        assert_eq!(said, json!({"made": "/Game/A"}), "{out}");
        let sent: Vec<Value> = SENT.lock().unwrap().iter().filter(|s| s[1] == "make_thing").cloned().collect();
        assert_eq!(sent, vec![json!(["chat-1", "make_thing", {"path": "/Game/A"}])]);
    }

    #[tokio::test]
    async fn a_name_neither_a_tool_nor_a_kept_command_is_still_unknown() {
        let out = call_with(with_kept_commands(), json!({"name": "zzqx_vortle", "arguments": {}}), json!({}), stand_in).await;
        let said: Value = serde_json::from_str(&nested::content_text(&out["content"])).unwrap();
        assert_eq!((said["error"].as_str(), said["fail"].as_str()), (Some("Unknown tool: zzqx_vortle"), Some("not_found")));
        assert!(SENT.lock().unwrap().iter().all(|s| s[1] != "zzqx_vortle"), "nothing was sent to UEFN");
    }

    #[tokio::test]
    async fn an_epic_tool_while_uefn_is_closed_says_so_and_what_to_do_not_that_no_tool_has_that_name() {
        let who = json!({"conv_id": format!("closed-{}", crate::api::uuid4())});
        let mut said = Vec::new();
        for name in ["unreal__list_toolsets", "unreal__call_tool", "unreal__call_tool"] {
            let out = call_with(with_kept_commands(), json!({"name": name, "arguments": {}}), who.clone(), stand_in).await;
            said.push(serde_json::from_str::<Value>(&nested::content_text(&out["content"])).unwrap());
        }
        assert_eq!((&said[0]["fail"], &said[0]["error"]), (&json!("offline"), &json!("unreal__list_toolsets did not run: UEFN's MCP is not connected.")));
        assert!(!pystr(&said[0]["hint"]).is_empty() && !said[0].to_string().contains("No tool has that name"));
        assert!(!pystr(&said[1]["error"]).contains("STOP") && pystr(&said[2]["error"]).contains("STOP: UEFN's MCP has not answered 3 calls in a row"), "{said:?}");
        assert_eq!(epic_not_listed("unreal__x", "", "")["hint"], NOT_LISTED_YET, "it is up: one more call");
    }

    #[tokio::test]
    async fn epics_entry_tools_are_there_before_its_editor_ever_listed_them() {
        // Nothing answers on this port, as while UEFN still loads.
        let rows = server_tools(EPIC_MCP_SERVER_ID.into(), "http://127.0.0.1:9/mcp".into()).await;
        let names: Vec<&str> = rows.iter().filter_map(|row| row["name"].as_str()).collect();
        assert_eq!(names, ["list_toolsets", "describe_toolsets", "describe_tools", "call_tool"]);
        for row in &rows {
            let listed = crate::mcp::bridge_proxy::proxy_row(row);
            assert!(listed["inputSchema"]["properties"].get("params").is_none(), "its own arguments: {listed}");
        }
        assert!(last_list("another-server").is_empty(), "only Epic's have a stand-in");
    }

    #[tokio::test]
    async fn a_guessed_epic_name_gets_the_call_that_runs_it_and_no_other_servers_tools() {
        let mut tools = with_kept_commands();
        for tool in ["call_tool", "list_toolsets"] {
            tools.add(json!({"name": format!("{EPIC_PREFIX}{tool}")}), Home::Nested { server: EPIC_MCP_SERVER_ID.into(), url: "http://127.0.0.1:9/mcp".into(), tool: tool.into() });
        }
        let out = call_with(tools, json!({"name": "unreal__GetActors", "arguments": {}}), json!({}), stand_in).await;
        let said: Value = serde_json::from_str(&nested::content_text(&out["content"])).unwrap();
        let hint = pystr(&said["hint"]);
        assert!(hint.contains("unreal__call_tool") && hint.contains("\"tool_name\": \"GetActors\""), "{said}");
        assert_eq!((&said["fail"], said.get("close_matches")), (&json!("not_found"), None));
        assert_eq!(epic_call_line("workspace_find"), None);
    }

    #[test]
    fn a_miss_says_how_to_go_on_and_never_to_report_it() {
        for word in ["no reason to stop", "pattern=", "skill_search", "unreal__list_toolsets", "next_step"] {
            assert!(MISS_HINT.contains(word), "{word}");
        }
        assert!(!MISS_HINT.to_lowercase().contains("report"));
    }

    #[test]
    fn a_nested_call_reaches_its_server_flat_whether_sent_flat_or_wrapped() {
        let row = json!({"name": "site__report", "inputSchema": {"type": "object", "properties": {"days": {"type": "integer"}}}});
        let flat = flat_args(Some(&row), json!({"days": 1}));
        assert_eq!(flat, json!({"days": 1}));
        assert_eq!(flat_args(Some(&row), json!({"params": {"days": 1}})), flat, "the old proxy's shape");
        assert_eq!(flat_args(Some(&row), json!({"params": {"days": 1}, "pretty": true})), flat, "its pretty too");
        assert_eq!(flat_args(Some(&row), json!({"params": null})), json!({}));
        // A tool whose own argument is called params keeps it.
        let own = json!({"name": "s__q", "inputSchema": {"type": "object", "properties": {"params": {"type": "object"}, "pretty": {"type": "boolean"}}}});
        assert_eq!(flat_args(Some(&own), json!({"params": {"a": 1}, "pretty": true})), json!({"params": {"a": 1}, "pretty": true}));
        // Other arguments beside params: sent as they came.
        assert_eq!(flat_args(Some(&row), json!({"params": {"a": 1}, "days": 2})), json!({"params": {"a": 1}, "days": 2}));
    }

    #[tokio::test]
    async fn each_chat_runs_its_tool_as_itself() {
        let mine = in_chat(&json!({"conv_id": "chat-a"}), async { nested::current_chat() }).await;
        let theirs = in_chat(&json!({"conv_id": "chat-b"}), async { nested::current_chat() }).await;
        assert_eq!((mine.as_str(), theirs.as_str()), ("chat-a", "chat-b"));
        assert_eq!(in_chat(&json!({}), async { nested::current_chat() }).await, "", "no chat named, no chat");
    }

    #[test]
    fn the_index_hits_come_first_and_each_name_is_listed_once() {
        let hits = vec!["place_actor".to_string(), "workspace_find".to_string()];
        let by_words = vec!["workspace_find".to_string(), "file_outline".to_string()];
        assert_eq!(hits_first(hits, by_words.clone()), vec!["place_actor", "workspace_find", "file_outline"]);
        assert_eq!(hits_first(Vec::new(), by_words.clone()), by_words, "no index: the word order as before");
    }

    #[test]
    fn a_changed_catalog_is_indexed_again_but_not_the_first_one_seen() {
        let seen = Mutex::new(String::new());
        assert_eq!(["r1", "r1", "r2", "r2", "r1"].map(|revision| moved(&seen, revision)), [false, false, true, false, true]);
    }

    #[test]
    fn a_miss_names_epics_cached_state_and_unknown_without_one() {
        assert_eq!(connection_status(None), None);
        assert_eq!(connection_status(Some(&json!({"epic_mcp_reason": "unreachable"}))), None, "no online answer: unknown");
        let seen = json!({"epic_mcp_online": false, "epic_mcp_reason": "other_editor", "epic_mcp_url": "http://127.0.0.1:1"});
        assert_eq!(connection_status(Some(&seen)), Some(json!({"epic_mcp_online": false, "epic_mcp_reason": "other_editor"})));
        let odd = json!({"epic_mcp_online": true, "epic_mcp_reason": "a provider's own words"});
        assert_eq!(connection_status(Some(&odd)).unwrap()["epic_mcp_reason"], "unknown", "no provider text is forwarded");
    }

    #[test]
    fn an_indexed_tool_row_says_who_provides_it() {
        assert_eq!(owned_row(&json!({"name": "epic__spawn_actor"}))["owner_label"], "MCP server: epic");
        let plugin = owned_row(&json!({"name": "media_find", "plugin": "media-kit"}));
        assert_eq!((&plugin["owner_label"], &plugin["plugin_id"]), (&json!("Plugin: media-kit"), &json!("media-kit")));
        assert_eq!(owned_row(&json!({"name": "workspace_find"}))["owner_label"], "UEFN Ducky");
    }

    #[test]
    fn a_stdio_row_calls_its_server_by_the_bare_tool_name() {
        assert_eq!(stdio_tool("duckyos-site", "duckyos-site__marketplace_upload_ticket"), "marketplace_upload_ticket");
        assert_eq!(stdio_tool("", "__x"), "__x");
        assert_eq!(stdio_tool("a", "b__x"), "b__x");
    }
}
