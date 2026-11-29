//! System prompt blocks about tools: the Store desktop plugins with their live status, the
//! nested MCP servers, and the compact tool index (names, a short blurb for the coding
//! tools), plus the tool catalog rows, revision and search `ducky_get_tools` pages through.
//!
//! The caller hands in what Python looked up itself: the plugin rows, the enabled manifests,
//! the listed tools and which Store plugin owns a tool name.
//! toolsets/workflows.py's named bundles and `agent_tool_name` have no caller: dead, delete
//! in R7.4.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use serde_json::ser::{Formatter, Serializer};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::toolsets::{resolve_invented_tool_name, Catalog};
use crate::store::pyjson::{float_repr, pystr, truthy};

pub const DESC_MAX: i64 = 200;
pub const DESC_MAX_LOCAL: i64 = 70;
pub const META_TOOLS: [&str; 3] = ["ducky_get_tools", "ducky_call_tool", "ducky_find_tools"];
/// Groups listed with a blurb: the coding loop every chat runs. The rest go by name only.
pub const BLURB_GROUPS: [&str; 3] = ["workspace", "verse", "testing"];
pub const ENABLED_STATUS: &str = "**ENABLED** — tools registered on the app MCP. \
Use them without waiting for the UEFN listener unless the tool itself is editor-only.";

/// `value or default`, as text.
fn text_or(value: Option<&Value>, default: &str) -> String {
    value.filter(|v| truthy(v)).map(pystr).unwrap_or_else(|| default.to_string())
}

// ---- Store desktop plugins ----

/// Where the Blender add-on listens: the plugin's saved host and port, else localhost:9876.
pub fn blender_endpoint(prefs: &Value) -> (String, i64) {
    let host = text_or(prefs.get("host"), "localhost").trim().to_string();
    let host = if host.is_empty() { "localhost".to_string() } else { host };
    let raw = text_or(prefs.get("port"), "9876");
    let raw = if raw.is_empty() { "9876".to_string() } else { raw };
    (host, raw.trim().parse().unwrap_or(9876))
}

/// Something answers on `host:port` within 0.35 s (blocking: run it off the async threads).
pub fn tcp_open(host: &str, port: i64) -> bool {
    let Ok(port) = u16::try_from(port) else { return false };
    let Ok(addrs) = (host, port).to_socket_addrs() else { return false };
    addrs.into_iter().any(|addr| TcpStream::connect_timeout(&addr, Duration::from_millis(350)).is_ok())
}

pub fn blender_live_line(host: &str, port: i64, open: bool) -> String {
    if open {
        return format!(
            "**READY** — socket {host}:{port} is up. `blender_*` works now \
(no UEFN listener needed). For mesh/modeling requests where the user \
did not already say Blender or UEFN, ask once: Blender or UEFN? \
Then use that path."
        );
    }
    format!(
        "**NOT READY** — nothing on {host}:{port}. \
Teach: Edit → Preferences → Add-ons → enable **Blender MCP**, then \
N → BlenderMCP → Connect (or restart Blender). \
Do **not** blame UEFN / the Fortnite listener."
    )
}

/// The live status line for one plugin; Blender's checks its socket (`blender_prefs` = its saved prefs).
pub fn live_status_for(plugin_id: &str, blender_prefs: &Value) -> String {
    if plugin_id != "blender" {
        return ENABLED_STATUS.to_string();
    }
    let (host, port) = blender_endpoint(blender_prefs);
    let open = tcp_open(&host, port);
    blender_live_line(&host, port, open)
}

