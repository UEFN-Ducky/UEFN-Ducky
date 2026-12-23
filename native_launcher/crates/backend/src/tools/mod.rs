//! The built-in MCP tools the Rust backend runs itself.
//!
//! The MCP server (`crate::mcp`) reads two things here, the shape agreed with it:
//! [`catalog`] (the `tools/list` rows of the tools that run here) and [`run`] (one call's
//! `CallToolResult` body, or `None`: not a Rust tool, so it passes through to Python).
//! A tool's name, description and input schema are never written here: they come from
//! `tool_contract.json`, kept by hand: a new or changed tool is one row there and one Rust
//! fn here (`a_contract_row_is_a_tool_agents_can_list` checks each row).
//!
//! The MCP server applies a call's gates before [`run`] (the chat's mode, strict
//! protection's safe tools, the open-question wait, the first-tool name): the tools here
//! only do the tool's own work.

pub mod core;
pub mod groups;
pub mod panel;
pub mod tester;
pub mod verse;

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, LazyLock};

use axum::extract::Path;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Map, Value};

use crate::api::{Api, Method};

/// A call's `CallToolResult` body.
pub type Called = Pin<Box<dyn Future<Output = Value> + Send>>;
/// A tool's run: its arguments object and the caller's identity (`passthrough::IDENTITY_ENV`
/// fields: `conv_id`, `project_root`, `workspace_folders`, ...).
pub type Run = fn(Value, Value) -> Called;

/// `{name: {description, input}}` of every built-in tool, Python's and Rust's alike.
pub static CONTRACT: LazyLock<Map<String, Value>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../../../../ducky_app/backend/tools/tool_contract.json")).expect("tool_contract.json")
});

/// The tools that run here, merged from every area's table ([`tables`]).
pub fn table() -> HashMap<&'static str, Run> {
    let mut table = HashMap::new();
    for (_, part) in tables() {
        table.extend(part);
    }
    // Its run, refused while a release workflow holds a release script's plugin.
    table.insert("ducky_terminal_run", |args, who| Box::pin(panel::release::ducky_terminal_run(args, who)));
    table
}

/// Each area's tools by the area's name: a name in two of them is a bug ([`tests`]).
pub fn tables() -> Vec<(&'static str, HashMap<&'static str, Run>)> {
    vec![
        ("core", core_tools()),
        // workspace_move_file, workspace_delete_file, changeset_revert, changeset_export, Verse templates.
        ("files", crate::files::tools::tools()),
        ("sandbox", crate::sandbox::tools::tools()),
        // Skills, project memory, skills studio and uefn_skill.
        ("skills", crate::skills::tools()),
        ("terminals", crate::terminals::tools::tools()),
        ("plans", panel::plans::tools()),
        // ducky_ask_user and ducky_permission_prompt, on the question broker.
        ("ask", panel::ask::tools()),
        // ducky_ui_*, ducky_walkthrough_run, ducky_i18n_*.
        ("ui", panel::ui::tools()),
        ("tasks", panel::tasks::tools()),
        ("settings", panel::settings_schema::tools()),
        // Verse digests.
        ("search", crate::search::tools()),
        // Group rosters, lanes, agent mail, team status, spawn / send / recycle / swarm / finish.
        ("teams", crate::agent::teams::tools::tools()),
        // Chat context and ducky_rename_self.
        ("chat_tools", crate::agent::turn::chat_tools::tools()),
        // Chats, the Archive and the known projects.
        ("chats", crate::api::chats::tools::tools()),
        // Store, ducky_plugin_*, ducky_mcp_*, ducky_storage_*, ducky_find, ducky_generate_image.
        ("plugins", crate::plugins::tools::tools()),
        // ducky_get_tools, ducky_call_tool.
        ("mcp", crate::mcp::dispatch::tools()),
        ("workflows", crate::workflows::tools::tools()),
        // Appearance, ducky profiles.
        ("account", crate::api::account::tools::tools()),
        // Errors, perf and memory reports.
        ("reports", crate::api::reports::tools::tools()),
        // Status, project pick / sync, the UEFN process.
        ("editor", crate::panel_rest::editor_tools::tools()),
        // Verse build and diagnostics.
        ("verse", crate::api::verse::tools()),
        ("voice", crate::voice::tools::tools()),
        // web_search, web_fetch, web_video, web_github.
        ("tools_web", crate::tools_web::table()),
        // UEFN, world, VFX and listener tools in the contract (the rest are [`uefn_tools`]).
        ("tools_uefn", crate::tools_uefn::table().into_iter().filter(|(name, _)| CONTRACT.contains_key(*name)).collect()),
        // Window, popup and clipboard tools.
        ("tools_window", crate::tools_window::table()),
    ]
}

