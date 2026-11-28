//! The built-in MCP tools the Rust backend runs itself.
//!
//! The MCP server (`crate::mcp`) reads two things here, the shape agreed with it:
//! [`catalog`] (the `tools/list` rows of the tools that run here) and [`run`] (one call's
//! `CallToolResult` body, or `None`: not a Rust tool, so it passes through to Python).
//! A tool's name, description and input schema are never written here: they come from
//! `tool_contract.json`, the snapshot of the Python registry
//! (`tests/parity/test_tools_contract.py` keeps it current), so both backends list the same.
//!
//! The MCP server applies a call's gates before [`run`] (the chat's mode, strict
//! protection's safe tools, the open-question wait, the first-tool name): the tools here
//! only do the tool's own work.

pub mod core;
pub mod panel;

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

/// The tools that run here: a tool joins once its parity test passes on Rust.
pub fn table() -> HashMap<&'static str, Run> {
    let mut table = HashMap::from([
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
    ]);
    // workspace_move_file, workspace_delete_file, changeset_revert, changeset_export.
    table.extend(crate::files::tools::tools());
    // sandbox_*.
    table.extend(crate::sandbox::tools::tools());
    // Skills, project memory and the Verse digests.
    table.extend(crate::skills::tools());
    // ducky_terminal_*.
    table.extend(crate::terminals::tools::tools());
    // Its run, refused while a release workflow holds a release script's plugin.
    table.insert("ducky_terminal_run", |args, who| Box::pin(panel::release::ducky_terminal_run(args, who)));
    // ducky_get_plan and the plan step tools.
    table.extend(panel::plans::tools());
    // ducky_ask_user and ducky_permission_prompt, on the question broker.
    table.extend(panel::ask::tools());
    // ducky_ui_navigate, ducky_ui_list_targets, ducky_i18n_*.
    table.extend(panel::ui::tools());
    // ducky_list_tasks, ducky_create_task, ducky_add_task_phase, ducky_task_handoff, ducky_verify_task.
    table.extend(panel::tasks::tools());
    // ducky_settings_schema, ducky_settings_get, ducky_settings_set.
    table.extend(panel::settings_schema::tools());
    // Verse digests.
    table.extend(crate::search::tools());
    // Group rosters, lanes, agent mail and team status.
    table.extend(crate::agent::teams::tools::tools());
    // Chats, the Archive and the known projects.
    table.extend(crate::api::chats::tools::tools());
    // Store, ducky_plugin_* and ducky_mcp_*.
    table.extend(crate::plugins::tools::tools());
    // Workflows.
    table.extend(crate::workflows::tools::tools());
    // Joined once Integration declares their modules in lib.rs:
    //   web tools:                       table.extend(crate::tools_web::table());
    //   UEFN, world, VFX, listener tools: table.extend(crate::tools_uefn::table());
    //   window, popup, clipboard tools:   table.extend(crate::tools_window::table());
    //   and a Show me on a window:        panel::ui::set_window_prepare(crate::tools_window::spotlight::prepare_window_show);
    table
}

static TABLE: LazyLock<HashMap<&'static str, Run>> = LazyLock::new(table);

/// A tool as `tools/list` shows it, from the contract.
pub fn listing(name: &str) -> Option<Value> {
    let tool = CONTRACT.get(name)?;
    Some(json!({"name": name, "description": tool["description"], "inputSchema": tool["input"]}))
}

/// The `tools/list` rows of the tools that run here, by name.
/// ponytail: full contract schemas; the lean list (`plugin_gate.lean_schema`) is the MCP
/// server's to shape, as it is Python's today.
pub fn catalog() -> Vec<Value> {
    let mut names: Vec<&str> = TABLE.keys().copied().collect();
    names.sort_unstable();
    names.into_iter().filter_map(listing).collect()
}

/// One call of a tool that runs here; `None` passes it through.
pub fn run(name: &str, args: &Value, identity: &Value) -> Option<Called> {
    let args = if args.is_object() { args.clone() } else { json!({}) };
    let here = core::self_care::runs_here(name)
        && core::window::runs_here(name)
        && core::code::runs_here(name)
        && crate::skills::tools::runs_here(name, &args)
        && panel::plans::runs_here(name, &args, identity)
        && panel::ask::runs_here(name, identity)
        && panel::ui::runs_here(name, &args);
    if !here {
        return None;
    }
    TABLE.get(name).map(|run| run(args, identity.clone()))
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
        Json(match run(&name, &body["args"], &identity) {
            Some(called) => called.await,
            None => json!({"error": format!("{name} is not a Rust tool")}),
        })
    };
    Router::new()
        .route("/__rs/tools/list", get(|| async { Json(json!({"tools": catalog()})) }))
        .route("/__rs/tools/call/{name}", post(call))
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_rust_tool_is_in_the_contract() {
        assert!(super::CONTRACT.contains_key("workspace_read_file"));
        // project_memory_* are the memory server's tools, listed by it, not by the contract.
        let listed: Vec<_> = super::table().into_keys().filter(|name| !name.starts_with("project_memory_")).collect();
        for name in &listed {
            assert!(super::listing(name).is_some(), "{name} is not in tool_contract.json");
        }
        assert_eq!(super::catalog().len(), listed.len());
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