/// The "Enabled Store desktop plugins" block from the plugin host's agent rows
/// (`id`, `label`, `tool_names`); empty with no rows.
pub fn desktop_plugins_block(rows: &[Value], status_for: &dyn Fn(&str) -> String) -> String {
    if rows.is_empty() {
        return String::new();
    }
    let mut lines = vec![
        "## Enabled Store desktop plugins (live MCP status)".to_string(),
        "These extend the **uefn-ducky** app MCP (Settings → Skills & MCP). \
They are **not** nested MCP servers and usually do **not** need the UEFN editor."
            .to_string(),
        "When status is READY/ENABLED, those tools work without waiting for UEFN — \
never stall on \"UEFN MCP reconnecting\". For modeling, ask Blender vs UEFN \
once if the user did not already choose."
            .to_string(),
    ];
    for row in rows {
        let pid = text_or(row.get("id"), "").trim().to_string();
        if pid.is_empty() {
            continue;
        }
        let label = text_or(row.get("label"), &pid);
        let tools: Vec<String> = match row.get("tool_names").filter(|v| truthy(v)) {
            Some(Value::Array(items)) => items.iter().map(pystr).filter(|t| !t.trim().is_empty()).collect(),
            _ => Vec::new(),
        };
        let mut sample = tools.iter().take(6).cloned().collect::<Vec<_>>().join(", ");
        if tools.len() > 6 {
            sample.push_str(", …");
        }
        let sample = if sample.is_empty() { String::new() } else { format!(": {sample}") };
        lines.push(format!("- **{label}** (`{pid}`, {} tools{sample})", tools.len()));
        lines.push(format!("  - {}", status_for(&pid)));
        if pid == "blender" {
            lines.push(
                "  - Skill pack **blender** (plugin-owned): `skill_read_subskill(\"blender\", \"connection\")` \
when teaching connect; after the user picks Blender, model with \
`blender_execute_blender_code` (and peers)."
                    .to_string(),
            );
        }
    }
    lines.join("\n") + "\n"
}

// ---- nested MCP servers ----

/// `tool_prefix`, else the plugin id.
pub fn tool_prefix(manifest: &Value) -> String {
    let raw = manifest.get("tool_prefix").filter(|v| truthy(v)).or_else(|| manifest.get("id"));
    text_or(raw, "").trim().to_string()
}

/// `prefix__tool`, unless it already carries this prefix.
pub fn namespace_tool_name(manifest: &Value, tool: &str) -> String {
    let prefix = tool_prefix(manifest);
    if prefix.is_empty() || tool.starts_with(&format!("{prefix}__")) {
        return tool.to_string();
    }
    format!("{prefix}__{tool}")
}

/// The "Enabled nested MCP servers" block for the run's enabled manifests.
pub fn mcp_plugins_block(manifests: &[Value]) -> String {
    if manifests.is_empty() {
        return String::new();
    }
    let mut lines = vec![
        "## Enabled nested MCP servers".to_string(),
        "These nest under the uefn-ducky bridge. Tools use `{prefix}__{tool_name}` naming.".to_string(),
    ];
    for manifest in manifests {
        let pid = text_or(manifest.get("id"), "");
        let label = text_or(manifest.get("label"), &pid);
        let prefix = text_or(manifest.get("tool_prefix"), &pid);
        let description = manifest.get("description").and_then(Value::as_str).unwrap_or("").trim();
        lines.push(format!("- **{label}** (`{prefix}__*`) — {description}"));
    }
    lines.push(
        "Use nested server tools when the user mentions a matching workflow. \
Blender / other Store desktop plugins appear in **Enabled Store desktop plugins** \
above (blender_*), not as nested MCP servers — never wait on nested MCP for them."
            .to_string(),
    );
    lines.join("\n") + "\n"
}

fn manifest_list<'a>(manifest: &'a Value, key: &str) -> impl Iterator<Item = String> + 'a {
    let items = manifest.get(key).and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
    items.iter().map(|item| pystr(item).trim().to_string()).filter(|name| !name.is_empty())
}

/// Every enabled manifest's `destructive_tools`, namespaced.
pub fn plugin_destructive_tool_names(manifests: &[Value]) -> BTreeSet<String> {
    manifests
        .iter()
        .flat_map(|m| manifest_list(m, "destructive_tools").map(move |name| namespace_tool_name(m, &name)))
        .collect()
}

