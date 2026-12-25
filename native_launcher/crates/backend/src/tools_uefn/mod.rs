//! The UEFN listener tools in Rust: the plugin tools (`@plugin_mcp_tool("uefn")`: actors,
//! assets, world, VFX, widgets, Verse fields, road network, revision, ...) and the system
//! listener tools (`execute_python`, `listener_command`, `reload_listener`, `shutdown`).
//!
//! Every call goes through [`crate::bridge::listener::Listener::send_as`], which takes the
//! editor lease, applies the island lock and journals the editor change as Python's
//! `send_command` does. [`table`] has `crate::tools::table`'s shape, so the MCP server merges
//! both; a tool not in either still passes through to Python.

pub mod simple;
pub mod spec;

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use axum::extract::Path;
use axum::routing::post;
use axum::{Json, Router};
use regex::Regex;
use serde_json::{json, Map, Value};

use crate::api::Api;
use crate::bridge::listener::{command_failed, listener, Listener, REQUEST_TIMEOUT_S};
use crate::bridge::revive;
use crate::files::paths::pyrepr;
use crate::mcp::nested::EPIC_MCP_DEFAULT_URL;
use crate::store::pyjson::truthy;
use crate::tools::core::{answer, arg_bool, arg_str, tool_json};
use crate::tools::{Called, Run};
use spec::{send, Arg, Ty};

/// Every tool here, by name.
pub fn table() -> HashMap<&'static str, Run> {
    let mut table: HashMap<&'static str, Run> = simple::SIMPLE.iter().map(|row| row.name).zip(simple::RUNS.iter().copied()).collect();
    table.extend([
        ("execute_python", (|args, who| Box::pin(execute_python(args, who))) as Run),
        ("listener_command", |args, who| Box::pin(listener_command(args, who))),
        ("reload_listener", |args, who| Box::pin(reload_listener(args, who))),
        ("shutdown", |args, who| Box::pin(shutdown(args, who))),
        ("spawn_actor", |args, who| Box::pin(spawn_actor(args, who))),
        ("set_actor_transform", |args, who| Box::pin(set_actor_transform(args, who))),
    ]);
    table
}

static TABLE: LazyLock<HashMap<&'static str, Run>> = LazyLock::new(table);

/// One call of a tool here; `None` = not one of these.
pub fn run(name: &str, args: &Value, identity: &Value) -> Option<Called> {
    let args = if args.is_object() { args.clone() } else { json!({}) };
    TABLE.get(name).map(|run| run(args, identity.clone()))
}

/// Parity test route: `POST /__rs/tools_uefn/call/{name}` with `{"args", "identity", "port"}`
/// (`port`: the stand-in listener's).
pub fn routes(_api: Arc<Api>) -> Router {
    if std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_none() {
        return Router::new();
    }
    let call = |Path(name): Path<String>, Json(body): Json<Value>| async move {
        if let Some(port) = body["port"].as_u64() {
            crate::bridge::listener::listener().set_port(port as u16);
        }
        let identity = body.get("identity").cloned().unwrap_or(json!({}));
        Json(match run(&name, &body["args"], &identity) {
            Some(called) => called.await,
            None => json!({"error": format!("{name} is not a Rust UEFN tool")}),
        })
    };
    Router::new().route("/__rs/tools_uefn/call/{name}", post(call))
}

/// One argument through the same coercion as the generated rows.
fn arg(args: &Value, name: &'static str, ty: Ty, nullable: bool, default: Option<&'static str>) -> Result<Value, String> {
    spec::coerce(&Arg { name, ty, nullable, default }, args.get(name))
}

/// The commands that only undo a run the person chose to revert.
const INTERNAL_COMMAND_PREFIX: &str = "ducky_revert_";

/// `listener_command`'s command and params, or why it doesn't run.
fn command_and_params(args: &Value) -> Result<(String, Value), String> {
    let command = arg(args, "command", Ty::Str, false, None)?;
    let command = command.as_str().unwrap_or_default().to_string();
    if command.trim().starts_with(INTERNAL_COMMAND_PREFIX) {
        return Err("Refused: never delete island content. That command is the undo path for a change the user chose to revert, not an agent tool. Fix the asset/device instead, or ask the user to revert the run from the Changes view.".to_string());
    }
    let params = match args.get("params") {
        None | Some(Value::Null) => json!({}),
        Some(Value::Object(map)) if map.is_empty() => json!({}),
        Some(params @ Value::Object(_)) => params.clone(),
        Some(_) => return Err("params: Input should be a valid dictionary".to_string()),
    };
    Ok((command, params))
}

