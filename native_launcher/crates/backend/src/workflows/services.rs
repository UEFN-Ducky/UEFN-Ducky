//! What workflow steps ask of the rest of the backend, in one place: panel methods by
//! name (the chat, group and agent seats' own tables), tools (Rust tools first, then the
//! plugin hosts'), plugin-host ops and the UEFN listener.
//!
//! A service whose seat hasn't answered yet fails the step with [`NOT_HERE`] and its name,
//! never with a Python fallback.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::api::{Api, Method};

pub type Fields = Map<String, Value>;

pub const NOT_HERE: &str = "This backend doesn't answer this yet";

static METHODS: LazyLock<HashMap<&'static str, Method>> = LazyLock::new(crate::api::methods);

/// A panel method by its name in `api_contract.json`, as the page calls it.
pub async fn method(api: &Arc<Api>, name: &str, args: Value) -> Result<Value, String> {
    let Some(found) = METHODS.get(name) else { return Err(format!("{NOT_HERE}: {name}")) };
    let args = match args {
        Value::Object(fields) => fields,
        _ => Fields::new(),
    };
    (found.run)(api.clone(), args).await
}

/// A tool's MCP result: the Rust tool of that name, else the plugin host that lists it. In a
/// run an agent started, sending a mail, trashing and sharing wait for the person's yes.
pub async fn tool(name: &str, arguments: Value, identity: Value, limit: Duration) -> Result<Value, String> {
    if let Some(called) = crate::tools::run(name, &arguments, &identity) {
        return Ok(called.await);
    }
    let Some(pool) = crate::plugins::pool() else { return Err(format!("unknown tool: {name}")) };
    let who = super::grants::caller(&identity).await;
    if !who.is_null() {
        crate::tools::panel::ask_first::approve(&who, name, &arguments).await?;
    }
    pool.call_tool(name, arguments, &who, limit).await
}

/// What a tool said, as `_invoke_tool` saw it: one text block as its text, else the
/// structured result, else the whole MCP result.
pub fn tool_value(result: &Value) -> Value {
    if let Some(structured) = result.get("structuredContent").filter(|s| s.is_object()) {
        return structured.clone();
    }
    let texts: Vec<&str> = result["content"].as_array().into_iter().flatten().filter(|c| c["type"] == "text").filter_map(|c| c["text"].as_str()).collect();
    if result.get("content").is_some() && !texts.is_empty() {
        return json!(texts.join("\n"));
    }
    result.clone()
}

/// `_tool_output`: `{tool, output, data}` and whether the tool said it failed.
pub fn tool_output(name: &str, result: &Value) -> Fields {
    let value = tool_value(result);
    let mut out = Fields::new();
    out.insert("tool".into(), json!(name));
    out.insert("output".into(), value.clone());
    let data = match &value {
        Value::Object(_) => Some(value.clone()),
        Value::String(s) if s.trim_start().starts_with('{') => serde_json::from_str::<Value>(s).ok().filter(Value::is_object),
        _ => None,
    };
    let is_error = result.get("isError").and_then(Value::as_bool).unwrap_or(false);
    let mut step = Fields::new();
    if let Some(data) = &data {
        out.insert("data".into(), data.clone());
    }
    let failed = data.as_ref().is_some_and(|d| d.get("ok") == Some(&Value::Bool(false)));
    if failed || is_error {
        let why = data.as_ref().and_then(|d| d.get("error")).filter(|e| !e.is_null() && *e != "").map(super::nodes::py_text).unwrap_or_else(|| if is_error { super::nodes::py_text(&value) } else { format!("{name} failed") });
        step.insert("ok".into(), json!(false));
        step.insert("error".into(), json!(why));
    } else {
        step.insert("ok".into(), json!(true));
    }
    step.insert("result".into(), Value::Object(out));
    step
}

/// An op of the plugin host that owns `plugin_id` ("" = the shared one).
pub async fn plugin_op(plugin_id: &str, op: &str, fields: Value, limit: Duration) -> Result<Value, String> {
    let Some(pool) = crate::plugins::pool() else { return Err(format!("{NOT_HERE}: plugin host ({op})")) };
    pool.for_plugin(plugin_id).call(op, fields, limit).await
}

/// A command to the UEFN listener (`bridge.send_command`).
pub async fn listener(chat: &str, command: &str, params: &Value, timeout: f64) -> Result<Value, String> {
    crate::bridge::listener::listener().send(chat, command, params, timeout).await.map_err(|e| e.message().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_text_becomes_data() {
        let step = tool_output("t", &json!({"content": [{"type": "text", "text": "{\"ok\": false, \"error\": \"nope\"}"}]}));
        assert_eq!(step["ok"], false);
        assert_eq!(step["error"], "nope");
        assert_eq!(step["result"]["data"]["error"], "nope");
        let step = tool_output("t", &json!({"content": [{"type": "text", "text": "hi"}]}));
        assert_eq!(step["ok"], true);
        assert_eq!(step["result"]["output"], "hi");
        assert!(step["result"].get("data").is_none());
    }
}