/// Every enabled manifest's `plan_tools` (bare names get the prefix).
pub fn nested_mcp_plan_tool_names(manifests: &[Value]) -> BTreeSet<String> {
    manifests
        .iter()
        .flat_map(|m| {
            manifest_list(m, "plan_tools").map(move |name| if name.contains("__") { name } else { namespace_tool_name(m, &name) })
        })
        .collect()
}

// ---- tool catalog ----

/// The discovery fields of one MCP / host tool, without probing any connection.
pub fn tool_catalog_row(tool: &Value) -> Value {
    let get = |key: &str| tool.get(key);
    let set = |key: &str| get(key).filter(|v| truthy(v));
    let schema = match get("inputSchema") {
        Some(v) if !v.is_null() => v.clone(),
        _ => get("parameters").cloned().unwrap_or_else(|| json!({"type": "object", "properties": {}})),
    };
    let aliases: Vec<Value> = match set("aliases") {
        Some(Value::Array(items)) => items.iter().filter(|a| a.is_string()).cloned().collect(),
        _ => Vec::new(),
    };
    let meta = set("meta").or_else(|| set("_meta")).cloned().unwrap_or_else(|| json!({}));
    let availability = match meta.get("ducky_availability") {
        Some(Value::Object(a)) => a.clone(),
        _ => Map::new(),
    };
    let either = |key: &str, from: &str, default: &str| {
        set(key)
            .or_else(|| availability.get(from).filter(|v| truthy(v)))
            .cloned()
            .unwrap_or_else(|| Value::String(default.to_string()))
    };
    json!({
        "name": get("name").map(pystr).unwrap_or_default(),
        "description": text_or(get("description"), ""),
        "inputSchema": schema,
        "annotations": get("annotations").cloned().unwrap_or(Value::Null),
        "aliases": aliases,
        "provider": get("provider").cloned().unwrap_or(Value::Null),
        "connection_state": either("connection_state", "state", "unknown"),
        "reason": either("reason", "reason", ""),
        "source_revision": get("revision").cloned().unwrap_or(Value::Null),
        "_meta": meta,
    })
}

fn sort_keys(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            Value::Object(keys.into_iter().map(|k| (k.clone(), sort_keys(&map[k]))).collect())
        }
        Value::Array(items) => Value::Array(items.iter().map(sort_keys).collect()),
        other => other.clone(),
    }
}

/// `json.dumps(value, sort_keys=True, ensure_ascii=False, separators=(",", ":"))`.
fn dumps_sorted_compact(value: &Value) -> String {
    struct Compact;
    impl Formatter for Compact {
        fn write_f64<W: ?Sized + io::Write>(&mut self, w: &mut W, value: f64) -> io::Result<()> {
            w.write_all(float_repr(value).as_bytes())
        }
    }
    let mut out = Vec::new();
    // Writing a Value into a Vec cannot fail.
    let _ = serde::Serialize::serialize(&sort_keys(value), &mut Serializer::with_formatter(&mut out, Compact));
    String::from_utf8(out).unwrap_or_default()
}

