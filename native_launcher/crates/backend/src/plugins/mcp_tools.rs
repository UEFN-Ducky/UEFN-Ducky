//! The agents' MCP-settings tools (`backend/tools/panel/panel_mcp.py`): list, enable,
//! add, test and remove nested MCP servers, and apply the bridge to the IDEs.
//!
//! ponytail: the nested servers' store and stdio client pool (`backend.mcp_plugins`) are
//! Python's only, so each tool is the plugin host's `mcp_tool` method (`panel_methods.py`)
//! and the window hears `mcp_plugins_changed` from here. Call `mcp/` instead once it
//! keeps those servers.

use std::collections::HashMap;

use serde_json::{json, Map, Value};

use super::panel_methods::{forward, Route};
use crate::bridge::island_host;
use crate::tools::core::{arg_bool, error, text as shown, tool_json};
use crate::tools::{Called, Run};

/// The tools that change the servers: a change the window shows.
const CHANGES: [&str; 3] = ["ducky_mcp_set_plugin", "ducky_mcp_upsert_server", "ducky_mcp_remove_server"];

fn called(name: &'static str, args: Value) -> Called {
    Box::pin(async move {
        let Some(api) = island_host::app().cloned() else { return error(name, "Ducky's window is not in this process.") };
        let mut asked: Map<String, Value> = args.as_object().cloned().unwrap_or_default();
        let pretty = arg_bool(&args, "pretty");
        asked.remove("pretty");
        let fields = Map::from_iter([("name".to_string(), json!(name)), ("args".to_string(), Value::Object(asked))]);
        match forward(api.clone(), "mcp_tool", Route::Shared, fields).await {
            Ok(out) => {
                if CHANGES.contains(&name) && out.get("error").is_none() {
                    api.publish(vec![json!({"type": "mcp_plugins_changed"})]);
                }
                shown(tool_json(&out, pretty))
            }
            Err(message) => error(name, message),
        }
    })
}

macro_rules! tool {
    ($name:literal) => {
        ($name, (|args: Value, _who: Value| -> Called { called($name, args) }) as Run)
    };
}

/// Register: the `ducky_mcp_*` tools.
pub fn tools() -> HashMap<&'static str, Run> {
    HashMap::from([
        tool!("ducky_mcp_list_plugins"),
        tool!("ducky_mcp_list_tools"),
        tool!("ducky_mcp_set_plugin"),
        tool!("ducky_mcp_test_server"),
        tool!("ducky_mcp_upsert_server"),
        tool!("ducky_mcp_remove_server"),
        tool!("ducky_mcp_apply"),
        tool!("ducky_mcp_validate"),
    ])
}