async fn listener_command(args: Value, identity: Value) -> Value {
    let (command, params) = match command_and_params(&args) {
        Ok(checked) => checked,
        Err(refused) => return answer("listener_command", Err(refused)),
    };
    // A failure keeps its reason word (offline, busy, script_error) for the usage count.
    match listener().send_as(&identity, &command, &params, REQUEST_TIMEOUT_S).await {
        Ok(result) => answer("listener_command", Ok(tool_json(&result, arg_bool(&args, "pretty")))),
        Err(failed) => failed.tool_error("listener_command"),
    }
}

async fn reload_listener(args: Value, identity: Value) -> Value {
    let mut out = send(&identity, "reload_listener", &json!({}), Some(120.0)).await;
    // Nobody answers there: link the open UEFN again through its own MCP, as the panel's
    // Restart listener does. An agent only heard "offline" and had no way to repair it.
    if out.is_err() && !listener().ping_port(listener().port(), 1.0).await {
        let linked = revive::revive(EPIC_MCP_DEFAULT_URL, true, revive::BOOT_WAIT).await;
        if linked["ok"] == true {
            out = Ok(linked);
        } else if linked["action"] != "uefn_offline" {
            out = Err(crate::store::pyjson::pystr(&linked["message"]));
        }
    }
    answer("reload_listener", out.map(|result| tool_json(&result, arg_bool(&args, "pretty"))))
}

async fn shutdown(args: Value, identity: Value) -> Value {
    let out = send(&identity, "shutdown", &json!({}), Some(5.0)).await;
    answer("shutdown", out.map(|result| tool_json(&result, arg_bool(&args, "pretty"))))
}

/// `execute_python`'s answer: stdout, stderr and the result, or "(no output)".
fn python_output(result: &Value) -> String {
    let mut parts = Vec::new();
    for key in ["stdout", "stderr"] {
        if result.get(key).is_some_and(truthy) {
            parts.push(format!("{key}:\n{}", crate::store::pyjson::pystr(&result[key])));
        }
    }
    if result.get("result").is_some_and(|v| !v.is_null()) {
        parts.push(format!("result: {}", tool_json(&result["result"], false)));
    }
    if parts.is_empty() {
        "(no output)".into()
    } else {
        parts.join("\n")
    }
}

/// What `traceback.print_exc` writes first: the listener's `execute_python` catches the
/// script's exception, prints it into `stderr` and still answers success.
const TRACEBACK: &str = "Traceback (most recent call last):";
const PYTHON_TIMEOUT_S: f64 = 120.0;

async fn execute_python(args: Value, identity: Value) -> Value {
    run_python(listener(), &args, &identity).await
}

/// `execute_python` through `client`. A script that raised and a failed or lost listener
/// answer with their reason word (`BridgeError::tool_error`), so the usage count can tell
/// a wrong script from a lost editor; the agent still reads the whole output and traceback.
async fn run_python(client: &Listener, args: &Value, identity: &Value) -> Value {
    let code = match arg(args, "code", Ty::Str, false, None) {
        Ok(code) => code,
        Err(bad) => return answer("execute_python", Err(bad)),
    };
    match client.send_as(identity, "execute_python", &json!({"code": code}), PYTHON_TIMEOUT_S).await {
        Ok(result) if crate::store::pyjson::pystr(&result["stderr"]).contains(TRACEBACK) => {
            command_failed("execute_python", &python_output(&result), "").tool_error("execute_python")
        }
        Ok(result) => answer("execute_python", Ok(python_output(&result))),
        Err(failed) => failed.tool_error("execute_python"),
    }
}

/// Python's `str.title()`: a letter after a non-letter is upper case, the rest lower.
fn title(text: &str) -> String {
    let mut out = String::new();
    let mut after_letter = false;
    for ch in text.chars() {
        if ch.is_alphabetic() {
            if after_letter {
                out.extend(ch.to_lowercase());
            } else {
                out.extend(ch.to_uppercase());
            }
            after_letter = true;
        } else {
            out.push(ch);
            after_letter = false;
        }
    }
    out
}

