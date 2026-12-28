//! The MCP tool catalog (`frontend/ui_web/mcp_catalog.py`): the Settings tab's rows grouped
//! by category, the permissions editor's slim list, and the shared diagnostics report
//! `ducky_get_tools(diagnostics=true)` returns. Nothing here connects or calls a tool: the
//! report reads observations its caller hands in.
//!
//! `build_workflow_tool_catalog` and `build_server_catalog` stay with their Python callers:
//! they read the Python tool server's own tool manager.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::agent::turn::categories::{tool_category, CATEGORIES};
use crate::agent::turn::toolsets::{is_plan_safe_tool, mode_tool_block_reason, Catalog, CORE_TOOLS, DESTRUCTIVE_TOOLS, EXCLUDED_TOOLS};
use crate::store::pyjson::{pystr, truthy};

static IDENTITY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]{1,128}$").expect("an identity pattern"));

/// `tools.HOST_ONLY_TOOLS`: tools that never talk to the UEFN editor listener.
const HOST_ONLY_TOOLS: &[&str] = &[
    "workspace_list_dir", "workspace_read_file", "workspace_write_file", "workspace_read_files", "workspace_file_outline", "view_image",
    "workspace_tree", "workspace_search", "workspace_find", "workspace_git", "workspace_edit_file", "workspace_multi_edit",
    "workspace_replace_lines", "workspace_move_file", "workspace_delete_file", "workspace_list_verse_errors", "workspace_open_verse_file",
    "workspace_compile_verse", "workspace_push_verse_changes", "code_list_errors", "code_detect_project", "code_open_file",
    "project_memory_list", "project_memory_get", "project_memory_save", "project_memory_append", "project_memory_delete",
    "ducky_memory_overview", "uefn_skill", "uefn_editor_python_hints", "skill_read_subskill", "skill_search", "list_verse_digests",
    "list_verse_types", "list_verse_devices", "list_verse_modules", "search_verse_digest", "get_verse_api", "ducky_get_status",
    "ducky_get_local_project", "ducky_list_projects", "ducky_set_project", "ducky_launch_uefn", "ducky_get_errors", "ducky_list_chats",
    "ducky_list_archive", "ducky_read_chat", "ducky_create_chat", "ducky_create_folder", "ducky_group_create", "ducky_group_invite",
    "ducky_set_muted", "ducky_group_stop", "ducky_group_members", "ducky_group_set_leader", "ducky_group_add_member", "ducky_rename_chat",
    "ducky_move_chat", "ducky_send_chat_message", "ducky_list_duckies", "ducky_spawn_chat", "ducky_recycle_member", "ducky_recycle_subagent",
    "ducky_fresh_session", "ducky_compact_session", "ducky_agent_list", "ducky_agent_send", "ducky_agent_inbox", "ducky_agent_transcript", "ducky_agent_stop",
    "ducky_append_chat_message", "ducky_get_chat_context", "ducky_reset_chat_context", "ducky_restore_chat_context", "ducky_terminal_open",
    "ducky_terminal_run", "ducky_terminal_read_output", "ducky_terminal_list", "ducky_terminal_close", "ducky_read_tool_spill", "web_search",
    "web_fetch", "web_video", "web_github", "sandbox_open", "sandbox_fetch", "sandbox_clone", "sandbox_worktree", "sandbox_setup",
    "sandbox_run", "sandbox_output", "sandbox_launch", "sandbox_look", "sandbox_http", "sandbox_mcp", "sandbox_stop", "sandbox_clear",
    "ducky_health", "ducky_self_care", "ducky_generate_image",
];

/// `is_host_only_tool`: the tool does not use the UEFN editor listener.
pub fn is_host_only_tool(name: &str) -> bool {
    HOST_ONLY_TOOLS.contains(&name) || ["ducky_", "workspace_", "project_memory_", "blender_"].iter().any(|p| name.starts_with(p))
}