/// SHA-256 of the catalog rows sorted by name: changes with any schema, provider or state.
pub fn catalog_revision(tools: &[Value]) -> String {
    let mut rows: Vec<Value> = tools.iter().map(tool_catalog_row).collect();
    rows.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    let digest = Sha256::digest(dumps_sorted_compact(&Value::Array(rows)).as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Letters and digits runs, lower-cased (`[^\W_]+` on the casefolded text).
/// ponytail: lower-case for casefold; they differ only on a few letters such as ß.
fn words(text: &str) -> BTreeSet<String> {
    text.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_string).collect()
}

/// One page of the catalog ranked for `query` (exact name, invented-name match or alias,
/// all words in the name, all words anywhere). Discovery only: no readiness decision.
pub fn search_tool_catalog(tools: &[Value], query: &str, offset: i64, limit: Option<i64>) -> Value {
    let rows: Vec<Value> = tools.iter().map(tool_catalog_row).collect();
    let names: Catalog = rows.iter().map(|r| (pystr(&r["name"]), Value::Null)).collect();
    let query = query.trim();
    let resolved = if query.is_empty() {
        None
    } else if names.contains_key(query) {
        Some(query.to_string())
    } else {
        resolve_invented_tool_name(query, &names)
    };
    let tokens = words(query);
    let mut ranked: Vec<(i64, String, Value)> = Vec::new();
    for row in rows {
        let name = pystr(&row["name"]);
        let aliases: Vec<&str> = row["aliases"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let all = format!("{name} {} {}", row["description"].as_str().unwrap_or(""), aliases.join(" "));
        let score = if query == name {
            1000
        } else if resolved.as_deref() == Some(name.as_str()) || aliases.contains(&query) {
            900
        } else if !tokens.is_empty() && tokens.is_subset(&words(&name)) {
            700
        } else if !tokens.is_empty() && tokens.is_subset(&words(&all)) {
            500
        } else {
            0
        };
        if query.is_empty() || score != 0 {
            ranked.push((score, name, row));
        }
    }
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let total = ranked.len();
    let start = offset.max(0) as usize;
    let size = limit.map_or(total, |l| l.clamp(1, 500) as usize);
    let matches: Vec<Value> = ranked.into_iter().skip(start).take(size).map(|(_, _, row)| row).collect();
    let end = start + matches.len();
    json!({
        "revision": catalog_revision(tools),
        "total": total,
        "count": matches.len(),
        "offset": start,
        "next_offset": if end < total { json!(end) } else { Value::Null },
        "matches": matches,
    })
}

// ---- tool index ----

/// One line, at most `limit` characters (the cut ends in "... [truncated]").
pub fn truncate_desc(text: &str, limit: usize) -> String {
    let one = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() <= limit {
        return one;
    }
    let head: String = one.chars().take(limit.saturating_sub(16)).collect();
    format!("{}... [truncated]", head.trim_end())
}

/// The index group of a tool; `owner` = the Store plugin that registered it, else "ducky".
pub fn tool_group(name: &str, owner: &str) -> String {
    if let Some((prefix, _)) = name.split_once("__") {
        return format!("nested:{prefix}");
    }
    if owner != "ducky" {
        return format!("plugin:{owner}");
    }
    let group = if name.starts_with("blender_") || name.starts_with("discord_") {
        "desktop"
    } else if name.starts_with("workspace_") || name.starts_with("code_") {
        "workspace"
    } else if name.starts_with("ducky_") {
        "panel"
    } else if name.contains("verse") {
        "verse"
    } else if name.starts_with("tester_") || name.starts_with("device_graph") {
        "testing"
    } else {
        "core"
    };
    group.to_string()
}

/// The tool index: names grouped, a blurb only for the coding groups, no schemas.
/// `exclude` empty = the get/call/find meta tools.
pub fn build_tool_index_text(tools: &[Value], exclude: &[String], desc_max: i64, owner: &dyn Fn(&str) -> String) -> String {
    let limit = desc_max.max(0) as usize;
    let mut grouped: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for tool in tools {
        let name = text_or(tool.get("name"), "").trim().to_string();
        let skipped = if exclude.is_empty() { META_TOOLS.contains(&name.as_str()) } else { exclude.contains(&name) };
        if name.is_empty() || skipped {
            continue;
        }
        let desc = if limit > 0 { truncate_desc(&text_or(tool.get("description"), ""), limit) } else { String::new() };
        grouped.entry(tool_group(&name, &owner(&name))).or_default().push((name, desc));
    }
    let mut lines = vec![
        "## Tool index (lazy — schemas via ducky_get_tools)".to_string(),
        "Most tools are listed by name only, and no JSON schema is in this prompt. For a non-floor \
tool call `ducky_get_tools(name=…)` (or `pattern=…` for a family) then \
`ducky_call_tool(name, arguments)`. A Store plugin's skill (skill_search) says which of its \
tools fit the job. \
Look up every schema the task needs in ONE turn (several ducky_get_tools calls together), \
never the same one twice; a skill's call line already has the arguments, so call it directly. \
Floor tools (workspace_*, ducky_get_status, ducky_ask_user, get/call, skill_search) are always in tools[]."
            .to_string(),
    ];
    for (group, mut items) in grouped {
        items.sort_by(|a, b| a.0.cmp(&b.0));
        lines.push(format!("\n### {group}"));
        if !BLURB_GROUPS.contains(&group.as_str()) {
            let names: Vec<String> = items.iter().map(|(n, _)| format!("`{n}`")).collect();
            lines.push(format!("{group}: {} tools ({})", names.len(), names.join(", ")));
            continue;
        }
        for (name, desc) in items {
            lines.push(if desc.is_empty() { format!("- `{name}`") } else { format!("- `{name}` — {desc}") });
        }
    }
    lines.join("\n").trim_end().to_string() + "\n"
}

/// The last index built for each size, with the catalog revision it was built from.
static INDEX_CACHE: LazyLock<Mutex<HashMap<i64, (String, String)>>> = LazyLock::new(Default::default);

/// The index block for the prompt, rebuilt only when the catalog changed. `listed` = None
/// when listing the tools failed: the last index, marked as stale, or nothing.
pub fn tool_index_prompt_block(listed: Option<&[Value]>, desc_max: i64, owner: &dyn Fn(&str) -> String) -> String {
    let limit = desc_max.max(0);
    let mut cache = INDEX_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(tools) = listed else {
        return cache.get(&limit).map_or_else(String::new, |(_, text)| {
            format!("Tool listing failed: cached discovery only; current availability is unknown.\n{text}")
        });
    };
    let revision = catalog_revision(tools);
    if let Some((rev, text)) = cache.get(&limit) {
        if *rev == revision {
            return text.clone();
        }
    }
    let text = build_tool_index_text(tools, &[], limit, owner);
    cache.insert(limit, (revision, text.clone()));
    text
}

pub fn clear_tool_index_cache() {
    INDEX_CACHE.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

// ---- parity probe ----

fn list(body: &Value, key: &str) -> Vec<Value> {
    body[key].as_array().cloned().unwrap_or_default()
}

fn owner_from(owners: &Value) -> impl Fn(&str) -> String + '_ {
    move |name: &str| owners.get(name).and_then(Value::as_str).unwrap_or("ducky").to_string()
}

pub fn probe(body: &Value) -> Value {
    let rows: Vec<Value> = list(body, "rows").iter().map(tool_catalog_row).collect();
    let revisions: Vec<String> = list(body, "revisions").iter().map(|set| catalog_revision(set.as_array().map(Vec::as_slice).unwrap_or(&[]))).collect();
    let catalog = list(body, "catalog");
    let searches: Vec<Value> = list(body, "searches")
        .iter()
        .map(|s| search_tool_catalog(&catalog, s[0].as_str().unwrap_or(""), s[1].as_i64().unwrap_or(0), s[2].as_i64()))
        .collect();
    let truncs: Vec<String> =
        list(body, "truncs").iter().map(|t| truncate_desc(t[0].as_str().unwrap_or(""), t[1].as_u64().unwrap_or(0) as usize)).collect();
    let owners = &body["owners"];
    let owner = owner_from(owners);
    let groups: Vec<String> =
        list(body, "groups").iter().map(|n| n.as_str().unwrap_or("")).map(|n| tool_group(n, &owner(n))).collect();
    let index: Vec<String> = list(body, "index")
        .iter()
        .map(|i| {
            let exclude: Vec<String> = list(i, "exclude").iter().map(pystr).collect();
            build_tool_index_text(&list(i, "tools"), &exclude, i["desc_max"].as_i64().unwrap_or(DESC_MAX), &owner)
        })
        .collect();
    clear_tool_index_cache();
    let cached: Vec<String> = list(body, "cached")
        .iter()
        .map(|c| tool_index_prompt_block(c[0].as_array().map(Vec::as_slice), c[1].as_i64().unwrap_or(DESC_MAX), &owner))
        .collect();
    clear_tool_index_cache();
    let mcp: Vec<Value> = list(body, "mcp")
        .iter()
        .map(|set| {
            let manifests = set.as_array().cloned().unwrap_or_default();
            json!({
                "block": mcp_plugins_block(&manifests),
                "destructive": plugin_destructive_tool_names(&manifests),
                "plan": nested_mcp_plan_tool_names(&manifests),
            })
        })
        .collect();
    let endpoints: Vec<Value> = list(body, "endpoints").iter().map(|p| json!(blender_endpoint(p))).collect();
    let desktop: Vec<String> = list(body, "desktop")
        .iter()
        .map(|d| {
            let open = d["blender_open"].as_bool().unwrap_or(false);
            let status = |pid: &str| {
                if pid == "blender" { blender_live_line("localhost", 9876, open) } else { ENABLED_STATUS.to_string() }
            };
            desktop_plugins_block(&list(d, "rows"), &status)
        })
        .collect();
    json!({
        "rows": rows, "revisions": revisions, "searches": searches, "truncs": truncs, "groups": groups,
        "index": index, "cached": cached, "mcp": mcp, "endpoints": endpoints, "desktop": desktop,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_cuts_on_characters() {
        assert_eq!(truncate_desc("  a \n b  ", 200), "a b");
        assert_eq!(truncate_desc(&"é".repeat(30), 20), "éééé... [truncated]");
        assert_eq!(truncate_desc("abcdef", 3), "... [truncated]");
    }

    #[test]
    fn groups_follow_prefixes_and_owner() {
        assert_eq!(tool_group("blender__x", "ducky"), "nested:blender");
        assert_eq!(tool_group("make_card", "brainrot"), "plugin:brainrot");
        assert_eq!(tool_group("workspace_read_file", "ducky"), "workspace");
        assert_eq!(tool_group("list_verse_errors", "ducky"), "verse");
        assert_eq!(tool_group("tester_run", "ducky"), "testing");
        assert_eq!(tool_group("spawn_actor", "ducky"), "core");
    }

    #[test]
    fn index_blurbs_only_coding_groups() {
        let tools = vec![
            json!({"name": "workspace_read_file", "description": "Read  one\nfile"}),
            json!({"name": "spawn_actor", "description": "Place"}),
            json!({"name": "ducky_get_tools", "description": "meta"}),
        ];
        let text = build_tool_index_text(&tools, &[], DESC_MAX, &|_: &str| "ducky".to_string());
        assert!(text.contains("\n### core\ncore: 1 tools (`spawn_actor`)"));
        assert!(text.contains("- `workspace_read_file` — Read one file"));
        assert!(!text.contains("ducky_get_tools`"));
    }

    #[test]
    fn search_ranks_exact_then_words() {
        let tools = vec![json!({"name": "read_file"}), json!({"name": "file_read_many", "description": "x"}), json!({"name": "zip", "description": "read the file"})];
        let page = search_tool_catalog(&tools, "read_file", 0, Some(50));
        let names: Vec<&str> = page["matches"].as_array().unwrap().iter().map(|m| m["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["read_file", "file_read_many", "zip"]);
        assert_eq!(search_tool_catalog(&tools, "", 1, Some(1))["next_offset"], json!(2));
    }

    #[test]
    fn plugin_names_get_the_prefix() {
        let m = vec![json!({"id": "p", "tool_prefix": "pp", "destructive_tools": ["wipe", "pp__drop", ""], "plan_tools": ["look", "x__y"]})];
        assert_eq!(plugin_destructive_tool_names(&m), BTreeSet::from(["pp__drop".to_string(), "pp__wipe".to_string()]));
        assert_eq!(nested_mcp_plan_tool_names(&m), BTreeSet::from(["pp__look".to_string(), "x__y".to_string()]));
    }

    #[test]
    fn endpoint_defaults() {
        assert_eq!(blender_endpoint(&json!({})), ("localhost".to_string(), 9876));
        assert_eq!(blender_endpoint(&json!({"host": " h ", "port": "x"})), ("h".to_string(), 9876));
        assert_eq!(blender_endpoint(&json!({"port": 80})), ("localhost".to_string(), 80));
    }
}
