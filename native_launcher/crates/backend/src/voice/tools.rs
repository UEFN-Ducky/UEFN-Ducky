//! `ducky_set_muted` (`backend/tools/panel/ducky_panel.py`): mute or unmute a chat or a whole
//! group in the sidebar, through the panel's own `set_muted`. Only the flag is stored; the
//! agent keeps working.

use std::collections::HashMap;

use serde_json::{json, Map, Value};

use crate::tools::core::{arg_bool, arg_str, error, text, tool_json};
use crate::tools::Run;

const TOOL: &str = "ducky_set_muted";

/// The agent tools here, in `tools::table()`'s shape.
pub fn tools() -> HashMap<&'static str, Run> {
    HashMap::from([(TOOL, (|args, who| Box::pin(ducky_set_muted(args, who))) as Run)])
}

/// `muted` left out mutes, as Python's default.
fn wants_muted(args: &Value) -> bool {
    args.get("muted").is_none_or(|_| arg_bool(args, "muted"))
}

async fn ducky_set_muted(args: Value, _who: Value) -> Value {
    let Some(api) = crate::bridge::island_host::app() else { return error(TOOL, "Ducky panel API unavailable: this is not the app process") };
    let fields: Map<String, Value> = Map::from_iter([("conv_id".into(), json!(arg_str(&args, "conv_id").trim())), ("muted".into(), json!(wants_muted(&args)))]);
    match crate::api::chats::set_muted(api.clone(), fields).await {
        Ok(out) if out["ok"] == true => text(tool_json(&out, arg_bool(&args, "pretty"))),
        Ok(out) => error(TOOL, out["error"].as_str().filter(|e| !e.is_empty()).unwrap_or("set_muted failed")),
        Err(why) => error(TOOL, why),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn the_tool_is_in_the_contract_and_mutes_by_default() {
        for name in super::tools().keys() {
            assert!(crate::tools::listing(name).is_some(), "{name} is not in tool_contract.json");
        }
        assert!(super::wants_muted(&json!({"conv_id": "c"})));
        assert!(!super::wants_muted(&json!({"conv_id": "c", "muted": false})));
        assert!(super::wants_muted(&json!({"conv_id": "c", "muted": true})));
    }
}