/// `_schema_parameters`: a tool's arguments, the required ones first, then by name.
pub fn schema_parameters(schema: &Value) -> Vec<Value> {
    let Some(props) = schema.get("properties").and_then(Value::as_object) else { return Vec::new() };
    let required: BTreeSet<&str> = schema["required"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let mut params: Vec<Value> = props
        .iter()
        .filter(|(_, spec)| spec.is_object())
        .map(|(key, spec)| {
            let given = |k: &str| spec.get(k).filter(|v| truthy(v)).map(pystr);
            json!({
                "name": key,
                "type": given("type").unwrap_or_else(|| "any".into()),
                "description": given("description").unwrap_or_default().trim(),
                "required": required.contains(key.as_str()),
                "default": spec.get("default").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    params.sort_by(|a, b| (a["required"] != true, a["name"].as_str()).cmp(&(b["required"] != true, b["name"].as_str())));
    params
}

/// `_diagnostic_identity`: a canonical id as is; anything else (a URL, a path) as its hash.
pub fn diagnostic_identity(value: &str) -> String {
    if IDENTITY.is_match(value) {
        return value.to_string();
    }
    let hex: String = Sha256::digest(value.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
    format!("redacted-{}", &hex[..12])
}

/// `_diagnostic_observations`: what the process has cached; nothing is probed for it.
#[derive(Default)]
pub struct Observed {
    pub servers: Vec<Value>,
    /// Server id → its last tool list (rows with `name`).
    pub inventories: HashMap<String, Vec<Value>>,
    pub failures: BTreeSet<String>,
    pub http_failures: BTreeSet<String>,
    pub connected: BTreeSet<String>,
    pub complete: bool,
}

fn guidance(status: &str) -> &'static str {
    match status {
        "missing" => "Check the server ID and configured MCP servers before adding anything.",
        "disabled" => "Enable this server in MCP settings only if you intend to use it.",
        "offline" => "Review connection settings, then retry once after the server recovers. Cached tools are not proof of readiness.",
        "connected" => "An initialized local session owner is active. This is not a live health test or proof of model exposure.",
        _ => "No runtime readiness evidence here. Use the existing connection test when appropriate; do not retry in a loop.",
    }
}

/// `build_mcp_diagnostics` over given observations (None = they could not be read). `mode`
/// is already valid.
pub fn diagnostics_report(observed: Option<Observed>, server_id: &str, mode: &str) -> Value {
    let observation_error = observed.is_none();
    let observed = observed.unwrap_or_default();
    let sid = server_id.trim();
    let mut servers: Vec<Value> = observed.servers.iter().filter(|r| sid.is_empty() || r["id"] == sid).cloned().collect();
    if !sid.is_empty() && servers.is_empty() {
        servers.push(json!({"id": sid, "enabled": null, "absent": true}));
    }
    let mut rows = Vec::new();
    for server in &servers {
        let identity = pystr(&server["id"]);
        let disabled = server["enabled"] == false;
        let (failed, http_failed, connected) = (observed.failures.contains(&identity), observed.http_failures.contains(&identity), observed.connected.contains(&identity));
        let status = if server["absent"] == true && observed.complete {
            "missing"
        } else if disabled {
            "disabled"
        } else if failed || http_failed {
            "offline"
        } else if connected {
            "connected"
        } else {
            "unknown"
        };
        let tools = observed.inventories.get(&identity);
        let by_name: BTreeMap<String, Value> = tools.into_iter().flatten().map(|t| (pystr(&t["name"]), t.clone())).collect();
        let catalog: Catalog = by_name.clone().into_iter().collect();
        let (mut blocked, mut excluded, mut tool_rows) = (0, 0, Vec::new());
        for name in by_name.keys() {
            let reason = mode_tool_block_reason(mode, name, &json!({}), &catalog, true);
            let filtered = EXCLUDED_TOOLS.contains(&name.as_str()) || disabled;
            blocked += usize::from(!reason.is_empty());
            excluded += usize::from(filtered);
            let status = if filtered { "unexposed" } else if reason.is_empty() { "unknown" } else { "policy-blocked" };
            tool_rows.push(json!({"name": diagnostic_identity(name), "status": status, "mode_reason": reason}));
        }
        let seen = |n: usize| if tools.is_some() { json!(n) } else { Value::Null };
        let recent = if http_failed {
            "http_connection_failed"
        } else if failed {
            "inventory_refresh_failed"
        } else {
            "unobserved"
        };
        let truncated = tool_rows.len() > 50;
        tool_rows.truncate(50);
        rows.push(json!({
            "server_id": diagnostic_identity(&identity), "enabled": server.get("enabled").cloned().unwrap_or(Value::Null), "status": status,
            "stages": {"started": null, "connected": if connected { json!(true) } else { Value::Null }, "model_exposed": null},
            "counts": {"catalog": seen(by_name.len()), "policy_blocked": seen(blocked), "unexposed_by_filter": seen(excluded)},
            "recent_error": recent, "guidance": guidance(status), "tools": tool_rows, "tools_truncated": truncated,
        }));
    }
    let catalog_tools = (!rows.is_empty() && rows.iter().all(|r| !r["counts"]["catalog"].is_null())).then(|| rows.iter().filter_map(|r| r["counts"]["catalog"].as_u64()).sum::<u64>());
    let connected_servers = (!rows.is_empty() && rows.iter().all(|r| r["stages"]["connected"] == true)).then_some(rows.len());
    json!({
        "correlation_id": crate::api::uuid4().replace('-', ""), "mode": mode, "servers": rows,
        "stage_counts": {"catalog_tools": catalog_tools, "started_servers": null, "connected_servers": connected_servers, "model_exposed_tools": null},
        "observation_error": if observation_error { json!("observation_unavailable") } else { Value::Null },
        "scope": "Process-local cached observations; no connections were attempted. Error age is unobserved.",
        "stage_note": "Unobserved stages stay unknown. Connected means an initialized local session owner is active, not a live health test. Catalog presence and policy eligibility do not prove runtime exposure. Unexposed means excluded by the local configuration/filter only.",
        "policy_guidance": "Use verified read tools in Ask/Plan. Request Agent mode for approved mutations; do not bypass a mode block.",
    })
}

/// What the catalog knows of the plugins: their plan and destructive tools, and each desktop
/// plugin's label with its tool names (`uefn_agent_tool_rows` + `uefn_plugin_tool_group_rows`).
#[derive(Default)]
pub struct Plugins {
    pub plan: BTreeSet<String>,
    pub destructive: BTreeSet<String>,
    pub groups: Vec<Value>,
}

/// `str(x or "")`: a Python-truthy value as text, else empty.
fn or_empty(value: &Value) -> String {
    if truthy(value) {
        pystr(value)
    } else {
        String::new()
    }
}

/// `_catalog_from_tools`' owner label: the label, else the id.
fn group_label(row: &Value) -> String {
    let id = or_empty(&row["id"]).trim().to_string();
    let label = if truthy(&row["label"]) { pystr(&row["label"]).trim().to_string() } else { id.clone() };
    if label.is_empty() {
        id
    } else {
        label
    }
}

fn desktop_category(label: &str) -> (String, String) {
    (format!("uefn_plugin_{}", label.to_lowercase().replace(' ', "_")), format!("Desktop plugin: {label}"))
}

/// `_catalog_from_tools` over one page: `page` = `search_tool_catalog`'s answer (its
/// `matches` are the discovery rows, in order), `tools` = the tools by name.
pub fn catalog_from_tools(page: &Value, tools: &Map<String, Value>, plugins: &Plugins) -> Value {
    let mut owner: HashMap<String, String> = HashMap::new();
    for row in &plugins.groups {
        let label = group_label(row);
        for name in row["tool_names"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::trim).filter(|n| !n.is_empty()) {
            owner.insert(name.to_string(), label.clone());
        }
    }
    let mut categories: Vec<(String, Value)> = Vec::new();
    let mut rows = Vec::new();
    for meta in page["matches"].as_array().into_iter().flatten() {
        let name = pystr(&meta["name"]);
        let Some(tool) = tools.get(&name) else { continue };
        let plugin = crate::mcp::registry::is_plugin_tool(&name);
        let (cat_id, cat_label) = if plugin {
            let prefix = name.split("__").next().unwrap_or_default();
            (format!("plugin_{prefix}"), format!("MCP plugin: {prefix}"))
        } else if let Some(label) = owner.get(&name) {
            desktop_category(label)
        } else {
            let (id, label) = tool_category(&name).unwrap_or(("other", "Other MCP tools"));
            (id.to_string(), label.to_string())
        };
        let schema = tool.get("inputSchema").filter(|s| truthy(s)).cloned().unwrap_or(json!({"type": "object", "properties": {}}));
        let description = tool.get("description").filter(|d| truthy(d)).map(pystr).unwrap_or_else(|| name.clone());
        let excluded = EXCLUDED_TOOLS.contains(&name.as_str());
        let mut row = meta.clone();
        let fields = json!({
            "name": name, "description": description.trim(), "category_id": cat_id, "category_label": cat_label,
            "in_agent": CORE_TOOLS.contains(&name.as_str()) && !excluded,
            "in_plan": is_plan_safe_tool(&name, &plugins.plan, &plugins.destructive),
            "agent_excluded": excluded,
            "destructive": DESTRUCTIVE_TOOLS.contains(&name.as_str()) || plugins.destructive.contains(&name),
            "host_only": is_host_only_tool(&name), "is_plugin": plugin, "parameters": schema_parameters(&schema),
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
    // Fixed categories in their order, then other, then desktop then MCP plugins by label.
    // ponytail: every category id is one of these four kinds, so Python's last "the rest" pass finds nothing.
    let take = |want: &dyn Fn(&str) -> bool| {
        let mut picked: Vec<Value> = categories.iter().filter(|(id, _)| want(id)).map(|(_, b)| b.clone()).collect();
        picked.sort_by(|a, b| a["label"].as_str().cmp(&b["label"].as_str()));
        picked
    };
    let fixed = CATEGORIES.iter().map(|(id, ..)| *id).chain(["other"]);
    let mut ordered: Vec<Value> = fixed.filter_map(|id| categories.iter().find(|(c, _)| c == id).map(|(_, b)| b.clone())).collect();
    ordered.extend(take(&|id| id.starts_with("uefn_plugin_")));
    ordered.extend(take(&|id| id.starts_with("plugin_")));
    let count = |key: &str| rows.iter().filter(|r| r[key] == true).count();
    json!({
        "total": page["total"], "count": rows.len(), "offset": page["offset"], "next_offset": page["next_offset"], "revision": page["revision"],
        "agent_tools": count("in_agent"), "plan_tools": count("in_plan"), "categories": ordered, "tools": rows,
    })
}

/// `build_caps_catalog`'s shape: `_merge_installed_plugin_tools` (every installed desktop
/// plugin's tools, its toggle on or off), then names, descriptions and the destructive flag.
pub fn caps_catalog(full: &Value, installed: &[Value]) -> Value {
    let mut categories: Vec<Value> = full["categories"].as_array().cloned().unwrap_or_default().into_iter().filter(Value::is_object).collect();
    let mut have: BTreeSet<String> = full["tools"].as_array().into_iter().flatten().filter(|t| t.is_object()).map(|t| pystr(&t["name"])).collect();
    for row in installed {
        let label = if truthy(&row["label"]) { pystr(&row["label"]) } else { or_empty(&row["id"]) }.trim().to_string();
        if label.is_empty() {
            continue;
        }
        let (cat_id, cat_label) = desktop_category(&label);
        let at = match categories.iter().position(|c| pystr(&c["id"]) == cat_id) {
            Some(at) => at,
            None => {
                categories.push(json!({"id": cat_id, "label": cat_label, "tools": []}));
                categories.len() - 1
            }
        };
        for name in row["tool_names"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            if name.trim().is_empty() || !have.insert(name.to_string()) {
                continue;
            }
            let item = json!({"name": name, "description": name, "destructive": DESTRUCTIVE_TOOLS.contains(&name)});
            let bucket = &mut categories[at];
            if !bucket["tools"].is_array() {
                bucket["tools"] = json!([]);
            }
            bucket["tools"].as_array_mut().expect("tools").push(item);
        }
    }
    let slim: Vec<Value> = categories
        .iter()
        .map(|cat| {
            let tools: Vec<Value> = cat["tools"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|t| t.is_object() && truthy(&t["name"]))
                .map(|t| json!({"name": pystr(&t["name"]), "description": or_empty(&t["description"]), "destructive": truthy(&t["destructive"])}))
                .collect();
            let id = or_empty(&cat["id"]);
            let label = if truthy(&cat["label"]) { pystr(&cat["label"]) } else { id.clone() };
            json!({"id": id, "label": label, "tools": tools})
        })
        .collect();
    json!({"categories": slim})
}

/// [`caps_catalog`]'s `full` from tools already in hand (rows with `name`, `description`,
/// `inputSchema`), grouped as the Settings tab groups them; `groups` name each desktop
/// plugin's tools.
pub fn caps_full(tools: &[Value], groups: Vec<Value>) -> Value {
    let mut by_name = Map::new();
    let mut matches = Vec::new();
    for tool in tools.iter().filter(|t| t.is_object()) {
        let name = pystr(&tool["name"]);
        if name.trim().is_empty() || by_name.contains_key(&name) {
            continue;
        }
        matches.push(json!({"name": name}));
        by_name.insert(name, tool.clone());
    }
    catalog_from_tools(&json!({"matches": matches}), &by_name, &Plugins { groups, ..Default::default() })
}

/// The site keeps one copy of each PC's tool list for its per-tool switches: it gets a new
/// one only when the list changed, and never twice within this.
pub const CAPS_GAP: std::time::Duration = std::time::Duration::from_secs(60);

/// What the account site last got: the list's fingerprint (none after a sign-in, so the
/// new account gets it) and when it was tried.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CapsGate {
    print: Option<u64>,
    at: Option<std::time::Instant>,
}

#[derive(Debug, PartialEq)]
pub enum CapsSend {
    Skip,
    /// Send it, and call [`CapsGate::tried`] with this fingerprint.
    Now(u64),
    /// It changed, but the last try was under [`CAPS_GAP`] ago.
    After(std::time::Duration),
}

impl CapsGate {
    /// Nothing sent yet (a `static`'s start).
    pub const fn new() -> CapsGate {
        CapsGate { print: None, at: None }
    }

    /// A new sign-in: its account has none of this PC's list yet.
    pub fn signed_in(&mut self) {
        self.print = None;
    }

    pub fn decide(&self, signed_in: bool, caps: &Value, now: std::time::Instant) -> CapsSend {
        if !signed_in || caps["categories"].as_array().is_none_or(Vec::is_empty) {
            return CapsSend::Skip;
        }
        let print = caps_print(caps);
        if self.print == Some(print) {
            return CapsSend::Skip;
        }
        match self.at.map(|at| (at + CAPS_GAP).saturating_duration_since(now)) {
            Some(wait) if !wait.is_zero() => CapsSend::After(wait),
            _ => CapsSend::Now(print),
        }
    }

    /// A try at `now`. A site that refused or was away keeps the old fingerprint: the next
    /// change sends again, a minute on at the earliest.
    pub fn tried(&mut self, print: u64, delivered: bool, now: std::time::Instant) {
        if delivered {
            self.print = Some(print);
        }
        self.at = Some(now);
    }
}

fn caps_print(caps: &Value) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    caps.to_string().hash(&mut hasher);
    hasher.finish()
}

// ---- sandbox agent tools: the agreed shape -------------------------------------------------
//
// The tools the sandbox steps add (S3.9, S8.25-26, S8.46-47, S8.52), agreed before they are
// built. Nothing here is listed or dispatched: `tools/list` comes from `tool_contract.json`
// and `tools::table()`. `live` = in both; the tests hold the three in step. The tab's methods
// (S7, `sandbox_set_limits`) are panel methods, not agent tools: they call the same operations.
//
// Trusted caller: the chat, its project and its mode come from the MCP run (`who`), never
// from arguments: a `conv_id` (or any [`UNSCOPED_ARGS`]) in them is ignored; no chat = `no_chat`.
// Targets: a row, service or job counts only when this chat owns it in this project; anything
// else answers `not_found`, the same as a name that doesn't exist, so foreign names never leak.
// Previews: a replacement (rebuild, S8.52's fix) needs a revision this chat's
// `sandbox_project_preview` gave, not expired, and the service and its neighbours unchanged
// since. Else `needs_preview`, `not_found` (not this chat's), `preview_expired` or
// `preview_stale`: make a new preview.
// Secrets: answers pass [`redact`] (env values, registry tokens) then [`bound`] (the tool's
// output cap). Log text is data: it is bounded and redacted, never parsed for instructions.
// Streaming and cancellation: tools with `streams` answer a `job_id` at once; progress is read
// with `sandbox_job_status(id)`, `sandbox_job_cancel(id)` stops it. A call past `timeout_s`
// answers `timeout` with its `job_id`; the same call again (same service and action) while the
// job runs gets that job back ([`resume`]) instead of starting a second one.
// S8.52 adds no tool: `sandbox_inspect_service` answers its `changes` (last healthy vs now),
// and its fix goes through `sandbox_project_preview` + `sandbox_service_action`.

/// Whether a call only reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Read,
    Mutate,
    /// A read unless one of these arguments is given (non-zero, non-empty).
    ReadUnless(&'static [&'static str]),
}

/// When a call needs a matching preview.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NeedsPreview {
    Never,
    Always,
    /// When this argument has one of these values.
    When(&'static str, &'static [&'static str]),
}

pub struct SandboxTool {
    pub name: &'static str,
    pub step: &'static str,
    /// Implemented, registered and in `tool_contract.json`.
    pub live: bool,
    pub access: Access,
    pub preview: NeedsPreview,
    /// (name, JSON type, required).
    pub args: &'static [(&'static str, &'static str, bool)],
    pub streams: bool,
    pub cancellable: bool,
    pub timeout_s: u64,
    pub max_output_chars: usize,
}

/// Every failure code these tools answer, as `{"ok": false, "code": ..., "error": ...}`.
pub const FAILURE_CODES: &[&str] = &[
    "unknown_tool", "no_chat", "untrusted_caller", "not_ready", "bad_request", "bad_argument", "mode_read_only", "not_found",
    "needs_preview", "wrong_preview", "preview_stale", "preview_expired", "over_budget", "below_use", "engine_unavailable", "timeout",
    "cancelled", "internal",
];

const RUN_ARGS: &[(&str, &str, bool)] = &[
    ("command", "string", true), ("shell", "string", false), ("background", "boolean", false),
    ("timeout_s", "number", false), ("expect_minutes", "number", false), ("image", "string", false), ("trace", "boolean", false),
];

// The S8.46/47 rows follow the committed API: `sandbox::tools::{read_tools, action_tools}`,
// their schemas in `agent_reads::schemas()` / `agent_actions::schemas()`.
pub const SANDBOX_TOOLS: &[SandboxTool] = &[
    SandboxTool { name: "sandbox_run", step: "S3.9", live: true, access: Access::Mutate, preview: NeedsPreview::Never, args: RUN_ARGS,
        streams: true, cancellable: true, timeout_s: 600, max_output_chars: 20_000 },
    // S8.25 + S8.33: `seconds` at most 30, `range` 10m / 1h / 24h, `pods` with `name` = one of this
    // chat's clusters. Measures only the calling chat's watched rows.
    SandboxTool { name: "sandbox_stats", step: "S8.25", live: true, access: Access::Read, preview: NeedsPreview::Never,
        args: &[("seconds", "integer", false), ("range", "string", false), ("pods", "boolean", false), ("name", "string", false)],
        streams: false, cancellable: false, timeout_s: 35, max_output_chars: 8_000 },
    // S8.26: reads and changes caps, so the whole tool is an action (`toolsets::BLOCK_EXACT`), its
    // reads included. Runs against the chat's own `resource_control::limits_host`.
    SandboxTool { name: "sandbox_limits", step: "S8.26", live: true, access: Access::Mutate,
        preview: NeedsPreview::Never,
        args: &[("name", "string", false), ("memory_mb", "integer", false), ("cpus", "number", false), ("force", "boolean", false)],
        streams: false, cancellable: false, timeout_s: 60, max_output_chars: 8_000 },
    SandboxTool { name: "sandbox_inventory", step: "S8.46", live: true, access: Access::Read, preview: NeedsPreview::Never,
        args: &[("kind", "string", false), ("cursor", "string", false)], streams: false, cancellable: false, timeout_s: 15, max_output_chars: 12_000 },
    SandboxTool { name: "sandbox_inspect_service", step: "S8.46", live: true, access: Access::Read, preview: NeedsPreview::Never,
        args: &[("name", "string", true)], streams: false, cancellable: false, timeout_s: 15, max_output_chars: 12_000 },
    SandboxTool { name: "sandbox_job_status", step: "S8.46", live: true, access: Access::Read, preview: NeedsPreview::Never,
        args: &[("id", "string", true)], streams: false, cancellable: false, timeout_s: 15, max_output_chars: 12_000 },
    SandboxTool { name: "sandbox_events", step: "S8.46", live: true, access: Access::Read, preview: NeedsPreview::Never,
        args: &[("name", "string", false), ("since", "integer", false)], streams: false, cancellable: false, timeout_s: 15, max_output_chars: 12_000 },
    // Kept out of Ask and Plan with the actions (`agent_actions::ACTION_TOOLS`): it checks files or an image.
    SandboxTool { name: "sandbox_project_preview", step: "S8.47", live: true, access: Access::Mutate, preview: NeedsPreview::Never,
        args: &[("service", "string", true), ("image", "string", false), ("files", "array", false)],
        streams: false, cancellable: false, timeout_s: 60, max_output_chars: 12_000 },
    SandboxTool { name: "sandbox_container_create", step: "S8.47", live: true, access: Access::Mutate, preview: NeedsPreview::Always,
        args: &[("revision", "string", true)], streams: true, cancellable: true, timeout_s: 300, max_output_chars: 8_000 },
    SandboxTool { name: "sandbox_service_action", step: "S8.47", live: true, access: Access::Mutate,
        preview: NeedsPreview::When("action", &["rebuild"]),
        args: &[("name", "string", true), ("action", "string", true), ("revision", "string", false), ("to", "string", false), ("signal", "string", false)],
        streams: true, cancellable: true, timeout_s: 300, max_output_chars: 8_000 },
    SandboxTool { name: "sandbox_job_cancel", step: "S8.47", live: true, access: Access::Mutate, preview: NeedsPreview::Never,
        args: &[("id", "integer", true)], streams: false, cancellable: false, timeout_s: 15, max_output_chars: 2_000 },
    // Stacks (`vm::stacks::schemas()`): stack_up with no revision checks the file and answers one.
    // Only stack_logs is a read (`toolsets` lets Ask and Plan call it).
    SandboxTool { name: "sandbox_stack_up", step: "S7.6", live: true, access: Access::Mutate, preview: NeedsPreview::Never,
        args: &[("file", "string", true), ("name", "string", true), ("revision", "string", false)],
        streams: false, cancellable: false, timeout_s: 600, max_output_chars: 12_000 },
    SandboxTool { name: "sandbox_stack_down", step: "S7.6", live: true, access: Access::Mutate, preview: NeedsPreview::Never,
        args: &[("name", "string", true)], streams: false, cancellable: false, timeout_s: 300, max_output_chars: 8_000 },
    SandboxTool { name: "sandbox_stack_logs", step: "S7.6", live: true, access: Access::Read, preview: NeedsPreview::Never,
        args: &[("name", "string", true), ("service", "string", false), ("lines", "integer", false)],
        streams: false, cancellable: false, timeout_s: 60, max_output_chars: 20_000 },
    // `volumes::attach`: one of this chat's named volumes into another stack's service or a lone
    // container of this chat; the target is recreated, so both are changes.
    SandboxTool { name: "sandbox_volume_attach", step: "S9.30", live: true, access: Access::Mutate, preview: NeedsPreview::Never,
        args: &[("volume", "string", true), ("target", "string", true), ("mode", "string", false), ("path", "string", false)],
        streams: false, cancellable: false, timeout_s: 600, max_output_chars: 8_000 },
    SandboxTool { name: "sandbox_volume_detach", step: "S9.30", live: true, access: Access::Mutate, preview: NeedsPreview::Never,
        args: &[("volume", "string", true), ("target", "string", true)],
        streams: false, cancellable: false, timeout_s: 600, max_output_chars: 8_000 },
    // `builds::parse`: context and dockerfile inside the sandbox, timeout_s up to 6 h (default 30 min).
    SandboxTool { name: "sandbox_image_build", step: "S7.2", live: true, access: Access::Mutate, preview: NeedsPreview::Never,
        args: &[("context", "string", true), ("tag", "string", true), ("dockerfile", "string", false), ("timeout_s", "number", false), ("no_cache", "boolean", false),
            // `secrets`: names saved in the tab, never values (`tools::build_names_ok`).
            ("secrets", "array", false), ("ssh", "boolean", false), ("cache_repo", "string", false), ("platforms", "array", false)],
        // 1800 with no `_`: the parity test reads this table with `timeout_s: (\d+)`.
        streams: false, cancellable: false, timeout_s: 1800, max_output_chars: 12_000 },
    // `vm::kube_play::TOOLS`: podman kube play on the chat's own network.
    SandboxTool { name: "sandbox_kube_apply", step: "S7.8", live: true, access: Access::Mutate, preview: NeedsPreview::Never,
        args: &[("file", "string", true)], streams: false, cancellable: false, timeout_s: 600, max_output_chars: 12_000 },
    SandboxTool { name: "sandbox_kube_delete", step: "S7.8", live: true, access: Access::Mutate, preview: NeedsPreview::Never,
        args: &[("file", "string", true)], streams: false, cancellable: false, timeout_s: 300, max_output_chars: 8_000 },
    // The chat's one cluster: always `cluster::cluster_name(owner)`, never a name argument.
    SandboxTool { name: "sandbox_k8s_start", step: "S7.9", live: true, access: Access::Mutate, preview: NeedsPreview::Never,
        args: &[("version", "string", false), ("nodes", "integer", false)], streams: false, cancellable: false, timeout_s: 600, max_output_chars: 8_000 },
    SandboxTool { name: "sandbox_k8s", step: "S7.9", live: true, access: Access::Mutate, preview: NeedsPreview::Never,
        args: &[("command", "string", true)], streams: false, cancellable: false, timeout_s: 300, max_output_chars: 20_000 },
    SandboxTool { name: "sandbox_k8s_load", step: "S7.9", live: true, access: Access::Mutate, preview: NeedsPreview::Never,
        args: &[("tag", "string", false), ("image", "string", false)], streams: false, cancellable: false, timeout_s: 600, max_output_chars: 8_000 },
    // Stops and keeps it; `remove` deletes it.
    SandboxTool { name: "sandbox_k8s_stop", step: "S7.9", live: true, access: Access::Mutate, preview: NeedsPreview::Never,
        args: &[("remove", "boolean", false)], streams: false, cancellable: false, timeout_s: 300, max_output_chars: 8_000 },
    // OS13: no `os` reads the chat's sandbox OS and the choices; `os` sets it after the Allow card.
    SandboxTool { name: "sandbox_os", step: "OS13", live: true, access: Access::ReadUnless(&["os"]), preview: NeedsPreview::Never,
        args: &[("os", "string", false)], streams: false, cancellable: false, timeout_s: 60, max_output_chars: 4_000 },
    // The disk (`sandbox::keep`): no argument reads every sandbox on this PC; `keep` or `release`
    // changes this chat's own keep note.
    SandboxTool { name: "sandbox_disk", step: "keep", live: true, access: Access::ReadUnless(&["keep", "release"]), preview: NeedsPreview::Never,
        args: &[("keep", "string", false), ("hours", "number", false), ("release", "boolean", false)], streams: false, cancellable: false, timeout_s: 120, max_output_chars: 16_000 },
    // Containers: each acts on one container or service of the calling chat.
    SandboxTool { name: "sandbox_copy_in", step: "at-table", live: true, access: Access::Mutate, preview: NeedsPreview::Never,
        args: &[("name", "string", true), ("path", "string", true), ("target", "string", true), ("replace", "boolean", false)],
        streams: false, cancellable: false, timeout_s: 300, max_output_chars: 4_000 },
    SandboxTool { name: "sandbox_publish", step: "at-table", live: true, access: Access::Mutate, preview: NeedsPreview::Never,
        args: &[("name", "string", true), ("port", "integer", true)],
        streams: false, cancellable: false, timeout_s: 60, max_output_chars: 4_000 },
    SandboxTool { name: "sandbox_debug", step: "at-table", live: true, access: Access::Mutate, preview: NeedsPreview::Never,
        args: &[("name", "string", true), ("command", "string", true)],
        streams: false, cancellable: false, timeout_s: 300, max_output_chars: 20_000 },
    // Images: both only read; `kind` is one of `IMAGE_REPORT_KINDS`.
    SandboxTool { name: "sandbox_image_search", step: "at-table", live: true, access: Access::Read, preview: NeedsPreview::Never,
        args: &[("query", "string", true)], streams: false, cancellable: false, timeout_s: 60, max_output_chars: 8_000 },
    SandboxTool { name: "sandbox_image_report", step: "at-table", live: true, access: Access::Read, preview: NeedsPreview::Never,
        args: &[("image", "string", true), ("kind", "string", true)],
        streams: false, cancellable: false, timeout_s: 600, max_output_chars: 12_000 },
    // `on` is optional (default true): a required argument must be truthy (`given`), and false turns the watch off.
    SandboxTool { name: "sandbox_stack_watch", step: "at-table", live: true, access: Access::Mutate, preview: NeedsPreview::Never,
        args: &[("name", "string", true), ("on", "boolean", false)],
        streams: false, cancellable: false, timeout_s: 60, max_output_chars: 4_000 },
    SandboxTool { name: "sandbox_revisions", step: "at-table", live: true, access: Access::Read, preview: NeedsPreview::Never,
        args: &[("service", "string", true), ("cursor", "string", false)], streams: false, cancellable: false, timeout_s: 60, max_output_chars: 12_000 },
    SandboxTool { name: "sandbox_models", step: "at-table", live: true, access: Access::Mutate, preview: NeedsPreview::Never,
        args: &[("action", "string", true), ("model", "string", false)],
        streams: false, cancellable: false, timeout_s: 1800, max_output_chars: 8_000 },
    // `job` follows or (with `cancel`) ends a job this chat started; without it one is run.
    SandboxTool { name: "sandbox_stack_job", step: "75c9", live: true, access: Access::Mutate, preview: NeedsPreview::Never,
        args: &[("stack", "string", true), ("service", "string", false), ("command", "string", false), ("start_needed", "boolean", false),
            ("job", "string", false), ("cancel", "boolean", false)],
        streams: false, cancellable: false, timeout_s: 600, max_output_chars: 20_000 },
    SandboxTool { name: "sandbox_k8s_port", step: "75c9", live: true, access: Access::Mutate, preview: NeedsPreview::Never,
        args: &[("service", "string", true), ("port", "integer", true), ("close", "boolean", false)],
        streams: false, cancellable: false, timeout_s: 300, max_output_chars: 4_000 },
    // No `name` lists the templates.
    SandboxTool { name: "sandbox_template", step: "75c9", live: true, access: Access::ReadUnless(&["name"]), preview: NeedsPreview::Never,
        args: &[("name", "string", false)], streams: false, cancellable: false, timeout_s: 600, max_output_chars: 8_000 },
    SandboxTool { name: "sandbox_connections", step: "75c9", live: true, access: Access::Read, preview: NeedsPreview::Never,
        args: &[("cursor", "string", false)], streams: false, cancellable: false, timeout_s: 60, max_output_chars: 12_000 },
    SandboxTool { name: "sandbox_image_save", step: "75c9", live: true, access: Access::Mutate, preview: NeedsPreview::Never,
        args: &[("name", "string", true), ("tag", "string", true)],
        streams: false, cancellable: false, timeout_s: 600, max_output_chars: 4_000 },
];

/// What `sandbox_image_report` can report on.
pub const IMAGE_REPORT_KINDS: &[&str] = &["vulnerabilities", "sbom", "signature", "base"];

/// `sandbox_os`'s description: its contract row and Python docstring say the same.
pub const SANDBOX_OS_DESCRIPTION: &str = "Read or set the operating system this chat's sandbox runs as. No argument: \
the current OS and the choices. os='ubuntu' (or debian, fedora, alpine): the sandbox runs as that Linux in Ducky's \
Linux VM, after the person allows it. os='pc': back to this PC's own OS. Files in work stay; programs installed in \
the old one are gone. Refuses any other os, and setting it in Ask and Plan mode.";
/// `sandbox_os`'s choices: "" and "pc" are this PC's own OS, the rest a Linux box in the VM.
pub const SANDBOX_OS_CHOICES: &[&str] = &["", "pc", "debian", "ubuntu", "fedora", "alpine"];

/// The engine tools (stacks, builds, Kubernetes files, the cluster): all in `sandbox::tools::tools()`.
pub const ENGINE_TOOLS: &[&str] = &[
    "sandbox_stack_up", "sandbox_stack_down", "sandbox_stack_logs", "sandbox_image_build", "sandbox_kube_apply",
    "sandbox_kube_delete", "sandbox_k8s_start", "sandbox_k8s", "sandbox_k8s_load", "sandbox_k8s_stop", "sandbox_volume_attach",
    "sandbox_volume_detach",
];

/// Arguments agreed for a live tool and not in its contract yet: (tool, argument).
pub const PENDING_ARGS: &[(&str, &str)] = &[];

/// What each tool refuses, one line its description carries (S8.2) once it is live.
pub const REFUSES: &[(&str, &str)] = &[
    ("sandbox_run", "git push, docker, podman, kubectl."),
    ("sandbox_stats", "Other chats' rows never show: they are one number."),
    ("sandbox_limits", "Refuses another chat's row, a cap above its budget, or below its use without force=true."),
    ("sandbox_inventory", "Refuses other chats' and projects' resources."),
    ("sandbox_inspect_service", "Refuses services this chat doesn't own; never answers file contents, credentials or raw inspect output."),
    ("sandbox_job_status", "Refuses jobs this chat didn't start."),
    ("sandbox_events", "Refuses resources this chat doesn't own; messages are bounded."),
    ("sandbox_project_preview", "Refuses files outside the project, and Ask and Plan mode."),
    ("sandbox_container_create", "Refuses without this chat's unexpired preview revision."),
    ("sandbox_service_action", "Refuses another chat's service, and rebuild without a current preview revision."),
    ("sandbox_job_cancel", "Refuses jobs this chat didn't start."),
    ("sandbox_stack_up", "Refuses a file outside this chat's sandbox, a fifth stack, and Ask and Plan mode."),
    ("sandbox_stack_down", "Refuses another chat's stack; named volumes keep their data."),
    ("sandbox_stack_logs", "Refuses another chat's stack; lines are bounded."),
    ("sandbox_volume_attach", "Refuses another chat's volume or target, and a second read-write writer: stop the writers first."),
    ("sandbox_volume_detach", "Refuses another chat's volume; never deletes data."),
    ("sandbox_image_build", "Refuses a context or dockerfile outside this chat's sandbox."),
    ("sandbox_kube_apply", "host network, PID, IPC, privileged, added capabilities and host folders outside the sandbox are refused"),
    ("sandbox_kube_delete", "Refuses a file outside this chat's sandbox; persistent volume claims are kept."),
    ("sandbox_k8s_start", "Refuses on a PC that can't run clusters, with the fix."),
    ("sandbox_k8s", "Refuses another chat's cluster and anything but one kubectl or helm command."),
    ("sandbox_k8s_load", "Refuses images this chat didn't build."),
    ("sandbox_k8s_stop", "remove=true deletes it; refused while it holds persistent volume claims."),
    ("sandbox_os", "Refuses any other os, and setting it in Ask and Plan mode."),
    ("sandbox_disk", "Changes only this chat's own keep note, never in Ask and Plan mode; deletes nothing."),
    ("sandbox_copy_in", "Refuses another chat's container, and a path outside this chat's sandbox."),
    ("sandbox_publish", "Refuses another chat's service; never opens a port beyond this PC."),
    ("sandbox_debug", "Refuses another chat's container, and Ask and Plan mode."),
    ("sandbox_image_search", "Refuses an empty query; never pulls an image."),
    ("sandbox_image_report", "Refuses another chat's image, and any kind but vulnerabilities, sbom, signature or base."),
    ("sandbox_stack_watch", "Refuses another chat's stack, and Ask and Plan mode."),
    ("sandbox_revisions", "Refuses services this chat doesn't own; never answers secret values."),
    ("sandbox_models", "Refuses an unknown action, and Ask and Plan mode."),
    ("sandbox_stack_job", "Refuses another chat's stack, and turning a clock job on or off."),
    ("sandbox_k8s_port", "Refuses another chat's cluster; never opens a port beyond this PC."),
    ("sandbox_template", "Refuses saving, sharing and deleting a template: those are the person's."),
    ("sandbox_connections", "Refuses other chats' connections; paths and logins are never kept."),
    ("sandbox_image_save", "Refuses another chat's container; volumes are not part of the image."),
];

/// `agent_actions::SERVICE_ACTIONS`. No delete, prune or volume removal: never through MCP.
pub const SERVICE_ACTIONS: &[&str] = &["start", "stop", "restart", "rebuild", "recover"];
/// `sandbox_service_action`'s other actions, done at once without a job (`container_life::agent`).
pub const CONTAINER_ACTIONS: &[&str] = &["pause", "resume", "kill", "rename"];

/// Names an agent tool must never have: an engine or a delete reached around the scoped tools.
pub const UNSCOPED_NAMES: &[&str] = &[
    "sandbox_docker", "sandbox_podman", "sandbox_kubectl", "sandbox_exec", "sandbox_engine", "sandbox_volume_rm",
    "sandbox_volume_delete", "sandbox_prune", "sandbox_registry_login", "sandbox_inspect", "sandbox_logs_raw",
];
/// Arguments that would let a caller pick whose resources it acts on.
pub const UNSCOPED_ARGS: &[&str] = &["conv_id", "chat_id", "owner", "project", "all_chats"];

pub fn sandbox_tool(name: &str) -> Option<&'static SandboxTool> {
    SANDBOX_TOOLS.iter().find(|t| t.name == name)
}

fn given(args: &Value, key: &str) -> bool {
    args.get(key).is_some_and(truthy)
}

/// The read-only predicate: Ask and Plan may call it with these arguments.
pub fn is_read_call(tool: &SandboxTool, args: &Value) -> bool {
    match tool.access {
        Access::Read => true,
        Access::Mutate => false,
        Access::ReadUnless(keys) => !keys.iter().any(|k| given(args, k)),
    }
}

pub fn needs_preview(tool: &SandboxTool, args: &Value) -> bool {
    match tool.preview {
        NeedsPreview::Never => false,
        NeedsPreview::Always => true,
        NeedsPreview::When(key, values) => args.get(key).and_then(Value::as_str).is_some_and(|v| values.contains(&v)),
    }
}

/// Who calls, from the MCP run: never from arguments.
#[derive(Clone, Copy)]
pub struct Caller<'a> {
    pub conv_id: &'a str,
    pub project: &'a str,
    pub mode: &'a str,
}

/// The row, service or job the call names, as the sandbox found it.
pub struct Target<'a> {
    pub owner_conv: &'a str,
    pub project: &'a str,
}

#[derive(Clone, Copy)]
pub struct Preview<'a> {
    pub conv_id: &'a str,
    pub project: &'a str,
    pub revision: &'a str,
    pub expires_ms: u64,
}

/// The permission matrix: Ok, or the failure code. `caller` = None when the run has no chat;
/// `target` = None when nothing by that name exists; `revision` = the service's revision now.
/// [`UNSCOPED_ARGS`] are ignored, as the tools ignore them: the caller is never an argument.
pub fn gate(name: &str, args: &Value, caller: Option<&Caller>, target: Option<&Target>, preview: Option<&Preview>, revision: &str, now_ms: u64) -> Result<(), &'static str> {
    let tool = sandbox_tool(name).ok_or("unknown_tool")?;
    let caller = caller.ok_or("no_chat")?;
    let known: BTreeSet<&str> = tool.args.iter().map(|(n, ..)| *n).chain(["pretty"]).chain(UNSCOPED_ARGS.iter().copied()).collect();
    if args.as_object().is_some_and(|o| o.keys().any(|k| !known.contains(k.as_str())))
        || tool.args.iter().any(|(n, _, required)| *required && !given(args, n))
        || (name == "sandbox_service_action" && !SERVICE_ACTIONS.iter().chain(CONTAINER_ACTIONS).any(|a| args["action"] == *a))
    {
        return Err("bad_request");
    }
    let read = is_read_call(tool, args);
    if !read && matches!(caller.mode, "ask" | "plan") {
        return Err("mode_read_only");
    }
    if let Some(t) = target {
        if t.owner_conv != caller.conv_id || t.project != caller.project {
            return Err("not_found");
        }
    }
    if read || !needs_preview(tool, args) {
        return Ok(());
    }
    // Another chat's or project's preview is not this chat's to find.
    let p = preview.filter(|p| p.conv_id == caller.conv_id && p.project == caller.project);
    let p = p.ok_or(if preview.is_some() { "not_found" } else { "needs_preview" })?;
    if now_ms >= p.expires_ms {
        return Err("preview_expired");
    }
    if p.revision != revision {
        return Err("preview_stale");
    }
    Ok(())
}

