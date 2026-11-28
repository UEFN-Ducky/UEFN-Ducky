//! `ping`, `get_log` and `get_editor_log` (`system.py`): the UEFN listener's read commands,
//! sent through the bridge's [`listener`] client.
//!
//! ponytail: the writing listener tools (`execute_python`, `listener_command`,
//! `reload_listener`, `shutdown`) stay Python's: its `send_command` journals each editor
//! change (`_record_editor_change`), which the Rust client does not yet.

use serde_json::{json, Value};

use super::{answer, arg_bool, arg_int, arg_str, tool_json};
use crate::bridge::listener::{listener, REQUEST_TIMEOUT_S};
use crate::files::paths::pyrepr;
use crate::store::pyjson::pystr;

async fn send(identity: &Value, command: &str, params: Value) -> Result<Value, String> {
    listener().send(&arg_str(identity, "conv_id"), command, &params, REQUEST_TIMEOUT_S).await.map_err(|err| err.message().to_string())
}

fn lines(result: &Value) -> Vec<String> {
    result["lines"].as_array().map(|l| l.iter().map(pystr).collect()).unwrap_or_default()
}

/// An int argument with its Python default.
fn int_or(args: &Value, name: &str, default: i64) -> Result<i64, String> {
    if args.get(name).is_some() {
        arg_int(args, name)
    } else {
        Ok(default)
    }
}

pub async fn ping(args: Value, identity: Value) -> Value {
    let out = send(&identity, "ping", json!({})).await;
    answer("ping", out.map(|result| tool_json(&result, arg_bool(&args, "pretty"))))
}

pub async fn get_log(args: Value, identity: Value) -> Value {
    let out = async {
        let last_n = int_or(&args, "last_n", 50)?;
        Ok::<_, String>(lines(&send(&identity, "get_log", json!({"last_n": last_n})).await?).join("\n"))
    };
    answer("get_log", out.await)
}

pub async fn get_editor_log(args: Value, identity: Value) -> Value {
    let out = async {
        let (filter_str, regex) = (arg_str(&args, "filter_str"), arg_str(&args, "regex"));
        let params = json!({
            "last_n": int_or(&args, "last_n", 100)?,
            "filter_str": filter_str,
            "since_offset": int_or(&args, "since_offset", 0)?,
            "regex": regex,
        });
        let result = send(&identity, "get_editor_log", params).await?;
        if result.get("error").is_some_and(crate::store::pyjson::truthy) {
            return Ok(format!("Error: {}", pystr(&result["error"])));
        }
        let lines = lines(&result);
        if !lines.is_empty() {
            return Ok(lines.join("\n"));
        }
        let wanted = if regex.is_empty() { filter_str } else { regex };
        Ok::<_, String>(if wanted.is_empty() { "No new Output Log lines.".into() } else { format!("No Output Log lines matching {}.", pyrepr(&wanted)) })
    };
    answer("get_editor_log", out.await)
}