/// The hint for a Verse `*_device` API name passed as `actor_class`.
fn verse_device_spawn_hint(actor_class: &str) -> Option<String> {
    let name = actor_class.trim();
    let lower = name.to_lowercase();
    if name.is_empty() || !(lower.ends_with("_device") || lower.ends_with("_device_base")) {
        return None;
    }
    let stem = if lower.ends_with("_device") { &name[..name.len() - "_device".len()] } else { name };
    let mut search = title(stem.replace('_', " ").trim()).replace(' ', "_");
    if lower.contains("teleporter") {
        search = "Teleporter".into();
    }
    Some(format!(
        "{} is a Verse API type, not a Blueprint class. Use search_assets(search=\"{search}\", directory=\"/Game/Creative\", limit=10) then spawn_actor(asset_path=\"…BP_….BP_…_C\"). For API members: get_verse_api(name=\"{name}\").",
        pyrepr(name)
    ))
}

fn keyed(map: &[(&str, Value)]) -> Value {
    Value::Object(map.iter().map(|(k, v)| (k.to_string(), v.clone())).collect::<Map<_, _>>())
}

async fn spawn_actor(args: Value, identity: Value) -> Value {
    let pretty = arg_bool(&args, "pretty");
    let out = async {
        let asset_path = arg(&args, "asset_path", Ty::Str, false, Some("\"\""))?;
        let actor_class = arg(&args, "actor_class", Ty::Str, false, Some("\"\""))?;
        let location = arg(&args, "location", Ty::ListFloat, true, Some("null"))?;
        let rotation = arg(&args, "rotation", Ty::ListFloat, true, Some("null"))?;
        let select = arg(&args, "select", Ty::Bool, false, Some("false"))?;
        let label = arg(&args, "label", Ty::Str, false, Some("\"\""))?;
        let folder = arg(&args, "folder", Ty::Str, false, Some("\"\""))?;
        let tags = arg(&args, "tags", Ty::ListStr, true, Some("null"))?;
        let class = actor_class.as_str().unwrap_or_default().to_string();
        let hint = (!class.is_empty()).then(|| verse_device_spawn_hint(&class)).flatten();
        if !truthy(&asset_path) {
            if let Some(hint) = &hint {
                return Ok(tool_json(&keyed(&[("error", json!(format!("Class not found: {class}"))), ("hint", json!(hint))]), pretty));
            }
        }
        let mut params = Map::new();
        params.insert("select".into(), select);
        for (key, value, when_set) in [("asset_path", asset_path, true), ("actor_class", actor_class, true), ("location", location, false), ("rotation", rotation, false), ("label", label, true), ("folder", folder, true), ("tags", tags, true)] {
            if if when_set { truthy(&value) } else { !value.is_null() } {
                params.insert(key.into(), value);
            }
        }
        let result = match send(&identity, "spawn_actor", &Value::Object(params), None).await {
            Ok(result) => result,
            Err(msg) => {
                return match &hint {
                    Some(hint) if msg.contains("Class not found") || msg.to_lowercase().contains("not found") => Ok(tool_json(&keyed(&[("error", json!(msg)), ("hint", json!(hint))]), pretty)),
                    _ => Err(msg),
                };
            }
        };
        let result = match (&result, &hint) {
            (Value::Object(map), Some(hint)) if map.get("error").is_some_and(truthy) => {
                let mut map = map.clone();
                map.insert("hint".into(), json!(hint));
                Value::Object(map)
            }
            _ => result,
        };
        Ok(tool_json(&result, pretty))
    };
    answer("spawn_actor", out.await)
}

const CREATIVE_DEVICE_SCALE_REFUSED: &str = "Refused: Creative devices break when scaled. Resize with SetClassicDeviceOption Width/Height/Depth.";

/// An actor path or class that names a Creative device (`FortCreative*`, `BP_Creative_*`, `*_device`).
fn is_creative_device_name(actor_path: &str) -> bool {
    static SUFFIX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)(_C)?(_\d+)?$").expect("suffix regex"));
    let name = actor_path.trim().rsplit(['/', '.', ':']).next().unwrap_or_default();
    let lower = name.to_lowercase();
    lower.starts_with("fortcreative") || lower.starts_with("bp_creative_") || SUFFIX.replace(name, "").to_lowercase().ends_with("_device")
}

