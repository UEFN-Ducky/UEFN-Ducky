//! Settings → MCPs panel methods (`panel_api_store.py`, `panel_api_automations.py`): the
//! nested MCP servers' rows, switches, connection editor and Test; the built-in tool group;
//! the desktop plugins' agent-tool rows; the tool catalogs.
//!
//! The servers store is `mcp::servers`. What a desktop plugin registered is the plugin
//! host's state: it is asked with its `panel_method` op (`get_uefn_plugin_contributions`,
//! `set_uefn_plugin_enabled`) and its `list_tools`; plugin install and load stay there.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Map, Value};

use crate::agent::turn::blocks::{catalog_revision, search_tool_catalog, tool_catalog_row};
use crate::agent::turn::categories::{builtin_group_rows, count_builtin_group_tools, enabled_builtin_group_ids, filter_builtin_tools, is_builtin_group, set_builtin_group_enabled, tool_category, CATEGORIES};
use crate::agent::turn::toolsets::{CORE_TOOLS, DESTRUCTIVE_TOOLS, EXCLUDED_TOOLS};
use crate::api::{Api, Method, Reach};
use crate::mcp::{catalog, registry, servers};
use crate::plugins::panel_methods::{forward, Route};
use crate::store::pyjson::{pystr, truthy};

type Fields = Map<String, Value>;

/// This area's methods, by their names in `api_contract.json` (any signed-in caller, but
/// the MCP config file only from Ducky's own window, as Python's `REMOTE_DENY`).
pub fn methods() -> HashMap<&'static str, Method> {
    macro_rules! table {
        ($($name:ident,)*) => {
            HashMap::from([$((stringify!($name), Method { run: |api, args| Box::pin($name(api, args)), reach: Reach::Anyone }),)*])
        };
    }
    let mut all = table! {
        list_mcp_servers,
        list_mcp_plugins,
        get_chat_mcp_plugins,
        set_mcp_server_enabled,
        set_mcp_plugin_enabled,
        create_mcp_server,
        create_mcp_plugin,
        delete_mcp_server,
        delete_mcp_plugin,
        get_mcp_server_connection,
        save_mcp_server_connection,
        test_mcp_server,
        test_mcp_plugin,
        get_mcp_diagnostics,
        get_mcp_tools_catalog,
        get_mcp_server_tools,
        get_workflow_tools_catalog,
        get_uefn_plugin_secret_status,
        get_uefn_plugin_allowed_models,
        get_mcp_config,
        set_mcp_config,
    };
    for name in ["get_mcp_config", "set_mcp_config"] {
        if let Some(method) = all.get_mut(name) {
            method.reach = Reach::Window;
        }
    }
    all
}

// ---- arguments and stores -------------------------------------------------------------