fn core_tools() -> HashMap<&'static str, Run> {
    HashMap::from([
        ("workspace_read_file", (|args, who| Box::pin(core::read::workspace_read_file(args, who))) as Run),
        ("workspace_read_files", |args, who| Box::pin(core::read::workspace_read_files(args, who))),
        ("workspace_git", |args, who| Box::pin(core::git::workspace_git(args, who))),
        ("workspace_list_dir", |args, who| Box::pin(core::listing::workspace_list_dir(args, who))),
        ("workspace_file_outline", |args, who| Box::pin(core::listing::workspace_file_outline(args, who))),
        ("workspace_search", |args, who| Box::pin(core::search::workspace_search(args, who))),
        ("workspace_find", |args, who| Box::pin(core::search::workspace_find(args, who))),
        ("workspace_tree", |args, who| Box::pin(core::search::workspace_tree(args, who))),
        ("workspace_write_file", |args, who| Box::pin(core::edit::workspace_write_file(args, who))),
        ("workspace_edit_file", |args, who| Box::pin(core::edit::workspace_edit_file(args, who))),
        ("workspace_multi_edit", |args, who| Box::pin(core::edit::workspace_multi_edit(args, who))),
        ("workspace_replace_lines", |args, who| Box::pin(core::edit::workspace_replace_lines(args, who))),
        ("changeset_list", |args, who| Box::pin(core::changesets::changeset_list(args, who))),
        ("changeset_contents", |args, who| Box::pin(core::changesets::changeset_contents(args, who))),
        ("changeset_archive", |args, who| Box::pin(core::changesets::changeset_archive(args, who))),
        ("uefn_editor_python_hints", |args, who| Box::pin(core::hints::uefn_editor_python_hints(args, who))),
        ("ping", |args, who| Box::pin(core::listener::ping(args, who))),
        ("get_log", |args, who| Box::pin(core::listener::get_log(args, who))),
        ("get_editor_log", |args, who| Box::pin(core::listener::get_editor_log(args, who))),
        ("ducky_health", |args, who| Box::pin(core::self_care::ducky_health(args, who))),
        ("ducky_self_care", |args, who| Box::pin(core::self_care::ducky_self_care(args, who))),
        ("uefn_window_list", |args, who| Box::pin(core::window::uefn_window_list(args, who))),
        ("uefn_wait_window", |args, who| Box::pin(core::window::uefn_wait_window(args, who))),
        ("code_detect_project", |args, who| Box::pin(core::code::code_detect_project(args, who))),
        ("code_list_errors", |args, who| Box::pin(core::code::code_list_errors(args, who))),
        ("code_open_file", |args, who| Box::pin(core::code::code_open_file(args, who))),
        ("ducky_token_audit", |args, who| Box::pin(core::token_audit::ducky_token_audit(args, who))),
        ("ducky_read_tool_spill", |args, who| Box::pin(core::spill::ducky_read_tool_spill(args, who))),
    ])
}

static TABLE: LazyLock<HashMap<&'static str, Run>> = LazyLock::new(table);