pub struct Job<'a> {
    pub id: &'a str,
    pub conv_id: &'a str,
    /// The operation: service and action (`agent_actions`' operation key).
    pub key: &'a str,
}

/// A repeated call (after a timeout or reconnect) for the same operation gets this chat's job back.
pub fn resume<'a>(jobs: &'a [Job<'a>], conv_id: &str, key: &str) -> Option<&'a Job<'a>> {
    (!key.is_empty()).then(|| jobs.iter().find(|j| j.conv_id == conv_id && j.key == key)).flatten()
}

/// Secret values out of an answer. ponytail: exact-value replace; values under 4 chars stay (too many false hits).
pub fn redact(text: &str, secrets: &[&str]) -> String {
    secrets.iter().filter(|s| s.len() >= 4).fold(text.to_string(), |t, s| t.replace(s, "[redacted]"))
}

/// The tool's output cap, cut on a char boundary: (text, truncated).
pub fn bound(text: &str, max_chars: usize) -> (String, bool) {
    match text.char_indices().nth(max_chars) {
        Some((at, _)) => (text[..at].to_string(), true),
        None => (text.to_string(), false),
    }
}

/// Representative requests per tool, for skills and contract tests.
pub const SANDBOX_REQUESTS: &[(&str, &str)] = &[
    ("sandbox_run", r#"{"command": "cargo build", "trace": true}"#),
    ("sandbox_stats", r#"{"seconds": 10}"#),
    ("sandbox_stats", r#"{"range": "1h"}"#),
    ("sandbox_stats", r#"{"name": "shop", "pods": true}"#),
    ("sandbox_limits", r#"{}"#),
    ("sandbox_limits", r#"{"name": "shop/db", "memory_mb": 2048}"#),
    ("sandbox_inventory", r#"{"kind": "service"}"#),
    ("sandbox_inspect_service", r#"{"name": "shop/api"}"#),
    ("sandbox_job_status", r#"{"id": "7"}"#),
    ("sandbox_events", r#"{"name": "shop/api", "since": 0}"#),
    ("sandbox_project_preview", r#"{"service": "shop/api", "image": "shop-api:2"}"#),
    ("sandbox_project_preview", r#"{"service": "shop/api", "files": ["api/Dockerfile"]}"#),
    ("sandbox_container_create", r#"{"revision": "rev2"}"#),
    ("sandbox_service_action", r#"{"name": "shop/api", "action": "rebuild", "revision": "rev2"}"#),
    ("sandbox_service_action", r#"{"name": "shop/api", "action": "stop"}"#),
    ("sandbox_service_action", r#"{"name": "shop", "action": "pause"}"#),
    ("sandbox_service_action", r#"{"name": "shop", "action": "resume"}"#),
    ("sandbox_service_action", r#"{"name": "shop/api", "action": "kill", "signal": "TERM"}"#),
    ("sandbox_service_action", r#"{"name": "mail", "action": "rename", "to": "mail-old"}"#),
    ("sandbox_job_cancel", r#"{"id": 7}"#),
    ("sandbox_stack_up", r#"{"file": "work/compose.yaml", "name": "shop"}"#),
    ("sandbox_stack_up", r#"{"file": "work/compose.yaml", "name": "shop", "revision": "rev2"}"#),
    ("sandbox_stack_down", r#"{"name": "shop"}"#),
    ("sandbox_stack_logs", r#"{"name": "shop", "service": "api", "lines": 100}"#),
    ("sandbox_volume_attach", r#"{"volume": "shop/db", "target": "report/api"}"#),
    ("sandbox_volume_attach", r#"{"volume": "shop/db", "target": "backup-tool", "mode": "rw", "path": "/data"}"#),
    ("sandbox_volume_detach", r#"{"volume": "shop/db", "target": "report/api"}"#),
    ("sandbox_image_build", r#"{"context": "work/api", "tag": "shop-api:2", "no_cache": true}"#),
    ("sandbox_image_build", r#"{"context": "work/api", "tag": "shop-api:2", "secrets": ["npm"], "ssh": true, "platforms": ["linux/amd64"]}"#),
    ("sandbox_kube_apply", r#"{"file": "work/k8s/shop.yaml"}"#),
    ("sandbox_kube_delete", r#"{"file": "work/k8s/shop.yaml"}"#),
    ("sandbox_k8s_start", r#"{}"#),
    ("sandbox_k8s_start", r#"{"version": "1.36", "nodes": 2}"#),
    ("sandbox_k8s", r#"{"command": "kubectl get pods"}"#),
    ("sandbox_k8s_load", r#"{"tag": "shop-api:2"}"#),
    ("sandbox_k8s_stop", r#"{}"#),
    ("sandbox_k8s_stop", r#"{"remove": true}"#),
    ("sandbox_os", r#"{}"#),
    ("sandbox_os", r#"{"os": "ubuntu"}"#),
    ("sandbox_os", r#"{"os": "pc"}"#),
    ("sandbox_disk", r#"{}"#),
    ("sandbox_disk", r#"{"keep": "the release guard runs from this sandbox until the deploy ends", "hours": 6}"#),
    ("sandbox_disk", r#"{"release": true}"#),
    ("sandbox_copy_in", r#"{"name": "web", "path": "work/app.conf", "target": "/etc/app.conf"}"#),
    ("sandbox_publish", r#"{"name": "shop/api", "port": 8080}"#),
    ("sandbox_debug", r#"{"name": "shop/api", "command": "ps aux"}"#),
    ("sandbox_image_search", r#"{"query": "postgres"}"#),
    ("sandbox_image_report", r#"{"image": "alpine:3.10", "kind": "vulnerabilities"}"#),
    ("sandbox_stack_watch", r#"{"name": "shop", "on": true}"#),
    ("sandbox_stack_watch", r#"{"name": "shop", "on": false}"#),
    ("sandbox_revisions", r#"{"service": "shop/api"}"#),
    ("sandbox_models", r#"{"action": "list"}"#),
    ("sandbox_stack_job", r#"{"stack": "shop", "service": "api", "command": "npm run migrate"}"#),
    ("sandbox_stack_job", r#"{"stack": "shop", "job": "12", "cancel": true}"#),
    ("sandbox_k8s_port", r#"{"service": "web", "port": 80}"#),
    ("sandbox_template", r#"{}"#),
    ("sandbox_template", r#"{"name": "web-tools"}"#),
    ("sandbox_connections", r#"{}"#),
    ("sandbox_image_save", r#"{"name": "api", "tag": "shop/api:fixed"}"#),
];

#[cfg(test)]
mod sandbox_contract_tests {
    use super::*;

    const ME: Caller = Caller { conv_id: "c1", project: "p1", mode: "agent" };
    const MINE: Target = Target { owner_conv: "c1", project: "p1" };
    const GOOD: Preview = Preview { conv_id: "c1", project: "p1", revision: "rev2", expires_ms: 2_000 };

    fn call(name: &str, args: Value, caller: &Caller, target: Option<&Target>, preview: Option<&Preview>) -> Result<(), &'static str> {
        gate(name, &args, Some(caller), target, preview, "rev2", 1_000)
    }

    #[test]
    fn owned_and_foreign_targets() {
        let other_chat = Target { owner_conv: "c2", project: "p1" };
        let other_project = Target { owner_conv: "c1", project: "p2" };
        let cases: [(Option<&Target>, Result<(), &str>); 4] =
            [(Some(&MINE), Ok(())), (Some(&other_chat), Err("not_found")), (Some(&other_project), Err("not_found")), (None, Ok(()))];
        for (target, want) in cases {
            assert_eq!(call("sandbox_inspect_service", json!({"name": "shop/api"}), &ME, target, None), want);
        }
        // A conv_id in the arguments never makes another chat's service ours.
        let theirs = json!({"name": "secret/db", "conv_id": "c2"});
        assert_eq!(call("sandbox_inspect_service", theirs.clone(), &ME, Some(&other_chat), None), Err("not_found"));
        assert_eq!(gate("sandbox_inspect_service", &theirs, None, Some(&other_chat), None, "rev2", 0), Err("no_chat"));
    }

    #[test]
    fn read_versus_mutate_per_mode() {
        let cases = [
            ("sandbox_stats", json!({}), true),
            ("sandbox_stats", json!({"range": "24h", "pods": true, "name": "shop"}), true),
            ("sandbox_limits", json!({}), false),
            ("sandbox_limits", json!({"name": "shop/db"}), false),
            ("sandbox_limits", json!({"name": "shop/db", "memory_mb": 2048}), false),
            ("sandbox_limits", json!({"name": "shop/db", "cpus": 0.5}), false),
            ("sandbox_events", json!({"name": "shop/api"}), true),
            ("sandbox_inspect_service", json!({"name": "shop/api"}), true),
            ("sandbox_inventory", json!({"kind": "volume"}), true),
            ("sandbox_job_status", json!({"id": "7"}), true),
            ("sandbox_project_preview", json!({"service": "shop/api", "image": "x:1"}), false),
            ("sandbox_service_action", json!({"name": "shop/api", "action": "stop"}), false),
            ("sandbox_container_create", json!({"revision": "rev2"}), false),
            ("sandbox_job_cancel", json!({"id": 7}), false),
            ("sandbox_run", json!({"command": "ls"}), false),
        ];
        for (name, args, read) in cases {
            for mode in ["ask", "plan", "agent"] {
                let caller = Caller { mode, ..ME };
                let want = if read || mode == "agent" { Ok(()) } else { Err("mode_read_only") };
                // With a good preview: this test is about the mode alone (a create with none
                // answers needs_preview, see stale_approvals_never_authorize_a_change).
                assert_eq!(call(name, args.clone(), &caller, Some(&MINE), Some(&GOOD)), want, "{name} {args} in {mode}");
            }
        }
    }

    #[test]
    fn stale_approvals_never_authorize_a_change() {
        let rebuild = || json!({"name": "shop/api", "action": "rebuild", "revision": "rev2"});
        let cases: [(Option<Preview>, Result<(), &str>); 6] = [
            (Some(GOOD), Ok(())),
            (None, Err("needs_preview")),
            // A project preview cannot authorize a later change against another revision.
            (Some(Preview { revision: "rev1", ..GOOD }), Err("preview_stale")),
            (Some(Preview { project: "p2", ..GOOD }), Err("not_found")),
            (Some(Preview { conv_id: "c2", ..GOOD }), Err("not_found")),
            (Some(Preview { expires_ms: 1_000, ..GOOD }), Err("preview_expired")),
        ];
        for (preview, want) in cases {
            assert_eq!(call("sandbox_service_action", rebuild(), &ME, Some(&MINE), preview.as_ref()), want);
        }
        // restart and recover replace nothing: no preview.
        for action in ["restart", "recover", "start", "stop"] {
            assert_eq!(call("sandbox_service_action", json!({"name": "shop/api", "action": action}), &ME, Some(&MINE), None), Ok(()));
        }
        assert_eq!(call("sandbox_container_create", json!({"revision": "rev2"}), &ME, None, None), Err("needs_preview"));
    }

    #[test]
    fn bad_arguments_are_refused() {
        assert_eq!(call("sandbox_nope", json!({}), &ME, None, None), Err("unknown_tool"));
        assert_eq!(call("sandbox_inspect_service", json!({}), &ME, None, None), Err("bad_request"));
        assert_eq!(call("sandbox_stats", json!({"shell": "x"}), &ME, None, None), Err("bad_request"));
        assert_eq!(call("sandbox_service_action", json!({"name": "a", "action": "rm -rf"}), &ME, None, None), Err("bad_request"));
    }

    #[test]
    fn timeout_then_resume_finds_the_same_job_once() {
        let jobs = [Job { id: "j1", conv_id: "c1", key: "rebuild-api" }, Job { id: "j2", conv_id: "c2", key: "rebuild-api" }];
        assert_eq!(resume(&jobs, "c1", "rebuild-api").map(|j| j.id), Some("j1"));
        assert_eq!(resume(&jobs, "c3", "rebuild-api").map(|j| j.id), None);
        assert!(resume(&jobs, "c1", "").is_none());
        for t in SANDBOX_TOOLS.iter().filter(|t| t.streams) {
            assert!(t.cancellable, "{} streams, so it can be cancelled", t.name);
        }
        for t in SANDBOX_TOOLS.iter().filter(|t| t.preview != NeedsPreview::Never) {
            assert!(t.args.iter().any(|(n, ..)| *n == "revision"), "{} replaces something, so it takes a revision", t.name);
        }
    }

    #[test]
    fn answers_are_redacted_and_bounded() {
        assert_eq!(redact("TOKEN=hunter22 ok", &["hunter22", "ab"]), "TOKEN=[redacted] ok");
        assert_eq!(bound("ééé", 2), ("éé".to_string(), true));
        assert_eq!(bound("ab", 2), ("ab".to_string(), false));
        assert!(SANDBOX_TOOLS.iter().all(|t| t.max_output_chars > 0 && t.timeout_s > 0));
    }

    #[test]
    fn planned_tools_stay_unlisted_and_live_ones_match_the_contract() {
        let table = crate::tools::table();
        for t in SANDBOX_TOOLS {
            let contract = crate::tools::CONTRACT.get(t.name);
            assert_eq!(contract.is_some(), t.live, "{}: live must match tool_contract.json", t.name);
            assert_eq!(table.contains_key(t.name), t.live, "{}: live must match tools::table()", t.name);
            let Some(contract) = contract else { continue };
            let props = &contract["input"]["properties"];
            for (arg, kind, _) in t.args {
                if PENDING_ARGS.contains(&(t.name, *arg)) {
                    assert!(props.get(*arg).is_none(), "{}.{arg} shipped: drop it from PENDING_ARGS", t.name);
                    continue;
                }
                let p = &props[*arg];
                let any = p["anyOf"].as_array().is_some_and(|a| a.iter().any(|v| v["type"] == *kind));
                assert!(p["type"] == *kind || any, "{}.{arg}: {p}", t.name);
            }
        }
    }

    #[test]
    fn every_tool_says_what_it_refuses_and_live_descriptions_carry_it() {
        for t in SANDBOX_TOOLS {
            let line = REFUSES.iter().find(|(n, _)| *n == t.name).map(|(_, l)| *l).unwrap_or_default();
            assert!(!line.is_empty(), "{} has no refusal line", t.name);
            if let Some(contract) = crate::tools::CONTRACT.get(t.name) {
                assert!(contract["description"].as_str().unwrap_or("").contains(line), "{}'s description lacks: {line}", t.name);
            }
        }
    }

    #[test]
    fn sandbox_run_documents_image_and_trace() {
        let run = &crate::tools::CONTRACT["sandbox_run"];
        let text = run["description"].as_str().unwrap_or("");
        assert!(text.contains("Docker image") && text.contains("/work") && text.contains("trace=true"));
        assert_eq!(run["input"]["properties"]["image"]["default"], "");
        assert_eq!(run["input"]["properties"]["trace"]["default"], false);
        for (name, words) in [("sandbox_open", "walls_backend"), ("sandbox_setup", "podman"), ("sandbox_launch", "open_ports"),
            ("sandbox_look", "open_ports"), ("sandbox_mcp", "walls"), ("sandbox_worktree", "push from the project")] {
            assert!(crate::tools::CONTRACT[name]["description"].as_str().unwrap_or("").contains(words), "{name}: {words}");
        }
    }

    #[test]
    fn a_read_only_agent_inspects_its_own_service_but_cannot_remove_a_volume() {
        let planner = Caller { mode: "plan", ..ME };
        assert_eq!(call("sandbox_inspect_service", json!({"name": "shop/db"}), &planner, Some(&MINE), None), Ok(()));
        for action in ["remove", "delete", "volume_rm", "prune"] {
            assert_eq!(call("sandbox_service_action", json!({"name": "shop/db", "action": action}), &ME, Some(&MINE), None), Err("bad_request"));
        }
        assert_eq!(call("sandbox_service_action", json!({"name": "shop/db", "action": "stop"}), &planner, Some(&MINE), None), Err("mode_read_only"));
    }

    #[test]
    fn no_unscoped_tool_or_argument_is_listed() {
        let listed: Vec<&str> = crate::tools::CONTRACT.keys().map(String::as_str).chain(crate::tools::table().into_keys()).collect();
        for name in UNSCOPED_NAMES {
            assert!(!listed.contains(name) && sandbox_tool(name).is_none(), "{name} reaches around the scoped tools");
        }
        for (name, tool) in crate::tools::CONTRACT.iter().filter(|(n, _)| n.starts_with("sandbox_")) {
            for arg in UNSCOPED_ARGS {
                assert!(tool["input"]["properties"].get(*arg).is_none(), "{name} takes {arg}");
            }
        }
        assert_eq!(SERVICE_ACTIONS, crate::sandbox::tools::agent_actions::SERVICE_ACTIONS);
        let listed: Vec<&str> = crate::tools::CONTRACT["sandbox_service_action"]["input"]["properties"]["action"]["enum"].as_array().expect("an enum").iter().filter_map(Value::as_str).collect();
        assert_eq!(listed, [SERVICE_ACTIONS, CONTAINER_ACTIONS].concat());
    }

    #[test]
    fn the_contract_matches_the_tools_own_schemas() {
        let mut schemas = crate::sandbox::tools::agent_reads::schemas();
        if let (Some(all), Some(more)) = (schemas.as_object_mut(), crate::sandbox::tools::agent_actions::schemas().as_object()) {
            all.extend(more.clone());
        }
        let keys = |v: &Value| v.as_object().map(|o| o.keys().cloned().collect::<BTreeSet<_>>()).unwrap_or_default();
        let required = |v: &Value| v["required"].as_array().into_iter().flatten().filter_map(Value::as_str).map(String::from).collect::<BTreeSet<_>>();
        for (name, schema) in schemas.as_object().into_iter().flatten() {
            let tool = sandbox_tool(name).unwrap_or_else(|| panic!("{name} is not in SANDBOX_TOOLS"));
            let input = &crate::tools::CONTRACT.get(name).unwrap_or_else(|| panic!("{name} is not in tool_contract.json"))["input"];
            // Kill's signal and rename's new name are `CONTAINER_ACTIONS`': no job, so not in `agent_actions`.
            let mut wanted = keys(&schema["properties"]);
            if name == "sandbox_service_action" {
                wanted.extend(["signal".to_string(), "to".to_string()]);
            }
            assert_eq!(keys(&input["properties"]), wanted, "{name}'s arguments");
            assert_eq!(required(input), required(schema), "{name}'s required arguments");
            let ours: BTreeSet<String> = tool.args.iter().map(|(n, ..)| n.to_string()).chain(["pretty".to_string()]).collect();
            assert_eq!(ours, wanted, "{name}: SANDBOX_TOOLS args");
            assert_eq!(is_read_call(tool, &json!({})), crate::sandbox::tools::agent_reads::READ_ONLY_TOOLS.contains(&name.as_str()), "{name}: read or action");
        }
        // sandbox_stats and sandbox_limits have no schemas(): their contract rows must take
        // exactly SANDBOX_TOOLS' arguments.
        for name in ["sandbox_stats", "sandbox_limits"] {
            let tool = sandbox_tool(name).expect("in SANDBOX_TOOLS");
            match crate::tools::CONTRACT.get(name) {
                Some(row) => {
                    let ours: BTreeSet<String> = tool.args.iter().map(|(n, ..)| n.to_string()).chain(["pretty".to_string()]).collect();
                    assert!(tool.live, "{name} has a contract row: set live");
                    assert_eq!(keys(&row["input"]["properties"]), ours, "{name}'s arguments");
                }
                None => assert!(!tool.live, "{name} is live without a contract row"),
            }
        }
    }

    #[test]
    fn stats_is_a_read_and_limits_is_an_action() {
        use crate::agent::turn::toolsets::is_plan_safe_tool;
        let none: BTreeSet<String> = BTreeSet::new();
        let (stats, limits) = (sandbox_tool("sandbox_stats").expect("stats"), sandbox_tool("sandbox_limits").expect("limits"));
        assert!(is_read_call(stats, &json!({"seconds": 30, "range": "1h", "pods": true, "name": "shop"})));
        assert!(!is_read_call(limits, &json!({})) && !is_read_call(limits, &json!({"name": "shop/db", "memory_mb": 2048})));
        // The catalog agrees with the mode gate the MCP server applies.
        assert!(is_plan_safe_tool("sandbox_stats", &none, &none));
        assert!(!is_plan_safe_tool("sandbox_limits", &none, &none));
        let asker = Caller { mode: "ask", ..ME };
        assert_eq!(call("sandbox_stats", json!({"seconds": 5}), &asker, None, None), Ok(()));
        assert_eq!(call("sandbox_limits", json!({}), &asker, None, None), Err("mode_read_only"));
        assert_eq!(call("sandbox_limits", json!({"name": "shop/db", "memory_mb": 2048}), &ME, Some(&MINE), None), Ok(()));
        // Both are listed: real handlers in tools(), rows in the contract.
        let listed = crate::sandbox::tools::tools();
        for t in [stats, limits] {
            assert!(t.live && listed.contains_key(t.name) && crate::tools::CONTRACT.get(t.name).is_some(), "{}", t.name);
        }
    }

    #[test]
    fn the_engine_tools_are_live_and_in_the_contract() {
        let listed = crate::sandbox::tools::tools();
        for name in ENGINE_TOOLS {
            let tool = sandbox_tool(name).unwrap_or_else(|| panic!("{name} is not in SANDBOX_TOOLS"));
            assert!(tool.live && listed.contains_key(name) && crate::tools::CONTRACT.get(*name).is_some(), "{name}");
        }
        // Every tools() entry has a live catalog row, except the sandbox's own 13.
        let own = 13;
        let live = SANDBOX_TOOLS.iter().filter(|t| t.live).count();
        assert_eq!(listed.len(), own + live - 1, "tools() and live SANDBOX_TOOLS (sandbox_run is in both)");
        // The stacks' own schemas and the contract agree.
        let keys = |v: &Value| v.as_object().map(|o| o.keys().cloned().collect::<BTreeSet<_>>()).unwrap_or_default();
        let stacks = crate::sandbox::vm::stacks::schemas();
        for (name, schema) in stacks.as_object().into_iter().flatten() {
            let ours: BTreeSet<String> = sandbox_tool(name).expect("stack tool").args.iter().map(|(n, ..)| n.to_string()).chain(["pretty".to_string()]).collect();
            assert_eq!(ours, keys(&schema["properties"]), "{name}");
            assert_eq!(keys(&crate::tools::CONTRACT[name.as_str()]["input"]["properties"]), ours, "{name}'s contract");
        }
        let kube: Vec<&str> = crate::sandbox::vm::kube_play::TOOLS.iter().map(|(n, _)| *n).collect();
        assert!(kube.iter().all(|n| ENGINE_TOOLS.contains(n)));
        // Ask and Plan read logs and never start a stack.
        for mode in ["ask", "plan"] {
            let caller = Caller { mode, ..ME };
            assert_eq!(call("sandbox_stack_logs", json!({"name": "shop"}), &caller, Some(&MINE), None), Ok(()));
            assert_eq!(call("sandbox_stack_up", json!({"file": "work/compose.yaml", "name": "shop"}), &caller, Some(&MINE), None), Err("mode_read_only"));
            assert_eq!(call("sandbox_k8s", json!({"command": "kubectl get pods"}), &caller, Some(&MINE), None), Err("mode_read_only"));
        }
        assert_eq!(call("sandbox_stack_up", json!({"file": "work/compose.yaml", "name": "shop"}), &ME, Some(&MINE), None), Ok(()));
    }

    #[test]
    fn sandbox_os_takes_one_optional_string() {
        let os = sandbox_tool("sandbox_os").expect("sandbox_os is in SANDBOX_TOOLS");
        assert_eq!(os.args, &[("os", "string", false)]);
        assert!(SANDBOX_OS_DESCRIPTION.contains(REFUSES.iter().find(|(n, _)| *n == "sandbox_os").expect("refusal").1));
        for not_offered in ["macos", "windows", "mac"] {
            assert!(!SANDBOX_OS_DESCRIPTION.to_lowercase().contains(not_offered) && !SANDBOX_OS_CHOICES.contains(&not_offered));
        }
        // Reading is allowed in Ask and Plan; setting is a change.
        for mode in ["ask", "plan"] {
            let caller = Caller { mode, ..ME };
            assert_eq!(call("sandbox_os", json!({}), &caller, None, None), Ok(()));
            assert_eq!(call("sandbox_os", json!({"os": "ubuntu"}), &caller, None, None), Err("mode_read_only"));
        }
        assert_eq!(call("sandbox_os", json!({"os": "ubuntu"}), &ME, None, None), Ok(()));
        assert_eq!(call("sandbox_os", json!({"os": "ubuntu", "image": "x"}), &ME, None, None), Err("bad_request"));
        // Listed: the handler is in tools(); its contract row takes `os` and `pretty` only.
        assert!(os.live && crate::sandbox::tools::tools().contains_key("sandbox_os"));
        {
            let row = crate::tools::CONTRACT.get("sandbox_os").expect("sandbox_os is in tool_contract.json");
            let text: String = row["description"].as_str().unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" ");
            assert_eq!(text, SANDBOX_OS_DESCRIPTION);
            let props: BTreeSet<&str> = row["input"]["properties"].as_object().expect("properties").keys().map(String::as_str).collect();
            assert_eq!(props, BTreeSet::from(["os", "pretty"]));
            assert_eq!(row["input"]["properties"]["os"]["type"], "string");
            assert!(row["input"]["required"].as_array().is_none_or(|r| r.is_empty()));
        }
    }

    #[test]
    fn the_new_tools_are_declared_with_a_refusal_line() {
        let new = [
            ("sandbox_copy_in", false), ("sandbox_publish", false), ("sandbox_debug", false), ("sandbox_image_search", true),
            ("sandbox_image_report", true), ("sandbox_stack_watch", false), ("sandbox_revisions", true), ("sandbox_models", false),
        ];
        for (name, read) in new {
            let tool = sandbox_tool(name).unwrap_or_else(|| panic!("{name} is not in SANDBOX_TOOLS"));
            assert_eq!(tool.access, if read { Access::Read } else { Access::Mutate }, "{name}");
            assert_eq!(REFUSES.iter().filter(|(n, line)| *n == name && line.contains("efuses")).count(), 1, "{name}");
            assert!(SANDBOX_REQUESTS.iter().any(|(n, _)| *n == name), "{name} has no example");
        }
        // The refusal names every kind a report takes.
        let report = REFUSES.iter().find(|(n, _)| *n == "sandbox_image_report").expect("a refusal line").1;
        assert!(IMAGE_REPORT_KINDS.iter().all(|kind| report.contains(kind)), "{report}");
        // Another chat's service is never published, and Ask and Plan change nothing.
        let theirs = Target { owner_conv: "c2", project: "p1" };
        let publish = || json!({"name": "shop/api", "port": 8080});
        assert_eq!(call("sandbox_publish", publish(), &ME, Some(&theirs), None), Err("not_found"));
        assert_eq!(call("sandbox_publish", publish(), &Caller { mode: "plan", ..ME }, Some(&MINE), None), Err("mode_read_only"));
    }

    #[test]
    fn the_new_tools_sit_with_the_sandbox_tools() {
        for t in SANDBOX_TOOLS {
            assert_eq!(crate::agent::turn::categories::tool_category(t.name), Some(("panel", "Panel & chats")), "{}", t.name);
        }
    }

    #[test]
    fn every_tool_has_a_valid_example_request() {
        for t in SANDBOX_TOOLS {
            assert!(SANDBOX_REQUESTS.iter().any(|(n, _)| *n == t.name), "{} has no example", t.name);
        }
        for (name, body) in SANDBOX_REQUESTS {
            let args: Value = serde_json::from_str(body).expect("an example's JSON");
            assert_eq!(call(name, args, &ME, Some(&MINE), Some(&GOOD)), Ok(()), "{name} {body}");
        }
        assert_eq!(FAILURE_CODES.len(), FAILURE_CODES.iter().collect::<BTreeSet<_>>().len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parameters_sort_required_first_and_identities_hide_paths() {
        let schema = json!({"properties": {"b": {"type": "string"}, "a": {}, "z": {"description": " zz "}, "bad": 1}, "required": ["z"]});
        let names: Vec<Value> = schema_parameters(&schema).iter().map(|p| p["name"].clone()).collect();
        assert_eq!(names, vec![json!("z"), json!("a"), json!("b")]);
        assert_eq!(schema_parameters(&schema)[0]["description"], "zz");
        assert_eq!(diagnostic_identity("unreal-mcp"), "unreal-mcp");
        assert!(diagnostic_identity("http://x/y").starts_with("redacted-"));
    }

    #[test]
    fn an_unknown_server_is_missing_only_when_the_list_is_complete() {
        let out = diagnostics_report(Some(Observed { complete: true, ..Observed::default() }), "nope", "agent");
        assert_eq!(out["servers"][0]["status"], "missing");
        assert_eq!(diagnostics_report(None, "nope", "agent")["servers"][0]["status"], "unknown");
    }

    fn tool(name: &str) -> Value {
        json!({"name": name, "description": format!("{name} does a thing"), "inputSchema": {"type": "object", "properties": {"path": {"type": "string"}}}})
    }

    fn voxy(enabled: bool) -> Value {
        json!({"id": "voxy", "label": "Voxy", "enabled": enabled, "path": "/plugins/voxy", "tool_names": ["voxy_make"]})
    }

    fn caps_with(plugin: Option<Value>) -> Value {
        let mut tools = vec![tool("workspace_read_file"), tool("web_search")];
        let groups: Vec<Value> = plugin.into_iter().collect();
        // Only a plugin that is on has its tools in the live list; the merge adds the rest.
        if groups.iter().any(|g| g["enabled"] == true) {
            tools.push(tool("voxy_make"));
        }
        caps_catalog(&caps_full(&tools, groups.clone()), &groups)
    }

    fn names(caps: &Value) -> Vec<String> {
        caps["categories"].as_array().into_iter().flatten().flat_map(|c| c["tools"].as_array().cloned().unwrap_or_default()).map(|t| pystr(&t["name"])).collect()
    }

    #[test]
    fn the_sites_tool_list_has_names_and_descriptions_only() {
        let caps = caps_with(Some(voxy(true)));
        let mut listed = names(&caps);
        listed.sort();
        assert_eq!(listed, ["voxy_make", "web_search", "workspace_read_file"]);
        let text = caps.to_string();
        // No schema, no plugin folder, no switch state leaves the PC.
        for kept_here in ["inputSchema", "/plugins/voxy", "\"enabled\"", "\"path\""] {
            assert!(!text.contains(kept_here), "{kept_here} in {text}");
        }
        let one = &caps["categories"][0]["tools"][0];
        assert_eq!(one.as_object().map(|o| o.keys().cloned().collect::<Vec<_>>()), Some(vec!["name".to_string(), "description".to_string(), "destructive".to_string()]));
        // A plugin turned off still lists its tools, so the site can switch them ahead.
        assert!(names(&caps_with(Some(voxy(false)))).contains(&"voxy_make".to_string()));
    }

    #[test]
    fn a_sign_in_sends_the_list_once_and_the_same_list_never_twice() {
        let start = std::time::Instant::now();
        let caps = caps_with(None);
        let mut gate = CapsGate::default();
        gate.signed_in();
        let CapsSend::Now(print) = gate.decide(true, &caps, start) else { panic!("a sign-in sends the list") };
        gate.tried(print, true, start);
        assert_eq!(gate.decide(true, &caps, start), CapsSend::Skip);
        assert_eq!(gate.decide(true, &caps, start + CAPS_GAP * 10), CapsSend::Skip);
        // Signed out, or nothing to send: nothing goes.
        assert_eq!(CapsGate::default().decide(false, &caps, start), CapsSend::Skip);
        assert_eq!(CapsGate::default().decide(true, &json!({"categories": []}), start), CapsSend::Skip);
        // Another sign-in on this PC: its account gets the same list too.
        gate.signed_in();
        assert!(matches!(gate.decide(true, &caps, start + CAPS_GAP), CapsSend::Now(_)));
    }

    #[test]
    fn a_plugin_turned_on_sends_the_new_list_a_minute_apart_at_most() {
        let start = std::time::Instant::now();
        let mut gate = CapsGate::default();
        let before = caps_with(None);
        let CapsSend::Now(print) = gate.decide(true, &before, start) else { panic!("first list") };
        gate.tried(print, true, start);
        let after = caps_with(Some(voxy(true)));
        let soon = start + std::time::Duration::from_secs(20);
        assert_eq!(gate.decide(true, &after, soon), CapsSend::After(std::time::Duration::from_secs(40)));
        let CapsSend::Now(next) = gate.decide(true, &after, start + CAPS_GAP) else { panic!("the new list goes") };
        assert_ne!(next, print);
        // A site that is away keeps what it had: the list is tried again on the next pass.
        gate.tried(next, false, start + CAPS_GAP);
        assert!(matches!(gate.decide(true, &after, start + CAPS_GAP * 2), CapsSend::Now(_)));
    }
}