fn text(args: &Fields, key: &str) -> String {
    args.get(key).filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

fn flag(args: &Fields, key: &str) -> bool {
    args.get(key).is_some_and(truthy)
}

fn null_or(args: &Fields, key: &str, empty: Value) -> Value {
    args.get(key).filter(|v| !v.is_null()).cloned().unwrap_or(empty)
}

async fn store(api: &Api) -> Result<&crate::store::Store, String> {
    api.repos.store().await.map_err(|e| e.0)
}

/// The setting `disabled_builtin_toolsets`.
async fn disabled_groups(api: &Api) -> Vec<String> {
    let Ok(settings) = crate::api::settings::load(api).await else { return Vec::new() };
    settings.get("disabled_builtin_toolsets").as_array().into_iter().flatten().map(pystr).collect()
}

/// Save one of this area's list settings; its default (`[]` in `settings_defaults.json`) is no row.
async fn save_setting(api: &Api, key: &str, value: Value) -> Result<(), String> {
    let repo = api.repos.settings().await.map_err(|e| e.0)?;
    let defaults = Fields::from_iter([(key.to_string(), json!([]))]);
    repo.save_fields(Fields::from_iter([(key.to_string(), value)]), defaults, None).await.map(drop).map_err(|e| e.0)
}

// ---- the desktop plugins --------------------------------------------------------------

/// What the plugin host has: whether it finished loading (`plugins_ready`), each plugin's
/// `agent_tools` contribution, the installed plugins' rows and the tools each registered.
#[derive(Default)]
pub struct Desktop {
    pub ready: bool,
    pub agent_tools: Fields,
    pub installed: Vec<Value>,
    pub registered: BTreeMap<String, BTreeSet<String>>,
}

impl Desktop {
    async fn read(api: &Arc<Api>) -> Desktop {
        let listed = crate::api::plugin_store::list_uefn_plugins(Arc::clone(api), Fields::new()).await.ok();
        let installed = listed.and_then(|v| v["plugins"].as_array().cloned()).unwrap_or_default();
        // ponytail: no host running reads as still loading, as Python's first call does.
        let Some(pool) = crate::plugins::pool() else { return Desktop { installed, ..Default::default() } };
        let contrib = forward(Arc::clone(api), "get_uefn_plugin_contributions", Route::Every, Fields::new()).await.unwrap_or_default();
        let mut registered: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for row in pool.list_tools().await {
            if let (Some(pid), Some(name)) = (row["plugin"].as_str().filter(|p| !p.is_empty()), row["name"].as_str()) {
                registered.entry(pid.to_string()).or_default().insert(name.to_string());
            }
        }
        Desktop { ready: contrib["ok"] == true, agent_tools: contrib["agent_tools"].as_object().cloned().unwrap_or_default(), installed, registered }
    }

    fn plugin(&self, pid: &str) -> Option<&Value> {
        self.installed.iter().find(|row| row["id"] == pid)
    }

    /// `_plugin_tool_names_for`: the contribution's tools and the registered ones, sorted.
    fn tool_names(&self, pid: &str, meta: Option<&Value>) -> Vec<String> {
        let mut names: BTreeSet<String> = meta.and_then(|m| m["tools"].as_array()).into_iter().flatten().filter_map(Value::as_str).map(str::trim).filter(|n| !n.is_empty()).map(String::from).collect();
        names.extend(self.registered.get(pid).into_iter().flatten().cloned());
        names.into_iter().collect()
    }

    /// `is_uefn_agent_tool_plugin`.
    pub fn has_agent_tools(&self, pid: &str) -> bool {
        if self.registered.get(pid).is_some_and(|n| !n.is_empty()) || self.agent_tools.contains_key(pid) {
            return true;
        }
        self.plugin(pid).is_some_and(|p| truthy(&tools_meta(p)))
    }

    /// `count_uefn_plugin_tools`.
    pub fn tool_count(&self, pid: &str) -> usize {
        self.tool_names(pid, self.agent_tools.get(pid).filter(|m| m.is_object())).len()
    }

    /// `uefn_agent_tool_rows`: the enabled plugins that contribute agent tools.
    pub fn agent_tool_rows(&self, plugins_dir: &Path) -> Vec<Value> {
        let mut rows = Vec::new();
        let mut ids: Vec<&String> = self.agent_tools.keys().collect();
        ids.sort();
        for pid in ids {
            let Some(plug) = self.plugin(pid).filter(|p| p["enabled"] == true) else { continue };
            let meta = self.agent_tools.get(pid).filter(|m| m.is_object());
            let names = self.tool_names(pid, meta);
            let category = meta.map(|m| &m["category"]).filter(|c| truthy(c)).map(pystr).unwrap_or_else(|| pid.clone());
            rows.push(row(pid, plug, &names, &format!("App plugin tools ({category})"), &["app-plugin"], true, true, &plugins_dir.join(pid).to_string_lossy()));
        }
        rows
    }

    /// `uefn_plugin_tool_group_rows`: every installed plugin with tools, on or off.
    pub fn tool_group_rows(&self) -> Vec<Value> {
        let mut rows = Vec::new();
        for plug in &self.installed {
            let pid = pystr(&plug["id"]).trim().to_string();
            if pid.is_empty() {
                continue;
            }
            let declared = tools_meta(plug);
            let meta = match self.agent_tools.get(&pid).filter(|m| m.is_object()) {
                Some(meta) => Some(meta.clone()),
                None if declared.is_object() => {
                    let names: Vec<String> = declared["tools"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::trim).filter(|n| !n.is_empty()).map(String::from).collect();
                    let category = if truthy(&declared["category"]) { pystr(&declared["category"]) } else { pid.clone() };
                    Some(json!({"category": category, "tools": names}))
                }
                None if declared == Value::Bool(true) => Some(json!({"category": pid, "tools": []})),
                None => None,
            };
            let names = self.tool_names(&pid, meta.as_ref());
            if names.is_empty() && !truthy(&declared) && !self.registered.contains_key(&pid) {
                continue;
            }
            let category = meta.as_ref().map(|m| &m["category"]).filter(|c| truthy(c)).map(pystr).unwrap_or_else(|| pid.clone());
            let path = if truthy(&plug["path"]) { pystr(&plug["path"]) } else { String::new() };
            rows.push(row(&pid, plug, &names, &format!("From plugin ({category})"), &["app-plugin", "from-plugin"], plug["enabled"] == true, plug.get("default_enabled").is_none_or(truthy), &path));
        }
        rows.sort_by_key(|r| pystr(&r["label"]).to_lowercase());
        rows
    }

    /// Both lists' rows: the catalog's owner of each desktop tool.
    fn groups(&self, plugins_dir: &Path) -> Vec<Value> {
        let mut rows = self.agent_tool_rows(plugins_dir);
        rows.extend(self.tool_group_rows());
        rows
    }
}

/// A plugin's `contributes["agent.tools"] or contributes["agent_tools"]`.
fn tools_meta(plug: &Value) -> Value {
    let contributes = &plug["contributes"];
    [&contributes["agent.tools"], &contributes["agent_tools"]].into_iter().find(|v| truthy(v)).cloned().unwrap_or(Value::Null)
}

#[allow(clippy::too_many_arguments)]
fn row(pid: &str, plug: &Value, names: &[String], fallback: &str, tags: &[&str], enabled: bool, default_enabled: bool, path: &str) -> Value {
    let mut description = if truthy(&plug["description"]) { pystr(&plug["description"]).trim().to_string() } else { String::new() };
    if description.is_empty() {
        description = if names.is_empty() { fallback.to_string() } else { format!("{fallback} — {} tools", names.len()) };
    }
    json!({
        "id": pid, "label": if truthy(&plug["label"]) { pystr(&plug["label"]) } else { pid.to_string() }, "description": description,
        "version": plug["version"], "kind": "uefn_plugin", "transport": "builtin", "tags": tags, "enabled": enabled,
        "default_enabled": default_enabled, "requirements_note": "", "setup_steps": [], "tool_prefix": "", "tool_names": names,
        "intents": [], "path": path,
    })
}

fn plugins_dir(api: &Api) -> std::path::PathBuf {
    api.repos.data_dir().join("uefn_plugins")
}

// ---- the server list and the switches -------------------------------------------------

/// `list_mcp_servers`: the built-in group, the nested servers and, once the plugin host has
/// loaded, the desktop plugins' tool groups. Never waits on the plugin host's load.
pub async fn list_mcp_servers(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    let rows = servers::list(store(&api).await?).await?;
    let mut plugins = builtin_group_rows(&disabled_groups(&api).await);
    plugins.extend(rows.iter().cloned());
    let desktop = Desktop::read(&api).await;
    if desktop.ready {
        plugins.extend(desktop.tool_group_rows());
        return Ok(json!({"ok": true, "plugins": plugins, "servers": rows}));
    }
    Ok(json!({"ok": true, "plugins": plugins, "servers": rows, "plugins_loading": true}))
}

pub async fn list_mcp_plugins(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    list_mcp_servers(api, args).await
}

/// `get_chat_mcp_plugins`: the rows and this chat's override (null = it follows the
/// global switches); the override mixes built-in, nested and desktop plugin ids.
pub async fn get_chat_mcp_plugins(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let conv_id = text(&args, "conv_id");
    let who = api.repos.who().await.map_err(|e| e.0)?;
    let conv = api.repos.chats().await.map_err(|e| e.0)?.conv_get(who, conv_id.trim().to_string(), None, false).await.map_err(|e| e.0)?;
    let Some(conv) = conv.filter(|_| !conv_id.trim().is_empty()) else { return Ok(json!({"ok": false, "error": "Conversation not found"})) };
    let desktop = Desktop::read(&api).await;
    let uefn_rows = if desktop.ready { desktop.agent_tool_rows(&plugins_dir(&api)) } else { Vec::new() };
    let store = store(&api).await?;
    let disabled = disabled_groups(&api).await;
    let list = |key: &str| conv.get(key).filter(|v| !v.is_null()).map(|v| v.as_array().into_iter().flatten().map(pystr).collect::<Vec<String>>());
    let (builtin, nested, uefn) = (list("builtin_toolsets"), list("mcp_plugins"), list("uefn_plugins"));
    let overridden = if builtin.is_some() || nested.is_some() || uefn.is_some() {
        let mut ids = builtin.unwrap_or_else(|| enabled_builtin_group_ids(&disabled).into_iter().map(String::from).collect());
        ids.extend(match nested {
            Some(ids) => ids,
            None => servers::enabled_ids(&servers::load(store).await?),
        });
        ids.extend(uefn.unwrap_or_else(|| uefn_rows.iter().map(|r| pystr(&r["id"])).filter(|id| !id.is_empty()).collect()));
        json!(ids)
    } else {
        Value::Null
    };
    let mut plugins = builtin_group_rows(&disabled);
    plugins.extend(servers::list(store).await?);
    plugins.extend(uefn_rows);
    Ok(json!({"ok": true, "override": overridden, "plugins": plugins, "plugins_loading": !desktop.ready}))
}

/// `set_mcp_server_enabled`: the built-in group (the setting), a desktop plugin (the
/// plugin host's Store switch) or a nested server (the servers store).
/// ponytail: Python also re-publishes the agent catalog to the account site in the
/// background; that publish has no Rust side yet.
pub async fn set_mcp_server_enabled(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let server_id = text(&args, "server_id");
    let enabled = flag(&args, "enabled");
    let pid = server_id.trim().to_lowercase();
    if is_builtin_group(&pid) {
        let (kept, answer) = set_builtin_group_enabled(&disabled_groups(&api).await, &pid, enabled)?;
        save_setting(&api, "disabled_builtin_toolsets", json!(kept)).await?;
        return Ok(answer);
    }
    if Desktop::read(&api).await.has_agent_tools(&pid) {
        let asked = Fields::from_iter([("plugin_id".into(), json!(pid)), ("enabled".into(), json!(enabled)), ("trust_local".into(), json!(false))]);
        return forward(api, "set_uefn_plugin_enabled", Route::Plugin, asked).await;
    }
    let answer = servers::set_enabled(store(&api).await?, &server_id, enabled).await?;
    if answer["ok"] == true {
        // The legacy settings field, for older readers.
        save_setting(&api, "enabled_mcp_plugins", answer["enabled_mcp_plugins"].clone()).await?;
    }
    Ok(answer)
}

pub async fn set_mcp_plugin_enabled(api: Arc<Api>, mut args: Fields) -> Result<Value, String> {
    let pid = args.remove("plugin_id").unwrap_or_default();
    args.insert("server_id".into(), pid);
    set_mcp_server_enabled(api, args).await
}

pub async fn create_mcp_server(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let server_id = text(&args, "server_id");
    let transport = args.get("transport").filter(|v| !v.is_null()).map(pystr).unwrap_or_else(|| "stdio".into());
    servers::create(
        store(&api).await?, &server_id, &text(&args, "label"), &text(&args, "description"), &text(&args, "command"),
        &null_or(&args, "args", json!([])), &null_or(&args, "env", json!({})), &text(&args, "tool_prefix"),
        &null_or(&args, "intents", json!([])), &transport, &text(&args, "url"), &null_or(&args, "headers", json!({})),
    )
    .await?;
    let sid = server_id.trim().to_lowercase();
    let path = servers::config_path().to_string_lossy().into_owned();
    Ok(json!({"ok": true, "path": path, "plugin_id": sid, "server_id": sid, "mcp_config": path}))
}

pub async fn create_mcp_plugin(api: Arc<Api>, mut args: Fields) -> Result<Value, String> {
    let pid = args.remove("plugin_id").unwrap_or_default();
    args.insert("server_id".into(), pid);
    create_mcp_server(api, args).await
}

pub async fn delete_mcp_server(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let ok = servers::delete(store(&api).await?, &text(&args, "server_id")).await?;
    Ok(json!({"ok": ok}))
}

/// The raw `mcp.json` editor: the servers (seeded first) as `json.dumps(indent=2)`.
pub async fn get_mcp_config(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    let store = store(&api).await?;
    servers::load(store).await?;
    // Python prints the rows as read back from ducky.db, in its order.
    let rows = crate::store::misc::mcp_servers_get(store).await.map_err(|e| e.0)?;
    let doc = Map::from_iter([("mcpServers".to_string(), Value::Object(rows))]);
    let path = servers::config_path().to_string_lossy().into_owned();
    Ok(json!({"ok": true, "path": path, "text": crate::plugins::store::manifest_text(&doc)}))
}

/// `set_mcp_config_text`: the editor's text checked and saved; a refusal is `{ok: false}`.
/// ponytail: a JSON syntax error says serde's words after "Invalid JSON: ", not Python's.
pub async fn set_mcp_config(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let data: Value = match serde_json::from_str(&text(&args, "text")) {
        Ok(data) => data,
        Err(err) => return Ok(json!({"ok": false, "error": format!("Invalid JSON: {err}")})),
    };
    let rows = match servers::validate_config(&data, false) {
        Ok(rows) => rows,
        Err(error) => return Ok(json!({"ok": false, "error": error})),
    };
    if let Err(error) = servers::save(store(&api).await?, &rows).await {
        return Ok(json!({"ok": false, "error": error}));
    }
    // The next call opens each server with its new block.
    for sid in rows.keys() {
        crate::mcp::stdio::pool().forget(sid);
    }
    Ok(json!({"ok": true, "path": servers::config_path().to_string_lossy()}))
}

pub async fn delete_mcp_plugin(api: Arc<Api>, mut args: Fields) -> Result<Value, String> {
    let pid = args.remove("plugin_id").unwrap_or_default();
    args.insert("server_id".into(), pid);
    delete_mcp_server(api, args).await
}

// ---- the connection editor and Test ---------------------------------------------------

pub async fn get_mcp_server_connection(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    Ok(servers::view(store(&api).await?, &text(&args, "server_id")).await.unwrap_or_else(|error| json!({"ok": false, "error": error})))
}

/// Saves the editor's connection (typed values become saved keys); the next Test opens
/// the new connection (`update_manifest` drops the old one).
pub async fn save_mcp_server_connection(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let strings: Vec<String> = args.get("args").and_then(Value::as_array).into_iter().flatten().map(pystr).collect();
    let values = args.get("values").and_then(Value::as_array).cloned().unwrap_or_default();
    let store = store(&api).await?;
    let sid = text(&args, "server_id");
    let out = servers::update_connection(store, &sid, &text(&args, "transport"), &text(&args, "url"), &text(&args, "command"), &strings, &values).await;
    let out = out.unwrap_or_else(|error| json!({"ok": false, "error": error}));
    if out["ok"] == true {
        crate::mcp::stdio::pool().forget(&sid.trim().to_lowercase());
    }
    Ok(out)
}

fn counted(count: usize) -> Value {
    json!({"ok": true, "tool_count": count, "stages": [{"stage": "list_tools", "ok": true, "tool_count": count}]})
}

/// `test_mcp_server`: the app's own groups count their tools; a nested server lists live,
/// then runs its `health_probe_tool`.
pub async fn test_mcp_server(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let server_id = text(&args, "server_id").trim().to_string();
    let pid = server_id.to_lowercase();
    if is_builtin_group(&pid) {
        let tools: Vec<Value> = crate::tools::CONTRACT.keys().map(|name| json!({"name": name})).collect();
        return Ok(counted(count_builtin_group_tools(&pid, &tools)));
    }
    let desktop = Desktop::read(&api).await;
    if desktop.has_agent_tools(&pid) {
        return Ok(counted(desktop.tool_count(&pid)));
    }
    let Some((manifest, block)) = servers::connection(store(&api).await?, &server_id).await? else {
        return Ok(json!({"ok": false, "error": format!("Plugin not found: {server_id}")}));
    };
    let sid = pystr(&manifest["id"]);
    let sid = if sid.is_empty() { pid } else { sid };
    if block["type"] == "stdio" {
        return Ok(crate::mcp::stdio::pool().test_server(&sid, &manifest, &block).await);
    }
    let url = pystr(&block["url"]);
    let tools = match crate::mcp::nested::pool().list_tools(&sid, &url).await {
        Ok(tools) => tools,
        Err(error) => return Ok(json!({"ok": false, "error": error, "hint": crate::mcp::stdio::hint_for_connect_error(&error, &pystr(&block["type"])), "stages": []})),
    };
    let mut stages = vec![json!({"stage": "list_tools", "ok": true, "tool_count": tools.len()})];
    if let Some(probe) = manifest["health_probe_tool"].as_str().map(str::trim).filter(|p| !p.is_empty()) {
        let name = registry::namespace_tool_name(&manifest, probe);
        if let Err(error) = crate::mcp::nested::pool().call_tool(&sid, &url, probe, &json!({}), false, None).await {
            stages.push(json!({"stage": "health_probe", "ok": false, "error": error}));
            return Ok(json!({"ok": false, "error": error, "hint": "MCP server started but health probe failed — check external app (e.g. Blender addon).", "stages": stages, "tool_count": tools.len()}));
        }
        stages.push(json!({"stage": "health_probe", "ok": true, "tool": name}));
    }
    let names: Vec<String> = tools.iter().take(40).map(|t| registry::namespace_tool_name(&manifest, &pystr(&t["name"]))).collect();
    Ok(json!({"ok": true, "tool_count": tools.len(), "stages": stages, "tools": names}))
}

pub async fn test_mcp_plugin(api: Arc<Api>, mut args: Fields) -> Result<Value, String> {
    let pid = args.remove("plugin_id").unwrap_or_default();
    args.insert("server_id".into(), pid);
    test_mcp_server(api, args).await
}

pub async fn get_mcp_diagnostics(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let mode = args.get("mode").filter(|v| !v.is_null()).map(pystr).unwrap_or_else(|| "agent".into());
    // Python's rows read (`list_mcp_servers`) seeds the catalog servers and saves them.
    servers::load(store(&api).await?).await?;
    Ok(crate::mcp::dispatch::diagnostics(&text(&args, "server_id"), &mode).await)
}

// ---- the tool catalogs ----------------------------------------------------------------

/// The enabled nested servers' plan and destructive tools (`nested_mcp_plan_tool_names`,
/// `plugin_destructive_tool_names`) and the desktop plugins' owner rows.
async fn catalog_plugins(api: &Arc<Api>, desktop: &Desktop) -> catalog::Plugins {
    let mut plugins = catalog::Plugins { groups: desktop.groups(&plugins_dir(api)), ..Default::default() };
    let Ok(store) = store(api).await else { return plugins };
    let Ok(stored) = servers::load(store).await else { return plugins };
    // `ensure_plugin_prefix_cache`: which `prefix__tool` names are nested servers' tools.
    if let Ok(all) = servers::manifests(store).await {
        registry::rebuild(&all);
    }
    for sid in servers::enabled_ids(&stored) {
        if let Ok(Some(manifest)) = servers::manifest(store, &sid).await {
            plugins.plan.extend(registry::plan_tools(&manifest));
            plugins.destructive.extend(registry::destructive_tools(&manifest));
        }
    }
    plugins
}

fn catalog_of(tools: &[Value], plugins: &catalog::Plugins) -> Value {
    let page = search_tool_catalog(tools, "", 0, None);
    let by_name: Fields = tools.iter().map(|t| (pystr(&t["name"]), t.clone())).collect();
    catalog::catalog_from_tools(&page, &by_name, plugins)
}

/// `build_mcp_catalog`: every tool `tools/list` gives, grouped by category.
/// ponytail: stdio nested servers are listed by the Python sidecar, not here.
pub async fn get_mcp_tools_catalog(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    let desktop = Desktop::read(&api).await;
    let plugins = catalog_plugins(&api, &desktop).await;
    Ok(catalog_of(&crate::mcp::dispatch::tool_rows().await, &plugins))
}

/// The app's own tools and the desktop plugins' (`_ensure_mcp().list_tools()`).
async fn app_tools() -> Vec<Value> {
    let mut tools: Vec<Value> = crate::tools::CONTRACT.iter().map(|(name, tool)| json!({"name": name, "description": tool["description"], "inputSchema": tool["input"]})).collect();
    if let Some(pool) = crate::plugins::pool() {
        tools.extend(pool.list_tools().await);
    }
    tools
}

/// `build_server_catalog`: one server's tools for its Settings page. A nested server
/// connects only itself; the app's groups list the app's tools.
pub async fn get_mcp_server_tools(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let sid = text(&args, "server_id").trim().to_string();
    let desktop = Desktop::read(&api).await;
    let plugins = catalog_plugins(&api, &desktop).await;
    let low = sid.to_lowercase();
    if is_builtin_group(&low) || desktop.has_agent_tools(&low) {
        let on: Vec<String> = enabled_builtin_group_ids(&disabled_groups(&api).await).into_iter().map(String::from).collect();
        return Ok(with_ok(catalog_of(&filter_builtin_tools(&app_tools().await, &on), &plugins)));
    }
    let listed = async {
        let (manifest, block) = servers::connection(store(&api).await?, &sid).await?.ok_or_else(|| format!("Plugin not found: {sid}"))?;
        let server = pystr(&manifest["id"]);
        let tools = if block["type"] == "stdio" {
            crate::mcp::stdio::pool().list_tools(&server, &manifest, &block).await?
        } else {
            crate::mcp::nested::pool().list_tools(&server, &pystr(&block["url"])).await?
        };
        Ok::<_, String>(tools.into_iter().map(|mut t| {
            t["name"] = json!(registry::namespace_tool_name(&manifest, &pystr(&t["name"])));
            t
        }).collect::<Vec<_>>())
    };
    match listed.await {
        Ok(tools) => Ok(with_ok(catalog_of(&tools, &plugins))),
        Err(error) => Ok(json!({"ok": false, "error": format!("Could not list this server's tools: {error}"), "total": 0, "categories": [], "tools": []})),
    }
}

fn with_ok(mut catalog: Value) -> Value {
    if let Value::Object(map) = &mut catalog {
        map.insert("ok".into(), json!(true));
    }
    catalog
}

/// `build_workflow_tool_catalog`: the host tools a Call tool node can run; never connects a
/// nested server, never waits on the plugin host's load.
/// ponytail: Python drops async tools (its runner refuses them); every Rust tool is callable.
pub async fn get_workflow_tools_catalog(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    let mut tools = app_tools().await;
    tools.sort_by_key(|t| pystr(&t["name"]));
    let desktop = Desktop::read(&api).await;
    let mut owner: HashMap<String, String> = HashMap::new();
    if desktop.ready {
        for row in desktop.groups(&plugins_dir(&api)) {
            let label = if truthy(&row["label"]) { pystr(&row["label"]) } else { pystr(&row["id"]) }.trim().to_string();
            for name in row["tool_names"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::trim).filter(|n| !n.is_empty() && !label.is_empty()) {
                owner.insert(name.to_string(), label.clone());
            }
        }
    }
    let mut categories: Vec<(String, Value)> = Vec::new();
    let mut rows = Vec::new();
    for tool in &tools {
        let name = pystr(&tool["name"]);
        let (cat_id, cat_label) = match owner.get(&name) {
            Some(label) => (format!("uefn_plugin_{}", label.to_lowercase().replace(' ', "_")), format!("Desktop plugin: {label}")),
            None => tool_category(&name).map(|(id, label)| (id.to_string(), label.to_string())).unwrap_or(("other".into(), "Other MCP tools".into())),
        };
        let schema = tool.get("inputSchema").filter(|s| truthy(s)).cloned().unwrap_or(json!({"type": "object", "properties": {}}));
        let parameters: Vec<Value> = catalog::schema_parameters(&schema).into_iter().filter(|p| p["name"] != "pretty").collect();
        let excluded = EXCLUDED_TOOLS.contains(&name.as_str());
        let mut row = tool_catalog_row(tool);
        let description = if truthy(&tool["description"]) { pystr(&tool["description"]) } else { name.clone() };
        let fields = json!({
            "name": name, "description": description.trim(), "category_id": cat_id, "category_label": cat_label,
            "in_agent": CORE_TOOLS.contains(&name.as_str()) && !excluded, "in_plan": false, "agent_excluded": excluded,
            "destructive": DESTRUCTIVE_TOOLS.contains(&name.as_str()), "host_only": catalog::is_host_only_tool(&name),
            "is_plugin": false, "parameters": parameters,
        });
        if let (Value::Object(row), Value::Object(fields)) = (&mut row, fields) {
            row.extend(fields);
        }
        match categories.iter_mut().find(|(id, _)| *id == cat_id) {
            Some((_, bucket)) => bucket["tools"].as_array_mut().expect("a bucket's tools").push(row.clone()),
            None => categories.push((cat_id.clone(), json!({"id": cat_id, "label": cat_label, "tools": [row.clone()]}))),
        }
        rows.push(row);
    }
    let order: Vec<&str> = CATEGORIES.iter().map(|(id, ..)| *id).chain(["other"]).collect();
    let mut ordered: Vec<Value> = order.iter().filter_map(|id| categories.iter().find(|(c, _)| c == id).map(|(_, b)| b.clone())).collect();
    let mut rest: Vec<Value> = categories.iter().filter(|(c, _)| !order.contains(&c.as_str())).map(|(_, b)| b.clone()).collect();
    rest.sort_by_key(|b| pystr(&b["label"]));
    ordered.extend(rest);
    Ok(json!({
        "revision": catalog_revision(&tools), "total": rows.len(), "agent_tools": rows.iter().filter(|r| r["in_agent"] == true).count(),
        "plan_tools": 0, "categories": ordered, "tools": rows, "host_only_catalog": true,
    }))
}

// ---- a desktop plugin's keys and models -----------------------------------------------

/// Which of a plugin's secret keys are set (never their values).
/// ponytail: a key is set when its Default slot has one; Python also counts other key accounts.
pub async fn get_uefn_plugin_secret_status(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let pid = match crate::plugins::store::normalize_plugin_id(&text(&args, "plugin_id")) {
        Ok(pid) => pid,
        Err(error) => return Ok(json!({"ok": false, "error": error, "status": {}})),
    };
    let desktop = Desktop::read(&api).await;
    let Some(plug) = desktop.plugin(&pid) else { return Ok(json!({"ok": false, "error": format!("UEFN plugin not found: {pid}"), "status": {}})) };
    let allowed: BTreeSet<String> = plug["secret_keys"].as_array().into_iter().flatten().map(|k| pystr(k).trim().to_string()).filter(|k| !k.is_empty()).collect();
    let asked: Vec<String> = args.get("keys").and_then(Value::as_array).into_iter().flatten().map(|k| pystr(k).trim().to_string()).filter(|k| !k.is_empty()).collect();
    let want = if asked.is_empty() { allowed.iter().cloned().collect() } else { asked };
    let store = store(&api).await?;
    let mut status = Fields::new();
    for key in want {
        let set = allowed.contains(&key) && crate::agent::providers::secrets::get_key(store, &key).await.ok().flatten().is_some_and(|v| !v.is_empty());
        status.insert(key, json!(set));
    }
    Ok(json!({"ok": true, "plugin_id": pid, "status": status}))
}

/// The models whose chats may use this plugin's sensitive tools.
pub async fn get_uefn_plugin_allowed_models(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let pid = match crate::plugins::store::normalize_plugin_id(&text(&args, "plugin_id")) {
        Ok(pid) => pid,
        Err(error) => return Ok(json!({"ok": false, "error": error, "models": []})),
    };
    let desktop = Desktop::read(&api).await;
    let sensitive = desktop.agent_tools.get(&pid).is_some_and(|m| m.is_object() && truthy(&m["sensitive"]));
    let models = crate::plugins::model_gate::allowed_models(api.repos.data_dir(), &pid);
    Ok(json!({"ok": true, "plugin_id": pid, "sensitive": sensitive, "models": models}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn desktop() -> Desktop {
        let installed = vec![
            json!({"id": "kit", "label": "Kit", "description": "", "version": "1.0.0", "enabled": true, "contributes": {"agent.tools": {"category": "media", "tools": [" b ", "a"]}}, "path": "P/kit"}),
            json!({"id": "off", "label": "", "description": " Off one ", "version": "2", "enabled": false, "default_enabled": false, "contributes": {"agent_tools": true}, "path": "P/off"}),
            json!({"id": "plain", "label": "Plain", "enabled": true, "contributes": {}, "path": "P/plain"}),
        ];
        let agent_tools = json!({"kit": {"category": "media", "tools": ["a"], "sensitive": true}, "gone": {"tools": ["x"]}}).as_object().cloned().unwrap();
        let registered = BTreeMap::from([("kit".to_string(), BTreeSet::from(["c".to_string()]))]);
        Desktop { ready: true, agent_tools, installed, registered }
    }

    #[test]
    fn the_desktop_rows_match_the_plugin_hosts() {
        let d = desktop();
        let rows = d.agent_tool_rows(Path::new("D"));
        assert_eq!(rows.len(), 1, "only an enabled installed plugin: {rows:?}");
        assert_eq!(rows[0]["tool_names"], json!(["a", "c"]));
        assert_eq!(rows[0]["description"], "App plugin tools (media) — 2 tools");
        assert_eq!(rows[0]["tags"], json!(["app-plugin"]));
        let groups = d.tool_group_rows();
        let ids: Vec<_> = groups.iter().map(|r| pystr(&r["id"])).collect();
        assert_eq!(ids, ["kit", "off"], "sorted by label, a plugin with no tools left out");
        assert_eq!(groups[1]["description"], "Off one");
        assert_eq!((&groups[1]["enabled"], &groups[1]["default_enabled"], &groups[1]["tool_names"]), (&json!(false), &json!(false), &json!([])));
        assert_eq!(groups[0]["path"], "P/kit");
    }

    #[test]
    fn agent_tool_plugins_and_their_counts() {
        let d = desktop();
        assert!(d.has_agent_tools("kit") && d.has_agent_tools("off") && d.has_agent_tools("gone"));
        assert!(!d.has_agent_tools("plain") && !d.has_agent_tools("nope"));
        assert_eq!((d.tool_count("kit"), d.tool_count("gone"), d.tool_count("nope")), (2, 1, 0));
    }
}