/// The `uefn` plugin's tools ported here (`@plugin_mcp_tool("uefn")`): listed and gated as
/// that plugin's tools, so in neither `tool_contract.json` nor [`table`].
pub fn uefn_tools() -> HashMap<&'static str, Run> {
    let mut tools = verse::tools();
    tools.extend(tester::suite::tools());
    tools.extend(crate::tools_ext::table());
    tools.extend(crate::tools_uefn::table().into_iter().filter(|(name, _)| !CONTRACT.contains_key(*name)));
    tools
}

static UEFN_TOOLS: LazyLock<HashMap<&'static str, Run>> = LazyLock::new(uefn_tools);

/// A tool as `tools/list` shows it, from the contract.
pub fn listing(name: &str) -> Option<Value> {
    let tool = CONTRACT.get(name)?;
    Some(json!({"name": name, "description": tool["description"], "inputSchema": tool["input"]}))
}

/// The contract's tools as agents are offered them now, in the contract's order: every tool
/// but those of a feature this version leaves out (`sandbox::tools::offered`), each with this
/// version's description where it differs (`sandbox::tools::description_now`). Every list an
/// agent or the person reads is built from this, never from [`CONTRACT`] directly; a tool not
/// offered still runs when called and answers its one sentence.
pub fn offered() -> Vec<Value> {
    CONTRACT
        .iter()
        .filter(|(name, _)| crate::sandbox::tools::offered(name))
        .map(|(name, tool)| {
            let description = crate::sandbox::tools::description_now(name).map_or_else(|| tool["description"].clone(), Value::from);
            json!({"name": name, "description": description, "inputSchema": tool["input"]})
        })
        .collect()
}

/// The `tools/list` rows of the tools that run here, by name.
/// ponytail: full contract schemas; the lean list (`plugin_gate.lean_schema`) is the MCP
/// server's to shape, as it is Python's today.
pub fn catalog() -> Vec<Value> {
    let mut rows: Vec<Value> = offered().into_iter().filter(|row| row["name"].as_str().is_some_and(|name| TABLE.contains_key(name))).collect();
    rows.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    rows
}

/// Whether this call runs here. What is left are runtime conditions, not arguments:
/// - `ducky_health`, `ducky_self_care`, `code_open_file`: the app's windows are not in this
///   process (a bare tool server); `uefn_window_list` / `uefn_wait_window` off Windows until
///   `tools_window` (its X11 / macOS paths) is joined.
/// - ui: a Show me on another program's window until `tools_window` is joined (lib.rs).
pub fn runs_here(name: &str, args: &Value, _identity: &Value) -> bool {
    core::self_care::runs_here(name) && core::window::runs_here(name) && core::code::runs_here(name) && panel::ui::runs_here(name, args)
}

/// One call of a tool that runs here (a contract tool, or one of the `uefn` plugin's
/// [`uefn_tools`]); `None` passes it through.
pub fn run(name: &str, args: &Value, identity: &Value) -> Option<Called> {
    let args = if args.is_object() { args.clone() } else { json!({}) };
    if !runs_here(name, &args, identity) {
        return None;
    }
    let run = *TABLE.get(name).or_else(|| UEFN_TOOLS.get(name))?;
    if !core::lend::asks(name, &args) {
        return Some(run(args, identity.clone()));
    }
    // A file tool that names a full path: one outside the person's projects asks them to
    // lend its folder first, and the tool then finds it lent.
    let (name, identity) = (name.to_string(), identity.clone());
    Some(Box::pin(async move {
        match core::lend::before(&name, &args, &identity).await {
            Ok(()) => run(args, identity).await,
            Err(why) => core::error(&name, why),
        }
    }))
}

/// The tools' panel methods: none, they are reached through MCP.
pub fn methods() -> HashMap<&'static str, Method> {
    HashMap::new()
}