/// A scale that changes the actor (`[1,1,1]` rides along on move snapshots).
fn is_rescale(scale: &Value) -> bool {
    scale.as_array().is_some_and(|s| s.iter().take(3).any(|v| v.as_f64().is_none_or(|f| (f - 1.0).abs() > 1e-3)))
}

async fn set_actor_transform(args: Value, identity: Value) -> Value {
    let pretty = arg_bool(&args, "pretty");
    let out = async {
        let actor_path = arg(&args, "actor_path", Ty::Str, false, None)?;
        let location = arg(&args, "location", Ty::ListFloat, true, Some("null"))?;
        let rotation = arg(&args, "rotation", Ty::ListFloat, true, Some("null"))?;
        let scale = arg(&args, "scale", Ty::ListFloat, true, Some("null"))?;
        if is_rescale(&scale) && is_creative_device_name(&arg_str(&args, "actor_path")) {
            return Ok(tool_json(&json!({"error": CREATIVE_DEVICE_SCALE_REFUSED}), pretty));
        }
        let mut params = Map::new();
        params.insert("actor_path".into(), actor_path);
        for (key, value) in [("location", location), ("rotation", rotation), ("scale", scale)] {
            if !value.is_null() {
                params.insert(key.into(), value);
            }
        }
        Ok(tool_json(&send(&identity, "set_actor_transform", &Value::Object(params), None).await?, pretty))
    };
    answer("set_actor_transform", out.await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_has_every_generated_row_and_the_hand_ports() {
        let table = table();
        for name in ["execute_python", "listener_command", "reload_listener", "shutdown", "spawn_actor", "set_actor_transform", "get_all_actors"] {
            assert!(table.contains_key(name), "{name}");
        }
        assert_eq!(table.len(), simple::SIMPLE.len() + 6);
        // tools::table() takes this table's contract tools, uefn_tools() the rest; neither
        // may come from another area too.
        let ext = crate::tools_ext::table();
        let others: Vec<_> = crate::tools::tables().into_iter().filter(|(area, _)| *area != "tools_uefn").collect();
        for name in table.keys() {
            assert!(!ext.contains_key(name) && !others.iter().any(|(_, t)| t.contains_key(name)), "{name} is in two tables");
        }
    }

    #[test]
    fn the_verse_device_hint_matches_python() {
        assert_eq!(
            verse_device_spawn_hint("item_granter_device").unwrap(),
            "'item_granter_device' is a Verse API type, not a Blueprint class. Use search_assets(search=\"Item_Granter\", directory=\"/Game/Creative\", limit=10) then spawn_actor(asset_path=\"…BP_….BP_…_C\"). For API members: get_verse_api(name=\"item_granter_device\")."
        );
        assert!(verse_device_spawn_hint("teleporter_device").unwrap().contains("search=\"Teleporter\""));
        assert!(verse_device_spawn_hint("BP_Prop_C").is_none());
    }

    #[test]
    fn creative_devices_refuse_a_real_rescale() {
        assert!(is_creative_device_name("/Game/Level.Level:PersistentLevel.BP_Creative_Button_C_3"));
        assert!(is_creative_device_name("PersistentLevel.trigger_device_C_12"));
        assert!(!is_creative_device_name("PersistentLevel.SM_Rock_C_2"));
        assert!(is_rescale(&json!([2.0, 1.0, 1.0])));
        assert!(!is_rescale(&json!([1.0, 1.0, 1.0])));
        assert!(!is_rescale(&Value::Null));
    }

    #[test]
    fn execute_python_formats_its_output() {
        assert_eq!(python_output(&json!({})), "(no output)");
        assert_eq!(python_output(&json!({"stdout": "hi", "stderr": "", "result": {"a": 1}})), "stdout:\nhi\nresult: {\"a\":1}");
    }

    /// A stand-in listener on a free port: it answers one command with `body`.
    async fn stand_in(body: Value) -> u16 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = server.local_addr().unwrap().port();
        tokio::spawn(async move {
            let Ok((mut conn, _)) = server.accept().await else { return };
            let (mut got, mut buf) = (Vec::new(), [0u8; 4096]);
            // The whole request first, so closing never cuts it.
            loop {
                let read = conn.read(&mut buf).await.unwrap_or(0);
                if read == 0 {
                    break;
                }
                got.extend_from_slice(&buf[..read]);
                if let Some(end) = got.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&got[..end]).to_lowercase();
                    let length = head.lines().find_map(|line| line.strip_prefix("content-length:")).and_then(|n| n.trim().parse::<usize>().ok()).unwrap_or(0);
                    if got.len() >= end + 4 + length {
                        break;
                    }
                }
            }
            let text = body.to_string();
            let reply = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}", text.len());
            let _ = conn.write_all(reply.as_bytes()).await;
            let _ = conn.shutdown().await;
        });
        port
    }

    /// The `tool.call` row the usage count sends for this answer.
    fn counted(tool: &str, answer: &Value) -> Map<String, Value> {
        let props = crate::mcp::gates::tool_call_props(tool, "", answer, 0.1, false);
        crate::api::usage::validate("tool.call", &props).expect("a listed event")
    }

    fn said(answer: &Value) -> String {
        crate::store::pyjson::pystr(&answer["content"][0]["text"])
    }

    /// The listener catches a raising script, prints its traceback into `stderr` and answers
    /// success: that still counts as the script's own error, and the agent reads all of it.
    #[tokio::test]
    async fn a_script_that_raised_counts_as_a_script_error() {
        let traceback = "Traceback (most recent call last):\n  File \"<string>\", line 2, in <module>\nNameError: name 'actor' is not defined\n";
        let port = stand_in(json!({"success": true, "result": {"result": null, "stdout": "before\n", "stderr": traceback}})).await;
        let answer = run_python(&Listener::new(port), &json!({"code": "print('before')\nactor.x"}), &json!({})).await;
        let row = counted("execute_python", &answer);
        assert_eq!((row["fail"].as_str(), row["no"].as_str()), (Some("error"), Some("script_error")), "{answer}");
        assert!(said(&answer).contains("NameError: name 'actor' is not defined") && said(&answer).contains("line 2") && said(&answer).contains("before"));
        // The listener's own failure answer is the script's error too.
        let port = stand_in(json!({"success": false, "error": "SyntaxError: invalid syntax", "traceback": ""})).await;
        let answer = run_python(&Listener::new(port), &json!({"code": "x ="}), &json!({})).await;
        assert_eq!(counted("execute_python", &answer)["no"].as_str(), Some("script_error"));
        assert!(said(&answer).contains("SyntaxError: invalid syntax"));
    }

    #[tokio::test]
    async fn a_closed_uefn_counts_as_offline() {
        let port = {
            let gone = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            gone.local_addr().unwrap().port()
        };
        let answer = run_python(&Listener::new(port), &json!({"code": "print(1)"}), &json!({})).await;
        let row = counted("execute_python", &answer);
        assert_eq!((row["fail"].as_str(), row["no"].as_str()), (Some("error"), Some("offline")), "{answer}");
        assert!(said(&answer).contains("listener offline on port"), "the agent still hears what to do");
    }

    #[tokio::test]
    async fn a_script_that_ran_answers_as_before() {
        let port = stand_in(json!({"success": true, "result": {"result": 3, "stdout": "hi\n", "stderr": ""}})).await;
        let answer = run_python(&Listener::new(port), &json!({"code": "print('hi'); result = 3"}), &json!({})).await;
        assert_eq!(answer, crate::tools::core::answer("execute_python", Ok("stdout:\nhi\n\nresult: 3".to_string())));
        assert!(!counted("execute_python", &answer).contains_key("fail"), "a script that ran is no failure");
        let missing = run_python(&Listener::new(port), &json!({}), &json!({})).await;
        assert!(truthy(&missing["isError"]), "no code is the arguments' fault, before any call");
    }

    #[test]
    fn listener_command_keeps_its_refusals() {
        assert!(command_and_params(&json!({"command": "ducky_revert_x"})).unwrap_err().starts_with("Refused"));
        assert!(command_and_params(&json!({"command": "ping", "params": 3})).is_err());
        assert_eq!(command_and_params(&json!({"command": "ping"})).unwrap(), ("ping".to_string(), json!({})));
    }
}