/// Parity test routes: `GET /__rs/tools/list`, and `POST /__rs/tools/call/{name}` with
/// `{"args": {...}, "identity": {...}}` answering the `CallToolResult` body.
pub fn routes(_api: Arc<Api>) -> Router {
    if std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_none() {
        return Router::new();
    }
    let call = |Path(name): Path<String>, Json(body): Json<Value>| async move {
        let identity = body.get("identity").cloned().unwrap_or(json!({}));
        let args = if body["args"].is_object() { body["args"].clone() } else { json!({}) };
        Json(match run(&name, &args, &identity) {
            Some(called) => called.await,
            None => json!({"error": format!("{name} is not a Rust tool")}),
        })
    };
    Router::new()
        .route("/__rs/tools/list", get(|| async { Json(json!({"tools": catalog()})) }))
        .route("/__rs/tools/call/{name}", post(call))
        .route("/__rs/tools/verse/probe", post(|Json(body): Json<Value>| async move { Json(verse::probe(&body)) }))
        .route("/__rs/tools/tester/probe", post(|Json(body): Json<Value>| async move { Json(tester::probe(&body)) }))
        .route("/__rs/tools/verse/retry", post(|Json(body): Json<Value>| async move { Json(verse::wire_preflight::probe(&body).await) }))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use serde_json::json;

    #[test]
    fn every_contract_tool_is_in_exactly_one_table() {
        let mut seen: HashMap<&str, &str> = HashMap::new();
        let mut twice = Vec::new();
        for (area, part) in super::tables() {
            for name in part.keys() {
                if let Some(first) = seen.insert(*name, area) {
                    twice.push(format!("{name}: {first} and {area}"));
                }
            }
        }
        assert!(twice.is_empty(), "in two tables: {twice:?}");
        let mut missing: Vec<&str> = super::CONTRACT.keys().map(String::as_str).filter(|n| !seen.contains_key(*n)).collect();
        missing.sort_unstable();
        assert!(missing.is_empty(), "contract tools in no table: {missing:?}");
    }

    #[test]
    fn every_tool_runs_here_with_plain_arguments() {
        // Only the app-in-this-process and off-Windows gates may hold a plain call back.
        let by_system = ["ducky_health", "ducky_self_care", "code_open_file", "uefn_window_list", "uefn_wait_window"];
        let held: Vec<&str> = super::table().into_keys().filter(|n| !super::runs_here(n, &json!({}), &json!({})) && !by_system.contains(n)).collect();
        assert!(held.is_empty(), "sent to Python: {held:?}");
        // The argument cases that went to Python before: a member's tick and card, a big plan,
        // a plugin's panel, memory for a project by name, a pack set for one chat.
        let member = json!({"conv_id": "m", "group_id": "g"});
        for (name, args) in [
            ("ducky_plan_update_node", json!({"node_id": "a", "status": "completed"})),
            ("ducky_ask_user", json!({"questions": []})),
            ("ducky_permission_prompt", json!({})),
            ("ducky_create_plan", json!({"overview": "[{\"content\": \"a\"}]"})),
            ("ducky_ui_navigate", json!({"route": "plugin_panel", "item_id": "meshy"})),
            ("project_memory_list", json!({"project": "Smash"})),
            ("ducky_skills_set_pack", json!({"pack_id": "verse", "enabled": false, "scope": "chat", "chat_id": "c"})),
        ] {
            assert!(super::runs_here(name, &args, &member), "{name} still goes to Python");
        }
    }

    #[test]
    fn the_uefn_plugin_tools_are_in_no_other_table() {
        let table = super::table();
        for name in super::uefn_tools().keys() {
            assert!(!table.contains_key(name) && !super::CONTRACT.contains_key(*name), "{name}");
        }
    }

    #[test]
    fn every_rust_tool_is_in_the_contract() {
        assert!(super::CONTRACT.contains_key("workspace_read_file"));
        // The memory tools are the `uefn` plugin's, listed by it, not by the contract.
        let listed: Vec<_> = super::table().into_keys().filter(|name| !name.starts_with("project_memory_") && *name != "ducky_memory_overview").collect();
        for name in &listed {
            assert!(super::listing(name).is_some(), "{name} is not in tool_contract.json");
        }
        // The list agents read is every one of them: no tool's feature is left out of this
        // version (`sandbox::tools::offered`; only the box OS is, and `sandbox_os` stays).
        let offered = listed.iter().filter(|name| crate::sandbox::tools::offered(name)).count();
        assert_eq!(offered, listed.len());
        assert_eq!(super::catalog().len(), offered);
    }

    /// The `uefn` plugin tools whose only body is still Python's: a call passes through to the
    /// Python tool server. Port one, then take it off this list.
    const STILL_PYTHON: &[&str] = &[];

    /// Every `@plugin_mcp_tool("uefn")` function under `ducky_app/backend/tools`.
    fn python_uefn_tools() -> Vec<String> {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../ducky_app/backend/tools");
        let decorated = regex::Regex::new(r#"@plugin_mcp_tool\("uefn"[^\n]*\n(?:[ \t]*@[^\n]*\n)*[ \t]*(?:async[ \t]+)?def[ \t]+(\w+)"#).unwrap();
        let (mut dirs, mut names) = (vec![root], Vec::new());
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let path = entry.path();
                let file = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
                if path.is_dir() {
                    dirs.push(path);
                } else if file.ends_with(".py") && !file.starts_with("test_") {
                    let text = std::fs::read_to_string(&path).unwrap();
                    names.extend(decorated.captures_iter(&text).map(|c| c[1].to_string()));
                }
            }
        }
        names.sort_unstable();
        names
    }

    #[test]
    fn every_python_uefn_tool_runs_in_rust_or_is_on_the_still_python_list() {
        let python = python_uefn_tools();
        assert!(python.len() > 100, "found only {} uefn tools: the scan is broken", python.len());
        // Memory and Verse build tools are plugin tools that run in the main table.
        let mut rust = super::uefn_tools();
        rust.extend(super::table());
        let unported: Vec<&str> = python.iter().map(String::as_str).filter(|n| !rust.contains_key(n) && !STILL_PYTHON.contains(n)).collect();
        assert!(unported.is_empty(), "{} of {} uefn tools run only in Python; port them or add to STILL_PYTHON: {unported:?}", unported.len(), python.len());
        let ported: Vec<&str> = STILL_PYTHON.iter().copied().filter(|n| rust.contains_key(n) || !python.iter().any(|p| p == n)).collect();
        assert!(ported.is_empty(), "ported or gone, take off STILL_PYTHON: {ported:?}");
    }

    #[test]
    fn a_contract_row_is_a_tool_agents_can_list() {
        assert!(super::CONTRACT.len() > 200, "tool_contract.json lost its rows");
        let mut bad = Vec::new();
        for (name, row) in super::CONTRACT.iter() {
            let named = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            let described = row["description"].as_str().is_some_and(|text| !text.trim().is_empty());
            let input = &row["input"];
            let props = input["properties"].as_object();
            let required = input["required"].as_array().is_none_or(|r| r.iter().all(|n| n.as_str().is_some_and(|n| props.is_some_and(|p| p.contains_key(n)))));
            if !(named && described && input["type"] == "object" && props.is_some() && required) {
                bad.push(name.as_str());
            }
        }
        assert!(bad.is_empty(), "rows that are not a listable tool (name, description, object input, required in properties): {bad:?}");
    }

    #[test]
    fn a_listing_carries_the_contract_schema() {
        let tool = super::listing("workspace_read_file").expect("in the contract");
        assert_eq!(tool["inputSchema"]["type"], "object");
        assert!(tool["description"].as_str().is_some_and(|text| !text.is_empty()));
        assert!(super::listing("no_such_tool").is_none());
        assert!(super::run("no_such_tool", &serde_json::json!({}), &serde_json::json!({})).is_none());
    }
}
